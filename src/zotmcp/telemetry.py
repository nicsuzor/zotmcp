"""OpenTelemetry tracing configuration and stateless MCP correlation middleware."""

from __future__ import annotations

import json
import os
from collections.abc import Mapping
from dataclasses import dataclass
from typing import Any
from urllib.parse import unquote

from fastmcp.server.dependencies import get_http_headers
from fastmcp.server.middleware import CallNext, Middleware, MiddlewareContext
from opentelemetry import baggage, trace
from opentelemetry import context as otel_context
from opentelemetry.baggage.propagation import W3CBaggagePropagator
from opentelemetry.exporter.otlp.proto.http.trace_exporter import OTLPSpanExporter
from opentelemetry.sdk.resources import Resource
from opentelemetry.sdk.trace import ReadableSpan, Span, SpanProcessor, TracerProvider
from opentelemetry.sdk.trace.export import BatchSpanProcessor
from opentelemetry.trace.propagation.tracecontext import TraceContextTextMapPropagator

ALLOWED_BAGGAGE_KEYS: frozenset[str] = frozenset(
    {
        "session.id",
        "agent.id",
        "parent.session.id",
        "antigravity.google/conversation_id",
        "antigravity.google/root_conversation_id",
        "conversation_id",
        "root_conversation_id",
    }
)

_TRACE_CONTEXT_PROPAGATOR = TraceContextTextMapPropagator()
_BAGGAGE_PROPAGATOR = W3CBaggagePropagator()


@dataclass(frozen=True)
class OtlpEnvConfig:
    """Validated OTLP HTTP/protobuf exporter configuration from env vars."""

    endpoint: str
    protocol: str
    headers: dict[str, str]
    project_name: str


def build_otlp_config_from_env(
    env: Mapping[str, str] | None = None,
) -> OtlpEnvConfig:
    """Build and fail-fast validate OTLP HTTP/protobuf exporter configuration from env vars.

    Required environment variables:
        - GENAI_ENGINE_TRACE_ENDPOINT: HTTP(S) OTLP trace endpoint URL.
        - GENAI_ENGINE_TRACE_PROTOCOL: Must be ``http/protobuf``.
        - GENAI_ENGINE_API_KEY: Bearer token for OTLP ingestion.
        - PHOENIX_MCP_PROJECT: Project name attached as ``openinference.project.name``.

    Optional environment variables (must be paired if set):
        - CF_ACCESS_CLIENT_ID
        - CF_ACCESS_CLIENT_SECRET
    """
    source = os.environ if env is None else env

    endpoint = (source.get("GENAI_ENGINE_TRACE_ENDPOINT") or "").strip()
    if not endpoint or not endpoint.startswith(("http://", "https://")):
        raise ValueError(
            "GENAI_ENGINE_TRACE_ENDPOINT must be a non-empty http:// or https:// URL"
        )

    protocol = (source.get("GENAI_ENGINE_TRACE_PROTOCOL") or "").strip()
    if protocol != "http/protobuf":
        raise ValueError(
            f"GENAI_ENGINE_TRACE_PROTOCOL must be 'http/protobuf', got {protocol!r}"
        )

    api_key = (source.get("GENAI_ENGINE_API_KEY") or "").strip()
    if not api_key:
        raise ValueError("GENAI_ENGINE_API_KEY must be set and non-empty")

    project_name = (source.get("PHOENIX_MCP_PROJECT") or "").strip()
    if not project_name:
        raise ValueError("PHOENIX_MCP_PROJECT must be set and non-empty")

    headers: dict[str, str] = {"Authorization": f"Bearer {api_key}"}

    cf_id = (source.get("CF_ACCESS_CLIENT_ID") or "").strip()
    cf_secret = (source.get("CF_ACCESS_CLIENT_SECRET") or "").strip()
    if bool(cf_id) != bool(cf_secret):
        raise ValueError(
            "CF_ACCESS_CLIENT_ID and CF_ACCESS_CLIENT_SECRET must both be set together"
        )
    if cf_id and cf_secret:
        headers["CF-Access-Client-Id"] = cf_id
        headers["CF-Access-Client-Secret"] = cf_secret

    return OtlpEnvConfig(
        endpoint=endpoint,
        protocol=protocol,
        headers=headers,
        project_name=project_name,
    )


class AllowlistBaggageSpanProcessor(SpanProcessor):
    """Copies only allowlisted W3C baggage keys onto each started span."""

    def __init__(self, allowed_keys: frozenset[str] = ALLOWED_BAGGAGE_KEYS) -> None:
        self._allowed_keys = allowed_keys

    def on_start(
        self, span: Span, parent_context: otel_context.Context | None = None
    ) -> None:
        items = baggage.get_all(context=parent_context)
        for key, value in items.items():
            if key in self._allowed_keys and value is not None:
                span.set_attribute(key, str(value))

    def on_end(self, span: ReadableSpan) -> None:
        return None

    def shutdown(self) -> None:
        return None

    def force_flush(self, timeout_millis: int = 30000) -> bool:
        return True


def configure_tracing(
    env: Mapping[str, str] | None = None,
    *,
    require_otlp: bool = False,
) -> TracerProvider:
    """Configure OpenTelemetry TracerProvider with AllowlistBaggageSpanProcessor.

    If any ``GENAI_ENGINE_*`` or ``PHOENIX_MCP_PROJECT`` env var is set (or
    ``require_otlp=True``), validates all required OTLP env vars fail-fast and
    wires an ``OTLPSpanExporter`` over HTTP/protobuf.
    """
    source = os.environ if env is None else env
    has_otlp_env = any(
        (source.get(k) or "").strip()
        for k in (
            "GENAI_ENGINE_TRACE_ENDPOINT",
            "GENAI_ENGINE_TRACE_PROTOCOL",
            "GENAI_ENGINE_API_KEY",
            "PHOENIX_MCP_PROJECT",
        )
    )

    if require_otlp or has_otlp_env:
        cfg = build_otlp_config_from_env(source)
        resource = Resource.create(
            {
                "service.name": "zotmcp",
                "openinference.project.name": cfg.project_name,
            }
        )
        provider = TracerProvider(resource=resource)
        provider.add_span_processor(AllowlistBaggageSpanProcessor())
        provider.add_span_processor(
            BatchSpanProcessor(
                OTLPSpanExporter(endpoint=cfg.endpoint, headers=cfg.headers)
            )
        )
        trace.set_tracer_provider(provider)
        return provider

    existing = trace.get_tracer_provider()
    if isinstance(existing, TracerProvider):
        return existing

    provider = TracerProvider(resource=Resource.create({"service.name": "zotmcp"}))
    provider.add_span_processor(AllowlistBaggageSpanProcessor())
    trace.set_tracer_provider(provider)
    return provider


def _extract_meta_dict(context: MiddlewareContext[Any]) -> dict[str, Any]:
    """Extract raw ``_meta`` dict from the MCP message or request context."""
    meta_obj = getattr(context.message, "meta", None)
    if meta_obj is None and context.fastmcp_context is not None:
        req_ctx = context.fastmcp_context.request_context
        if req_ctx is not None:
            meta_obj = getattr(req_ctx, "meta", None)
    if meta_obj is None:
        return {}
    if isinstance(meta_obj, dict):
        return dict(meta_obj)
    if hasattr(meta_obj, "model_dump"):
        dumped = meta_obj.model_dump(by_alias=True, exclude_none=True)
        extra = getattr(meta_obj, "model_extra", None)
        if isinstance(extra, dict):
            dumped.update(extra)
        return dumped
    return {}


def _apply_baggage_string(
    raw_baggage: str, ctx: otel_context.Context
) -> otel_context.Context:
    """Parse W3C baggage string (including slash-namespaced keys) into OTel baggage."""
    ctx = _BAGGAGE_PROPAGATOR.extract(carrier={"baggage": raw_baggage}, context=ctx)
    existing = baggage.get_all(context=ctx)
    for member in raw_baggage.split(","):
        member = member.strip()
        if not member or "=" not in member:
            continue
        kv = member.split(";", 1)[0]
        key, _, val = kv.partition("=")
        key = unquote(key.strip())
        val = unquote(val.strip())
        if key and key not in existing:
            ctx = baggage.set_baggage(key, val, context=ctx)
    return ctx


def _extract_otel_context(
    meta: Mapping[str, Any], headers: Mapping[str, str]
) -> otel_context.Context:
    """Extract W3C traceparent, tracestate, and baggage with _meta > HTTP precedence."""
    ctx = otel_context.Context()

    trace_carrier: dict[str, str] = {}
    if isinstance(meta.get("traceparent"), str) and meta["traceparent"]:
        trace_carrier["traceparent"] = meta["traceparent"]
        if isinstance(meta.get("tracestate"), str) and meta["tracestate"]:
            trace_carrier["tracestate"] = meta["tracestate"]
    elif headers.get("traceparent"):
        trace_carrier["traceparent"] = headers["traceparent"]
        if headers.get("tracestate"):
            trace_carrier["tracestate"] = headers["tracestate"]

    if trace_carrier:
        ctx = _TRACE_CONTEXT_PROPAGATOR.extract(carrier=trace_carrier, context=ctx)

    # Extract baggage even when traceparent is absent; _meta overrides HTTP headers.
    meta_baggage = meta.get("baggage")
    if isinstance(meta_baggage, str) and meta_baggage:
        ctx = _apply_baggage_string(meta_baggage, ctx)
    elif isinstance(meta_baggage, Mapping):
        for k, v in meta_baggage.items():
            if v is not None:
                ctx = baggage.set_baggage(str(k), str(v), context=ctx)
    elif headers.get("baggage"):
        ctx = _apply_baggage_string(headers["baggage"], ctx)

    # Also allow direct allowlisted correlation keys in _meta when not in baggage string.
    existing_baggage = baggage.get_all(context=ctx)
    for key in ALLOWED_BAGGAGE_KEYS:
        if key not in existing_baggage and meta.get(key) is not None:
            ctx = baggage.set_baggage(key, str(meta[key]), context=ctx)

    return ctx


class StatelessMcpMiddleware(Middleware):
    """Extracts SEP-414 _meta and W3C HTTP trace/baggage headers onto server spans."""

    async def on_request(
        self, context: MiddlewareContext[Any], call_next: CallNext[Any, Any]
    ) -> Any:
        headers = get_http_headers(include_all=True)
        meta = _extract_meta_dict(context)
        extracted_ctx = _extract_otel_context(meta, headers)

        token = otel_context.attach(extracted_ctx)
        try:
            tracer = trace.get_tracer("zotmcp.mcp")
            method = context.method or "mcp.request"
            span_name = f"mcp.{method}"
            with tracer.start_as_current_span(
                span_name, kind=trace.SpanKind.SERVER
            ) as span:
                span.set_attribute("mcp.method.name", method)
                tool_name = getattr(context.message, "name", None)
                if isinstance(tool_name, str) and tool_name:
                    span.set_attribute("mcp.tool.name", tool_name)

                client_info = meta.get("io.modelcontextprotocol/clientInfo")
                if isinstance(client_info, Mapping):
                    if client_info.get("name"):
                        span.set_attribute("mcp.client.name", str(client_info["name"]))
                    if client_info.get("version"):
                        span.set_attribute(
                            "mcp.client.version", str(client_info["version"])
                        )
                    span.set_attribute(
                        "io.modelcontextprotocol/clientInfo",
                        json.dumps(dict(client_info), sort_keys=True),
                    )
                elif isinstance(client_info, str) and client_info:
                    span.set_attribute(
                        "io.modelcontextprotocol/clientInfo", client_info
                    )

                return await call_next(context)
        finally:
            otel_context.detach(token)
