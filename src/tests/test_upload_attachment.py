"""Tests for upload_attachment (local file path -> stored Zotero attachment).

pyzotero is mocked; no network. Helpers come from test_zotero_write.
"""

from __future__ import annotations

import os
from unittest.mock import MagicMock, patch

import pytest
from fastmcp.exceptions import ToolError
from pyzotero import zotero_errors as ze

import zotmcp.main as zm
from tests.test_zotero_write import PDF_BYTES, _make_writer, _stage_upload
from zotmcp.zotero_write import ZoteroWriteError


def _stage_parent(mock_zot, item_key: str = "PARENTKEY"):
    mock_zot.item.return_value = {
        "key": item_key,
        "version": 1,
        "data": {"itemType": "journalArticle", "title": "Test Paper", "tags": []},
    }


class TestUploadAttachmentFromPath:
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
        """An existing imported_file with the same title is returned without re-uploading."""
        pdf_file = tmp_path / "paper.pdf"
        pdf_file.write_bytes(PDF_BYTES)

        writer, mock_zot = _make_writer()
        _stage_parent(mock_zot, "PARENTKEY")
        mock_zot.children.return_value = [
            {
                "key": "EXISTATTACH",
                "data": {
                    "itemType": "attachment",
                    "linkMode": "imported_file",
                    "title": "Full Text PDF",
                    "md5": "abc123",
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
        """A directory path is refused as not a regular file."""
        writer, mock_zot = _make_writer()

        with pytest.raises(ZoteroWriteError, match="not a regular file"):
            writer.add_stored_attachment_from_path("PARENTKEY", str(tmp_path))

        mock_zot.create_items.assert_not_called()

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
        writer.add_stored_attachment_from_path.assert_called_once_with(
            "AQC9NSRB", str(pdf_file), title=None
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
        assert "/chromadb" in doc or "/app/zotmcp" in doc
