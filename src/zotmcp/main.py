"""ZotMCP - MCP server for searching academic Zotero library.

This server provides tools for semantic search, literature review, and
citation retrieval from a ChromaDB-indexed Zotero library.

Usage:
    uv run python src/main.py          # Uses mcp.yaml config (minimal, no GCP)
    uv run python src/main.py +db=dev  # Override database location
"""

import asyncio
import logging
import os
import sys
import tempfile
from contextlib import asynccontextmanager
from pathlib import Path
from typing import Literal, Optional

# Size threshold for large documents (500KB)
SIZE_THRESHOLD = 500 * 1024

# CRITICAL: Set up temporary stderr logging BEFORE any other imports
# This prevents stdout pollution during module import phase
# Buttermilk will replace this handler during init_async()
logging.basicConfig(
    level=logging.INFO,
    format="%(asctime)s [%(levelname)s] %(message)s",
    stream=sys.stderr,
    force=True,
)

# CRITICAL: Configure structlog to use stderr instead of stdout
# MCP uses stdio transport, so stdout must contain ONLY JSON-RPC messages
import structlog  # noqa: E402

structlog.configure(
    processors=[
        structlog.contextvars.merge_contextvars,
        structlog.processors.add_log_level,
        structlog.processors.StackInfoRenderer(),
        structlog.dev.set_exc_info,
        structlog.processors.TimeStamper(fmt="iso"),
        structlog.dev.ConsoleRenderer(),
    ],
    wrapper_class=structlog.make_filtering_bound_logger(logging.INFO),
    context_class=dict,
    logger_factory=structlog.PrintLoggerFactory(file=sys.stderr),
    cache_logger_on_first_use=False,
)

from buttermilk import init_async, logger  # noqa: E402
from buttermilk.tools import ChromaDBSearchTool  # noqa: E402
from fastmcp import FastMCP  # noqa: E402
from fastmcp.exceptions import ToolError  # noqa: E402
from mcp.shared.version import SUPPORTED_PROTOCOL_VERSIONS  # noqa: E402
from mcp.types import (  # noqa: E402
    ListToolsRequest,
    ListToolsResult,
    ServerResult,
    ToolAnnotations,
)
from pydantic import Field  # noqa: E402

# Add src to path for imports
sys.path.insert(0, str(Path(__file__).parent))

if "2026-07-28" not in SUPPORTED_PROTOCOL_VERSIONS:
    SUPPORTED_PROTOCOL_VERSIONS.append("2026-07-28")

from zotmcp.models import (  # noqa: E402
    AddNoteOutput,
    AddTagsOutput,
    AuthorSearchOutput,
    CitationKeySearchOutput,
    CollectionInfoOutput,
    CreateItemOutput,
    FindItemsLiveOutput,
    GetFulltextLiveOutput,
    GetItemLiveOutput,
    DoiSearchOutput,
    ImportAttachmentOutput,
    ItemOutput,
    LinkAttachmentOutput,
    ListCollectionsLiveOutput,
    OpenAlexPaperDetails,
    OpenAlexPaperSummary,
    ResolveAndCreateOutput,
    SearchOutput,
    SimilarItemsOutput,
    UpdateItemOutput,
    UploadAttachmentOutput,
    VersionInfoOutput,
)
from zotmcp.telemetry import StatelessMcpMiddleware, configure_tracing  # noqa: E402


import hydra  # For configuration management  # noqa: E402
from omegaconf import DictConfig  # Hydra's configuration objects  # noqa: E402

# Global buttermilk instance
bm = None
search_tool = None
conf = None
_gcp_ready = False
_gcp_init_task = None
_gcp_init_error = None
_chromadb_ready = False
_chromadb_init_task = None
_chromadb_init_error = None


async def _initialize_gcp_background():
    """Initialize GCP (Vertex AI) in the background without blocking server startup.

    This function runs asynchronously and sets _gcp_ready when complete.
    If initialization fails, the error is stored in _gcp_init_error.
    """
    global _gcp_ready, _gcp_init_error, bm

    # Force immediate yield to event loop so server becomes responsive
    await asyncio.sleep(0)

    try:
        logger.info("🔄 Starting GCP initialization in background")
        # Load MCP config - minimal config with only Vertex AI
        # This allows fast startup without BigQuery/PubSub/Logging
        # Use absolute path from project root
        conf_dir = str(Path(__file__).parent / "conf")
        # Forward Hydra-style overrides from argv (e.g. `db=deploy`) so
        # `python main.py db=deploy` actually switches the config group.
        # Without this, the entrypoint's HYDRA_OVERRIDES env var is silently
        # dropped and the default `db: upstream` is used in all environments.
        overrides = [a for a in sys.argv[1:] if "=" in a or a.startswith(("+", "~"))]
        bm = await init_async(
            config_dir=conf_dir, config_name="mcp", overrides=overrides
        )
        _gcp_ready = True
        logger.info("✅ GCP initialization complete - Vertex AI is ready")
    except Exception as e:
        _gcp_init_error = str(e)
        logger.error(f"❌ GCP initialization failed: {e}")


async def _initialize_chromadb_background():
    """Initialize ChromaDB in the background without blocking server startup.

    This function runs asynchronously and sets _chromadb_ready when complete.
    If initialization fails, the error is stored in _chromadb_init_error.
    """
    global _chromadb_ready, _chromadb_init_error, search_tool, _gcp_ready

    # Force immediate yield to event loop so server becomes responsive
    await asyncio.sleep(0)

    # Wait for GCP to be ready (ChromaDB needs Vertex AI for embeddings)
    while not _gcp_ready:
        if _gcp_init_error:
            logger.error(
                f"❌ Cannot initialize ChromaDB: GCP init failed with {_gcp_init_error}"
            )
            _chromadb_init_error = f"GCP initialization failed: {_gcp_init_error}"
            return
        await asyncio.sleep(0.1)

    try:
        logger.info("🔄 Starting ChromaDB initialization in background")
        search_tool = get_search_tool()
        await search_tool.initialize()
        _chromadb_ready = True
        logger.info("✅ ChromaDB initialization complete - tools are now ready")
    except Exception as e:
        _chromadb_init_error = str(e)
        logger.error(f"❌ ChromaDB initialization failed: {e}")


@asynccontextmanager
async def lifespan_manager(server: FastMCP):
    """Initialize GCP and ChromaDB in background on startup.

    This starts both GCP and ChromaDB initialization as background tasks,
    allowing the MCP server to become responsive immediately without waiting.
    GCP initializes first (for Vertex AI), then ChromaDB waits for GCP to be ready.
    """
    global bm, search_tool, conf, _gcp_init_task, _chromadb_init_task

    # Start GCP initialization in background - don't await it!
    # This allows the server to become responsive immediately while GCP initializes
    if bm is None and (_gcp_init_task is None or _gcp_init_task.done()):
        logger.info("🚀 Starting background GCP initialization")
        _gcp_init_task = asyncio.create_task(_initialize_gcp_background())

    # Start ChromaDB initialization in background - don't await it!
    # ChromaDB will wait for GCP to be ready before initializing
    if _chromadb_init_task is None or _chromadb_init_task.done():
        logger.info("🚀 Starting background ChromaDB initialization")
        _chromadb_init_task = asyncio.create_task(_initialize_chromadb_background())

    logger.info("✅ Lifespan startup complete - yielding control to FastMCP")
    yield
    logger.info("🛑 Lifespan shutdown initiated")

    # Clean up background tasks if they were started
    if _gcp_init_task and not _gcp_init_task.done():
        _gcp_init_task.cancel()
        try:
            await _gcp_init_task
        except asyncio.CancelledError:
            pass  # Expected when we cancel the task

    if _chromadb_init_task and not _chromadb_init_task.done():
        _chromadb_init_task.cancel()
        try:
            await _chromadb_init_task
        except asyncio.CancelledError:
            pass  # Expected when we cancel the task

    logger.info("Shutting down ZotMCP")


# Initialize MCP server with lifespan manager, stateless OTel middleware, and strict validation
mcp = FastMCP(
    "ZotMCP - Academic Literature Search",
    instructions=None,
    lifespan=lifespan_manager,
    strict_input_validation=True,
    middleware=[StatelessMcpMiddleware()],
)

READ_ONLY_ANNOTATIONS = ToolAnnotations(
    readOnlyHint=True,
    destructiveHint=False,
    idempotentHint=True,
    openWorldHint=False,
)
WRITE_ANNOTATIONS = ToolAnnotations(
    readOnlyHint=False,
    destructiveHint=False,
    idempotentHint=False,
    openWorldHint=True,
)
WRITE_IDEMPOTENT_ANNOTATIONS = ToolAnnotations(
    readOnlyHint=False,
    destructiveHint=False,
    idempotentHint=True,
    openWorldHint=True,
)


async def _deterministic_list_tools_handler(req: ListToolsRequest) -> ServerResult:
    """Return tools sorted deterministically by name with SEP-2549 cache metadata."""
    tools = await mcp._list_tools_mcp()
    tools_sorted = sorted(tools, key=lambda t: t.name)
    mcp._mcp_server._tool_cache.clear()
    for tool in tools_sorted:
        mcp._mcp_server._tool_cache[tool.name] = tool
    list_result = ListToolsResult(tools=tools_sorted)
    list_result.meta = {
        "io.modelcontextprotocol/cache": {
            "ttlMs": 300_000,
            "cacheScope": "server",
        }
    }
    return ServerResult(list_result)


mcp._mcp_server.request_handlers[ListToolsRequest] = _deterministic_list_tools_handler


def _check_chromadb_ready() -> Optional[dict]:
    """Check if ChromaDB is ready for use.

    The background task should already be running from lifespan startup.
    This function just checks the status and returns an error if not ready.

    Returns:
        None if ready, or a dict with error information if not ready.
    """
    global _chromadb_init_task

    # Safety fallback: start initialization if somehow it wasn't started in lifespan
    # This should never happen in normal operation
    if _chromadb_init_task is None and not _chromadb_ready:
        logger.warning(
            "⚠️  ChromaDB task not found - starting late initialization (this shouldn't happen)"
        )
        _chromadb_init_task = asyncio.create_task(_initialize_chromadb_background())

    if _chromadb_init_error:
        return {
            "error": f"ChromaDB initialization failed: {_chromadb_init_error}",
            "results": [],
            "total_results": 0,
        }

    if not _chromadb_ready:
        return {
            "error": "ChromaDB is still initializing. Please try again in 30 seconds.",
            "results": [],
            "total_results": 0,
        }

    return None  # Ready!


def get_collection():
    """Get ChromaDB collection from buttermilk search tool.

    Note: This is used for direct ChromaDB operations that need custom filters
    or aggregations. For basic semantic search, use get_search_tool() instead.
    """
    tool = get_search_tool()
    return tool.collection


def get_search_tool():
    """Get or create buttermilk ChromaDBSearchTool instance."""
    global bm, search_tool

    if search_tool is not None:
        return search_tool

    storage_config = bm.cfg.get_storage_config("zotero_vectors")
    if storage_config is None:
        raise ValueError("zotero_vectors storage config not found in configuration")

    search_tool = ChromaDBSearchTool(
        type="chromadb",
        collection_name=storage_config.collection_name,
        persist_directory=storage_config.persist_directory,
        embedding_model=storage_config.embedding_model,
        dimensionality=storage_config.dimensionality,
        # NOTE: do NOT forward read_only=True. In buttermilk, read_only mode
        # skips initializing the Gemini embedding function, which makes
        # ChromaDB fall back to its default 384-dim sentence-transformer for
        # query_texts=[…] — causing a dimension mismatch against the 3072-dim
        # Gemini collection. The MCP only ever queries, never writes, so the
        # write/sync paths gated by read_only are inert here.
    )

    return search_tool


def extract_citation_metadata(
    metadata: dict,
) -> tuple[
    str, Optional[str], Optional[str], Optional[str], Optional[str], Optional[str]
]:
    """Extract citation, DOI/URL, URI, Zotero key, citation key, and online library link from ChromaDB metadata.

    Args:
        metadata: ChromaDB document metadata

    Returns:
        Tuple of (citation, doi_or_url, uri, zotero_key, citation_key, zotero_web_link)
    """
    # These fields are already stored at top-level in ChromaDB metadata
    citation = metadata.get("citation", "Citation not available")
    doi_or_url = metadata.get("doi_or_url")
    uri = metadata.get("uri")
    zotero_key = metadata.get("document_id")  # document_id is the Zotero key
    citation_key = metadata.get("citation_key")  # BetterBibTeX citation key

    # Extract online library link from zotero_links
    # Note: zotero_links can be either a dict or a string in ChromaDB metadata
    zotero_links = metadata.get("zotero_links", {})
    zotero_web_link = None
    if isinstance(zotero_links, dict):
        if alternate_link := zotero_links.get("alternate"):
            if isinstance(alternate_link, dict):
                zotero_web_link = alternate_link.get("href")

    return citation, doi_or_url, uri, zotero_key, citation_key, zotero_web_link


@mcp.tool(annotations=READ_ONLY_ANNOTATIONS)
async def search(
    query: str,
    n_results: int = Field(default=10, ge=1, le=100),
    search_mode: Literal["hybrid", "semantic", "metadata"] = "hybrid",
    filter_type: Optional[str] = None,
    author: Optional[str] = None,
    title: Optional[str] = None,
    date_from: Optional[int] = None,
    date_to: Optional[int] = None,
    fuzzy_threshold: int = 60,
    semantic_weight: float = 0.6,
    exclude_corrupted: bool = True,
    include_excerpt: bool = False,
    citation_keys: Optional[list[str]] = None,
) -> SearchOutput:
    """Search the Zotero library with semantic, fuzzy, or hybrid search.

    This is the main search tool with multiple modes and advanced filtering:
    - **hybrid** (default): Combines semantic embeddings + fuzzy metadata matching
    - **semantic**: Pure vector similarity search
    - **metadata**: Fuzzy text matching on metadata fields

    Args:
        query: Search query
        n_results: Number of results to return (default: 10, max: 100)
        search_mode: Search strategy - "hybrid" (recommended), "semantic", or "metadata"
        filter_type: Filter by item type (e.g., 'journalArticle', 'book', 'bookSection')
        author: Filter by author name (fuzzy matching, handles typos)
        title: Search by title (fuzzy matching)
        date_from: Earliest publication year (e.g., 2020)
        date_to: Latest publication year (e.g., 2024)
        fuzzy_threshold: Minimum fuzzy match score 0-100 (default: 60)
        semantic_weight: Weight for semantic vs fuzzy in hybrid mode (default: 0.6)
        exclude_corrupted: Filter out results with heavy CID corruption (>=20 patterns) (default: True)
        include_excerpt: Include document text excerpt per result (default: False).
            Off by default — excerpts are ~2-4 KB each and most callers (dedupe,
            library lookup) only need identifiers + scores. Use get_item() to fetch
            full text for a specific result.
        citation_keys: Optional list of BetterBibTeX citation keys to restrict
            search results to (e.g., ["smith2020machine", "doe2021privacy"]).
            When provided, only items matching these citation keys are returned
            across hybrid, semantic, and metadata modes. An empty list returns
            no results.

    Returns:
        Dictionary with search results including citations, excerpts, and relevance scores

    Examples:
        search("machine learning ethics")  # Hybrid search
        search("privacy", author="Smith", date_from=2020)  # With filters
        search("AI", search_mode="semantic")  # Pure semantic search
        search("platform governance", citation_keys=["suzor2019lawless"])  # Scoped to bibliography
    """
    # Check if ChromaDB is ready
    if error_response := _check_chromadb_ready():
        raise ToolError(error_response["error"])

    try:
        n_results = min(n_results, 100)

        if search_mode not in ["hybrid", "semantic", "metadata"]:
            raise ToolError(
                f"Invalid search_mode: {search_mode}. Must be 'hybrid', 'semantic', or 'metadata'"
            )

        tool = get_search_tool()
        coll = get_collection()

        # Use enhanced search engine
        results = await _advanced_search(
            search_tool=tool,
            collection=coll,
            query=query,
            n_results=n_results,
            search_mode=search_mode,
            author=author,
            title=title,
            date_from=date_from,
            date_to=date_to,
            item_type=filter_type,
            fuzzy_threshold=fuzzy_threshold,
            semantic_weight=semantic_weight,
            exclude_corrupted=exclude_corrupted,
            citation_keys=citation_keys,
        )

        formatted_results = [
            _format_search_result(r, include_excerpt=include_excerpt) for r in results
        ]

        return {
            "query": query,
            "search_mode": search_mode,
            "total_results": len(formatted_results),
            "results": formatted_results,
        }

    except ToolError:
        raise
    except Exception as e:
        logger.error(f"Search error: {e}", exc_info=True)
        raise ToolError(str(e)) from e


@mcp.tool(annotations=READ_ONLY_ANNOTATIONS)
def get_item(item_key: str) -> ItemOutput:
    """Retrieve full text and metadata for a specific Zotero item.

    Args:
        item_key: Zotero item key

    Returns:
        Dictionary with full item content and metadata
    """
    from zotmcp.search_utils import get_metadata_field

    coll = get_collection()

    results = coll.get(
        where={"document_id": {"$eq": item_key}}, include=["metadatas", "documents"]
    )

    if not results["documents"]:
        raise ToolError(f"Item {item_key} not found")

    # Get all chunks and sort by chunk_index
    chunk_count = len(results["documents"])
    chunks_with_index = []
    for i, (doc, meta) in enumerate(zip(results["documents"], results["metadatas"])):
        chunk_index = meta["chunk_index"]  # Fail-fast: required field
        chunks_with_index.append((chunk_index, doc))

    # Sort by chunk_index and concatenate
    chunks_with_index.sort(key=lambda x: x[0])
    full_text = "\n\n".join(chunk[1] for chunk in chunks_with_index)

    # Use first chunk's metadata for item-level fields
    metadata = results["metadatas"][0]

    # Extract citation metadata using existing helper
    citation, doi_or_url, uri, zotero_key, citation_key, zotero_web_link = (
        extract_citation_metadata(metadata)
    )

    # Extract additional metadata fields
    title = get_metadata_field(metadata, "title")
    item_type = get_metadata_field(metadata, "itemType")
    abstract = get_metadata_field(metadata, "abstractNote")

    # Build Zotero desktop link
    zotero_link = f"zotero://select/library/items/{zotero_key}" if zotero_key else None

    # Check document size for large document handling
    full_text_bytes = len(full_text.encode("utf-8"))

    # Base metadata common to both large and small documents
    base_metadata = {
        "citation": citation,
        "title": title,
        "item_type": item_type,
        "doi": doi_or_url,
        "url": uri,
        "abstract": abstract,
        "zotero_link": zotero_link,
        "zotero_key": zotero_key,
        "citation_key": citation_key,
        "zotero_web_link": zotero_web_link,
    }

    # Always write full text to temp file for consistent behavior
    temp_dir = Path(tempfile.gettempdir()) / "zotmcp"
    temp_dir.mkdir(exist_ok=True)
    temp_file = temp_dir / f"{item_key}_full_text.txt"
    temp_file.write_text(full_text, encoding="utf-8")

    return {
        **base_metadata,
        "full_text_preview": full_text[:2000],
        "full_text_file": str(temp_file),
        "full_text_size_bytes": full_text_bytes,
        "chunk_count": chunk_count,
    }


@mcp.tool(annotations=READ_ONLY_ANNOTATIONS)
def get_similar_items(item_key: str, n_results: int = 5) -> SimilarItemsOutput:
    """Find items similar to a given Zotero item.

    Args:
        item_key: Zotero item key to find similar items for
        n_results: Number of similar items to return (default: 5)

    Returns:
        Dictionary with similar items and their citations
    """
    coll = get_collection()

    # First get the item
    item_results = coll.get(
        where={"document_id": {"$eq": item_key}}, include=["documents"], limit=1
    )

    if not item_results["documents"]:
        raise ToolError(f"Item {item_key} not found")

    # Use the first chunk as query
    query_text = item_results["documents"][0]

    # Search for similar items (excluding the query item itself)
    results = coll.query(
        query_texts=[query_text],
        n_results=n_results + 5,  # Get extra to filter out the original
        include=["metadatas", "distances"],
    )

    similar_items = []
    seen_keys = set()

    # TODO: formalise the results in a pydantic object
    for meta, dist in zip(results["metadatas"][0], results["distances"][0]):
        key = meta.get("document_id")
        if key and key != item_key and key not in seen_keys:
            citation, doi_or_url, uri, zotero_key, citation_key, zotero_web_link = (
                extract_citation_metadata(meta)
            )
            zotero_link = (
                f"zotero://select/library/items/{zotero_key}" if zotero_key else None
            )

            similar_items.append(
                {
                    "item_key": key,
                    "citation": citation,
                    "similarity": round(1 - dist, 3),
                    "doi_or_url": doi_or_url,
                    "uri": uri,
                    "zotero_key": zotero_key,
                    "citation_key": citation_key,
                    "zotero_link": zotero_link,
                    "zotero_web_link": zotero_web_link,
                }
            )
            seen_keys.add(key)

            if len(similar_items) >= n_results:
                break

    return {"source_item": item_key, "similar_items": similar_items}


@mcp.tool(annotations=READ_ONLY_ANNOTATIONS)
def get_version_info() -> VersionInfoOutput:
    """Get version information for zotmcp and key dependencies.

    Returns:
        Dictionary with version information
    """
    import importlib.metadata

    versions = {}
    for pkg in ["zotmcp", "buttermilk", "fastmcp", "chromadb"]:
        try:
            version = importlib.metadata.version(pkg)
            # For git installs, version might include commit hash
            versions[pkg] = version
        except importlib.metadata.PackageNotFoundError:
            versions[pkg] = "not installed"

    return versions


@mcp.tool(annotations=READ_ONLY_ANNOTATIONS)
def get_collection_info() -> CollectionInfoOutput:
    """Get information about the Zotero library collection.

    Returns:
        Dictionary with collection statistics and metadata
    """
    coll = get_collection()

    total_chunks = coll.count()

    # Get sample to understand item types
    sample = coll.get(limit=100, include=["metadatas"])

    # Count unique items
    unique_items = set()
    item_types = {}

    for meta in sample["metadatas"]:
        item_key = meta.get("item_key")
        if item_key:
            unique_items.add(item_key)

        item_type = meta.get("itemType", "unknown")
        item_types[item_type] = item_types.get(item_type, 0) + 1

    search_tool = get_search_tool()
    return {
        "collection_name": search_tool.collection_name,
        "total_chunks": total_chunks,
        "estimated_unique_items": len(unique_items) * (total_chunks // 100),
        "sample_item_types": item_types,
        "embedding_model": search_tool.embedding_model,
        "dimensions": search_tool.dimensionality,
    }


# ===== Citation Search Tools (OpenAlex API) =====
# These tools enable discovery of new academic literature beyond the Zotero library

from zotmcp.citation_search import (  # noqa: E402
    search_papers as _search_papers,
    get_paper_citations as _get_paper_citations,
    get_referenced_works as _get_referenced_works,
    search_openalex_author as _search_openalex_author,
    get_paper_details as _get_paper_details,
)

# ===== Enhanced Search Tools =====
# Fuzzy matching and hybrid search capabilities

from zotmcp.enhanced_search import (  # noqa: E402
    advanced_search as _advanced_search,
    fuzzy_author_search,
    search_by_citation_key_async,
    search_by_doi_async,
)
from zotmcp.search_utils import SearchResult  # noqa: E402


@mcp.tool(annotations=READ_ONLY_ANNOTATIONS)
async def search_papers(
    query: str,
    year_from: Optional[int] = None,
    year_to: Optional[int] = None,
    open_access_only: bool = False,
    limit: int = 25,
    fields: Optional[list[str]] = None,
) -> list[OpenAlexPaperSummary]:
    """Search for academic papers using OpenAlex API.

    Discover new literature beyond your Zotero library. OpenAlex provides free
    access to 240M+ academic works with good humanities coverage.

    Returns lean per-result projections (id, doi, title, year, cited_by_count,
    author names, venue, is_oa, has_oa_pdf, top 3 topics, n_referenced_works,
    500-char abstract_snippet). For the full record on a specific paper, call
    get_paper_details(paper_id).

    Args:
        query: Search query (searches title, abstract, full text)
        year_from: Earliest publication year (optional)
        year_to: Latest publication year (optional)
        open_access_only: Only return open access papers (default: False)
        limit: Max results (1-200, default 25)
        fields: Optional list of heavy fields to additionally include per
            result. Accepted: 'abstract' (full text instead of snippet),
            'referenced_works' (full ID list), 'topics' (full topic dicts),
            'primary_location', 'open_access'. Opting into 'referenced_works'
            or 'abstract' on large result sets may exceed the MCP token
            cap — request only what you need.
    """
    return await _search_papers(
        query, year_from, year_to, open_access_only, limit, fields=fields
    )


@mcp.tool(annotations=READ_ONLY_ANNOTATIONS)
async def get_paper_citations(
    paper_id: str,
    limit: int = 50,
    year_from: Optional[int] = None,
    fields: Optional[list[str]] = None,
) -> list[OpenAlexPaperSummary]:
    """Get papers that CITE a specific paper (forward citations).

    Explore citation networks to discover recent work building on foundational papers.

    Returns lean per-result projections (id, doi, title, year, cited_by_count,
    author names, venue, is_oa, has_oa_pdf, top 3 topics, n_referenced_works,
    300-char abstract_snippet). For the full reference list of a specific
    paper, call get_referenced_works(paper_id). For the full record, call
    get_paper_details(paper_id).

    Args:
        paper_id: OpenAlex ID (e.g., 'W2741809807') or DOI
        limit: Maximum number of results (default: 50)
        year_from: Only include citations from this year onwards (optional)
        fields: Optional list of heavy fields to additionally include per
            result. Accepted: 'abstract' (full text instead of snippet),
            'referenced_works' (full ID list), 'topics' (full topic dicts),
            'primary_location', 'open_access'. Opting into 'referenced_works'
            or 'abstract' on large result sets may exceed the MCP token
            cap — request only what you need.
    """
    return await _get_paper_citations(paper_id, limit, year_from, fields=fields)


@mcp.tool(annotations=READ_ONLY_ANNOTATIONS)
async def get_referenced_works(
    paper_id: str,
    limit: int = 50,
    fields: Optional[list[str]] = None,
) -> list[OpenAlexPaperSummary]:
    """Get papers referenced by a given paper (backward citations).

    Useful for understanding foundational work and context.

    Returns lean per-result projections (see get_paper_citations). For the
    full record on a specific reference, call get_paper_details(paper_id).

    Args:
        paper_id: OpenAlex ID or DOI
        limit: Maximum number of results (default: 50)
        fields: Optional list of heavy fields to additionally include per
            result. Accepted: 'abstract' (full text instead of snippet),
            'referenced_works' (full ID list), 'topics' (full topic dicts),
            'primary_location', 'open_access'. Opting into 'referenced_works'
            or 'abstract' on large result sets may exceed the MCP token
            cap — request only what you need.
    """
    return await _get_referenced_works(paper_id, limit, fields=fields)


@mcp.tool(annotations=READ_ONLY_ANNOTATIONS)
async def search_openalex_author(
    author_name: str,
    limit: int = 50,
    year_from: Optional[int] = None,
    fields: Optional[list[str]] = None,
) -> list[OpenAlexPaperSummary]:
    """Search for papers by author using OpenAlex API - discovers NEW papers beyond your Zotero library.

    This tool searches the OpenAlex database (240M+ papers) for works by a specific author.
    It does NOT search your personal Zotero library. To search YOUR library, use the
    main 'search' tool with the author parameter instead.

    Uses two-step lookup: finds author in OpenAlex, then retrieves their papers.
    Returns lean per-result projections (see get_paper_citations). For the
    full record on a specific paper, call get_paper_details(paper_id).

    Args:
        author_name: Author name to search for (e.g., "Geoffrey Hinton")
        limit: Maximum number of papers to return (default: 50)
        year_from: Filter papers from this year onwards (optional)
        fields: Optional list of heavy fields to additionally include per
            result. Accepted: 'abstract' (full text instead of snippet),
            'referenced_works' (full ID list), 'topics' (full topic dicts),
            'primary_location', 'open_access'. Opting into 'referenced_works'
            or 'abstract' on large result sets may exceed the MCP token
            cap — request only what you need.

    Examples:
        search_openalex_author("Yann LeCun", limit=25, year_from=2020)
    """
    return await _search_openalex_author(author_name, limit, year_from, fields=fields)


@mcp.tool(annotations=READ_ONLY_ANNOTATIONS)
async def search_library_by_author(
    author_name: str,
    n_results: int = 20,
    fuzzy_threshold: int = 70,
) -> AuthorSearchOutput:
    """Search for papers by author in YOUR Zotero library using fuzzy name matching.

    This tool searches your personal Zotero library collection for papers by a specific
    author. It uses fuzzy matching to handle name variations, typos, and different
    name formats (e.g., "Smith, J." vs "John Smith").

    This is NOT an OpenAlex search - it only searches papers you already have in your
    library. To discover new papers by an author, use search_openalex_author instead.

    Args:
        author_name: Author name to search for (e.g., "Suzor", "Gillespie")
        n_results: Maximum number of results to return (default: 20)
        fuzzy_threshold: Minimum match score 0-100 (default: 70, higher = stricter)

    Returns:
        Dictionary with search results including papers by the specified author

    Examples:
        search_library_by_author("Suzor")
        search_library_by_author("Gillespie", n_results=10, fuzzy_threshold=80)
    """
    # Check if ChromaDB is ready
    if error_response := _check_chromadb_ready():
        raise ToolError(error_response["error"])

    try:
        from zotmcp.search_utils import get_metadata_field

        coll = get_collection()

        # Use fuzzy author search from enhanced_search
        results = await fuzzy_author_search(
            collection=coll,
            author_name=author_name,
            n_results=n_results,
            fuzzy_threshold=fuzzy_threshold,
        )

        # Format results with authors field included
        formatted_results = []
        for result in results:
            formatted = _format_search_result(result)
            # Add authors field from metadata
            authors = get_metadata_field(result.metadata, "creators")
            if authors:
                formatted["authors"] = authors
            formatted_results.append(formatted)

        return {
            "author_query": author_name,
            "total_results": len(formatted_results),
            "results": formatted_results,
        }

    except ToolError:
        raise
    except Exception as e:
        logger.error(f"Library author search error: {e}", exc_info=True)
        raise ToolError(str(e)) from e


@mcp.tool(annotations=READ_ONLY_ANNOTATIONS)
async def get_paper_details(paper_id: str) -> OpenAlexPaperDetails:
    """Get detailed information about a specific paper.

    Args:
        paper_id: OpenAlex ID or DOI

    Returns:
        Paper dictionary with full details
    """
    result = await _get_paper_details(paper_id)
    if not result:
        raise ToolError("Paper not found")
    return result


def _format_search_result(result: SearchResult, include_excerpt: bool = False) -> dict:
    """Format a SearchResult object for MCP tool output.

    Args:
        result: SearchResult object
        include_excerpt: Include the PDF/document text excerpt (default: False).
            Off by default because excerpts are typically 2-4 KB each; callers doing
            dedupe / library lookup only need identifiers + scores.

    Returns:
        Dictionary with formatted result
    """
    from zotmcp.search_utils import get_metadata_field

    citation, doi_or_url, uri, zotero_key, citation_key, zotero_web_link = (
        extract_citation_metadata(result.metadata)
    )

    zotero_link = f"zotero://select/library/items/{zotero_key}" if zotero_key else None
    title = get_metadata_field(result.metadata, "title")

    output = {
        "title": title,
        "citation": citation,
        "doi_or_url": doi_or_url,
        "uri": uri,
        "zotero_key": zotero_key,
        "citation_key": citation_key,
        "zotero_link": zotero_link,
        "zotero_web_link": zotero_web_link,
    }

    if include_excerpt:
        output["excerpt"] = result.document if result.document else None

    # Add scores if available
    if result.similarity_score is not None:
        output["semantic_score"] = round(result.similarity_score, 3)
    if result.fuzzy_score is not None:
        output["fuzzy_score"] = round(result.fuzzy_score, 1)
    if result.combined_score is not None:
        output["combined_score"] = round(result.combined_score, 1)
    if result.match_field:
        output["matched_field"] = result.match_field

    return output


# ===== Enhanced Search MCP Tools =====
# Note: Enhanced search capabilities are now integrated into the main 'search' tool above


@mcp.tool(annotations=READ_ONLY_ANNOTATIONS)
async def search_by_doi(doi: str) -> DoiSearchOutput:
    """Search for an item by DOI (exact match).

    Args:
        doi: DOI to search for (with or without doi: prefix or URL)

    Returns:
        Dictionary with item metadata if found

    Examples:
        - search_by_doi("10.1038/nature12373")
        - search_by_doi("https://doi.org/10.1038/nature12373")
    """
    # Check if ChromaDB is ready
    if error_response := _check_chromadb_ready():
        raise ToolError(error_response["error"])

    try:
        coll = get_collection()
        metadata = await search_by_doi_async(coll, doi)

        if not metadata:
            raise ToolError(f"No item found with DOI: {doi}")

        # Extract citation info
        citation, doi_or_url, uri, zotero_key, citation_key, zotero_web_link = (
            extract_citation_metadata(metadata)
        )

        zotero_link = (
            f"zotero://select/library/items/{zotero_key}" if zotero_key else None
        )

        return {
            "citation": citation,
            "doi": doi_or_url,
            "uri": uri,
            "zotero_key": zotero_key,
            "citation_key": citation_key,
            "zotero_link": zotero_link,
            "zotero_web_link": zotero_web_link,
        }

    except ToolError:
        raise
    except Exception as e:
        logger.error(f"DOI search error: {e}", exc_info=True)
        raise ToolError(str(e)) from e


@mcp.tool(annotations=READ_ONLY_ANNOTATIONS)
async def search_by_citation_key(citation_key: str) -> CitationKeySearchOutput:
    """Search for an item by BetterBibTeX citation key (exact match).

    Args:
        citation_key: BetterBibTeX citation key (e.g., "smith2020machine")

    Returns:
        Dictionary with item metadata if found
    """
    # Check if ChromaDB is ready
    if error_response := _check_chromadb_ready():
        raise ToolError(error_response["error"])

    try:
        coll = get_collection()
        metadata = await search_by_citation_key_async(coll, citation_key)

        if not metadata:
            raise ToolError(f"No item found with citation key: {citation_key}")

        citation, doi_or_url, uri, zotero_key, cit_key, zotero_web_link = (
            extract_citation_metadata(metadata)
        )

        zotero_link = (
            f"zotero://select/library/items/{zotero_key}" if zotero_key else None
        )

        return {
            "citation": citation,
            "citation_key": cit_key,
            "doi_or_url": doi_or_url,
            "uri": uri,
            "zotero_key": zotero_key,
            "zotero_link": zotero_link,
            "zotero_web_link": zotero_web_link,
        }

    except ToolError:
        raise
    except Exception as e:
        logger.error(f"Citation key search error: {e}", exc_info=True)
        raise ToolError(str(e)) from e


# ── Write tools (Zotero write API) ────────────────────────────────────────────
# These tools require ZOTERO_API_KEY and ZOTERO_LIBRARY_ID env vars.
# If env vars are missing the tools return a structured error — no crash.


def _get_writer():
    """Instantiate ZoteroWriter from env vars, or raise ValueError if missing."""
    from zotmcp.zotero_write import ZoteroWriter

    return ZoteroWriter()


@mcp.tool(annotations=WRITE_ANNOTATIONS)
async def create_item(
    item_type: str,
    title: str,
    creators: list[dict],
    year: Optional[str] = None,
    doi: Optional[str] = None,
    url: Optional[str] = None,
    abstract: Optional[str] = None,
    publication_title: Optional[str] = None,
    extra: Optional[str] = None,
    collection_key: Optional[str] = None,
    incoming_tag: Optional[str] = None,
    dedupe: bool = True,
    volume: Optional[str] = None,
    issue: Optional[str] = None,
    pages: Optional[str] = None,
    publisher: Optional[str] = None,
    isbn: Optional[str] = None,
    edition: Optional[str] = None,
    place: Optional[str] = None,
    fields: Optional[dict] = None,
    tags: Optional[list[str]] = None,
    set_citation_key: bool = True,
) -> CreateItemOutput:
    """Create a new item in the Zotero library, unless it is already there.

    With dedupe=True (default) the reference is first matched against the library
    by DOI (including DOIs held in Extra), ISBN, title + first author + year, or
    URL, so items with no DOI are matched too. Fail-safe: a confident match returns
    the existing item untouched (nothing created, nothing modified, no tag added);
    a fuzzy match creates a NEW item tagged ``zotmcp-review/possible-duplicate``
    with the candidate keys in its Extra; a lookup that cannot complete (timeout) is
    an error, never a create. The new item gets a native citationKey and is read
    back from the API before returning.

    incoming_tag marks agent-added items for reversible batch deletion.

    Args:
        item_type: Zotero item type (e.g. "journalArticle", "preprint", "book").
        title: Item title.
        creators: List of creator dicts:
            [{"firstName": "...", "lastName": "...", "creatorType": "author"}]
        year: Publication year or date string.
        doi: DOI (bare or with URL prefix).
        url: Resource URL.
        abstract: Abstract text.
        publication_title: Journal or book title.
        extra: Extra field content (e.g. "arXiv:2605.29800").
        collection_key: Zotero collection key to add the item to.
        incoming_tag: Optional tag to mark this as agent-ingested (e.g. "ingested").
        dedupe: If True (default), run the fail-safe matcher before creating.
        volume, issue, pages, publisher, isbn, edition, place: structured fields.
        fields: any other Zotero field by its Zotero name (e.g. {"ISSN": "..."}). A
            field the item type does not have is kept as a "name: value" line in
            Extra and listed in ``fields_in_extra``.
        tags: further tags for the new item.
        set_citation_key: set a native citationKey (lower-case first-author surname
            + three title words + year) on the new item.

    Returns:
        {"item_key", "created", "existing_key", "matched_by", "match", "citation_key",
         "item" (read back from the API), "read_back_mismatches", "fields_in_extra"}

    Requires ZOTERO_API_KEY and ZOTERO_LIBRARY_ID env vars.
    """
    try:
        loop = asyncio.get_event_loop()
        writer = await loop.run_in_executor(None, _get_writer)
    except ValueError as e:
        raise ToolError(str(e)) from e

    metadata: dict = {"title": title, "creators": creators}
    if year:
        metadata["date"] = year
    if doi:
        metadata["doi"] = doi
    if url:
        metadata["url"] = url
    if abstract:
        metadata["abstractNote"] = abstract
    if publication_title:
        metadata["publicationTitle"] = publication_title
    if extra:
        metadata["extra"] = extra
    structured = {
        "volume": volume,
        "issue": issue,
        "pages": pages,
        "publisher": publisher,
        "ISBN": isbn,
        "edition": edition,
        "place": place,
    }
    all_fields = {**(fields or {}), **{k: v for k, v in structured.items() if v}}
    if all_fields:
        metadata["fields"] = all_fields

    try:
        return await asyncio.get_event_loop().run_in_executor(
            None,
            lambda: writer.create_item(
                item_type=item_type,
                metadata=metadata,
                collection_key=collection_key,
                dedupe_by="match" if dedupe else "none",
                incoming_tag=incoming_tag,
                tags=tags,
                set_citation_key=set_citation_key,
            ),
        )
    except Exception as e:
        raise ToolError(str(e)) from e


@mcp.tool(annotations=WRITE_ANNOTATIONS)
async def update_item(
    item_key: str,
    title: Optional[str] = None,
    creators: Optional[list[dict]] = None,
    year: Optional[str] = None,
    doi: Optional[str] = None,
    url: Optional[str] = None,
    abstract: Optional[str] = None,
    publication_title: Optional[str] = None,
    extra: Optional[str] = None,
    citation_key: Optional[str] = None,
    volume: Optional[str] = None,
    issue: Optional[str] = None,
    pages: Optional[str] = None,
    publisher: Optional[str] = None,
    isbn: Optional[str] = None,
    edition: Optional[str] = None,
    place: Optional[str] = None,
    fields: Optional[dict] = None,
    add_tags: Optional[list[str]] = None,
    tags: Optional[list[str]] = None,
    add_collections: Optional[list[str]] = None,
    collections: Optional[list[str]] = None,
    version: Optional[int] = None,
) -> UpdateItemOutput:
    """Update fields, tags, or collections on an existing Zotero item non-destructively.

    Existing ``tags`` and ``collections`` are preserved untouched unless
    explicitly updated via ``add_tags`` / ``tags`` or ``add_collections`` /
    ``collections``. Never deletes or merges items.

    Args:
        item_key: Zotero item key to update.
        title: New item title.
        creators: Replacement creator dicts ([{"firstName", "lastName", "creatorType"}]).
        year: Publication year or date string (sets Zotero ``date``).
        doi: DOI (sets Zotero ``DOI``).
        url: Resource URL.
        abstract: Abstract text (sets Zotero ``abstractNote``).
        publication_title: Journal or book title (sets ``publicationTitle``).
        extra: Extra field content.
        citation_key: Native BetterBibTeX ``citationKey``.
        volume, issue, pages, publisher, isbn, edition, place: Structured fields.
        fields: Additional Zotero item fields by Zotero field name (must not
            include ``tags``, ``collections``, ``deleted``, ``key``, or ``version``).
        add_tags: Tags to append without removing existing tags.
        tags: Explicit replacement list of tag names (mutually exclusive with
            ``add_tags``).
        add_collections: Collection keys to append without removing existing ones.
        collections: Explicit replacement list of collection keys (mutually
            exclusive with ``add_collections``).
        version: Optional optimistic lock; returns ``error: "version_conflict"``
            with the current ``new_version`` if the server version differs.

    Returns:
        {"ok": bool, "item_key": str, "new_version": int, "error"?: str, "item"?: dict}

    Requires ZOTERO_API_KEY and ZOTERO_LIBRARY_ID env vars.
    """
    if fields and ("tags" in fields or "collections" in fields):
        raise ToolError(
            "Pass tags/collections via add_tags/tags or add_collections/collections, not fields"
        )

    patch: dict = dict(fields or {})
    named_fields = {
        "title": title,
        "creators": creators,
        "date": year,
        "DOI": doi,
        "url": url,
        "abstractNote": abstract,
        "publicationTitle": publication_title,
        "extra": extra,
        "citationKey": citation_key,
        "volume": volume,
        "issue": issue,
        "pages": pages,
        "publisher": publisher,
        "ISBN": isbn,
        "edition": edition,
        "place": place,
    }
    for k, v in named_fields.items():
        if v is not None:
            patch[k] = v

    try:
        writer = await asyncio.get_event_loop().run_in_executor(None, _get_writer)
    except ValueError as e:
        raise ToolError(str(e)) from e

    try:
        return await asyncio.get_event_loop().run_in_executor(
            None,
            lambda: writer.update_item(
                item_key=item_key,
                patch=patch,
                version=version,
                add_tags=add_tags,
                tags=tags,
                add_collections=add_collections,
                collections=collections,
            ),
        )
    except Exception as e:
        raise ToolError(f"{e} (item_key={item_key})") from e


@mcp.tool(annotations=READ_ONLY_ANNOTATIONS)
async def get_item_live(item_key: str, full: bool = False) -> GetItemLiveOutput:
    """Read an item and its child attachments straight from the Zotero API.

    Unlike get_item/search (which read the local vector cache and cannot see items
    added since the last sync) this always reflects the library now. Use it to
    verify what create_item / import_attachment just wrote: citationKey, tags, and
    whether a child attachment is a stored file (linkMode imported_file) or a link.

    Args:
        item_key: Zotero item key.
        full: When True, return all Zotero fields on the item (including abstractNote,
            ISSN, journalAbbreviation, language, rights, accessDate, libraryCatalog,
            and full extra) rather than the compact summary.

    Returns:
        item summary (or full record when ``full=True``) plus "children":
        [{key, itemType, title, linkMode, contentType, filename, md5}].

    Requires ZOTERO_API_KEY and ZOTERO_LIBRARY_ID env vars.
    """
    try:
        writer = await asyncio.get_event_loop().run_in_executor(None, _get_writer)
    except ValueError as e:
        raise ToolError(str(e)) from e
    try:
        return await asyncio.get_event_loop().run_in_executor(
            None, lambda: writer.read_item(item_key, full=full)
        )
    except Exception as e:
        raise ToolError(f"{e} (item_key={item_key})") from e


@mcp.tool(annotations=READ_ONLY_ANNOTATIONS)
async def get_fulltext_live(attachment_key: str) -> GetFulltextLiveOutput:
    """Read an attachment's indexed full-text content and character/page counts from Zotero.

    Calls Zotero's ``/items/<attachment_key>/fulltext`` endpoint directly (not the
    local vector cache). Returns ``indexed: False`` when Zotero has no full-text
    index for the attachment (HTTP 404).

    Args:
        attachment_key: Zotero key of the attachment item (e.g. a child PDF key).

    Returns:
        {"attachment_key", "indexed", "content", "indexedChars", "totalChars",
         "indexedPages", "totalPages"}

    Requires ZOTERO_API_KEY and ZOTERO_LIBRARY_ID env vars.
    """
    try:
        writer = await asyncio.get_event_loop().run_in_executor(None, _get_writer)
    except ValueError as e:
        raise ToolError(str(e)) from e
    try:
        return await asyncio.get_event_loop().run_in_executor(
            None, lambda: writer.read_fulltext(attachment_key)
        )
    except Exception as e:
        raise ToolError(f"{e} (attachment_key={attachment_key})") from e


@mcp.tool(annotations=READ_ONLY_ANNOTATIONS)
async def find_items_live(
    tag: Optional[str] = None,
    query: Optional[str] = None,
    qmode: Optional[str] = None,
    item_type: Optional[str] = None,
    limit: int = 500,
) -> FindItemsLiveOutput:
    """List library items straight from the Zotero API, by tag and/or search.

    Unlike search (which reads the local vector cache and cannot see items added since
    its last sync) this reflects the library now. Use it to list everything carrying a
    tag (for example an ``incoming_tag`` batch) or to run Zotero's own search:
    ``qmode="everything"`` searches all fields AND the full text of stored PDFs, so a
    PDF stored by resolve_and_create is found by a phrase from its text.

    Args:
        tag: exact tag; items carrying it.
        query: search text.
        qmode: "titleCreatorYear" (default for a query) or "everything".
        item_type: restrict to a Zotero item type (e.g. "book").
        limit: most items to return (default and maximum 500).

    Returns:
        {"count", "truncated", "items": [{key, version, itemType, title, creators, date,
        DOI, citationKey, tags, ...}]}

    Requires ZOTERO_API_KEY and ZOTERO_LIBRARY_ID env vars.
    """
    try:
        writer = await asyncio.get_event_loop().run_in_executor(None, _get_writer)
    except ValueError as e:
        raise ToolError(str(e)) from e
    try:
        return await asyncio.get_event_loop().run_in_executor(
            None,
            lambda: writer.find_items(
                tag=tag,
                query=query,
                qmode=qmode,
                item_type=item_type,
                limit=limit,
            ),
        )
    except Exception as e:
        raise ToolError(str(e)) from e


@mcp.tool(annotations=READ_ONLY_ANNOTATIONS)
async def list_collections_live() -> ListCollectionsLiveOutput:
    """List all collections in the Zotero library straight from the Zotero API.

    Returns each collection's key, name, and ``parent_collection`` (None for
    top-level collections). Use this to discover collection keys for
    ``create_item``, ``resolve_and_create``, or ``update_item``.

    Returns:
        {"count": int, "collections": [{"key", "name", "parent_collection"}]}

    Requires ZOTERO_API_KEY and ZOTERO_LIBRARY_ID env vars.
    """
    try:
        writer = await asyncio.get_event_loop().run_in_executor(None, _get_writer)
    except ValueError as e:
        raise ToolError(str(e)) from e
    try:
        return await asyncio.get_event_loop().run_in_executor(
            None, writer.list_collections
        )
    except Exception as e:
        raise ToolError(f"Failed to list collections: {e}") from e


@mcp.tool(annotations=WRITE_IDEMPOTENT_ANNOTATIONS)
async def add_tags(item_key: str, tags: list[str]) -> AddTagsOutput:
    """Add tags to an existing Zotero item. Idempotent — skips tags already present.

    Args:
        item_key: Zotero item key.
        tags: List of tag strings to add.

    Returns:
        {"ok": bool, "tags_added": int, "tags_skipped": int}

    Requires ZOTERO_API_KEY and ZOTERO_LIBRARY_ID env vars.
    """
    try:
        writer = await asyncio.get_event_loop().run_in_executor(None, _get_writer)
    except ValueError as e:
        raise ToolError(str(e)) from e

    return await asyncio.get_event_loop().run_in_executor(
        None, lambda: writer.add_tags(item_key, tags)
    )


@mcp.tool(annotations=WRITE_IDEMPOTENT_ANNOTATIONS)
async def add_note(item_key: str, note_content: str) -> AddNoteOutput:
    """Add a note to a Zotero item. Converts plain text to HTML.

    Checks for an exact duplicate note before creating — safe to call repeatedly.

    Args:
        item_key: Zotero item key.
        note_content: Plain text note content.

    Returns:
        {"note_key": str, "created": bool}

    Requires ZOTERO_API_KEY and ZOTERO_LIBRARY_ID env vars.
    """
    try:
        writer = await asyncio.get_event_loop().run_in_executor(None, _get_writer)
    except ValueError as e:
        raise ToolError(str(e)) from e

    # Convert plain text to minimal HTML, preserving newlines as line breaks
    note_html = (
        note_content.replace("&", "&amp;")
        .replace("<", "&lt;")
        .replace(">", "&gt;")
        .replace("\n", "<br />")
    )
    note_html = f"<p>{note_html}</p>"

    return await asyncio.get_event_loop().run_in_executor(
        None, lambda: writer.add_note(item_key, note_html)
    )


@mcp.tool(annotations=WRITE_ANNOTATIONS)
async def link_attachment(
    item_key: str, url: str, title: str = "PDF"
) -> LinkAttachmentOutput:
    """Link a URL as an attachment to a Zotero item (linked URL type, no upload).

    Args:
        item_key: Zotero item key.
        url: URL to link.
        title: Display title for the attachment.

    Returns:
        {"attachment_key": str}

    Requires ZOTERO_API_KEY and ZOTERO_LIBRARY_ID env vars.
    """
    try:
        writer = await asyncio.get_event_loop().run_in_executor(None, _get_writer)
    except ValueError as e:
        raise ToolError(str(e)) from e

    return await asyncio.get_event_loop().run_in_executor(
        None, lambda: writer.add_attachment_from_url(item_key, url, title)
    )


@mcp.tool(annotations=WRITE_IDEMPOTENT_ANNOTATIONS)
async def import_attachment(
    item_key: str,
    url: str,
    title: str = "Full Text PDF",
    index_fulltext: bool = True,
) -> ImportAttachmentOutput:
    """Download a PDF and upload it as a STORED (imported_file) attachment.

    Unlike link_attachment (which only stores a URL link), this uploads the actual
    file bytes so Zotero text-extracts the PDF and (when ``index_fulltext=True``,
    the default) writes extracted text to Zotero's full-text endpoint for immediate
    ``qmode="everything"`` search before the next vectorization sync.

    Idempotent: a stored attachment with the same title is not re-uploaded.

    Args:
        item_key: Zotero item key (the parent item).
        url: URL of the PDF (arXiv / Unpaywall / Semantic Scholar / publisher).
        title: Display title for the attachment.
        index_fulltext: If True (default), send extracted PDF text to Zotero's
            fulltext endpoint on new uploads and surface status in ``fulltext``.

    Returns:
        {"attachment_key": str, "created": bool, "stored": True,
         "bytes": int | None, "content_type": "application/pdf",
         "fulltext": dict | None}

    Requires ZOTERO_API_KEY and ZOTERO_LIBRARY_ID env vars.
    """
    try:
        writer = await asyncio.get_event_loop().run_in_executor(None, _get_writer)
    except ValueError as e:
        raise ToolError(str(e)) from e

    try:
        res = await asyncio.get_event_loop().run_in_executor(
            None,
            lambda: writer.add_stored_attachment_from_url(
                item_key, url, title, index_fulltext=index_fulltext
            ),
        )
        out = dict(res)
        out.setdefault("fulltext", None)
        return out
    except Exception as e:
        raise ToolError(f"{e} (item_key={item_key}, url={url})") from e


@mcp.tool(annotations=WRITE_IDEMPOTENT_ANNOTATIONS)
async def upload_attachment(
    item_key: str,
    path: str,
    title: Optional[str] = None,
    index_fulltext: bool = True,
) -> UploadAttachmentOutput:
    """Attach a local file at ``path`` to an existing Zotero item as a stored (imported_file) attachment.

    Takes a filesystem ``path`` inside the server's configured upload folder
    (``/uploads`` by default, configurable via ``ZOTMCP_UPLOAD_DIR``) — NOT file
    bytes or base64 content. Any path that resolves outside that folder (including
    ``..`` traversal and symlinks pointing outside) is refused.

    Before uploading, validates that the file is inside the upload folder, exists,
    is readable, and (for ``.pdf`` files) starts with ``%PDF-`` magic bytes; refuses
    unknown item keys and verifies by reading back that the attachment exists on
    the item. When ``index_fulltext=True`` (the default) and a new PDF is uploaded,
    extracted text is sent to Zotero's full-text endpoint and reported in ``fulltext``.

    Idempotent: a stored attachment with the same title, content type, and MD5
    hash is not re-uploaded; a different file under an existing title is refused.

    Args:
        item_key: Zotero item key of an existing parent item.
        path: Filesystem path inside the configured upload folder (``/uploads``
            by default, or ``ZOTMCP_UPLOAD_DIR``) — not file bytes.
        title: Display title for the attachment (defaults to ``"Full Text PDF"`` for
            PDFs or the file's basename for other file types).
        index_fulltext: If True (default), send extracted PDF text to Zotero's
            fulltext endpoint on new PDF uploads and surface status in ``fulltext``.

    Returns:
        {"attachment_key": str, "created": bool, "stored": True, "verified": True,
         "bytes": int | None, "content_type": str, "fulltext": dict | None}

    Requires ZOTERO_API_KEY and ZOTERO_LIBRARY_ID env vars.
    """
    try:
        writer = await asyncio.get_event_loop().run_in_executor(None, _get_writer)
    except ValueError as e:
        raise ToolError(str(e)) from e

    try:
        res = await asyncio.get_event_loop().run_in_executor(
            None,
            lambda: writer.add_stored_attachment_from_path(
                item_key, path, title=title, index_fulltext=index_fulltext
            ),
        )
        out = dict(res)
        out.setdefault("fulltext", None)
        return out
    except Exception as e:
        raise ToolError(f"{e} (item_key={item_key}, path={path})") from e


@mcp.tool(annotations=WRITE_ANNOTATIONS)
async def resolve_and_create(
    identifier: str,
    incoming_tag: str = "ingested",
    collection_key: Optional[str] = None,
    store_pdf: bool = True,
    expect_title: Optional[str] = None,
    expect_author: Optional[str] = None,
) -> ResolveAndCreateOutput:
    """One-shot: resolve a reference to metadata (+ a free PDF), match it against the
    library, and create the Zotero item only if it is not already there.

    ``identifier`` may be a DOI, an arXiv id, an ISBN, a web URL, or a free-text
    journal-article citation. Sources, tried in order and skipped (not faked) when
    they fail:
      - arXiv id  -> arXiv API (always has a PDF)
      - DOI       -> Crossref + Unpaywall + OpenAlex + Semantic Scholar, merged with
                     translation-server (volume, issue, pages, publisher, ISSN).
                     Date rule: ``published-print`` (issue date) is used as ``date``
                     (falling back to ``published-online``, then ``published``), and
                     ``citationKey``'s year follows from that choice; when
                     ``published-print`` is used and ``published-online`` is also
                     present, the online-first date is recorded in ``Extra`` as
                     ``Original Date: YYYY-MM-DD``.
      - ISBN      -> translation-server, Open Library and Crossref. The work is taken
                     only when the sources confirm it: translation-server's record if no
                     other source contradicts it, or two sources that agree. A lone
                     Open Library record, or sources that disagree, create NOTHING: the
                     result is ``status: "needs_review"`` with the ``candidates`` each
                     source gave. ``expect_title`` / ``expect_author`` name the work the
                     ISBN should be; a record is then accepted only if it matches them.
      - URL       -> translation-server (Zotero's site translators)
      - citation  -> parsed (AGLC/OSCOLA, Bluebook, Harvard), then Crossref, OpenAlex
                     and Semantic Scholar title search; a hit is accepted only when
                     title, first author, year and journal all agree. If no source
                     confirms it the record is built from the citation text and tagged
                     ``zotmcp-review/citation-only``.

    The matcher then runs (see create_item): existing item fields/tags are never
    modified or deleted; a fuzzy match creates a new item tagged
    ``zotmcp-review/possible-duplicate``. When a confident match already exists
    and ``store_pdf=True``, resolve_and_create inspects its children: if it already
    has a stored PDF attachment (``imported_file`` / ``imported_url``), it skips
    cleanly with ``pdf_attachment: "skipped_existing_item"``; if it lacks a stored
    PDF, it tries OA PDF locations additively (``index_fulltext=True``) or falls
    back to ``linked_url`` with ``status: "partial"`` without altering or deleting
    existing attachments.

    If ZOTERO_API_KEY/ZOTERO_LIBRARY_ID are not set, returns resolution metadata
    only (no Zotero write) — useful for testing the pipeline.

    When store_pdf=True (default) and OA PDF locations are found (for a new item
    or an existing item lacking a stored PDF),
    every open-access location from Unpaywall, OpenAlex (``locations[]``), and
    Semantic Scholar is tried in order to upload the PDF bytes as a STORED
    (imported_file) attachment so Zotero text-extracts it. If all locations fail,
    it falls back to a linked_url attachment (not full-text searchable), sets
    ``status: "partial"``, and records an explicit warning in ``notes`` with the
    cause, the locations tried, and a notice that the item will not be full-text
    indexed (so the caller can hand a manually downloaded file to
    ``upload_attachment``); store_pdf=False forces the linked_url path on new
    items and leaves existing items untouched.

    Note on ``verified``: ``verified`` (and ``metadata_verified``) indicates ONLY
    that the bibliographic metadata was confirmed by an external source; it does
    NOT mean a full-text PDF was downloaded or indexed. Check ``status`` (``"ok"``
    vs ``"partial"``) and ``pdf_attachment`` for PDF status.

    Args:
        identifier: DOI, arXiv id, ISBN, URL, or citation text.
        incoming_tag: Tag for the created item (default: "ingested", for reversible batch deletion).
        collection_key: Optional Zotero collection key.
        store_pdf: If True (default), upload PDF bytes as a stored attachment.
        expect_title, expect_author: for an ISBN, the title / first-author surname the
            work should have; a source record is accepted only if it matches.

    Returns:
        {"status" ("ok", "partial", or "needs_review"), "item_key", "created",
         "existing_key", "matched_by", "pdf_url", "pdf_source", "title",
         "pdf_attachment" ("stored", "linked", "skipped_existing_item" or "none"),
         "pdf_attachment_error", "pdf_attempts", "sources", "verified",
         "metadata_verified", "citation_key", "item", "review_keys", "notes"}

    Requires ZOTERO_API_KEY and ZOTERO_LIBRARY_ID env vars for Zotero write.
    """
    from zotmcp.reference_resolver import (
        NotConfirmed,
        ResolutionError,
        resolve_reference,
    )
    from zotmcp.zotero_write import is_stored_pdf_attachment

    try:
        ref = await resolve_reference(
            identifier, expect_title=expect_title, expect_author=expect_author
        )
    except NotConfirmed as e:
        return {
            "item_key": None,
            "created": False,
            "status": "needs_review",
            "verified": False,
            "error": str(e),
            "candidates": e.candidates,
            "notes": e.notes,
            "identifier": identifier,
        }
    except ResolutionError as e:
        raise ToolError(
            f"Failed to resolve {identifier!r}: {e} | {'; '.join(e.notes)}"
        ) from e
    except Exception as e:
        raise ToolError(f"Failed to resolve {identifier!r}: {e}") from e

    try:
        writer = await asyncio.get_event_loop().run_in_executor(None, _get_writer)
    except ValueError as e:
        # No credentials: return the resolution only
        return {
            "error": str(e),
            "title": ref.metadata.get("title"),
            "item_type": ref.item_type,
            "authors": [
                " ".join(
                    filter(
                        None, [c.get("firstName"), c.get("lastName") or c.get("name")]
                    )
                )
                for c in ref.metadata.get("creators", [])
            ],
            "year": (ref.metadata.get("date") or "")[:4] or None,
            "doi": ref.metadata.get("doi"),
            "metadata": ref.metadata,
            "pdf_url": ref.pdf_url,
            "pdf_source": ref.pdf_source,
            "sources": ref.sources,
            "verified": ref.verified,
            "notes": ref.notes,
            "identifier": identifier,
            "resolved": True,
        }

    try:
        result = await asyncio.get_event_loop().run_in_executor(
            None,
            lambda: writer.create_item(
                item_type=ref.item_type,
                metadata=ref.metadata,
                collection_key=collection_key,
                dedupe_by="match",
                incoming_tag=incoming_tag,
                tags=ref.tags,
            ),
        )
    except Exception as e:
        raise ToolError(f"Failed to create item for {identifier!r}: {e}") from e

    item_key = result["item_key"]

    # Attach PDF if available. For existing items when store_pdf=True, skip if
    # a stored PDF (imported_file/imported_url) is already attached; otherwise try
    # every OA PDF location additively without modifying/deleting existing items
    # or attachments. Fall back to linked_url if all fail and report `status: "partial"`.
    locations = list(getattr(ref, "pdf_locations", None) or [])
    if ref.pdf_url and not any(loc.get("url") == ref.pdf_url for loc in locations):
        locations.insert(0, {"url": ref.pdf_url, "source": ref.pdf_source})

    pdf_attachment = "none"
    attachment_error = None
    fulltext = None
    pdf_attempts: list[dict] = []
    stored_url = ref.pdf_url
    stored_source = ref.pdf_source
    notes = list(ref.notes)

    existing_children: list[dict] = []
    skip_existing_attachment = False
    attempted_pdf_storage = False
    loop = asyncio.get_event_loop()

    if locations and not result["created"]:
        if not store_pdf:
            skip_existing_attachment = True
            pdf_attachment = "skipped_existing_item"
        else:
            try:
                existing_record = await loop.run_in_executor(
                    None, lambda: writer.read_item(item_key)
                )
            except Exception as e:
                raise ToolError(
                    f"Failed to inspect existing item {item_key} attachments: {e}"
                ) from e
            if isinstance(existing_record, dict):
                existing_children = list(existing_record.get("children") or [])
            if any(is_stored_pdf_attachment(c) for c in existing_children):
                skip_existing_attachment = True
                pdf_attachment = "skipped_existing_item"

    if locations and not skip_existing_attachment:
        if store_pdf:
            attempted_pdf_storage = True
            for loc in locations:
                loc_url = loc["url"]
                loc_src = loc.get("source")
                try:
                    stored = await loop.run_in_executor(
                        None,
                        lambda u=loc_url: writer.add_stored_attachment_from_url(
                            item_key, u, "Full Text PDF", index_fulltext=True
                        ),
                    )
                    pdf_attachment = "stored"
                    attachment_error = None
                    fulltext = (stored or {}).get("fulltext")
                    stored_url = loc_url
                    stored_source = loc_src
                    pdf_attempts.append(
                        {"url": loc_url, "source": loc_src, "status": "stored"}
                    )
                    break
                except Exception as e:
                    err_msg = str(e)
                    attachment_error = err_msg
                    pdf_attempts.append(
                        {
                            "url": loc_url,
                            "source": loc_src,
                            "status": "failed",
                            "error": err_msg,
                        }
                    )
                    logger.warning(
                        f"Stored PDF attachment failed for {item_key} from {loc_url}: {e}"
                    )
        if pdf_attachment != "stored":
            link_url = ref.pdf_url or locations[0]["url"]
            already_linked = any(
                isinstance(c, dict)
                and c.get("itemType") == "attachment"
                and c.get("linkMode") == "linked_url"
                and c.get("url") == link_url
                for c in existing_children
            )
            if already_linked:
                pdf_attachment = "linked"
            else:
                try:
                    await loop.run_in_executor(
                        None,
                        lambda u=link_url: writer.add_attachment_from_url(
                            item_key, u, "PDF"
                        ),
                    )
                    pdf_attachment = "linked"
                except Exception as e:
                    logger.warning(f"Failed to link PDF attachment for {item_key}: {e}")

    if attempted_pdf_storage and pdf_attachment != "stored":
        status = "partial"
        tried_summary = "; ".join(
            f"{a.get('source') or 'unknown'}: {a['url']} ({a.get('error') or a['status']})"
            for a in pdf_attempts
        )
        notes.append(
            f"WARNING: PDF storage failed (status: partial, pdf_attachment: {pdf_attachment}). "
            f"Cause: {attachment_error or 'unknown error'}. "
            "This item will not be full-text indexed. "
            f"Open locations tried: {tried_summary}. "
            f"Pass a manually downloaded PDF to upload_attachment (pdf_url: {ref.pdf_url or locations[0]['url']})."
        )
    else:
        status = "ok"

    return {
        "status": status,
        "item_key": item_key,
        "created": result["created"],
        "existing_key": result["existing_key"],
        "matched_by": result.get("matched_by"),
        "pdf_url": stored_url,
        "pdf_source": stored_source,
        "title": ref.metadata.get("title"),
        "pdf_attachment": pdf_attachment,
        "pdf_attachment_error": attachment_error,
        "pdf_attempts": pdf_attempts,
        "fulltext": fulltext,
        "sources": ref.sources,
        "verified": ref.verified,
        "metadata_verified": ref.verified,
        "citation_key": result.get("citation_key"),
        "item": result.get("item"),
        "review_keys": result.get("review_keys"),
        "notes": notes,
    }


@mcp.prompt()
def literature_review(question: str, context: str = ""):
    """Academic literature review with systematic search and citation synthesis.

    Use this prompt for research questions that require:
    - Comprehensive literature search across academic sources
    - Evaluation of source quality, recency, and authority
    - Synthesis of findings with proper academic citations

    Args:
        question: The research question or topic to investigate
        context: Optional additional context, constraints, or guidance
    """
    context_section = f"\n**Additional Context**: {context}\n" if context else ""

    return f"""# Academic Literature Review: {question}
{context_section}
## Phase 1: Multi-Angle Search Strategy

Academic literature requires systematic discovery. Run 3-5 searches with different approaches:

1. **Primary concept search**: Use the main keywords from your question
2. **Methodological angle**: Add terms like "systematic review", "meta-analysis", "empirical study"
3. **Theoretical angle**: Add framework or theory terms if relevant
4. **Author-based search**: If you find a key author, search their other works
5. **Citation chaining**: Use `get_similar_items` on highly relevant papers

**Search Parameters**:
- Start with `n_results=10` to get broad coverage
- Note similarity scores: > 0.7 = highly relevant, 0.5-0.7 = possibly relevant, < 0.5 = likely tangential

## Phase 2: Source Evaluation

For each result, evaluate:

### Recency
- Check publication year in the citation
- Prioritize recent work (last 5 years) unless doing historical analysis
- Note if field moves quickly (tech/social media) vs. slowly (legal theory)

### Authority
- **Peer-reviewed journals** > conference papers > books > reports
- Check if published in top-tier outlets for the field
- Look for citation counts if available
- Note author affiliations and expertise

### Relevance
- Read the excerpt carefully - does it directly address your question?
- Check if it's empirical research, theoretical, or commentary
- Note the geographic/cultural context if relevant

**Create a shortlist**: Select 5-10 most promising items based on recency, authority, and relevance.

## Phase 3: Iterative Refinement

Based on Phase 2 findings:

1. **Identify gaps**: What aspects of your question aren't covered?
2. **Extract new keywords**: What terminology do the best papers use?
3. **Run targeted searches**: Use the new keywords to find additional sources
4. **Use similar items**: For your top 2-3 papers, run `get_similar_items` to find related work

**Stopping criteria**: Stop when you've found 5-10 high-quality sources that collectively address your question, or when new searches stop yielding relevant results.

## Phase 4: Synthesis and Citation

Now synthesize your findings:

### Structure Your Response

**Summary** (2-3 sentences):
- What are the main findings across the literature?
- Is there consensus or debate?
- What are the key takeaways?

**Response** (detailed synthesis):
- Organize by themes or sub-questions
- Synthesize across sources - don't just list papers
- Note where sources agree or disagree
- Identify trends or evolution in thinking
- **CRITICAL**: Only include information found in search results - NEVER use general knowledge

**Literature List**:
For each source you cite, create a ZoteroReference with:
- **citation**: Full academic citation (Author, Year. Title. Journal/Publisher)
- **summary**: What specific finding from this source supports your synthesis
- **doi**: Include if available in the metadata
- **uri**: Include if DOI not available
- **item_key**: The Zotero key for reference

### Academic Citation Standards

- Citations must be **precise and complete**: Author(s), Year, Full Title, Journal/Publisher
- Each claim in your response should be backed by a source in the literature list
- If multiple sources support a claim, cite all of them
- If sources conflict, explicitly note the disagreement
- Direct quotes should be marked as such with page numbers if available

## Quality Checklist

Before finalizing, verify:
- [ ] Ran at least 3 different search queries?
- [ ] Evaluated at least 10 individual sources?
- [ ] Selected 5-10 high-quality sources for synthesis?
- [ ] Checked publication dates for recency?
- [ ] Prioritized peer-reviewed sources?
- [ ] Synthesized across sources (not just listing)?
- [ ] Every claim backed by a citation?
- [ ] All citations complete with author/year/title/outlet?
- [ ] Used ONLY information from search results?
- [ ] Included DOI/URI for each reference?

## Important Constraints

**NEVER use general knowledge**: Your synthesis must ONLY contain information present in the search results. If information is not available in the results, state that clearly.

**Filter garbled results**: Search results may sometimes be poorly formatted. Exclude illegible content and ensure all citations are clean and readable.

**Note limitations**: If you cannot find sufficient sources on a topic, explicitly state this. Better to acknowledge gaps than to speculate.

## Output Format

Your response should be structured as a ResearchResult with:
- `summary`: 2-3 sentence overview of main findings
- `response`: Detailed synthesis organized by themes
- `literature`: List of ZoteroReference objects for all cited sources
- `search_queries`: List of queries you used (optional but helpful)
"""


def resolve_transport() -> str:
    """Resolve the MCP transport from MCP_TRANSPORT (preferred) or MODE fallback."""
    mcp_transport = os.getenv("MCP_TRANSPORT", "").strip().lower()
    if mcp_transport:
        if mcp_transport in ("http", "streamable-http"):
            return "streamable-http"
        return mcp_transport

    mode = os.getenv("MODE", "").strip().lower()
    if mode in ("http", "streamable-http"):
        return "streamable-http"

    return "stdio"


@hydra.main(version_base="1.3", config_path="conf", config_name="mcp")
def main(cfg: DictConfig) -> None:
    """Entry point - loads config and runs async pipeline."""
    global conf
    conf = cfg

    configure_tracing()

    # Default to stdio for MCP; honor MCP_TRANSPORT or fall back to MODE
    transport = resolve_transport()
    logger.info(f"🔌 Starting FastMCP with transport: {transport}")
    if transport == "stdio":
        mcp.run()
    else:
        # stateless_http=True: each request gets a fresh transport, avoiding
        # session accumulation in StreamableHTTPSessionManager._server_instances.
        # Terminated sessions are never removed from that dict in stateful mode
        # (mcp library bug), causing a slow memory creep over days of operation.
        # These servers have no cross-request session state so stateless is safe.
        mcp.run(
            transport="streamable-http",
            host=os.getenv("MCP_HTTP_HOST", "0.0.0.0"),
            port=int(os.getenv("MCP_HTTP_PORT", "8024")),
            stateless_http=True,
        )
    logger.info("🏁 FastMCP run() completed")


if __name__ == "__main__":
    # This block executes if the script is run directly
    # Hydra's `@hydra.main` decorator handles parsing command-line arguments
    # and loading the configuration specified by `config_path` and `config_name`.

    main()
