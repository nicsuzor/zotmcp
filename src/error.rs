//! Crate-wide error types with fail-fast classification.

use thiserror::Error;

/// Unified error type for ZotMCP operations.
#[derive(Debug, Error)]
pub enum ZotError {
    #[error("configuration error: {0}")]
    Config(String),

    #[error("telemetry error: {0}")]
    Telemetry(String),

    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),

    #[error("vector store error: {0}")]
    VectorStore(String),

    #[error("PDF extraction error: {0}")]
    Pdf(String),

    #[error("HTTP transport error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("upstream API error ({status}): {message}")]
    Upstream { status: u16, message: String },

    #[error("Zotero version conflict (HTTP 412): {0}")]
    VersionConflict(String),

    #[error("delete operation forbidden because ZOTMCP_ALLOW_DELETE is false")]
    DeleteForbidden,

    #[error("rate limited; retry after {retry_after_secs}s")]
    RateLimited { retry_after_secs: u64 },

    #[error("embedder/reranker error: {0}")]
    Model(String),

    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("invalid argument: {0}")]
    InvalidInput(String),

    #[error("not found: {0}")]
    NotFound(String),
}

/// Crate-wide result alias.
pub type Result<T> = std::result::Result<T, ZotError>;
