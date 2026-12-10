"""Tests for upload_attachment (local file path -> stored Zotero attachment).

pyzotero is mocked; no network. Helpers come from test_zotero_write.
"""

from __future__ import annotations

import hashlib
import os
from pathlib import Path
from unittest.mock import MagicMock, patch

import httpx
import pytest
import respx
from fastmcp.exceptions import ToolError
from pyzotero import zotero_errors as ze

import zotmcp.main as zm
from tests.test_fulltext_taglist_isbn import make_pdf
from tests.test_zotero_write import PDF_BYTES, _make_writer, _stage_upload
from zotmcp.models import ImportAttachmentOutput, UploadAttachmentOutput
from zotmcp.zotero_write import ZoteroWriteError, ZoteroWriter, get_upload_dir


def _stage_parent(mock_zot, item_key: str = "PARENTKEY"):
    mock_zot.item.return_value = {
        "key": item_key,
        "version": 1,
        "data": {"itemType": "journalArticle", "title": "Test Paper", "tags": []},
    }


class TestUploadAttachmentFromPath:
    @pytest.fixture(autouse=True)
    def _configure_upload_dir(self, tmp_path, monkeypatch):
        monkeypatch.setenv("ZOTMCP_UPLOAD_DIR", str(tmp_path))

    def test_upload_pdf_success_with_read_back(self, tmp_path):
        """Happy path: valid PDF at path -> uploaded as imported_file and verified via read-back."""
        pdf_file = tmp_path / "meyer_2024.pdf"
        pdf_file.write_bytes(PDF_BYTES)

        writer, mock_zot = _make_writer()
        _stage_parent(mock_zot, "AQC9NSRB")
        _stage_upload(mock_zot, success=[{"key": "ATTACHKEY"}])
        # First children() call is _existing_stored_pdf (empty); second is read-back (present).
        mock_zot.children.side_effect = [
            [],
            [
                {
                    "key": "ATTACHKEY",
                    "data": {
                        "itemType": "attachment",
                        "linkMode": "imported_file",
                        "title": "Full Text PDF",
                        "filename": "Full Text PDF.pdf",
                        "contentType": "application/pdf",
                        "md5": "abc123",
                    },
                }
            ],
        ]

        result = writer.add_stored_attachment_from_path("AQC9NSRB", str(pdf_file))

        assert result["attachment_key"] == "ATTACHKEY"
        assert result["created"] is True
        assert result["stored"] is True
        assert result["verified"] is True
        assert result["bytes"] == len(PDF_BYTES)
        assert result["content_type"] == "application/pdf"

        template = mock_zot.create_items.call_args[0][0][0]
        assert template["parentItem"] == "AQC9NSRB"
        assert template["linkMode"] == "imported_file"
        assert "/" not in template["filename"] and "\\" not in template["filename"]
        assert mock_zot.children.call_count == 2

    def test_upload_idempotent_when_stored_attachment_exists(self, tmp_path):
        """An existing imported_file with the same title and md5 is returned without re-uploading."""
        pdf_file = tmp_path / "paper.pdf"
        pdf_file.write_bytes(PDF_BYTES)
        pdf_md5 = hashlib.md5(PDF_BYTES).hexdigest()

        writer, mock_zot = _make_writer()
        _stage_parent(mock_zot, "PARENTKEY")
        mock_zot.children.return_value = [
            {
                "key": "EXISTATTACH",
                "data": {
                    "itemType": "attachment",
                    "linkMode": "imported_file",
                    "title": "Full Text PDF",
                    "contentType": "application/pdf",
                    "md5": pdf_md5,
                },
            }
        ]

        result = writer.add_stored_attachment_from_path("PARENTKEY", str(pdf_file))

        assert result["attachment_key"] == "EXISTATTACH"
        assert result["created"] is False
        assert result["stored"] is True
        assert result["verified"] is True
        mock_zot.create_items.assert_not_called()
        mock_zot.upload_attachments.assert_not_called()

    def test_rejects_different_file_with_same_title(self, tmp_path):
        """A different file under an existing attachment title is refused with a clear error."""
        pdf_file = tmp_path / "different_paper.pdf"
        pdf_file.write_bytes(PDF_BYTES + b"\n% second version\n")

        writer, mock_zot = _make_writer()
        _stage_parent(mock_zot, "PARENTKEY")
        mock_zot.children.return_value = [
            {
                "key": "EXISTATTACH",
                "data": {
                    "itemType": "attachment",
                    "linkMode": "imported_file",
                    "title": "Full Text PDF",
                    "contentType": "application/pdf",
                    "md5": "00000000000000000000000000000000",
                },
            }
        ]

        with pytest.raises(ZoteroWriteError, match="different stored attachment"):
            writer.add_stored_attachment_from_path("PARENTKEY", str(pdf_file))

        mock_zot.create_items.assert_not_called()
        mock_zot.upload_attachments.assert_not_called()

    def test_rejects_pdf_extension_without_pdf_magic_bytes(self, tmp_path):
        """A .pdf file containing HTML (e.g. Cloudflare challenge) is refused with cause."""
        fake_pdf = tmp_path / "challenge.pdf"
        fake_pdf.write_bytes(b"<!DOCTYPE html><html>Just a moment...</html>")

        writer, mock_zot = _make_writer()
        _stage_parent(mock_zot, "PARENTKEY")

        with pytest.raises(ZoteroWriteError, match=r"%PDF-"):
            writer.add_stored_attachment_from_path("PARENTKEY", str(fake_pdf))

        mock_zot.create_items.assert_not_called()
        mock_zot.upload_attachments.assert_not_called()

    def test_rejects_missing_path(self, tmp_path):
        """A non-existent file path is refused with a clear error."""
        missing = tmp_path / "does_not_exist.pdf"
        writer, mock_zot = _make_writer()

        with pytest.raises(ZoteroWriteError, match="not found"):
            writer.add_stored_attachment_from_path("PARENTKEY", str(missing))

        mock_zot.create_items.assert_not_called()

    def test_rejects_directory_path(self, tmp_path):
        """A subdirectory inside upload_dir is refused as not a regular file."""
        subdir = tmp_path / "subdir"
        subdir.mkdir()
        writer, mock_zot = _make_writer()

        with pytest.raises(ZoteroWriteError, match="not a regular file"):
            writer.add_stored_attachment_from_path("PARENTKEY", str(subdir))

        mock_zot.create_items.assert_not_called()

    def test_rejects_outside_upload_dir_system_paths(self):
        """Sensitive system paths outside the upload folder are refused."""
        writer, mock_zot = _make_writer()

        for probe in ("/etc/passwd", "/proc/self/environ"):
            with pytest.raises(ZoteroWriteError, match="outside the configured upload"):
                writer.add_stored_attachment_from_path("PARENTKEY", probe)

        mock_zot.create_items.assert_not_called()

    def test_rejects_dotdot_traversal_and_symlinks(self, tmp_path):
        """Path traversal (..) and symlinks escaping upload_dir are refused."""
        outside_dir = tmp_path.parent / f"{tmp_path.name}_outside"
        outside_dir.mkdir(exist_ok=True)
        outside_pdf = outside_dir / "secret.pdf"
        outside_pdf.write_bytes(PDF_BYTES)

        symlink_pdf = tmp_path / "escape.pdf"
        symlink_pdf.symlink_to(outside_pdf)

        writer, mock_zot = _make_writer()

        with pytest.raises(ZoteroWriteError, match="outside the configured upload"):
            writer.add_stored_attachment_from_path(
                "PARENTKEY", str(tmp_path / ".." / outside_dir.name / "secret.pdf")
            )
        with pytest.raises(ZoteroWriteError, match="outside the configured upload"):
            writer.add_stored_attachment_from_path("PARENTKEY", "../secret.pdf")
        with pytest.raises(ZoteroWriteError, match="outside the configured upload"):
            writer.add_stored_attachment_from_path("PARENTKEY", str(symlink_pdf))
        with pytest.raises(ZoteroWriteError, match="outside the configured upload"):
            writer.add_stored_attachment_from_path("PARENTKEY", str(tmp_path))

        mock_zot.create_items.assert_not_called()

    def test_default_upload_dir_is_uploads(self, monkeypatch):
        """When ZOTMCP_UPLOAD_DIR is unset, the upload folder defaults to /uploads."""
        monkeypatch.delenv("ZOTMCP_UPLOAD_DIR", raising=False)
        assert get_upload_dir() == Path("/uploads").resolve()

    @pytest.mark.parametrize("raw_dir", ["/", "///", "/tmp/.."])
    def test_rejects_root_upload_dir(self, monkeypatch, raw_dir):
        """An upload folder that resolves to '/' is refused with a clear error."""
        monkeypatch.setenv("ZOTMCP_UPLOAD_DIR", raw_dir)
        with pytest.raises(ZoteroWriteError, match="filesystem root '/'"):
            get_upload_dir()

        writer, mock_zot = _make_writer()
        with pytest.raises(ZoteroWriteError, match="filesystem root '/'"):
            writer.add_stored_attachment_from_path("PARENTKEY", "/etc/passwd")
        mock_zot.create_items.assert_not_called()
        mock_zot.upload_attachments.assert_not_called()

    @pytest.mark.skipif(os.geteuid() == 0, reason="root can read chmod 000 files")
    def test_rejects_unreadable_path(self, tmp_path):
        """An unreadable file is refused with a clear error."""
        locked = tmp_path / "locked.pdf"
        locked.write_bytes(PDF_BYTES)
        locked.chmod(0o000)
        writer, mock_zot = _make_writer()
        try:
            with pytest.raises(ZoteroWriteError, match="Cannot read"):
                writer.add_stored_attachment_from_path("PARENTKEY", str(locked))
        finally:
            locked.chmod(0o644)

        mock_zot.create_items.assert_not_called()

    def test_rejects_unknown_item_key_404(self, tmp_path):
        """An unknown item_key (404 from Zotero) is refused with a clear error."""
        pdf_file = tmp_path / "paper.pdf"
        pdf_file.write_bytes(PDF_BYTES)

        writer, mock_zot = _make_writer()
        mock_zot.item.side_effect = ze.ResourceNotFoundError("404 Not Found")

        with pytest.raises(ZoteroWriteError, match="UNKNOWN1"):
            writer.add_stored_attachment_from_path("UNKNOWN1", str(pdf_file))

        mock_zot.create_items.assert_not_called()
        mock_zot.upload_attachments.assert_not_called()

    def test_fails_when_read_back_does_not_find_attachment(self, tmp_path):
        """Success is reported only after reading back that the attachment exists on the item."""
        pdf_file = tmp_path / "paper.pdf"
        pdf_file.write_bytes(PDF_BYTES)

        writer, mock_zot = _make_writer()
        _stage_parent(mock_zot, "PARENTKEY")
        _stage_upload(mock_zot, success=[{"key": "ATTACHKEY"}])
        mock_zot.children.side_effect = [[], []]  # not present on read-back

        with pytest.raises(ZoteroWriteError, match="ATTACHKEY"):
            writer.add_stored_attachment_from_path("PARENTKEY", str(pdf_file))

    def test_rejects_empty_file_and_blank_path(self, tmp_path):
        """0-byte files and blank paths are refused."""
        empty_file = tmp_path / "empty.pdf"
        empty_file.write_bytes(b"")
        writer, mock_zot = _make_writer()

        with pytest.raises(ZoteroWriteError, match="must not be empty"):
            writer.add_stored_attachment_from_path("PARENTKEY", "   ")
        with pytest.raises(ZoteroWriteError, match="empty"):
            writer.add_stored_attachment_from_path("PARENTKEY", str(empty_file))

        mock_zot.create_items.assert_not_called()

    def test_non_pdf_upload_does_not_collide_with_default_pdf(self, tmp_path):
        """Non-PDF uploads default title to basename and do not collide with Full Text PDF."""
        txt_file = tmp_path / "supplement.txt"
        txt_file.write_bytes(b"supplemental data")

        writer, mock_zot = _make_writer()
        _stage_parent(mock_zot, "PARENTKEY")
        _stage_upload(mock_zot, success=[{"key": "TXTATTACH"}])
        existing_pdf = {
            "key": "PDFATTACH",
            "data": {
                "itemType": "attachment",
                "linkMode": "imported_file",
                "title": "Full Text PDF",
                "contentType": "application/pdf",
                "md5": "abc123",
            },
        }
        uploaded_txt = {
            "key": "TXTATTACH",
            "data": {
                "itemType": "attachment",
                "linkMode": "imported_file",
                "title": "supplement.txt",
                "contentType": "text/plain",
                "md5": "def456",
            },
        }
        mock_zot.children.side_effect = [[existing_pdf], [existing_pdf, uploaded_txt]]

        res = writer.add_stored_attachment_from_path("PARENTKEY", str(txt_file))
        assert res["attachment_key"] == "TXTATTACH"
        assert res["created"] is True
        assert res["content_type"] == "text/plain"
        template = mock_zot.create_items.call_args[0][0][0]
        assert template["title"] == "supplement.txt"
        assert template["filename"] == "supplement.txt"


class TestUploadAttachmentTool:
    async def test_mcp_tool_delegates_and_returns_result(self, tmp_path):
        pdf_file = tmp_path / "paper.pdf"
        pdf_file.write_bytes(PDF_BYTES)

        writer = MagicMock()
        writer.add_stored_attachment_from_path.return_value = {
            "attachment_key": "ATTACHKEY",
            "created": True,
            "stored": True,
            "verified": True,
            "bytes": len(PDF_BYTES),
            "content_type": "application/pdf",
        }
        with patch.object(zm, "_get_writer", return_value=writer):
            res = await zm.upload_attachment.fn("AQC9NSRB", str(pdf_file))

        assert res["attachment_key"] == "ATTACHKEY"
        assert res["verified"] is True
        assert res["fulltext"] is None
        writer.add_stored_attachment_from_path.assert_called_once_with(
            "AQC9NSRB", str(pdf_file), title=None, index_fulltext=True
        )

    async def test_mcp_tool_wraps_errors_in_tool_error(self):
        writer = MagicMock()
        writer.add_stored_attachment_from_path.side_effect = ZoteroWriteError(
            "File not found: /tmp/missing.pdf"
        )
        with patch.object(zm, "_get_writer", return_value=writer):
            with pytest.raises(ToolError, match="File not found"):
                await zm.upload_attachment.fn("AQC9NSRB", "/tmp/missing.pdf")

    def test_mcp_tool_docstring_documents_paths_and_no_bytes(self):
        doc = zm.upload_attachment.description or zm.upload_attachment.fn.__doc__ or ""
        assert "path" in doc.lower()
        assert "not file bytes" in doc.lower() or "not bytes" in doc.lower()
        assert "/uploads" in doc
        assert "ZOTMCP_UPLOAD_DIR" in doc

    async def test_upload_attachment_defaults_index_fulltext_true_and_surfaces_status(
        self, tmp_path, monkeypatch
    ):
        """upload_attachment indexes PDF fulltext by default and surfaces fulltext in output."""
        monkeypatch.setenv("ZOTMCP_UPLOAD_DIR", str(tmp_path))
        pdf_bytes = make_pdf(["Distinctive upload phrase"])
        pdf_file = tmp_path / "indexed.pdf"
        pdf_file.write_bytes(pdf_bytes)

        writer, mock_zot = _make_writer()
        _stage_parent(mock_zot, "AQC9NSRB")
        _stage_upload(mock_zot, success=[{"key": "ATTACHIDX"}])
        mock_zot.children.side_effect = [
            [],
            [
                {
                    "key": "ATTACHIDX",
                    "data": {
                        "itemType": "attachment",
                        "linkMode": "imported_file",
                        "title": "Full Text PDF",
                        "filename": "Full Text PDF.pdf",
                        "contentType": "application/pdf",
                        "md5": "abc123",
                    },
                }
            ],
        ]
        mock_zot.fulltext_item.side_effect = ze.ResourceNotFoundError("404")

        with patch.object(zm, "_get_writer", return_value=writer):
            res = await zm.upload_attachment.fn("AQC9NSRB", str(pdf_file))

        validated = UploadAttachmentOutput.model_validate(res).model_dump()
        assert validated["attachment_key"] == "ATTACHIDX"
        assert validated["fulltext"]["status"] == "indexed"
        assert (
            "Distinctive upload phrase"
            in mock_zot.set_fulltext.call_args[0][1]["content"]
        )

    async def test_upload_attachment_honors_index_fulltext_false_override(
        self, tmp_path, monkeypatch
    ):
        """upload_attachment allows explicit index_fulltext=False to skip indexing."""
        monkeypatch.setenv("ZOTMCP_UPLOAD_DIR", str(tmp_path))
        pdf_bytes = make_pdf(["Unindexed upload phrase"])
        pdf_file = tmp_path / "unindexed.pdf"
        pdf_file.write_bytes(pdf_bytes)

        writer, mock_zot = _make_writer()
        _stage_parent(mock_zot, "AQC9NSRB")
        _stage_upload(mock_zot, success=[{"key": "ATTACHNOIDX"}])
        mock_zot.children.side_effect = [
            [],
            [
                {
                    "key": "ATTACHNOIDX",
                    "data": {
                        "itemType": "attachment",
                        "linkMode": "imported_file",
                        "title": "Full Text PDF",
                        "filename": "Full Text PDF.pdf",
                        "contentType": "application/pdf",
                        "md5": "abc123",
                    },
                }
            ],
        ]

        with patch.object(zm, "_get_writer", return_value=writer):
            res = await zm.upload_attachment.fn(
                "AQC9NSRB", str(pdf_file), index_fulltext=False
            )

        validated = UploadAttachmentOutput.model_validate(res).model_dump()
        mock_zot.set_fulltext.assert_not_called()
        mock_zot.fulltext_item.assert_not_called()
        assert validated["fulltext"] is None

    async def test_import_attachment_defaults_index_fulltext_true_and_surfaces_status(
        self,
    ):
        """import_attachment indexes PDF fulltext by default and surfaces fulltext in output."""
        pdf_bytes = make_pdf(["Distinctive import phrase"])
        writer, mock_zot = _make_writer()
        mock_zot.children.return_value = []
        _stage_upload(mock_zot, success=[{"key": "IMPATTACH"}])
        mock_zot.fulltext_item.side_effect = ze.ResourceNotFoundError("404")

        with (
            respx.mock,
            patch.object(zm, "_get_writer", return_value=writer),
        ):
            respx.get("https://example.com/paper.pdf").mock(
                return_value=httpx.Response(200, content=pdf_bytes)
            )
            res = await zm.import_attachment.fn(
                "AQC9NSRB", "https://example.com/paper.pdf"
            )

        validated = ImportAttachmentOutput.model_validate(res).model_dump()
        assert validated["attachment_key"] == "IMPATTACH"
        assert validated["fulltext"]["status"] == "indexed"
        assert (
            "Distinctive import phrase"
            in mock_zot.set_fulltext.call_args[0][1]["content"]
        )

    async def test_import_attachment_honors_index_fulltext_false_override(self):
        """import_attachment allows explicit index_fulltext=False to skip indexing."""
        pdf_bytes = make_pdf(["Skipped import phrase"])
        writer, mock_zot = _make_writer()
        mock_zot.children.return_value = []
        _stage_upload(mock_zot, success=[{"key": "IMPNOIDX"}])

        with (
            respx.mock,
            patch.object(zm, "_get_writer", return_value=writer),
        ):
            respx.get("https://example.com/paper.pdf").mock(
                return_value=httpx.Response(200, content=pdf_bytes)
            )
            res = await zm.import_attachment.fn(
                "AQC9NSRB", "https://example.com/paper.pdf", index_fulltext=False
            )

        validated = ImportAttachmentOutput.model_validate(res).model_dump()
        mock_zot.set_fulltext.assert_not_called()
        mock_zot.fulltext_item.assert_not_called()
        assert validated["fulltext"] is None


@pytest.mark.skipif(
    not (os.environ.get("ZOTERO_API_KEY") and os.environ.get("ZOTERO_LIBRARY_ID")),
    reason="ZOTERO_API_KEY and ZOTERO_LIBRARY_ID required for live Zotero test",
)
class TestUploadAttachmentLive:
    def test_live_upload_read_back_and_delete(self, tmp_path, monkeypatch):
        """Live integration: create temp item, upload PDF, read back, and delete both."""
        monkeypatch.setenv("ZOTMCP_UPLOAD_DIR", str(tmp_path))
        pdf_file = tmp_path / "live_test.pdf"
        pdf_file.write_bytes(PDF_BYTES)

        writer = ZoteroWriter()
        created = writer._retry_on_rate_limit(
            writer._zot.create_items,
            [{"itemType": "document", "title": "zotmcp live upload_attachment test"}],
        )
        parent_key = list(created.get("success", {}).values())[0]
        attachment_key = None
        try:
            res = writer.add_stored_attachment_from_path(parent_key, str(pdf_file))
            attachment_key = res["attachment_key"]
            assert res["created"] is True
            assert res["stored"] is True
            assert res["verified"] is True

            children = writer._retry_on_rate_limit(writer._zot.children, parent_key)
            assert any(
                c.get("key") == attachment_key
                and c.get("data", {}).get("linkMode") == "imported_file"
                for c in children
            )
        finally:
            if attachment_key:
                att_item = writer._retry_on_rate_limit(writer._zot.item, attachment_key)
                writer._retry_on_rate_limit(writer._zot.delete_item, att_item)
            parent_item = writer._retry_on_rate_limit(writer._zot.item, parent_key)
            writer._retry_on_rate_limit(writer._zot.delete_item, parent_item)
