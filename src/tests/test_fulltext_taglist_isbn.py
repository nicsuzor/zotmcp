"""g1 (full text for a PDF zotmcp stores), g2 (list items by tag / Zotero search),
g3 (ISBN: found in Extra, and the add path never creates from an unconfirmed work).

pyzotero is mocked; no network.
"""

from __future__ import annotations

from unittest.mock import MagicMock, patch

import httpx
import pytest
import respx
from pyzotero import zotero_errors as ze

import zotmcp.main as zm
from tests.test_zotero_write import _make_writer
from tests.test_zotero_write_failsafe import _stage_upload
from zotmcp.matching import decide, item_isbns
from zotmcp.reference_resolver import NotConfirmed, Reference
from zotmcp.zotero_write import extract_pdf_text


def make_pdf(pages: list[str]) -> bytes:
    """A small valid PDF with one line of text per page."""
    objs: list[bytes] = []
    n = len(pages)
    kids = " ".join(f"{3 + i} 0 R" for i in range(n))
    objs.append(b"<< /Type /Catalog /Pages 2 0 R >>")
    objs.append(f"<< /Type /Pages /Kids [{kids}] /Count {n} >>".encode())
    font_id = 3 + 2 * n
    for i, text in enumerate(pages):
        objs.append(
            f"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Contents {3 + n + i} 0 R"
            f" /Resources << /Font << /F1 {font_id} 0 R >> >> >>".encode()
        )
    for i, text in enumerate(pages):
        stream = f"BT /F1 12 Tf 20 100 Td ({text}) Tj ET".encode()
        objs.append(
            b"<< /Length %d >>\nstream\n" % len(stream) + stream + b"\nendstream"
        )
    objs.append(b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>")
    out = b"%PDF-1.4\n"
    offsets = []
    for i, o in enumerate(objs, 1):
        offsets.append(len(out))
        out += b"%d 0 obj\n" % i + o + b"\nendobj\n"
    xref = len(out)
    out += b"xref\n0 %d\n0000000000 65535 f \n" % (len(objs) + 1)
    for off in offsets:
        out += b"%010d 00000 n \n" % off
    out += b"trailer\n<< /Size %d /Root 1 0 R >>\nstartxref\n%d\n%%%%EOF\n" % (
        len(objs) + 1,
        xref,
    )
    return out


PDF = make_pdf(["Hunting for the zotmcpxylophone phrase", "second page text"])


def test_extract_pdf_text_reads_every_page():
    text, indexed, total = extract_pdf_text(PDF)
    assert "zotmcpxylophone" in text and "second page text" in text
    assert (indexed, total) == (2, 2)


def test_extract_pdf_text_stops_at_the_cap_and_says_so():
    text, indexed, total = extract_pdf_text(PDF, max_chars=10)
    assert len(text) == 10 and indexed == 1 and total == 2


# ── g1: full text ───────────────────────────────────────────────────────────


def _upload(writer, z, **kw):
    z.children.return_value = []
    _stage_upload(z, success=[{"key": "NEWATTACH"}])
    with respx.mock:
        respx.get("https://example.com/p.pdf").mock(
            return_value=httpx.Response(200, content=PDF)
        )
        return writer.add_stored_attachment_from_url(
            "PARENT", "https://example.com/p.pdf", **kw
        )


def test_fulltext_written_for_the_attachment_just_stored():
    writer, z = _make_writer()
    z.fulltext_item.side_effect = ze.ResourceNotFoundError("404")
    r = _upload(writer, z, index_fulltext=True)
    key, payload = z.set_fulltext.call_args[0]
    assert key == "NEWATTACH"  # the attachment, not the parent
    assert "zotmcpxylophone" in payload["content"]
    assert payload["indexedPages"] == 2 and payload["totalPages"] == 2
    assert r["fulltext"]["status"] == "indexed"


def test_fulltext_is_off_unless_asked_for():
    writer, z = _make_writer()
    r = _upload(writer, z)
    z.set_fulltext.assert_not_called()
    z.fulltext_item.assert_not_called()
    assert "fulltext" not in r


def test_existing_fulltext_is_never_overwritten():
    writer, z = _make_writer()
    z.fulltext_item.return_value = {"content": "already indexed", "indexedPages": 1}
    r = _upload(writer, z, index_fulltext=True)
    z.set_fulltext.assert_not_called()
    assert r["fulltext"]["status"] == "kept_existing"


def test_fulltext_failure_is_reported_and_does_not_undo_the_attachment():
    writer, z = _make_writer()
    z.fulltext_item.side_effect = ze.ResourceNotFoundError("404")
    z.set_fulltext.side_effect = ze.UserNotAuthorisedError("403 forbidden")
    r = _upload(writer, z, index_fulltext=True)
    assert r["attachment_key"] == "NEWATTACH" and r["stored"] is True
    assert r["fulltext"]["status"] == "error" and "403" in r["fulltext"]["error"]
    z.delete_item.assert_not_called()


def test_pdf_with_no_text_is_reported_empty_not_indexed():
    writer, z = _make_writer()
    with patch("zotmcp.zotero_write.extract_pdf_text", return_value=("  ", 1, 1)):
        r = _upload(writer, z, index_fulltext=True)
    z.set_fulltext.assert_not_called()
    assert r["fulltext"]["status"] == "empty"


def test_existing_attachment_is_not_reindexed():
    writer, z = _make_writer()
    z.children.return_value = [
        {
            "key": "OLDATT",
            "data": {
                "itemType": "attachment",
                "linkMode": "imported_file",
                "title": "Full Text PDF",
                "md5": "abc",
            },
        }
    ]
    r = writer.add_stored_attachment_from_url(
        "PARENT", "https://example.com/p.pdf", index_fulltext=True
    )
    assert r["created"] is False
    z.set_fulltext.assert_not_called()


async def test_resolve_and_create_indexes_only_a_pdf_stored_for_a_new_item():
    writer = MagicMock()
    writer.create_item.return_value = {
        "item_key": "NEW",
        "created": True,
        "existing_key": None,
    }
    writer.add_stored_attachment_from_url.return_value = {
        "attachment_key": "ATT",
        "fulltext": {"status": "indexed", "chars": 5},
    }
    ref = Reference(
        "journalArticle",
        {"title": "T", "creators": []},
        pdf_url="https://example.com/p.pdf",
    )

    async def fake(identifier, **kw):
        return ref

    with (
        patch("zotmcp.reference_resolver.resolve_reference", fake),
        patch.object(zm, "_get_writer", return_value=writer),
    ):
        out = await zm.resolve_and_create.fn(identifier="10.1/x")
    assert (
        writer.add_stored_attachment_from_url.call_args.kwargs["index_fulltext"] is True
    )
    assert out["fulltext"]["status"] == "indexed" and out["pdf_attachment"] == "stored"

    # an item already in the library with a stored PDF gets no attachment or full text
    writer.reset_mock()
    writer.create_item.return_value = {
        "item_key": "OLD",
        "created": False,
        "existing_key": "OLD",
    }
    writer.read_item.return_value = {
        "key": "OLD",
        "children": [
            {
                "key": "ATTOLD",
                "itemType": "attachment",
                "linkMode": "imported_file",
                "contentType": "application/pdf",
                "md5": "abc",
            }
        ],
    }
    with (
        patch("zotmcp.reference_resolver.resolve_reference", fake),
        patch.object(zm, "_get_writer", return_value=writer),
    ):
        out = await zm.resolve_and_create.fn(identifier="10.1/x")
    writer.add_stored_attachment_from_url.assert_not_called()
    assert out["fulltext"] is None


async def test_resolve_and_create_indexes_fulltext_when_upload_is_unchanged():
    """When Zotero's upload auth returns {"exists": 1}, pyzotero puts the newly
    created attachment into `unchanged` rather than `success`. Fulltext must still
    be written so resolve_and_create does not return fulltext=None."""
    writer, z = _make_writer()
    z.items.return_value = []
    z.item_template.side_effect = lambda item_type, **kw: (
        {"itemType": "attachment", "tags": []}
        if item_type == "attachment"
        else {
            "itemType": item_type,
            "title": "",
            "creators": [],
            "tags": [],
            "citationKey": "",
        }
    )
    z.create_items.side_effect = [
        {"success": {"0": "NEWITEM"}},
        {"success": {"0": "NEWATTACH"}},
    ]
    z.item.return_value = {
        "key": "NEWITEM",
        "version": 1,
        "data": {"title": "T", "tags": []},
    }
    z.children.return_value = []
    _stage_upload(z, unchanged=[{"key": "NEWATTACH"}])
    z.fulltext_item.side_effect = ze.ResourceNotFoundError("404")

    ref = Reference(
        "journalArticle",
        {"title": "T", "creators": []},
        pdf_url="https://example.com/p.pdf",
    )

    async def fake(identifier, **kw):
        return ref

    with (
        respx.mock,
        patch("zotmcp.reference_resolver.resolve_reference", fake),
        patch.object(zm, "_get_writer", return_value=writer),
    ):
        respx.get("https://example.com/p.pdf").mock(
            return_value=httpx.Response(200, content=PDF)
        )
        out = await zm.resolve_and_create.fn(identifier="10.1/x")

    assert out["pdf_attachment"] == "stored"
    assert out["fulltext"] is not None
    assert out["fulltext"]["status"] == "indexed"
    key, payload = z.set_fulltext.call_args[0]
    assert key == "NEWATTACH"
    assert "zotmcpxylophone" in payload["content"]


async def test_get_fulltext_live_reads_text_and_pdf_and_unindexed():
    writer, z = _make_writer()

    # 1. Text-based attachment: Zotero returns content, indexedChars, totalChars
    z.fulltext_item.return_value = {
        "content": "hello world",
        "indexedChars": 11,
        "totalChars": 20,
    }
    with patch.object(zm, "_get_writer", return_value=writer):
        out = await zm.get_fulltext_live.fn(attachment_key="TEXTATT")
    assert out["attachment_key"] == "TEXTATT"
    assert out["indexed"] is True
    assert out["content"] == "hello world"
    assert out["indexedChars"] == 11
    assert out["totalChars"] == 20

    # 2. PDF attachment: Zotero returns content, indexedPages, totalPages (no totalChars)
    z.fulltext_item.return_value = {
        "content": "pdf body",
        "indexedPages": 2,
        "totalPages": 5,
    }
    with patch.object(zm, "_get_writer", return_value=writer):
        out = await zm.get_fulltext_live.fn(attachment_key="PDFATT")
    assert out["indexed"] is True
    assert out["content"] == "pdf body"
    assert out["indexedChars"] == len("pdf body")
    assert out["totalChars"] is None
    assert out["indexedPages"] == 2
    assert out["totalPages"] == 5

    # 3. Unindexed attachment: Zotero returns 404 (ResourceNotFoundError)
    z.fulltext_item.side_effect = ze.ResourceNotFoundError("404")
    with patch.object(zm, "_get_writer", return_value=writer):
        out = await zm.get_fulltext_live.fn(attachment_key="EMPTYATT")
    assert out["attachment_key"] == "EMPTYATT"
    assert out["indexed"] is False
    assert out["content"] is None
    assert out["indexedChars"] == 0
    assert out["totalChars"] is None


# ── g2: list by tag / Zotero search ─────────────────────────────────────────


def _items(n, start=0):
    return [
        {
            "key": f"K{i:03d}",
            "version": 1,
            "data": {"title": f"T{i}", "tags": [{"tag": "batch"}]},
        }
        for i in range(start, start + n)
    ]


def test_find_items_by_tag_uses_the_api_tag_filter():
    writer, z = _make_writer()
    z.top.return_value = _items(3)
    r = writer.find_items(tag="zotmcp-test-2026-12-05")
    assert [i["key"] for i in r["items"]] == ["K000", "K001", "K002"]
    assert r["count"] == 3 and r["truncated"] is False
    kw = z.top.call_args.kwargs
    assert kw["tag"] == "zotmcp-test-2026-12-05" and "q" not in kw


def test_find_items_pages_and_reports_truncation():
    writer, z = _make_writer()
    z.top.side_effect = [_items(100), _items(100, 100), _items(5, 200), _items(1, 205)]
    r = writer.find_items(tag="batch", limit=205)
    assert r["count"] == 205 and r["truncated"] is True
    starts = [c.kwargs["start"] for c in z.top.call_args_list]
    assert starts[:3] == [0, 100, 200]


def test_find_items_query_everything_searches_fulltext():
    writer, z = _make_writer()
    z.top.return_value = _items(1)
    writer.find_items(query="zotmcpxylophone", qmode="everything")
    kw = z.top.call_args.kwargs
    assert kw["q"] == "zotmcpxylophone" and kw["qmode"] == "everything"


def test_find_items_refuses_a_bad_qmode_or_no_filter():
    from zotmcp.zotero_write import ZoteroWriteError

    writer, z = _make_writer()
    with pytest.raises(ZoteroWriteError):
        writer.find_items(query="x", qmode="bogus")
    with pytest.raises(ZoteroWriteError):
        writer.find_items()
    z.top.assert_not_called()


async def test_find_items_live_tool():
    writer = MagicMock()
    writer.find_items.return_value = {"count": 0, "truncated": False, "items": []}
    with patch.object(zm, "_get_writer", return_value=writer):
        out = await zm.find_items_live.fn(tag="batch")
    assert out["count"] == 0
    assert writer.find_items.call_args.kwargs["tag"] == "batch"


# ── g3: ISBN held in Extra; resolver result needing review ──────────────────


@pytest.mark.parametrize(
    "extra",
    [
        "ISBN: 9780807043011",
        "publisher: Beacon Press\nISBN: 978-0-8070-4301-1",
        "isbn-13: 9780807043011",
        "ISBN 9780807043011 (hardback)",
        "ISBN: 080704301X",
    ],
)
def test_isbn_held_in_extra_is_read(extra):
    assert item_isbns({"extra": extra}) == {"9780807043011"}


def test_isbn_in_extra_matches_when_title_agrees():
    cand = [
        {
            "key": "P2HSDP9M",
            "data": {
                "itemType": "book",
                "title": "Where Is Your Body?",
                "extra": "publisher: Beacon Press\nISBN: 9780807043011",
            },
        }
    ]
    d = decide({"title": "Where Is Your Body?", "isbn": "9780807043011"}, cand)
    assert d.status == "match" and d.key == "P2HSDP9M" and d.rule == "isbn"


def test_shared_isbn_with_an_unlike_title_is_review_not_none():
    cand = [
        {
            "key": "P2HSDP9M",
            "data": {
                "itemType": "book",
                "title": "Where Is Your Body?",
                "extra": "ISBN: 9780807043011",
            },
        }
    ]
    d = decide({"title": "Dependence", "isbn": "9780807043011"}, cand)
    assert d.status == "review" and d.review_keys == ["P2HSDP9M"]


def test_candidate_search_queries_the_isbn_over_all_fields():
    writer, z = _make_writer()
    z.items.return_value = []
    writer.find_candidates(
        {"title": "Where Is Your Body?", "fields": {"ISBN": "978-0-8070-4301-1"}}
    )
    qs = [(c.kwargs.get("q"), c.kwargs.get("qmode")) for c in z.items.call_args_list]
    assert ("9780807043011", "everything") in qs
    assert ("080704301X", "everything") in qs  # the ISBN-10 form, as held in Extra


async def test_resolve_and_create_with_an_unconfirmed_isbn_creates_nothing():
    writer = MagicMock()
    candidates = [{"source": "openlibrary", "title": "Dependence"}]

    async def fake(identifier, **kw):
        raise NotConfirmed("No source confirms the work", ["n"], candidates)

    with (
        patch("zotmcp.reference_resolver.resolve_reference", fake),
        patch.object(zm, "_get_writer", return_value=writer),
    ):
        out = await zm.resolve_and_create.fn(identifier="9780807043011")
    assert out["created"] is False and out["item_key"] is None
    assert out["status"] == "needs_review" and out["candidates"] == candidates
    writer.create_item.assert_not_called()
    writer.add_tags.assert_not_called()


async def test_resolve_and_create_passes_the_expected_work_to_the_resolver():
    seen = {}

    async def fake(identifier, **kw):
        seen.update(kw)
        raise NotConfirmed("x")

    with patch("zotmcp.reference_resolver.resolve_reference", fake):
        await zm.resolve_and_create.fn(
            identifier="9780807043011", expect_title="T", expect_author="Matsuda"
        )
    assert seen == {"expect_title": "T", "expect_author": "Matsuda"}
