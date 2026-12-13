//! MCP JSON-RPC 2.0 protocol transport (`stdio` pure stdout/stderr & `axum` HTTP).

use std::net::SocketAddr;

use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::error::{Result, ZotError};
use crate::telemetry::{extract_trace_context, run_with_tool_span, HeaderLookup};
use crate::tools::{dispatch_tool, tool_definitions, AppState};

pub const PROTOCOL_VERSION: &str = "2025-11-25";

/// Handle one JSON-RPC 2.0 message, returning `Some(response)` for requests or `None` for notifications.
pub async fn handle_jsonrpc_message<H: HeaderLookup>(
    state: &AppState,
    msg: &Value,
    http_headers: &H,
) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = match msg.get("method").and_then(Value::as_str) {
        Some(m) => m,
        None => {
            return id.map(|req_id| jsonrpc_error(req_id, -32600, "missing JSON-RPC method"));
        }
    };

    // Notifications (no id) must never emit a response on stdout.
    let Some(req_id) = id else {
        if method == "notifications/initialized" {
            tracing::debug!("MCP client initialized");
        }
        return None;
    };

    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    let resp = match method {
        "server/discover" => jsonrpc_ok(
            req_id,
            json!({
                "name": "zotmcp",
                "version": crate::version(),
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {
                    "tools": { "listChanged": false },
                    "tasks": {}
                },
                "tools": tool_definitions()
            }),
        ),
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(PROTOCOL_VERSION);
            jsonrpc_ok(
                req_id,
                json!({
                    "protocolVersion": requested,
                    "capabilities": {
                        "tools": { "listChanged": false }
                    },
                    "serverInfo": {
                        "name": "zotmcp",
                        "version": crate::version()
                    }
                }),
            )
        }
        "ping" => jsonrpc_ok(req_id, json!({})),
        "tools/list" => jsonrpc_ok(req_id, json!({ "tools": tool_definitions() })),
        "tools/call" => {
            let Some(tool_name) = params.get("name").and_then(Value::as_str) else {
                return Some(jsonrpc_error(req_id, -32602, "missing params.name"));
            };
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let meta = params.get("_meta");
            let session = arguments.get("_session");
            let extracted = extract_trace_context(meta, http_headers, session);

            let args_for_call = arguments.clone();
            let (payload, is_error) = run_with_tool_span(
                &state.telemetry,
                tool_name,
                PROTOCOL_VERSION,
                &arguments,
                &extracted,
                |cx| async move { dispatch_tool(state, tool_name, &args_for_call, &cx).await },
            )
            .await;

            let text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
            jsonrpc_ok(
                req_id,
                json!({
                    "content": [{ "type": "text", "text": text }],
                    "structuredContent": payload,
                    "isError": is_error
                }),
            )
        }
        "tasks/get" => {
            let Some(task_id) = params.get("taskId").and_then(Value::as_str) else {
                return Some(jsonrpc_error(req_id, -32602, "missing params.taskId"));
            };
            match state.db.get_mcp_task(task_id) {
                Ok(Some(task)) => {
                    jsonrpc_ok(req_id, serde_json::to_value(task).unwrap_or(json!({})))
                }
                Ok(None) => jsonrpc_error(req_id, -32602, "task not found"),
                Err(err) => jsonrpc_error(req_id, -32603, &err.to_string()),
            }
        }
        other => jsonrpc_error(req_id, -32601, &format!("method not found: {other}")),
    };

    Some(resp)
}

/// Run pure `stdio` JSON-RPC 2.0 loop (`stdout` emits ONLY JSON-RPC lines; logs go strictly to `stderr`).
pub async fn run_stdio(state: AppState) -> Result<()> {
    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut lines = BufReader::new(stdin).lines();
    let empty_headers = HeaderMap::new();

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(trimmed) {
            Ok(msg) => handle_jsonrpc_message(&state, &msg, &empty_headers).await,
            Err(err) => Some(jsonrpc_error(
                Value::Null,
                -32700,
                &format!("parse error: {err}"),
            )),
        };

        if let Some(resp_val) = response {
            let mut line_out = serde_json::to_vec(&resp_val)?;
            line_out.push(b'\n');
            stdout.write_all(&line_out).await?;
            stdout.flush().await?;
        }
    }
    Ok(())
}

/// Run Streamable HTTP MCP endpoint via `axum` (`POST /mcp`, `GET /health`).
pub async fn run_http(state: AppState, bind_addr: SocketAddr) -> Result<()> {
    let app = Router::new()
        .route("/health", get(health_handler))
        .route("/mcp", post(mcp_http_handler))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(bind_addr).await?;
    tracing::info!(%bind_addr, "ZotMCP HTTP server listening");
    axum::serve(listener, app)
        .await
        .map_err(|e| ZotError::Io(std::io::Error::other(e)))?;
    Ok(())
}

async fn health_handler() -> Json<Value> {
    Json(json!({ "status": "ok", "version": crate::version() }))
}

async fn mcp_http_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    match handle_jsonrpc_message(&state, &body, &headers).await {
        Some(resp) => Json(resp),
        None => Json(json!({ "jsonrpc": "2.0", "result": {} })),
    }
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, RwLock};

    use opentelemetry_sdk::trace::InMemorySpanExporter;

    use crate::config::{AppConfig, LibraryProfile, LibraryType, ZoteroMode};
    use crate::db::Database;
    use crate::telemetry::TelemetryRuntime;
    use crate::vectors::VectorStore;

    fn test_state(exporter: InMemorySpanExporter) -> AppState {
        let mut profiles = BTreeMap::new();
        let profile = LibraryProfile {
            name: "default".to_string(),
            mode: ZoteroMode::Offline,
            library_type: LibraryType::Group,
            library_id: "1".to_string(),
            api_key: None,
            api_base: "https://api.zotero.org".to_string(),
            stream_url: "wss://stream.zotero.org".to_string(),
            local_url: "http://127.0.0.1:23119/api".to_string(),
            db_path: PathBuf::from(":memory:"),
            vectors_path: PathBuf::from(":memory:"),
            allow_delete: false,
        };
        profiles.insert("default".to_string(), profile.clone());
        let config = AppConfig {
            default_profile: "default".to_string(),
            profiles,
            upstream: crate::config::AppConfig::from_lookup(|_| None)
                .unwrap()
                .upstream,
            embedder: crate::config::AppConfig::from_lookup(|_| None)
                .unwrap()
                .embedder,
            reranker: crate::config::AppConfig::from_lookup(|_| None)
                .unwrap()
                .reranker,
            require_otlp: false,
        };
        AppState {
            config,
            profile,
            db: Database::open_in_memory().unwrap(),
            vectors: Arc::new(RwLock::new(VectorStore::in_memory(8).unwrap())),
            embedder: None,
            reranker: None,
            stream_connected: Arc::new(AtomicBool::new(false)),
            telemetry: TelemetryRuntime::for_tests(exporter, None),
        }
    }

    #[tokio::test]
    async fn handles_discover_initialize_tools_list_and_library_status() {
        let exporter = InMemorySpanExporter::default();
        let state = test_state(exporter.clone());
        let headers = HeaderMap::new();

        let disc = handle_jsonrpc_message(
            &state,
            &json!({"jsonrpc":"2.0","id":1,"method":"server/discover"}),
            &headers,
        )
        .await
        .unwrap();
        assert_eq!(disc["result"]["name"], "zotmcp");

        let init = handle_jsonrpc_message(
            &state,
            &json!({"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}),
            &headers,
        )
        .await
        .unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-11-25");

        let notif = handle_jsonrpc_message(
            &state,
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            &headers,
        )
        .await;
        assert!(notif.is_none());

        let list = handle_jsonrpc_message(
            &state,
            &json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}),
            &headers,
        )
        .await
        .unwrap();
        assert!(list["result"]["tools"].as_array().unwrap().len() >= 2);

        let call = handle_jsonrpc_message(
            &state,
            &json!({
                "jsonrpc":"2.0",
                "id":4,
                "method":"tools/call",
                "params":{
                    "name":"library_status",
                    "arguments":{"_session":{"session_id":"s-1"}}
                }
            }),
            &headers,
        )
        .await
        .unwrap();
        assert_eq!(call["result"]["isError"], false);
        assert_eq!(call["result"]["structuredContent"]["profile"], "default");

        state.telemetry.force_flush().unwrap();
        let spans = exporter.get_finished_spans().unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].name, "tools/call library_status");
    }
}
