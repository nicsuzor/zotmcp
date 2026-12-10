"""Tests for resolve_and_create PDF failure reporting, OA location fallback,
Crossref field mapping, tool description, and full-record get_item_live read-back.
"""

from __future__ import annotations

import inspect
import os
from unittest.mock import MagicMock, patch

import httpx
import pytest
import respx

import zotmcp.main as zm
from zotmcp.reference_resolver import Reference, resolve_reference
from zotmcp.source_resolver import resolve_paper
from zotmcp.zotero_write import ZoteroWriteError, ZoteroWriter

TS = "http://translation-server:1969"

PDF_BYTES = b"%PDF-1.4\n1 0 obj<<>>endobj\ntrailer<<>>\n%%EOF\n"

CROSSREF_POI3 = {
    "message": {
        "DOI": "10.1002/poi3.417",
        "type": "journal-article",
        "title": ["AI governance &amp;amp; platform rules"],
        "author": [
            {
                "given": "Jane",
                "family": "Doe",
                "ORCID": "https://orcid.org/0000-0001-2345-6789",
            }
        ],
        "published-print": {"date-parts": [[2025, 3]]},
        "published-online": {"date-parts": [[2024, 9, 4]]},
        "publisher": "Wiley",
        "abstract": "<jats:p>An <jats:italic>important</jats:italic> study on &amp; governance.</jats:p>",
        "ISSN": ["1944-2866"],
        "container-title": ["Policy &amp;amp; Internet"],
        "short-container-title": ["Policy &amp;amp; Internet"],
        "language": "en",
        "volume": "17",
        "issue": "1",
        "page": "e417",
        "URL": "https://doi.org/10.1002/poi3.417",
        "license": [
            {
                "URL": "https://creativecommons.org/licenses/by-nc-nd/4.0/",
                "content-version": "vor",
            }
        ],
        "funder": [
            {
                "name": "Australian Research Council",
                "award": ["DP210100001"],
            }
        ],
    }
}


def _make_writer_mock() -> tuple[ZoteroWriter, MagicMock]:
    z = MagicMock()
    writer = ZoteroWriter.__new__(ZoteroWriter)
    writer._zot = z
    return writer, z


async def test_crossref_field_mapping_and_html_unescape():
    """Crossref metadata fields are extracted, JATS XML stripped, HTML unescaped,
    and online-first date / ORCID / funder placed in Extra."""
    with respx.mock:
        respx.get("https://api.crossref.org/works/10.1002/poi3.417").mock(
            return_value=httpx.Response(200, json=CROSSREF_POI3)
        )
        respx.get(url__startswith="https://api.unpaywall.org/v2/10.1002/poi3.417").mock(
            return_value=httpx.Response(404)
        )
        respx.get(url__startswith="https://api.openalex.org/works/").mock(
            return_value=httpx.Response(404)
        )
        respx.get(
            url__startswith="https://api.semanticscholar.org/graph/v1/paper/DOI:10.1002/poi3.417"
        ).mock(return_value=httpx.Response(404))

        paper = await resolve_paper("10.1002/poi3.417", email="test@example.org")

    assert paper.title == "AI governance & platform rules"
    assert paper.date == "2025-03"
    assert paper.year == 2025
    assert paper.publisher == "Wiley"
    assert paper.abstract == "An important study on & governance."
    assert paper.issn == "1944-2866"
    assert paper.publication_title == "Policy & Internet"
    assert paper.journal_abbreviation == "Policy & Internet"
    assert paper.language == "en"
    assert "CC BY-NC-ND 4.0" in (paper.rights or "")
    assert "vor" in (paper.rights or "")
    assert paper.library_catalog == "Crossref"
    assert paper.access_date is not None
    assert "Original Date: 2024-09-04" in paper.extra
    assert "ORCID: Jane Doe https://orcid.org/0000-0001-2345-6789" in paper.extra
    assert "Funder: Australian Research Council (DP210100001)" in paper.extra


async def test_translation_server_merge_preserves_crossref_fields():
    """Merging translation-server metadata must not drop Crossref fields or Extra."""
    with respx.mock:
        respx.get("https://api.crossref.org/works/10.1002/poi3.417").mock(
            return_value=httpx.Response(200, json=CROSSREF_POI3)
        )
        respx.get(url__startswith="https://api.unpaywall.org/v2/10.1002/poi3.417").mock(
            return_value=httpx.Response(404)
        )
        respx.get(url__startswith="https://api.openalex.org/works/").mock(
            return_value=httpx.Response(404)
        )
        respx.get(
            url__startswith="https://api.semanticscholar.org/graph/v1/paper/DOI:10.1002/poi3.417"
        ).mock(return_value=httpx.Response(404))
        respx.post(f"{TS}/search").mock(
            return_value=httpx.Response(
                200,
                json=[
                    {
                        "itemType": "journalArticle",
                        "title": "AI governance & platform rules",
                        "date": "03/2025",
                        "volume": "17",
                        "issue": "1",
                        "pages": "e417",
                    }
                ],
            )
        )

        ref = await resolve_reference("10.1002/poi3.417")

    fields = ref.metadata.get("fields", {})
    assert fields.get("publisher") == "Wiley"
    assert fields.get("ISSN") == "1944-2866"
    assert fields.get("journalAbbreviation") == "Policy & Internet"
    assert fields.get("language") == "en"
    assert fields.get("libraryCatalog") == "Crossref"
    assert fields.get("volume") == "17"
    assert "Original Date: 2024-09-04" in ref.metadata.get("extra", "")
    assert ref.metadata.get("abstractNote") == "An important study on & governance."


async def test_oa_locations_collected_from_unpaywall_openalex_and_s2():
    """All OA PDF locations from Unpaywall, OpenAlex, and S2 are collected in order."""
    with respx.mock:
        respx.get("https://api.crossref.org/works/10.1002/poi3.417").mock(
            return_value=httpx.Response(200, json=CROSSREF_POI3)
        )
        respx.get(url__startswith="https://api.unpaywall.org/v2/10.1002/poi3.417").mock(
            return_value=httpx.Response(
                200,
                json={
                    "is_oa": True,
                    "best_oa_location": {
                        "url_for_pdf": "https://onlinelibrary.wiley.com/doi/pdfdirect/10.1002/poi3.417",
                        "host_type": "publisher",
                    },
                    "oa_locations": [
                        {
                            "url_for_pdf": "https://onlinelibrary.wiley.com/doi/pdfdirect/10.1002/poi3.417",
                            "host_type": "publisher",
                        },
                        {
                            "url_for_pdf": "https://repo.example.edu/bitstream/poi3.417.pdf",
                            "host_type": "repository",
                        },
                    ],
                },
            )
        )
        respx.get(url__startswith="https://api.openalex.org/works/").mock(
            return_value=httpx.Response(
                200,
                json={
                    "best_oa_location": {
                        "pdf_url": "https://eprints.example.org/417.pdf"
                    },
                    "locations": [
                        {
                            "is_oa": True,
                            "pdf_url": "https://eprints.example.org/417.pdf",
                            "source": {"type": "repository"},
                        },
                        {
                            "is_oa": True,
                            "pdf_url": "https://zenodo.org/records/123/files/paper.pdf",
                            "source": {"type": "repository"},
                        },
                    ],
                    "open_access": {
                        "is_oa": True,
                        "any_repository_has_fulltext": True,
                        "oa_url": "https://eprints.example.org/417.pdf",
                    },
                },
            )
        )
        respx.get(
            url__startswith="https://api.semanticscholar.org/graph/v1/paper/DOI:10.1002/poi3.417"
        ).mock(
            return_value=httpx.Response(
                200,
                json={"openAccessPdf": {"url": "https://s2.example.org/paper.pdf"}},
            )
        )

        paper = await resolve_paper("10.1002/poi3.417", email="test@example.org")

    urls = [loc["url"] for loc in paper.pdf_locations]
    assert urls == [
        "https://onlinelibrary.wiley.com/doi/pdfdirect/10.1002/poi3.417",
        "https://repo.example.edu/bitstream/poi3.417.pdf",
        "https://eprints.example.org/417.pdf",
        "https://zenodo.org/records/123/files/paper.pdf",
        "https://s2.example.org/paper.pdf",
    ]


async def test_resolve_and_create_tries_fallback_locations_until_one_succeeds():
    """When the first OA URL returns 403, resolve_and_create tries the next
    location and records each attempt's outcome."""
    writer = MagicMock()
    writer.create_item.return_value = {
        "item_key": "NEW1",
        "created": True,
        "existing_key": None,
    }

    def store_side_effect(item_key, url, title, index_fulltext=False):
        if "wiley.com" in url:
            raise RuntimeError(
                "Failed to download PDF: HTTP 403 (cf-mitigated: challenge)"
            )
        return {
            "attachment_key": "ATT2",
            "fulltext": {"status": "indexed", "chars": 100},
        }

    writer.add_stored_attachment_from_url.side_effect = store_side_effect
    ref = Reference(
        "journalArticle",
        {"title": "T", "creators": []},
        pdf_url="https://onlinelibrary.wiley.com/doi/pdfdirect/10.1002/poi3.417",
        pdf_source="unpaywall",
        pdf_locations=[
            {
                "url": "https://onlinelibrary.wiley.com/doi/pdfdirect/10.1002/poi3.417",
                "source": "unpaywall",
            },
            {
                "url": "https://eprints.example.org/417.pdf",
                "source": "openalex",
            },
        ],
    )

    async def fake(identifier, **kw):
        return ref

    with (
        patch("zotmcp.reference_resolver.resolve_reference", fake),
        patch.object(zm, "_get_writer", return_value=writer),
    ):
        out = await zm.resolve_and_create.fn(identifier="10.1002/poi3.417")

    assert out["status"] == "ok"
    assert out["pdf_attachment"] == "stored"
    assert out["pdf_attachment_error"] is None
    assert out["pdf_url"] == "https://eprints.example.org/417.pdf"
    assert out["pdf_source"] == "openalex"
    assert len(out["pdf_attempts"]) == 2
    assert out["pdf_attempts"][0]["status"] == "failed"
    assert "403" in out["pdf_attempts"][0]["error"]
    assert out["pdf_attempts"][1]["status"] == "stored"


async def test_resolve_and_create_pdf_failure_sets_partial_and_warns_in_notes():
    """When all OA PDF downloads fail, the item is still created, status is partial,
    and notes carry an explicit warning with cause, no-fulltext notice, and locations."""
    writer = MagicMock()
    writer.create_item.return_value = {
        "item_key": "AQC9NSRB",
        "created": True,
        "existing_key": None,
    }
    writer.add_stored_attachment_from_url.side_effect = RuntimeError(
        "Failed to download PDF: HTTP 403 (cf-mitigated: challenge)"
    )
    ref = Reference(
        "journalArticle",
        {"title": "T", "creators": []},
        pdf_url="https://onlinelibrary.wiley.com/doi/pdfdirect/10.1002/poi3.417",
        pdf_source="unpaywall",
        pdf_locations=[
            {
                "url": "https://onlinelibrary.wiley.com/doi/pdfdirect/10.1002/poi3.417",
                "source": "unpaywall",
            },
            {
                "url": "https://eprints.example.org/417.pdf",
                "source": "openalex",
            },
        ],
    )

    async def fake(identifier, **kw):
        return ref

    with (
        patch("zotmcp.reference_resolver.resolve_reference", fake),
        patch.object(zm, "_get_writer", return_value=writer),
    ):
        out = await zm.resolve_and_create.fn(identifier="10.1002/poi3.417")

    assert out["created"] is True
    assert out["item_key"] == "AQC9NSRB"
    assert out["status"] == "partial"
    assert out["pdf_attachment"] == "linked"
    assert out["metadata_verified"] is True
    assert len(out["pdf_attempts"]) == 2
    assert all(a["status"] == "failed" for a in out["pdf_attempts"])
    warning = "\n".join(out["notes"])
    assert "403" in warning
    assert "not be full-text indexed" in warning
    assert "https://onlinelibrary.wiley.com/doi/pdfdirect/10.1002/poi3.417" in warning
    assert "https://eprints.example.org/417.pdf" in warning
    assert "upload_attachment" in warning


async def test_get_item_live_full_returns_all_fields():
    """get_item_live(..., full=True) returns abstractNote, ISSN, language, rights,
    journalAbbreviation, accessDate, libraryCatalog, and full extra."""
    writer, z = _make_writer_mock()
    z.item.return_value = {
        "key": "AQC9NSRB",
        "version": 3,
        "data": {
            "key": "AQC9NSRB",
            "version": 3,
            "itemType": "journalArticle",
            "title": "Test Article",
            "abstractNote": "Full abstract text.",
            "ISSN": "1944-2866",
            "journalAbbreviation": "Policy & Internet",
            "language": "en",
            "rights": "CC BY-NC-ND 4.0 (vor)",
            "accessDate": "2026-12-08T04:47:58Z",
            "libraryCatalog": "Crossref",
            "extra": "Original Date: 2024-09-04\npublisher: Wiley",
            "tags": [{"tag": "incoming/test"}],
        },
    }
    z.children.return_value = []

    with patch.object(zm, "_get_writer", return_value=writer):
        summary = await zm.get_item_live.fn(item_key="AQC9NSRB")
        full = await zm.get_item_live.fn(item_key="AQC9NSRB", full=True)

    assert "abstractNote" not in summary
    assert full["abstractNote"] == "Full abstract text."
    assert full["ISSN"] == "1944-2866"
    assert full["journalAbbreviation"] == "Policy & Internet"
    assert full["language"] == "en"
    assert full["rights"] == "CC BY-NC-ND 4.0 (vor)"
    assert full["accessDate"] == "2026-12-08T04:47:58Z"
    assert full["libraryCatalog"] == "Crossref"
    assert "Original Date: 2024-09-04" in full["extra"]


def test_resolve_and_create_description_states_date_rule_and_verified_scope():
    """Tool description documents published-print date rule, Original Date in Extra,
    and that verified covers metadata only."""
    doc = zm.resolve_and_create.fn.__doc__ or ""
    assert "published-print" in doc
    assert "Original Date" in doc
    assert "verified" in doc and "metadata" in doc.lower()


def test_tool_descriptions_use_ingested_default_without_project_tag():
    """Tool descriptions use generic 'ingested' wording rather than a project-specific batch tag."""
    resolve_doc = zm.resolve_and_create.fn.__doc__ or ""
    create_doc = zm.create_item.fn.__doc__ or ""
    assert "ingested" in resolve_doc
    assert "ingested" in create_doc
    assert "incoming/" not in resolve_doc
    assert "incoming/" not in create_doc


async def test_resolve_and_create_defaults_incoming_tag_to_ingested():
    """resolve_and_create defaults incoming_tag to 'ingested' and writes it onto the created item."""
    sig = inspect.signature(zm.resolve_and_create.fn)
    assert sig.parameters["incoming_tag"].default == "ingested"

    writer, z = _make_writer_mock()
    z.items.return_value = []
    z.item_template.return_value = {
        "itemType": "journalArticle",
        "title": "",
        "creators": [],
        "date": "",
        "DOI": "",
        "url": "",
        "extra": "",
        "tags": [],
        "citationKey": "",
    }
    z.create_items.return_value = {"success": {"0": "ITEM1"}}
    z.item.return_value = {
        "key": "ITEM1",
        "version": 1,
        "data": {
            "key": "ITEM1",
            "version": 1,
            "title": "Test Article",
            "tags": [{"tag": "ingested"}],
        },
    }

    ref = Reference(
        "journalArticle",
        {
            "title": "Test Article",
            "creators": [
                {"firstName": "Jane", "lastName": "Doe", "creatorType": "author"}
            ],
            "date": "2025",
        },
    )

    async def fake(identifier, **kw):
        return ref

    with (
        patch("zotmcp.reference_resolver.resolve_reference", fake),
        patch.object(zm, "_get_writer", return_value=writer),
    ):
        out = await zm.resolve_and_create.fn(
            identifier="10.1002/poi3.417",
            store_pdf=False,
        )

    assert out["created"] is True
    sent_payload = z.create_items.call_args[0][0][0]
    assert {"tag": "ingested"} in sent_payload["tags"]


async def test_resolve_and_create_honors_explicit_incoming_tag_override():
    """resolve_and_create passes an explicit incoming_tag override through to the created item."""
    writer, z = _make_writer_mock()
    z.items.return_value = []
    z.item_template.return_value = {
        "itemType": "journalArticle",
        "title": "",
        "creators": [],
        "date": "",
        "DOI": "",
        "url": "",
        "extra": "",
        "tags": [],
        "citationKey": "",
    }
    z.create_items.return_value = {"success": {"0": "ITEM2"}}
    z.item.return_value = {
        "key": "ITEM2",
        "version": 1,
        "data": {
            "key": "ITEM2",
            "version": 1,
            "title": "Test Article",
            "tags": [{"tag": "custom-batch"}],
        },
    }

    ref = Reference(
        "journalArticle",
        {
            "title": "Test Article",
            "creators": [
                {"firstName": "Jane", "lastName": "Doe", "creatorType": "author"}
            ],
            "date": "2025",
        },
    )

    async def fake(identifier, **kw):
        return ref

    with (
        patch("zotmcp.reference_resolver.resolve_reference", fake),
        patch.object(zm, "_get_writer", return_value=writer),
    ):
        out = await zm.resolve_and_create.fn(
            identifier="10.1002/poi3.417",
            incoming_tag="custom-batch",
            store_pdf=False,
        )

    assert out["created"] is True
    sent_payload = z.create_items.call_args[0][0][0]
    assert sent_payload["tags"] == [{"tag": "custom-batch"}]


def test_download_pdf_surfaces_403_challenge_and_non_pdf_content_type():
    """_download_pdf surfaces HTTP 403 cf-mitigated headers and HTML content-type."""
    writer, _ = _make_writer_mock()
    with respx.mock:
        respx.get("https://publisher.example/403.pdf").mock(
            return_value=httpx.Response(
                403, headers={"cf-mitigated": "challenge"}, text="Just a moment..."
            )
        )
        respx.get("https://publisher.example/landing.pdf").mock(
            return_value=httpx.Response(
                200,
                headers={"content-type": "text/html; charset=utf-8"},
                text="<html/>",
            )
        )
        with pytest.raises(ZoteroWriteError) as exc_403:
            writer._download_pdf("https://publisher.example/403.pdf", timeout=5.0)
        assert "403" in str(exc_403.value)
        assert "cf-mitigated: challenge" in str(exc_403.value)

        with pytest.raises(ZoteroWriteError) as exc_html:
            writer._download_pdf("https://publisher.example/landing.pdf", timeout=5.0)
        assert "missing %PDF header" in str(exc_html.value)
        assert "text/html" in str(exc_html.value)


def test_create_item_routes_non_template_crossref_fields_to_extra():
    """create_item places Crossref fields absent from journalArticle template into Extra."""
    writer, z = _make_writer_mock()
    z.item_template.return_value = {
        "itemType": "journalArticle",
        "title": "",
        "creators": [],
        "date": "",
        "DOI": "",
        "url": "",
        "abstractNote": "",
        "publicationTitle": "",
        "ISSN": "",
        "journalAbbreviation": "",
        "language": "",
        "rights": "",
        "accessDate": "",
        "libraryCatalog": "",
        "extra": "",
        "tags": [],
        "citationKey": "",
    }
    z.create_items.return_value = {"success": {"0": "ITEM1"}}
    z.item.return_value = {
        "key": "ITEM1",
        "version": 1,
        "data": {"key": "ITEM1", "version": 1, "title": "T", "tags": []},
    }

    out = writer.create_item(
        "journalArticle",
        {
            "title": "T",
            "creators": [
                {"firstName": "Jane", "lastName": "Doe", "creatorType": "author"}
            ],
            "date": "2025-03",
            "extra": "Original Date: 2024-09-04",
            "fields": {
                "publisher": "Wiley",
                "ISSN": "1944-2866",
                "journalAbbreviation": "Policy & Internet",
                "language": "en",
                "rights": "CC BY-NC-ND 4.0 (vor)",
                "libraryCatalog": "Crossref",
            },
        },
        dedupe_by="none",
    )

    assert "publisher" in out["fields_in_extra"]
    sent_payload = z.create_items.call_args[0][0][0]
    assert "publisher: Wiley" in sent_payload["extra"]
    assert "Original Date: 2024-09-04" in sent_payload["extra"]
    assert sent_payload["ISSN"] == "1944-2866"
    assert sent_payload["journalAbbreviation"] == "Policy & Internet"
    assert sent_payload["libraryCatalog"] == "Crossref"


@pytest.mark.slow
async def test_live_resolve_paper_poi3_and_acm():
    """Live API test: Crossref + Unpaywall + OpenAlex for 10.1002/poi3.417 and 10.1145/3630106.3658960."""
    p1 = await resolve_paper("10.1002/poi3.417")
    assert p1.publisher == "Wiley"
    assert p1.journal_abbreviation == "Policy & Internet"
    assert p1.issn == "1944-2866"
    assert len(p1.pdf_locations) >= 1

    p2 = await resolve_paper("10.1145/3630106.3658960")
    assert p2.title
    assert p2.library_catalog == "Crossref"


@pytest.mark.skipif(
    not os.environ.get("ZOTERO_API_KEY") or not os.environ.get("ZOTERO_LIBRARY_ID"),
    reason="ZOTERO_API_KEY and ZOTERO_LIBRARY_ID required for live Zotero write test",
)
async def test_live_resolve_and_create_and_full_readback():
    """Live Zotero test: create item from DOI, verify full read-back, then delete."""
    writer = ZoteroWriter()
    out = await zm.resolve_and_create.fn(
        identifier="10.1145/3630106.3658960",
        incoming_tag="test/resolve-and-create-live",
        store_pdf=False,
    )
    key = out["item_key"]
    try:
        full = await zm.get_item_live.fn(item_key=key, full=True)
        assert full["key"] == key
        assert "libraryCatalog" in full
    finally:
        if out.get("created") and key:
            item = writer._zot.item(key)
            writer._zot.delete_item(item)
