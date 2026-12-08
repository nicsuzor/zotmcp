"""Resolve a reference to a library-ready record from several sources.

Accepted inputs (``classify``): arXiv id, DOI, ISBN, URL, or a free-text citation.

Sources, in order, per input kind (a source that fails is skipped and recorded, never
papered over with an invented value):

* arXiv id  -> arXiv API (``source_resolver``)
* DOI       -> Crossref + Unpaywall + Semantic Scholar (``source_resolver``, metadata and
               OA PDF) merged with translation-server ``/search`` (full-fidelity volume,
               issue, pages, publisher, ISSN)
* ISBN      -> translation-server ``/search``, Open Library and Crossref, then
               ``confirm_isbn``: the record is used only if the sources confirm the work
* URL       -> translation-server ``/web``
* citation  -> parsed (AGLC/OSCOLA, Bluebook, Harvard shapes), then Crossref
               bibliographic search, OpenAlex title search, Semantic Scholar title search;
               a hit is accepted only if title, first author, year AND (when both sides
               have one) journal/container agree; if no source confirms it, the record
               is built from the citation itself and tagged
               ``zotmcp-review/citation-only`` so a human knows it was not verified.

The container check matters: Crossref answers the citation of the 2018 Sydney Law
Review article "The Liability of Australian Online Intermediaries" with the same-titled
2020 Oxford Handbook chapter. Title and first author agree and the year is two apart;
only the container separates them.
"""

from __future__ import annotations

import logging
import re
from dataclasses import dataclass, field
from typing import Optional

import httpx

from zotmcp.matching import (
    _is_subtitle_prefix,
    first_author_surname,
    normalize_isbn,
    normalize_title,
    title_similarity,
    year_of,
)
from zotmcp.source_resolver import (
    ARXIV_PATTERN,
    DEFAULT_EMAIL,
    PaperInfo,
    _unescape_html,
    resolve_paper,
)
from zotmcp.translation import TranslationError, to_metadata, translate

logger = logging.getLogger(__name__)

CITATION_ONLY_TAG = "zotmcp-review/citation-only"
# Open Library is crowd-sourced: on 2026-12-05 it answered ISBN 9780807043011, held in the
# library as Matsuda's "Where Is Your Body?", with Memmi's "Dependence" (and its own
# identifiers list claimed that ISBN). A record from one catalogue alone is therefore
# never taken as the work (see ``confirm_isbn``).
ISBN_TITLE_AGREE = 0.85
ACCEPT_TITLE = 0.97
ACCEPT_CONTAINER = 0.8
ACCEPT_YEAR_TOLERANCE = 2
HTTP_TIMEOUT = 30.0


class ResolutionError(Exception):
    """No source could produce a record. Carries what each source said."""

    def __init__(self, message: str, notes: list[str] | None = None):
        super().__init__(message)
        self.notes = notes or []


class NotConfirmed(ResolutionError):
    """Sources answered, but none can be taken as the work asked for.

    Carries the ``candidates`` (what each source said) for a human to review; the add
    path creates nothing for it.
    """

    def __init__(
        self,
        message: str,
        notes: list[str] | None = None,
        candidates: list[dict] | None = None,
    ):
        super().__init__(message, notes)
        self.candidates = candidates or []


@dataclass
class Reference:
    """A resolved reference, ready for ``ZoteroWriter.create_item``."""

    item_type: str
    metadata: dict
    pdf_url: Optional[str] = None
    pdf_source: Optional[str] = None
    pdf_locations: list[dict] = field(default_factory=list)
    sources: list[str] = field(default_factory=list)
    verified: bool = True
    tags: list[str] = field(default_factory=list)
    notes: list[str] = field(default_factory=list)


# ── classification ───────────────────────────────────────────────────────────


def classify(identifier: str) -> str:
    s = (identifier or "").strip()
    if ARXIV_PATTERN.match(s):
        return "arxiv"
    if re.match(
        r"^(doi:|https?://(dx\.)?doi\.org/)?10\.\d{4,9}/\S+$", s, re.IGNORECASE
    ):
        return "doi"
    if re.fullmatch(
        r"(?:isbn[:\s]*)?[0-9][0-9\- ]{8,15}[0-9Xx]", s, re.IGNORECASE
    ) and normalize_isbn(s):
        return "isbn"
    if re.match(r"^https?://\S+$", s):
        return "url"
    return "citation"


# ── citation parsing ─────────────────────────────────────────────────────────

_AGLC = re.compile(
    r"^(?P<authors>.+?),\s*[‘'“\"](?P<title>.+?)[’'”\"],?\s*\((?P<year>\d{4})\)\s*"
    r"(?P<volume>\d+)?(?:\((?P<issue>\d+)\))?\s*(?P<container>[A-Za-z][^\d]*?)\s+"
    r"(?P<pages>\d+(?:\s*[-–]\s*\d+)?)\.?$"
)
_BLUEBOOK = re.compile(
    r"^(?P<authors>[^,]+?),\s*(?P<title>.+?),\s*(?P<volume>\d+)\s+(?P<container>[A-Za-z][^\d]*?)\s+"
    r"(?P<pages>\d+(?:\s*[-–]\s*\d+)?)\s*\([^)]*?(?P<year>\d{4})\)\.?$"
)
_HARVARD = re.compile(
    r"^(?P<authors>.+?)\s*\((?P<year>\d{4})\)\.?,?\s*(?P<title>[^.]+?)[.,]\s*(?P<container>[^,\d]+?),?\s*"
    r"(?P<volume>\d+)(?:\((?P<issue>\d+)\))?[,:]?\s*(?P<pages>\d+(?:\s*[-–]\s*\d+)?)\.?$"
)


def _split_authors(text: str) -> list[str]:
    parts = re.split(r"\s+(?:and|&)\s+|;|,\s*", text.strip())
    return [p.strip() for p in parts if p and p.strip()]


def parse_citation(text: str) -> dict:
    """Parse an AGLC/OSCOLA, Bluebook or Harvard-style journal citation.

    Returns {authors, title, year, container, volume, issue, pages} (missing parts are
    omitted) or {} if the text does not look like a journal-article citation.
    """
    t = " ".join((text or "").split())
    for pattern in (_AGLC, _BLUEBOOK, _HARVARD):
        m = pattern.match(t)
        if m:
            d = {k: v.strip() for k, v in m.groupdict().items() if v and v.strip()}
            d["authors"] = _split_authors(d.get("authors", ""))
            if "pages" in d:
                d["pages"] = re.sub(r"\s*[-–]\s*", "-", d["pages"])
            if "container" in d:
                d["container"] = d["container"].strip(" ,")
            return d
    return {}


def _creators(names: list[str]) -> list[dict]:
    out = []
    for name in names:
        parts = name.strip().rsplit(" ", 1)
        if len(parts) == 2:
            out.append(
                {"firstName": parts[0], "lastName": parts[1], "creatorType": "author"}
            )
        elif name.strip():
            out.append({"name": name.strip(), "creatorType": "author"})
    return out


# ── candidate acceptance ─────────────────────────────────────────────────────


def accept(candidate: dict, parsed: dict) -> tuple[bool, str]:
    """Is ``candidate`` ({title, authors, year, container, doi}) the cited work?"""
    sim = title_similarity(parsed.get("title", ""), candidate.get("title", ""))
    if sim < ACCEPT_TITLE:
        return False, f"title similarity {sim:.2f}"
    want = first_author_surname(_creators(parsed.get("authors", [])))
    got = first_author_surname(_creators(candidate.get("authors", [])))
    if want and got != want:
        return False, f"first author {got!r} != {want!r}"
    py, cy = year_of(parsed.get("year", "")), year_of(str(candidate.get("year") or ""))
    if py and cy and abs(py - cy) > ACCEPT_YEAR_TOLERANCE:
        return False, f"year {cy} vs {py}"
    pc, cc = parsed.get("container", ""), candidate.get("container", "")
    if pc and not cc:
        return False, "candidate gives no container to check against the citation"
    if pc and cc:
        csim = title_similarity(pc, cc)
        if csim < ACCEPT_CONTAINER:
            return False, f"container {cc!r} vs {pc!r}"
    return True, "ok"


# ── search sources (each returns [] and a note on failure) ───────────────────


async def _crossref(client, parsed) -> tuple[list[dict], str]:
    q = " ".join(
        [" ".join(parsed.get("authors", [])), parsed["title"], parsed.get("year", "")]
    )
    try:
        r = await client.get(
            "https://api.crossref.org/works",
            params={"query.bibliographic": q, "rows": 5},
            headers={"User-Agent": f"zotmcp/1.0 (mailto:{DEFAULT_EMAIL})"},
        )
        r.raise_for_status()
        items = r.json().get("message", {}).get("items", [])
    except Exception as e:
        return [], f"crossref failed: {e!r}"
    out = []
    for w in items:
        issued = (w.get("issued") or {}).get("date-parts") or [[None]]
        out.append(
            {
                "title": (w.get("title") or [""])[0],
                "authors": [
                    f"{a.get('given', '')} {a.get('family', '')}".strip()
                    for a in w.get("author", [])
                    if isinstance(a, dict)
                ],
                "year": issued[0][0] if issued and issued[0] else None,
                "container": (w.get("container-title") or [""])[0],
                "doi": w.get("DOI"),
                "source": "crossref",
            }
        )
    return out, "crossref ok"


async def _openalex(client, parsed) -> tuple[list[dict], str]:
    try:
        r = await client.get(
            "https://api.openalex.org/works",
            params={
                "filter": f"title.search:{normalize_title(parsed['title'])}",
                "per-page": 5,
            },
        )
        r.raise_for_status()
        results = r.json().get("results", [])
    except Exception as e:
        return [], f"openalex failed: {e!r}"
    out = []
    for w in results:
        src = ((w.get("primary_location") or {}).get("source") or {}).get(
            "display_name"
        ) or ""
        doi = (w.get("doi") or "").replace("https://doi.org/", "") or None
        out.append(
            {
                "title": w.get("title") or "",
                "authors": [
                    (a.get("author") or {}).get("display_name", "")
                    for a in w.get("authorships", [])
                ],
                "year": w.get("publication_year"),
                "container": src,
                "doi": doi,
                "source": "openalex",
            }
        )
    return out, "openalex ok"


async def _semantic_scholar(client, parsed) -> tuple[list[dict], str]:
    try:
        r = await client.get(
            "https://api.semanticscholar.org/graph/v1/paper/search",
            params={
                "query": parsed["title"],
                "limit": 5,
                "fields": "title,year,authors,venue,externalIds",
            },
        )
        r.raise_for_status()
        data = r.json().get("data", [])
    except Exception as e:
        return [], f"semantic_scholar failed: {e!r}"
    out = [
        {
            "title": p.get("title") or "",
            "authors": [a.get("name", "") for a in p.get("authors", [])],
            "year": p.get("year"),
            "container": p.get("venue") or "",
            "doi": (p.get("externalIds") or {}).get("DOI"),
            "source": "semantic_scholar",
        }
        for p in data
    ]
    return out, "semantic_scholar ok"


# ── per-kind resolution ──────────────────────────────────────────────────────


def _from_paper(paper: PaperInfo) -> dict:
    creators = list(paper.creators) if paper.creators else _creators(paper.authors)
    meta: dict = {"title": paper.title, "creators": creators}
    date_val = paper.date or (str(paper.year) if paper.year else None)
    if date_val:
        meta["date"] = date_val
    if paper.doi:
        meta["doi"] = paper.doi
    if paper.url:
        meta["url"] = paper.url
    if paper.abstract:
        meta["abstractNote"] = paper.abstract
    if paper.publication_title:
        meta["publicationTitle"] = paper.publication_title
    if paper.extra:
        meta["extra"] = paper.extra
    fields: dict = {}
    for key, val in (
        ("volume", paper.volume),
        ("issue", paper.issue),
        ("pages", paper.pages),
        ("publisher", paper.publisher),
        ("ISSN", paper.issn),
        ("journalAbbreviation", paper.journal_abbreviation),
        ("language", paper.language),
        ("rights", paper.rights),
        ("accessDate", paper.access_date),
        ("libraryCatalog", paper.library_catalog),
    ):
        if val:
            fields[key] = val
    if fields:
        meta["fields"] = fields
    return meta


def _merge_extra(base_extra: str, overlay_extra: str) -> str:
    """Combine Extra lines from two sources without duplicating identical lines."""
    seen: set[str] = set()
    lines: list[str] = []
    for raw in (base_extra, overlay_extra):
        for ln in str(raw or "").splitlines():
            s = ln.strip()
            if s and s not in seen:
                seen.add(s)
                lines.append(s)
    return "\n".join(lines)


async def _resolve_doi_like(doi_or_arxiv: str, client, notes) -> Reference:
    paper = await resolve_paper(doi_or_arxiv, client=client)
    sources = ["arxiv"] if paper.arxiv_id else ["crossref+unpaywall"]
    if any(loc.get("source") == "openalex" for loc in paper.pdf_locations):
        sources.append("openalex")
    ref = Reference(
        item_type=paper.item_type,
        metadata=_from_paper(paper),
        pdf_url=paper.pdf_url,
        pdf_source=paper.pdf_source,
        pdf_locations=list(paper.pdf_locations),
        sources=sources,
    )
    if paper.arxiv_id:
        return ref
    try:
        item = await translate(paper.doi or doi_or_arxiv, "search", client=client)
        t_type, t_meta = to_metadata(item)
        for k in ("title", "publicationTitle"):
            if isinstance(t_meta.get(k), str):
                t_meta[k] = _unescape_html(t_meta[k])
        if isinstance(t_meta.get("fields"), dict):
            for k in ("journalAbbreviation", "publisher"):
                if isinstance(t_meta["fields"].get(k), str):
                    t_meta["fields"][k] = _unescape_html(t_meta["fields"][k])
        # translation-server wins on top-level bibliographic fields, while
        # preserving Crossref's `fields` and `extra` lines that translation-server lacks.
        base_fields = dict(ref.metadata.get("fields") or {})
        ts_fields = {k: v for k, v in (t_meta.get("fields") or {}).items() if v}
        merged_fields = {**base_fields, **ts_fields}
        merged_extra = _merge_extra(
            ref.metadata.get("extra", ""), t_meta.get("extra", "")
        )
        merged = {**ref.metadata, **{k: v for k, v in t_meta.items() if v}}
        if merged_fields:
            merged["fields"] = merged_fields
        if merged_extra:
            merged["extra"] = merged_extra
        if not t_meta.get("creators"):
            merged["creators"] = ref.metadata.get("creators", [])
        merged["doi"] = ref.metadata.get("doi") or t_meta.get("doi")
        ref.metadata, ref.item_type = merged, t_type
        ref.sources.append("translation-server")
    except TranslationError as e:
        notes.append(f"translation-server: {e}")
    if normalize_title(ref.metadata.get("title", "")) in (
        "",
        normalize_title(doi_or_arxiv),
    ):
        raise ResolutionError(f"No source resolved DOI {doi_or_arxiv!r}", notes)
    return ref


async def _openlibrary(client, isbn: str) -> dict:
    r = await client.get(
        "https://openlibrary.org/api/books",
        params={"bibkeys": f"ISBN:{isbn}", "format": "json", "jscmd": "data"},
    )
    r.raise_for_status()
    rec = (r.json() or {}).get(f"ISBN:{isbn}")
    if not rec or not rec.get("title"):
        raise ResolutionError(f"Open Library has no record for ISBN {isbn}")
    title = rec["title"] + (f": {rec['subtitle']}" if rec.get("subtitle") else "")
    meta: dict = {
        "title": title,
        "creators": _creators([a.get("name", "") for a in rec.get("authors", [])]),
        "fields": {"ISBN": isbn},
    }
    if rec.get("publish_date"):
        meta["date"] = rec["publish_date"]
    if rec.get("publishers"):
        meta["fields"]["publisher"] = rec["publishers"][0].get("name", "")
    if rec.get("publish_places"):
        meta["fields"]["place"] = rec["publish_places"][0].get("name", "")
    if rec.get("number_of_pages"):
        meta["fields"]["numPages"] = str(rec["number_of_pages"])
    return meta


_CROSSREF_BOOK_TYPES = ("book", "monograph", "edited-book", "reference-book")


async def _crossref_isbn(client, isbn: str) -> dict:
    """A Crossref book record whose own ISBN list holds ``isbn`` (chapters excluded)."""
    r = await client.get(
        "https://api.crossref.org/works",
        params={"filter": f"isbn:{isbn}", "rows": 5},
        headers={"User-Agent": f"zotmcp/1.0 (mailto:{DEFAULT_EMAIL})"},
    )
    r.raise_for_status()
    for w in r.json().get("message", {}).get("items", []):
        if w.get("type") not in _CROSSREF_BOOK_TYPES or not w.get("title"):
            continue
        if isbn not in {normalize_isbn(i) for i in w.get("ISBN", [])}:
            continue
        issued = (w.get("issued") or {}).get("date-parts") or [[None]]
        meta: dict = {
            "title": w["title"][0]
            + (f": {w['subtitle'][0]}" if w.get("subtitle") else ""),
            "creators": [
                {
                    "firstName": a.get("given", ""),
                    "lastName": a.get("family", ""),
                    "creatorType": "author",
                }
                if a.get("family")
                else {"name": a.get("name", ""), "creatorType": "author"}
                for a in (w.get("author") or w.get("editor") or [])
                if isinstance(a, dict)
            ],
            "fields": {"ISBN": isbn},
        }
        if issued and issued[0] and issued[0][0]:
            meta["date"] = str(issued[0][0])
        if w.get("publisher"):
            meta["fields"]["publisher"] = w["publisher"]
        if w.get("DOI"):
            meta["doi"] = w["DOI"]
        return meta
    raise ResolutionError(f"Crossref has no book record for ISBN {isbn}")


def _same_work(a: dict, b: dict) -> bool:
    """Do two records name the same work? Title alike (or one a subtitle-prefix of
    the other) and, when both name an author, the same first-author surname."""
    ta, tb = a.get("title", ""), b.get("title", "")
    if title_similarity(ta, tb) < ISBN_TITLE_AGREE and not _is_subtitle_prefix(ta, tb):
        return False
    sa = first_author_surname(a.get("creators"))
    sb = first_author_surname(b.get("creators"))
    return not (sa and sb and sa != sb)


def confirm_isbn(
    candidates: list[dict],
    expect_title: Optional[str] = None,
    expect_author: Optional[str] = None,
) -> tuple[Optional[dict], str]:
    """Pick the record that can be taken as the work behind an ISBN, or None.

    ``candidates`` are ``{"source", "item_type", "metadata"}`` from the catalogues that
    answered. Rules (a record is never confirmed by being the only thing a crowd-sourced
    or single catalogue says):

    * the caller named the work (``expect_title``/``expect_author``): a candidate that
      matches what was named is the work;
    * otherwise translation-server's record is taken if no other source contradicts it
      (alone, or agreed by the others); two sources that agree with each other confirm
      the work when translation-server has nothing; any disagreement, or one non-
      translation source alone, confirms nothing.
    """
    if expect_title or expect_author:
        want = {
            "title": expect_title or "",
            "creators": _creators([expect_author]) if expect_author else [],
        }
        for c in candidates:
            m = c["metadata"]
            t_ok = not expect_title or _same_work(
                {"title": expect_title}, {"title": m.get("title", "")}
            )
            a_ok = not expect_author or (
                first_author_surname(want["creators"])
                == first_author_surname(m.get("creators"))
            )
            if t_ok and a_ok:
                return c, "matches the title/author the caller named"
        return None, "no source's record matches the title/author the caller named"
    ts = [c for c in candidates if c["source"] == "translation-server"]
    others = [c for c in candidates if c["source"] != "translation-server"]
    if ts:
        bad = [
            o["source"]
            for o in others
            if not _same_work(ts[0]["metadata"], o["metadata"])
        ]
        if bad:
            return None, "translation-server and " + ", ".join(bad) + " disagree"
        return ts[0], "translation-server" + (
            " agreed by " + ", ".join(o["source"] for o in others) if others else ""
        )
    for i, a in enumerate(others):
        for b in others[i + 1 :]:
            if _same_work(a["metadata"], b["metadata"]):
                rest = [o for o in others if o is not a and o is not b]
                if all(_same_work(a["metadata"], o["metadata"]) for o in rest):
                    return a, f"{a['source']} and {b['source']} agree"
                return None, "sources disagree"
    if len(others) > 1:
        return None, "sources disagree"
    return None, "only one catalogue answered and nothing else confirms it"


async def _resolve_isbn(
    isbn_text: str,
    client,
    notes,
    expect_title: Optional[str] = None,
    expect_author: Optional[str] = None,
) -> Reference:
    isbn = normalize_isbn(isbn_text)
    cands: list[dict] = []
    try:
        item = await translate(isbn, "search", client=client)
        t_type, meta = to_metadata(item)
        meta.setdefault("fields", {}).setdefault("ISBN", isbn)
        cands.append(
            {"source": "translation-server", "item_type": t_type, "metadata": meta}
        )
    except TranslationError as e:
        notes.append(f"translation-server: {e}")
    for name, fetch in (("openlibrary", _openlibrary), ("crossref", _crossref_isbn)):
        try:
            cands.append(
                {
                    "source": name,
                    "item_type": "book",
                    "metadata": await fetch(client, isbn),
                }
            )
        except Exception as e:
            notes.append(f"{name}: {e}")
    if not cands:
        raise ResolutionError(f"No source resolved ISBN {isbn}", notes)
    chosen, why = confirm_isbn(cands, expect_title, expect_author)
    if chosen is None:
        review = [
            {
                "source": c["source"],
                "title": c["metadata"].get("title"),
                "authors": [
                    " ".join(
                        filter(
                            None,
                            [a.get("firstName"), a.get("lastName") or a.get("name")],
                        )
                    )
                    for a in c["metadata"].get("creators", [])
                ],
                "date": c["metadata"].get("date"),
                "publisher": (c["metadata"].get("fields") or {}).get("publisher"),
            }
            for c in cands
        ]
        raise NotConfirmed(
            f"No source confirms the work behind ISBN {isbn}: {why}", notes, review
        )
    notes.append(f"isbn {isbn} confirmed: {why}")
    return Reference(
        chosen["item_type"],
        chosen["metadata"],
        sources=[chosen["source"]],
        verified=True,
        notes=notes,
    )


async def _resolve_url(url: str, client, notes) -> Reference:
    try:
        item = await translate(url, "web", client=client)
    except TranslationError as e:
        notes.append(f"translation-server: {e}")
        raise ResolutionError(f"translation-server could not read {url}", notes) from e
    t_type, meta = to_metadata(item)
    return Reference(t_type, meta, sources=["translation-server"], notes=notes)


async def _resolve_citation(text: str, client, notes) -> Reference:
    parsed = parse_citation(text)
    if not parsed.get("title"):
        raise ResolutionError(
            "Could not parse this as a journal-article citation (expected e.g. "
            "\"Authors, 'Title' (2018) 40(4) Journal 469\"); pass a DOI, ISBN or URL instead",
            notes,
        )
    for search in (_crossref, _openalex, _semantic_scholar):
        cands, note = await search(client, parsed)
        notes.append(note)
        for cand in cands:
            ok, why = accept(cand, parsed)
            if not ok:
                notes.append(
                    f"rejected {cand.get('source')} {cand.get('title', '')[:50]!r} ({cand.get('year')}): {why}"
                )
                continue
            if cand.get("doi"):
                ref = await _resolve_doi_like(cand["doi"], client, notes)
                ref.sources.insert(0, f"citation->{cand['source']}")
                ref.notes = notes
                return ref
            meta = _citation_metadata(parsed)
            return Reference(
                "journalArticle",
                meta,
                sources=[f"citation->{cand['source']}"],
                notes=notes,
            )
    meta = _citation_metadata(parsed)
    return Reference(
        "journalArticle",
        meta,
        sources=["citation"],
        verified=False,
        tags=[CITATION_ONLY_TAG],
        notes=notes
        + ["no source confirmed this citation; record built from the citation text"],
    )


def _citation_metadata(parsed: dict) -> dict:
    meta: dict = {
        "title": parsed["title"],
        "creators": _creators(parsed.get("authors", [])),
    }
    if parsed.get("year"):
        meta["date"] = parsed["year"]
    if parsed.get("container"):
        meta["publicationTitle"] = parsed["container"]
    fields = {k: parsed[k] for k in ("volume", "issue", "pages") if parsed.get(k)}
    if fields:
        meta["fields"] = fields
    return meta


async def resolve_reference(
    identifier: str,
    client: Optional[httpx.AsyncClient] = None,
    expect_title: Optional[str] = None,
    expect_author: Optional[str] = None,
) -> Reference:
    """Resolve any supported reference form to a ``Reference``.

    Raises ``ResolutionError`` when no source answers and its subclass ``NotConfirmed``
    when sources answered but none can be taken as the work (an ISBN only). The
    ``expect_*`` arguments name the work an ISBN is meant to be (checked, not trusted).
    """
    kind = classify(identifier)
    notes: list[str] = []
    owns = client is None
    if owns:
        client = httpx.AsyncClient(timeout=HTTP_TIMEOUT, follow_redirects=True)
    try:
        s = identifier.strip()
        if kind in ("doi", "arxiv"):
            s = (
                re.sub(r"^(https?://(dx\.)?doi\.org/|doi:)", "", s, flags=re.IGNORECASE)
                if kind == "doi"
                else s
            )
            ref = await _resolve_doi_like(s, client, notes)
        elif kind == "isbn":
            ref = await _resolve_isbn(s, client, notes, expect_title, expect_author)
        elif kind == "url":
            ref = await _resolve_url(s, client, notes)
        else:
            ref = await _resolve_citation(s, client, notes)
        ref.notes = notes
        return ref
    finally:
        if owns:
            await client.aclose()
