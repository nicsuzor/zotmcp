"""Writer fixes: stored upload (f3), timeout-safe dedupe (f2), read-back and native
citationKey (f4), structured fields (f5), fail-safe matching on create (f6).

pyzotero is mocked; no network. Helpers come from test_zotero_write.
"""

from __future__ import annotations

from unittest.mock import patch

import httpx
import pytest
import respx

from tests.test_zotero_write import (
    PDF_BYTES,
    _make_journal_template,
    _make_writer,
    _stage_upload,
)
from zotmcp.zotero_write import ZoteroWriteError

GORWA = [{"firstName": "Robert", "lastName": "Gorwa", "creatorType": "author"}]


def _template_with_key():
    t = _make_journal_template()
    t.update(
        {
            "citationKey": "",
            "volume": "",
            "issue": "",
            "pages": "",
            "publisher": "",
            "ISBN": "",
        }
    )
    return t


def _created(mock_zot, key="NEW1", **data):
    mock_zot.item_template.return_value = _template_with_key()
    mock_zot.create_items.return_value = {"success": {"0": key}, "failed": {}}
    mock_zot.item.return_value = {
        "key": key,
        "version": 3,
        "data": {"itemType": "journalArticle", "tags": [], **data},
    }


# ── f3: stored upload ───────────────────────────────────────────────────────


class TestStoredUpload:
    def _run(self, writer):
        with respx.mock:
            respx.get("https://example.com/p.pdf").mock(
                return_value=httpx.Response(200, content=PDF_BYTES)
            )
            return writer.add_stored_attachment_from_url(
                "PARENT", "https://example.com/p.pdf"
            )

    def test_rejected_attachment_item_surfaces_zotero_reason(self):
        writer, z = _make_writer()
        z.children.return_value = []
        _stage_upload(z)
        z.create_items.return_value = {
            "success": {},
            "failed": {"0": {"code": 400, "message": "bad filename"}},
        }
        with pytest.raises(ZoteroWriteError, match="bad filename"):
            self._run(writer)
        z.upload_attachments.assert_not_called()
        z.delete_item.assert_not_called()  # nothing was created

    def test_upload_exception_reason_surfaced_and_empty_shell_removed(self):
        writer, z = _make_writer()
        z.children.return_value = []
        _stage_upload(z)
        z.upload_attachments.side_effect = RuntimeError("413 quota exceeded")
        z.item.return_value = {"key": "NEWATTACH", "version": 1, "data": {}}
        with pytest.raises(ZoteroWriteError, match="413 quota exceeded"):
            self._run(writer)
        z.delete_item.assert_called_once()  # only the attachment THIS call created

    def test_failure_bucket_removes_empty_shell(self):
        writer, z = _make_writer()
        z.children.return_value = []
        _stage_upload(z, failure=[{"key": "NEWATTACH"}])
        z.item.return_value = {"key": "NEWATTACH", "version": 1, "data": {}}
        with pytest.raises(ZoteroWriteError, match="Failed to upload"):
            self._run(writer)
        z.delete_item.assert_called_once()

    def test_filename_is_always_a_bare_basename(self):
        writer, z = _make_writer()
        z.children.return_value = []
        _stage_upload(z, success=[{"key": "NEWATTACH"}])
        with respx.mock:
            respx.get("https://example.com/p.pdf").mock(
                return_value=httpx.Response(200, content=PDF_BYTES)
            )
            writer.add_stored_attachment_from_url(
                "PARENT", "https://example.com/p.pdf", title="../../etc/x y"
            )
        template = z.create_items.call_args[0][0][0]
        assert "/" not in template["filename"] and "\\" not in template["filename"]


# ── f2: timeout-safe dedupe ─────────────────────────────────────────────────


class TestTimeoutSafeDedupe:
    def test_timeout_is_retried_then_succeeds(self):
        writer, z = _make_writer()
        _created(z)
        z.items.side_effect = [
            httpx.ReadTimeout("slow"),
            [],
            [],
        ]  # 1st query retried once
        with patch("zotmcp.zotero_write.time.sleep"):
            r = writer.create_item(
                "journalArticle",
                {"title": "A New Paper", "creators": GORWA, "date": "2024"},
            )
        assert r["created"] is True

    def test_exhausted_timeouts_raise_and_never_create(self):
        writer, z = _make_writer()
        _created(z)
        z.items.side_effect = httpx.ReadTimeout("slow")
        with patch("zotmcp.zotero_write.time.sleep"):
            with pytest.raises(
                ZoteroWriteError,
                match="refusing to continue without a completed duplicate check",
            ):
                writer.create_item(
                    "journalArticle",
                    {"title": "A New Paper", "doi": "10.1/x", "creators": GORWA},
                )
        z.create_items.assert_not_called()

    def test_client_timeout_is_extended(self):
        writer, z = _make_writer()
        assert z.client.timeout.read >= 60
        import pyzotero.zotero as pz

        # pyzotero passes this module value explicitly on every GET
        assert pz.timeout >= 60

    def test_lookup_failure_on_a_later_query_still_never_creates(self):
        writer, z = _make_writer()
        _created(z)
        z.items.side_effect = [[], httpx.ConnectError("down")]
        with pytest.raises(httpx.ConnectError):
            writer.create_item(
                "journalArticle",
                {"title": "A New Paper", "creators": GORWA, "date": "2024"},
            )
        z.create_items.assert_not_called()

    def test_no_title_and_no_doi_cannot_pass_the_duplicate_check(self):
        writer, z = _make_writer()
        with pytest.raises(ZoteroWriteError):
            writer.create_item("journalArticle", {"creators": GORWA})
        z.create_items.assert_not_called()


# ── f4: read-back and native citationKey ────────────────────────────────────


class TestReadBackAndCitationKey:
    def test_native_citation_key_set_and_read_back(self):
        writer, z = _make_writer()
        z.items.return_value = []
        _created(
            z,
            citationKey="gorwaWhatPlatformGovernance2019",
            title="What is platform governance?",
            date="2019",
        )
        r = writer.create_item(
            "journalArticle",
            {
                "title": "What is platform governance?",
                "creators": GORWA,
                "date": "2019",
            },
        )
        sent = z.create_items.call_args[0][0][0]
        assert sent["citationKey"] == "gorwaWhatPlatformGovernance2019"
        assert r["citation_key"] == "gorwaWhatPlatformGovernance2019"
        assert r["item"]["citationKey"] == "gorwaWhatPlatformGovernance2019"
        assert r["read_back_mismatches"] == []

    def test_citation_key_collision_gets_suffix(self):
        writer, z = _make_writer()
        z.items.return_value = [
            {
                "key": "OLD",
                "data": {
                    "itemType": "journalArticle",
                    "title": "Something else entirely",
                    "citationKey": "gorwaWhatPlatformGovernance2019",
                },
            }
        ]
        _created(z)
        writer.create_item(
            "journalArticle",
            {
                "title": "What is platform governance?",
                "creators": GORWA,
                "date": "2019",
            },
        )
        assert (
            z.create_items.call_args[0][0][0]["citationKey"]
            == "gorwaWhatPlatformGovernance2019a"
        )

    def test_no_author_means_no_key_not_an_invented_one(self):
        writer, z = _make_writer()
        z.items.return_value = []
        _created(z)
        r = writer.create_item(
            "journalArticle", {"title": "Orphan title", "creators": [], "date": "2019"}
        )
        assert r["citation_key"] is None

    def test_read_back_mismatch_reported(self):
        writer, z = _make_writer()
        z.items.return_value = []
        _created(z, title="Different title")
        r = writer.create_item(
            "journalArticle", {"title": "Sent title", "creators": GORWA, "date": "2019"}
        )
        assert "title" in r["read_back_mismatches"]

    def test_read_back_failure_is_reported_not_hidden(self):
        writer, z = _make_writer()
        z.items.return_value = []
        _created(z)
        z.item.side_effect = RuntimeError("boom")
        r = writer.create_item(
            "journalArticle", {"title": "T", "creators": GORWA, "date": "2019"}
        )
        assert (
            r["created"] is True
            and r["read_back"] is False
            and "boom" in r["read_back_error"]
        )

    def test_read_item_goes_to_the_api_with_children(self):
        writer, z = _make_writer()
        z.item.return_value = {
            "key": "K",
            "version": 2,
            "data": {
                "itemType": "book",
                "title": "T",
                "citationKey": "ck",
                "tags": [{"tag": "t"}],
            },
        }
        z.children.return_value = [
            {
                "key": "C",
                "data": {
                    "itemType": "attachment",
                    "linkMode": "imported_file",
                    "title": "PDF",
                },
            }
        ]
        r = writer.read_item("K")
        assert (
            r["citationKey"] == "ck"
            and r["tags"] == ["t"]
            and r["children"][0]["linkMode"] == "imported_file"
        )


# ── f5: structured fields ───────────────────────────────────────────────────


class TestStructuredFields:
    def test_fields_set_on_template(self):
        writer, z = _make_writer()
        z.items.return_value = []
        _created(z)
        writer.create_item(
            "journalArticle",
            {
                "title": "T",
                "creators": GORWA,
                "date": "2019",
                "fields": {
                    "volume": "22",
                    "issue": "6",
                    "pages": "854-871",
                    "publisher": "Taylor",
                },
            },
        )
        sent = z.create_items.call_args[0][0][0]
        assert (sent["volume"], sent["issue"], sent["pages"], sent["publisher"]) == (
            "22",
            "6",
            "854-871",
            "Taylor",
        )

    def test_field_missing_from_item_type_goes_to_extra_and_is_reported(self):
        writer, z = _make_writer()
        z.items.return_value = []
        _created(z)
        r = writer.create_item(
            "journalArticle",
            {
                "title": "T",
                "creators": GORWA,
                "date": "2019",
                "extra": "arXiv:1",
                "fields": {"edition": "2nd"},
            },
        )
        assert z.create_items.call_args[0][0][0]["extra"] == "arXiv:1\nedition: 2nd"
        assert r["fields_in_extra"] == ["edition"]


# ── f6: fail-safe matching ──────────────────────────────────────────────────


class TestFailSafeMatching:
    LIB_ITEM = {
        "key": "RGSPKDPT",
        "version": 4,
        "data": {
            "itemType": "journalArticle",
            "title": "Private Digital Libraries and Orphan Works",
            "creators": [
                {"firstName": "Randal C", "lastName": "Picker", "creatorType": "author"}
            ],
            "date": "2012",
            "DOI": "",
            "url": "https://heinonline.org/HOL/P?h=hein.journals/berktech27&i=1293",
        },
    }

    def test_no_doi_title_author_year_match_creates_nothing_and_modifies_nothing(self):
        writer, z = _make_writer()
        z.items.return_value = [self.LIB_ITEM]
        r = writer.create_item(
            "journalArticle",
            {
                "title": "Private digital libraries and orphan works",
                "creators": [{"firstName": "Randal", "lastName": "Picker"}],
                "date": "2012",
            },
            incoming_tag="batch",
        )
        assert (
            r["created"] is False
            and r["item_key"] == "RGSPKDPT"
            and r["matched_by"] == "title+author+year"
        )
        z.create_items.assert_not_called()
        z.update_item.assert_not_called()
        z.delete_item.assert_not_called()

    def test_doi_held_in_extra_is_found(self):
        writer, z = _make_writer()
        z.items.return_value = [
            {
                "key": "EX",
                "data": {
                    "itemType": "journalArticle",
                    "title": "Unrelated",
                    "extra": "DOI: 10.1234/ABC",
                },
            }
        ]
        r = writer.create_item(
            "journalArticle",
            {"title": "Other", "doi": "10.1234/abc", "creators": GORWA, "date": "2019"},
        )
        assert r["created"] is False and r["item_key"] == "EX"

    def test_fuzzy_match_creates_new_item_tagged_for_review_and_leaves_existing_alone(
        self,
    ):
        writer, z = _make_writer()
        z.items.return_value = [self.LIB_ITEM]
        _created(z)
        r = writer.create_item(
            "journalArticle",
            {
                "title": "Private Digital Libraries",
                "creators": [{"firstName": "Randal", "lastName": "Picker"}],
                "date": "2012",
            },
        )
        assert r["created"] is True and r["review_keys"] == ["RGSPKDPT"]
        sent = z.create_items.call_args[0][0][0]
        assert {"tag": "zotmcp-review/possible-duplicate"} in sent["tags"]
        assert "possible-duplicate-of: RGSPKDPT" in sent["extra"]
        z.update_item.assert_not_called()

    def test_dedupe_none_skips_lookup(self):
        writer, z = _make_writer()
        _created(z)
        writer.create_item(
            "journalArticle",
            {"title": "T", "creators": GORWA, "date": "2019"},
            dedupe_by="none",
        )
        z.items.assert_not_called()

    def test_unknown_dedupe_mode_rejected(self):
        writer, z = _make_writer()
        with pytest.raises(ZoteroWriteError):
            writer.create_item("journalArticle", {"title": "T"}, dedupe_by="doi")
