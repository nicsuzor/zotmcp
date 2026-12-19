//! MCP `2026-07-28` JSON-RPC 2.0 protocol transport (`stdio` pure stdout/stderr & `axum` HTTP),
//! dual-era `initialize`, `server/discover`, `SEP-2243` headers, `SEP-2549` cache metadata,
//! `SEP-1303` tool errors, `SEP-2663` SQLite-backed `tasks/*`, and Draft 2020-12 schema validation.

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use chrono::{DateTime, Utc};
use jsonschema::Validator;
use opentelemetry::Context;
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::watch;
use tokio::task::AbortHandle;
use uuid::Uuid;

use crate::db::McpTaskRecord;
use crate::error::{Result, ZotError};
use crate::telemetry::{extract_trace_context, run_with_tool_span, HeaderLookup};
use crate::tools::{dispatch_tool, tool_definitions, AppState};

/// Canonical MCP protocol version advertised by this server.
pub const PROTOCOL_VERSION: &str = "2026-07-28";

/// Supported protocol versions across dual-era `initialize` and `SEP-2243` HTTP headers.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2026-07-28", "2025-11-25", "2025-06-18"];

/// `SEP-2549` static catalog TTL in milliseconds (5 minutes).
pub const DISCOVERY_TTL_MS: u64 = 300_000;

/// `SEP-2549` cache scope for static catalog responses.
pub const DISCOVERY_CACHE_SCOPE: &str = "public";

/// MCP server instructions served to clients on `initialize` and `server/discover`.
pub const SERVER_INSTRUCTIONS: &str = "Treat shared Zotero group libraries as read-only unless the user explicitly asks to write or update items.";

/// Default `SEP-2663` task TTL in milliseconds (70 minutes).
pub const DEFAULT_TASK_TTL_MS: i64 = 4_200_000;

/// Adaptive `SEP-2663` poll interval while task age <= 60 seconds.
pub const TASK_POLL_FAST_MS: i64 = 3_000;

/// Adaptive `SEP-2663` poll interval once task age > 60 seconds.
pub const TASK_POLL_SLOW_MS: i64 = 10_000;

/// Portal-safe unary `tools/call` timeout budget (< 45 s).
pub const UNARY_TOOL_BUDGET: Duration = Duration::from_secs(44);

/// JSON-RPC error code for `SEP-2243` HTTP header validation failures.
pub const ERR_HEADER_VALIDATION: i32 = -32010;

/// JSON-RPC error code when clientCapabilities lack the `io.modelcontextprotocol/tasks` extension.
pub const ERR_MISSING_CAPABILITY: i32 = -32021;

const GATEWAY_STRIPPED_KEYS: &[&str] = &["_session", "_meta", "_client", "_baggage_session_id"];

/// Async boxed tool dispatch callback used by `McpService`.
pub type ToolDispatchFn = Arc<
    dyn for<'a> Fn(
            &'a AppState,
            &'a str,
            &'a Value,
            &'a Context,
        )
            -> Pin<Box<dyn Future<Output = std::result::Result<Value, String>> + Send + 'a>>
        + Send
        + Sync,
>;

struct CompiledTool {
    input_validator: Validator,
    output_validator: Option<Validator>,
}

/// Canonical alphabetical Draft 2020-12 tool catalog.
#[derive(Clone)]
pub struct ToolCatalog {
    definitions: Arc<Vec<Value>>,
    by_name: Arc<HashMap<String, Arc<CompiledTool>>>,
}

impl ToolCatalog {
    /// Build a normalized, deterministically sorted Draft 2020-12 catalog from raw tool definitions.
    pub fn from_definitions_value(raw: Value) -> std::result::Result<Self, String> {
        let mut items = match raw {
            Value::Array(arr) => arr,
            _ => return Err("tool_definitions() must return a JSON array".to_string()),
        };

        items.sort_by(|a, b| {
            let an = a.get("name").and_then(Value::as_str).unwrap_or("");
            let bn = b.get("name").and_then(Value::as_str).unwrap_or("");
            an.cmp(bn)
        });

        let mut definitions = Vec::with_capacity(items.len());
        let mut by_name = HashMap::with_capacity(items.len());

        for item in items {
            let normalized = normalize_tool_definition(item);
            let name = normalized
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| "tool definition missing string 'name'".to_string())?
                .to_string();

            let input_schema = normalized
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(default_empty_object_schema);
            let input_validator = jsonschema::draft202012::new(&input_schema)
                .map_err(|e| format!("invalid inputSchema for tool '{name}': {e}"))?;

            let output_validator = if let Some(out_schema) = normalized.get("outputSchema") {
                Some(
                    jsonschema::draft202012::new(out_schema)
                        .map_err(|e| format!("invalid outputSchema for tool '{name}': {e}"))?,
                )
            } else {
                None
            };

            definitions.push(normalized);
            by_name.insert(
                name,
                Arc::new(CompiledTool {
                    input_validator,
                    output_validator,
                }),
            );
        }

        Ok(Self {
            definitions: Arc::new(definitions),
            by_name: Arc::new(by_name),
        })
    }

    pub fn definitions_slice(&self) -> &[Value] {
        &self.definitions
    }
}

fn canonical_catalog() -> &'static ToolCatalog {
    static CATALOG: OnceLock<ToolCatalog> = OnceLock::new();
    CATALOG.get_or_init(|| {
        ToolCatalog::from_definitions_value(tool_definitions())
            .expect("canonical tool_definitions() must compile under Draft 2020-12")
    })
}

struct RunningTaskEntry {
    abort_handle: AbortHandle,
    done_tx: watch::Sender<bool>,
}

fn task_registry() -> &'static Mutex<HashMap<String, RunningTaskEntry>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, RunningTaskEntry>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Configurable MCP service binding `AppState`, `ToolCatalog`, and tool dispatcher.
#[derive(Clone)]
pub struct McpService {
    pub state: AppState,
    catalog: ToolCatalog,
    dispatcher: ToolDispatchFn,
}

impl McpService {
    /// Construct the default MCP service backed by `tools::tool_definitions()` and `tools::dispatch_tool`.
    pub fn new(state: AppState) -> Self {
        let dispatcher: ToolDispatchFn = Arc::new(|st, name, args, cx| {
            Box::pin(async move { dispatch_tool(st, name, args, cx).await })
        });
        Self {
            state,
            catalog: canonical_catalog().clone(),
            dispatcher,
        }
    }

    /// Construct an isolated MCP service with a custom tool catalog and dispatcher (for testing schema enforcement).
    pub fn with_custom_tools(
        state: AppState,
        raw_tools: Value,
        dispatcher: ToolDispatchFn,
    ) -> std::result::Result<Self, String> {
        let catalog = ToolCatalog::from_definitions_value(raw_tools)?;
        Ok(Self {
            state,
            catalog,
            dispatcher,
        })
    }
}

/// Validate `instance` against a JSON Schema Draft 2020-12 definition.
pub fn validate_json_schema_2020_12(
    schema: &Value,
    instance: &Value,
) -> std::result::Result<(), String> {
    let validator = jsonschema::draft202012::new(schema)
        .map_err(|e| format!("invalid Draft 2020-12 schema: {e}"))?;
    validate_with_compiled(&validator, instance)
}

fn validate_with_compiled(
    validator: &Validator,
    instance: &Value,
) -> std::result::Result<(), String> {
    let errors: Vec<String> = validator
        .iter_errors(instance)
        .take(5)
        .map(|err| err.to_string())
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Handle one JSON-RPC 2.0 message using the canonical tool catalog, returning `Some(response)` for requests or `None` for notifications.
pub async fn handle_jsonrpc_message<H: HeaderLookup>(
    state: &AppState,
    msg: &Value,
    http_headers: &H,
) -> Option<Value> {
    let service = McpService::new(state.clone());
    handle_jsonrpc_with_service(&service, msg, http_headers).await
}

/// Handle one JSON-RPC 2.0 message using a specific [`McpService`].
pub async fn handle_jsonrpc_with_service<H: HeaderLookup>(
    service: &McpService,
    msg: &Value,
    http_headers: &H,
) -> Option<Value> {
    let id_opt = msg.get("id").cloned();
    let method = match msg.get("method").and_then(Value::as_str) {
        Some(m) => m,
        None => {
            return id_opt
                .map(|req_id| jsonrpc_error(req_id, -32600, "missing JSON-RPC method", None));
        }
    };

    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    if let Err(err_msg) = validate_sep2243_headers(method, &params, http_headers) {
        let err_id = id_opt.unwrap_or(Value::Null);
        return Some(jsonrpc_error(err_id, ERR_HEADER_VALIDATION, &err_msg, None));
    }

    // Notifications (no id) must never emit a response on stdout.
    let req_id = match id_opt {
        Some(id) => id,
        None => {
            if method == "notifications/initialized" {
                tracing::debug!("MCP client initialized");
            }
            return None;
        }
    };

    let resp = match method {
        "server/discover" => jsonrpc_ok(
            req_id,
            json!({
                "resultType": "complete",
                "protocolVersion": PROTOCOL_VERSION,
                "serverInfo": server_info_json(),
                "capabilities": server_capabilities_json(),
                "instructions": SERVER_INSTRUCTIONS,
                "tools": Value::Array(service.catalog.definitions_slice().to_vec()),
                "prompts": [],
                "ttlMs": DISCOVERY_TTL_MS,
                "cacheScope": DISCOVERY_CACHE_SCOPE,
            }),
        ),
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let negotiated = match requested {
                Some(v) if SUPPORTED_PROTOCOL_VERSIONS.contains(&v) => v,
                _ => PROTOCOL_VERSION,
            };
            jsonrpc_ok(
                req_id,
                json!({
                    "protocolVersion": negotiated,
                    "capabilities": server_capabilities_json(),
                    "serverInfo": server_info_json(),
                    "instructions": SERVER_INSTRUCTIONS,
                }),
            )
        }
        "ping" => jsonrpc_ok(req_id, json!({})),
        "tools/list" => jsonrpc_ok(
            req_id,
            json!({
                "resultType": "complete",
                "tools": Value::Array(service.catalog.definitions_slice().to_vec()),
                "ttlMs": DISCOVERY_TTL_MS,
                "cacheScope": DISCOVERY_CACHE_SCOPE,
            }),
        ),
        "prompts/list" => jsonrpc_ok(
            req_id,
            json!({
                "resultType": "complete",
                "prompts": [],
                "ttlMs": DISCOVERY_TTL_MS,
                "cacheScope": DISCOVERY_CACHE_SCOPE,
            }),
        ),
        "tools/call" => handle_tools_call(service, req_id, &params, http_headers).await,
        "tasks/get" => handle_tasks_get(&service.state, req_id, &params),
        "tasks/result" => handle_tasks_result(&service.state, req_id, &params).await,
        "tasks/list" => handle_tasks_list(&service.state, req_id, &params),
        "tasks/cancel" => handle_tasks_cancel(&service.state, req_id, &params),
        "tasks/update" => handle_tasks_update(&service.state, req_id, &params),
        other => jsonrpc_error(req_id, -32601, &format!("method not found: {other}"), None),
    };

    Some(resp)
}

async fn handle_tools_call<H: HeaderLookup>(
    service: &McpService,
    req_id: Value,
    params: &Value,
    http_headers: &H,
) -> Value {
    let Some(tool_name) = params.get("name").and_then(Value::as_str) else {
        return jsonrpc_error(req_id, -32602, "missing params.name", None);
    };

    let raw_args = match params.get("arguments") {
        None | Some(Value::Null) => json!({}),
        Some(other) => other.clone(),
    };
    let meta = params.get("_meta").or_else(|| raw_args.get("_meta"));
    let session_for_telemetry = build_session_for_telemetry(&raw_args);
    let extracted = extract_trace_context(meta, http_headers, session_for_telemetry.as_ref());
    let cleaned_args = strip_gateway_keys(&raw_args);

    let active_proto = http_headers
        .get_case_insensitive("mcp-protocol-version")
        .map(str::trim)
        .filter(|v| SUPPORTED_PROTOCOL_VERSIONS.contains(v))
        .unwrap_or(PROTOCOL_VERSION)
        .to_string();

    if is_task_augmented_call(params, meta) {
        if let Some(caps) = meta.and_then(|m| m.get("io.modelcontextprotocol/clientCapabilities")) {
            if !caps.is_null() && !client_supports_tasks_extension(caps) {
                return jsonrpc_error(
                    req_id,
                    ERR_MISSING_CAPABILITY,
                    "client capabilities missing required extension io.modelcontextprotocol/tasks",
                    Some(json!({
                        "requiredCapabilities": {
                            "extensions": {
                                "io.modelcontextprotocol/tasks": {}
                            }
                        }
                    })),
                );
            }
        }
        return spawn_async_task_call(
            service,
            req_id,
            tool_name,
            &active_proto,
            params,
            cleaned_args,
            extracted,
        );
    }

    let (payload, is_error) =
        execute_tool_with_span(service, tool_name, &active_proto, &cleaned_args, &extracted).await;

    jsonrpc_ok(req_id, build_call_tool_result(payload, is_error))
}

async fn execute_tool_with_span(
    service: &McpService,
    tool_name: &str,
    protocol_version: &str,
    cleaned_args: &Value,
    extracted: &crate::telemetry::ExtractedTraceContext,
) -> (Value, bool) {
    let entry_opt = service.catalog.by_name.get(tool_name).cloned();
    let dispatcher = service.dispatcher.clone();
    let state = service.state.clone();
    let tool_owned = tool_name.to_string();
    let args_owned = cleaned_args.clone();

    run_with_tool_span(
        &service.state.telemetry,
        tool_name,
        protocol_version,
        cleaned_args,
        extracted,
        |cx| async move {
            let Some(entry) = entry_opt else {
                return Err(format!("unknown tool '{tool_owned}'"));
            };
            if let Err(err) = validate_with_compiled(&entry.input_validator, &args_owned) {
                return Err(format!(
                    "inputSchema validation failed for '{tool_owned}': {err}"
                ));
            }
            let dispatched = tokio::time::timeout(
                UNARY_TOOL_BUDGET,
                dispatcher(&state, &tool_owned, &args_owned, &cx),
            )
            .await
            .map_err(|_| {
                format!(
                    "tool '{tool_owned}' timed out after {}s unary budget",
                    UNARY_TOOL_BUDGET.as_secs()
                )
            })??;

            if dispatched.get("x-fastmcp-wrap-result").is_some() {
                return Err(format!(
                    "tool '{tool_owned}' returned disallowed x-fastmcp-wrap-result wrapper"
                ));
            }
            if let Some(out_validator) = &entry.output_validator {
                if let Err(err) = validate_with_compiled(out_validator, &dispatched) {
                    return Err(format!(
                        "outputSchema validation failed for '{tool_owned}': {err}"
                    ));
                }
            }
            Ok(dispatched)
        },
    )
    .await
}

fn spawn_async_task_call(
    service: &McpService,
    req_id: Value,
    tool_name: &str,
    protocol_version: &str,
    params: &Value,
    cleaned_args: Value,
    extracted: crate::telemetry::ExtractedTraceContext,
) -> Value {
    let task_id = Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();
    let ttl_ms = params
        .get("task")
        .and_then(|t| t.get("ttl").or_else(|| t.get("ttlMs")))
        .and_then(Value::as_i64)
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_TASK_TTL_MS);
    let status_message = format!("Executing tool '{tool_name}'");
    let request_json = serde_json::to_string(&cleaned_args).unwrap_or_else(|_| "{}".to_string());

    let record = McpTaskRecord {
        task_id: task_id.clone(),
        status: "working".to_string(),
        status_message: Some(status_message.clone()),
        tool_name: tool_name.to_string(),
        request_json,
        result_json: None,
        created_at: now.clone(),
        updated_at: now.clone(),
        ttl_ms: Some(ttl_ms),
        poll_interval_ms: Some(TASK_POLL_FAST_MS),
    };

    if let Err(err) = service.state.db.upsert_mcp_task(&record) {
        return jsonrpc_error(req_id, -32603, &err.to_string(), None);
    }

    let (done_tx, _done_rx) = watch::channel(false);
    let done_tx_bg = done_tx.clone();
    let svc_bg = service.clone();
    let task_id_bg = task_id.clone();
    let tool_bg = tool_name.to_string();
    let proto_bg = protocol_version.to_string();
    let base_record = record.clone();

    let join = tokio::spawn(async move {
        let (payload, is_error) =
            execute_tool_with_span(&svc_bg, &tool_bg, &proto_bg, &cleaned_args, &extracted).await;
        let call_result = build_call_tool_result(payload.clone(), is_error);
        let result_str = serde_json::to_string(&call_result).ok();

        let still_active = svc_bg
            .state
            .db
            .get_mcp_task(&task_id_bg)
            .ok()
            .flatten()
            .is_some_and(|t| t.status != "cancelled");

        if still_active {
            let (status, msg) = if is_error {
                let err_msg = payload
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("tool execution failed")
                    .to_string();
                ("failed".to_string(), Some(err_msg))
            } else {
                ("completed".to_string(), Some("Completed".to_string()))
            };

            let updated = McpTaskRecord {
                status,
                status_message: msg,
                result_json: result_str,
                updated_at: Utc::now().to_rfc3339(),
                ..base_record
            };
            if let Err(err) = svc_bg.state.db.update_mcp_task(&updated) {
                tracing::warn!(task_id = %task_id_bg, error = %err, "failed to persist task completion");
            }
        }

        if let Ok(mut reg) = task_registry().lock() {
            reg.remove(&task_id_bg);
        }
        let _ = done_tx_bg.send(true);
    });

    if let Ok(mut reg) = task_registry().lock() {
        reg.insert(
            task_id.clone(),
            RunningTaskEntry {
                abort_handle: join.abort_handle(),
                done_tx,
            },
        );
    }

    jsonrpc_ok(
        req_id,
        json!({
            "resultType": "task",
            "taskId": task_id,
            "status": "working",
            "statusMessage": status_message,
            "createdAt": now,
            "lastUpdatedAt": now,
            "ttlMs": ttl_ms,
            "pollIntervalMs": TASK_POLL_FAST_MS,
        }),
    )
}

fn handle_tasks_get(state: &AppState, req_id: Value, params: &Value) -> Value {
    let Some(task_id) = params.get("taskId").and_then(Value::as_str) else {
        return jsonrpc_error(req_id, -32602, "missing params.taskId", None);
    };
    let task = match load_active_task(state, task_id) {
        Ok(t) => t,
        Err(err_resp) => return err_resp(req_id),
    };
    jsonrpc_ok(req_id, format_task_json(&task, true))
}

async fn handle_tasks_result(state: &AppState, req_id: Value, params: &Value) -> Value {
    let Some(task_id) = params.get("taskId").and_then(Value::as_str) else {
        return jsonrpc_error(req_id, -32602, "missing params.taskId", None);
    };
    let mut task = match load_active_task(state, task_id) {
        Ok(t) => t,
        Err(err_resp) => return err_resp(req_id),
    };

    if matches!(task.status.as_str(), "working" | "input_required") {
        let rx_opt = task_registry()
            .lock()
            .ok()
            .and_then(|reg| reg.get(task_id).map(|e| e.done_tx.subscribe()));
        if let Some(mut rx) = rx_opt {
            let wait_res = tokio::time::timeout(UNARY_TOOL_BUDGET, async move {
                while !*rx.borrow() {
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await;
            if wait_res.is_err() {
                return jsonrpc_error(
                    req_id,
                    -32603,
                    "timed out waiting for task completion",
                    None,
                );
            }
            task = match load_active_task(state, task_id) {
                Ok(t) => t,
                Err(err_resp) => return err_resp(req_id),
            };
        }
    }

    match task.status.as_str() {
        "completed" => {
            let val = task
                .result_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .unwrap_or_else(|| json!({}));
            jsonrpc_ok(req_id, val)
        }
        "failed" => {
            let val = task
                .result_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .unwrap_or_else(|| {
                    build_call_tool_result(
                        json!({
                            "error": task.status_message.as_deref().unwrap_or("task failed")
                        }),
                        true,
                    )
                });
            jsonrpc_ok(req_id, val)
        }
        "cancelled" => jsonrpc_error(req_id, -32000, "task was cancelled", None),
        other => jsonrpc_error(
            req_id,
            -32603,
            &format!("task '{task_id}' has no terminal result (status: {other})"),
            None,
        ),
    }
}

fn handle_tasks_list(state: &AppState, req_id: Value, params: &Value) -> Value {
    let limit = params
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(50)
        .clamp(1, 200) as usize;
    match state.db.list_mcp_tasks(limit) {
        Ok(tasks) => {
            let active: Vec<Value> = tasks
                .into_iter()
                .filter(|t| !is_task_expired(t))
                .map(|t| format_task_json(&t, false))
                .collect();
            jsonrpc_ok(req_id, json!({ "tasks": active }))
        }
        Err(err) => jsonrpc_error(req_id, -32603, &err.to_string(), None),
    }
}

fn handle_tasks_cancel(state: &AppState, req_id: Value, params: &Value) -> Value {
    let Some(task_id) = params.get("taskId").and_then(Value::as_str) else {
        return jsonrpc_error(req_id, -32602, "missing params.taskId", None);
    };
    let mut task = match load_active_task(state, task_id) {
        Ok(t) => t,
        Err(err_resp) => return err_resp(req_id),
    };

    if matches!(task.status.as_str(), "completed" | "failed") {
        return jsonrpc_error(
            req_id,
            -32602,
            &format!("cannot cancel task in terminal state '{}'", task.status),
            None,
        );
    }

    if let Ok(mut reg) = task_registry().lock() {
        if let Some(entry) = reg.remove(task_id) {
            entry.abort_handle.abort();
            let _ = entry.done_tx.send(true);
        }
    }

    task.status = "cancelled".to_string();
    task.status_message = Some("Cancelled by client".to_string());
    task.updated_at = Utc::now().to_rfc3339();
    if let Err(err) = state.db.update_mcp_task(&task) {
        return jsonrpc_error(req_id, -32603, &err.to_string(), None);
    }

    jsonrpc_ok(req_id, format_task_json(&task, false))
}

fn handle_tasks_update(state: &AppState, req_id: Value, params: &Value) -> Value {
    let Some(task_id) = params.get("taskId").and_then(Value::as_str) else {
        return jsonrpc_error(req_id, -32602, "missing params.taskId", None);
    };
    let mut task = match load_active_task(state, task_id) {
        Ok(t) => t,
        Err(err_resp) => return err_resp(req_id),
    };

    if let Some(status) = params.get("status").and_then(Value::as_str) {
        if !matches!(
            status,
            "working" | "input_required" | "completed" | "failed" | "cancelled"
        ) {
            return jsonrpc_error(
                req_id,
                -32602,
                &format!("invalid task status '{status}'"),
                None,
            );
        }
        task.status = status.to_string();
    }
    if let Some(msg) = params.get("statusMessage").and_then(Value::as_str) {
        task.status_message = Some(msg.to_string());
    }
    if let Some(poll_ms) = params.get("pollIntervalMs").and_then(Value::as_i64) {
        if poll_ms > 0 {
            task.poll_interval_ms = Some(poll_ms);
        }
    }
    if let Some(result_val) = params.get("result") {
        task.result_json = serde_json::to_string(result_val).ok();
    }
    task.updated_at = Utc::now().to_rfc3339();

    if let Err(err) = state.db.update_mcp_task(&task) {
        return jsonrpc_error(req_id, -32603, &err.to_string(), None);
    }

    if matches!(task.status.as_str(), "completed" | "failed" | "cancelled") {
        if let Ok(mut reg) = task_registry().lock() {
            if let Some(entry) = reg.remove(task_id) {
                if task.status == "cancelled" {
                    entry.abort_handle.abort();
                }
                let _ = entry.done_tx.send(true);
            }
        }
    }

    jsonrpc_ok(req_id, format_task_json(&task, true))
}

fn load_active_task(
    state: &AppState,
    task_id: &str,
) -> std::result::Result<McpTaskRecord, Box<dyn FnOnce(Value) -> Value>> {
    match state.db.get_mcp_task(task_id) {
        Ok(Some(task)) => {
            if is_task_expired(&task) {
                Err(Box::new(|id| {
                    jsonrpc_error(id, -32602, "task expired or not found", None)
                }))
            } else {
                Ok(task)
            }
        }
        Ok(None) => Err(Box::new(|id| {
            jsonrpc_error(id, -32602, "task not found", None)
        })),
        Err(err) => {
            let msg = err.to_string();
            Err(Box::new(move |id| jsonrpc_error(id, -32603, &msg, None)))
        }
    }
}

fn is_task_expired(task: &McpTaskRecord) -> bool {
    let Some(ttl_ms) = task.ttl_ms else {
        return false;
    };
    let Ok(created) = DateTime::parse_from_rfc3339(&task.created_at) else {
        return false;
    };
    let age_ms = Utc::now()
        .signed_duration_since(created.with_timezone(&Utc))
        .num_milliseconds();
    age_ms > ttl_ms
}

fn adaptive_poll_interval_ms(task: &McpTaskRecord) -> i64 {
    let Ok(created) = DateTime::parse_from_rfc3339(&task.created_at) else {
        return task.poll_interval_ms.unwrap_or(TASK_POLL_FAST_MS);
    };
    let age_ms = Utc::now()
        .signed_duration_since(created.with_timezone(&Utc))
        .num_milliseconds();
    if age_ms <= 60_000 {
        TASK_POLL_FAST_MS
    } else {
        TASK_POLL_SLOW_MS
    }
}

fn format_task_json(task: &McpTaskRecord, include_result_when_completed: bool) -> Value {
    let poll_ms = adaptive_poll_interval_ms(task);
    let mut obj = Map::new();
    obj.insert("taskId".to_string(), json!(task.task_id));
    obj.insert("status".to_string(), json!(task.status));
    obj.insert("statusMessage".to_string(), json!(task.status_message));
    obj.insert("createdAt".to_string(), json!(task.created_at));
    obj.insert("lastUpdatedAt".to_string(), json!(task.updated_at));
    if let Some(ttl) = task.ttl_ms {
        obj.insert("ttlMs".to_string(), json!(ttl));
    }
    obj.insert("pollIntervalMs".to_string(), json!(poll_ms));

    if include_result_when_completed && task.status == "completed" {
        if let Some(res_val) = task
            .result_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
        {
            obj.insert("result".to_string(), res_val);
        }
    }
    Value::Object(obj)
}

/// Run pure `stdio` JSON-RPC 2.0 loop (`stdout` emits ONLY JSON-RPC lines; logs go strictly to `stderr`).
pub async fn run_stdio(state: AppState) -> Result<()> {
    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut lines = BufReader::new(stdin).lines();
    let empty_headers = HeaderMap::new();
    let service = McpService::new(state);

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(trimmed) {
            Ok(msg) => handle_jsonrpc_with_service(&service, &msg, &empty_headers).await,
            Err(err) => Some(jsonrpc_error(
                Value::Null,
                -32700,
                &format!("parse error: {err}"),
                None,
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

/// Build the `axum` [`Router`] exposing `POST /mcp`, `GET /healthz`, and `GET /health`.
pub fn router(state: AppState) -> Router {
    router_with_service(McpService::new(state))
}

/// Build the `axum` [`Router`] backed by a custom [`McpService`].
pub fn router_with_service(service: McpService) -> Router {
    Router::new()
        .route("/healthz", get(health_handler))
        .route("/health", get(health_handler))
        .route("/mcp", post(mcp_http_handler))
        .with_state(service)
}

/// Run Streamable HTTP MCP endpoint via `axum` (`POST /mcp`, `GET /healthz`).
pub async fn run_http(state: AppState, bind_addr: SocketAddr) -> Result<()> {
    let app = router(state);
    let listener = tokio::net::TcpListener::bind(bind_addr).await?;
    tracing::info!(%bind_addr, "ZotMCP HTTP server listening");
    axum::serve(listener, app)
        .await
        .map_err(|e| ZotError::Io(std::io::Error::other(e)))?;
    Ok(())
}

async fn health_handler() -> (StatusCode, axum::Json<Value>) {
    (
        StatusCode::OK,
        axum::Json(json!({ "status": "ok", "version": crate::version() })),
    )
}

async fn mcp_http_handler(
    State(service): State<McpService>,
    headers: HeaderMap,
    body_bytes: Bytes,
) -> Response {
    let parsed_body = match serde_json::from_slice::<Value>(&body_bytes) {
        Ok(v) => v,
        Err(err) => {
            let resp = jsonrpc_error(Value::Null, -32700, &format!("parse error: {err}"), None);
            return build_http_json_response(StatusCode::OK, PROTOCOL_VERSION, Some(resp));
        }
    };

    let req_proto = headers
        .get_case_insensitive("mcp-protocol-version")
        .map(str::trim)
        .filter(|v| SUPPORTED_PROTOCOL_VERSIONS.contains(v));

    match handle_jsonrpc_with_service(&service, &parsed_body, &headers).await {
        Some(resp) => {
            let echoed_proto = resp
                .get("result")
                .and_then(|r| r.get("protocolVersion"))
                .and_then(Value::as_str)
                .filter(|v| SUPPORTED_PROTOCOL_VERSIONS.contains(v))
                .map(str::to_string)
                .or_else(|| req_proto.map(str::to_string))
                .unwrap_or_else(|| PROTOCOL_VERSION.to_string());
            build_http_json_response(StatusCode::OK, &echoed_proto, Some(resp))
        }
        None => build_http_json_response(
            StatusCode::ACCEPTED,
            req_proto.unwrap_or(PROTOCOL_VERSION),
            None,
        ),
    }
}

fn build_http_json_response(
    status: StatusCode,
    protocol_version: &str,
    body: Option<Value>,
) -> Response {
    let mut resp = match body {
        Some(val) => (status, axum::Json(val)).into_response(),
        None => status.into_response(),
    };
    if let Ok(hdr_val) = HeaderValue::from_str(protocol_version) {
        resp.headers_mut().insert("Mcp-Protocol-Version", hdr_val);
    }
    resp
}

fn validate_sep2243_headers<H: HeaderLookup>(
    method: &str,
    params: &Value,
    http_headers: &H,
) -> std::result::Result<(), String> {
    if let Some(proto) = http_headers.get_case_insensitive("mcp-protocol-version") {
        let trimmed = proto.trim();
        if !SUPPORTED_PROTOCOL_VERSIONS.contains(&trimmed) {
            return Err(format!(
                "unsupported Mcp-Protocol-Version header '{trimmed}'"
            ));
        }
        if method == "initialize" {
            if let Some(param_ver) = params.get("protocolVersion").and_then(Value::as_str) {
                if param_ver.trim() != trimmed {
                    return Err(format!(
                        "Mcp-Protocol-Version header '{trimmed}' mismatches params.protocolVersion '{param_ver}'"
                    ));
                }
            }
        }
    }

    if let Some(hdr_method) = http_headers.get_case_insensitive("mcp-method") {
        let trimmed = hdr_method.trim();
        if trimmed != method {
            return Err(format!(
                "Mcp-Method header '{trimmed}' mismatches JSON-RPC method '{method}'"
            ));
        }
    }

    if let Some(hdr_name) = http_headers.get_case_insensitive("mcp-name") {
        let trimmed = hdr_name.trim();
        match method {
            "tools/call" => {
                let param_name = params.get("name").and_then(Value::as_str).unwrap_or("");
                if trimmed != param_name {
                    return Err(format!(
                        "Mcp-Name header '{trimmed}' mismatches params.name '{param_name}'"
                    ));
                }
            }
            "tasks/get" | "tasks/cancel" | "tasks/result" | "tasks/update" => {
                let task_id = params.get("taskId").and_then(Value::as_str).unwrap_or("");
                if trimmed != task_id {
                    return Err(format!(
                        "Mcp-Name header '{trimmed}' mismatches params.taskId '{task_id}'"
                    ));
                }
            }
            _ => {}
        }
    }

    Ok(())
}

fn is_task_augmented_call(params: &Value, meta: Option<&Value>) -> bool {
    if params.get("task").is_some_and(Value::is_object) {
        return true;
    }
    let meta_flag = |key: &str| -> bool {
        meta.and_then(|m| m.get(key))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    meta_flag("io.modelcontextprotocol/task") || meta_flag("createTask")
}

fn client_supports_tasks_extension(caps: &Value) -> bool {
    caps.get("extensions")
        .and_then(|ext| ext.get("io.modelcontextprotocol/tasks"))
        .is_some_and(|v| !v.is_null())
}

fn build_session_for_telemetry(raw_args: &Value) -> Option<Value> {
    let mut sess_obj = match raw_args.get("_session") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    if !sess_obj.contains_key("session_id") {
        if let Some(baggage_sid) = raw_args.get("_baggage_session_id") {
            if baggage_sid.is_string() || baggage_sid.is_number() {
                sess_obj.insert("session_id".to_string(), baggage_sid.clone());
            }
        }
    }
    if sess_obj.is_empty() {
        None
    } else {
        Some(Value::Object(sess_obj))
    }
}

fn strip_gateway_keys(raw_args: &Value) -> Value {
    let Some(map) = raw_args.as_object() else {
        return raw_args.clone();
    };
    let mut cleaned = Map::with_capacity(map.len());
    for (k, v) in map {
        if !GATEWAY_STRIPPED_KEYS.contains(&k.as_str()) {
            cleaned.insert(k.clone(), v.clone());
        }
    }
    Value::Object(cleaned)
}

fn normalize_tool_definition(mut def: Value) -> Value {
    let Some(obj) = def.as_object_mut() else {
        return def;
    };

    let input_schema = obj
        .entry("inputSchema".to_string())
        .or_insert_with(default_empty_object_schema);
    if let Some(in_obj) = input_schema.as_object_mut() {
        if let Some(Value::Object(props)) = in_obj.get_mut("properties") {
            for k in GATEWAY_STRIPPED_KEYS {
                props.remove(*k);
            }
        }
        in_obj.insert("additionalProperties".to_string(), json!(false));
    }

    def
}

fn default_empty_object_schema() -> Value {
    json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    })
}

fn server_info_json() -> Value {
    json!({
        "name": "zotmcp",
        "version": crate::version()
    })
}

fn server_capabilities_json() -> Value {
    json!({
        "tools": { "listChanged": false },
        "prompts": { "listChanged": false },
        "extensions": {
            "io.modelcontextprotocol/tasks": {}
        }
    })
}

fn build_call_tool_result(payload: Value, is_error: bool) -> Value {
    let text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": payload,
        "isError": is_error
    })
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_error(id: Value, code: i32, message: &str, data: Option<Value>) -> Value {
    let mut err_obj = Map::new();
    err_obj.insert("code".to_string(), json!(code));
    err_obj.insert("message".to_string(), json!(message));
    if let Some(d) = data {
        err_obj.insert("data".to_string(), d);
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": Value::Object(err_obj)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, RwLock};

    use opentelemetry::trace::Status;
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
            Arc::new(RwLock::new(VectorStore::in_memory(8).unwrap())),
            None,
            None,
            Arc::new(AtomicBool::new(false)),
            TelemetryRuntime::for_tests(exporter, None),
        )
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
    async fn initialize_and_discover_never_emit_null_instructions() {
        let exporter = InMemorySpanExporter::default();
        let state = test_state(exporter);
        let headers = HeaderMap::new();

        let disc = handle_jsonrpc_message(
            &state,
            &json!({"jsonrpc":"2.0","id":1,"method":"server/discover","params":{}}),
            &headers,
        )
        .await
        .unwrap();
        assert_instructions_omitted_or_non_empty(&disc["result"], "server/discover");
        assert_eq!(disc["result"]["instructions"], SERVER_INSTRUCTIONS);

        for (idx, ver) in SUPPORTED_PROTOCOL_VERSIONS.iter().enumerate() {
            let init = handle_jsonrpc_message(
                &state,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 10 + idx,
                    "method": "initialize",
                    "params": { "protocolVersion": ver }
                }),
                &headers,
            )
            .await
            .unwrap();
            assert_instructions_omitted_or_non_empty(
                &init["result"],
                &format!("initialize ({ver})"),
            );
            assert_eq!(init["result"]["instructions"], SERVER_INSTRUCTIONS);
        }

        let init_default = handle_jsonrpc_message(
            &state,
            &json!({"jsonrpc":"2.0","id":99,"method":"initialize","params":{}}),
            &headers,
        )
        .await
        .unwrap();
        assert_instructions_omitted_or_non_empty(&init_default["result"], "initialize (default)");
        assert_eq!(init_default["result"]["instructions"], SERVER_INSTRUCTIONS);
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
        assert_eq!(disc["result"]["resultType"], "complete");
        assert_eq!(disc["result"]["protocolVersion"], "2026-07-28");
        assert_eq!(disc["result"]["serverInfo"]["name"], "zotmcp");
        assert_instructions_omitted_or_non_empty(&disc["result"], "server/discover");
        assert_eq!(disc["result"]["ttlMs"], 300_000);
        assert_eq!(disc["result"]["cacheScope"], "public");

        let init = handle_jsonrpc_message(
            &state,
            &json!({"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}),
            &headers,
        )
        .await
        .unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
        assert_instructions_omitted_or_non_empty(&init["result"], "initialize");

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
        assert_eq!(list["result"]["resultType"], "complete");
        assert_eq!(list["result"]["ttlMs"], 300_000);
        assert!(list["result"]["tools"].as_array().unwrap().len() >= 2);

        let call = handle_jsonrpc_message(
            &state,
            &json!({
                "jsonrpc":"2.0",
                "id":4,
                "method":"tools/call",
                "params":{
                    "name":"library_status",
                    "arguments":{
                        "_session":{"session_id":"s-1"},
                        "_meta":{"traceparent":"00-11111111111111111111111111111111-2222222222222222-01"},
                        "_client":{"name":"gw"},
                        "_baggage_session_id":"bs-1"
                    }
                }
            }),
            &headers,
        )
        .await
        .unwrap();
        assert_eq!(call["result"]["isError"], false);
        assert_eq!(call["result"]["structuredContent"]["profile"], "default");

        let bad_call = handle_jsonrpc_message(
            &state,
            &json!({
                "jsonrpc":"2.0",
                "id":5,
                "method":"tools/call",
                "params":{
                    "name":"library_status",
                    "arguments":{"bogus_field": true}
                }
            }),
            &headers,
        )
        .await
        .unwrap();
        assert_eq!(bad_call["result"]["isError"], true);

        state.telemetry.force_flush().unwrap();
        let spans = exporter.get_finished_spans().unwrap();
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].name, "tools/call library_status");
        assert_eq!(spans[0].status, Status::Ok);
        assert!(matches!(spans[1].status, Status::Error { .. }));
    }
}
