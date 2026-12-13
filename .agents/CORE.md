# ZotMCP v2 — Developer & Agent Reference

## Path Discovery

Read `.agents/INDEX.md` for repository layout and documentation locations.

## Fail-Fast / Halt Rule

If you cannot do what was asked, **stop and report** — do not search broadly or invent workarounds.

- **Missing Paths**: If a documented path does not exist, halt and report.
- **No Broad Grep**: Never grep `$HOME` or `/` to locate files; use `.agents/INDEX.md` and workspace-relative paths.
- **Tool Failures**: Report tool or command failures verbatim rather than bypassing checks.
- **Hermetic Tests Only**: Never touch live external Zotero accounts, live Gemini endpoints, or live OpenAlex APIs in automated tests. All tests must run against hermetic local mock HTTP servers and temporary storage directories.

## Overview

ZotMCP v2.0.0 is a clean-break Rust replacement for the legacy Python implementation (zero backwards compatibility). It builds as a single static binary (`zotmcp`) with zero runtime dependencies on Python, `uv`, `poppler-utils`, or external vector database services.

Core stack:
- **Protocol**: MCP `2026-07-28` (`stdio` and Streamable HTTP via `axum`) + Stage 3 OpenTelemetry (`tracing` + `opentelemetry-otlp`)
- **Storage**: Embedded SQLite in WAL mode with FTS5 (`rusqlite` bundled) + scalar-quantized int8 vector store (`vectors.sq8`)
- **Retrieval**: 3-arm hybrid search (dense `gemini-embedding-001` int8 cosine similarity + FTS5 BM25 + exact/fuzzy metadata matching) fused via Reciprocal Rank Fusion (RRF)
- **Full-Text Pipeline**: Two-tier extraction — Zotero `/fulltext` endpoint first, pure-Rust `lopdf` PDF extraction fallback
- **Libraries**: Multi-library profile support with incremental Zotero API v3 sync
- **External Discovery**: OpenAlex API integration

## CLI Surface

- `zotmcp serve --transport http|stdio` — Start the MCP server on Streamable HTTP (`0.0.0.0:8024` by default) or newline-delimited JSON-RPC over `stdio`.
- `zotmcp sync --once` — Perform a single incremental sync of configured Zotero library profiles into SQLite + `vectors.sq8`, then exit.
- `zotmcp --version` / `zotmcp --help` — Print version or command usage.

In `--transport stdio` mode, `stdout` is strictly reserved for newline-delimited JSON-RPC 2.0 messages. All logs and diagnostics must go to `stderr`.

## Converged 10-Tool MCP (`2026-07-28`) Surface

### Library Retrieval & Inspection
1. `search_library` — 3-arm hybrid search (semantic + FTS5 BM25 + metadata/fuzzy) across indexed library profiles.
2. `get_item` — Retrieve item metadata, identifiers, collections, tags, and abstract by item key or citation key.
3. `read_fulltext` — Read chunked or paginated full text for a library item.
4. `list_collections` — List Zotero collections and item counts for a library profile.
5. `library_status` — Report local index statistics, sync cursor/version, and profile health.

### Ingestion & Library Write-Back
6. `ingest_work` — Create or resolve a bibliographic work in Zotero (and optionally index locally).
7. `update_item` — Update metadata fields or tags on an existing Zotero item non-destructively.
8. `attach_pdf` — Upload and attach a PDF file to an existing Zotero item and extract/index full text.
9. `add_note` — Attach a structured child note to an existing Zotero item.

### External Discovery
10. `query_openalex` — Unified OpenAlex discovery tool (search works, inspect work details, forward citations, referenced works, and author publications) with lean payload projections.

## Development & Testing Workflow

- **Format check**: `cargo fmt --all -- --check`
- **Lint check**: `cargo clippy --workspace --all-targets -- -D warnings`
- **Test suite**: `cargo test --workspace`

All tests must remain hermetic:
- Use ephemeral temp directories (`std::env::temp_dir()`) for `ZOTMCP_DB_PATH` and `ZOTMCP_VECTORS_PATH`.
- Use local mock HTTP servers (`axum` / `tokio::net::TcpListener`) for Zotero, Gemini, and OpenAlex APIs.
- Keep `stdout` free of tracing/log output in `stdio` transport.

## Public Repository Hygiene

This is a public repository. Never commit private domains, internal task/note IDs, session UUIDs, internal agent names, personal workstation paths, or hardcoded cloud project/bucket identifiers.
