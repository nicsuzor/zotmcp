# ZotMCP v2.0.1 Architecture

ZotMCP v2 is a clean-break Rust rewrite of ZotMCP designed around a single static binary, local-first hybrid storage, strict MCP `2026-07-28` protocol conformance, Stage 3 OpenTelemetry instrumentation, and hermetic testability.

## Design Goals

1. **Single Static Rust Appliance**: Compiled with `rusqlite` (`bundled`), `lopdf`, and `rustls-tls`, eliminating Python, `uv`, `poppler-utils`, OpenSSL, and external vector database daemons. Runs in a distroless non-root (`65532:65532`) container image (`< 50 MB`, `< 250 MiB` RSS; legacy Python baseline preserved at git tag `legacy/python-v0.1`, commit `a73ef59`).
2. **Unified Local-First Hybrid Index**: Pairs an ACID SQLite WAL + FTS5 database with an `int8` scalar-quantized vector file (`vectors.sq8`) for low-memory, fast retrieval—eliminating split-brain staleness between cached vector snapshots and live API metadata.
3. **Stdout Purity in `stdio` Mode**: Under `--transport stdio`, `stdout` emits strictly newline-delimited JSON-RPC 2.0 frames. Every log event (`tracing-subscriber`) targets `stderr` (and OTLP when configured).
4. **Hermetic Testability**: All external integrations (Zotero API v3, embedders, OpenAlex) accept configurable base URLs so integration tests execute against local mock HTTP servers.

## Storage Architecture

### SQLite WAL + FTS5 (`ZOTMCP_DB_PATH`)

SQLite operates in Write-Ahead Logging (`journal_mode = WAL`, `synchronous = NORMAL`) with foreign keys enabled:

- **`profiles`**: Configured Zotero library profiles (`profile_name`, `library_type`, `library_id`, `last_synced_version`, `updated_at`).
- **`collections`**: Collection keys, names, parent keys, and profile scoping.
- **`items`**: Normalized bibliographic metadata (`profile`, `item_key`, `version`, `item_type`, `title`, `creators_json`, `year`, `doi`, `citation_key`, `abstract_text`, `tags_json`, `collections_json`, `fulltext_source`, `updated_at`).
- **`fulltext_chunks`**: Ordered text chunks per item (`item_key`, `chunk_index`, `text`, `token_estimate`, `vector_offset`).
- **`items_fts` / `chunks_fts`** (`FTS5`): BM25 full-text indexes over item metadata (title, creators, abstract, tags) and chunk text, kept synchronized with base tables.

### Scalar-Quantized Vector Store (`ZOTMCP_VECTORS_PATH` / `vectors.sq8`)

Dense embeddings (e.g., `gemini-embedding-2`, `voyage`, or `openai` when configured via `EMBEDDER_PROVIDER` / `EMBEDDER_API_KEY`) are quantized to signed 8-bit integers (`i8`) alongside per-vector scale/norm metadata:

- **Storage footprint**: ~4x smaller than float32, keeping tens of thousands of chunks cache-friendly in RAM or page cache.
- **Record layout**: Binary header (magic bytes, format version, dimensionality, record count) followed by fixed-stride records (`item_id` / `chunk_id`, float32 scale/norm header, and `dims` `i8` components).
- **Scoring**: Cosine similarity is computed directly over normalized `i8` dot products, yielding deterministic rankings without an external vector server.
- **Retrieval framing note**: Dense embeddings match literal literature vocabulary more reliably than broad conceptual paraphrases; when semantic recall is thin in a small corpus, narrow or broaden queries using the target literature's literal terms rather than raising `top_k` alone.

## Hybrid Retrieval Pipeline

`search_library` runs complementary retrieval arms over the scoped profile/collection/citation-key allowlist and combines them with Reciprocal Rank Fusion (RRF):

1. **Arm 1 — Dense Semantic Search**: Embeds the query (when an embedder is configured), quantizes the query vector, and scores against `vectors.sq8` records.
2. **Arm 2 — Lexical BM25 (`FTS5`)**: Queries `items_fts` and `chunks_fts` using normalized query terms to capture exact terminology, acronyms, and phrase matches.
3. **Arm 3 — Metadata & Fuzzy Matching**: Matches normalized `citation_key`, DOI, creator surnames, tags, and title substrings/tokens so known-item lookups succeed even when semantic scores are low. Unlike legacy pseudo-hybrid search, exact `author`/`title`/`item_type`/`citation_keys`/year filters perform true union candidate retrieval and never clobber `query`.

Results are fused via `score(doc) = sum(w_arm / (k + rank_arm))`, deduplicated per item (retaining top matching chunk snippets), and returned with explicit hit provenance (`matched_arms`, `score`, `total_candidates`).

## Dual Zotero Sync, Read-Only Guard & `/fulltext` Pipeline

`zotmcp` speaks Zotero Cloud Web API v3 (`wss://stream.zotero.org` WebSocket invalidation + `?since=&include=data,bib` incremental delta sync + `Zotero-Write-Token` idempotency) and the Zotero Local API (`ZOTMCP_MODE=local`):

1. **Incremental Checkpointed Sync (`SyncEngine::sync_once`)**: Streams and checkpoints pages incrementally to SQLite (`src/sync.rs`, `src/db.rs`). `ZoteroClient::send_with_backoff` (`src/zotero.rs`) retries `429`/`500`/`502`/`503`/`504` and transient `reqwest` errors (`MAX_RETRIES=5`).
2. **Read-Only Sync Guard**: `ZOTMCP_SYNC_WRITEBACK_FULLTEXT` defaults strictly to `false` globally and per-profile (`src/config.rs`), keeping `SyncEngine::sync_once` and `read_fulltext` 100% `GET`-only against the Zotero API via `sync_or_extract_attachment_fulltext` (`src/sync.rs`). Explicit full-text writeback to Zotero `/fulltext` occurs only when `ZOTMCP_SYNC_WRITEBACK_FULLTEXT=true` or explicitly during `attach_pdf` (`src/ingest.rs`).
3. **Two-Tier Full-Text Extraction**:
   - **Tier 1 — Zotero `/fulltext`**: Requests `/items/{key}/fulltext` for candidate attachments; when present and passing quality checks, avoids downloading raw binaries.
   - **Tier 2 — Pure-Rust `lopdf` (and optional Mistral OCR) Fallback**: Downloads the PDF attachment and extracts text page-by-page using `lopdf` with Unicode normalization (`NFC`) and optional OCR fallback (`MISTRAL_API_KEY`).
4. **Chunking & Embedding**: Splits extracted text into overlapping chunks, enqueues `EmbedJob` batches when an embedder is configured, and commits metadata, FTS5 rows, and `vectors.sq8` entries.

### Known Sync Boundary Constraints (`v2.0.1`)

- Pre-existing `/fulltext?since` key merging collects all attachment keys into `pdf_attachments` and propagates `extract_pdf_with_ocr_fallback(...).await?` errors (`src/sync.rs`), halting `last_version` advance on corrupt or non-PDF attachment failure.
- On multi-PDF parent items already marked `complete`, a crash between PDF 2's SQLite write and its `EmbedJob` skips re-embedding PDF 2 until the item version bumps, while preserving SQLite `fulltext`/FTS5 (`src/sync.rs`).

## Multi-Library Profiles

Multiple libraries (e.g., personal user library + shared group libraries) are supported through `ZOTMCP_PROFILES_JSON`:

- Each profile binds a logical name to `(library_type, library_id, api_key)` and optional per-profile settings (such as `sync_writeback_fulltext`), maintaining an independent sync version cursor in SQLite.
- Read tools (`search_library`, `get_item`, `read_fulltext`, `list_collections`, `library_status`) accept an optional `library` / profile selector.
- Write tools (`ingest_work`, `update_item`, `attach_pdf`, `add_note`) target a specific profile explicitly or use the single configured default profile, failing fast if ambiguous.

## Scope Boundary: No Literature-Discovery Orchestration in `zotmcp`

Topic-driven literature discovery belongs in the MCP client or user workflow, not in `zotmcp` server code:

- Parsing unstructured bibliographies, evaluating scholarly relevance, choosing Zotero item types, resolving ambiguous near-duplicates, and deciding how to handle paywalled sources require judgment rather than deterministic server transformations.
- `zotmcp` intentionally exposes deterministic search, resolution, deduplication, and write primitives (plus `query_openalex` for structured citation-graph queries) rather than composite `discover()` pipelines.

## MCP `2026-07-28` Transport & Stage 3 OpenTelemetry

### Protocol & Transports

- **Protocol Version**: Native stateless MCP `2026-07-28` JSON-RPC 2.0 (also accepts `2025-11-25` and `2025-06-18`):
  - `server/discover` — Exposes server identity, protocol version, transport capabilities, and tool summary before or alongside initialization (omits unset `instructions` in `src/mcp.rs`).
  - `initialize` — Negotiates capabilities (`tools`, protocol version) and server metadata (omits unset `instructions`).
  - `tools/list` — Returns the 10 tool definitions with JSON Schemas (`jsonschema`-validated).
  - `tools/call` — Dispatches validated tool invocations and returns structured MCP tool results (`structuredContent`).
- **`stdio` Transport**: Reads newline-delimited JSON-RPC requests from `stdin`, writes single-line JSON-RPC responses to `stdout`, and exits cleanly (`0`) on `stdin` EOF. All `tracing` logs go exclusively to `stderr`.
- **Streamable HTTP Transport**: Built on `axum` with HTTP/1.1 & HTTP/2 support, serving `POST /mcp` and health probes `GET /health` / `/healthz`. CLI defaults `--bind` to `127.0.0.1:8080` (`src/cli.rs`); container deployments pass `--bind 0.0.0.0:8024` (see [docs/DEPLOYMENT.md](DEPLOYMENT.md)).

### Stage 3 OpenTelemetry

When `OTEL_EXPORTER_OTLP_ENDPOINT` is configured, `zotmcp` initializes a Stage 3 `Sampler::AlwaysOn` OTLP HTTP/protobuf tracer provider using `TokioOtlpHttpClient` (`src/telemetry.rs`):

- Propagates incoming W3C `traceparent` headers (HTTP) or JSON-RPC `_meta.traceparent` fields (`stdio` & HTTP).
- Emits spans for MCP request handling, individual tool executions, retrieval arms, SQLite/vector scans, Zotero/embedder/OpenAlex upstream HTTP calls, and `sync --once` batches.
- Flushes tracer spans gracefully on shutdown.

## Converged 10-Tool MCP Surface

| Tool | Role | Key Contract |
| :--- | :--- | :--- |
| `search_library` | Hybrid FTS5 + SQ8 vector search | True union candidate retrieval (BM25 + dense + metadata RRF) with exact/fuzzy `author`, `title`, `item_type`, `citation_keys`, and year filters; never clobbers `query`. |
| `get_item` | Full bibliographic & child metadata | Returns complete structured item JSON, native `citationKey`, `Extra` fields, and child attachment inventory (`imported_file` vs `linked_url`). |
| `read_fulltext` | Inline full-text retrieval | Reads indexed PDF full text by parent or attachment key with pagination and character counts; never writes container-local tempfiles and remains 100% `GET`-only against Zotero API (unless opt-in writeback is enabled). |
| `list_collections` | Collection tree discovery | Returns collection keys, names, and `parent_collection` hierarchy for pre-save filing. |
| `library_status` | Index & sync diagnostics | Reports exact unique item count, vector/FTS5 sync watermark (`last_version`), and storage health. |
| `ingest_work` | One-shot resolve, dedupe & store | Resolves DOI, arXiv, ISBN, URL, or legal citation via Crossref + Unpaywall + OpenAlex + Semantic Scholar + `translation-server`; enforces fail-safe dedupe, `%PDF-` magic-byte guard, and explicit `ok` / `partial` / `needs_review` status. |
| `update_item` | Non-destructive metadata patch | Updates fields, `add_tags`, `add_collections`, and `citation_key` with optimistic `version` locking; never deletes or merges items. |
| `attach_pdf` | Stored PDF upload & full-text index | Uploads validated `%PDF-` bytes from URL or local path (in `ZOTMCP_MODE=local`) as `imported_file` and retains explicit writeback of extracted text to Zotero `/fulltext`. |
| `add_note` | Idempotent child note | Attaches HTML-converted note to an item after exact-duplicate check. |
| `query_openalex` | External citation graph discovery | Forward citations, backward references, author works, and paper search using valid OpenAlex range filters (`from_publication_date` / `publication_year`) and explicit 429/5xx error surfacing. Clients should deduplicate DOI variants and note that `cited_by_count:desc` sorting can truncate recent citers on high-citation seeds. |

## Related Documentation

- [Container Deployment](DEPLOYMENT.md) — GHCR container tags, user permissions, and runtime flags
- [Ingestion Route Viability](ingestion-routes.md) — Scholarly source-class routing expectations
- [Ingestion Matcher Test Cases](ingestion-test-cases.md) — 18-case benchmark fixture specification
- [Citation Key Decision](decisions/citation-key-betterbibtex.md) — Zotero native `citationKey` vs `Extra` and BetterBibTeX
