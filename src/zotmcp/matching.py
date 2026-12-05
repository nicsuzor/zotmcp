"""Fail-safe matching of an incoming reference against existing library items.

Pure functions only (no network, no Zotero client), so the decision rule can be
unit-tested and measured on a fixed set.

Decision rule
-------------
``decide(incoming, candidates)`` returns one of three statuses:

``match``
    The incoming reference IS an existing item. The writer must not create a new
    item and must not modify the existing one. One of:

    1. DOI equality (DOI field, a ``DOI:`` line in Extra, or a doi.org URL).
    2. ISBN equality (normalised to ISBN-13).
    3. Title similarity >= ``MATCH_TITLE_THRESHOLD`` (0.97, on case-, accent- and
       punctuation-folded titles) AND same first-author surname AND both years
       present and within ``YEAR_TOLERANCE`` (2) of each other (online-first vs print years differ).
    4. Same normalised URL AND title similarity >= ``URL_TITLE_THRESHOLD`` (0.5),
       or either side has no title.

``review``
    Not confident enough to call it the same work, but close enough that a human
    should look. The writer creates a NEW item, tagged ``REVIEW_TAG``, with the
    candidate keys recorded on the new item only. Raised when:

    * title similarity >= ``REVIEW_TITLE_THRESHOLD`` (0.85) and the first author
      or the year agrees, or
    * title similarity >= ``MATCH_TITLE_THRESHOLD`` but the author or year
      disagrees or is missing (generic titles), or
    * one title is a whole-word prefix of the other on a subtitle boundary
      (>= 2 words) and the first author agrees.

``none``
    Nothing close. The writer creates a new item.

Fail-safe: a fuzzy or below-threshold result never merges and never edits an
existing item; the worst outcome of a wrong ``review``/``none`` is one extra item
tagged for a human, and the worst outcome of a wrong ``match`` is a skipped
add, which is why the match rules are conjunctions, not similarities alone.
"""

from __future__ import annotations

import difflib
import re
import unicodedata
from dataclasses import dataclass, field
from typing import Iterable, Optional

from rapidfuzz import fuzz

MATCH_TITLE_THRESHOLD = 0.97
REVIEW_TITLE_THRESHOLD = 0.85
URL_TITLE_THRESHOLD = 0.5
YEAR_TOLERANCE = 2

REVIEW_TAG = "zotmcp-review/possible-duplicate"

_TITLE_PREFIXES = ("commentary",)  # an editorial or book review is a different work
_DOI_RE = re.compile(r"10\.\d{4,9}/[^\s\"<>]+", re.IGNORECASE)


# ── normalisation ────────────────────────────────────────────────────────────


def _fold(text: str) -> str:
    text = unicodedata.normalize("NFKD", text or "")
    return "".join(c for c in text if not unicodedata.combining(c))


def normalize_title(title: str) -> str:
    """Lowercase, accent-fold, drop a leading 'Commentary:'-style label and all punctuation."""
    t = _fold(title).lower().strip()
    for prefix in _TITLE_PREFIXES:
        m = re.match(rf"^{prefix}\s*[:\-–—]\s*", t)
        if m:
            t = t[m.end() :]
            break
    t = re.sub(r"[^a-z0-9]+", " ", t)
    return re.sub(r"\s+", " ", t).strip()


def title_similarity(a: str, b: str) -> float:
    na, nb = normalize_title(a), normalize_title(b)
    if not na or not nb:
        return 0.0
    return fuzz.ratio(na, nb) / 100.0


def _is_subtitle_prefix(a: str, b: str) -> bool:
    """True if one title is a whole-word prefix (>= 2 words) of the other."""
    ta, tb = normalize_title(a).split(), normalize_title(b).split()
    if not ta or not tb or ta == tb:
        return False
    short, long_ = (ta, tb) if len(ta) < len(tb) else (tb, ta)
    return len(short) >= 2 and long_[: len(short)] == short


_GENERIC_TITLES = {
    "introduction",
    "editorial",
    "preface",
    "foreword",
    "afterword",
    "conclusion",
    "commentary",
    "review",
    "book review",
    "acknowledgements",
    "contents",
    "index",
    "abstract",
    "overview",
    "epilogue",
    "prologue",
    "symposium",
}


_ORDINALS = {
    "first",
    "second",
    "third",
    "fourth",
    "fifth",
    "sixth",
    "seventh",
    "eighth",
    "ninth",
    "tenth",
    "three",
    "seven",
    "eight",
    "eleven",
    "twelve",
}


def _same_work_title(a: str, b: str) -> bool:
    """Guard the fuzzy title rule against near-identical titles of different works.

    A one-character difference in a long title scores > 0.97, so series volumes
    ("Part I" / "Part II", "One" / "Two", "A" / "B", "1" / "2") would otherwise
    match. Titles are the same work only if they are identical after normalisation,
    or every word that differs is a plain alphabetic word of 5+ letters that is not an
    ordinal (a spelling variant: theorisation / theorization). Generic titles
    ("Introduction") never match on title alone.
    """
    na, nb = normalize_title(a), normalize_title(b)
    if na in _GENERIC_TITLES or nb in _GENERIC_TITLES:
        return False
    if na == nb:
        return True
    ta, tb = na.split(), nb.split()
    for tag, i1, i2, j1, j2 in difflib.SequenceMatcher(
        None, ta, tb, autojunk=False
    ).get_opcodes():
        if tag == "equal":
            continue
        for tok in ta[i1:i2] + tb[j1:j2]:
            if not (tok.isalpha() and len(tok) >= 5 and tok not in _ORDINALS):
                return False
        if i2 - i1 == 1 and j2 - j1 == 1:
            x, y = ta[i1], tb[j1]
            if x.endswith(y) or y.endswith(x):  # legal / illegal, social / antisocial
                return False
    return True


def _first_initial(creators) -> str:
    creators = list(creators or [])
    chosen = next(
        (c for c in creators if c.get("creatorType", "author") == "author"), None
    )
    chosen = chosen or (creators[0] if creators else {})
    first = chosen.get("firstName") or ""
    return re.sub(r"[^a-z]", "", _fold(first).lower())[:1]


def _initials_agree(a, b) -> bool:
    """Same surname is not same person: when both give a first name, initials must agree."""
    ia, ib = _first_initial(a), _first_initial(b)
    return not ia or not ib or ia == ib


def _dois_conflict(in_doi: str, data: dict) -> bool:
    """Two different DOIs are two works (an article and its reply or companion)."""
    have = item_dois(data)
    return bool(in_doi and have and in_doi not in have)


def _type_compatible(a, b) -> bool:
    """A chapter is not its book: bookSection only matches bookSection."""
    return not (a and b and (a == "bookSection") != (b == "bookSection"))


def _title_of(cands, key) -> str:
    return next((d.get("title", "") for k, d in cands if k == key), "")


def normalize_doi(doi: str) -> str:
    doi = (doi or "").strip()
    for prefix in (
        "https://doi.org/",
        "http://doi.org/",
        "https://dx.doi.org/",
        "http://dx.doi.org/",
        "doi:",
    ):
        if doi.lower().startswith(prefix):
            doi = doi[len(prefix) :]
            break
    return doi.strip().rstrip(".,;").lower()


def normalize_isbn(isbn: str) -> str:
    """Digits-only ISBN-13 ('' if not a valid length)."""
    s = re.sub(r"[^0-9Xx]", "", isbn or "").upper()
    if len(s) == 13 and s.isdigit():
        return s
    if len(s) == 10:
        core = "978" + s[:9]
        total = sum(int(d) * (1 if i % 2 == 0 else 3) for i, d in enumerate(core))
        return core + str((10 - total % 10) % 10)
    return ""


def normalize_url(url: str) -> str:
    u = (url or "").strip().lower()
    u = re.sub(r"^https?://", "", u)
    u = re.sub(r"^(www|classic)\.", "", u)
    u = u.split("#", 1)[
        0
    ]  # the query string is kept: ?abstract_id=N names the document
    return u.rstrip("/")


def year_of(date: str) -> Optional[int]:
    m = re.search(r"(?<!\d)(1[5-9]\d\d|20\d\d)(?!\d)", str(date or ""))
    return int(m.group(1)) if m else None


def first_author_surname(creators: Iterable[dict] | None) -> str:
    creators = list(creators or [])
    chosen = next(
        (c for c in creators if c.get("creatorType", "author") == "author"), None
    )
    if chosen is None and creators:
        chosen = creators[0]
    if not chosen:
        return ""
    name = chosen.get("lastName") or chosen.get("name") or ""
    if not chosen.get("lastName") and " " in name.strip():
        name = name.strip().split()[-1]
    return re.sub(r"[^a-z]", "", _fold(name).lower())


def item_dois(data: dict) -> set[str]:
    """Every DOI an existing item carries: DOI field, Extra lines, doi.org URL."""
    found: set[str] = set()
    if data.get("DOI"):
        found.add(normalize_doi(data["DOI"]))
    for line in str(data.get("extra", "") or "").splitlines():
        if line.strip().lower().startswith("doi:"):
            found.add(normalize_doi(line.split(":", 1)[1]))
    url = str(data.get("url", "") or "")
    if "doi.org/" in url.lower():
        m = _DOI_RE.search(url)
        if m:
            found.add(normalize_doi(m.group(0)))
    found.discard("")
    return found


_ISBN_LINE = re.compile(r"^\s*isbn(?:[- ]?1[03])?\s*[:=]?\s*(.+)$", re.IGNORECASE)


def item_isbns(data: dict) -> set[str]:
    """Every ISBN an existing item carries: the ISBN field and ``ISBN``/``ISBN-13``/
    ``ISBN 978...`` lines in Extra, hyphenated or not."""
    found = set()
    for chunk in re.split(r"[\s,;]+", str(data.get("ISBN", "") or "")):
        n = normalize_isbn(chunk)
        if n:
            found.add(n)
    for line in str(data.get("extra", "") or "").splitlines():
        m = _ISBN_LINE.match(line)
        if not m:
            continue
        # hyphen-grouped digits ("978-0-8070-4301-1") stay one ISBN
        for chunk in re.findall(r"[0-9][0-9\-]{8,16}[0-9Xx]", m.group(1)):
            n = normalize_isbn(chunk)
            if n:
                found.add(n)
    return found


# ── decision ─────────────────────────────────────────────────────────────────


@dataclass
class MatchDecision:
    status: str  # "match" | "review" | "none"
    key: Optional[str] = None  # the matched item key (status == "match")
    rule: Optional[str] = None  # which rule fired
    score: float = 0.0  # title similarity of the deciding candidate
    review_keys: list[str] = field(default_factory=list)  # status == "review"
    also_matches: list[str] = field(
        default_factory=list
    )  # other items satisfying the rule

    def as_dict(self) -> dict:
        return {
            "status": self.status,
            "key": self.key,
            "rule": self.rule,
            "score": round(self.score, 3),
            "review_keys": self.review_keys,
            "also_matches": self.also_matches,
        }


def _cand_data(candidate: dict) -> dict:
    return candidate.get("data", candidate)


def _prefer(
    keys_scores: list[tuple[str, float, bool]],
) -> list[tuple[str, float, bool]]:
    # best score first, then items that already carry a citation key, then key (stable)
    return sorted(keys_scores, key=lambda t: (-t[1], not t[2], t[0]))


def decide(incoming: dict, candidates: Iterable[dict]) -> MatchDecision:
    """Decide whether ``incoming`` is an existing item.

    Args:
        incoming: {title, creators, date|year, doi, isbn, url}. Keys optional.
        candidates: Zotero items (``{"key", "data": {...}}``); attachments and
            notes are ignored.
    """
    in_title = incoming.get("title", "") or ""
    in_author = first_author_surname(incoming.get("creators"))
    in_year = year_of(incoming.get("date") or incoming.get("year") or "")
    in_doi = normalize_doi(incoming.get("doi", "") or "")
    in_isbn = normalize_isbn(incoming.get("isbn", "") or incoming.get("ISBN", "") or "")
    in_url = normalize_url(incoming.get("url", "") or "")

    cands = []
    for c in candidates:
        d = _cand_data(c)
        if d.get("itemType") in ("attachment", "note", "annotation"):
            continue
        cands.append((c.get("key") or d.get("key"), d))

    def _best(hits: list[tuple[str, float, bool]], rule: str) -> MatchDecision:
        ranked = _prefer(hits)
        return MatchDecision(
            "match",
            key=ranked[0][0],
            rule=rule,
            score=ranked[0][1],
            also_matches=[k for k, _, _ in ranked[1:]],
        )

    review: list[str] = []

    # 1. DOI, 2. ISBN: identifier equality
    if in_doi:
        hits = [
            (
                k,
                title_similarity(in_title, d.get("title", "")),
                bool(d.get("citationKey")),
            )
            for k, d in cands
            if in_doi in item_dois(d)
        ]
        if hits:
            return _best(hits, "doi")
    if in_isbn:
        hits = [
            (
                k,
                title_similarity(in_title, d.get("title", "")),
                bool(d.get("citationKey")),
            )
            for k, d in cands
            if in_isbn in item_isbns(d)
        ]
        # A shared ISBN is not enough: chapters of an edited volume carry the book's
        # ISBN, and catalogues carry wrong ISBNs. The titles must also be alike (or the
        # incoming title absent); a shared ISBN with an unlike title goes to review.
        shared = hits
        hits = [
            h
            for h in hits
            if not in_title
            or (
                h[1] >= REVIEW_TITLE_THRESHOLD
                and _same_work_title(in_title, _title_of(cands, h[0]))
            )
        ]
        if hits:
            return _best(hits, "isbn")
        review.extend(k for k, _, _ in shared)

    # 3. title + first author + year
    hits = []
    for k, d in cands:
        sim = title_similarity(in_title, d.get("title", ""))
        c_author = first_author_surname(d.get("creators"))
        c_year = year_of(d.get("date", ""))
        author_eq = (
            bool(in_author)
            and in_author == c_author
            and _initials_agree(incoming.get("creators"), d.get("creators"))
        )
        year_ok = (
            in_year is not None
            and c_year is not None
            and abs(in_year - c_year) <= YEAR_TOLERANCE
        )
        if (
            sim >= MATCH_TITLE_THRESHOLD
            and not _dois_conflict(in_doi, d)
            and _type_compatible(incoming.get("itemType"), d.get("itemType"))
            and author_eq
            and year_ok
            and _same_work_title(in_title, d.get("title", ""))
        ):
            hits.append((k, sim, bool(d.get("citationKey"))))
        elif sim >= MATCH_TITLE_THRESHOLD:
            review.append(k)  # same title, author/year disagree or are missing
        elif sim >= REVIEW_TITLE_THRESHOLD and (author_eq or year_ok):
            review.append(k)
        elif _is_subtitle_prefix(in_title, d.get("title", "")) and author_eq:
            review.append(k)
    if hits:
        return _best(hits, "title+author+year")

    # 4. URL
    if in_url:
        hits = []
        for k, d in cands:
            if normalize_url(d.get("url", "")) != in_url:
                continue
            sim = title_similarity(in_title, d.get("title", ""))
            if not (in_title and d.get("title")):
                continue
            # A bare host (a journal or SSRN homepage) names a document only for a
            # website record; for anything else the URL needs a path and alike titles.
            both_web = (
                incoming.get("itemType") == "webpage" and d.get("itemType") == "webpage"
            )
            has_path = "/" in in_url.rstrip("/")
            if (both_web and sim >= URL_TITLE_THRESHOLD) or (
                has_path and sim >= REVIEW_TITLE_THRESHOLD
            ):
                hits.append((k, sim, bool(d.get("citationKey"))))
        if hits:
            return _best(hits, "url")

    if review:
        return MatchDecision("review", rule="fuzzy", review_keys=sorted(set(review)))
    return MatchDecision("none")
