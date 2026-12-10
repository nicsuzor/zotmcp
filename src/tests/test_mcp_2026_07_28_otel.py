"""Tests for MCP 2026-07-28 contract standards and Stage 3 OpenTelemetry trace correlation."""

import contextlib
import io
import json
from unittest.mock import AsyncMock, patch

import httpx
import pytest
from opentelemetry import trace
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter

import zotmcp.main as zotmcp_main

MCP_HEADERS = {
    "Accept": "application/json, text/event-stream",
    "Content-Type": "application/json",
    "MCP-Protocol-Version": "2026-07-28",
}

READ_ONLY_TOOLS = {
    "search",
    "get_item",
    "get_similar_items",
    "get_version_info",
    "get_collection_info",
    "search_papers",
    "get_paper_citations",
    "get_referenced_works",
    "search_openalex_author",
    "search_library_by_author",
    "get_paper_details",
    "search_by_doi",
    "search_by_citation_key",
    "get_item_live",
    "get_fulltext_live",
    "find_items_live",
    "list_collections_live",
}

WRITE_TOOLS = {
    "create_item",
    "update_item",
    "add_tags",
    "add_note",
    "link_attachment",
    "import_attachment",
    "upload_attachment",
    "resolve_and_create",
}


@contextlib.asynccontextmanager
async def _isolated_asgi_client():
    """Mount FastMCP stateless StreamableHTTP app without hitting GCP/ChromaDB."""
    app = zotmcp_main.mcp.http_app(stateless_http=True, json_response=True)
    with (
        patch.object(zotmcp_main, "_initialize_gcp_background", new=AsyncMock()),
        patch.object(zotmcp_main, "_initialize_chromadb_background", new=AsyncMock()),
    ):
        async with app.router.lifespan_context(app):
            transport = httpx.ASGITransport(app=app)
            async with httpx.AsyncClient(
                transport=transport, base_url="http://testserver"
            ) as client:
                yield client


def _parse_mcp_response(resp: httpx.Response) -> dict:
    assert resp.status_code == 200, f"Unexpected HTTP {resp.status_code}: {resp.text}"
    ct = resp.headers.get("content-type", "")
    if "text/event-stream" in ct:
        for line in resp.text.splitlines():
            if line.startswith("data: "):
                return json.loads(line[len("data: ") :])
        raise AssertionError(f"No SSE data payload in: {resp.text}")
    return resp.json()


def test_otlp_env_config_fail_fast():
    """OTLP config must read strictly from env vars and fail fast when incomplete/invalid."""
    from zotmcp.telemetry import build_otlp_config_from_env

    # Missing endpoint
    with pytest.raises(ValueError, match="GENAI_ENGINE_TRACE_ENDPOINT"):
        build_otlp_config_from_env(
            {
                "GENAI_ENGINE_TRACE_PROTOCOL": "http/protobuf",
                "GENAI_ENGINE_API_KEY": "k",
                "PHOENIX_MCP_PROJECT": "p",
            }
        )

    # Unsupported protocol
    with pytest.raises(ValueError, match="GENAI_ENGINE_TRACE_PROTOCOL"):
        build_otlp_config_from_env(
            {
                "GENAI_ENGINE_TRACE_ENDPOINT": "https://otel.example.com/v1/traces",
                "GENAI_ENGINE_TRACE_PROTOCOL": "grpc",
                "GENAI_ENGINE_API_KEY": "k",
                "PHOENIX_MCP_PROJECT": "p",
            }
        )

    # Missing API key
    with pytest.raises(ValueError, match="GENAI_ENGINE_API_KEY"):
        build_otlp_config_from_env(
            {
                "GENAI_ENGINE_TRACE_ENDPOINT": "https://otel.example.com/v1/traces",
                "GENAI_ENGINE_TRACE_PROTOCOL": "http/protobuf",
                "PHOENIX_MCP_PROJECT": "p",
            }
        )

    # Missing project
    with pytest.raises(ValueError, match="PHOENIX_MCP_PROJECT"):
        build_otlp_config_from_env(
            {
                "GENAI_ENGINE_TRACE_ENDPOINT": "https://otel.example.com/v1/traces",
                "GENAI_ENGINE_TRACE_PROTOCOL": "http/protobuf",
                "GENAI_ENGINE_API_KEY": "k",
            }
        )

    # Partial CF Access credentials
    with pytest.raises(ValueError, match="CF_ACCESS_CLIENT"):
        build_otlp_config_from_env(
            {
                "GENAI_ENGINE_TRACE_ENDPOINT": "https://otel.example.com/v1/traces",
                "GENAI_ENGINE_TRACE_PROTOCOL": "http/protobuf",
                "GENAI_ENGINE_API_KEY": "k",
                "PHOENIX_MCP_PROJECT": "p",
                "CF_ACCESS_CLIENT_ID": "cid",
            }
        )

    # Valid config with optional CF Access headers
    cfg = build_otlp_config_from_env(
        {
            "GENAI_ENGINE_TRACE_ENDPOINT": "https://otel.example.com/v1/traces",
            "GENAI_ENGINE_TRACE_PROTOCOL": "http/protobuf",
            "GENAI_ENGINE_API_KEY": "secret-key",
            "PHOENIX_MCP_PROJECT": "zotmcp-test",
            "CF_ACCESS_CLIENT_ID": "cf-id",
            "CF_ACCESS_CLIENT_SECRET": "cf-secret",
        }
    )
    assert cfg.endpoint == "https://otel.example.com/v1/traces"
    assert cfg.project_name == "zotmcp-test"
    assert cfg.headers["Authorization"] == "Bearer secret-key"
    assert cfg.headers["CF-Access-Client-Id"] == "cf-id"
    assert cfg.headers["CF-Access-Client-Secret"] == "cf-secret"


@pytest.mark.anyio
async def test_otel_meta_precedence_and_baggage_allowlist():
    """_meta traceparent/baggage overrides HTTP headers; baggage without traceparent works; artifacts_dir excluded."""
    from zotmcp.telemetry import AllowlistBaggageSpanProcessor

    exporter = InMemorySpanExporter()
    provider = TracerProvider()
    provider.add_span_processor(AllowlistBaggageSpanProcessor())
    provider.add_span_processor(SimpleSpanProcessor(exporter))

    meta_trace_id = "11111111111111111111111111111111"
    meta_parent_id = "2222222222222222"
    http_trace_id = "99999999999999999999999999999999"
    http_parent_id = "8888888888888888"

    with patch.object(trace, "get_tracer_provider", return_value=provider):
        async with _isolated_asgi_client() as client:
            # 1. _meta overrides HTTP headers for traceparent & baggage
            resp = await client.post(
                "/mcp",
                headers={
                    **MCP_HEADERS,
                    "traceparent": f"00-{http_trace_id}-{http_parent_id}-01",
                    "baggage": "session.id=http-sess,artifacts_dir=/tmp/http-leak",
                },
                json={
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {
                        "name": "get_version_info",
                        "arguments": {},
                        "_meta": {
                            "traceparent": f"00-{meta_trace_id}-{meta_parent_id}-01",
                            "tracestate": "rojo=00f067aa0ba902b7",
                            "baggage": "session.id=meta-sess,agent.id=james,artifacts_dir=/tmp/meta-leak,antigravity.google/conversation_id=conv-123",
                            "io.modelcontextprotocol/clientInfo": {
                                "name": "probe-client",
                                "version": "2.0.0",
                            },
                        },
                    },
                },
            )
            _parse_mcp_response(resp)

            spans = exporter.get_finished_spans()
            assert spans, "Expected at least one finished span"
            span = spans[-1]
            assert format(span.context.trace_id, "032x") == meta_trace_id
            assert span.parent is not None
            assert format(span.parent.span_id, "016x") == meta_parent_id
            assert span.attributes.get("session.id") == "meta-sess"
            assert span.attributes.get("agent.id") == "james"
            assert (
                span.attributes.get("antigravity.google/conversation_id") == "conv-123"
            )
            assert "artifacts_dir" not in span.attributes
            assert span.attributes.get("mcp.client.name") == "probe-client"
            assert span.attributes.get("mcp.client.version") == "2.0.0"

            exporter.clear()

            # 2. baggage WITHOUT traceparent still populates allowlisted keys
            resp2 = await client.post(
                "/mcp",
                headers={
                    **MCP_HEADERS,
                    "baggage": "session.id=bag-only-sess,artifacts_dir=/secret/path",
                },
                json={
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "get_version_info",
                        "arguments": {},
                        "_meta": {
                            "baggage": "session.id=meta-bag-only,parent.session.id=parent-99,artifacts_dir=/tmp/nope",
                        },
                    },
                },
            )
            _parse_mcp_response(resp2)
            spans2 = exporter.get_finished_spans()
            assert spans2
            span2 = spans2[-1]
            assert span2.attributes.get("session.id") == "meta-bag-only"
            assert span2.attributes.get("parent.session.id") == "parent-99"
            assert "artifacts_dir" not in span2.attributes


@pytest.mark.anyio
async def test_tool_annotations_and_output_schema():
    """All tools must have complete ToolAnnotations, typed outputSchema, structuredContent, and zero session_id."""
    async with _isolated_asgi_client() as client:
        resp = await client.post(
            "/mcp",
            headers=MCP_HEADERS,
            json={"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}},
        )
        payload = _parse_mcp_response(resp)
        tools = payload["result"]["tools"]
        tool_names = {t["name"] for t in tools}
        assert tool_names == READ_ONLY_TOOLS | WRITE_TOOLS

        for tool in tools:
            name = tool["name"]
            props = tool["inputSchema"].get("properties", {})
            assert "session_id" not in props, f"{name} must not expose session_id"

            ann = tool.get("annotations")
            assert ann is not None, f"{name} missing ToolAnnotations"
            for hint in (
                "readOnlyHint",
                "destructiveHint",
                "idempotentHint",
                "openWorldHint",
            ):
                assert isinstance(ann.get(hint), bool), f"{name} missing {hint}"

            if name in READ_ONLY_TOOLS:
                assert ann["readOnlyHint"] is True
                assert ann["destructiveHint"] is False
                assert ann["openWorldHint"] is False
            else:
                assert ann["readOnlyHint"] is False
                assert ann["destructiveHint"] is False
                assert ann["openWorldHint"] is True
                if name == "add_tags":
                    assert ann["idempotentHint"] is True

            schema = tool.get("outputSchema")
            assert isinstance(schema, dict), f"{name} missing outputSchema"
            assert schema.get("type") == "object", f"{name} outputSchema must be object"
            assert schema.get(
                "properties"
            ), f"{name} outputSchema must have typed properties"

        # Verify structuredContent on tools/call
        call_resp = await client.post(
            "/mcp",
            headers=MCP_HEADERS,
            json={
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "get_version_info", "arguments": {}},
            },
        )
        call_payload = _parse_mcp_response(call_resp)
        result = call_payload["result"]
        assert result.get("isError") is False
        assert isinstance(result.get("structuredContent"), dict)
        assert "zotmcp" in result["structuredContent"]


@pytest.mark.anyio
async def test_tools_list_determinism_cache_and_instructions():
    """tools/list must be deterministically ordered with SEP-2549 cache metadata; instructions must be None."""
    async with _isolated_asgi_client() as client:
        init_resp = await client.post(
            "/mcp",
            headers=MCP_HEADERS,
            json={
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2026-07-28",
                    "capabilities": {},
                    "clientInfo": {"name": "test", "version": "1.0"},
                },
            },
        )
        init_payload = _parse_mcp_response(init_resp)
        assert init_payload["result"].get("instructions") is None

        list_resp_1 = await client.post(
            "/mcp",
            headers=MCP_HEADERS,
            json={"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}},
        )
        list_resp_2 = await client.post(
            "/mcp",
            headers=MCP_HEADERS,
            json={"jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {}},
        )
        p1 = _parse_mcp_response(list_resp_1)["result"]
        p2 = _parse_mcp_response(list_resp_2)["result"]

        names1 = [t["name"] for t in p1["tools"]]
        names2 = [t["name"] for t in p2["tools"]]
        assert names1 == sorted(names1)
        assert names1 == names2

        meta = p1.get("_meta", {})
        cache = meta.get("io.modelcontextprotocol/cache")
        assert isinstance(cache, dict), f"Missing SEP-2549 cache metadata in {meta}"
        assert isinstance(cache.get("ttlMs"), int) and cache["ttlMs"] > 0
        assert cache.get("cacheScope") in ("server", "session", "user", "global")


@pytest.mark.anyio
async def test_sep1303_error_handling_and_clean_stdout():
    """Validation errors return CallToolResult(isError=True), protocol errors use reserved codes, stdout stays clean."""
    stdout_buf = io.StringIO()
    with contextlib.redirect_stdout(stdout_buf):
        async with _isolated_asgi_client() as client:
            # Invalid tool arguments -> SEP-1303 CallToolResult(isError=True)
            bad_args_resp = await client.post(
                "/mcp",
                headers=MCP_HEADERS,
                json={
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {
                        "name": "search",
                        "arguments": {"query": "test", "search_mode": "invalid_mode"},
                    },
                },
            )
            bad_args_payload = _parse_mcp_response(bad_args_resp)
            assert bad_args_payload["result"]["isError"] is True

            # Unknown JSON-RPC method -> reserved JSON-RPC error code
            unknown_method_resp = await client.post(
                "/mcp",
                headers=MCP_HEADERS,
                json={
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "nonexistent/method",
                    "params": {},
                },
            )
            err_payload = _parse_mcp_response(unknown_method_resp)
            assert "error" in err_payload
            code = err_payload["error"]["code"]
            assert code in (-32600, -32601, -32602, -32603) or (
                -32099 <= code <= -32020
            )

    assert (
        stdout_buf.getvalue() == ""
    ), f"Unexpected stdout output: {stdout_buf.getvalue()!r}"
