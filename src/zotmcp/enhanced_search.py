"""Enhanced search engine with fuzzy matching and hybrid search capabilities.

This module provides high-level search functions that combine semantic search
with fuzzy metadata matching for improved discovery.
"""

import asyncio
from types import SimpleNamespace
from typing import Optional

from buttermilk.tools import ChromaDBSearchTool

from zotmcp.search_utils import (
    SearchResult,
    combine_scores,
    deduplicate_results,
    filter_by_citation_keys,
    filter_by_date_range,
    filter_corrupted_results,
    fuzzy_match_author,
    fuzzy_match_metadata,
    get_metadata_field,
    normalize_citation_keys,
    rank_results,
    search_by_citation_key,
    search_by_doi,
)


async def _semantic_candidates(
    search_tool: ChromaDBSearchTool,
    collection,
    query: str,
    n_results: int,
    citation_keys: Optional[list[str]] = None,
):
    """Fetch semantic candidate chunks, pushing citation_keys into ChromaDB `where`."""
    if citation_keys is None:
        return await search_tool.search(query=query, n_results=n_results)

    raw_keys = [k.strip() for k in citation_keys if isinstance(k, str) and k.strip()]
    if not raw_keys:
        return []

    query_n = n_results
    if hasattr(collection, "count"):
        count = collection.count()
        if isinstance(count, int):
            if count == 0:
                return []
            query_n = min(n_results, count)

    results = await asyncio.to_thread(
        collection.query,
        query_texts=[query],
        n_results=query_n,
        where={"citation_key": {"$in": raw_keys}},
        include=["documents", "metadatas", "distances"],
    )

    candidates = []
    ids = results.get("ids") or []
    if ids and ids[0]:
        documents = results["documents"][0]
        metadatas = results["metadatas"][0]
        distances = results["distances"][0]
        for doc_id, doc, meta, dist in zip(ids[0], documents, metadatas, distances):
            meta_dict = dict(meta)
            candidates.append(
                SimpleNamespace(
                    id=doc_id,
                    content=doc,
                    document_id=str(meta_dict.get("document_id", doc_id)),
                    document_title=meta_dict.get("document_title"),
                    metadata=meta_dict,
                    score=1.0 - dist,
                )
            )
    return candidates


async def fuzzy_metadata_search(
    collection,
    query: str,
    n_results: int = 20,
    search_fields: list[str] = None,
    fuzzy_threshold: int = 60,
    date_from: Optional[int] = None,
    date_to: Optional[int] = None,
    item_type: Optional[str] = None,
    max_items_to_scan: int = 20000,
    citation_keys: Optional[list[str]] = None,
) -> list[SearchResult]:
    """Search metadata fields using fuzzy string matching.

    This performs a pure metadata search without semantic embeddings.
    Useful for finding items by partial titles, author names with typos, etc.

    Fetches one chunk per item (chunk_index=0) so coverage is per-item, not per-chunk.

    Args:
        collection: ChromaDB collection
        query: Search query
        n_results: Maximum number of results to return
        search_fields: List of metadata fields to search (default: common fields)
        fuzzy_threshold: Minimum fuzzy match score (0-100)
        date_from: Earliest year filter
        date_to: Latest year filter
        item_type: Filter by itemType (e.g., 'journalArticle')
        max_items_to_scan: Fallback cap if chunk_index filter is unavailable

    Returns:
        List of SearchResult objects ranked by fuzzy score
    """
    allowed_keys = normalize_citation_keys(citation_keys)
    if allowed_keys is not None and not allowed_keys:
        return []

    # One chunk per item — ensures every unique item in the library is evaluated,
    # not just the first N chunks (which may cover only a small fraction of items
    # when documents have many chunks each).
    try:
        results = collection.get(
            where={"chunk_index": 0}, include=["metadatas", "documents"]
        )
    except Exception:
        results = collection.get(
            limit=max_items_to_scan, include=["metadatas", "documents"]
        )

    matched_results = []
    seen_items = set()

    for doc, meta in zip(results["documents"], results["metadatas"]):
        item_key = meta.get("item_key") or meta.get("document_id")
        if not item_key or item_key in seen_items:
            continue

        # Apply filters
        # Use helper to get itemType from flat or nested structure
        if item_type and get_metadata_field(meta, "itemType") != item_type:
            continue

        if not filter_by_date_range(meta, date_from, date_to):
            continue

        if not filter_by_citation_keys(meta, allowed_keys):
            continue

        # Fuzzy match against metadata fields
        is_match, score, matched_field = fuzzy_match_metadata(
            query, meta, search_fields, fuzzy_threshold
        )

        if is_match:
            result = SearchResult(
                item_key=item_key,
                metadata=meta,
                document=doc,
                fuzzy_score=score,
                match_field=matched_field,
            )
            matched_results.append(result)
            seen_items.add(item_key)

    # Rank by fuzzy score and limit
    ranked = rank_results(matched_results, sort_by="fuzzy")
    return ranked[:n_results]


async def fuzzy_author_search(
    collection,
    author_name: str,
    n_results: int = 20,
    fuzzy_threshold: int = 70,
    date_from: Optional[int] = None,
    date_to: Optional[int] = None,
    item_type: Optional[str] = None,
    max_items_to_scan: int = 20000,
    citation_keys: Optional[list[str]] = None,
) -> list[SearchResult]:
    """Search for items by author name with fuzzy matching.

    This replaces the inefficient search_zotero_by_author function with
    proper fuzzy matching and ranking.

    Args:
        collection: ChromaDB collection
        author_name: Author name to search for
        n_results: Maximum number of results
        fuzzy_threshold: Minimum match score (0-100)
        date_from: Earliest year filter
        date_to: Latest year filter
        item_type: Filter by itemType
        max_items_to_scan: Fallback cap if chunk_index filter is unavailable

    Returns:
        List of SearchResult objects ranked by fuzzy score
    """
    allowed_keys = normalize_citation_keys(citation_keys)
    if allowed_keys is not None and not allowed_keys:
        return []

    try:
        results = collection.get(
            where={"chunk_index": 0}, include=["metadatas", "documents"]
        )
    except Exception:
        results = collection.get(
            limit=max_items_to_scan, include=["metadatas", "documents"]
        )

    matched_results = []
    seen_items = set()

    for doc, meta in zip(results["documents"], results["metadatas"]):
        item_key = meta.get("item_key") or meta.get("document_id")
        if not item_key or item_key in seen_items:
            continue

        # Apply filters
        # Use helper to get itemType from flat or nested structure
        if item_type and get_metadata_field(meta, "itemType") != item_type:
            continue

        if not filter_by_date_range(meta, date_from, date_to):
            continue

        if not filter_by_citation_keys(meta, allowed_keys):
            continue

        # Fuzzy match author name
        # Use helper to get creators from flat or nested structure
        creators = get_metadata_field(meta, "creators") or ""
        is_match, score, matched_name = fuzzy_match_author(
            author_name, creators, fuzzy_threshold
        )

        if is_match:
            result = SearchResult(
                item_key=item_key,
                metadata=meta,
                document=doc,
                fuzzy_score=score,
                match_field="creators",
            )
            matched_results.append(result)
            seen_items.add(item_key)

    # Rank by fuzzy score and limit
    ranked = rank_results(matched_results, sort_by="fuzzy")
    return ranked[:n_results]


async def hybrid_search(
    search_tool: ChromaDBSearchTool,
    collection,
    query: str,
    n_results: int = 20,
    semantic_weight: float = 0.6,
    fuzzy_weight: float = 0.4,
    fuzzy_threshold: int = 50,
    search_fields: list[str] = None,
    date_from: Optional[int] = None,
    date_to: Optional[int] = None,
    item_type: Optional[str] = None,
    exclude_corrupted: bool = True,
    citation_keys: Optional[list[str]] = None,
) -> list[SearchResult]:
    """Hybrid search combining semantic similarity and fuzzy metadata matching.

    This provides the best of both worlds:
    - Semantic search for conceptual relevance
    - Fuzzy matching for exact title/author queries

    Args:
        search_tool: Buttermilk ChromaDBSearchTool for semantic search
        collection: ChromaDB collection for metadata access
        query: Search query
        n_results: Maximum number of results
        semantic_weight: Weight for semantic score (0-1)
        fuzzy_weight: Weight for fuzzy score (0-1)
        fuzzy_threshold: Minimum fuzzy match score
        search_fields: Metadata fields to search
        date_from: Earliest year filter
        date_to: Latest year filter
        item_type: Filter by itemType

    Returns:
        List of SearchResult objects ranked by combined score
    """
    allowed_keys = normalize_citation_keys(citation_keys)
    if allowed_keys is not None and not allowed_keys:
        return []

    # Run semantic search
    semantic_results = await _semantic_candidates(
        search_tool, collection, query, n_results * 3, citation_keys=citation_keys
    )

    # Build hybrid results
    hybrid_results = []

    for result in semantic_results:
        meta = result.metadata
        item_key = meta.get("item_key") or meta.get("document_id")

        # Apply filters
        # Use helper to get itemType from flat or nested structure
        if item_type and get_metadata_field(meta, "itemType") != item_type:
            continue

        if not filter_by_date_range(meta, date_from, date_to):
            continue

        if not filter_by_citation_keys(meta, allowed_keys):
            continue

        # Calculate fuzzy score for this item
        is_match, fuzzy_score, matched_field = fuzzy_match_metadata(
            query, meta, search_fields, fuzzy_threshold
        )

        # Combine scores
        combined = combine_scores(
            result.score, fuzzy_score if is_match else 0, semantic_weight, fuzzy_weight
        )

        hybrid_result = SearchResult(
            item_key=item_key,
            metadata=meta,
            document=result.content,
            similarity_score=result.score,
            fuzzy_score=fuzzy_score if is_match else 0,
            combined_score=combined,
            match_field=matched_field if is_match else None,
        )
        hybrid_results.append(hybrid_result)

    # Deduplicate and rank by combined score
    deduplicated = deduplicate_results(hybrid_results)
    ranked = rank_results(deduplicated, sort_by="combined")

    if exclude_corrupted:
        filtered = filter_corrupted_results(ranked)
        return filtered[:n_results]
    else:
        return ranked[:n_results]


async def search_by_doi_async(collection, doi: str) -> Optional[dict]:
    """Search for an item by DOI (exact match).

    Tries a fast server-side `where` filter on the stored `doi_or_url` field first
    (covers the common case where the DOI is stored verbatim), then falls back to
    a normalised scan restricted to one chunk per item, so items with prefixed /
    whitespace-padded DOIs still match.

    Args:
        collection: ChromaDB collection
        doi: DOI to search for

    Returns:
        Metadata dict if found, None otherwise
    """
    from zotmcp.search_utils import normalize_doi

    normalized = normalize_doi(doi)
    if not normalized:
        return None

    # Fast path: exact server-side match on the bare-DOI form we store in `doi_or_url`.
    try:
        exact = collection.get(
            where={"doi_or_url": normalized}, limit=1, include=["metadatas"]
        )
        if exact["metadatas"]:
            return exact["metadatas"][0]
    except Exception:
        # `where` can fail on malformed indexes; fall through to scan.
        pass

    # Fallback: scan unique items (one chunk per item) so we don't pay for all chunks.
    try:
        results = collection.get(where={"chunk_index": 0}, include=["metadatas"])
    except Exception:
        results = collection.get(limit=20000, include=["metadatas"])
    return search_by_doi(doi, results["metadatas"])


async def search_by_citation_key_async(collection, citation_key: str) -> Optional[dict]:
    """Search for an item by BetterBibTeX citation key.

    Args:
        collection: ChromaDB collection
        citation_key: Citation key to search for

    Returns:
        Metadata dict if found, None otherwise
    """
    results = collection.get(limit=10000, include=["metadatas"])
    return search_by_citation_key(citation_key, results["metadatas"])


async def advanced_search(
    search_tool: ChromaDBSearchTool,
    collection,
    query: str,
    n_results: int = 20,
    search_mode: str = "hybrid",
    author: Optional[str] = None,
    title: Optional[str] = None,
    date_from: Optional[int] = None,
    date_to: Optional[int] = None,
    item_type: Optional[str] = None,
    fuzzy_threshold: int = 60,
    semantic_weight: float = 0.6,
    exclude_corrupted: bool = True,
    citation_keys: Optional[list[str]] = None,
) -> list[SearchResult]:
    """Advanced search with multiple modes and filters.

    This is the most flexible search function, supporting:
    - Multiple search modes (semantic, metadata, hybrid)
    - Field-specific searches (author, title)
    - Date range filtering
    - Item type filtering

    Args:
        search_tool: Buttermilk ChromaDBSearchTool
        collection: ChromaDB collection
        query: Main search query
        n_results: Maximum number of results
        search_mode: "semantic", "metadata", or "hybrid"
        author: Optional author name to filter by
        title: Optional title to search for
        date_from: Earliest year filter
        date_to: Latest year filter
        item_type: Filter by itemType
        fuzzy_threshold: Minimum fuzzy match score
        semantic_weight: Weight for semantic score in hybrid mode

    Returns:
        List of SearchResult objects
    """
    # If author or title specified, override query for metadata searches
    if author:
        search_query = author
        search_fields = ["creators"]
        search_func = fuzzy_author_search
    elif title:
        search_query = title
        search_fields = ["title"]
        search_func = fuzzy_metadata_search
    else:
        search_query = query
        search_fields = None
        search_func = None

    # Execute search based on mode
    if search_mode == "semantic":
        allowed_keys = normalize_citation_keys(citation_keys)
        if allowed_keys is not None and not allowed_keys:
            return []

        # Pure semantic search
        semantic_results = await _semantic_candidates(
            search_tool,
            collection,
            search_query,
            n_results * 2,
            citation_keys=citation_keys,
        )

        results = []
        for result in semantic_results:
            meta = result.metadata
            item_key = meta.get("item_key") or meta.get("document_id")

            # Apply filters
            if item_type and meta.get("itemType") != item_type:
                continue
            if not filter_by_date_range(meta, date_from, date_to):
                continue
            if not filter_by_citation_keys(meta, allowed_keys):
                continue

            results.append(
                SearchResult(
                    item_key=item_key,
                    metadata=meta,
                    document=result.content,
                    similarity_score=result.score,
                    combined_score=result.score * 100,  # Normalize to 0-100
                )
            )

        # Deduplicate and rank
        results = deduplicate_results(results)
        results = rank_results(results, sort_by="combined")

        if exclude_corrupted:
            results = filter_corrupted_results(results)

        return results[:n_results]

    elif search_mode == "metadata":
        # Pure metadata search
        if search_func == fuzzy_author_search:
            return await fuzzy_author_search(
                collection,
                search_query,
                n_results,
                fuzzy_threshold,
                date_from,
                date_to,
                item_type,
                citation_keys=citation_keys,
            )
        else:
            return await fuzzy_metadata_search(
                collection,
                search_query,
                n_results,
                search_fields,
                fuzzy_threshold,
                date_from,
                date_to,
                item_type,
                citation_keys=citation_keys,
            )

    else:  # hybrid
        return await hybrid_search(
            search_tool,
            collection,
            search_query,
            n_results,
            semantic_weight,
            1 - semantic_weight,  # fuzzy_weight
            fuzzy_threshold,
            search_fields,
            date_from,
            date_to,
            item_type,
            exclude_corrupted,
            citation_keys=citation_keys,
        )
