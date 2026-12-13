# ZotMCP v2

Clean-break Rust MCP (`2026-07-28`) server for Zotero library search, full-text indexing, library write-back, and OpenAlex literature discovery.

> **v2.0.0 Notice:** ZotMCP v2 is a clean-break rewrite in Rust with zero backwards compatibility with legacy v0/v1 Python deployments, ChromaDB collections, or YAML configs.

## Highlights

- **Single Static Binary**: Pure Rust implementation (`zotmcp`) with bundled SQLite (`rusqlite`), pure-Rust TLS (`rustls`), and pure-Rust PDF extraction (`lopdf`) — no Python, `uv`, `poppler-utils`, or external vector database required.
- **SQLite WAL + FTS5 + `vectors.sq8`**: Metadata, collections, sync cursors, and FTS5 lexical indexes live in SQLite (WAL mode), paired with an int8 scalar-quantized vector file (`vectors.sq8`) for compact, fast semantic similarity search.
- **3-Arm Hybrid Retrieval**: Combines dense semantic vector search (`gemini-embedding-001`, 3072-d quantized to int8), SQLite FTS5 BM25 lexical search, and exact/fuzzy metadata matching (`citation_key`, DOI, title, author) via Reciprocal Rank Fusion (RRF).
- **Two-Tier `/fulltext` Pipeline**: Fetches Zotero's server-side `/fulltext` index first and falls back to downloading PDF attachments and extracting text in-process via `lopdf`.
- **Multi-Library Profiles**: Configure one or more Zotero user or group libraries with isolated sync cursors and per-tool profile selection.
- **MCP `2026-07-28` + Stage 3 OpenTelemetry**: Supports both `stdio` (strictly pure newline-delimited JSON-RPC 2.0 on `stdout`, diagnostics on `stderr`) and Streamable HTTP (`axum` HTTP/1.1 & HTTP/2), with `server/discover` and OTLP trace export.
- **Slim Distroless Container**: Multi-stage Docker build (`rust:1-bookworm` -> `gcr.io/distroless/cc-debian12:nonroot`, `< 50 MB`) running as non-root (`65532:65532`).

## Quickstart

### Build from Source

Requires Rust stable (`>= 1.85`):

```bash
cargo build --release --locked
./target/release/zotmcp --version
```

### Run via Docker

Pull the published container image from GitHub Container Registry and verify the binary version:

```bash
docker pull ghcr.io/nicsuzor/zotmcp:latest
docker run --rm ghcr.io/nicsuzor/zotmcp:latest --version
```

Run the HTTP MCP server with a persistent data volume:

```bash
docker run --rm -p 8024:8024 \
  -v zotmcp-data:/data \
  -e ZOTMCP_DB_PATH=/data/zotmcp.db \
  -e ZOTMCP_VECTORS_PATH=/data/vectors.sq8 \
  -e ZOTERO_API_KEY=... \
  -e ZOTERO_LIBRARY_ID=... \
  -e ZOTERO_LIBRARY_TYPE=group \
  -e GEMINI_API_KEY=... \
  ghcr.io/nicsuzor/zotmcp:latest serve --transport http
```

To build the image locally from source instead, run `docker build -f deploy/Dockerfile -t zotmcp:local .`.

## CLI Commands & Flags

| Command | Description |
| --- | --- |
| `zotmcp serve --transport stdio` | Run the MCP `2026-07-28` server over `stdin`/`stdout` (JSON-RPC 2.0 only on `stdout`; logs on `stderr`). |
| `zotmcp serve --transport http` | Run the Streamable HTTP MCP server (`axum`, default bind `0.0.0.0:8024`). |
| `zotmcp sync --once` | Run a single incremental Zotero sync + two-tier `/fulltext` extraction + embedding pass and exit. |
| `zotmcp --version` | Print the `zotmcp` version and exit. |
| `zotmcp --help` | Display CLI flags and subcommands. |

Common flags on `serve` and `sync`:
- `--transport <stdio|http>` (`serve` only) — Select MCP transport.
- `--bind <ADDR>` / `--port <PORT>` (`serve --transport http`) — Override HTTP bind address/port.
- `--profile <NAME>` — Restrict sync or default queries to a named library profile.
- `--db-path <PATH>` — Path to the SQLite database file (also `ZOTMCP_DB_PATH`).
- `--vectors-path <PATH>` — Path to the `vectors.sq8` file (also `ZOTMCP_VECTORS_PATH`).

## Configuration & Environment Variables

| Variable | Purpose |
| --- | --- |
| `ZOTMCP_DB_PATH` | Path to SQLite WAL database (stores items, collections, FTS5 chunks, and sync cursors). |
| `ZOTMCP_VECTORS_PATH` | Path to `vectors.sq8` scalar-quantized int8 embedding store. |
| `ZOTMCP_HTTP_ADDR` | HTTP listen address for `serve --transport http` (default `0.0.0.0:8024`). |
| `ZOTMCP_PROFILES` | JSON or structured multi-library profile definition mapping profile names to Zotero library IDs, types, and credentials. |
| `ZOTERO_API_KEY` | Zotero Web API v3 key (default single-library profile). |
| `ZOTERO_LIBRARY_ID` | Numeric Zotero user or group library ID. |
| `ZOTERO_LIBRARY_TYPE` | `user` or `group`. |
| `ZOTERO_BASE_URL` | Optional Zotero API base URL override (used for local mock servers in tests). |
| `GEMINI_API_KEY` | Google Gemini API key for `gemini-embedding-001` query and chunk embeddings. |
| `GEMINI_BASE_URL` | Optional Gemini API base URL override (used for local mock servers in tests). |
| `OPENALEX_EMAIL` | Optional polite-pool contact email for OpenAlex requests. |
| `OPENALEX_API_KEY` | Optional OpenAlex API key. |
| `OPENALEX_BASE_URL` | Optional OpenAlex API base URL override (used for local mock servers in tests). |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | Optional OTLP HTTP/protobuf endpoint for Stage 3 OpenTelemetry trace export. |
| `OTEL_SERVICE_NAME` | Service name attached to emitted OTel spans (defaults to `zotmcp`). |
| `RUST_LOG` | `tracing-subscriber` log filter (always emitted to `stderr`, never `stdout`). |

### Multi-Library Profiles

ZotMCP v2 supports multiple Zotero libraries side by side through `ZOTMCP_PROFILES`. Each profile maintains its own `library_type` (`user` or `group`), `library_id`, `api_key`, and incremental `Last-Modified-Version` sync cursor inside SQLite. Tools accept an optional `profile` parameter to target a specific library or search across configured profiles.

## Converged 10-Tool MCP (`2026-07-28`) Surface

### Library Retrieval & Status

1. **`search_library`** — 3-arm hybrid retrieval across the indexed Zotero library combining dense semantic similarity (`vectors.sq8`), SQLite FTS5 BM25, and exact/fuzzy metadata matching, fused via RRF. Supports filtering by `profile`, `collections`, `citation_keys`, `tags`, and result limit.
2. **`get_item`** — Retrieve full metadata, creators, identifiers (DOI, ISBN, citation key), tags, collections, and abstract for an item by Zotero key or citation key.
3. **`read_fulltext`** — Read extracted full text for a library item by chunk range or page/offset window without overflowing context budgets.
4. **`list_collections`** — List Zotero collections, hierarchy keys, and indexed item counts for a library profile.
5. **`library_status`** — Return local index health: schema status, indexed item/chunk/vector counts, configured profiles, and last synced library versions.

### Ingestion & Library Write-Back

6. **`ingest_work`** — Resolve or create a bibliographic work in Zotero (supporting metadata/DOI input and deduplication checks) and update the local index.
7. **`update_item`** — Perform non-destructive updates to an existing Zotero item's metadata fields, tags, or collection memberships.
8. **`attach_pdf`** — Upload a PDF attachment to a Zotero item, run pure-Rust `lopdf` text extraction, and index chunks/vectors locally.
9. **`add_note`** — Create a child note attached to a Zotero item.

### External Literature Discovery

10. **`query_openalex`** — Unified OpenAlex discovery tool supporting work search, work detail lookup, forward citations, referenced works, and author publication discovery with lean default payload projections and optional field opt-in.

## MCP Client Integration

### `stdio` Transport

```json
{
  "mcpServers": {
    "zotmcp": {
      "command": "zotmcp",
      "args": ["serve", "--transport", "stdio"],
      "env": {
        "ZOTMCP_DB_PATH": "/data/zotmcp.db",
        "ZOTMCP_VECTORS_PATH": "/data/vectors.sq8",
        "ZOTERO_API_KEY": "your-zotero-key",
        "ZOTERO_LIBRARY_ID": "123456",
        "ZOTERO_LIBRARY_TYPE": "group",
        "GEMINI_API_KEY": "your-gemini-key"
      }
    }
  }
}
```

### Streamable HTTP Transport

Start the server:

```bash
zotmcp serve --transport http
```

Point any MCP `2026-07-28` client at `http://localhost:8024/mcp`.

## Development & Testing

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

All tests in this repository are strictly hermetic: they spin up local mock HTTP servers (`axum` / `tokio`) and ephemeral temp directories, and never connect to live external Zotero, Gemini, or OpenAlex accounts.

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for storage formats, retrieval internals, and observability design.
