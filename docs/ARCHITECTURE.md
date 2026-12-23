# ZotMCP Architecture

ZotMCP v2 is a clean-break Rust rewrite of ZotMCP designed around a single Rust binary, local-first hybrid storage, strict MCP `2026-07-28` protocol conformance, Stage 3 OpenTelemetry instrumentation, and hermetic testability.

## Design Goals

1. **Single Rust Appliance**: Compiled with `rusqlite` (`bundled`), `lopdf`, and `rustls-tls`, eliminating Python, `uv`, `poppler-utils`, OpenSSL, and external vector database daemons. Runs in a distroless non-root container image (see [docs/DEPLOYMENT.md](DEPLOYMENT.md) for image size and user invariants; legacy Python baseline preserved at git tag `legacy/python-v0.1`, commit `a73ef59`).
2. **Unified Local-First Hybrid Index**: Pairs an ACID SQLite WAL + FTS5 database with an `int8` scalar-quantized vector file (`vectors.sq8`) for low-memory, fast retrieval—eliminating split-brain staleness between cached vector snapshots and live API metadata.
3. **Stdout Purity in `stdio` Mode**: Under `--transport stdio`, `stdout` emits strictly newline-delimited JSON-RPC 2.0 frames. Every log event (`tracing-subscriber`) targets `stderr`; OpenTelemetry spans export via OTLP when configured.
4. **Hermetic Testability**: All external integrations (Zotero API v3, embedders, OpenAlex) accept configurable base URLs so integration tests execute against local mock HTTP servers.

## Storage Architecture

### SQLite WAL + FTS5 (`ZOTMCP_DB_PATH`)

SQLite operates in Write-Ahead Logging (`journal_mode = WAL`, `synchronous = NORMAL`) with foreign keys enabled:

- **`sync_state`**: Per-library incremental sync cursor (`library_id`, `server_id`, `last_version`, `updated_at`).
- **`collections`**: Collection keys, names, parent keys, and `library_id` scoping.
- **`items`**, **`item_tags`**, **`item_collections`**, **`notes`**, **`annotations`**: Normalized bibliographic metadata (`item_key`, `library_id`, `parent_item_key`, `item_type`, `title`, `creators`, `year`, `doi`, `citation_key`, `abstract_text`, `extra`, `status`, `version`, `raw_json`, `updated_at`) plus tag, collection, note, and annotation tables.
- **`fulltext`** and **`chunks`**: Extracted page text (`pages_json`, `source`, page/char counts) and ordered chunk records (`id`, `item_key`, `attachment_key`, `chunk_index`, `page_num`, `section`, `header`, `content`, `deep_link`, `token_count`).
- **`items_fts`** (`FTS5`): Weighted BM25 full-text index (`item_key UNINDEXED`, `title`, `creators`, `citation_key`, `metadata_text`, `fulltext_chunks`, `unicode61 remove_diacritics 2`), kept synchronized with base tables.
- **`mcp_tasks`**: Persistent state for asynchronous `SEP-2663` MCP `tasks/*` calls.

### Scalar-Quantized Vector Store (`ZOTMCP_VECTORS_PATH` / `vectors.sq8`)

Dense embeddings (optional via `EMBEDDER_PROVIDER` / `EMBEDDER_API_KEY` — supporting `voyage` defaulting to `voyage-context-4`, `gemini` defaulting to `gemini-embedding-2`, and `openai` defaulting to `text-embedding-3-small`; see `src/config.rs`) are uniformly quantized to signed 8-bit integers (`i8`):

- **Storage footprint**: ~4x smaller than float32, keeping tens of thousands of chunks cache-friendly in RAM or page cache.
- **Record layout**: 12-byte binary header (`SQ8_MAGIC` + `dim` as `u32` LE; record count derived from file length) followed by fixed-stride records (`chunk_id` as `i64` LE, `min_val` as `f32` LE, `scale` as `f32` LE, and `dim` `i8` components; norms computed in memory on load).
- **Scoring**: Cosine similarity is computed directly against quantized `i8` components using each record's affine `(min_val, scale)` parameters and precomputed norm, yielding deterministic rankings without an external vector server.
- **Retrieval framing note**: Dense embeddings match literal literature vocabulary more reliably than broad conceptual paraphrases; when semantic recall is thin in a small corpus, narrow or broaden queries using the target literature's literal terms rather than raising `limit` alone.

## Hybrid Retrieval Pipeline

`search_library` combines SQL metadata filtering with FTS5 and SQ8 vector retrieval (`src/search.rs`):

1. **Arm A — SQL Metadata Filtering**: `AND`-ed SQL predicates over `library_id`, `doi`, `citation_key`, `collection_key`, `tags`, `item_type`, `year_from`/`year_to`, `author`, and `title` build an allowlist pre-filter when `query` or `similar_to_key` is present, or return direct SQL matches when `mode` is `metadata` or no text/similarity query is provided.
2. **Arm B — Lexical BM25 (`FTS5`)**: Queries `items_fts` with weighted `bm25()` (`title`, `creators`, `citation_key`, `metadata_text`, `fulltext_chunks`) within the SQL allowlist.
3. **Arm C — Dense Semantic Search**: Embeds the query (when an embedder is configured) or uses a seed item's centroid (`similar_to_key`), and scores against `vectors.sq8` records within the SQL allowlist.

Arm B and Arm C candidates are fused via Reciprocal Rank Fusion (`rrf`, `k = 60.0`, default) or `tm2c2` (`mode: "tm2c2"`, `alpha = 0.5`), optionally reranked via Voyage (`RERANKER_PROVIDER` / `RERANKER_API_KEY`, with graceful degradation on failure), deduplicated per item (retaining top matching chunk snippets), and returned with explicit hit provenance (`matched_arms`, `score`, `total_matched`, `fusion`).

## Dual Zotero Sync, Read-Only Guard & `/fulltext` Pipeline

`zotmcp` speaks Zotero Cloud Web API v3 (`wss://stream.zotero.org` WebSocket invalidation + `?since=&include=data,bib` incremental delta sync + `Zotero-Write-Token` idempotency) and the Zotero Local API (`ZOTMCP_MODE=local`):

1. **Incremental Checkpointed Sync (`SyncEngine::sync_once`)**: Streams and checkpoints pages incrementally to SQLite (`src/sync.rs`, `src/db.rs`). `ZoteroClient::send_with_backoff` (`src/zotero.rs`) retries `429`/`500`/`502`/`503`/`504` and transient `reqwest` errors (`MAX_RETRIES=5`).
2. **Read-Only Sync Guard**: `ZOTMCP_SYNC_WRITEBACK_FULLTEXT` defaults strictly to `false` globally and per-profile (`src/config.rs`), keeping `SyncEngine::sync_once` and `read_fulltext` 100% `GET`-only against the Zotero API via `sync_or_extract_attachment_fulltext` (`src/sync.rs`). Explicit full-text writeback to Zotero `/fulltext` occurs only when `ZOTMCP_SYNC_WRITEBACK_FULLTEXT=true` or explicitly when `attach_pdf` or `ingest_work` attaches a PDF (`src/ingest.rs`).
3. **Two-Tier Full-Text Extraction**:
   - **Tier 1 — Zotero `/fulltext`**: Requests `/items/{key}/fulltext` for candidate attachments; when present and passing quality checks, avoids downloading raw binaries.
   - **Tier 2 — Pure-Rust `lopdf` (and optional Mistral OCR) Fallback**: Downloads the PDF attachment and extracts text page-by-page using `lopdf` (expanding common ligatures and cleaning whitespace/line-break hyphens in `src/pdf.rs`) with optional OCR fallback (`MISTRAL_API_KEY`).
4. **Chunking & Embedding**: Splits extracted text into overlapping chunks, commits `fulltext`, `chunks`, and FTS5 rows to SQLite, and enqueues per-item `EmbedJob` work (which updates `vectors.sq8` when an embedder is configured).

### Known Sync Boundary Constraints

- Pre-existing `/fulltext?since` key merging collects all attachment keys into `pdf_attachments` and propagates `extract_pdf_with_ocr_fallback(...).await?` errors (`src/sync.rs`), halting `last_version` advance on corrupt or non-PDF attachment failure.
- On multi-PDF parent items already marked `complete`, a crash between PDF 2's SQLite write and its `EmbedJob` skips re-embedding PDF 2 until the attachment's fulltext version bumps, while preserving SQLite `fulltext`/FTS5 (`src/sync.rs`).

## Multi-Library Profiles

Multiple libraries (e.g., personal user library + shared group libraries) are supported through `ZOTMCP_PROFILES_JSON`:

- Each profile binds a logical name to `(library_type, library_id, api_key)` and optional per-profile settings (such as `sync_writeback_fulltext`), maintaining an independent sync version cursor in SQLite.
- Read tools (`search_library`, `get_item`, `read_fulltext`, `list_collections`, `library_status`) accept an optional `library` selector.
- Write tools (`ingest_work`, `update_item`, `attach_pdf`, `add_note`) target a specified `library` profile or fall back to the active default profile (`src/tools.rs`).

## Scope Boundary: No Literature-Discovery Orchestration in `zotmcp`

Topic-driven literature discovery belongs in the MCP client or user workflow, not in `zotmcp` server code:

- Parsing unstructured bibliographies, evaluating scholarly relevance, choosing Zotero item types, resolving ambiguous near-duplicates, and deciding how to handle paywalled sources require judgment rather than deterministic server transformations.
- `zotmcp` intentionally exposes deterministic search, resolution, deduplication, and write primitives (plus `query_openalex` for structured citation-graph queries) rather than composite `discover()` pipelines.

## MCP `2026-07-28` Transport & Stage 3 OpenTelemetry

### Protocol & Transports

- **Protocol Version**: Native stateless MCP `2026-07-28` JSON-RPC 2.0 (also accepts `2025-11-25` and `2025-06-18`):
  - `server/discover` — Exposes server identity, protocol version, server capabilities (`tools`, `prompts`, `tasks`), `SERVER_INSTRUCTIONS` (`src/mcp.rs`), and the full tool catalog before or alongside initialization.
  - `initialize` — Negotiates capabilities (`tools`, protocol version), server metadata, and `SERVER_INSTRUCTIONS`.
  - `tools/list` — Returns the 10 tool definitions with JSON Schemas (`jsonschema`-validated).
  - `tools/call` — Dispatches validated tool invocations and returns structured MCP tool results (`structuredContent`).
- **`stdio` Transport**: Reads newline-delimited JSON-RPC requests from `stdin`, writes single-line JSON-RPC responses to `stdout`, and exits cleanly (`0`) on `stdin` EOF. All `tracing` logs go exclusively to `stderr`.
- **Streamable HTTP Transport**: Built on `axum` with HTTP/1.1 & HTTP/2 support, serving `POST /mcp` and health probes `GET /health` / `/healthz`. See `src/cli.rs` for the CLI `--bind` default and [docs/DEPLOYMENT.md](DEPLOYMENT.md) for container bind configuration.

### Stage 3 OpenTelemetry

When `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`, `OTEL_EXPORTER_OTLP_ENDPOINT`, or `GENAI_ENGINE_TRACE_ENDPOINT` is configured, `zotmcp` initializes a Stage 3 `Sampler::AlwaysOn` OTLP HTTP/protobuf tracer provider using `TokioOtlpHttpClient` (`src/telemetry.rs`):

- Propagates incoming W3C `traceparent` headers (HTTP) or JSON-RPC `_meta.traceparent` fields (`stdio` & HTTP).
- Emits server spans for `tools/call <tool_name>` executions (`src/mcp.rs` / `src/telemetry.rs`) and client spans for outbound `HTTP <METHOD>` requests (`src/telemetry.rs`).
- Flushes tracer spans gracefully on shutdown.

## Converged 10-Tool MCP Surface

| Tool | Role | Key Contract |
| :--- | :--- | :--- |
| `search_library` | Hybrid FTS5 + SQ8 vector search | SQL metadata pre-filtering (`author`, `title`, `doi`, `citation_key`, `collection_key`, `tags`, `item_type`, `year_from`/`year_to`) combined with FTS5 BM25 + SQ8 vector fusion (`rrf` / `tm2c2`) and optional Voyage reranking. |
| `get_item` | Full bibliographic & child metadata | Returns structured item JSON, resolved `citation_key`, `Extra` fields, notes, and child attachment metadata (`attachment_key`, `content_type`, `filename`, page/char counts, `fulltext_source`). |
| `read_fulltext` | Inline full-text retrieval | Reads or greps indexed PDF full text by parent or attachment key with pagination and character counts; never writes container-local tempfiles and remains 100% `GET`-only against Zotero API (unless opt-in writeback is enabled). |
| `list_collections` | Collection tree discovery | Returns collection keys, names, `parent_key` hierarchy, and `item_count` in tree or flat view. |
| `library_status` | Index & sync diagnostics | Reports indexed item/chunk/vector counts, sync watermark (`library_version`), stream status, and embedder/reranker configuration. |
| `ingest_work` | One-shot resolve, dedupe & store | Resolves DOI, arXiv, ISBN, URL, or legal citation via Crossref, OpenAlex, Unpaywall, `translation-server`, arXiv, DOAB, OAPEN, OpenLibrary, Google Books, LoC SRU, CourtListener, and the citation parser; enforces fail-safe dedupe, `%PDF-` magic-byte guard, and `complete` / `partial` status. |
| `update_item` | Non-destructive metadata patch | Updates `fields` (including `fields.citationKey`), `add_tags`/`remove_tags`, and `add_collections`/`remove_collections` with optimistic `expected_version` locking; never deletes or merges items. |
| `attach_pdf` | Stored PDF upload & full-text index | Uploads validated `%PDF-` bytes from URL, base64 (`pdf_base64`), or local path (in `ZOTMCP_MODE=local`) as `imported_file` and retains explicit writeback of extracted text to Zotero `/fulltext`. |
| `add_note` | Idempotent child note | Attaches HTML-converted note to an item after exact-duplicate check. |
| `query_openalex` | External citation graph discovery | Work details (`work`), forward citations, backward references, author works, and paper search using `publication_year` range filters (`src/openalex.rs`) and explicit 429/5xx error surfacing. Deduplicates DOI variants and compacts list payloads; note that passing `sort: "cited_by_count:desc"` can truncate recent citers on high-citation seeds. |

## Related Documentation

- [Container Deployment](DEPLOYMENT.md) — GHCR container tags, user permissions, and runtime flags
- [Ingestion Route Viability](ingestion-routes.md) — Scholarly source-class routing expectations
- [Ingestion Matcher Test Cases](ingestion-test-cases.md) — 18-case benchmark fixture specification
- [Citation Key Decision](decisions/citation-key-betterbibtex.md) — Zotero native `citationKey` vs `Extra` and BetterBibTeX
