# ZotMCP — Developer & Agent Reference

## Path Discovery & Canonical Sources

Read `.agents/INDEX.md` for repository layout and documentation locations. Do not duplicate facts that live in canonical files — read them directly:

- **Project overview and [academicOps](https://github.com/nicsuzor/academicOps) framework role**: `README.md` (scope boundary in `docs/ARCHITECTURE.md`)
- **Crate version and dependencies**: `Cargo.toml`
- **CLI commands, flags, defaults, and environment variables**: `README.md` (source of truth: `src/cli.rs`, `src/config.rs`, `src/telemetry.rs`, plus `ARXIV_BASE_URL` in `src/ingest.rs`; container bind override in `docs/DEPLOYMENT.md`)
- **System architecture, storage, retrieval, sync guard, MCP tool surface, and OpenTelemetry**: `docs/ARCHITECTURE.md` (tool schemas in `src/tools.rs`, protocol handlers in `src/mcp.rs`)
- **Ingestion route viability and 18-case matcher benchmark**: `docs/ingestion-routes.md`, `docs/ingestion-test-cases.md`
- **Citation-key decision record**: `docs/decisions/citation-key-betterbibtex.md`

## Fail-Fast / Halt Rule

If you cannot do what was asked, **stop and report** — do not search broadly or invent workarounds.

- **Missing Paths**: If a documented path does not exist, halt and report.
- **No Broad Grep**: Never grep `$HOME` or `/` to locate files; use `.agents/INDEX.md` and workspace-relative paths.
- **Tool Failures**: Report tool or command failures verbatim rather than bypassing checks.
- **Hermetic Tests Only**: Never touch live external Zotero accounts, live embedding/reranker/OCR endpoints, or live catalogue APIs in automated tests. All tests must run against hermetic local mock HTTP servers and temporary storage directories.

## Core Invariants

- **Single Rust binary**: Clean-break Rust implementation (`zotmcp`) with zero legacy Python files or runtime dependencies (enforced by `tests/repo_hygiene_and_stdio_purity.rs`; see `docs/ARCHITECTURE.md`).
- **`stdio` `stdout` purity**: In `--transport stdio` mode, `stdout` is strictly reserved for newline-delimited JSON-RPC 2.0 messages. All logs and diagnostics must go to `stderr` (enforced by `tests/repo_hygiene_and_stdio_purity.rs`).
- **Read-only sync default**: Background sync and `read_fulltext` stay `GET`-only against Zotero unless `ZOTMCP_SYNC_WRITEBACK_FULLTEXT=true` is explicitly set, and no MCP tool deletes items (see `README.md` and `docs/ARCHITECTURE.md`).

## Development & Testing Workflow

- **Format check**: `cargo fmt --all -- --check`
- **Lint check**: `cargo clippy --workspace --all-targets -- -D warnings`
- **Test suite**: `cargo test --workspace`

All tests must remain hermetic:
- Use ephemeral temp directories (`std::env::temp_dir()`) for `ZOTMCP_DB_PATH` and `ZOTMCP_VECTORS_PATH`.
- Use local mock HTTP servers (`axum` / `tokio::net::TcpListener`) for Zotero, embedder/reranker/OCR, and OpenAlex/catalogue APIs.
- Keep `stdout` free of tracing/log output in `stdio` transport.

## Public Repository Hygiene

This is a public repository. Never commit private domains, internal task/note IDs, session UUIDs, internal agent names, personal workstation paths, or hardcoded cloud project/bucket identifiers (enforced across files, branch names, and commit history by `tests/repo_hygiene_and_stdio_purity.rs`).
