"""Matcher decision rule: positive controls, negative controls, leave-one-out.

Offline: candidates are recorded library records (tests/fixtures/library_controls.json,
public bibliographic metadata read from the group library 2026-12-05). The set is the
fixed test set of PKB note kb_bdc4a405 (M1-M6 positives, N1-N4 negatives).
"""

from __future__ import annotations

import json
from pathlib import Path

import pytest

from zotmcp.matching import (
    decide,
    normalize_doi,
    normalize_isbn,
    normalize_title,
    title_similarity,
    year_of,
    first_author_surname,
    item_dois,
)

FIXTURE = json.loads(
    (Path(__file__).parent / "fixtures" / "library_controls.json").read_text()
)
LIB = {r["key"]: r for r in FIXTURE}
# test-added items: not part of the pre-existing library for matching purposes
ADDED = {"8RSP2U67", "PVP43A4D", "6KAJ3XHK", "P2HSDP9M", "VVMFA2ZA"}
# pairs of library items that ARE the same work (a match between them is correct)
SAME_WORK = {frozenset({"FMS572ZA", "6LBFJGEB"})}  # Harvard Law Review + SSRN preprint
BASE_LIBRARY = [r for k, r in LIB.items() if k not in ADDED]


def _incoming_from(key: str, with_doi: bool = False) -> dict:
    d = LIB[key]["data"]
    out = {"title": d["title"], "creators": d["creators"], "date": d["date"], "url": ""}
    if with_doi and d.get("DOI"):
        out["doi"] = d["DOI"]
    return out


# ── positive controls (must match the expected existing item) ───────────────

POSITIVES = {
    "M1 DOI match": (
        {
            "title": "What is platform governance?",
            "doi": "https://doi.org/10.1080/1369118X.2019.1573914",
            "creators": [
                {"firstName": "Robert", "lastName": "Gorwa", "creatorType": "author"}
            ],
            "date": "2019",
        },
        "WGR3855R",
        "doi",
    ),
    "M2 HeinOnline-only library record": (
        {
            "title": "Private Digital Libraries and Orphan Works",
            "doi": "10.15779/z38140w",
            "creators": [
                {
                    "firstName": "Randal C.",
                    "lastName": "Picker",
                    "creatorType": "author",
                }
            ],
            "date": "2012",
        },
        "RGSPKDPT",
        "title+author+year",
    ),
    "M3 same work, different URL": (
        {
            "title": "The Liability of Australian Online Intermediaries",
            "creators": [
                {
                    "firstName": "Kylie",
                    "lastName": "Pappalardo",
                    "creatorType": "author",
                },
                {"firstName": "Nicolas", "lastName": "Suzor", "creatorType": "author"},
            ],
            "date": "2018",
            "url": "http://classic.austlii.edu.au/au/journals/SydLawRw/2018/20.pdf",
        },
        "J98LKFJQ",
        "title+author+year",
    ),
    "M4 upper-case library title / SSRN year": (
        {
            "title": "THE NEW GOVERNORS: THE PEOPLE, RULES, AND PROCESSES GOVERNING ONLINE SPEECH",
            "creators": [
                {"firstName": "Kate", "lastName": "Klonick", "creatorType": "author"}
            ],
            "date": "2018",
            "doi": "10.2139/ssrn.2937985",
        },
        {"FMS572ZA", "6LBFJGEB"},
        "title+author+year",
    ),  # the library holds the work twice (HLR + SSRN preprint)
    "M5 Commentary: prefix": (
        {
            "title": "Commentary: Content moderation, AI, and the question of scale",
            "creators": [
                {
                    "firstName": "Tarleton",
                    "lastName": "Gillespie",
                    "creatorType": "author",
                }
            ],
            "date": "2020",
        },
        "Q97Y9XPU",
        "title+author+year",
    ),
    "M6 DOI absent from library record": (
        {
            "title": "Platformisation",
            "doi": "10.14763/2019.4.1425",
            "creators": [
                {"firstName": "Thomas", "lastName": "Poell", "creatorType": "author"}
            ],
            "date": "2019",
        },
        "LW3AGTAA",
        "title+author+year",
    ),
}


@pytest.mark.parametrize("name", POSITIVES)
def test_positive_control_matches_expected_item(name):
    incoming, expected, rule = POSITIVES[name]
    d = decide(incoming, BASE_LIBRARY)
    assert d.status == "match", d
    assert d.key in (expected if isinstance(expected, set) else {expected})
    assert d.rule == rule


# ── negative controls (must NOT match a different item) ────────────────────


def test_n1_near_duplicate_titles_match_only_themselves():
    d = decide(_incoming_from("9C3JBNZM"), BASE_LIBRARY)
    assert (d.status, d.key) == ("match", "9C3JBNZM")
    d = decide(_incoming_from("7L4M74Q2"), BASE_LIBRARY)
    assert (d.status, d.key) == ("match", "7L4M74Q2")
    d = decide(_incoming_from("RGBR7U8J"), BASE_LIBRARY)
    assert (d.status, d.key) == ("match", "RGBR7U8J")


def test_n2_same_first_author_and_year_each_match_only_themselves():
    for key in ("7L4M74Q2", "3PARK5SM", "J98LKFJQ"):
        d = decide(_incoming_from(key), BASE_LIBRARY)
        assert (d.status, d.key) == ("match", key), (key, d)


def test_n3_adjacent_years_no_cross_matches():
    for key in ("Q97Y9XPU", "Z3GPZ838", "69T5RWG6"):
        d = decide(_incoming_from(key), BASE_LIBRARY)
        assert (d.status, d.key) == ("match", key), (key, d)


NEW_WORKS = {
    "N4 Ng 2025 (T02)": {
        "title": "Combatting the Code: Regulating Automated Government",
        "creators": [
            {"firstName": "Alfred", "lastName": "Ng", "creatorType": "author"}
        ],
        "date": "2025",
        "doi": "10.1017/9781009599207",
    },
    "N4 Mason and Czapski 2017 (T06)": {
        "title": "Regulating Cyber-Racism",
        "creators": [
            {"firstName": "Gail", "lastName": "Mason", "creatorType": "author"}
        ],
        "date": "2017",
    },
}


@pytest.mark.parametrize("name", NEW_WORKS)
def test_n4_genuinely_new_work_matches_nothing(name):
    d = decide(NEW_WORKS[name], BASE_LIBRARY)
    assert d.status != "match", d


def test_leave_one_out_no_false_match_across_whole_library():
    """Withhold each library item and present it: it must not match any OTHER item."""
    false_matches = []
    for key, rec in LIB.items():
        if key in ADDED:
            continue
        others = [r for k, r in LIB.items() if k != key and k not in ADDED]
        d = decide(_incoming_from(key, with_doi=True), others)
        if d.status == "match" and frozenset({key, d.key}) not in SAME_WORK:
            false_matches.append((key, d.key, d.rule))
    assert false_matches == []


def test_duplicate_in_library_still_resolves_without_creating():
    """8RSP2U67 and LW3AGTAA are the same work already; either answer is a match, never 'none'."""
    d = decide(POSITIVES["M6 DOI absent from library record"][0], list(LIB.values()))
    assert d.status == "match" and d.key in {"LW3AGTAA", "8RSP2U67"}
    assert d.key == "8RSP2U67" or d.also_matches  # the other copy is reported


# ── fail-safe behaviour ─────────────────────────────────────────────────────


def test_subtitle_only_title_goes_to_review_not_match():
    d = decide(
        {
            "title": "Digital constitutionalism",
            "creators": [
                {"lastName": "Celeste", "firstName": "Edoardo", "creatorType": "author"}
            ],
            "date": "2019",
        },
        BASE_LIBRARY,
    )
    assert d.status == "review" and "9C3JBNZM" in d.review_keys


def test_same_title_different_author_goes_to_review_not_match():
    d = decide(
        {
            "title": "Platformisation",
            "creators": [
                {"lastName": "Someone", "firstName": "Else", "creatorType": "author"}
            ],
            "date": "2015",
        },
        BASE_LIBRARY,
    )
    assert d.status == "review"


def test_same_title_missing_year_goes_to_review_not_match():
    d = decide(
        {
            "title": "Platformisation",
            "creators": [
                {"lastName": "Poell", "firstName": "Thomas", "creatorType": "author"}
            ],
        },
        BASE_LIBRARY,
    )
    assert d.status == "review"


def test_title_alone_never_matches():
    d = decide({"title": "What is platform governance?"}, BASE_LIBRARY)
    assert d.status == "review"


def test_attachments_and_notes_ignored():
    d = decide(
        {"title": "X", "doi": "10.1/x"},
        [
            {
                "key": "A",
                "data": {"itemType": "attachment", "title": "X", "DOI": "10.1/x"},
            }
        ],
    )
    assert d.status == "none"


def test_url_match_for_url_only_item():
    cand = [
        {
            "key": "W",
            "data": {
                "itemType": "webpage",
                "title": "Santa Clara Principles",
                "url": "https://santaclaraprinciples.org/",
            },
        }
    ]
    d = decide(
        {
            "title": "Santa Clara Principles on Transparency",
            "url": "http://www.santaclaraprinciples.org",
            "itemType": "webpage",
        },
        cand,
    )
    assert (d.status, d.key, d.rule) == ("match", "W", "url")


def test_doi_found_in_extra():
    cand = [
        {
            "key": "E",
            "data": {
                "itemType": "journalArticle",
                "title": "Totally different",
                "extra": "DOI: 10.1234/ABC\nvolume: 8",
            },
        }
    ]
    assert decide({"title": "Whatever", "doi": "doi:10.1234/abc"}, cand).key == "E"


def test_isbn10_matches_isbn13():
    cand = [
        {
            "key": "B",
            "data": {
                "itemType": "book",
                "title": "Custodians of the Internet",
                "ISBN": "9780300173130",
            },
        }
    ]
    d = decide({"title": "Custodians of the Internet", "isbn": "0300173134"}, cand)
    assert (d.status, d.key, d.rule) == ("match", "B", "isbn")


def test_helpers():
    assert normalize_doi("https://doi.org/10.1/ABC.") == "10.1/abc"
    assert normalize_isbn("0-300-17313-4") == "9780300173130"
    assert normalize_isbn("123") == ""
    assert year_of("Spring 2019/11/29") == 2019 and year_of("") is None
    assert first_author_surname([{"name": "Jane Q Doe"}]) == "doe"
    assert normalize_title("Commentary: Hello, World!") == "hello world"
    assert title_similarity("a b c", "") == 0.0
    assert item_dois({"url": "https://doi.org/10.5555/XyZ"}) == {"10.5555/xyz"}


def test_online_first_vs_print_year_within_tolerance_matches():
    """Crawford & Gillespie: library 2014 (online-first), citation 2016 (print)."""
    d = decide(
        {
            "title": "What is a flag for? Social media reporting tools and the vocabulary of complaint",
            "creators": [
                {"firstName": "Kate", "lastName": "Crawford"},
                {"firstName": "Tarleton", "lastName": "Gillespie"},
            ],
            "date": "2016",
        },
        BASE_LIBRARY,
    )
    assert (d.status, d.key) == ("match", "69T5RWG6")


def test_same_title_same_author_five_years_apart_is_review_not_match():
    d = decide(
        {
            "title": "What is platform governance?",
            "creators": [{"firstName": "Robert", "lastName": "Gorwa"}],
            "date": "2024",
        },
        BASE_LIBRARY,
    )
    assert d.status == "review"


# ── review findings on PR 27: false matches the first rule set allowed ──────


def test_shared_isbn_of_a_different_chapter_is_not_a_match():
    cand = [
        {
            "key": "C1",
            "data": {
                "itemType": "bookSection",
                "title": "Chapter One",
                "ISBN": "9780198807346",
            },
        }
    ]
    d = decide({"title": "Chapter Two", "isbn": "9780198807346"}, cand)
    assert d.status != "match"


def test_url_query_string_distinguishes_documents():
    cand = [
        {
            "key": "S1",
            "data": {
                "itemType": "journalArticle",
                "title": "Alpha",
                "url": "https://papers.ssrn.com/sol3/papers.cfm?abstract_id=1",
            },
        }
    ]
    d = decide(
        {
            "title": "Alpha",
            "url": "https://papers.ssrn.com/sol3/papers.cfm?abstract_id=2",
        },
        cand,
    )
    assert d.status != "match"


def test_url_alone_never_matches_without_titles():
    cand = [
        {
            "key": "S1",
            "data": {"itemType": "webpage", "title": "", "url": "https://x.org/a"},
        }
    ]
    assert decide({"title": "", "url": "https://x.org/a"}, cand).status != "match"


def test_numbered_series_titles_do_not_match():
    a = {
        "key": "P1",
        "data": {
            "itemType": "report",
            "title": "Regulating platform power in Australia: Part 1",
            "creators": [{"lastName": "Smith", "creatorType": "author"}],
            "date": "2019",
        },
    }
    d = decide(
        {
            "title": "Regulating platform power in Australia: Part 2",
            "creators": [{"lastName": "Smith", "creatorType": "author"}],
            "date": "2019",
        },
        [a],
    )
    assert d.status != "match"


@pytest.mark.parametrize("title", ["Introduction", "Editorial", "Preface", "Foreword"])
def test_generic_titles_never_match_on_title_author_year(title):
    cand = [
        {
            "key": "G1",
            "data": {
                "itemType": "journalArticle",
                "title": title,
                "creators": [{"lastName": "Smith", "creatorType": "author"}],
                "date": "2018",
            },
        }
    ]
    d = decide(
        {
            "title": title,
            "creators": [{"lastName": "Smith", "creatorType": "author"}],
            "date": "2019",
        },
        cand,
    )
    assert d.status == "review"


# ── review round 2: more different-work matches ─────────────────────────────

SM = [{"firstName": "John", "lastName": "Smith", "creatorType": "author"}]


def _cand(title, creators=SM, date="2019", itemType="book", url=""):
    return [
        {
            "key": "X",
            "data": {
                "itemType": itemType,
                "title": title,
                "creators": creators,
                "date": date,
                "url": url,
            },
        }
    ]


@pytest.mark.parametrize(
    "a,b",
    [
        (
            "Law of Nations Volume I The Foundations of Modern International Order",
            "Law of Nations Volume II The Foundations of Modern International Order",
        ),
        (
            "Constitutional Theory Part I The Foundations of Public Law in Society",
            "Constitutional Theory Part II The Foundations of Public Law in Society",
        ),
        (
            "Theory of Justice Part One The Foundations of Modern Society",
            "Theory of Justice Part Two The Foundations of Modern Society",
        ),
        (
            "Law of Nations Vol A The Foundations of Modern International Order",
            "Law of Nations Vol B The Foundations of Modern International Order",
        ),
    ],
)
def test_mid_title_series_designators_do_not_match(a, b):
    assert (
        decide({"title": a, "creators": SM, "date": "2019"}, _cand(b)).status != "match"
    )


def test_spelling_variant_still_matches():
    d = decide(
        {
            "title": "Digital constitutionalism: a new systematic theorisation",
            "creators": SM,
            "date": "2019",
        },
        _cand("Digital constitutionalism: a new systematic theorization"),
    )
    assert d.status == "match"


def test_shared_homepage_url_never_matches():
    cand = _cand("Law Society Journal Annual Report", url="https://example.com/")
    d = decide(
        {
            "title": "Law Society Journal Editorial Board Notes",
            "url": "https://example.com/",
        },
        cand,
    )
    assert d.status != "match"


def test_same_surname_different_first_initial_is_not_a_match():
    d = decide(
        {
            "title": "A Specific Long Title About Platforms",
            "date": "2019",
            "creators": [
                {"firstName": "Karen", "lastName": "Smith", "creatorType": "author"}
            ],
        },
        _cand("A Specific Long Title About Platforms"),
    )
    assert d.status != "match"


def test_chapter_does_not_match_its_book():
    d = decide(
        {
            "title": "A Specific Long Title About Platforms",
            "creators": SM,
            "date": "2019",
            "itemType": "bookSection",
        },
        _cand("A Specific Long Title About Platforms", itemType="book"),
    )
    assert d.status != "match"


def test_book_review_does_not_match_the_reviewed_book():
    d = decide(
        {
            "title": "Book Review: A Specific Long Title About Platforms",
            "creators": SM,
            "date": "2019",
        },
        _cand("A Specific Long Title About Platforms"),
    )
    assert d.status != "match"


def test_conflicting_dois_are_two_works():
    cand = [
        {
            "key": "D",
            "data": {
                "itemType": "journalArticle",
                "title": "A Specific Long Title About Platforms",
                "creators": SM,
                "date": "2019",
                "DOI": "10.1234/b",
            },
        }
    ]
    d = decide(
        {
            "title": "A Specific Long Title About Platforms",
            "creators": SM,
            "date": "2019",
            "doi": "10.1234/a",
        },
        cand,
    )
    assert d.status != "match"


def test_prefix_negation_in_a_long_title_is_not_a_spelling_variant():
    d = decide(
        {
            "title": "Why Legal Content Moderation Should Be Left To Platforms Alone",
            "creators": SM,
            "date": "2019",
        },
        _cand("Why Illegal Content Moderation Should Be Left To Platforms Alone"),
    )
    assert d.status != "match"
