# Full-text ingestion: add → sync → search

How to add an academic source to the Zotero library so it becomes **full-text
semantically searchable** in ZotMCP, and how to undo a batch import cleanly.

This procedure assumes the Zotero write tools are enabled and credentialed
(`ZOTERO_API_KEY` with **write** scope, `ZOTERO_LIBRARY_ID`, and
`ZOTERO_LIBRARY_TYPE` matching the library, e.g. `group` or `user`).

## Why a *stored* attachment is mandatory

The full-text semantic index is built by the vectorization pipeline
(`scripts/run_vectorization.py`). The pipeline selects PDF attachments
(`attachmentType == application/pdf`) with a downloadable **enclosure href**,
then extracts text with `pdftotext` (`fulltext_item()` is a fallback only). A
`linked_url` attachment stores only a URL — it carries no enclosure href — so
the pipeline skips it entirely. Hence stored bytes are required:

| Attachment type | Tool | Enclosure href (bytes)? | Enters full-text index? |
| --- | --- | --- | --- |
| `linked_url` (link) | `link_attachment` | No | No (metadata only) |
| `imported_file` (bytes) | `resolve_and_create(store_pdf=True)` / `import_attachment` / `upload_attachment` | Yes | Yes (immediately in Zotero `qmode="everything"`, and in ChromaDB after next sync) |

An item with only metadata or a linked URL is searchable by title/author/abstract
but **not** by its body text. To be full-text searchable it needs uploaded PDF
bytes.

## Step 1 — Add the source with a stored PDF

### Preferred one-shot path: `resolve_and_create`

`resolve_and_create` resolves metadata from an identifier (DOI, arXiv ID, ISBN,
web URL, or citation text), matches against the library to prevent duplicates,
tags new items (`incoming_tag="ingested"` by default), and tries every free
open-access PDF location collected from arXiv, Unpaywall, OpenAlex
(`locations[]`), and Semantic Scholar in order:

```text
resolve_and_create(
    identifier="arXiv:2511.21140",      # DOI, arXiv id, ISBN, URL, or citation
    incoming_tag="ingested",            # default; override per batch if desired
    store_pdf=True,                     # default; uploads bytes as stored attachment
)
```

Check `"status"` and `"pdf_attachment"` in the response (`verified` /
`metadata_verified` covers bibliographic metadata only, not PDF availability):

- `status="ok"`, `pdf_attachment="stored"` — PDF bytes were uploaded and
  verified (`index_fulltext=True`). Ready for full-text search in Zotero and
  will enter ChromaDB on the next vectorization sync.
- `status="partial"`, `pdf_attachment="linked"` — all OA PDF locations failed
  (for example due to HTTP 403 bot challenges or HTML landing pages). The item
  has metadata and a `linked_url` link (`notes` / `pdf_attempts` record each
  failed URL and advise passing a manually downloaded PDF to
  `upload_attachment`).
- `pdf_attachment="skipped_existing_item"` — the reference already existed in
  the library **and** already had a stored `imported_file`/`imported_url` PDF
  attachment (or `store_pdf=False`); existing items and attachments are left
  untouched without duplicating the PDF. If an existing matched item lacks a
  stored PDF when `store_pdf=True`, `resolve_and_create` attempts OA PDF
  retrieval across candidate locations and attaches it additively
  (`index_fulltext=True`), returning `status="ok"` (`pdf_attachment="stored"`) or
  `status="partial"` (`pdf_attachment="linked"`).
- `pdf_attachment="none"` — no OA PDF URL was resolved (`status="ok"`,
  metadata-only) or both stored upload and fallback linking failed
  (`status="partial"`).
- `status="needs_review"` — unconfirmed or conflicting ISBN candidates; no item
  was created (`candidates` lists each source's record).

### Attaching a PDF to an existing or partial item

- **From a direct URL** — `import_attachment(item_key="<KEY>", url="<pdf-url>", title="Full Text PDF")`
  downloads the PDF, checks `%PDF-` magic bytes, uploads it as an
  `imported_file` attachment (idempotent by title), and writes extracted text to
  Zotero's full-text endpoint by default (`index_fulltext=True`, overridable
  with `index_fulltext=False`; status reported in `fulltext`).
- **From a local file** — `upload_attachment(item_key="<KEY>", path="/uploads/<file>.pdf", title="Full Text PDF")`
  uploads a PDF staged inside the server's configured upload directory
  (`/uploads` by default, configurable via `ZOTMCP_UPLOAD_DIR`), indexing its
  full text by default (`index_fulltext=True`, overridable with
  `index_fulltext=False`; status reported in `fulltext`). Paths escaping that
  directory (including `..` traversal and external symlinks) are refused,
  `.pdf` files must start with `%PDF-`, and upload success is verified via API
  read-back (idempotent by title, content type, and MD5 hash).

Both paths are safe to retry, and `resolve_and_create` deduplicates the parent
item before writing.

### Reversible tagging

New items added by `resolve_and_create` carry `incoming_tag` (`"ingested"` by
default, or a custom batch tag passed by the caller). To review or undo a batch:

- Call `find_items_live(tag="ingested")` (or your custom batch tag) to inspect
  all items in the batch directly from the Zotero API.
- In the Zotero UI, select the tag in the tag selector → select all items →
  delete.

## Step 2 — Sync the full-text index (incremental, idempotent)

The vectorization pipeline syncs incrementally from its `last_version`
checkpoint. It does **not** re-index the whole library.

```bash
# Run from the repository root:
export ZOTERO_API_KEY=...        # read scope is enough for the sync
export ZOTERO_LIBRARY_ID=...
# Pick up everything new since the last checkpoint:
uv run python scripts/run_vectorization.py run.limit=null
```

Idempotency / safety guarantees (see `src/zotmcp/conf/vectorize.yaml`):

- `pipeline.source.force_full_sync: false` — only items newer than the stored
  `last_version` checkpoint are fetched.
- `VectorStoreExistenceFilter` + `deduplication_strategy: record_id` — items
  already in ChromaDB are skipped before download/embedding. Re-running is safe
  and cheap; it will not duplicate chunks or corrupt the store.
- The checkpoint only advances for items that are actually processed.

Cost: ~$0.002 per **new** item (Gemini Flash citation + `gemini-embedding-001`).
A no-op re-run costs only Zotero API calls.

## Step 3 — Verify it is full-text searchable

Immediately after Step 1 (before the ChromaDB sync runs), verify against the
live Zotero API:

```text
get_item_live("<item_key>")                              # confirm tags and imported_file child
get_fulltext_live("<attachment_key>")                  # confirm Zotero indexed text
find_items_live(query="<body phrase>", qmode="everything")
```

After Step 2 advances the ChromaDB sync:

```text
get_item("<item_key>")                                   # returns full-text chunks from ChromaDB
search("<a distinctive phrase from the paper body>")     # semantic full-text query
```

A successful end-to-end run: `get_item` returns chunk text (not an error) and a
semantic `search` for a phrase that only appears in the body returns the new
item. If `get_item` errors with zero full-text bytes, go back to Step 1 and
confirm `pdf_attachment` was `"stored"`.

## Troubleshooting

- **`status: "partial"` or `pdf_attachment: "linked"` unexpectedly** — every OA
  URL tried returned an HTTP error (e.g. 403 bot challenge) or HTML instead of
  `%PDF-` bytes. Inspect `pdf_attempts` / `notes`, place the downloaded PDF in
  `/uploads` (or `$ZOTMCP_UPLOAD_DIR`), and attach it with `upload_attachment`,
  or pass a direct PDF URL to `import_attachment`.
- **Write returns 403** — confirm (1) `ZOTERO_API_KEY` is set in the server
  environment, (2) the key has **write** permissions on the target library, and
  (3) `ZOTERO_LIBRARY_ID` and `ZOTERO_LIBRARY_TYPE` (`group` for a group
  library, `user` for a personal library) match the target library.
- **Item visible in `get_item_live` / metadata search but not ChromaDB
  full-text** — it has no stored PDF (`pdf_attachment` was `"linked"` or
  `"none"`), or `scripts/run_vectorization.py` has not run since it was added.
