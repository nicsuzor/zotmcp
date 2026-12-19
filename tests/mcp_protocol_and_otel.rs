//! Hermetic AC2 + AC3 integration tests for MCP `2026-07-28`, `SEP-2243`, `SEP-2549`,
//! `SEP-1303`, `SEP-2663`, Draft 2020-12 schema validation, and Stage 3 OpenTelemetry.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use axum::http::HeaderMap;
use axum::routing::post;
use axum::Router;
use chrono::Utc;
use opentelemetry::trace::{SpanKind, Status};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SpanData};
use serde_json::{json, Value};

use zotmcp::config::{AppConfig, LibraryProfile, LibraryType, ZoteroMode};
use zotmcp::db::{Database, ItemRecord, McpTaskRecord, NewChunk};
use zotmcp::embedder::{Embedder, GeminiEmbedder};
use zotmcp::mcp::{router, router_with_service, McpService, ToolDispatchFn};
use zotmcp::telemetry::TelemetryRuntime;
use zotmcp::tools::AppState;
use zotmcp::vectors::VectorStore;

fn build_test_state(
    exporter: InMemorySpanExporter,
    embedder: Option<Arc<dyn Embedder>>,
    vector_dim: usize,
) -> AppState {
    let mut profiles = BTreeMap::new();
    let profile = LibraryProfile {
        name: "default".to_string(),
        mode: ZoteroMode::Offline,
        library_type: LibraryType::Group,
        library_id: "1".to_string(),
        api_key: None,
        api_base: "http://127.0.0.1:9".to_string(),
        stream_url: "ws://127.0.0.1:9".to_string(),
        local_url: "http://127.0.0.1:9/api".to_string(),
        db_path: PathBuf::from(":memory:"),
        vectors_path: PathBuf::from(":memory:"),
        allow_delete: false,
        sync_writeback_fulltext: false,
    };
    profiles.insert("default".to_string(), profile.clone());
    let base_cfg = AppConfig::from_lookup(|_| None).unwrap();
    let config = AppConfig {
        default_profile: "default".to_string(),
        profiles,
        upstream: base_cfg.upstream,
        embedder: base_cfg.embedder,
        reranker: base_cfg.reranker,
        require_otlp: false,
    };
    AppState::for_tests(
        config,
        profile,
        Database::open_in_memory().unwrap(),
        Arc::new(RwLock::new(VectorStore::in_memory(vector_dim).unwrap())),
        embedder,
        None,
        Arc::new(AtomicBool::new(false)),
        TelemetryRuntime::for_tests(exporter, Some("zotmcp-hermetic")),
    )
}

fn assert_no_untyped_object_bags(schema: &Value, path: &str) {
    match schema {
        Value::Object(map) => {
            let is_obj_type = map.get("type").is_some_and(|t| {
                t == "object"
                    || t.as_array()
                        .is_some_and(|arr| arr.iter().any(|item| item == "object"))
            });
            if is_obj_type {
                assert!(
                    map.get("properties").is_some_and(Value::is_object),
                    "untyped object bag at {path}: {schema}"
                );
                assert_eq!(
                    map.get("additionalProperties"),
                    Some(&json!(false)),
                    "outputSchema object must set additionalProperties: false at {path}"
                );
            }
            for (k, v) in map {
                assert_no_untyped_object_bags(v, &format!("{path}.{k}"));
            }
        }
        Value::Array(arr) => {
            for (idx, item) in arr.iter().enumerate() {
                assert_no_untyped_object_bags(item, &format!("{path}[{idx}]"));
            }
        }
        _ => {}
    }
}

async fn spawn_http_router(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

async fn post_mcp(
    client: &reqwest::Client,
    base: &str,
    headers: &[(&str, &str)],
    body: Value,
) -> (reqwest::StatusCode, HeaderMap, Value) {
    let mut req = client.post(format!("{base}/mcp")).json(&body);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = req.send().await.unwrap();
    let status = resp.status();
    let resp_headers = resp.headers().clone();
    let bytes = resp.bytes().await.unwrap();
    let val = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, resp_headers, val)
}

fn span_attr_str<'a>(span: &'a SpanData, key: &str) -> Option<&'a str> {
    span.attributes.iter().find_map(|kv| {
        if kv.key.as_str() == key {
            match &kv.value {
                opentelemetry::Value::String(s) => Some(s.as_str()),
                _ => None,
            }
        } else {
            None
        }
    })
}

fn span_attr_bool(span: &SpanData, key: &str) -> Option<bool> {
    span.attributes.iter().find_map(|kv| {
        if kv.key.as_str() == key {
            match kv.value {
                opentelemetry::Value::Bool(b) => Some(b),
                _ => None,
            }
        } else {
            None
        }
    })
}

fn assert_instructions_omitted_or_non_empty(result: &Value, context: &str) {
    let obj = result
        .as_object()
        .unwrap_or_else(|| panic!("{context}: result must be a JSON object"));
    assert_ne!(
        obj.get("instructions"),
        Some(&Value::Null),
        "{context}: instructions must never be null"
    );
    match obj.get("instructions") {
        None => {}
        Some(Value::String(s)) if !s.is_empty() => {}
        Some(other) => {
            panic!("{context}: instructions must be absent or a non-empty string, got {other}")
        }
    }
}

#[tokio::test]
async fn http_discover_dual_era_initialize_and_sep2549_caching() {
    let exporter = InMemorySpanExporter::default();
    let state = build_test_state(exporter, None, 16);
    let base = spawn_http_router(router(state)).await;
    let client = reqwest::Client::new();

    // GET /healthz
    let health = client.get(format!("{base}/healthz")).send().await.unwrap();
    assert_eq!(health.status(), 200);
    let health_json: Value = health.json().await.unwrap();
    assert_eq!(health_json["status"], "ok");
    assert_eq!(health_json["version"], env!("CARGO_PKG_VERSION"));

    // server/discover with SEP-2549 + alphabetical OnceLock tools + no null instructions
    let (status, hdrs, disc1) = post_mcp(
        &client,
        &base,
        &[],
        json!({"jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {}}),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        hdrs.get("Mcp-Protocol-Version")
            .and_then(|v| v.to_str().ok()),
        Some("2026-07-28")
    );
    let res1 = disc1["result"].as_object().unwrap();
    assert_eq!(res1.get("resultType"), Some(&json!("complete")));
    assert_eq!(res1.get("protocolVersion"), Some(&json!("2026-07-28")));
    assert_eq!(
        res1.get("serverInfo"),
        Some(&json!({"name": "zotmcp", "version": env!("CARGO_PKG_VERSION")}))
    );
    assert_instructions_omitted_or_non_empty(&disc1["result"], "server/discover");
    assert_eq!(
        res1.get("instructions"),
        Some(&json!(zotmcp::mcp::SERVER_INSTRUCTIONS))
    );
    assert_eq!(
        res1.get("capabilities"),
        Some(&json!({
            "tools": { "listChanged": false },
            "prompts": { "listChanged": false },
            "extensions": { "io.modelcontextprotocol/tasks": {} }
        }))
    );
    assert_eq!(res1.get("prompts"), Some(&json!([])));
    assert_eq!(res1.get("ttlMs"), Some(&json!(300_000)));
    assert_eq!(res1.get("cacheScope"), Some(&json!("public")));

    let tools1 = res1.get("tools").and_then(Value::as_array).unwrap();
    assert_eq!(tools1.len(), 10);
    let tool_names: Vec<&str> = tools1.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        tool_names,
        vec![
            "add_note",
            "attach_pdf",
            "get_item",
            "ingest_work",
            "library_status",
            "list_collections",
            "query_openalex",
            "read_fulltext",
            "search_library",
            "update_item",
        ]
    );

    let expected_annotations = |name: &str| -> Value {
        match name {
            "search_library" | "get_item" | "read_fulltext" | "list_collections"
            | "library_status" => json!({
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            }),
            "query_openalex" => json!({
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": true
            }),
            "add_note" | "update_item" => json!({
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": false
            }),
            "attach_pdf" | "ingest_work" => json!({
                "readOnlyHint": false,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": true
            }),
            other => panic!("unexpected tool {other}"),
        }
    };

    for tool in tools1 {
        let name = tool["name"].as_str().unwrap();
        assert_eq!(
            tool["annotations"],
            expected_annotations(name),
            "annotations mismatch for tool '{name}'"
        );
        let in_schema = &tool["inputSchema"];
        assert_eq!(in_schema["additionalProperties"], json!(false));
        jsonschema::draft202012::new(in_schema)
            .unwrap_or_else(|e| panic!("invalid Draft 2020-12 inputSchema for {name}: {e}"));

        let out_schema = &tool["outputSchema"];
        assert!(
            out_schema.is_object(),
            "missing outputSchema for tool '{name}'"
        );
        assert_no_untyped_object_bags(out_schema, &format!("{name}.outputSchema"));
        jsonschema::draft202012::new(out_schema)
            .unwrap_or_else(|e| panic!("invalid Draft 2020-12 outputSchema for {name}: {e}"));
    }

    let serialized_tools_bytes = serde_json::to_vec(&disc1["result"]["tools"]).unwrap().len();
    println!("10-tool serialized schema size: {serialized_tools_bytes} bytes");
    assert!(
        (10_000..=16_384).contains(&serialized_tools_bytes),
        "expected ~14 KB (10000..=16384 bytes) total 10-tool schema size, got {serialized_tools_bytes} bytes"
    );

    let (_, _, disc2) = post_mcp(
        &client,
        &base,
        &[],
        json!({"jsonrpc": "2.0", "id": 2, "method": "server/discover"}),
    )
    .await;
    assert_eq!(disc1["result"]["tools"], disc2["result"]["tools"]);

    // Dual-era initialize across 2026-07-28, 2025-11-25, and 2025-06-18
    for (idx, ver) in ["2026-07-28", "2025-11-25", "2025-06-18"]
        .into_iter()
        .enumerate()
    {
        let (st, h, body) = post_mcp(
            &client,
            &base,
            &[],
            json!({
                "jsonrpc": "2.0",
                "id": 10 + idx,
                "method": "initialize",
                "params": { "protocolVersion": ver }
            }),
        )
        .await;
        assert_eq!(st, 200);
        assert_eq!(
            h.get("Mcp-Protocol-Version").and_then(|v| v.to_str().ok()),
            Some(ver)
        );
        assert_eq!(body["result"]["protocolVersion"], ver);
        assert_instructions_omitted_or_non_empty(&body["result"], &format!("initialize ({ver})"));
        assert_eq!(
            body["result"]["instructions"],
            json!(zotmcp::mcp::SERVER_INSTRUCTIONS)
        );
        assert_eq!(
            body["result"]["capabilities"]["extensions"]["io.modelcontextprotocol/tasks"],
            json!({})
        );
    }

    // notifications/initialized emits 202 Accepted with empty body
    let (notif_status, _, notif_body) = post_mcp(
        &client,
        &base,
        &[],
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .await;
    assert_eq!(notif_status, 202);
    assert_eq!(notif_body, Value::Null);

    // tools/list & prompts/list carry SEP-2549 ttlMs + cacheScope
    let (_, _, tools_list) = post_mcp(
        &client,
        &base,
        &[],
        json!({"jsonrpc": "2.0", "id": 20, "method": "tools/list"}),
    )
    .await;
    assert_eq!(tools_list["result"]["resultType"], "complete");
    assert_eq!(tools_list["result"]["ttlMs"], 300_000);
    assert_eq!(tools_list["result"]["cacheScope"], "public");
    assert_eq!(tools_list["result"]["tools"], disc1["result"]["tools"]);

    let (_, _, prompts_list) = post_mcp(
        &client,
        &base,
        &[],
        json!({"jsonrpc": "2.0", "id": 21, "method": "prompts/list"}),
    )
    .await;
    assert_eq!(prompts_list["result"]["resultType"], "complete");
    assert_eq!(prompts_list["result"]["prompts"], json!([]));
    assert_eq!(prompts_list["result"]["ttlMs"], 300_000);
    assert_eq!(prompts_list["result"]["cacheScope"], "public");
}

#[tokio::test]
async fn sep2243_header_validation_rejects_mismatches_with_minus_32010() {
    let exporter = InMemorySpanExporter::default();
    let state = build_test_state(exporter, None, 16);
    let base = spawn_http_router(router(state)).await;
    let client = reqwest::Client::new();

    // Unsupported Mcp-Protocol-Version -> -32010
    let (_, _, bad_ver) = post_mcp(
        &client,
        &base,
        &[("Mcp-Protocol-Version", "2024-11-05")],
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
    )
    .await;
    assert_eq!(bad_ver["error"]["code"], -32010);

    // Mismatched Mcp-Protocol-Version vs initialize params.protocolVersion -> -32010
    let (_, _, init_mismatch) = post_mcp(
        &client,
        &base,
        &[("Mcp-Protocol-Version", "2025-11-25")],
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "initialize",
            "params": { "protocolVersion": "2026-07-28" }
        }),
    )
    .await;
    assert_eq!(init_mismatch["error"]["code"], -32010);

    // Case-sensitive Mcp-Method mismatches -> -32010
    let (_, _, upper_method) = post_mcp(
        &client,
        &base,
        &[("Mcp-Method", "TOOLS/CALL")],
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "library_status", "arguments": {} }
        }),
    )
    .await;
    assert_eq!(upper_method["error"]["code"], -32010);

    let (_, _, wrong_method) = post_mcp(
        &client,
        &base,
        &[("Mcp-Method", "tools/list")],
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "library_status", "arguments": {} }
        }),
    )
    .await;
    assert_eq!(wrong_method["error"]["code"], -32010);

    // Case-sensitive Mcp-Name mismatch on tools/call -> -32010
    let (_, _, bad_tool_name) = post_mcp(
        &client,
        &base,
        &[("Mcp-Name", "Library_Status")],
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "library_status", "arguments": {} }
        }),
    )
    .await;
    assert_eq!(bad_tool_name["error"]["code"], -32010);

    // Case-sensitive Mcp-Name mismatch on tasks/get|cancel|result|update -> -32010
    for (idx, method) in ["tasks/get", "tasks/cancel", "tasks/result", "tasks/update"]
        .into_iter()
        .enumerate()
    {
        let (_, _, bad_task_hdr) = post_mcp(
            &client,
            &base,
            &[("Mcp-Method", method), ("Mcp-Name", "TASK-WRONG")],
            json!({
                "jsonrpc": "2.0",
                "id": 10 + idx,
                "method": method,
                "params": { "taskId": "task-real" }
            }),
        )
        .await;
        assert_eq!(
            bad_task_hdr["error"]["code"], -32010,
            "expected -32010 for {method}"
        );
    }

    // Valid exact SEP-2243 headers succeed and echo Mcp-Protocol-Version
    let (st, hdrs, ok_resp) = post_mcp(
        &client,
        &base,
        &[
            ("Mcp-Protocol-Version", "2025-11-25"),
            ("Mcp-Method", "tools/call"),
            ("Mcp-Name", "library_status"),
        ],
        json!({
            "jsonrpc": "2.0",
            "id": 20,
            "method": "tools/call",
            "params": { "name": "library_status", "arguments": {} }
        }),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(
        hdrs.get("Mcp-Protocol-Version")
            .and_then(|v| v.to_str().ok()),
        Some("2025-11-25")
    );
    assert_eq!(ok_resp["result"]["isError"], false);
}

#[tokio::test]
async fn gateway_key_stripping_draft_2020_12_input_and_output_validation() {
    let exporter = InMemorySpanExporter::default();
    let state = build_test_state(exporter.clone(), None, 16);
    let base = spawn_http_router(router(state.clone())).await;
    let client = reqwest::Client::new();

    // Gateway keys (_session, _meta, _client, _baggage_session_id) are stripped before schema check
    let (_, _, ok_stripped) = post_mcp(
        &client,
        &base,
        &[],
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "library_status",
                "arguments": {
                    "_session": { "session_id": "sess-strip" },
                    "_meta": { "traceparent": "00-11111111111111111111111111111111-2222222222222222-01" },
                    "_client": { "name": "gateway", "version": "1.0" },
                    "_baggage_session_id": "bs-strip"
                }
            }
        }),
    )
    .await;
    assert_eq!(ok_stripped["result"]["isError"], false);
    assert!(ok_stripped["result"]["structuredContent"]
        .get("x-fastmcp-wrap-result")
        .is_none());

    // additionalProperties: false rejects unknown fields with SEP-1303 isError: true + Status::Error
    let (_, _, bad_extra) = post_mcp(
        &client,
        &base,
        &[],
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "library_status",
                "arguments": {
                    "_session": { "session_id": "sess-bad" },
                    "unexpected_arg": 42
                }
            }
        }),
    )
    .await;
    assert_eq!(bad_extra["result"]["isError"], true);
    assert!(bad_extra["result"]["content"].is_array());
    assert!(bad_extra["result"]["structuredContent"]["error"].is_string());

    // Unknown tool returns isError: true and marks span error
    let (_, _, unknown_tool) = post_mcp(
        &client,
        &base,
        &[],
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "nonexistent_tool", "arguments": {} }
        }),
    )
    .await;
    assert_eq!(unknown_tool["result"]["isError"], true);

    state.telemetry.force_flush().unwrap();
    let spans = exporter.get_finished_spans().unwrap();
    assert_eq!(spans.len(), 3);
    assert_eq!(spans[0].status, Status::Ok);
    assert_eq!(span_attr_str(&spans[0], "session.id"), Some("sess-strip"));
    assert!(matches!(spans[1].status, Status::Error { .. }));
    assert_eq!(spans[2].name, "tools/call nonexistent_tool");
    assert!(matches!(spans[2].status, Status::Error { .. }));

    // Custom tool service verifying Draft 2020-12 outputSchema validation & x-fastmcp-wrap-result rejection
    let exporter2 = InMemorySpanExporter::default();
    let state2 = build_test_state(exporter2.clone(), None, 16);
    let raw_tools = json!([{
        "name": "strict_counter",
        "description": "Test tool with strict Draft 2020-12 input and output schemas",
        "inputSchema": {
            "type": "object",
            "properties": { "mode": { "type": "string" } },
            "required": ["mode"],
            "additionalProperties": false
        },
        "outputSchema": {
            "type": "object",
            "properties": { "count": { "type": "integer" } },
            "required": ["count"],
            "additionalProperties": false
        }
    }]);
    let dispatcher: ToolDispatchFn = Arc::new(|_st, _name, args, _cx| {
        let mode = args["mode"].as_str().unwrap_or("").to_string();
        Box::pin(async move {
            match mode.as_str() {
                "good" => Ok(json!({"count": 7})),
                "wrapped" => Ok(json!({"x-fastmcp-wrap-result": true, "count": 7})),
                _ => Ok(json!({"wrong_field": "bad"})),
            }
        })
    });
    let svc = McpService::with_custom_tools(state2.clone(), raw_tools, dispatcher).unwrap();
    let base2 = spawn_http_router(router_with_service(svc)).await;

    let (_, _, out_ok) = post_mcp(
        &client,
        &base2,
        &[],
        json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"strict_counter","arguments":{"mode":"good"}}}),
    )
    .await;
    assert_eq!(out_ok["result"]["isError"], false);
    assert_eq!(out_ok["result"]["structuredContent"]["count"], 7);

    let (_, _, out_wrapped) = post_mcp(
        &client,
        &base2,
        &[],
        json!({"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"strict_counter","arguments":{"mode":"wrapped"}}}),
    )
    .await;
    assert_eq!(out_wrapped["result"]["isError"], true);

    let (_, _, out_bad) = post_mcp(
        &client,
        &base2,
        &[],
        json!({"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"strict_counter","arguments":{"mode":"bad"}}}),
    )
    .await;
    assert_eq!(out_bad["result"]["isError"], true);

    state2.telemetry.force_flush().unwrap();
    let spans2 = exporter2.get_finished_spans().unwrap();
    assert_eq!(spans2.len(), 3);
    assert_eq!(spans2[0].status, Status::Ok);
    assert!(matches!(spans2[1].status, Status::Error { .. }));
    assert!(matches!(spans2[2].status, Status::Error { .. }));
}

#[tokio::test]
async fn sep2663_sqlite_tasks_lifecycle_capabilities_adaptive_polling_and_cancel() {
    // Local slow Gemini mock server so `search_library` stays `working` until cancelled.
    let slow_app = Router::new().route(
        "/models/gemini-embedding-2:embedContent",
        post(|| async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            axum::Json(json!({"embedding": {"values": [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]}}))
        }),
    );
    let slow_base = spawn_http_router(slow_app).await;

    let exporter = InMemorySpanExporter::default();
    let http = zotmcp::telemetry::TracedHttpClient::new(None).unwrap();
    let embedder: Arc<dyn Embedder> = Arc::new(GeminiEmbedder::new(
        http,
        "test-key",
        &slow_base,
        "gemini-embedding-2",
        8,
    ));
    let state = build_test_state(exporter, Some(embedder), 8);

    // Seed one item + vector so `search_library` invokes the slow embedder
    state
        .db
        .upsert_item(&ItemRecord {
            item_key: "IT_SLOW".to_string(),
            library_id: "1".to_string(),
            parent_item_key: None,
            item_type: "journalArticle".to_string(),
            title: "Cancelable Task Paper".to_string(),
            creators: "Ada".to_string(),
            year: Some(2025),
            date_raw: Some("2025".to_string()),
            doi: None,
            citation_key: "ada2025".to_string(),
            abstract_text: "Async task cancellation".to_string(),
            url: None,
            extra: None,
            bib_csl: None,
            status: "complete".to_string(),
            indexed_pages: 1,
            total_pages: 1,
            indexed_chars: 20,
            version: 1,
            raw_json: "{}".to_string(),
            tags: Vec::new(),
            collections: Vec::new(),
        })
        .unwrap();
    let (_, chunks) = state
        .db
        .replace_chunks(
            "IT_SLOW",
            "ATT_S",
            &[NewChunk {
                item_key: "IT_SLOW".to_string(),
                attachment_key: "ATT_S".to_string(),
                chunk_index: 0,
                page_num: Some(1),
                section: None,
                header: "[Cancelable]".to_string(),
                content: "Async task cancellation test chunk".to_string(),
                deep_link: None,
                token_count: 5,
            }],
        )
        .unwrap();
    state
        .vectors
        .write()
        .unwrap()
        .append_batch(&[(chunks[0].id, vec![1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0])])
        .unwrap();

    let base = spawn_http_router(router(state.clone())).await;
    let client = reqwest::Client::new();

    // Missing extensions["io.modelcontextprotocol/tasks"] in clientCapabilities -> -32021
    let (_, _, missing_cap) = post_mcp(
        &client,
        &base,
        &[],
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "library_status",
                "arguments": {},
                "task": {},
                "_meta": { "io.modelcontextprotocol/clientCapabilities": {} }
            }
        }),
    )
    .await;
    assert_eq!(missing_cap["error"]["code"], -32021);
    assert_eq!(
        missing_cap["error"]["data"]["requiredCapabilities"]["extensions"]
            ["io.modelcontextprotocol/tasks"],
        json!({})
    );

    // Task creation via params.task + valid clientCapabilities
    let (_, _, created) = post_mcp(
        &client,
        &base,
        &[],
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "library_status",
                "arguments": {},
                "task": {},
                "_meta": {
                    "io.modelcontextprotocol/clientCapabilities": {
                        "extensions": { "io.modelcontextprotocol/tasks": {} }
                    }
                }
            }
        }),
    )
    .await;
    let task_id = created["result"]["taskId"].as_str().unwrap().to_string();
    assert_eq!(created["result"]["resultType"], "task");
    assert_eq!(created["result"]["status"], "working");
    assert_eq!(created["result"]["ttlMs"], 4_200_000);
    assert_eq!(created["result"]["pollIntervalMs"], 3_000);
    assert!(created["result"]["createdAt"].is_string());
    assert!(created["result"]["lastUpdatedAt"].is_string());

    // Poll tasks/get until completed
    let mut completed_get = Value::Null;
    for _ in 0..40 {
        let (_, _, get_resp) = post_mcp(
            &client,
            &base,
            &[("Mcp-Name", &task_id)],
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tasks/get",
                "params": { "taskId": task_id }
            }),
        )
        .await;
        if get_resp["result"]["status"] == "completed" {
            completed_get = get_resp;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(completed_get["result"]["status"], "completed");
    assert_eq!(completed_get["result"]["pollIntervalMs"], 3_000);
    assert_eq!(completed_get["result"]["result"]["isError"], false);

    // tasks/result returns CallToolResult
    let (_, _, task_res) = post_mcp(
        &client,
        &base,
        &[("Mcp-Name", &task_id)],
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tasks/result",
            "params": { "taskId": task_id }
        }),
    )
    .await;
    assert_eq!(task_res["result"]["isError"], false);
    assert_eq!(
        task_res["result"]["structuredContent"]["profile"],
        "default"
    );

    // Slow task created via _meta["io.modelcontextprotocol/task"] == true and cancelled via tasks/cancel
    let (_, _, slow_created) = post_mcp(
        &client,
        &base,
        &[],
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "search_library",
                "arguments": { "query": "cancelable" },
                "_meta": { "io.modelcontextprotocol/task": true }
            }
        }),
    )
    .await;
    let slow_id = slow_created["result"]["taskId"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(slow_created["result"]["status"], "working");

    let (_, _, list_resp) = post_mcp(
        &client,
        &base,
        &[],
        json!({"jsonrpc": "2.0", "id": 6, "method": "tasks/list", "params": {"limit": 10}}),
    )
    .await;
    let listed = list_resp["result"]["tasks"].as_array().unwrap();
    assert!(listed.iter().any(|t| t["taskId"] == task_id));
    assert!(listed.iter().any(|t| t["taskId"] == slow_id));

    let (_, _, cancel_resp) = post_mcp(
        &client,
        &base,
        &[("Mcp-Name", &slow_id)],
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tasks/cancel",
            "params": { "taskId": slow_id }
        }),
    )
    .await;
    assert_eq!(cancel_resp["result"]["status"], "cancelled");
    assert_eq!(
        state.db.get_mcp_task(&slow_id).unwrap().unwrap().status,
        "cancelled"
    );

    // tasks/update updates statusMessage
    let (_, _, upd_resp) = post_mcp(
        &client,
        &base,
        &[("Mcp-Name", &task_id)],
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tasks/update",
            "params": { "taskId": task_id, "statusMessage": "Audited" }
        }),
    )
    .await;
    assert_eq!(upd_resp["result"]["statusMessage"], "Audited");

    // Adaptive pollIntervalMs == 10000 once task age > 60s, and -32602 on expired/unknown taskId
    let aged_created = (Utc::now() - chrono::Duration::seconds(120)).to_rfc3339();
    state
        .db
        .upsert_mcp_task(&McpTaskRecord {
            task_id: "aged-task".to_string(),
            status: "working".to_string(),
            status_message: Some("still running".to_string()),
            tool_name: "sync".to_string(),
            request_json: "{}".to_string(),
            result_json: None,
            created_at: aged_created.clone(),
            updated_at: aged_created.clone(),
            ttl_ms: Some(4_200_000),
            poll_interval_ms: Some(3_000),
        })
        .unwrap();

    let (_, _, aged_get) = post_mcp(
        &client,
        &base,
        &[],
        json!({"jsonrpc":"2.0","id":9,"method":"tasks/get","params":{"taskId":"aged-task"}}),
    )
    .await;
    assert_eq!(aged_get["result"]["pollIntervalMs"], 10_000);

    let expired_created = (Utc::now() - chrono::Duration::seconds(30)).to_rfc3339();
    state
        .db
        .upsert_mcp_task(&McpTaskRecord {
            task_id: "expired-task".to_string(),
            status: "working".to_string(),
            status_message: None,
            tool_name: "sync".to_string(),
            request_json: "{}".to_string(),
            result_json: None,
            created_at: expired_created.clone(),
            updated_at: expired_created,
            ttl_ms: Some(1_000),
            poll_interval_ms: Some(3_000),
        })
        .unwrap();

    for (idx, bad_id) in ["missing-task", "expired-task"].into_iter().enumerate() {
        let (_, _, err_get) = post_mcp(
            &client,
            &base,
            &[],
            json!({"jsonrpc":"2.0","id":30 + idx,"method":"tasks/get","params":{"taskId":bad_id}}),
        )
        .await;
        assert_eq!(err_get["error"]["code"], -32602);

        let (_, _, err_cancel) = post_mcp(
            &client,
            &base,
            &[],
            json!({"jsonrpc":"2.0","id":40 + idx,"method":"tasks/cancel","params":{"taskId":bad_id}}),
        )
        .await;
        assert_eq!(err_cancel["error"]["code"], -32602);

        let (_, _, err_res) = post_mcp(
            &client,
            &base,
            &[],
            json!({"jsonrpc":"2.0","id":50 + idx,"method":"tasks/result","params":{"taskId":bad_id}}),
        )
        .await;
        assert_eq!(err_res["error"]["code"], -32602);
    }

    // tasks/result on a cancelled task returns error
    let (_, _, cancelled_res) = post_mcp(
        &client,
        &base,
        &[],
        json!({"jsonrpc":"2.0","id":60,"method":"tasks/result","params":{"taskId":slow_id}}),
    )
    .await;
    assert_eq!(cancelled_res["error"]["code"], -32000);
}

#[tokio::test]
async fn otel_stage3_sampling_precedence_baggage_truncation_and_child_http_spans() {
    let observed_traceparents: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let obs_clone = observed_traceparents.clone();
    let mock_gemini = Router::new().route(
        "/models/gemini-embedding-2:embedContent",
        post(move |headers: HeaderMap| {
            let obs = obs_clone.clone();
            async move {
                if let Some(tp) = headers.get("traceparent").and_then(|v| v.to_str().ok()) {
                    obs.lock().unwrap().push(tp.to_string());
                }
                axum::Json(json!({
                    "embedding": { "values": [0.9, 0.1, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0] }
                }))
            }
        }),
    );
    let gemini_base = spawn_http_router(mock_gemini).await;

    let exporter = InMemorySpanExporter::default();
    let runtime = TelemetryRuntime::for_tests(exporter.clone(), Some("zotmcp-stage3"));
    let traced_http = zotmcp::telemetry::TracedHttpClient::new(Some(&runtime)).unwrap();
    let embedder: Arc<dyn Embedder> = Arc::new(GeminiEmbedder::new(
        traced_http,
        "gk",
        &gemini_base,
        "gemini-embedding-2",
        8,
    ));
    let mut state = build_test_state(exporter.clone(), Some(embedder), 8);
    state.telemetry = runtime.clone();

    // Seed an item with > 8 KB bib_csl so search_library output triggers structured truncation
    let huge_bib = format!("<div>{}</div>", "platform governance ".repeat(600));
    state
        .db
        .upsert_item(&ItemRecord {
            item_key: "BIG1".to_string(),
            library_id: "1".to_string(),
            parent_item_key: None,
            item_type: "journalArticle".to_string(),
            title: "Platform Governance Framework".to_string(),
            creators: "Ada, Lovelace".to_string(),
            year: Some(2025),
            date_raw: Some("2025".to_string()),
            doi: Some("10.5555/big1".to_string()),
            citation_key: "ada2025big".to_string(),
            abstract_text: "Platform governance accountability rules".to_string(),
            url: None,
            extra: None,
            bib_csl: Some(huge_bib),
            status: "complete".to_string(),
            indexed_pages: 1,
            total_pages: 1,
            indexed_chars: 100,
            version: 1,
            raw_json: "{}".to_string(),
            tags: Vec::new(),
            collections: Vec::new(),
        })
        .unwrap();
    let (_, chunks) = state
        .db
        .replace_chunks(
            "BIG1",
            "ATT_BIG",
            &[NewChunk {
                item_key: "BIG1".to_string(),
                attachment_key: "ATT_BIG".to_string(),
                chunk_index: 0,
                page_num: Some(1),
                section: None,
                header: "[Platform Governance]".to_string(),
                content: "Platform governance accountability rules and transparency".to_string(),
                deep_link: None,
                token_count: 10,
            }],
        )
        .unwrap();
    state
        .vectors
        .write()
        .unwrap()
        .append_batch(&[(chunks[0].id, vec![0.9, 0.1, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0])])
        .unwrap();

    let base = spawn_http_router(router(state.clone())).await;
    let client = reqwest::Client::new();

    // Case A: Cloudflare unsampled `-00` traceparent -> Sampler::AlwaysOn still records both Server & Client child spans + >8KB truncated output
    let (_, _, search_ok) = post_mcp(
        &client,
        &base,
        &[(
            "traceparent",
            "00-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-1111111111111111-00",
        )],
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "search_library",
                "arguments": { "query": "platform governance" }
            }
        }),
    )
    .await;
    assert_eq!(search_ok["result"]["isError"], false);

    // Case B: `-01` sampled parent via _meta overriding HTTP `-00`, plus _meta baggage > HTTP baggage + _session
    let (_, _, meta_wins) = post_mcp(
        &client,
        &base,
        &[
            (
                "traceparent",
                "00-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-1111111111111111-00",
            ),
            (
                "baggage",
                "conversation_id=http-conv,artifacts_dir=/var/secret,session.id=http-sess",
            ),
        ],
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "library_status",
                "arguments": {
                    "_session": { "agent_id": "agent-ok", "prompt_id": "prompt-ok" }
                },
                "_meta": {
                    "traceparent": "00-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-2222222222222222-01",
                    "baggage": "conversation_id=meta-conv,session.id=meta-sess,prompt.id=~/leak"
                }
            }
        }),
    )
    .await;
    assert_eq!(meta_wins["result"]["isError"], false);

    // Case C: Baggage WITHOUT traceparent + allowlist excluding artifacts_dir & filesystem paths
    let (_, _, baggage_only) = post_mcp(
        &client,
        &base,
        &[(
            "baggage",
            "agent.parent_run=run-88,parent.session.id=ps-88,artifacts_dir=/tmp/nope,gen_ai.conversation.id=file:///etc/hosts,root_conversation_id=C:\\win",
        )],
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "library_status",
                "arguments": {}
            }
        }),
    )
    .await;
    assert_eq!(baggage_only["result"]["isError"], false);

    state.telemetry.force_flush().unwrap();
    let spans = exporter.get_finished_spans().unwrap();

    // Case A spans: 1 HTTP POST client span + 1 tools/call search_library server span
    let search_server = spans
        .iter()
        .find(|s| s.name == "tools/call search_library" && s.span_kind == SpanKind::Server)
        .expect("missing tools/call search_library server span");
    let http_client = spans
        .iter()
        .find(|s| s.name == "HTTP POST" && s.span_kind == SpanKind::Client)
        .expect("missing outbound HTTP POST child span");
    assert_eq!(
        search_server.span_context.trace_id().to_string(),
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    );
    assert_eq!(
        http_client.parent_span_id,
        search_server.span_context.span_id()
    );
    assert_eq!(
        span_attr_bool(search_server, "trace.parent_sampled"),
        Some(false)
    );
    assert_eq!(
        span_attr_str(search_server, "gen_ai.operation.name"),
        Some("execute_tool")
    );
    assert_eq!(
        span_attr_str(search_server, "gen_ai.tool.name"),
        Some("search_library")
    );
    assert_eq!(
        span_attr_str(search_server, "mcp.method.name"),
        Some("tools/call")
    );
    assert_eq!(
        span_attr_str(search_server, "openinference.span.kind"),
        Some("TOOL")
    );
    assert!(span_attr_str(search_server, "input.value").is_some());

    let out_val_str = span_attr_str(search_server, "output.value").unwrap();
    let out_val: Value = serde_json::from_str(out_val_str).expect("truncated output must be JSON");
    assert_eq!(out_val["_truncated"], true);
    assert!(out_val["total_bytes"].as_u64().unwrap() > 8192);
    assert!(!out_val["preview"].as_str().unwrap().is_empty());

    let seen_tps = observed_traceparents.lock().unwrap();
    assert_eq!(seen_tps.len(), 1);
    assert!(seen_tps[0].starts_with("00-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-"));

    // Case B span: _meta wins over HTTP headers (`-01`, trace_id, baggage)
    let meta_span = spans
        .iter()
        .find(|s| {
            s.name == "tools/call library_status"
                && s.span_context.trace_id().to_string() == "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        })
        .expect("missing Case B span");
    assert_eq!(
        span_attr_bool(meta_span, "trace.parent_sampled"),
        Some(true)
    );
    assert_eq!(
        span_attr_str(meta_span, "conversation_id"),
        Some("meta-conv")
    );
    assert_eq!(span_attr_str(meta_span, "session.id"), Some("meta-sess"));
    assert_eq!(span_attr_str(meta_span, "agent.id"), Some("agent-ok"));
    assert_eq!(span_attr_str(meta_span, "prompt.id"), Some("prompt-ok"));
    assert_eq!(span_attr_str(meta_span, "artifacts_dir"), None);

    // Case C span: baggage without traceparent + allowlist/path filtering
    let baggage_span = spans
        .iter()
        .find(|s| {
            s.name == "tools/call library_status"
                && span_attr_str(s, "agent.parent_run") == Some("run-88")
        })
        .expect("missing Case C span");
    assert_eq!(span_attr_bool(baggage_span, "trace.parent_sampled"), None);
    assert_eq!(
        span_attr_str(baggage_span, "parent.session.id"),
        Some("ps-88")
    );
    assert_eq!(span_attr_str(baggage_span, "artifacts_dir"), None);
    assert_eq!(span_attr_str(baggage_span, "gen_ai.conversation.id"), None);
    assert_eq!(span_attr_str(baggage_span, "root_conversation_id"), None);
}
