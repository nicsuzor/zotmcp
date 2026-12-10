"""Tests for list_collections_live and update_item MCP tools and ZoteroWriter methods."""

from __future__ import annotations

from unittest.mock import patch

import pytest
from fastmcp.exceptions import ToolError

import zotmcp.main as zm
from tests.test_zotero_write import _make_writer


class TestListCollections:
    def test_list_collections_paginates_and_normalizes_empty_parents(self):
        """list_collections paginates via _lookup and normalizes False/empty parentCollection to None."""
        writer, mock_zot = _make_writer()
        page1 = [
            {
                "key": f"COL{i:03d}",
                "version": 1,
                "data": {
                    "key": f"COL{i:03d}",
                    "name": f"Collection {i}",
                    "parentCollection": False if i % 2 == 0 else "",
                },
            }
            for i in range(100)
        ]
        page2 = [
            {
                "key": "COL100",
                "version": 2,
                "data": {
                    "key": "COL100",
                    "name": "Top None",
                    "parentCollection": None,
                },
            },
            {
                "key": "COL101",
                "version": 2,
                "data": {
                    "key": "COL101",
                    "name": "Child",
                    "parentCollection": "COL001",
                },
            },
        ]
        mock_zot.collections.side_effect = [page1, page2]

        out = writer.list_collections()

        assert out["count"] == 102
        assert len(out["collections"]) == 102
        assert out["collections"][0] == {
            "key": "COL000",
            "name": "Collection 0",
            "parent_collection": None,
        }
        assert out["collections"][1] == {
            "key": "COL001",
            "name": "Collection 1",
            "parent_collection": None,
        }
        assert out["collections"][100] == {
            "key": "COL100",
            "name": "Top None",
            "parent_collection": None,
        }
        assert out["collections"][101] == {
            "key": "COL101",
            "name": "Child",
            "parent_collection": "COL001",
        }
        assert mock_zot.collections.call_count == 2
        assert mock_zot.collections.call_args_list[0].kwargs == {
            "limit": 100,
            "start": 0,
        }
        assert mock_zot.collections.call_args_list[1].kwargs == {
            "limit": 100,
            "start": 100,
        }

    async def test_list_collections_live_mcp_tool_returns_collections(self):
        """list_collections_live delegates to ZoteroWriter.list_collections and returns structured dict."""
        writer, mock_zot = _make_writer()
        mock_zot.collections.return_value = [
            {
                "key": "ABCD1234",
                "version": 1,
                "data": {
                    "key": "ABCD1234",
                    "name": "Platform Governance",
                    "parentCollection": False,
                },
            },
            {
                "key": "EFGH5678",
                "version": 1,
                "data": {
                    "key": "EFGH5678",
                    "name": "Content Moderation",
                    "parentCollection": "ABCD1234",
                },
            },
        ]

        with patch.object(zm, "_get_writer", return_value=writer):
            out = await zm.list_collections_live.fn()

        assert out == {
            "count": 2,
            "collections": [
                {
                    "key": "ABCD1234",
                    "name": "Platform Governance",
                    "parent_collection": None,
                },
                {
                    "key": "EFGH5678",
                    "name": "Content Moderation",
                    "parent_collection": "ABCD1234",
                },
            ],
        }

    async def test_list_collections_live_missing_creds_raises_tool_error(
        self, monkeypatch
    ):
        """Missing Zotero credentials surface as ToolError."""
        monkeypatch.delenv("ZOTERO_API_KEY", raising=False)
        monkeypatch.delenv("ZOTERO_LIBRARY_ID", raising=False)
        with pytest.raises(ToolError, match="ZOTERO_API_KEY"):
            await zm.list_collections_live.fn()


class TestUpdateItemTool:
    def _stage_existing(self, mock_zot, version: int = 4):
        existing = {
            "key": "ITEM1",
            "version": version,
            "data": {
                "key": "ITEM1",
                "version": version,
                "itemType": "journalArticle",
                "title": "Original Title",
                "creators": [
                    {"firstName": "Jane", "lastName": "Doe", "creatorType": "author"}
                ],
                "date": "2024",
                "DOI": "10.1000/old",
                "tags": [{"tag": "keep-tag"}],
                "collections": ["COL1"],
            },
        }
        updated = {
            "key": "ITEM1",
            "version": version + 1,
            "data": dict(existing["data"], version=version + 1, title="Updated Title"),
        }
        mock_zot.items.side_effect = [[existing], [updated]]
        mock_zot.update_item.return_value = None
        return existing

    async def test_update_item_preserves_existing_tags_and_collections_by_default(self):
        """Field updates leave existing tags and collections intact and never delete/merge."""
        writer, mock_zot = _make_writer()
        self._stage_existing(mock_zot, version=4)

        with patch.object(zm, "_get_writer", return_value=writer):
            out = await zm.update_item.fn(
                item_key="ITEM1",
                title="Updated Title",
                year="2025",
                fields={"ISSN": "1944-2866"},
            )

        assert out["ok"] is True
        assert out["item_key"] == "ITEM1"
        assert out["new_version"] == 5
        payload = mock_zot.update_item.call_args[0][0]
        assert payload["title"] == "Updated Title"
        assert payload["date"] == "2025"
        assert payload["ISSN"] == "1944-2866"
        assert payload["tags"] == [{"tag": "keep-tag"}]
        assert payload["collections"] == ["COL1"]
        mock_zot.delete_item.assert_not_called()

    async def test_update_item_supports_additive_tags_and_collections(self):
        """add_tags and add_collections append without removing existing entries."""
        writer, mock_zot = _make_writer()
        self._stage_existing(mock_zot, version=4)

        with patch.object(zm, "_get_writer", return_value=writer):
            out = await zm.update_item.fn(
                item_key="ITEM1",
                add_tags=["keep-tag", "new-tag"],
                add_collections=["COL1", "COL2"],
            )

        assert out["ok"] is True
        payload = mock_zot.update_item.call_args[0][0]
        assert payload["tags"] == [{"tag": "keep-tag"}, {"tag": "new-tag"}]
        assert payload["collections"] == ["COL1", "COL2"]
        mock_zot.delete_item.assert_not_called()

    async def test_update_item_explicit_tags_and_collections_replace_when_requested(
        self,
    ):
        """Explicit tags or collections replace those fields only when explicitly supplied."""
        writer, mock_zot = _make_writer()
        self._stage_existing(mock_zot, version=4)

        with patch.object(zm, "_get_writer", return_value=writer):
            out = await zm.update_item.fn(
                item_key="ITEM1",
                tags=["replaced-tag"],
                collections=["COL2"],
            )

        assert out["ok"] is True
        payload = mock_zot.update_item.call_args[0][0]
        assert payload["tags"] == [{"tag": "replaced-tag"}]
        assert payload["collections"] == ["COL2"]

    async def test_update_item_optimistic_version_conflict(self):
        """Mismatched version returns structured version_conflict without calling update_item."""
        writer, mock_zot = _make_writer()
        mock_zot.items.return_value = [
            {
                "key": "ITEM1",
                "version": 9,
                "data": {"title": "Server Title", "tags": [], "collections": []},
            }
        ]

        with patch.object(zm, "_get_writer", return_value=writer):
            out = await zm.update_item.fn(
                item_key="ITEM1",
                title="Client Title",
                version=4,
            )

        assert out["ok"] is False
        assert out["error"] == "version_conflict"
        assert out["new_version"] == 9
        mock_zot.update_item.assert_not_called()

    @pytest.mark.parametrize(
        "kwargs",
        [
            {},  # empty no-op update rejected
            {"tags": ["a"], "add_tags": ["b"]},
            {"collections": ["C1"], "add_collections": ["C2"]},
            {"fields": {"deleted": 1}},
            {"fields": {"key": "OTHER"}},
            {"fields": {"version": 99}},
            {"fields": {"tags": ["bypass"]}},
            {"fields": {"collections": ["bypass"]}},
        ],
    )
    async def test_update_item_rejects_empty_ambiguous_or_destructive_updates(
        self, kwargs
    ):
        """Empty, ambiguous, or destructive/protected field patches raise ToolError."""
        writer, mock_zot = _make_writer()

        with patch.object(zm, "_get_writer", return_value=writer):
            with pytest.raises(ToolError):
                await zm.update_item.fn(item_key="ITEM1", **kwargs)

        mock_zot.update_item.assert_not_called()
        mock_zot.delete_item.assert_not_called()

    async def test_update_item_missing_creds_raises_tool_error(self, monkeypatch):
        """Missing Zotero credentials surface as ToolError."""
        monkeypatch.delenv("ZOTERO_API_KEY", raising=False)
        monkeypatch.delenv("ZOTERO_LIBRARY_ID", raising=False)
        with pytest.raises(ToolError, match="ZOTERO_API_KEY"):
            await zm.update_item.fn(item_key="ITEM1", title="New")
