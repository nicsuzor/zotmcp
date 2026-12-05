"""translation-server (Zotero's translators over HTTP) as a source for the add path.

The translation-server container (``translation-server:1969`` on the compose network)
turns a DOI / ISBN / PMID / arXiv id (``/search``) or a web page URL (``/web``) into
Zotero item JSON via Zotero's own site translators. This module posts to it and maps
the answer onto the metadata dict ``ZoteroWriter.create_item`` takes.

Known limits (measured 2026-12-05, translation-server 2.0.x), handled here rather than
left to the caller:
  * an ISBN or SSRN id can return 501 "No items returned from any translator" and a
    landing page behind Cloudflare 500: surfaced as ``TranslationError`` so the caller
    moves to the next source instead of inventing a record;
  * ``/search`` can return a stray empty ``note`` item alongside the real one: skipped;
  * a ``/web`` webpage can come back with ``url`` set to an og:image PNG: the URL the
    caller asked for is kept.
"""

from __future__ import annotations

import logging
import os
import re
from typing import Optional

import httpx

logger = logging.getLogger(__name__)

TRANSLATION_URL = os.environ.get(
    "ZOTMCP_TRANSLATION_URL", "http://translation-server:1969"
)
TRANSLATION_TIMEOUT = float(os.environ.get("ZOTMCP_TRANSLATION_TIMEOUT", "60"))

_IMAGE_URL = re.compile(r"\.(png|jpe?g|gif|svg|webp)(\?.*)?$", re.IGNORECASE)

# Zotero item fields that are bookkeeping, not bibliographic data.
_SKIP_FIELDS = {
    "itemType",
    "creators",
    "tags",
    "notes",
    "attachments",
    "relations",
    "collections",
    "accessDate",
    "libraryCatalog",
    "key",
    "version",
    "extra",
    "title",
    "date",
    "DOI",
    "url",
    "abstractNote",
    "publicationTitle",
    "seeAlso",
}


class TranslationError(Exception):
    """translation-server could not produce an item (including 'no translator')."""


async def translate(
    value: str,
    kind: str,
    client: Optional[httpx.AsyncClient] = None,
    base_url: Optional[str] = None,
) -> dict:
    """Return the first real item the server finds, as Zotero item JSON.

    Args:
        value: a DOI/ISBN/PMID/arXiv id (kind "search") or a URL (kind "web").
        kind: "search" or "web".
    """
    if kind not in ("search", "web"):
        raise ValueError("kind must be 'search' or 'web'")
    url = f"{(base_url or TRANSLATION_URL).rstrip('/')}/{kind}"
    owns = client is None
    if owns:
        client = httpx.AsyncClient(timeout=TRANSLATION_TIMEOUT)
    try:
        try:
            resp = await client.post(
                url,
                content=value.encode(),
                headers={"Content-Type": "text/plain"},
                timeout=TRANSLATION_TIMEOUT,
            )
        except httpx.HTTPError as e:
            raise TranslationError(
                f"translation-server unreachable at {url}: {e!r}"
            ) from e
    finally:
        if owns:
            await client.aclose()

    if resp.status_code != 200:
        raise TranslationError(
            f"translation-server /{kind} returned HTTP {resp.status_code} for {value!r}: {resp.text[:200]}"
        )
    try:
        items = resp.json()
    except ValueError as e:
        raise TranslationError(
            f"translation-server /{kind} returned non-JSON for {value!r}"
        ) from e
    if not isinstance(items, list):
        raise TranslationError(
            f"translation-server /{kind} returned {type(items).__name__}, not a list"
        )
    real = [
        i
        for i in items
        if isinstance(i, dict)
        and i.get("itemType") not in ("note", "attachment")
        and i.get("title")
    ]
    if not real:
        raise TranslationError(
            f"translation-server /{kind} found no item for {value!r}"
        )
    item = real[0]
    if kind == "web":
        item = dict(item)
        if not item.get("url") or _IMAGE_URL.search(item["url"]):
            item["url"] = value
    return item


def to_metadata(item: dict) -> tuple[str, dict]:
    """Map Zotero item JSON to (item_type, writer metadata)."""
    meta: dict = {
        "title": item.get("title", ""),
        "creators": list(item.get("creators") or []),
    }
    for src, dst in (
        ("date", "date"),
        ("DOI", "doi"),
        ("url", "url"),
        ("abstractNote", "abstractNote"),
        ("publicationTitle", "publicationTitle"),
        ("extra", "extra"),
    ):
        if item.get(src):
            meta[dst] = item[src]
    fields = {
        k: v
        for k, v in item.items()
        if k not in _SKIP_FIELDS and isinstance(v, str) and v.strip()
    }
    if fields:
        meta["fields"] = fields
    return item.get("itemType", "journalArticle"), meta
