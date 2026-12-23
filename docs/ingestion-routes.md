# Scholarly Ingestion Route Viability

Empirical route viability by scholarly source class for `ingest_work` and client-side ingestion workflows.

| Source Class | Metadata Authority | Lawful OA PDF Route | Operational Verdict |
| :--- | :--- | :--- | :--- |
| **Journal Articles & Reports with DOI** | Crossref + `translation-server` `/search` (merges volume, issue, pages, publisher, ISSN, ORCID, funder) | Unpaywall + OpenAlex `locations[]` (multi-location fallback to arXiv / institutional repos) | **Fully automated** when an unblocked OA repository copy exists (for example, publisher-to-arXiv or institutional-repository fallbacks). |
| **Commercial Monographs with DOI** | `translation-server` `/search` + Crossref (`book` record) | None (`is_oa: false`) | **Metadata automated**; record created cleanly with `status: "partial"` and no PDF. |
| **Pre-DOI / 20th-Century ISBN Books** | `translation-server` `/search` + Crossref + Open Library + Google Books + LoC SRU + DOAB / OAPEN (merged by source priority in `src/ingest.rs`) | None | **Unguarded**: the merged record is stored with `status: "partial"` and no PDF; there is no cross-source agreement check and no `needs_review` status, so lone Open Library ISBN records can return the wrong work and should be checked by hand. |
| **US Law Reviews without Crossref DOI / SSRN** | Citation parser (AGLC/Bluebook) or publisher landing page | Direct law-review PDF URL when unblocked; SSRN DOIs (`10.2139/ssrn.*`) fail open APIs (`404`/`501`) | **Semi-automated**: match existing library work by title + first author + year (handles repository/HeinOnline-only records with no DOI); use browser capture when bot-blocked. |
| **Australian Law Reviews (AustLII) & Cloudflare Publishers** | Manual/citation record or browser capture (`translation-server` `/web` hits Cloudflare `403`/`500`) | Interactive browser session required (`cf-mitigated: challenge` blocks headless containers) | **Browser fallback**: create or match the canonical metadata stub via `ingest_work` (`status: "partial"`), then attach the PDF via interactive browser capture / Zotero Connector. |

## Key Invariants

- **Stored PDFs over links**: Zotero indexes full text only from stored PDF bytes (`linkMode: imported_file`), never `linked_url`. Every fetched PDF must pass `%PDF-` magic-byte validation so HTML bot-challenge pages are rejected rather than attached.
- **Version-of-record dates**: For DOI works, prefer publisher version-of-record metadata (Crossref) over preprints or aggregators; use `published-print` for `date` and `citationKey` year when present, recording any earlier `published-online` date in `Extra` as `Original Date: YYYY-MM-DD`.
- **Test fixtures**: See [docs/ingestion-test-cases.md](ingestion-test-cases.md) for the 18-case benchmark covering these source classes and deduplication edge cases.
