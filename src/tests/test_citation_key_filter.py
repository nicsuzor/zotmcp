"""Hermetic unit tests for citation_keys filtering in zotmcp search."""

from dataclasses import dataclass
from typing import Any
from unittest.mock import AsyncMock, MagicMock, patch

import chromadb
import pytest
from chromadb.api.types import Documents, EmbeddingFunction, Embeddings
from fastmcp import Client

import main
from enhanced_search import advanced_search
from search_utils import filter_by_citation_keys, normalize_citation_keys

pytestmark = pytest.mark.anyio


class _KeywordEmbeddingFunction(EmbeddingFunction[Documents]):
    """Deterministic local embedding function for hermetic ChromaDB tests.

    Encodes presence of a few test keywords into a 4-D vector so semantic
    similarity is predictable without network or model downloads.
    """

    def __init__(self) -> None:
        pass

    def name(self) -> str:
        return "keyword-test-ef"

    def get_config(self) -> dict[str, Any]:
        return {}

    def __call__(self, input: Documents) -> Embeddings:
        vectors: Embeddings = []
        for text in input:
            lower = text.lower()
            v = [
                1.0 if "moderation" in lower else 0.1,
                1.0 if "privacy" in lower else 0.1,
                1.0 if "governance" in lower else 0.1,
                1.0 if "copyright" in lower else 0.1,
            ]
            vectors.append(v)
        return vectors


@dataclass
class _StubSearchResult:
    id: str
    content: str
    document_id: str
    document_title: str | None
    metadata: dict[str, Any]
    score: float


def _build_in_memory_collection():
    """Create an ephemeral ChromaDB collection seeded with 3 papers."""
    client = chromadb.EphemeralClient()
    ef = _KeywordEmbeddingFunction()
    coll = client.get_or_create_collection(
        name="test_citation_keys",
        embedding_function=ef,
    )
    # Clear if reused across tests in same process
    existing = coll.get()
    if existing["ids"]:
        coll.delete(ids=existing["ids"])

    coll.add(
        ids=["doc1_0", "doc2_0", "doc3_0"],
        documents=[
            "Content moderation and platform governance in social media.",
            "Content moderation rules and intermediary liability.",
            "Privacy regulation and copyright enforcement online.",
        ],
        metadatas=[
            {
                "item_key": "ITEM1",
                "document_id": "ITEM1",
                "chunk_index": 0,
                "citation_key": "gillespie2018custodians",
                "title": "Custodians of the Internet",
                "abstractNote": "Content moderation and platform governance.",
                "creators": "Tarleton Gillespie",
                "date": "2018",
                "itemType": "book",
                "citation": "Gillespie (2018). Custodians of the Internet.",
            },
            {
                "item_key": "ITEM2",
                "document_id": "ITEM2",
                "chunk_index": 0,
                "citation_key": "suzor2019lawless",
                "title": "Lawless: The Secret Rules That Govern Our Digital Lives",
                "abstractNote": "Content moderation rules and intermediary liability.",
                "creators": "Nicolas Suzor",
                "date": "2019",
                "itemType": "book",
                "citation": "Suzor (2019). Lawless.",
            },
            {
                "item_key": "ITEM3",
                "document_id": "ITEM3",
                "chunk_index": 0,
                "citation_key": "solove2021privacy",
                "title": "Privacy and Copyright",
                "abstractNote": "Privacy regulation and copyright enforcement online.",
                "creators": "Daniel Solove",
                "date": "2021",
                "itemType": "journalArticle",
                "citation": "Solove (2021). Privacy and Copyright.",
            },
        ],
    )
    return coll


def _make_search_tool_for_collection(coll):
    """Create an AsyncMock search_tool backed by the ephemeral collection."""
    tool = AsyncMock()

    async def _search(query: str, n_results: int = 10):
        res = coll.query(
            query_texts=[query],
            n_results=min(n_results, coll.count()),
            include=["documents", "metadatas", "distances"],
        )
        out = []
        for doc_id, doc, meta, dist in zip(
            res["ids"][0], res["documents"][0], res["metadatas"][0], res["distances"][0]
        ):
            out.append(
                _StubSearchResult(
                    id=doc_id,
                    content=doc,
                    document_id=meta["document_id"],
                    document_title=meta.get("title"),
                    metadata=dict(meta),
                    score=1.0 - dist,
                )
            )
        return out

    tool.search.side_effect = _search
    return tool


class TestFilterByCitationKeysHelper:
    def test_none_allows_everything(self):
        assert filter_by_citation_keys({"citation_key": "a"}, None) is True
        assert filter_by_citation_keys({}, None) is True

    def test_empty_list_excludes_everything(self):
        assert filter_by_citation_keys({"citation_key": "a"}, []) is False
        assert filter_by_citation_keys({"citation_key": "a"}, ["  ", ""]) is False

    def test_matches_flat_case_insensitive_and_trimmed(self):
        meta = {"citation_key": "Gillespie2018Custodians"}
        assert (
            filter_by_citation_keys(meta, [" gillespie2018custodians ", "other2020"])
            is True
        )
        assert filter_by_citation_keys(meta, ["other2020"]) is False

    def test_matches_nested_zotero_data(self):
        meta = {"zotero_data": '{"citationKey": "suzor2019lawless"}'}
        assert filter_by_citation_keys(meta, ["suzor2019lawless"]) is True
        assert filter_by_citation_keys(meta, ["other2020"]) is False

    def test_missing_citation_key_excluded(self):
        assert filter_by_citation_keys({}, ["suzor2019lawless"]) is False

    def test_normalize_citation_keys(self):
        assert normalize_citation_keys(None) is None
        assert normalize_citation_keys([]) == set()
        assert normalize_citation_keys([" Foo2020 ", "bar2021", ""]) == {
            "foo2020",
            "bar2021",
        }


class TestCitationKeyFilteringAcrossModes:
    @pytest.mark.parametrize("search_mode", ["hybrid", "semantic", "metadata"])
    async def test_filters_to_matching_citation_keys(self, search_mode: str):
        coll = _build_in_memory_collection()
        tool = _make_search_tool_for_collection(coll)

        results = await advanced_search(
            search_tool=tool,
            collection=coll,
            query="content moderation",
            n_results=10,
            search_mode=search_mode,
            citation_keys=["suzor2019lawless"],
        )

        keys = [r.metadata.get("citation_key") for r in results]
        assert keys == ["suzor2019lawless"]

    @pytest.mark.parametrize("search_mode", ["hybrid", "semantic", "metadata"])
    async def test_multiple_citation_keys_include_matching_exclude_others(
        self, search_mode: str
    ):
        coll = _build_in_memory_collection()
        tool = _make_search_tool_for_collection(coll)

        results = await advanced_search(
            search_tool=tool,
            collection=coll,
            query="content moderation privacy",
            n_results=10,
            search_mode=search_mode,
            fuzzy_threshold=40,
            citation_keys=["gillespie2018custodians", "solove2021privacy"],
        )

        keys = {r.metadata.get("citation_key") for r in results}
        assert keys == {"gillespie2018custodians", "solove2021privacy"}
        assert "suzor2019lawless" not in keys

    @pytest.mark.parametrize("search_mode", ["hybrid", "semantic", "metadata"])
    async def test_empty_citation_keys_returns_empty(self, search_mode: str):
        coll = _build_in_memory_collection()
        tool = _make_search_tool_for_collection(coll)

        results = await advanced_search(
            search_tool=tool,
            collection=coll,
            query="content moderation",
            n_results=10,
            search_mode=search_mode,
            citation_keys=[],
        )

        assert results == []

    @pytest.mark.parametrize("search_mode", ["hybrid", "semantic", "metadata"])
    async def test_unknown_citation_key_returns_empty(self, search_mode: str):
        coll = _build_in_memory_collection()
        tool = _make_search_tool_for_collection(coll)

        results = await advanced_search(
            search_tool=tool,
            collection=coll,
            query="content moderation",
            n_results=10,
            search_mode=search_mode,
            citation_keys=["nonexistent2099"],
        )

        assert results == []

    async def test_metadata_mode_with_author_and_citation_keys(self):
        coll = _build_in_memory_collection()
        tool = _make_search_tool_for_collection(coll)

        results = await advanced_search(
            search_tool=tool,
            collection=coll,
            query="",
            n_results=10,
            search_mode="metadata",
            author="Suzor",
            citation_keys=["gillespie2018custodians"],
        )
        assert results == []

        results_match = await advanced_search(
            search_tool=tool,
            collection=coll,
            query="",
            n_results=10,
            search_mode="metadata",
            author="Suzor",
            citation_keys=["suzor2019lawless"],
        )
        assert [r.metadata.get("citation_key") for r in results_match] == [
            "suzor2019lawless"
        ]

    @pytest.mark.parametrize("search_mode", ["hybrid", "semantic"])
    async def test_semantic_and_hybrid_filter_server_side_without_overfetch(
        self, search_mode: str
    ):
        """When citation_keys is provided, query collection with where filter directly."""
        coll = _build_in_memory_collection()
        mock_tool = AsyncMock()
        spy_coll = MagicMock(wraps=coll)

        results = await advanced_search(
            search_tool=mock_tool,
            collection=spy_coll,
            query="content moderation",
            n_results=5,
            search_mode=search_mode,
            citation_keys=["solove2021privacy"],
        )

        # Should NOT call unfiltered search_tool.search when citation_keys is given
        mock_tool.search.assert_not_called()
        # Should call collection.query with where={"citation_key": {"$in": [...]}}
        spy_coll.query.assert_called_once()
        call_kwargs = spy_coll.query.call_args.kwargs
        assert call_kwargs["where"] == {"citation_key": {"$in": ["solove2021privacy"]}}
        assert [r.metadata.get("citation_key") for r in results] == [
            "solove2021privacy"
        ]

    async def test_none_citation_keys_preserves_existing_behavior(self):
        coll = _build_in_memory_collection()
        tool = _make_search_tool_for_collection(coll)

        results = await advanced_search(
            search_tool=tool,
            collection=coll,
            query="content moderation",
            n_results=10,
            search_mode="hybrid",
            citation_keys=None,
        )

        tool.search.assert_awaited_once()
        assert len(results) == 3


class TestSearchMCPToolCitationKeys:
    async def test_mcp_search_accepts_citation_keys(self):
        coll = _build_in_memory_collection()
        tool = _make_search_tool_for_collection(coll)

        with (
            patch.object(main, "_check_chromadb_ready", return_value=None),
            patch.object(main, "get_search_tool", return_value=tool),
            patch.object(main, "get_collection", return_value=coll),
        ):
            async with Client(main.mcp) as client:
                response = await client.call_tool(
                    "search",
                    {
                        "query": "content moderation",
                        "n_results": 10,
                        "search_mode": "hybrid",
                        "citation_keys": ["suzor2019lawless"],
                    },
                )

        assert not response.is_error
        assert response.data.total_results == 1
        assert [r.citation_key for r in response.data.results] == ["suzor2019lawless"]

    @pytest.mark.parametrize("search_mode", ["semantic", "hybrid"])
    @pytest.mark.parametrize(
        ("query_keys", "expected_zotero_keys"),
        [
            (["gillespie2018custodians"], ["ITEM_MIXED"]),
            (["Suzor2019Lawless"], ["ITEM_LOWER"]),
            (["nested2022only"], ["ITEM_NESTED"]),
            (
                ["gillespie2018custodians", "nested2022only"],
                ["ITEM_MIXED", "ITEM_NESTED"],
            ),
        ],
    )
    async def test_mcp_search_citation_keys_mixed_case_and_nested_only(
        self,
        search_mode: str,
        query_keys: list[str],
        expected_zotero_keys: list[str],
    ):
        """Regression test: semantic and hybrid search match mixed-case and nested-only keys."""
        client = chromadb.EphemeralClient()
        ef = _KeywordEmbeddingFunction()
        coll = client.get_or_create_collection(
            name="test_citation_keys_regression",
            embedding_function=ef,
        )
        existing = coll.get()
        if existing["ids"]:
            coll.delete(ids=existing["ids"])

        coll.add(
            ids=["mixed_0", "lower_0", "nested_0", "other_0"],
            documents=[
                "Content moderation and platform governance in social media.",
                "Content moderation rules and intermediary liability.",
                "Content moderation appeals and oversight boards.",
                "Content moderation and copyright enforcement.",
            ],
            metadatas=[
                {
                    "item_key": "ITEM_MIXED",
                    "document_id": "ITEM_MIXED",
                    "chunk_index": 0,
                    "citation_key": "Gillespie2018Custodians",
                    "title": "Custodians of the Internet",
                    "creators": "Tarleton Gillespie",
                    "date": "2018",
                    "itemType": "book",
                    "citation": "Gillespie (2018). Custodians of the Internet.",
                },
                {
                    "item_key": "ITEM_LOWER",
                    "document_id": "ITEM_LOWER",
                    "chunk_index": 0,
                    "citation_key": "suzor2019lawless",
                    "title": "Lawless",
                    "creators": "Nicolas Suzor",
                    "date": "2019",
                    "itemType": "book",
                    "citation": "Suzor (2019). Lawless.",
                },
                {
                    "item_key": "ITEM_NESTED",
                    "document_id": "ITEM_NESTED",
                    "chunk_index": 0,
                    "zotero_data": '{"citationKey": "Nested2022Only", "itemType": "journalArticle"}',
                    "title": "Oversight Board Appeals",
                    "creators": "Kate Klonick",
                    "date": "2022",
                    "citation": "Klonick (2022). Oversight Board Appeals.",
                },
                {
                    "item_key": "ITEM_OTHER",
                    "document_id": "ITEM_OTHER",
                    "chunk_index": 0,
                    "citation_key": "other2023distractor",
                    "title": "Other Paper",
                    "creators": "Other Author",
                    "date": "2023",
                    "itemType": "journalArticle",
                    "citation": "Other (2023).",
                },
            ],
        )
        tool = _make_search_tool_for_collection(coll)

        with (
            patch.object(main, "_check_chromadb_ready", return_value=None),
            patch.object(main, "get_search_tool", return_value=tool),
            patch.object(main, "get_collection", return_value=coll),
        ):
            async with Client(main.mcp) as mcp_client:
                response = await mcp_client.call_tool(
                    "search",
                    {
                        "query": "content moderation",
                        "n_results": 10,
                        "search_mode": search_mode,
                        "fuzzy_threshold": 0,
                        "citation_keys": query_keys,
                    },
                )

        assert not response.is_error
        returned_keys = {r.zotero_key for r in response.data.results}
        assert returned_keys == set(expected_zotero_keys)
