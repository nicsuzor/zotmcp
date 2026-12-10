"""Pydantic models for Zotero library items, research results, and MCP tool outputs."""

from typing import Any, Optional
from pydantic import BaseModel, ConfigDict, Field


class ZoteroReference(BaseModel):
    """A reference to a Zotero library item with academic citation."""

    citation: str = Field(
        ...,
        description="Complete academic citation (author, year, title, journal/publisher)",
    )
    summary: str = Field(
        ..., description="Brief summary of the relevant finding from this source"
    )
    citation_key: Optional[str] = Field(
        None, description="BetterBibTeX citation key for use in plain text citations"
    )
    doi: Optional[str] = Field(None, description="DOI of the reference if available")
    uri: Optional[str] = Field(
        None, description="URI or URL of the reference if available"
    )
    item_key: Optional[str] = Field(
        None, description="Zotero item key for this reference"
    )

    def as_markdown(self) -> str:
        """Format reference as markdown."""
        parts = [f"**{self.citation}**"]

        if self.doi:
            parts.append(f"DOI: [{self.doi}](https://doi.org/{self.doi})")
        elif self.uri:
            parts.append(f"URL: {self.uri}")

        parts.append(f"\n{self.summary}")

        return "\n".join(parts)


class ResearchResult(BaseModel):
    """Result from a research query with literature references."""

    response: str = Field(
        ...,
        description="Synthesized response to the research question based on the literature",
    )
    summary: str = Field(..., description="2-3 sentence summary of the main findings")
    literature: list[ZoteroReference] = Field(
        default_factory=list,
        description="List of academic references supporting the response",
    )
    search_queries: Optional[list[str]] = Field(
        default=None, description="List of search queries used to find the literature"
    )

    def as_markdown(self) -> str:
        """Format research result as markdown."""
        parts = [
            "## Summary",
            self.summary,
            "",
            "## Response",
            self.response,
            "",
            "## References",
        ]

        if self.literature:
            for i, ref in enumerate(self.literature, 1):
                parts.append(f"\n### {i}. {ref.citation}")
                parts.append(ref.summary)
                if ref.doi:
                    parts.append(f"DOI: [{ref.doi}](https://doi.org/{ref.doi})")
                elif ref.uri:
                    parts.append(f"URL: {ref.uri}")
        else:
            parts.append("*No references found for this query.*")

        return "\n".join(parts)


class SearchResultItem(BaseModel):
    """Formatted Zotero search result item."""

    title: Optional[str] = None
    citation: str
    doi_or_url: Optional[str] = None
    uri: Optional[str] = None
    zotero_key: Optional[str] = None
    citation_key: Optional[str] = None
    zotero_link: Optional[str] = None
    zotero_web_link: Optional[str] = None
    excerpt: Optional[str] = None
    semantic_score: Optional[float] = None
    fuzzy_score: Optional[float] = None
    combined_score: Optional[float] = None
    matched_field: Optional[str] = None
    authors: Optional[Any] = None


class SearchOutput(BaseModel):
    """Output of the ``search`` tool."""

    query: str
    search_mode: str
    total_results: int
    results: list[SearchResultItem]


class AuthorSearchOutput(BaseModel):
    """Output of the ``search_library_by_author`` tool."""

    author_query: str
    total_results: int
    results: list[SearchResultItem]


class ItemOutput(BaseModel):
    """Output of the ``get_item`` tool."""

    citation: str
    title: Optional[str] = None
    item_type: Optional[str] = None
    doi: Optional[str] = None
    url: Optional[str] = None
    abstract: Optional[str] = None
    zotero_link: Optional[str] = None
    zotero_key: Optional[str] = None
    citation_key: Optional[str] = None
    zotero_web_link: Optional[str] = None
    full_text_preview: str
    full_text_file: str
    full_text_size_bytes: int
    chunk_count: int


class SimilarItem(BaseModel):
    """A single similar Zotero item."""

    item_key: str
    citation: str
    similarity: float
    doi_or_url: Optional[str] = None
    uri: Optional[str] = None
    zotero_key: Optional[str] = None
    citation_key: Optional[str] = None
    zotero_link: Optional[str] = None
    zotero_web_link: Optional[str] = None


class SimilarItemsOutput(BaseModel):
    """Output of the ``get_similar_items`` tool."""

    source_item: str
    similar_items: list[SimilarItem]


class VersionInfoOutput(BaseModel):
    """Output of the ``get_version_info`` tool."""

    zotmcp: str
    buttermilk: str
    fastmcp: str
    chromadb: str


class CollectionInfoOutput(BaseModel):
    """Output of the ``get_collection_info`` tool."""

    collection_name: str
    total_chunks: int
    estimated_unique_items: int
    sample_item_types: dict[str, int]
    embedding_model: str
    dimensions: int


class OpenAlexPaperSummary(BaseModel):
    """Lean OpenAlex paper summary (supports optional ``fields`` extras)."""

    model_config = ConfigDict(extra="allow")

    id: Optional[str] = None
    doi: Optional[str] = None
    title: Optional[str] = None
    year: Optional[int] = None
    cited_by_count: Optional[int] = None
    authors: Optional[list[str]] = None
    venue: Optional[str] = None
    is_oa: Optional[bool] = None
    has_oa_pdf: Optional[bool] = None
    topics: Optional[list[Any]] = None
    n_referenced_works: Optional[int] = None
    abstract_snippet: Optional[str] = None


class OpenAlexPaperDetails(BaseModel):
    """Full OpenAlex paper record."""

    model_config = ConfigDict(extra="allow")

    id: Optional[str] = None
    doi: Optional[str] = None
    title: Optional[str] = None
    publication_year: Optional[int] = None
    cited_by_count: Optional[int] = None
    abstract: Optional[str] = None


class DoiSearchOutput(BaseModel):
    """Output of the ``search_by_doi`` tool."""

    citation: str
    doi: Optional[str] = None
    uri: Optional[str] = None
    zotero_key: Optional[str] = None
    citation_key: Optional[str] = None
    zotero_link: Optional[str] = None
    zotero_web_link: Optional[str] = None


class CitationKeySearchOutput(BaseModel):
    """Output of the ``search_by_citation_key`` tool."""

    citation: str
    citation_key: Optional[str] = None
    doi_or_url: Optional[str] = None
    uri: Optional[str] = None
    zotero_key: Optional[str] = None
    zotero_link: Optional[str] = None
    zotero_web_link: Optional[str] = None


class CreateItemOutput(BaseModel):
    """Output of the ``create_item`` tool."""

    model_config = ConfigDict(extra="allow")

    item_key: Optional[str] = None
    created: Optional[bool] = None
    existing_key: Optional[str] = None
    matched_by: Optional[str] = None
    citation_key: Optional[str] = None
    review_keys: Optional[list[str]] = None
    item: Optional[dict] = None
    error: Optional[str] = None


class GetItemLiveOutput(BaseModel):
    """Output of the ``get_item_live`` tool (a record read back from the Zotero API)."""

    model_config = ConfigDict(extra="allow")

    key: Optional[str] = None
    version: Optional[int] = None
    itemType: Optional[str] = None
    title: Optional[str] = None
    citationKey: Optional[str] = None
    tags: Optional[list[str]] = None
    children: Optional[list[dict]] = None
    error: Optional[str] = None


class GetFulltextLiveOutput(BaseModel):
    """Output of the ``get_fulltext_live`` tool (attachment fulltext from the Zotero API)."""

    model_config = ConfigDict(extra="allow")

    attachment_key: str
    indexed: bool
    content: Optional[str] = None
    indexedChars: int
    totalChars: Optional[int] = None
    indexedPages: Optional[int] = None
    totalPages: Optional[int] = None


class FindItemsLiveOutput(BaseModel):
    """Output of the ``find_items_live`` tool."""

    model_config = ConfigDict(extra="allow")

    count: int
    truncated: bool = False
    items: list[dict]


class CollectionSummary(BaseModel):
    """Summary of a Zotero library collection."""

    key: str
    name: str
    parent_collection: Optional[str] = None


class ListCollectionsLiveOutput(BaseModel):
    """Output of the ``list_collections_live`` tool."""

    model_config = ConfigDict(extra="allow")

    count: int
    collections: list[CollectionSummary]


class UpdateItemOutput(BaseModel):
    """Output of the ``update_item`` tool."""

    model_config = ConfigDict(extra="allow")

    ok: bool
    item_key: str
    new_version: int
    error: Optional[str] = None
    item: Optional[dict] = None


class AddTagsOutput(BaseModel):
    """Output of the ``add_tags`` tool."""

    ok: bool
    tags_added: int
    tags_skipped: int


class AddNoteOutput(BaseModel):
    """Output of the ``add_note`` tool."""

    note_key: str
    created: bool


class LinkAttachmentOutput(BaseModel):
    """Output of the ``link_attachment`` tool."""

    attachment_key: str


class ImportAttachmentOutput(BaseModel):
    """Output of the ``import_attachment`` tool."""

    attachment_key: str
    created: bool
    stored: bool
    bytes: Optional[int] = None
    content_type: str
    fulltext: Optional[dict] = None


class UploadAttachmentOutput(BaseModel):
    """Output of the ``upload_attachment`` tool."""

    attachment_key: str
    created: bool
    stored: bool
    verified: bool
    bytes: Optional[int] = None
    content_type: str
    fulltext: Optional[dict] = None


class ResolveAndCreateOutput(BaseModel):
    """Output of the ``resolve_and_create`` tool."""

    model_config = ConfigDict(extra="allow")

    item_key: Optional[str] = None
    created: Optional[bool] = None
    existing_key: Optional[str] = None
    pdf_url: Optional[str] = None
    pdf_source: Optional[str] = None
    title: Optional[str] = None
    pdf_attachment: Optional[str] = None
    error: Optional[str] = None
    resolved: Optional[bool] = None
    matched_by: Optional[str] = None
    citation_key: Optional[str] = None
    item: Optional[dict] = None
    review_keys: Optional[list[str]] = None
    sources: Optional[list[str]] = None
    verified: Optional[bool] = None
    metadata_verified: Optional[bool] = None
    notes: Optional[list[str]] = None
    pdf_attachment_error: Optional[str] = None
    pdf_attempts: Optional[list[dict]] = None
    fulltext: Optional[dict] = None
    status: Optional[str] = None
    candidates: Optional[list[dict]] = None
