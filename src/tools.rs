//! MCP tool schemas, shared runtime context, and `library_status` / core tool dispatch.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};

use opentelemetry::Context;
use serde_json::{json, Value};

use crate::config::{AppConfig, LibraryProfile};
use crate::db::Database;
use crate::embedder::{Embedder, Reranker};
use crate::search::{search_library, SearchRequest};
use crate::telemetry::TelemetryRuntime;
use crate::vectors::VectorStore;

/// Shared server state passed across MCP `stdio` and HTTP handlers.
#[derive(Clone)]
pub struct AppState {
    pub config: AppConfig,
    pub profile: LibraryProfile,
    pub db: Database,
    pub vectors: Arc<RwLock<VectorStore>>,
    pub embedder: Option<Arc<dyn Embedder>>,
    pub reranker: Option<Arc<dyn Reranker>>,
    pub stream_connected: Arc<AtomicBool>,
    pub telemetry: TelemetryRuntime,
}

/// Return MCP `tools/list` definitions with JSON Schemas.
pub fn tool_definitions() -> Value {
    json!([
        {
            "name": "library_status",
            "description": "Return local Zotero library index status, counts, sync cursor, vector store stats, and stream connectivity.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "_session": { "type": "object" }
                },
                "additionalProperties": true
            }
        },
        {
            "name": "search_library",
            "description": "Hybrid 3-arm search (SQL predicates + FTS5 BM25 + SQ8 vectors) across the synced Zotero library.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "doi": { "type": "string" },
                    "citation_key": { "type": "string" },
                    "collection_key": { "type": "string" },
                    "author": { "type": "string" },
                    "title": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
                },
                "additionalProperties": true
            }
        }
    ])
}

/// Execute an MCP tool call and return `(json_payload, is_error)` for MCP wrapping & OTel span recording.
pub async fn dispatch_tool(
    state: &AppState,
    tool_name: &str,
    arguments: &Value,
    cx: &Context,
) -> std::result::Result<Value, String> {
    match tool_name {
        "library_status" => handle_library_status(state),
        "search_library" => {
            let req: SearchRequest = serde_json::from_value(arguments.clone())
                .map_err(|e| format!("invalid search_library arguments: {e}"))?;
            let resp = search_library(
                &state.db,
                &state.vectors,
                state.embedder.as_ref(),
                state.reranker.as_ref(),
                &req,
                cx,
            )
            .await
            .map_err(|e| e.to_string())?;
            serde_json::to_value(&resp).map_err(|e| e.to_string())
        }
        other => Err(format!("unknown tool '{other}'")),
    }
}

fn handle_library_status(state: &AppState) -> std::result::Result<Value, String> {
    let stats = state
        .db
        .library_stats(&state.profile.library_id)
        .map_err(|e| e.to_string())?;
    let (vector_count, vector_dim) = {
        let guard = state
            .vectors
            .read()
            .map_err(|_| "vector store rwlock poisoned".to_string())?;
        (guard.len(), guard.dim())
    };
    Ok(json!({
        "version": crate::version(),
        "profile": state.profile.name,
        "mode": state.profile.mode,
        "library_id": state.profile.library_id,
        "stream_connected": state.stream_connected.load(std::sync::atomic::Ordering::SeqCst),
        "stats": stats,
        "vectors": {
            "count": vector_count,
            "dim": vector_dim,
        },
        "embedder_configured": state.embedder.is_some(),
        "reranker_configured": state.reranker.is_some(),
    }))
}
