# Decision: Zotero Native `citationKey` Field vs `Extra` and BetterBibTeX

- **Status**: Adopted (`v2.0.1`)
- **Context**: Downstream tools need deterministic citation keys (`citation_key`) for every library item without requiring fragile `Extra`-field parsing or dropping unkeyed items.

## Key Facts About Zotero's Native `citationKey` Field

1. **Native field exists (Zotero 7.0.31+) and is first-class in Zotero 9.0**:
   - Zotero added an official `Citation Key` field (API field name `citationKey`) in 7.0.31 along with auto-migration of known fields from `Extra`.
   - Zotero 9.0 (2026-04-10) added a `Citation Key` column and search-bar support in the desktop UI.
2. **Zotero does NOT auto-generate citation keys**:
   - `citationKey` is a storage slot on every item, empty until populated by BetterBibTeX (BBT), an ingestion client, or manual entry.
3. **Exposed in Zotero Web API v3 and synced natively**:
   - `https://api.zotero.org/itemFields` exposes `{"field": "citationKey", "localized": "Citation Key"}` (confirmed on `journalArticle` and `book` item types), so Web API v3 clients read and write `item['data']['citationKey']` directly.
   - Keys stored in `citationKey` sync natively across Zotero clients without needing to pin keys into `Extra` (`Citation Key:` lines).
   - Modern BetterBibTeX automatically migrates pinned keys from `Extra` into native `citationKey`.

## Implementation in ZotMCP (`v2.0.1`)

- **Ingestion (`ingest_work`)**: Generates unique citation keys (`generate_unique_citation_key` in `src/ingest.rs`) and writes them directly to Zotero's native `citationKey` field (`obj.insert("citationKey", ...)`).
- **Read/Sync Resolution (`effective_citation_key` in `src/db.rs`)**: Resolves each item's effective `citation_key` in priority order so both modern native-field libraries and legacy/unkeyed libraries work cleanly without silently dropping records:
  1. Native schema `citationKey` field (primary authority)
  2. `Extra` field lines (`Citation Key:`, `citationKey:`, or `tex.citationKey:`) as a backward-compatible read fallback
  3. Deterministic fallback `zot:<item_key>` so unkeyed items remain searchable and addressable.
- **Updates (`update_item`)**: Supports updating `citation_key` directly via the native `citationKey` field.

## Sources

- Zotero Web API v3 `https://api.zotero.org/itemFields` and `https://api.zotero.org/itemTypeFields`
- Zotero 9.0 changelog: https://www.zotero.org/support/changelog
- Zotero forum discussions on native `Citation Key` field & BBT generation:
  - https://forums.zotero.org/discussion/129826/zotero-citation-key-generation
  - https://forums.zotero.org/discussion/130917/zotero-8-9-bbt-and-citation-keys
  - https://forums.zotero.org/discussion/129797/what-should-i-do-with-better-bibtex-citation-key-migration
- BetterBibTeX documentation: https://retorque.re/zotero-better-bibtex/
