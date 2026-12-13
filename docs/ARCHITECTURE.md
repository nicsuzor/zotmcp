# ZotMCP v2.0.0 Architecture

ZotMCP v2.0.0 is a clean-break Rust rewrite of ZotMCP designed around a single static binary, local-first hybrid storage, strict MCP `2026-07-28` protocol conformance, Stage 3 OpenTelemetry instrumentation, and hermetic testability.

## Design Goals

1. **Zero Runtime Dependencies**: Compiled with `rusqlite` (`bundled`), `lopdf`, and `rustls-tls`, eliminating Python, `uv`, `poppler-utils`, OpenSSL, and external vector database daemons.
2. **Local-First Hybrid Index**: Pair an ACID SQLite WAL + FTS5 database with an int8 scalar-quantized vector file (`vectors.sq8`) for low-memory, fast retrieval.
3. **Stdout Purity in `stdio` Mode**: Under `--transport stdio`, `stdout` emits strictly newline-delimited JSON-RPC 2.0 frames. Every log event (`tracing-subscriber`) targets `stderr`.
4. **Hermetic Testability**: All external integrations (Zotero API v3, Gemini Embeddings, OpenAlex) accept configurable base URLs so integration tests execute against local mock HTTP servers.

## Storage Architecture

### SQLite WAL + FTS5 (`ZOTMCP_DB_PATH`)

SQLite operates in Write-Ahead Logging (`journal_mode = WAL`, `synchronous = NORMAL`) with foreign keys enabled:

- **`profiles`**: Configured Zotero library profiles (`profile_name`, `library_type`, `library_id`, `last_synced_version`, `updated_at`).
- **`collections`**: Collection keys, names, parent keys, and profile scoping.
- **`items`**: Normalized bibliographic metadata (`profile`, `item_key`, `version`, `item_type`, `title`, `creators_json`, `year`, `doi`, `citation_key`, `abstract_text`, `tags_json`, `collections_json`, `fulltext_source`, `updated_at`).
- **`fulltext_chunks`**: Ordered text chunks per item (`item_key`, `chunk_index`, `text`, `token_estimate`, `vector_offset`).
- **`items_fts` / `chunks_fts`** (`FTS5`): BM25 full-text indexes over item metadata (title, creators, abstract, tags) and chunk text, kept synchronized with base tables.

### Scalar-Quantized Vector Store (`ZOTMCP_VECTORS_PATH` / `vectors.sq8`)

Embeddings from `gemini-embedding-001` (3072 float32 dimensions = 12,288 bytes/vector uncompressed) are quantized to signed 8-bit integers (`i8`) alongside per-vector scale/norm metadata:

- **Storage footprint**: ~4x smaller than float32 (~3.1 KB per chunk instead of 12.3 KB), keeping tens of thousands of chunks cache-friendly in RAM or page cache.
- **Record layout**: Binary header (magic bytes, format version, dimensionality, record count) followed by fixed-stride records (`item_id` / `chunk_id`, float32 scale/norm header, and `dims` `i8` components).
- **Scoring**: Cosine similarity is computed directly over normalized `i8` dot products, yielding deterministic rankings without an external vector server.

## 3-Arm Hybrid Retrieval Pipeline

`search_library` runs three complementary retrieval arms over the scoped profile/collection/citation-key allowlist and combines them with Reciprocal Rank Fusion (RRF):

1. **Arm 1 — Dense Semantic Search**: Embeds the query using `gemini-embedding-001` (when configured), quantizes the query vector, and scores against `vectors.sq8` records.
2. **Arm 2 — Lexical BM25 (`FTS5`)**: Queries `items_fts` and `chunks_fts` using normalized query terms to capture exact doctrinal terminology, technical acronyms, and phrase matches.
3. **Arm 3 — Metadata & Fuzzy Matching**: Matches normalized `citation_key`, DOI, creator surnames, tags, and title substrings/tokens so known-item lookups succeed even when semantic scores are low.

Results are fused via `score(doc) = sum(w_arm / (k + rank_arm))`, deduplicated per item (retaining top matching chunk snippets), and returned with explicit hit provenance (`matched_arms`, `score`, `total_candidates`).

## Two-Tier `/fulltext` & Sync Pipeline

`zotmcp sync --once` synchronizes each configured library profile incrementally:

1. **Delta Fetch**: Polls Zotero API v3 (`If-Modified-Since-Version`) for modified items, collections, and deletions since the profile's stored cursor.
2. **Tier 1 — Zotero `/fulltext`**: Requests `/items/{key}/fulltext` for candidate items/attachments. When present and passing quality checks, this avoids downloading raw binaries.
3. **Tier 2 — Pure-Rust `lopdf` Fallback**: If Tier 1 has no usable text, downloads the primary PDF attachment and extracts text page-by-page using `lopdf`, applying Unicode normalization (`NFC`) and basic corruption/garble filtering.
4. **Chunking & Embedding**: Splits extracted text into overlapping chunks, batches embedding requests to `gemini-embedding-001`, and commits metadata, FTS5 rows, and `vectors.sq8` entries cleanly.

## Multi-Library Profiles

Multiple libraries (e.g., personal user library + shared group libraries) are supported through `ZOTMCP_PROFILES`:

- Each profile binds a logical name to `(library_type, library_id, api_key)` and maintains an independent sync version cursor in SQLite.
- Read tools (`search_library`, `get_item`, `read_fulltext`, `list_collections`, `library_status`) accept an optional `profile` parameter (or aggregate across profiles where applicable).
- Write tools (`ingest_work`, `update_item`, `attach_pdf`, `add_note`) target a specific profile explicitly or use the single configured default profile, failing fast if ambiguous.

## MCP `2026-07-28` Transport & Stage 3 OpenTelemetry

### Protocol & Transports

- **Protocol Version**: Targets MCP `2026-07-28` JSON-RPC 2.0 semantics:
  - `server/discover` — Exposes server identity, protocol version, transport capabilities, and tool summary before or alongside initialization.
  - `initialize` — Negotiates capabilities (`tools`, protocol version) and server metadata.
  - `tools/list` — Returns the 10 tool definitions with JSON Schemas (`jsonschema`-validated).
  - `tools/call` — Dispatches validated tool invocations and returns structured MCP tool results.
- **`stdio` Transport**: Reads newline-delimited JSON-RPC requests from `stdin`, writes single-line JSON-RPC responses to `stdout`, and exits cleanly (`0`) on `stdin` EOF. All `tracing` logs go exclusively to `stderr`.
- **Streamable HTTP Transport**: Built on `axum` with HTTP/1.1 & HTTP/2 support on `ZOTMCP_HTTP_ADDR` (default `0.0.0.0:8024`).

### Stage 3 OpenTelemetry

When `OTEL_EXPORTER_OTLP_ENDPOINT` is configured, `zotmcp` initializes an OTLP HTTP/protobuf tracer provider (`opentelemetry-otlp` + `tracing-opentelemetry`):

- Propagates incoming W3C `traceparent` headers (HTTP) or JSON-RPC `_meta.traceparent` fields (`stdio` & HTTP).
- Emits spans for MCP request handling, individual tool executions, each retrieval arm, SQLite/vector scans, Zotero/Gemini/OpenAlex upstream HTTP calls, and `sync --once` batches.
- Flushes tracer spans gracefully on shutdown.

## Converged 10-Tool Surface

| Tool | Category | Purpose |
| --- | --- | --- |
| `search_library` | Retrieval | 3-arm hybrid search (semantic + FTS5 + metadata) with profile/collection/citation-key filters |
| `get_item` | Retrieval | Full metadata, identifiers, tags, collections, and abstract lookup |
| `read_fulltext` | Retrieval | Paginated/chunked full-text reading for an indexed item |
| `list_collections` | Retrieval | Collection hierarchy and item counts |
| `library_status` | Status | Index statistics, profile list, and sync cursor versions |
| `ingest_work` | Write-back | Create/resolve a bibliographic item in Zotero and index locally |
| `update_item` | Write-back | Non-destructive metadata, tag, and collection updates |
| `attach_pdf` | Write-back | Upload PDF attachment to Zotero and extract/index full text |
| `add_note` | Write-back | Attach a child note to an existing Zotero item |
| `query_openalex` | Discovery | Search works, inspect details, forward citations, backward references, and author works |

## Container Packaging

`deploy/Dockerfile` produces a minimal `< 50 MB` container image:

1. **Builder (`rust:1-bookworm`)**: Compiles `cargo build --release --locked` and strips `/usr/src/zotmcp/target/release/zotmcp`.
2. **Runtime (`gcr.io/distroless/cc-debian12:nonroot`)**: Runs as `USER 65532:65532` with only `/usr/local/bin/zotmcp`, exposing port `8024` and defaulting to `serve --transport http`.
