"""Resolve paper identifiers (DOI, arXiv ID) to metadata + best available PDF URL.

Resolution order:
  1. arXiv ID → arXiv API (free PDF always available)
  2. DOI → CrossRef for metadata + Unpaywall for OA PDF URL
  3. If Unpaywall misses → Semantic Scholar S2 open access PDF
  4. If still no PDF → returns metadata-only (pdf_url=None)

Uses httpx for all HTTP calls (already a project dependency).
"""

from __future__ import annotations

import html
import logging
import os
import re
import xml.etree.ElementTree as ET
from dataclasses import dataclass, field
from datetime import datetime, timezone
from typing import Optional

import httpx

logger = logging.getLogger(__name__)

# arXiv ID patterns:
#   2605.29800        (new-style, 4-digit + 5-digit)
#   2203.11171v3      (with version suffix)
#   arxiv:2605.29800  (prefixed)
ARXIV_PATTERN = re.compile(r"^(?:arxiv:)?(\d{4}\.\d{4,5}(?:v\d+)?)$", re.IGNORECASE)

# Contact email for the CrossRef/Unpaywall polite pools. Override via the
# ZOTMCP_CONTACT_EMAIL env var; defaults to a non-personal project placeholder.
DEFAULT_EMAIL = os.environ.get("ZOTMCP_CONTACT_EMAIL", "zotmcp@example.com")


@dataclass
class PaperInfo:
    """Resolved paper metadata and PDF location."""

    title: str
    authors: list[str]
    year: Optional[int]
    doi: Optional[str]
    arxiv_id: Optional[str]
    abstract: Optional[str]
    item_type: str  # "preprint" for arXiv, "journalArticle" for DOI papers, etc.
    pdf_url: Optional[str]
    pdf_source: Optional[
        str
    ]  # "arxiv", "unpaywall", "openalex", "semantic_scholar", or None
    extra: str = ""  # e.g. "arXiv:2605.29800"
    date: Optional[str] = None
    publisher: Optional[str] = None
    publication_title: Optional[str] = None
    journal_abbreviation: Optional[str] = None
    issn: Optional[str] = None
    language: Optional[str] = None
    rights: Optional[str] = None
    volume: Optional[str] = None
    issue: Optional[str] = None
    pages: Optional[str] = None
    url: Optional[str] = None
    access_date: Optional[str] = None
    library_catalog: Optional[str] = None
    pdf_locations: list[dict] = field(default_factory=list)
    creators: list[dict] = field(default_factory=list)


def _unescape_html(text: str) -> str:
    """Unescape HTML entities repeatedly (Crossref sometimes double-escapes)."""
    cur = text
    for _ in range(5):
        nxt = html.unescape(cur)
        if nxt == cur:
            break
        cur = nxt
    return cur


def _strip_jats_xml(text: str) -> str:
    """Strip JATS/XML tags from Crossref abstracts and unescape HTML entities."""
    stripped = re.sub(r"<[^>]+>", " ", text)
    collapsed = " ".join(_unescape_html(stripped).split())
    return re.sub(r"\s+([.,;:!?])", r"\1", collapsed)


def _format_date_parts(dp: dict) -> Optional[str]:
    """Format a Crossref date-parts object as YYYY, YYYY-MM, or YYYY-MM-DD."""
    parts = (dp or {}).get("date-parts") or []
    if not parts or not parts[0]:
        return None
    nums = [p for p in parts[0] if isinstance(p, int)]
    if not nums:
        return None
    if len(nums) >= 3:
        return f"{nums[0]:04d}-{nums[1]:02d}-{nums[2]:02d}"
    if len(nums) == 2:
        return f"{nums[0]:04d}-{nums[1]:02d}"
    return f"{nums[0]:04d}"


def _format_license(licenses: list) -> Optional[str]:
    """Format Crossref license entries into a concise Zotero rights string."""
    if not isinstance(licenses, list) or not licenses:
        return None
    chosen = None
    for lic in licenses:
        if isinstance(lic, dict) and lic.get("URL"):
            if lic.get("content-version") == "vor":
                chosen = lic
                break
            if chosen is None:
                chosen = lic
    if not chosen:
        return None
    url = str(chosen["URL"]).strip()
    m = re.search(r"creativecommons\.org/licenses/([^/]+)/([^/]+)", url, re.IGNORECASE)
    label = f"CC {m.group(1).upper()} {m.group(2)}" if m else url
    ver = chosen.get("content-version")
    return f"{label} ({ver})" if ver else label


async def resolve_paper(
    identifier: str,
    email: Optional[str] = None,
    client: Optional[httpx.AsyncClient] = None,
) -> PaperInfo:
    """Resolve a paper identifier to metadata + best available PDF URL.

    Args:
        identifier: DOI (bare or with URL prefix), arXiv ID (e.g. "2605.29800"),
                    or "arxiv:2605.29800".
        email: Contact email for Unpaywall and CrossRef polite pool.
        client: Optional shared httpx.AsyncClient. When provided it is reused
                (and left open) for connection pooling; when omitted a client is
                created and closed locally.

    Returns:
        PaperInfo with metadata and best available pdf_url.
    """
    identifier = identifier.strip()

    # Detect arXiv ID
    m = ARXIV_PATTERN.match(identifier)
    if m:
        arxiv_id = m.group(1)
        return await _resolve_arxiv(arxiv_id, client=client)

    # Treat as DOI — strip URL prefix if present
    doi = identifier
    for prefix in ("https://doi.org/", "http://doi.org/", "doi:"):
        if doi.lower().startswith(prefix):
            doi = doi[len(prefix) :]
            break

    return await _resolve_doi(doi, email=email, client=client)


async def _resolve_arxiv(
    arxiv_id: str, client: Optional[httpx.AsyncClient] = None
) -> PaperInfo:
    """Resolve an arXiv ID to metadata. PDF is always available at arxiv.org."""
    url = f"https://export.arxiv.org/api/query?id_list={arxiv_id}"

    owns_client = client is None
    if owns_client:
        client = httpx.AsyncClient(timeout=30.0, follow_redirects=True)
    try:
        resp = await client.get(url)
        resp.raise_for_status()
    finally:
        if owns_client:
            await client.aclose()

    # Parse Atom XML response
    ns = {
        "atom": "http://www.w3.org/2005/Atom",
        "arxiv": "http://arxiv.org/schemas/atom",
    }
    root = ET.fromstring(resp.content)
    entry = root.find("atom:entry", ns)

    if entry is None:
        raise ValueError(f"arXiv ID {arxiv_id} not found in arXiv API response")

    title = (entry.findtext("atom:title", default="", namespaces=ns) or "").strip()
    # Normalise whitespace in title (arXiv sometimes has newlines)
    title = " ".join(title.split())

    abstract = (entry.findtext("atom:summary", default="", namespaces=ns) or "").strip()

    # Authors
    authors: list[str] = []
    for author_el in entry.findall("atom:author", ns):
        name = author_el.findtext("atom:name", default="", namespaces=ns)
        if name:
            authors.append(name.strip())

    # Publication year from the published date (ISO 8601)
    published = entry.findtext("atom:published", default="", namespaces=ns) or ""
    year: Optional[int] = (
        int(published[:4]) if published and published[:4].isdigit() else None
    )

    # DOI cross-reference if present
    doi = entry.findtext("arxiv:doi", default=None, namespaces=ns)
    if doi:
        doi = doi.strip()

    # Construct PDF URL (strip version suffix for canonical URL)
    base_id = re.sub(r"v\d+$", "", arxiv_id)
    pdf_url = f"https://arxiv.org/pdf/{base_id}.pdf"

    extra = f"arXiv:{arxiv_id}"

    return PaperInfo(
        title=title,
        authors=authors,
        year=year,
        doi=doi,
        arxiv_id=arxiv_id,
        abstract=abstract,
        item_type="preprint",
        pdf_url=pdf_url,
        pdf_source="arxiv",
        extra=extra,
    )


async def _resolve_doi(
    doi: str,
    email: Optional[str] = None,
    client: Optional[httpx.AsyncClient] = None,
) -> PaperInfo:
    """Resolve a DOI via CrossRef + Unpaywall + OpenAlex + Semantic Scholar.

    CrossRef provides bibliographic metadata.
    Unpaywall, OpenAlex, and Semantic Scholar provide OA PDF locations.

    A shared ``client`` may be passed for connection pooling; it is left open
    for the caller to close. When omitted a client is created and closed here.
    """
    contact_email = (
        email
        or os.environ.get("ZOTMCP_CONTACT_EMAIL")
        or os.environ.get("OPENALEX_EMAIL")
        or DEFAULT_EMAIL
    )
    title: str = doi  # fallback if CrossRef fails
    authors: list[str] = []
    creators: list[dict] = []
    year: Optional[int] = None
    date: Optional[str] = None
    abstract: Optional[str] = None
    item_type: str = "journalArticle"
    publisher: Optional[str] = None
    publication_title: Optional[str] = None
    journal_abbreviation: Optional[str] = None
    issn: Optional[str] = None
    language: Optional[str] = None
    rights: Optional[str] = None
    volume: Optional[str] = None
    issue: Optional[str] = None
    pages: Optional[str] = None
    url: Optional[str] = f"https://doi.org/{doi}"
    access_date: Optional[str] = None
    library_catalog: Optional[str] = None
    extra_lines: list[str] = []

    pdf_locations: list[dict] = []
    seen_pdf_urls: set[str] = set()

    def _add_pdf_location(
        candidate_url: Optional[str], source: str, host_type: Optional[str] = None
    ) -> None:
        if not candidate_url or not isinstance(candidate_url, str):
            return
        u = candidate_url.strip()
        if not u or u in seen_pdf_urls:
            return
        seen_pdf_urls.add(u)
        loc: dict = {"url": u, "source": source}
        if host_type:
            loc["host_type"] = host_type
        pdf_locations.append(loc)

    owns_client = client is None
    if owns_client:
        client = httpx.AsyncClient(timeout=30.0, follow_redirects=True)
    try:
        # ── CrossRef metadata ──────────────────────────────────────────────
        crossref_url = f"https://api.crossref.org/works/{doi}"
        try:
            resp = await client.get(
                crossref_url,
                headers={"User-Agent": f"zotmcp/1.0 (mailto:{contact_email})"},
            )
            if resp.status_code == 200:
                resp_json = resp.json()
                work = (
                    (resp_json.get("message") or {})
                    if isinstance(resp_json, dict)
                    else {}
                )
                access_date = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
                library_catalog = "Crossref"

                title_list = work.get("title") or []
                if title_list:
                    title = _strip_jats_xml(str(title_list[0]))

                for a in work.get("author") or []:
                    if not isinstance(a, dict):
                        continue
                    given = a.get("given", "")
                    family = a.get("family", "")
                    if given or family:
                        name = f"{given} {family}".strip()
                        creators.append(
                            {
                                "firstName": given,
                                "lastName": family,
                                "creatorType": "author",
                            }
                            if family
                            else {"name": name, "creatorType": "author"}
                        )
                    else:
                        name = a.get("name", "")
                        if name:
                            creators.append({"name": name, "creatorType": "author"})
                    if name:
                        authors.append(name)
                        orcid = a.get("ORCID")
                        if orcid:
                            extra_lines.append(f"ORCID: {name} {orcid}")

                # Date rule: published-print first, then published-online, then published
                picked_field: Optional[str] = None
                for date_field in ("published-print", "published-online", "published"):
                    dp = work.get(date_field, {})
                    formatted = _format_date_parts(dp)
                    if formatted:
                        date = formatted
                        year = int(formatted[:4])
                        picked_field = date_field
                        break

                if picked_field == "published-print":
                    online_date = _format_date_parts(work.get("published-online", {}))
                    if online_date and online_date != date:
                        extra_lines.append(f"Original Date: {online_date}")

                raw_abstract = work.get("abstract")
                if raw_abstract:
                    abstract = _strip_jats_xml(raw_abstract) or None

                if work.get("publisher"):
                    publisher = _unescape_html(str(work["publisher"]))

                ct = work.get("container-title") or []
                if ct:
                    publication_title = _unescape_html(str(ct[0]))

                sct = work.get("short-container-title") or []
                if sct:
                    journal_abbreviation = _unescape_html(str(sct[0]))

                issn_list = [str(i) for i in (work.get("ISSN") or []) if i]
                if issn_list:
                    issn = ", ".join(issn_list)

                if work.get("language"):
                    language = str(work["language"])

                rights = _format_license(work.get("license") or [])

                if work.get("volume"):
                    volume = str(work["volume"])
                if work.get("issue"):
                    issue = str(work["issue"])
                if work.get("page"):
                    pages = str(work["page"])
                if work.get("URL"):
                    url = str(work["URL"])

                for funder in work.get("funder") or []:
                    if not isinstance(funder, dict) or not funder.get("name"):
                        continue
                    awards = [str(aw) for aw in (funder.get("award") or []) if aw]
                    if awards:
                        extra_lines.append(
                            f"Funder: {funder['name']} ({', '.join(awards)})"
                        )
                    else:
                        extra_lines.append(f"Funder: {funder['name']}")

                item_type = _crossref_type_to_zotero(work.get("type", ""))
        except Exception as e:
            logger.warning(f"CrossRef lookup failed for DOI {doi}: {e}")

        # ── Unpaywall OA PDFs ──────────────────────────────────────────────
        unpaywall_url = f"https://api.unpaywall.org/v2/{doi}?email={contact_email}"
        try:
            resp = await client.get(unpaywall_url)
            if resp.status_code == 200:
                data = resp.json()
                if isinstance(data, dict) and data.get("is_oa"):
                    best = data.get("best_oa_location") or {}
                    _add_pdf_location(
                        best.get("url_for_pdf"), "unpaywall", best.get("host_type")
                    )
                    for loc in data.get("oa_locations") or []:
                        if isinstance(loc, dict):
                            _add_pdf_location(
                                loc.get("url_for_pdf"),
                                "unpaywall",
                                loc.get("host_type"),
                            )
        except Exception as e:
            logger.warning(f"Unpaywall lookup failed for DOI {doi}: {e}")

        # ── OpenAlex OA PDFs ───────────────────────────────────────────────
        openalex_url = f"https://api.openalex.org/works/https://doi.org/{doi}"
        try:
            resp = await client.get(openalex_url, params={"mailto": contact_email})
            if resp.status_code == 200:
                oadata = resp.json()
                if isinstance(oadata, dict):
                    best_oa = oadata.get("best_oa_location") or {}
                    _add_pdf_location(
                        best_oa.get("pdf_url"),
                        "openalex",
                        (best_oa.get("source") or {}).get("type"),
                    )
                    for loc in oadata.get("locations") or []:
                        if isinstance(loc, dict) and loc.get("is_oa"):
                            _add_pdf_location(
                                loc.get("pdf_url"),
                                "openalex",
                                (loc.get("source") or {}).get("type"),
                            )
                    oa_info = oadata.get("open_access") or {}
                    _add_pdf_location(oa_info.get("oa_url"), "openalex")
        except Exception as e:
            logger.warning(f"OpenAlex lookup failed for DOI {doi}: {e}")

        # ── Semantic Scholar OA PDF + metadata fallback ────────────────────
        s2_url = (
            f"https://api.semanticscholar.org/graph/v1/paper/DOI:{doi}"
            f"?fields=openAccessPdf,title,authors,year,abstract"
        )
        try:
            resp = await client.get(s2_url)
            if resp.status_code == 200:
                s2data = resp.json()
                if isinstance(s2data, dict):
                    oa_pdf = s2data.get("openAccessPdf") or {}
                    _add_pdf_location(oa_pdf.get("url"), "semantic_scholar")
                    # Fill in metadata gaps from S2
                    if not title or title == doi:
                        title = s2data.get("title") or title
                    if not authors:
                        authors = [
                            a.get("name", "")
                            for a in (s2data.get("authors") or [])
                            if isinstance(a, dict)
                        ]
                    if year is None:
                        year = s2data.get("year")
                    if date is None and year is not None:
                        date = str(year)
                    if not abstract:
                        abstract = s2data.get("abstract")
        except Exception as e:
            logger.warning(f"Semantic Scholar lookup failed for DOI {doi}: {e}")
    finally:
        if owns_client:
            await client.aclose()

    pdf_url = pdf_locations[0]["url"] if pdf_locations else None
    pdf_source = pdf_locations[0]["source"] if pdf_locations else None

    return PaperInfo(
        title=title,
        authors=authors,
        year=year,
        doi=doi,
        arxiv_id=None,
        abstract=abstract,
        item_type=item_type,
        pdf_url=pdf_url,
        pdf_source=pdf_source,
        extra="\n".join(extra_lines),
        date=date,
        publisher=publisher,
        publication_title=publication_title,
        journal_abbreviation=journal_abbreviation,
        issn=issn,
        language=language,
        rights=rights,
        volume=volume,
        issue=issue,
        pages=pages,
        url=url,
        access_date=access_date,
        library_catalog=library_catalog,
        pdf_locations=pdf_locations,
        creators=creators,
    )


def _crossref_type_to_zotero(crossref_type: str) -> str:
    """Map a CrossRef work type string to the nearest Zotero item type."""
    mapping = {
        "journal-article": "journalArticle",
        "book": "book",
        "book-chapter": "bookSection",
        "proceedings-article": "conferencePaper",
        "dissertation": "thesis",
        "report": "report",
        "preprint": "preprint",
        "posted-content": "preprint",
        "dataset": "dataset",
        "monograph": "book",
        "edited-book": "book",
        "reference-entry": "encyclopediaArticle",
    }
    return mapping.get(crossref_type, "journalArticle")
