"""Thin pyzotero wrapper for Zotero write operations.

All operations are synchronous — the MCP server wraps them in
asyncio.run_in_executor where needed.

Requires env vars:
    ZOTERO_API_KEY    — Zotero API key with write access
    ZOTERO_LIBRARY_ID — Numeric group/user library ID
    ZOTERO_LIBRARY_TYPE — "group" (default) or "user"
"""

from __future__ import annotations

import hashlib
import io
import logging
import mimetypes
import os
import re
import shutil
import tempfile
import time
from pathlib import Path
from typing import Optional

import httpx
from pyzotero import zotero
from pyzotero import zotero_errors as ze

from zotmcp.citekey import make_citation_key
from zotmcp.matching import (
    REVIEW_TAG,
    MatchDecision,
    decide,
    first_author_surname,
    normalize_doi,
    normalize_isbn,
    normalize_title,
    year_of,
)

logger = logging.getLogger(__name__)

RATE_LIMIT_RETRIES = 3
RATE_LIMIT_BACKOFF_BASE = 2  # seconds

# The group library is large and Zotero's search is slow and uneven (a single
# items(q=...) call has taken 28s while the next took 1s), so reads get a long
# timeout and are retried on timeout. After the last attempt the lookup RAISES:
# the writer never falls back to creating an item without a completed match check.
ZOTERO_TIMEOUT = float(os.environ.get("ZOTMCP_ZOTERO_TIMEOUT", "90"))
LOOKUP_ATTEMPTS = 3
LOOKUP_BACKOFF = 2.0  # seconds, doubled each retry
CANDIDATE_LIMIT = 50
CANDIDATE_PAGES = 4  # up to 200 candidates per query

# PDF download tuning. arXiv/Unpaywall/publisher hosts often require a UA and
# redirect-following; a generous timeout covers large scanned PDFs.
PDF_DOWNLOAD_TIMEOUT = 60.0
PDF_DOWNLOAD_UA = (
    "Mozilla/5.0 (compatible; zotmcp/1.0; +https://github.com/zotmcp) "
    "academic-library-ingest"
)
PDF_MAX_BYTES = 100 * 1024 * 1024  # 100 MB guard against runaway downloads

DEFAULT_UPLOAD_DIR = "/uploads"
UPLOAD_DIR_ENV = "ZOTMCP_UPLOAD_DIR"


def get_upload_dir() -> Path:
    """Return the resolved directory from which ``upload_attachment`` may read files."""
    raw = os.environ.get(UPLOAD_DIR_ENV, "").strip() or DEFAULT_UPLOAD_DIR
    resolved = Path(raw).resolve()
    if resolved == Path("/"):
        raise ZoteroWriteError(
            f"{UPLOAD_DIR_ENV} must not resolve to the filesystem root '/'; "
            f"configure a dedicated upload folder (default {DEFAULT_UPLOAD_DIR})"
        )
    return resolved


# Full text sent to Zotero's fulltext endpoint for a PDF zotmcp itself stored. Zotero
# clients cap indexing in the same region; the rest of a very long PDF is simply not
# indexed (indexedPages < totalPages says so).
FULLTEXT_MAX_CHARS = 500_000
FIND_PAGE = 100
FIND_MAX = 500


def extract_pdf_text(
    pdf: bytes, max_chars: int = FULLTEXT_MAX_CHARS
) -> tuple[str, int, int]:
    """Text of a PDF as (text, indexed_pages, total_pages), stopping at ``max_chars``."""
    from pdfminer.high_level import extract_pages
    from pdfminer.layout import LTTextContainer
    from pdfminer.pdfpage import PDFPage

    chunks: list[str] = []
    chars = 0
    indexed = 0
    for layout in extract_pages(io.BytesIO(pdf)):
        page = "".join(
            el.get_text() for el in layout if isinstance(el, LTTextContainer)
        )
        chunks.append(page)
        chars += len(page)
        indexed += 1
        if chars >= max_chars:
            break
    total = sum(1 for _ in PDFPage.get_pages(io.BytesIO(pdf)))
    return "".join(chunks).replace("\x00", "")[:max_chars], indexed, total


def _isbn10_check(core9: str) -> str:
    """ISBN-10 check character for its first nine digits."""
    total = sum((10 - i) * int(d) for i, d in enumerate(core9))
    c = (11 - total % 11) % 11
    return "X" if c == 10 else str(c)


def _safe_pdf_filename(title: str) -> str:
    """Derive a filesystem-safe ``<title>.pdf`` basename from an item title.

    The basename becomes the stored filename in Zotero (pyzotero sends
    ``Path(path).name``), so keep it readable but free of path separators and
    control characters.
    """
    base = re.sub(r"[^\w\-. ]+", "_", (title or "Full Text PDF").strip())
    base = re.sub(r"\s+", " ", base).strip(" ._") or "Full Text PDF"
    base = base[:120]  # keep well under filesystem limits
    if not base.lower().endswith(".pdf"):
        base += ".pdf"
    return base


def _normalize_doi(doi: str) -> str:
    """Strip URL prefix and lowercase DOI for comparison (see matching.normalize_doi)."""
    return normalize_doi(doi)


class ZoteroWriteError(Exception):
    """Structured Zotero write error."""

    def __init__(self, message: str, status_code: int | None = None):
        super().__init__(message)
        self.status_code = status_code


def is_stored_pdf_attachment(child: dict) -> bool:
    """Return True if a child attachment dict represents a stored PDF attachment."""
    data = child.get("data", child) if isinstance(child, dict) else {}
    if not isinstance(data, dict):
        return False
    if data.get("itemType") != "attachment":
        return False
    if data.get("linkMode") not in ("imported_file", "imported_url"):
        return False
    content_type = str(data.get("contentType") or "").strip().lower()
    if content_type:
        return content_type == "application/pdf" or "pdf" in content_type
    filename = str(data.get("filename") or "").strip().lower()
    title = str(data.get("title") or "").strip().lower()
    return filename.endswith(".pdf") or title.endswith(".pdf") or "pdf" in title


class ZoteroWriter:
    """Thin pyzotero wrapper for write operations. Initialised from env vars."""

    def __init__(self):
        api_key = os.environ.get("ZOTERO_API_KEY")
        library_id = os.environ.get("ZOTERO_LIBRARY_ID")
        if not api_key:
            raise ValueError("ZOTERO_API_KEY environment variable is required")
        if not library_id:
            raise ValueError("ZOTERO_LIBRARY_ID environment variable is required")
        library_type = os.environ.get("ZOTERO_LIBRARY_TYPE", "group")
        self._zot = zotero.Zotero(library_id, library_type, api_key)
        # pyzotero passes its module-level `timeout` explicitly on every GET, which
        # overrides the client's own; set both.
        zotero.timeout = ZOTERO_TIMEOUT
        self._zot.client.timeout = httpx.Timeout(ZOTERO_TIMEOUT)

    def _retry_on_rate_limit(self, fn, *args, **kwargs):
        """Call fn with exponential backoff on HTTP 429 responses."""
        last_exc = None
        for attempt in range(RATE_LIMIT_RETRIES):
            try:
                return fn(*args, **kwargs)
            except Exception as e:
                # pyzotero raises httpx.HTTPStatusError or custom errors;
                # detect 429 by checking the string representation
                if "429" in str(e):
                    # attempt starts at 0; +1 makes the first backoff equal
                    # RATE_LIMIT_BACKOFF_BASE seconds (the documented base).
                    wait = RATE_LIMIT_BACKOFF_BASE ** (attempt + 1)
                    logger.warning(
                        f"Rate limited (429), retry {attempt + 1}/{RATE_LIMIT_RETRIES} in {wait}s"
                    )
                    time.sleep(wait)
                    last_exc = e
                else:
                    raise
        raise last_exc  # type: ignore[misc]

    def get_current_version(self, item_key: str) -> int:
        """Get the current version of an item for optimistic locking."""
        items = self._retry_on_rate_limit(self._zot.items, itemKey=item_key)
        if not items:
            raise ZoteroWriteError(f"Item {item_key} not found")
        return items[0]["version"]

    def _lookup(self, fn, *args, **kwargs):
        """Read call with rate-limit backoff and timeout retry; raises if it never completes.

        A timeout is not "no match": after LOOKUP_ATTEMPTS the error propagates so the
        caller cannot proceed to a write on an unfinished duplicate check.
        """
        delay = LOOKUP_BACKOFF
        for attempt in range(1, LOOKUP_ATTEMPTS + 1):
            try:
                return self._retry_on_rate_limit(fn, *args, **kwargs)
            except httpx.TimeoutException as e:
                logger.warning(
                    f"Zotero lookup timed out (attempt {attempt}/{LOOKUP_ATTEMPTS}): {e!r}"
                )
                if attempt == LOOKUP_ATTEMPTS:
                    raise ZoteroWriteError(
                        f"Zotero lookup timed out {LOOKUP_ATTEMPTS} times "
                        f"({ZOTERO_TIMEOUT:.0f}s each); refusing to continue without "
                        "a completed duplicate check"
                    ) from e
                time.sleep(delay)
                delay *= 2

    def find_candidates(self, metadata: dict) -> list[dict]:
        """Fetch library items that could be the incoming reference.

        Queries, unioned by key: the DOI and the ISBN (13 and 10 digit forms) over all
        fields (finds identifiers held in Extra), the leading title words, and
        first-author surname + year. Any query that cannot complete raises (see
        ``_lookup``).
        """
        queries: list[dict] = []
        doi = normalize_doi(metadata.get("doi", "") or "")
        if doi:
            queries.append({"q": doi, "qmode": "everything"})
        isbn = normalize_isbn((metadata.get("fields") or {}).get("ISBN", "") or "")
        if isbn:
            queries.append({"q": isbn, "qmode": "everything"})
            if isbn.startswith("978"):
                queries.append(
                    {"q": isbn[3:12] + _isbn10_check(isbn[3:12]), "qmode": "everything"}
                )
        tokens = normalize_title(metadata.get("title", "") or "").split()[:7]
        if tokens:
            queries.append({"q": " ".join(tokens)})
        author = first_author_surname(metadata.get("creators"))
        year = year_of(metadata.get("date", "") or "")
        if author and year:
            queries.append({"q": f"{author} {year}"})

        found: dict[str, dict] = {}
        for kw in queries:
            for start in range(0, CANDIDATE_PAGES * CANDIDATE_LIMIT, CANDIDATE_LIMIT):
                page = (
                    self._lookup(
                        self._zot.items,
                        itemType="-attachment",
                        limit=CANDIDATE_LIMIT,
                        start=start,
                        **kw,
                    )
                    or []
                )
                for item in page:
                    found.setdefault(item["key"], item)
                if len(page) < CANDIDATE_LIMIT:
                    break
        return list(found.values())

    def find_items(
        self,
        tag: Optional[str] = None,
        query: Optional[str] = None,
        qmode: Optional[str] = None,
        item_type: Optional[str] = None,
        limit: int = FIND_MAX,
    ) -> dict:
        """List top-level library items by tag and/or search, straight from the API.

        ``tag`` is Zotero's exact tag filter; ``query`` with ``qmode="everything"``
        searches all fields AND the full text of stored attachments (a parent whose
        attachment text matches is returned). Pages through the results (paced by
        ``_lookup``) up to ``limit`` items; ``truncated`` says more exist.
        """
        if qmode not in (None, "titleCreatorYear", "everything"):
            raise ZoteroWriteError("qmode must be 'titleCreatorYear' or 'everything'")
        if not (tag or query):
            raise ZoteroWriteError("Give a tag or a query")
        kw: dict = {}
        if tag:
            kw["tag"] = tag
        if query:
            kw["q"] = query
            kw["qmode"] = qmode or "titleCreatorYear"
        if item_type:
            kw["itemType"] = item_type
        limit = max(1, min(int(limit), FIND_MAX))
        out: list[dict] = []
        start = 0
        truncated = False
        while True:
            want = min(FIND_PAGE, limit - len(out))
            page = self._lookup(self._zot.top, limit=want, start=start, **kw) or []
            out.extend(self._summarise(i) for i in page)
            start += len(page)
            if len(page) < want:
                break
            if len(out) >= limit:
                more = self._lookup(self._zot.top, limit=1, start=start, **kw) or []
                truncated = bool(more)
                break
        return {"count": len(out), "truncated": truncated, "items": out}

    def list_collections(self) -> dict:
        """List all collections in the Zotero library straight from the API.

        Returns:
            {"count": int, "collections": [{"key", "name", "parent_collection"}, ...]}
        """
        collections: list[dict] = []
        seen: set[str] = set()
        start = 0
        while True:
            page = (
                self._lookup(
                    self._zot.collections,
                    limit=FIND_PAGE,
                    start=start,
                )
                or []
            )
            for col in page:
                data = col.get("data", {}) if isinstance(col, dict) else {}
                key = col.get("key") or data.get("key")
                if not key or key in seen:
                    continue
                seen.add(key)
                raw_parent = data.get("parentCollection")
                parent = (
                    raw_parent.strip()
                    if isinstance(raw_parent, str) and raw_parent.strip()
                    else None
                )
                collections.append(
                    {
                        "key": key,
                        "name": data.get("name", ""),
                        "parent_collection": parent,
                    }
                )
            start += len(page)
            if len(page) < FIND_PAGE:
                break
        return {"count": len(collections), "collections": collections}

    def match_reference(self, metadata: dict) -> tuple[MatchDecision, list[dict]]:
        """Run the fail-safe matcher (see ``zotmcp.matching``) against live candidates."""
        candidates = self.find_candidates(metadata)
        incoming = {
            "title": metadata.get("title", ""),
            "creators": metadata.get("creators"),
            "date": metadata.get("date", ""),
            "doi": metadata.get("doi", ""),
            "isbn": (metadata.get("fields") or {}).get("ISBN", ""),
            "url": metadata.get("url", ""),
            "itemType": metadata.get("itemType", ""),
        }
        return decide(incoming, candidates), candidates

    def read_item(self, item_key: str, full: bool = False) -> dict:
        """Read an item (and its children) straight from the Zotero API.

        Unlike the search/get_item tools this never touches the local vector cache,
        so an item created a moment ago is visible.

        Args:
            item_key: Zotero item key.
            full: When True, return all fields from ``item["data"]`` (including
                abstractNote, ISSN, journalAbbreviation, language, rights,
                accessDate, libraryCatalog, and full extra).
        """
        item = self._lookup(self._zot.item, item_key)
        if not item or "data" not in item:
            raise ZoteroWriteError(f"Item {item_key} not found")
        children = self._lookup(self._zot.children, item_key) or []
        base = self._full_record(item) if full else self._summarise(item)
        return {
            **base,
            "children": [
                {
                    "key": c.get("key"),
                    "itemType": c["data"].get("itemType"),
                    "title": c["data"].get("title", ""),
                    "linkMode": c["data"].get("linkMode"),
                    "contentType": c["data"].get("contentType"),
                    "filename": c["data"].get("filename"),
                    "md5": c["data"].get("md5"),
                    "url": c["data"].get("url"),
                }
                for c in children
            ],
        }

    @staticmethod
    def _full_record(item: dict) -> dict:
        d = item.get("data", {})
        out = {
            "key": item.get("key") or d.get("key"),
            "version": item.get("version") or d.get("version"),
        }
        for k, v in d.items():
            if k in ("key", "version", "tags"):
                continue
            out[k] = v
        out["tags"] = [t["tag"] for t in d.get("tags", [])]
        return out

    @staticmethod
    def _summarise(item: dict) -> dict:
        d = item.get("data", {})
        keep = (
            "itemType",
            "title",
            "creators",
            "date",
            "DOI",
            "ISBN",
            "url",
            "citationKey",
            "volume",
            "issue",
            "pages",
            "publisher",
            "publicationTitle",
            "edition",
            "extra",
            "collections",
        )
        out = {
            "key": item.get("key") or d.get("key"),
            "version": item.get("version") or d.get("version"),
        }
        out.update({k: d[k] for k in keep if k in d})
        out["tags"] = [t["tag"] for t in d.get("tags", [])]
        return out

    def create_item(
        self,
        item_type: str,
        metadata: dict,
        collection_key: Optional[str] = None,
        dedupe_by: str = "match",
        incoming_tag: Optional[str] = None,
        tags: Optional[list[str]] = None,
        set_citation_key: bool = True,
    ) -> dict:
        """Create a new Zotero item, unless the reference is already in the library.

        Args:
            item_type: Zotero item type, e.g. "journalArticle", "preprint".
            metadata: title, creators, date, doi, url, abstractNote, publicationTitle,
                extra, and ``fields``: any other Zotero field by its Zotero name
                (volume, issue, pages, publisher, ISBN, edition, place, ...). A field
                the item type lacks is kept as a ``name: value`` line in Extra.
            collection_key: Zotero collection key to add the item to.
            dedupe_by: "match" (default) runs the fail-safe matcher in
                ``zotmcp.matching`` before writing; "none" always creates.
            incoming_tag: Tag added to mark agent-ingested items.
            tags: Further tags for the new item.
            set_citation_key: Set a native citationKey on the new item.

        Fail-safe: an existing item is NEVER modified or merged. A confident match
        returns that item untouched (no tag added, no field changed). A fuzzy match
        creates a new item tagged ``zotmcp-review/possible-duplicate`` whose Extra
        names the candidate keys. A lookup that cannot complete raises.

        Returns:
            {"item_key", "created", "existing_key", "matched_by", "match", "item"...}
            ``item`` is the record read back from the API after creation.
        """
        if dedupe_by == "match" and not (metadata.get("title") or metadata.get("doi")):
            raise ZoteroWriteError(
                "Cannot run the duplicate check without a title or DOI"
            )
        decision: Optional[MatchDecision] = None
        candidates: list[dict] = []
        if dedupe_by == "match":
            decision, candidates = self.match_reference(
                {**metadata, "itemType": item_type}
            )
            if decision.status == "match":
                logger.info(
                    f"Reference already in library as {decision.key} "
                    f"(rule {decision.rule}); not creating, not modifying"
                )
                return {
                    "item_key": decision.key,
                    "created": False,
                    "existing_key": decision.key,
                    "matched_by": decision.rule,
                    "match": decision.as_dict(),
                }
        elif dedupe_by != "none":
            raise ZoteroWriteError(
                f"Unknown dedupe_by {dedupe_by!r}; use 'match' or 'none'"
            )

        template = self._retry_on_rate_limit(self._zot.item_template, item_type)

        # Fill in standard fields (only set if the template has the field)
        for tkey, mkey in (
            ("title", "title"),
            ("creators", "creators"),
            ("date", "date"),
            ("DOI", "doi"),
            ("url", "url"),
            ("abstractNote", "abstractNote"),
            ("publicationTitle", "publicationTitle"),
        ):
            if tkey in template and mkey in metadata:
                template[tkey] = metadata[mkey]

        extra_lines = [
            ln for ln in str(metadata.get("extra", "") or "").splitlines() if ln.strip()
        ]
        in_extra: list[str] = []
        for name, value in (metadata.get("fields") or {}).items():
            if value in (None, ""):
                continue
            if name in template:
                template[name] = value
            else:
                extra_lines.append(f"{name}: {value}")
                in_extra.append(name)
        if decision is not None and decision.status == "review":
            extra_lines.append(
                "possible-duplicate-of: " + " ".join(decision.review_keys)
            )
        if "extra" in template and extra_lines:
            template["extra"] = "\n".join(extra_lines)

        citation_key = ""
        if set_citation_key and "citationKey" in template:
            citation_key = make_citation_key(
                metadata.get("creators"),
                metadata.get("title", ""),
                metadata.get("date", ""),
            )
            taken = {c.get("data", {}).get("citationKey") for c in candidates}
            base, n = citation_key, 0
            while citation_key and citation_key in taken:
                n += 1
                citation_key = f"{base}{chr(96 + n)}" if n <= 26 else f"{base}{n}"
            template["citationKey"] = citation_key

        new_tags = list(template.get("tags", []))
        for t in [incoming_tag, *(tags or [])]:
            if t and {"tag": t} not in new_tags:
                new_tags.append({"tag": t})
        if decision is not None and decision.status == "review":
            new_tags.append({"tag": REVIEW_TAG})
        template["tags"] = new_tags

        if collection_key:
            template["collections"] = [collection_key]

        result = self._retry_on_rate_limit(self._zot.create_items, [template])
        success = result.get("success", {})
        if not success:
            failed = result.get("failed", {})
            raise ZoteroWriteError(f"Failed to create item: {failed}")
        item_key = list(success.values())[0]
        logger.info(f"Created Zotero item {item_key} (type={item_type})")

        out: dict = {
            "item_key": item_key,
            "created": True,
            "existing_key": None,
            "citation_key": citation_key or None,
            "fields_in_extra": in_extra,
        }
        if decision is not None:
            out["match"] = decision.as_dict()
            if decision.status == "review":
                out["review_keys"] = decision.review_keys
        out.update(self._read_back(item_key, template))
        return out

    def _read_back(self, item_key: str, sent: dict) -> dict:
        """Read the new item back from the API and report any field that did not stick."""
        try:
            item = self._lookup(self._zot.item, item_key)
            summary = self._summarise(item)
        except Exception as e:  # report, never hide, and never undo the create
            return {"read_back": False, "read_back_error": str(e)}
        mismatches = [
            f
            for f in (
                "title",
                "date",
                "DOI",
                "url",
                "citationKey",
                "volume",
                "issue",
                "pages",
                "publisher",
                "ISBN",
                "edition",
            )
            if sent.get(f) and summary.get(f) != sent[f]
        ]
        return {"read_back": True, "item": summary, "read_back_mismatches": mismatches}

    def update_item(
        self,
        item_key: str,
        patch: Optional[dict] = None,
        version: Optional[int] = None,
        *,
        add_tags: Optional[list[str]] = None,
        tags: Optional[list[str]] = None,
        add_collections: Optional[list[str]] = None,
        collections: Optional[list[str]] = None,
    ) -> dict:
        """Non-destructively patch an item without deleting or merging it.

        Existing ``tags`` and ``collections`` are preserved untouched unless
        explicitly updated via ``add_tags``/``tags`` or
        ``add_collections``/``collections`` (or included in ``patch``).

        Args:
            item_key: Zotero item key.
            patch: Fields to merge into existing item data.
            version: Optional optimistic lock — if provided and doesn't match
                     current server version, returns a version_conflict error.
            add_tags: Tags to append to existing tags (deduplicated).
            tags: Explicit replacement list of tag names (mutually exclusive with
                ``add_tags``).
            add_collections: Collection keys to append to existing collections
                (deduplicated).
            collections: Explicit replacement list of collection keys (mutually
                exclusive with ``add_collections``).

        Returns:
            {"ok": True, "item_key": str, "new_version": int, ...} on success.
            {"ok": False, "item_key": str, "error": "version_conflict",
             "new_version": int} on conflict.
        """
        patch_data = dict(patch or {})
        protected = {"deleted", "key", "version"}
        forbidden = sorted(protected & set(patch_data))
        if forbidden:
            raise ZoteroWriteError(
                f"Refusing to modify protected/destructive fields: {', '.join(forbidden)}"
            )
        if tags is not None and add_tags is not None:
            raise ZoteroWriteError("Pass either tags or add_tags, not both")
        if collections is not None and add_collections is not None:
            raise ZoteroWriteError(
                "Pass either collections or add_collections, not both"
            )
        if (
            not patch_data
            and add_tags is None
            and tags is None
            and add_collections is None
            and collections is None
        ):
            raise ZoteroWriteError("No updates provided for update_item")

        items = self._retry_on_rate_limit(self._zot.items, itemKey=item_key)
        if not items:
            raise ZoteroWriteError(f"Item {item_key} not found")
        item = items[0]

        current_version = item["version"]
        if version is not None and current_version != version:
            return {
                "ok": False,
                "item_key": item_key,
                "error": "version_conflict",
                "new_version": current_version,
            }

        # Apply patch to item data while preserving existing tags/collections unless updated
        updated_data = dict(item["data"])
        updated_data.update(patch_data)

        if add_tags is not None:
            merged_tags = list(item["data"].get("tags", []))
            seen_tags = {
                t.get("tag")
                for t in merged_tags
                if isinstance(t, dict) and t.get("tag")
            }
            for tag in add_tags:
                clean = tag.strip() if isinstance(tag, str) else ""
                if clean and clean not in seen_tags:
                    merged_tags.append({"tag": clean})
                    seen_tags.add(clean)
            updated_data["tags"] = merged_tags
        elif tags is not None:
            updated_data["tags"] = [
                {"tag": t.strip()} for t in tags if isinstance(t, str) and t.strip()
            ]

        if add_collections is not None:
            merged_cols = list(item["data"].get("collections", []))
            seen_cols = set(merged_cols)
            for col in add_collections:
                clean = col.strip() if isinstance(col, str) else ""
                if clean and clean not in seen_cols:
                    merged_cols.append(clean)
                    seen_cols.add(clean)
            updated_data["collections"] = merged_cols
        elif collections is not None:
            updated_data["collections"] = [
                c.strip() for c in collections if isinstance(c, str) and c.strip()
            ]

        # Build the payload pyzotero's update_item expects:
        # a dict with top-level "key" and "version" plus the data fields
        payload = {"key": item_key, "version": current_version, **updated_data}

        try:
            self._retry_on_rate_limit(self._zot.update_item, payload)
            # Fetch the new version
            new_items = self._retry_on_rate_limit(self._zot.items, itemKey=item_key)
            new_version = new_items[0]["version"] if new_items else current_version + 1
            out: dict = {
                "ok": True,
                "item_key": item_key,
                "new_version": new_version,
            }
            if new_items:
                out["item"] = self._summarise(new_items[0])
            return out
        except Exception as e:
            if "412" in str(e) or "Precondition Failed" in str(e):
                # Match the other conflict path's contract: return an int version.
                # Fetch the latest server version, falling back to current_version.
                latest_version = current_version
                try:
                    refreshed = self._retry_on_rate_limit(
                        self._zot.items, itemKey=item_key
                    )
                    if refreshed:
                        latest_version = refreshed[0]["version"]
                except Exception:
                    pass
                return {
                    "ok": False,
                    "item_key": item_key,
                    "error": "version_conflict",
                    "new_version": latest_version,
                }
            raise

    def add_tags(self, item_key: str, tags: list[str]) -> dict:
        """Add tags to an item. Idempotent — skips tags already present.

        Returns:
            {"ok": bool, "tags_added": int, "tags_skipped": int}
        """
        items = self._retry_on_rate_limit(self._zot.items, itemKey=item_key)
        if not items:
            raise ZoteroWriteError(f"Item {item_key} not found")
        item = items[0]

        existing_tags = {t["tag"] for t in item["data"].get("tags", [])}
        new_tags = [t for t in tags if t not in existing_tags]
        skipped = len([t for t in tags if t in existing_tags])

        if not new_tags:
            return {"ok": True, "tags_added": 0, "tags_skipped": skipped}

        all_tags = list(item["data"].get("tags", [])) + [{"tag": t} for t in new_tags]
        # Update item with merged tags
        payload = {
            "key": item_key,
            "version": item["version"],
            **item["data"],
            "tags": all_tags,
        }
        self._retry_on_rate_limit(self._zot.update_item, payload)
        return {"ok": True, "tags_added": len(new_tags), "tags_skipped": skipped}

    def add_note(self, item_key: str, note_html: str) -> dict:
        """Add a note child item. Checks for exact duplicate before creating.

        Args:
            item_key: Parent item key.
            note_html: HTML content for the note.

        Returns:
            {"note_key": str, "created": bool}
        """
        children = self._retry_on_rate_limit(self._zot.children, item_key)
        for child in children:
            if child["data"].get("itemType") == "note":
                existing_note = child["data"].get("note", "").strip()
                if existing_note == note_html.strip():
                    logger.debug(
                        f"Duplicate note found for {item_key}, skipping creation"
                    )
                    return {"note_key": child["key"], "created": False}

        template = self._retry_on_rate_limit(self._zot.item_template, "note")
        template["note"] = note_html
        template["parentItem"] = item_key

        result = self._retry_on_rate_limit(self._zot.create_items, [template])
        success = result.get("success", {})
        if not success:
            raise ZoteroWriteError(f"Failed to create note: {result.get('failed', {})}")
        note_key = list(success.values())[0]
        return {"note_key": note_key, "created": True}

    def add_attachment_from_url(
        self, item_key: str, url: str, title: str = "PDF"
    ) -> dict:
        """Link a URL attachment to an item (linked_url type — no file upload).

        Args:
            item_key: Parent item key.
            url: URL of the PDF or resource.
            title: Display title for the attachment.

        Returns:
            {"attachment_key": str}
        """
        # Build a linked_url attachment template
        template = self._retry_on_rate_limit(
            self._zot.item_template, "attachment", linkmode="linked_url"
        )
        template["url"] = url
        template["title"] = title
        template["parentItem"] = item_key

        result = self._retry_on_rate_limit(self._zot.create_items, [template])
        success = result.get("success", {})
        if not success:
            raise ZoteroWriteError(
                f"Failed to add attachment: {result.get('failed', {})}"
            )
        attachment_key = list(success.values())[0]
        logger.info(f"Linked URL attachment {attachment_key} to {item_key}")
        return {"attachment_key": attachment_key}

    def _find_existing_stored_attachment(
        self,
        item_key: str,
        title: str,
        content_type: Optional[str] = None,
    ) -> Optional[dict]:
        """Return ``{"key": ..., "md5": ...}`` for an existing imported (stored)
        attachment on the item whose title (and, when known, contentType) matches,
        else None.

        Makes the stored-attachment path idempotent: pyzotero's attachment upload
        always POSTs a *new* child item, so without this guard a second call would
        create a duplicate attachment.
        """
        children = self._retry_on_rate_limit(self._zot.children, item_key)
        for child in children:
            data = child.get("data", {})
            existing_ct = data.get("contentType")
            if (
                data.get("itemType") == "attachment"
                and str(data.get("linkMode", "")).startswith("imported")
                and data.get("title") == title
                and (
                    content_type is None
                    or not existing_ct
                    or existing_ct == content_type
                )
                and data.get(
                    "md5"
                )  # an empty shell from a failed upload is not a stored file
            ):
                return {"key": child["key"], "md5": data["md5"]}
        return None

    def _existing_stored_pdf(
        self,
        item_key: str,
        title: str,
        content_type: Optional[str] = None,
    ) -> Optional[str]:
        """Return the key of an existing imported (stored) attachment on the item
        whose title (and, when known, contentType) matches, else None.
        """
        found = self._find_existing_stored_attachment(
            item_key, title, content_type=content_type
        )
        return found["key"] if found else None

    def _download_pdf(self, url: str, timeout: float) -> bytes:
        """Download a URL and return its bytes, verifying it is actually a PDF.

        Raises ZoteroWriteError if the response is not a PDF (e.g. an OA "PDF"
        link that actually returns an HTML landing page) so callers can fall back
        to a linked_url attachment rather than storing junk.
        """
        try:
            with httpx.Client(
                timeout=timeout,
                follow_redirects=True,
                headers={"User-Agent": PDF_DOWNLOAD_UA},
            ) as client:
                resp = client.get(url)
                resp.raise_for_status()
                content = resp.content
        except httpx.HTTPStatusError as e:
            cf = e.response.headers.get("cf-mitigated")
            detail = f"HTTP {e.response.status_code}"
            if cf:
                detail += f" (cf-mitigated: {cf})"
            raise ZoteroWriteError(
                f"Failed to download PDF from {url}: {detail} ({e})",
                status_code=e.response.status_code,
            )
        except httpx.HTTPError as e:
            raise ZoteroWriteError(f"Failed to download PDF from {url}: {e}")

        if len(content) > PDF_MAX_BYTES:
            raise ZoteroWriteError(
                f"Downloaded file from {url} exceeds {PDF_MAX_BYTES} bytes"
            )
        if not content[:5].startswith(b"%PDF"):
            ct = resp.headers.get("content-type", "")
            ct_info = f", content-type: {ct}" if ct else ""
            raise ZoteroWriteError(
                f"Content from {url} is not a PDF (missing %PDF header{ct_info}); "
                "refusing to store as imported_file"
            )
        return content

    def _write_fulltext(self, attachment_key: str, pdf: bytes) -> dict:
        """Send the text of a PDF this call just stored to Zotero's fulltext endpoint.

        Zotero's own full-text search (``qmode=everything``) reads that index, and only
        Zotero desktop clients normally fill it, so a stored PDF added by the API would
        otherwise not be findable. Never overwrites: an attachment that already has
        full-text content is left as it is. Failure is reported in the result, never
        raised, and never undoes the stored attachment.
        """
        try:
            text, indexed_pages, total_pages = extract_pdf_text(pdf)
        except Exception as e:
            return {"status": "error", "error": f"text extraction failed: {e!r}"}
        if not text.strip():
            return {"status": "empty", "error": "no extractable text (scanned PDF?)"}
        try:
            try:
                have = self._retry_on_rate_limit(
                    self._zot.fulltext_item, attachment_key
                )
            except ze.ResourceNotFoundError:
                have = None
            if isinstance(have, dict) and (have.get("content") or "").strip():
                return {"status": "kept_existing"}
            self._retry_on_rate_limit(
                self._zot.set_fulltext,
                attachment_key,
                {
                    "content": text,
                    "indexedPages": indexed_pages,
                    "totalPages": total_pages,
                },
            )
        except Exception as e:
            return {"status": "error", "error": f"{type(e).__name__}: {e}"}
        return {
            "status": "indexed",
            "chars": len(text),
            "indexed_pages": indexed_pages,
            "total_pages": total_pages,
        }

    def add_stored_attachment_from_url(
        self,
        item_key: str,
        url: str,
        title: str = "Full Text PDF",
        timeout: float = PDF_DOWNLOAD_TIMEOUT,
        index_fulltext: bool = False,
    ) -> dict:
        """Download a PDF and upload it as a STORED (imported_file) attachment.

        Unlike ``add_attachment_from_url`` (which only links a URL), this uploads
        the actual file bytes. Zotero then text-extracts the stored PDF, which is
        what makes the item eligible for the full-text vectorization pipeline.
        This closes the find -> add -> full-text loop for agentic ingestion.

        Idempotent: if a stored attachment with the same title already exists on
        the item, no download or upload happens.

        Args:
            item_key: Parent item key.
            url: URL of the PDF (arXiv / Unpaywall / Semantic Scholar / publisher).
            title: Display title for the attachment; also seeds the stored filename.
            timeout: HTTP timeout in seconds.
            index_fulltext: after a NEW upload, also send the PDF's extracted text to
                Zotero's fulltext endpoint so Zotero's full-text search finds the item.
                MCP tools (``import_attachment``, ``upload_attachment``,
                ``resolve_and_create``) enable this by default; the result carries
                ``fulltext`` when indexed.

        Returns:
            {"attachment_key": str, "created": bool, "stored": True,
             "bytes": int | None, "content_type": "application/pdf"}

        Raises:
            ZoteroWriteError if download fails, the content is not a PDF, or the
            Zotero upload fails.
        """
        existing = self._existing_stored_pdf(item_key, title)
        if existing:
            logger.info(
                f"Stored attachment '{title}' already present on {item_key} "
                f"({existing}); skipping upload"
            )
            return {
                "attachment_key": existing,
                "created": False,
                "stored": True,
                "bytes": None,
                "content_type": "application/pdf",
            }

        content = self._download_pdf(url, timeout)
        return self._upload_stored_bytes(
            item_key=item_key,
            content=content,
            title=title,
            filename=_safe_pdf_filename(title),
            content_type="application/pdf",
            index_fulltext=index_fulltext,
        )

    def add_stored_attachment_from_path(
        self,
        item_key: str,
        path: str,
        title: Optional[str] = None,
        index_fulltext: bool = False,
    ) -> dict:
        """Validate a local file at ``path`` and upload it as a STORED (imported_file) attachment.

        Verifies that the path exists, is a readable regular file, and (for ``.pdf``
        files) starts with the ``%PDF-`` magic bytes. Verifies ``item_key`` exists in
        Zotero before uploading, and reads back the item's children after uploading to
        confirm the attachment exists on the item. When ``index_fulltext=True`` and
        a new PDF is uploaded, extracted text is also written to Zotero's fulltext
        endpoint and reported in ``fulltext``.
        """
        if not path or not path.strip():
            raise ZoteroWriteError("File path must not be empty")
        upload_dir = get_upload_dir()
        raw_path = Path(path)
        candidate = raw_path if raw_path.is_absolute() else (upload_dir / raw_path)
        p = candidate.resolve()
        if p == upload_dir or not p.is_relative_to(upload_dir):
            raise ZoteroWriteError(
                f"Path {path!r} resolves to {p}, which is outside the configured "
                f"upload folder {upload_dir} ({UPLOAD_DIR_ENV})"
            )
        if not p.exists():
            raise ZoteroWriteError(f"File not found: {path}")
        if not p.is_file():
            raise ZoteroWriteError(f"Path is not a regular file: {path}")
        try:
            file_size = p.stat().st_size
        except OSError as e:
            raise ZoteroWriteError(f"Cannot read file {path}: {e}") from e
        if file_size > PDF_MAX_BYTES:
            raise ZoteroWriteError(f"File {path} exceeds {PDF_MAX_BYTES} bytes")
        try:
            content = p.read_bytes()
        except OSError as e:
            raise ZoteroWriteError(f"Cannot read file {path}: {e}") from e
        if not content:
            raise ZoteroWriteError(f"File is empty: {path}")
        if len(content) > PDF_MAX_BYTES:
            raise ZoteroWriteError(f"File {path} exceeds {PDF_MAX_BYTES} bytes")

        guessed_type, _ = mimetypes.guess_type(p.name)
        content_type = guessed_type or "application/octet-stream"
        if p.suffix.lower() == ".pdf":
            content_type = "application/pdf"

        if content_type == "application/pdf" and not content.startswith(b"%PDF-"):
            raise ZoteroWriteError(
                f"File {path} has a .pdf extension but does not start with %PDF- "
                f"magic bytes (got {content[:16]!r}); refusing to upload"
            )

        effective_title = (
            title
            if title is not None
            else ("Full Text PDF" if content_type == "application/pdf" else p.name)
        )

        try:
            item = self._lookup(self._zot.item, item_key)
        except ze.ResourceNotFoundError as e:
            raise ZoteroWriteError(f"Item {item_key} not found") from e
        if not item or "data" not in item:
            raise ZoteroWriteError(f"Item {item_key} not found")

        content_md5 = hashlib.md5(content).hexdigest()
        existing = self._find_existing_stored_attachment(
            item_key, effective_title, content_type=content_type
        )
        if existing:
            if existing["md5"] == content_md5:
                logger.info(
                    f"Stored attachment '{effective_title}' already present on {item_key} "
                    f"({existing['key']}); skipping upload"
                )
                return {
                    "attachment_key": existing["key"],
                    "created": False,
                    "stored": True,
                    "verified": True,
                    "bytes": None,
                    "content_type": content_type,
                }
            raise ZoteroWriteError(
                f"A different stored attachment '{effective_title}' ({existing['key']}) "
                f"already exists on {item_key} (existing md5={existing['md5']}, "
                f"new md5={content_md5}); pass a distinct title to upload alongside it"
            )

        if content_type == "application/pdf":
            filename = _safe_pdf_filename(effective_title)
        else:
            base = re.sub(r"[^\w\-. ]+", "_", p.name.strip())
            filename = re.sub(r"\s+", " ", base).strip(" ._")[:120] or "attachment"

        out = self._upload_stored_bytes(
            item_key=item_key,
            content=content,
            title=effective_title,
            filename=filename,
            content_type=content_type,
            index_fulltext=index_fulltext,
        )

        children = self._lookup(self._zot.children, item_key) or []
        verified = any(
            c.get("key") == out["attachment_key"]
            and c.get("data", {}).get("itemType") == "attachment"
            and str(c.get("data", {}).get("linkMode", "")).startswith("imported")
            for c in children
        )
        if not verified:
            raise ZoteroWriteError(
                f"Uploaded attachment {out['attachment_key']} could not be verified on item {item_key}"
            )
        out["verified"] = True
        return out

    def _upload_stored_bytes(
        self,
        item_key: str,
        content: bytes,
        title: str,
        filename: str,
        content_type: str = "application/pdf",
        index_fulltext: bool = False,
    ) -> dict:
        """Upload raw bytes as a stored (imported_file) attachment on ``item_key``."""
        tmpdir = tempfile.mkdtemp(prefix="zotmcp-pdf-")
        attachment_key: Optional[str] = None
        try:
            with open(os.path.join(tmpdir, filename), "wb") as fh:
                fh.write(content)

            # Two explicit steps so a rejection carries Zotero's own reason.
            # (pyzotero's attachment_both folds a rejected create into an opaque
            # "failure" entry; the cause of the 2026-12-05 failures was a 400
            # "Stored-file filename ... cannot contain a directory path" because the
            # full temp path was sent as the item's filename field.)
            # 1. create the attachment item; ``filename`` is a bare basename.
            template = self._retry_on_rate_limit(
                self._zot.item_template, "attachment", linkmode="imported_file"
            )
            template.update(
                {
                    "title": title,
                    "filename": filename,
                    "contentType": content_type,
                    "parentItem": item_key,
                }
            )
            created = self._retry_on_rate_limit(self._zot.create_items, [template])
            made = created.get("success", {})
            if not made:
                raise ZoteroWriteError(
                    f"Zotero rejected the attachment item: {created.get('failed', {})}"
                )
            attachment_key = list(made.values())[0]

            # 2. upload the bytes; basedir resolves the bare filename.
            try:
                result = self._retry_on_rate_limit(
                    self._zot.upload_attachments,
                    [{"key": attachment_key, "filename": filename}],
                    parentid=None,
                    basedir=tmpdir,
                )
            except Exception as e:
                raise ZoteroWriteError(
                    f"Zotero file upload failed for attachment {attachment_key}: {e}"
                ) from e
            if result.get("failure"):
                raise ZoteroWriteError(
                    f"Failed to upload stored attachment: {result['failure']}"
                )
        except Exception:
            if attachment_key:
                self._discard_empty_attachment(attachment_key)
            raise
        finally:
            shutil.rmtree(tmpdir, ignore_errors=True)

        success = result.get("success") or []
        unchanged = result.get("unchanged") or []
        entries = success or unchanged
        if not entries:
            raise ZoteroWriteError(
                f"Stored attachment upload returned no item for {item_key}: {result}"
            )
        attachment_key = entries[0].get("key", attachment_key)
        logger.info(
            f"Stored attachment {attachment_key} ({len(content)} bytes) "
            f"on {item_key}"
        )
        out = {
            "attachment_key": attachment_key,
            "created": bool(success),
            "stored": True,
            "bytes": len(content),
            "content_type": content_type,
        }
        if index_fulltext and entries and content_type == "application/pdf":
            out["fulltext"] = self._write_fulltext(attachment_key, content)
        return out

    def read_fulltext(self, attachment_key: str) -> dict:
        """Read an attachment's indexed full-text content and counts from the Zotero API."""
        try:
            data = self._lookup(self._zot.fulltext_item, attachment_key)
        except ze.ResourceNotFoundError:
            return {
                "attachment_key": attachment_key,
                "indexed": False,
                "content": None,
                "indexedChars": 0,
                "totalChars": None,
                "indexedPages": None,
                "totalPages": None,
            }
        if not isinstance(data, dict):
            raise ZoteroWriteError(
                f"Unexpected fulltext response for {attachment_key}: {type(data).__name__}"
            )
        content = data.get("content") or ""
        indexed_chars = data.get("indexedChars")
        if indexed_chars is None:
            indexed_chars = len(content)
        return {
            "attachment_key": attachment_key,
            "indexed": True,
            "content": content,
            "indexedChars": indexed_chars,
            "totalChars": data.get("totalChars"),
            "indexedPages": data.get("indexedPages"),
            "totalPages": data.get("totalPages"),
        }

    def _discard_empty_attachment(self, attachment_key: str) -> None:
        """Remove the attachment item THIS call created when its upload failed.

        Only ever called with a key created moments earlier in the same call, so a
        failed upload does not leave an empty imported_file shell on the parent.
        """
        try:
            item = self._retry_on_rate_limit(self._zot.item, attachment_key)
            self._retry_on_rate_limit(self._zot.delete_item, item)
            logger.info(
                f"Removed empty attachment {attachment_key} after failed upload"
            )
        except Exception as e:
            logger.warning(f"Could not remove empty attachment {attachment_key}: {e}")
