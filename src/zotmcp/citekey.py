"""Native citationKey generation in the library's existing Better BibTeX shape.

Existing keys look like ``gorwaWhatPlatformGovernance2019``: lower-case first-author
surname + the first three significant title words in CamelCase + year. Generating the
same shape on create means items added through zotmcp carry a native ``citationKey``
immediately (the library's single key policy; see ``citation_key_gate``) without
waiting for a Zotero desktop client running Better BibTeX to see them.
"""

from __future__ import annotations

import re
import unicodedata

from zotmcp.matching import first_author_surname, year_of

_SKIP = {
    "a",
    "an",
    "the",
    "and",
    "or",
    "but",
    "of",
    "in",
    "on",
    "at",
    "to",
    "for",
    "from",
    "with",
    "by",
    "as",
    "is",
    "are",
    "was",
    "were",
    "be",
    "been",
    "do",
    "does",
    "did",
    "into",
    "onto",
    "over",
    "under",
    "about",
    "its",
    "it",
    "this",
    "that",
    "these",
    "those",
    "how",
    "if",
    "so",
    "than",
    "via",
    "per",
}


def _words(title: str) -> list[str]:
    t = unicodedata.normalize("NFKD", title or "")
    t = "".join(c for c in t if not unicodedata.combining(c))
    return re.findall(r"[A-Za-z0-9]+", t)


def make_citation_key(creators, title: str, date: str) -> str:
    """Return a citation key, or '' if there is no author or no year to build it from."""
    author = first_author_surname(creators)
    year = year_of(date)
    if not author or year is None:
        return ""
    words = [w for w in _words(title) if w.lower() not in _SKIP][:3]
    camel = "".join(
        w if w.isupper() and len(w) > 1 else w[:1].upper() + w[1:].lower()
        for w in words
    )
    return f"{author}{camel}{year}"
