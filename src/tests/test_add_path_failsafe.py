"""resolve_and_create / create_item tool: the add path never touches an existing item."""

from __future__ import annotations

from unittest.mock import MagicMock, patch


import zotmcp.main as zm
from zotmcp.source_resolver import PaperInfo


def _paper(pdf="https://example.com/p.pdf"):
    return PaperInfo(
        title="What is platform governance?",
        authors=["Robert Gorwa"],
        year=2019,
        doi="10.1080/1369118X.2019.1573914",
        arxiv_id=None,
        abstract=None,
        item_type="journalArticle",
        pdf_url=pdf,
        pdf_source="unpaywall",
    )


async def _call(tool, **kw):
    return await tool.fn(**kw) if hasattr(tool, "fn") else await tool(**kw)


async def test_matched_existing_item_gets_no_attachment_and_no_modification():
    writer = MagicMock()
    writer.create_item.return_value = {
        "item_key": "WGR3855R",
        "created": False,
        "existing_key": "WGR3855R",
        "matched_by": "doi",
    }
    writer.read_item.return_value = {
        "key": "WGR3855R",
        "children": [
            {
                "key": "ATT1",
                "itemType": "attachment",
                "linkMode": "imported_file",
                "contentType": "application/pdf",
                "md5": "abc",
            }
        ],
    }

    async def fake_resolve(identifier, **kw):
        return _paper()

    with (
        patch("zotmcp.reference_resolver.resolve_paper", fake_resolve),
        patch.object(zm, "_get_writer", return_value=writer),
    ):
        out = await _call(
            zm.resolve_and_create, identifier="10.1080/1369118X.2019.1573914"
        )
    assert out["created"] is False and out["pdf_attachment"] == "skipped_existing_item"
    writer.add_stored_attachment_from_url.assert_not_called()
    writer.add_attachment_from_url.assert_not_called()
    writer.update_item.assert_not_called()
    writer.delete_item.assert_not_called()
    assert writer.create_item.call_args.kwargs["dedupe_by"] == "match"


async def test_matched_existing_item_without_pdf_attaches_additively_only():
    writer = MagicMock()
    writer.create_item.return_value = {
        "item_key": "WGR3855R",
        "created": False,
        "existing_key": "WGR3855R",
        "matched_by": "doi",
    }
    writer.read_item.return_value = {"key": "WGR3855R", "children": []}
    writer.add_stored_attachment_from_url.return_value = {
        "attachment_key": "ATTNEW",
        "fulltext": {"status": "indexed", "chars": 10},
    }

    async def fake_resolve(identifier, **kw):
        return _paper()

    with (
        patch("zotmcp.reference_resolver.resolve_paper", fake_resolve),
        patch.object(zm, "_get_writer", return_value=writer),
    ):
        out = await _call(
            zm.resolve_and_create, identifier="10.1080/1369118X.2019.1573914"
        )
    assert out["created"] is False and out["pdf_attachment"] == "stored"
    writer.add_stored_attachment_from_url.assert_called_once_with(
        "WGR3855R", "https://example.com/p.pdf", "Full Text PDF", index_fulltext=True
    )
    writer.update_item.assert_not_called()
    writer.add_tags.assert_not_called()
    writer.delete_item.assert_not_called()


async def test_create_item_tool_passes_structured_fields_and_dedupe_mode():
    writer = MagicMock()
    writer.create_item.return_value = {
        "item_key": "NEW",
        "created": True,
        "existing_key": None,
    }
    with patch.object(zm, "_get_writer", return_value=writer):
        await _call(
            zm.create_item,
            item_type="journalArticle",
            title="T",
            creators=[],
            year="2019",
            volume="22",
            pages="1-2",
            isbn="9780300173130",
            fields={"ISSN": "1"},
            dedupe=False,
        )
    kw = writer.create_item.call_args.kwargs
    assert kw["dedupe_by"] == "none"
    assert kw["metadata"]["fields"] == {
        "ISSN": "1",
        "volume": "22",
        "pages": "1-2",
        "ISBN": "9780300173130",
    }
