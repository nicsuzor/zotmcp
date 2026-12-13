//! ZotMCP v2 library crate.

pub mod chunker;
pub mod cli;
pub mod config;
pub mod db;
pub mod embedder;
pub mod error;
pub mod ingest;
pub mod mcp;
pub mod openalex;
pub mod pdf;
pub mod search;
pub mod sync;
pub mod telemetry;
pub mod tools;
pub mod vectors;
pub mod zotero;

/// Returns the crate package version.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
