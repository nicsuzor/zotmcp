"""translation-server as a source, free-text citations, and the resolver's source order.

All HTTP is mocked with respx (recorded response shapes); no network.
"""

from __future__ import annotations

import httpx
import pytest
import respx

from zotmcp.reference_resolver import (
    CITATION_ONLY_TAG,
    NotConfirmed,
    ResolutionError,
    accept,
    classify,
    parse_citation,
    resolve_reference,
)
from zotmcp.translation import TranslationError, to_metadata, translate

TS = "http://translation-server:1969"
PP = "The Liability of Australian Online Intermediaries"
CITE = "Kylie Pappalardo and Nicolas Suzor, 'The Liability of Australian Online Intermediaries' (2018) 40(4) Sydney Law Review 469"

# Crossref's actual answer for the 2018 Sydney Law Review citation (recorded 2026-12-05):
# the same-titled 2020 Oxford Handbook chapter.
CROSSREF_WRONG_WORK = {
    "message": {
        "items": [
            {
                "title": [PP],
                "DOI": "10.1093/oxfordhb/9780198837138.013.12",
                "author": [
                    {"given": "Kylie", "family": "Pappalardo"},
                    {"given": "Nicolas", "family": "Suzor"},
                ],
                "container-title": ["Oxford Handbook of Online Intermediary Liability"],
                "issued": {"date-parts": [[2020, 5, 4]]},
            }
        ]
    }
}


# ── classification and parsing ──────────────────────────────────────────────


@pytest.mark.parametrize(
    "value,kind",
    [
        ("2203.11171v3", "arxiv"),
        ("10.1080/1369118X.2019.1573914", "doi"),
        ("https://doi.org/10.1177/2053951720943234", "doi"),
        ("978-0-8070-4301-1", "isbn"),
        ("0300173134", "isbn"),
        ("https://santaclaraprinciples.org/", "url"),
        (CITE, "citation"),
    ],
)
def test_classify(value, kind):
    assert classify(value) == kind


def test_parse_aglc():
    p = parse_citation(CITE)
    assert p["authors"] == ["Kylie Pappalardo", "Nicolas Suzor"]
    assert (
        p["title"],
        p["year"],
        p["volume"],
        p["issue"],
        p["container"],
        p["pages"],
    ) == (PP, "2018", "40", "4", "Sydney Law Review", "469")


def test_parse_bluebook():
    p = parse_citation(
        "Randal C. Picker, Private Digital Libraries and Orphan Works, 27 Berkeley Tech. L.J. 1259 (2012)"
    )
    assert (
        p["authors"] == ["Randal C. Picker"]
        and p["title"] == "Private Digital Libraries and Orphan Works"
    )
    assert (p["volume"], p["container"], p["pages"], p["year"]) == (
        "27",
        "Berkeley Tech. L.J.",
        "1259",
        "2012",
    )


def test_parse_harvard():
    p = parse_citation(
        "Gorwa, R. (2019). What is platform governance. Information Communication and Society, 22(6), 854-871."
    )
    assert p["year"] == "2019" and p["title"] == "What is platform governance"
    assert (p["volume"], p["issue"], p["pages"]) == ("22", "6", "854-871")


def test_unparseable_text_is_not_guessed():
    assert parse_citation("some words with no structure") == {}


# ── acceptance: the container check ─────────────────────────────────────────


def test_accept_rejects_same_title_other_container():
    cand = {
        "title": PP,
        "authors": ["Kylie Pappalardo", "Nicolas Suzor"],
        "year": 2020,
        "container": "Oxford Handbook of Online Intermediary Liability",
    }
    ok, why = accept(cand, parse_citation(CITE))
    assert not ok and "container" in why


def test_accept_takes_the_right_work():
    cand = {
        "title": PP,
        "authors": ["Kylie M. Pappalardo", "Nicolas P. Suzor"],
        "year": 2018,
        "container": "Sydney Law Review",
    }
    assert accept(cand, parse_citation(CITE))[0]


# ── translation-server ──────────────────────────────────────────────────────


@respx.mock
async def test_translate_skips_stray_note_and_returns_item():
    respx.post(f"{TS}/search").mock(
        return_value=httpx.Response(
            200,
            json=[
                {"itemType": "note", "note": ""},
                {"itemType": "book", "title": "Custodians", "creators": []},
            ],
        )
    )
    assert (await translate("9780300173130", "search"))["title"] == "Custodians"


@respx.mock
@pytest.mark.parametrize("status", [500, 501])
async def test_translate_failure_is_an_error_not_a_guess(status):
    respx.post(f"{TS}/search").mock(
        return_value=httpx.Response(
            status, text="No items returned from any translator"
        )
    )
    with pytest.raises(TranslationError, match=str(status)):
        await translate("9780807043011", "search")


@respx.mock
async def test_translate_web_keeps_requested_url_when_og_image_returned():
    respx.post(f"{TS}/web").mock(
        return_value=httpx.Response(
            200,
            json=[
                {
                    "itemType": "webpage",
                    "title": "Santa Clara Principles",
                    "url": "https://x.org/og.png",
                }
            ],
        )
    )
    assert (await translate("https://santaclaraprinciples.org/", "web"))[
        "url"
    ] == "https://santaclaraprinciples.org/"


@respx.mock
async def test_translate_unreachable_server_is_translation_error():
    respx.post(f"{TS}/search").mock(side_effect=httpx.ConnectError("no route"))
    with pytest.raises(TranslationError, match="unreachable"):
        await translate("10.1/x", "search")


def test_to_metadata_passes_structured_fields():
    t, m = to_metadata(
        {
            "itemType": "journalArticle",
            "title": "T",
            "creators": [{"lastName": "A"}],
            "date": "2019",
            "DOI": "10.1/x",
            "volume": "8",
            "issue": "4",
            "pages": "1-2",
            "publisher": "P",
            "accessDate": "now",
            "libraryCatalog": "Crossref",
            "tags": [],
            "ISSN": "1234-5678",
        }
    )
    assert t == "journalArticle" and m["doi"] == "10.1/x"
    assert m["fields"] == {
        "volume": "8",
        "issue": "4",
        "pages": "1-2",
        "publisher": "P",
        "ISSN": "1234-5678",
    }


# ── resolve_reference ───────────────────────────────────────────────────────


OL = "https://openlibrary.org/api/books"
CR = "https://api.crossref.org/works"


def _ol(title, author, isbn="9780807043011", subtitle=None, publisher="Beacon Press"):
    rec = {
        "title": title,
        "authors": [{"name": author}],
        "publishers": [{"name": publisher}],
        "publish_date": "1996",
        "identifiers": {"isbn_13": [isbn]},
    }
    if subtitle:
        rec["subtitle"] = subtitle
    return httpx.Response(200, json={f"ISBN:{isbn}": rec})


@respx.mock
async def test_isbn_known_only_to_open_library_creates_nothing_and_offers_the_candidate():
    """2026-12-05: Open Library answered 9780807043011 with an unrelated title (its own
    identifiers list claimed the ISBN). One crowd-sourced catalogue alone is not the work."""
    respx.post(f"{TS}/search").mock(
        return_value=httpx.Response(501, text="No items returned")
    )
    respx.get(OL).mock(return_value=_ol("Dependence", "Albert Memmi"))
    respx.get(CR).mock(
        return_value=httpx.Response(200, json={"message": {"items": []}})
    )
    with pytest.raises(NotConfirmed) as e:
        await resolve_reference("9780807043011")
    assert [c["source"] for c in e.value.candidates] == ["openlibrary"]
    assert e.value.candidates[0]["title"] == "Dependence"
    assert "nothing else confirms" in str(e.value)


@respx.mock
async def test_isbn_two_sources_that_agree_confirm_the_work():
    respx.post(f"{TS}/search").mock(return_value=httpx.Response(501, text="none"))
    respx.get(OL).mock(
        return_value=_ol(
            "Where Is Your Body?",
            "Mari J. Matsuda",
            subtitle="And Other Essays on Race, Gender, and the Law",
        )
    )
    respx.get(CR).mock(
        return_value=httpx.Response(
            200,
            json={
                "message": {
                    "items": [
                        {
                            "type": "book",
                            "title": ["Where Is Your Body?"],
                            "author": [{"given": "Mari J.", "family": "Matsuda"}],
                            "ISBN": ["978-0-8070-4301-1"],
                            "issued": {"date-parts": [[1996]]},
                            "publisher": "Beacon Press",
                        },
                        {  # a chapter carrying the book's ISBN is not the book
                            "type": "book-chapter",
                            "title": ["A chapter"],
                            "ISBN": ["978-0-8070-4301-1"],
                        },
                    ]
                }
            },
        )
    )
    ref = await resolve_reference("9780807043011")
    assert ref.verified is True and ref.item_type == "book"
    assert ref.metadata["title"].startswith("Where Is Your Body?")
    assert ref.metadata["fields"]["ISBN"] == "9780807043011"
    assert any("confirmed" in n and "agree" in n for n in ref.notes)


@respx.mock
async def test_isbn_translation_server_and_open_library_disagree_creates_nothing():
    respx.post(f"{TS}/search").mock(
        return_value=httpx.Response(
            200,
            json=[
                {
                    "itemType": "book",
                    "title": "Where Is Your Body?",
                    "creators": [
                        {
                            "firstName": "Mari",
                            "lastName": "Matsuda",
                            "creatorType": "author",
                        }
                    ],
                    "ISBN": "9780807043011",
                }
            ],
        )
    )
    respx.get(OL).mock(return_value=_ol("Dependence", "Albert Memmi"))
    respx.get(CR).mock(
        return_value=httpx.Response(200, json={"message": {"items": []}})
    )
    with pytest.raises(NotConfirmed) as e:
        await resolve_reference("9780807043011")
    assert "disagree" in str(e.value)
    assert {c["source"] for c in e.value.candidates} == {
        "translation-server",
        "openlibrary",
    }


@respx.mock
async def test_isbn_translation_server_alone_is_taken():
    respx.post(f"{TS}/search").mock(
        return_value=httpx.Response(
            200,
            json=[
                {
                    "itemType": "book",
                    "title": "Some Book",
                    "creators": [
                        {
                            "firstName": "A",
                            "lastName": "Writer",
                            "creatorType": "author",
                        }
                    ],
                    "publisher": "Yale University Press",
                }
            ],
        )
    )
    respx.get(OL).mock(return_value=httpx.Response(200, json={}))
    respx.get(CR).mock(return_value=httpx.Response(500, text="down"))
    ref = await resolve_reference("9780300173130")
    assert ref.sources == ["translation-server"] and ref.verified is True
    assert ref.metadata["fields"]["ISBN"] == "9780300173130"


@respx.mock
async def test_isbn_expected_title_and_author_select_the_matching_record():
    respx.post(f"{TS}/search").mock(return_value=httpx.Response(501, text="none"))
    respx.get(OL).mock(return_value=_ol("Where Is Your Body?", "Mari J. Matsuda"))
    respx.get(CR).mock(
        return_value=httpx.Response(200, json={"message": {"items": []}})
    )
    ref = await resolve_reference(
        "9780807043011", expect_title="Where is your body", expect_author="Matsuda"
    )
    assert ref.sources == ["openlibrary"] and ref.verified is True


@respx.mock
async def test_isbn_expected_title_that_no_source_matches_creates_nothing():
    respx.post(f"{TS}/search").mock(return_value=httpx.Response(501, text="none"))
    respx.get(OL).mock(return_value=_ol("Dependence", "Albert Memmi"))
    respx.get(CR).mock(
        return_value=httpx.Response(200, json={"message": {"items": []}})
    )
    with pytest.raises(NotConfirmed) as e:
        await resolve_reference(
            "9780807043011", expect_title="Where is your body", expect_author="Matsuda"
        )
    assert "caller named" in str(e.value)


@respx.mock
async def test_isbn_with_no_source_raises_with_each_sources_reason():
    respx.post(f"{TS}/search").mock(return_value=httpx.Response(501, text="none"))
    respx.get("https://openlibrary.org/api/books").mock(
        return_value=httpx.Response(200, json={})
    )
    respx.get(CR).mock(
        return_value=httpx.Response(200, json={"message": {"items": []}})
    )
    with pytest.raises(ResolutionError) as e:
        await resolve_reference("9780807043011")
    assert not isinstance(e.value, NotConfirmed)
    assert len(e.value.notes) == 3


@respx.mock
async def test_url_uses_translation_server():
    respx.post(f"{TS}/web").mock(
        return_value=httpx.Response(
            200,
            json=[
                {
                    "itemType": "webpage",
                    "title": "Santa Clara Principles",
                    "url": "https://santaclaraprinciples.org/",
                }
            ],
        )
    )
    ref = await resolve_reference("https://santaclaraprinciples.org/")
    assert ref.item_type == "webpage" and ref.sources == ["translation-server"]


@respx.mock
async def test_url_failure_raises_not_invents():
    respx.post(f"{TS}/web").mock(return_value=httpx.Response(500, text="Cloudflare"))
    with pytest.raises(ResolutionError, match="could not read"):
        await resolve_reference(
            "https://www.austlii.edu.au/au/journals/MULR/2017/26.html"
        )


@respx.mock
async def test_citation_rejects_crossref_wrong_work_and_falls_back_to_citation_record():
    """The 2018 Sydney Law Review article is in no source; the 2020 handbook chapter must not be taken for it."""
    respx.get("https://api.crossref.org/works").mock(
        return_value=httpx.Response(200, json=CROSSREF_WRONG_WORK)
    )
    respx.get("https://api.openalex.org/works").mock(
        return_value=httpx.Response(200, json={"results": []})
    )
    respx.get("https://api.semanticscholar.org/graph/v1/paper/search").mock(
        return_value=httpx.Response(429, json={"message": "Too Many Requests"})
    )
    ref = await resolve_reference(CITE)
    assert (
        ref.verified is False
        and ref.tags == [CITATION_ONLY_TAG]
        and ref.sources == ["citation"]
    )
    m = ref.metadata
    assert (
        m["title"] == PP
        and m["date"] == "2018"
        and m["publicationTitle"] == "Sydney Law Review"
    )
    assert (
        m["fields"] == {"volume": "40", "issue": "4", "pages": "469"} and "doi" not in m
    )
    assert [c["lastName"] for c in m["creators"]] == ["Pappalardo", "Suzor"]
    assert any("container" in n for n in ref.notes) and any(
        "semantic_scholar failed" in n for n in ref.notes
    )


@respx.mock
async def test_citation_confirmed_by_openalex_without_doi_is_verified():
    respx.get("https://api.crossref.org/works").mock(
        return_value=httpx.Response(200, json={"message": {"items": []}})
    )
    respx.get("https://api.openalex.org/works").mock(
        return_value=httpx.Response(
            200,
            json={
                "results": [
                    {
                        "title": PP,
                        "doi": None,
                        "publication_year": 2018,
                        "authorships": [
                            {"author": {"display_name": "Kylie Pappalardo"}},
                            {"author": {"display_name": "Nicolas Suzor"}},
                        ],
                        "primary_location": {
                            "source": {"display_name": "Sydney Law Review"}
                        },
                    }
                ]
            },
        )
    )
    ref = await resolve_reference(CITE)
    assert ref.verified and ref.sources == ["citation->openalex"] and ref.tags == []


async def test_unparseable_citation_raises():
    with pytest.raises(ResolutionError, match="Could not parse"):
        await resolve_reference("not a citation at all")


def test_accept_rejects_candidate_without_container_when_citation_names_one():
    cand = {
        "title": PP,
        "authors": ["Kylie Pappalardo", "Nicolas Suzor"],
        "year": 2018,
        "container": "",
    }
    ok, why = accept(cand, parse_citation(CITE))
    assert not ok and "container" in why


@respx.mock
async def test_translate_http_300_is_an_error():
    respx.post(f"{TS}/search").mock(
        return_value=httpx.Response(300, json={"items": {}})
    )
    with pytest.raises(TranslationError, match="300"):
        await translate("x", "search")
