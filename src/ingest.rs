//! Scholarly metadata resolution, multi-catalogue concurrent fan-out, repo-first PDF
//! waterfall, Better BibTeX citation key collision checking, and Zotero write-back tools
//! (`ingest_work`, `attach_pdf`, `update_item`, `add_note`).

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use md5::{Digest as _, Md5};
use opentelemetry::Context;
use quick_xml::events::Event;
use quick_xml::Reader;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

use crate::chunker::{chunk_pages, ChunkConfig, ChunkMetadata};
use crate::config::{UpstreamConfig, ZoteroMode};
use crate::db::{
    effective_citation_key, extract_normalized_doi, fold_diacritics, normalize_doi, parse_year,
    sha256_hex, Database, FulltextRecord, ItemRecord, ItemSqlFilter, NoteRecord,
};
use crate::error::{Result, ZotError};
use crate::pdf::{extract_pdf_with_ocr_fallback, OcrProvider, DEFAULT_MIN_AVG_CHARS_PER_PAGE};
use crate::sync::{EmbedJob, EmbeddingQueue};
use crate::telemetry::TracedHttpClient;
use crate::vectors::VectorStore;
use crate::zotero::ZoteroClient;

/// Maximum downloadable or attachable PDF size (100 MiB).
pub const MAX_PDF_BYTES: usize = 100 * 1024 * 1024;

/// Tag applied when metadata succeeds but no downloadable PDF could be retrieved.
pub const PARTIAL_STATUS_TAG: &str = "zotmcp-status/partial";

/// Default tag applied to ingested works when `tags` is omitted or empty.
pub const DEFAULT_INGEST_TAG: &str = "ingested";

/// Default arXiv API base URL (overridable for hermetic tests).
pub const DEFAULT_ARXIV_BASE_URL: &str = "https://export.arxiv.org/api";

/// Green OA repository domains prioritized ahead of publisher WAFs.
const GREEN_OA_DOMAINS: &[&str] = &[
    "arxiv.org",
    "zenodo.org",
    "osf.io",
    "hal.science",
    "ncbi.nlm.nih.gov",
    "europepmc.org",
    "oapen.org",
    "doabooks.org",
    "courtlistener.com",
    "storage.courtlistener.com",
];

/// Publisher WAF domains deprioritized behind green OA repositories.
const PUBLISHER_WAF_DOMAINS: &[&str] = &[
    "elsevier.com",
    "sciencedirect.com",
    "wiley.com",
    "onlinelibrary.wiley.com",
    "tandfonline.com",
    "springer.com",
    "cambridge.org",
    "oup.com",
    "jstor.org",
    "heinonline.org",
    "ssrn.com",
    "sagepub.com",
    "ieee.org",
];

/// English stop words skipped during Better BibTeX `{Camel3}` title generation.
const ENGLISH_STOP_WORDS: &[&str] = &[
    "a", "an", "and", "any", "are", "as", "at", "be", "been", "being", "between", "both", "but",
    "by", "can", "could", "did", "do", "does", "during", "each", "for", "from", "had", "has",
    "have", "he", "her", "here", "hers", "him", "his", "how", "i", "if", "in", "into", "is", "it",
    "its", "just", "may", "might", "more", "most", "must", "my", "no", "nor", "not", "now", "of",
    "off", "on", "once", "only", "or", "other", "our", "out", "over", "own", "same", "shall",
    "she", "should", "since", "so", "some", "such", "than", "that", "the", "their", "them", "then",
    "there", "these", "they", "this", "those", "through", "to", "too", "under", "until", "up",
    "upon", "very", "was", "we", "were", "what", "when", "where", "which", "while", "who", "whom",
    "whose", "why", "will", "with", "within", "without", "would", "yet", "you", "your",
];

/// Metadata resolver client wired to configurable upstream base URLs.
#[derive(Clone, Debug)]
pub struct IngestResolver {
    pub upstream: UpstreamConfig,
    pub http: TracedHttpClient,
    pub arxiv_base_url: String,
}

/// Minimal resolved bibliographic metadata record (Crossref single-source helper).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedMetadata {
    pub source: String,
    pub doi: Option<String>,
    pub title: Option<String>,
    pub raw: Value,
}

/// Classified query input for `ingest_work`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryClassification {
    Doi {
        doi: String,
        arxiv_id: Option<String>,
    },
    Arxiv {
        arxiv_id: String,
        doi: String,
    },
    Isbn {
        isbn: String,
    },
    Url {
        url: String,
        doi: Option<String>,
        arxiv_id: Option<String>,
        is_courtlistener: bool,
    },
    Bibliographic {
        query: String,
    },
}

/// Structured Zotero creator entry with optional ORCID metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZoteroCreator {
    pub creator_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orcid: Option<String>,
}

impl ZoteroCreator {
    pub fn to_zotero_json(&self) -> Value {
        if let Some(name) = self
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            json!({
                "creatorType": self.creator_type,
                "name": name,
            })
        } else {
            json!({
                "creatorType": self.creator_type,
                "firstName": self.first_name.as_deref().unwrap_or(""),
                "lastName": self.last_name.as_deref().unwrap_or(""),
            })
        }
    }

    pub fn display_name(&self) -> String {
        if let Some(name) = self
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return name.to_string();
        }
        let first = self.first_name.as_deref().unwrap_or("").trim();
        let last = self.last_name.as_deref().unwrap_or("").trim();
        match (first.is_empty(), last.is_empty()) {
            (false, false) => format!("{first} {last}"),
            (true, false) => last.to_string(),
            (false, true) => first.to_string(),
            (true, true) => String::new(),
        }
    }

    pub fn surname_key(&self) -> String {
        if let Some(last) = self
            .last_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return fold_diacritics(last);
        }
        if let Some(name) = self
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return fold_diacritics(name);
        }
        String::new()
    }
}

/// Candidate OA or repository PDF URL with provenance and waterfall rank.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PdfCandidate {
    pub url: String,
    pub host_type: Option<String>,
    pub source: String,
    pub tier: u8,
}

/// Funder record extracted from scholarly registries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunderInfo {
    pub name: String,
    #[serde(default)]
    pub awards: Vec<String>,
}

/// Normalized multi-catalogue bibliographic record prior to Zotero write-back.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NormalizedWork {
    pub item_type: String,
    pub title: String,
    pub creators: Vec<ZoteroCreator>,
    pub date: Option<String>,
    pub published_print: Option<String>,
    pub published_online: Option<String>,
    pub year: Option<i32>,
    pub doi: Option<String>,
    pub isbn: Option<String>,
    pub arxiv_id: Option<String>,
    pub url: Option<String>,
    pub publisher_url: Option<String>,
    pub libkey_url: Option<String>,
    pub publication_title: Option<String>,
    pub journal_abbreviation: Option<String>,
    pub publisher: Option<String>,
    pub volume: Option<String>,
    pub issue: Option<String>,
    pub pages: Option<String>,
    pub abstract_note: Option<String>,
    pub funders: Vec<FunderInfo>,
    pub extra_lines: Vec<String>,
    pub case_name: Option<String>,
    pub court: Option<String>,
    pub docket_number: Option<String>,
    pub reporter: Option<String>,
    pub reporter_volume: Option<String>,
    pub first_page: Option<String>,
    pub pdf_candidates: Vec<PdfCandidate>,
    pub sources_matched: Vec<String>,
}

/// Request payload for `ingest_work`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IngestWorkRequest {
    pub query: Option<String>,
    pub doi: Option<String>,
    pub isbn: Option<String>,
    pub arxiv_id: Option<String>,
    pub url: Option<String>,
    pub title: Option<String>,
    #[serde(default)]
    pub authors: Vec<String>,
    pub year: Option<i32>,
    pub item_type: Option<String>,
    pub pdf_url: Option<String>,
    #[serde(default)]
    pub collection_keys: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(alias = "library")]
    pub profile: Option<String>,
    #[serde(default)]
    pub skip_pdf: bool,
}

/// Outcome returned by `ingest_work`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IngestWorkResult {
    pub item_key: String,
    pub citation_key: String,
    pub status: String,
    pub deduplicated: bool,
    pub attachment_key: Option<String>,
    pub title: String,
    pub doi: Option<String>,
    pub isbn: Option<String>,
    pub date: Option<String>,
    pub extra: Option<String>,
    pub collections: Vec<String>,
    pub tags: Vec<String>,
    pub publisher_url: Option<String>,
    pub libkey_url: Option<String>,
    pub sources_matched: Vec<String>,
    pub pdf_attempts: Vec<String>,
}

/// Request payload for `attach_pdf`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AttachPdfRequest {
    pub item_key: String,
    pub pdf_url: Option<String>,
    #[serde(alias = "file_path")]
    pub local_path: Option<String>,
    pub pdf_base64: Option<String>,
    pub filename: Option<String>,
    #[serde(alias = "library")]
    pub profile: Option<String>,
}

/// Outcome returned by `attach_pdf`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachPdfResult {
    pub item_key: String,
    pub attachment_key: String,
    pub deduplicated: bool,
    pub md5: String,
    pub status: String,
    pub indexed_pages: u32,
    pub total_pages: u32,
    pub indexed_chars: u64,
    pub chunks_created: usize,
    pub used_ocr: bool,
}

/// Request payload for `update_item`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateItemRequest {
    pub item_key: String,
    pub expected_version: Option<u64>,
    #[serde(default)]
    pub fields: Option<Map<String, Value>>,
    #[serde(default)]
    pub add_tags: Vec<String>,
    #[serde(default)]
    pub remove_tags: Vec<String>,
    #[serde(default)]
    pub add_collections: Vec<String>,
    #[serde(default)]
    pub remove_collections: Vec<String>,
    #[serde(alias = "library")]
    pub profile: Option<String>,
}

/// Outcome returned by `update_item`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateItemResult {
    pub item_key: String,
    pub updated: bool,
    pub version: u64,
    pub tags: Vec<String>,
    pub collections: Vec<String>,
}

/// Request payload for `add_note`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AddNoteRequest {
    #[serde(alias = "item_key")]
    pub parent_item_key: String,
    #[serde(alias = "note", alias = "markdown")]
    pub content: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(alias = "library")]
    pub profile: Option<String>,
}

/// Outcome returned by `add_note`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddNoteResult {
    pub parent_item_key: String,
    pub note_key: String,
    pub created: bool,
    pub deduplicated: bool,
    pub content_hash: String,
}

/// Shared runtime services required by ingestion & write-back operations.
#[derive(Clone)]
pub struct IngestServices<'a> {
    pub zotero: &'a ZoteroClient,
    pub db: &'a Database,
    pub vectors: &'a Arc<RwLock<VectorStore>>,
    pub embed_queue: &'a EmbeddingQueue,
    pub ocr: Option<&'a dyn OcrProvider>,
    pub resolver: &'a IngestResolver,
}

#[derive(Debug, Clone, Default)]
struct PartialSourceRecord {
    source: String,
    item_type: Option<String>,
    title: Option<String>,
    creators: Vec<ZoteroCreator>,
    published_print: Option<String>,
    published_online: Option<String>,
    published_other: Option<String>,
    doi: Option<String>,
    isbn: Option<String>,
    arxiv_id: Option<String>,
    url: Option<String>,
    publication_title: Option<String>,
    journal_abbreviation: Option<String>,
    publisher: Option<String>,
    volume: Option<String>,
    issue: Option<String>,
    pages: Option<String>,
    abstract_note: Option<String>,
    funders: Vec<FunderInfo>,
    extra_lines: Vec<String>,
    case_name: Option<String>,
    court: Option<String>,
    docket_number: Option<String>,
    reporter: Option<String>,
    reporter_volume: Option<String>,
    first_page: Option<String>,
    pdf_urls: Vec<(String, Option<String>)>,
}

impl IngestResolver {
    pub fn new(upstream: UpstreamConfig, http: TracedHttpClient) -> Self {
        let arxiv_base_url = std::env::var("ARXIV_BASE_URL")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_ARXIV_BASE_URL.to_string());
        Self {
            upstream,
            http,
            arxiv_base_url,
        }
    }

    pub fn with_arxiv_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.arxiv_base_url = base_url.into().trim_end_matches('/').to_string();
        self
    }

    /// Resolve a DOI via Crossref (`CROSSREF_BASE_URL/works/<doi>`).
    pub async fn resolve_crossref_doi(&self, doi: &str, cx: &Context) -> Result<ResolvedMetadata> {
        let base = self.upstream.crossref_base_url.trim_end_matches('/');
        let url = format!("{base}/works/{}", urlencoding::encode(doi.trim()));
        let req = self.http.request(reqwest::Method::GET, &url)?.build()?;
        let resp = self.http.execute(req, cx).await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ZotError::Upstream {
                status: status.as_u16(),
                message: format!("Crossref lookup failed: {body}"),
            });
        }
        let val: Value = resp.json().await?;
        let msg = val.get("message").cloned().unwrap_or(Value::Null);
        let title = msg
            .get("title")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .map(str::to_string);
        Ok(ResolvedMetadata {
            source: "crossref".to_string(),
            doi: Some(doi.trim().to_ascii_lowercase()),
            title,
            raw: msg,
        })
    }

    /// Classify request and execute concurrent multi-catalogue fan-out via `tokio::join!`.
    pub async fn resolve_work(
        &self,
        req: &IngestWorkRequest,
        cx: &Context,
    ) -> Result<NormalizedWork> {
        let class = classify_ingest_request(req)?;
        let mut records: Vec<PartialSourceRecord> = Vec::new();

        match &class {
            QueryClassification::Doi { doi, arxiv_id } => {
                let (cr, oa, upw, tr, ax) = tokio::join!(
                    self.fetch_crossref_doi(doi, cx),
                    self.fetch_openalex_doi(doi, cx),
                    self.fetch_unpaywall_doi(doi, cx),
                    self.fetch_translation_search(doi, cx),
                    async {
                        if let Some(aid) = arxiv_id {
                            self.fetch_arxiv_id(aid, cx).await
                        } else {
                            None
                        }
                    }
                );
                for item in [cr, oa, upw, tr, ax].into_iter().flatten() {
                    records.push(item);
                }

                // If Crossref/OpenAlex flagged a book/monograph, also query DOAB & OAPEN concurrently.
                let is_book = records
                    .iter()
                    .any(|r| matches!(r.item_type.as_deref(), Some("book" | "bookSection")));
                if is_book {
                    let q = format!("dc.identifier.doi:\"{doi}\"");
                    let (doab, oapen) = tokio::join!(
                        self.fetch_dspace_search(
                            &self.upstream.doab_base_url,
                            "doab",
                            &q,
                            None,
                            cx
                        ),
                        self.fetch_dspace_search(
                            &self.upstream.oapen_base_url,
                            "oapen",
                            &q,
                            None,
                            cx
                        ),
                    );
                    for item in [doab, oapen].into_iter().flatten() {
                        records.push(item);
                    }
                }
            }
            QueryClassification::Arxiv { arxiv_id, doi } => {
                let arxiv_term = format!("arXiv:{arxiv_id}");
                let (ax, cr, oa, upw, tr) = tokio::join!(
                    self.fetch_arxiv_id(arxiv_id, cx),
                    self.fetch_crossref_doi(doi, cx),
                    self.fetch_openalex_doi(doi, cx),
                    self.fetch_unpaywall_doi(doi, cx),
                    self.fetch_translation_search(&arxiv_term, cx),
                );
                for item in [ax, cr, oa, upw, tr].into_iter().flatten() {
                    records.push(item);
                }
            }
            QueryClassification::Isbn { isbn } => {
                let dspace_q = format!("dc.identifier.isbn:\"{isbn}\"");
                let gbooks_q = format!("isbn:{isbn}");
                let loc_q = format!("bath.isbn={isbn}");
                let (cr, doab, oapen, ol, gb, loc, tr) = tokio::join!(
                    self.fetch_crossref_isbn(isbn, cx),
                    self.fetch_dspace_search(
                        &self.upstream.doab_base_url,
                        "doab",
                        &dspace_q,
                        None,
                        cx
                    ),
                    self.fetch_dspace_search(
                        &self.upstream.oapen_base_url,
                        "oapen",
                        &dspace_q,
                        None,
                        cx
                    ),
                    self.fetch_openlibrary_isbn(isbn, cx),
                    self.fetch_google_books(&gbooks_q, Some(isbn), cx),
                    self.fetch_loc_sru(&loc_q, None, cx),
                    self.fetch_translation_search(isbn, cx),
                );
                for item in [cr, doab, oapen, ol, gb, loc, tr].into_iter().flatten() {
                    records.push(item);
                }
            }
            QueryClassification::Url {
                url,
                doi,
                arxiv_id,
                is_courtlistener,
            } => {
                let (tr, cr, oa, upw, ax, cl) = tokio::join!(
                    self.fetch_translation_web(url, cx),
                    async {
                        if let Some(d) = doi {
                            self.fetch_crossref_doi(d, cx).await
                        } else {
                            None
                        }
                    },
                    async {
                        if let Some(d) = doi {
                            self.fetch_openalex_doi(d, cx).await
                        } else {
                            None
                        }
                    },
                    async {
                        if let Some(d) = doi {
                            self.fetch_unpaywall_doi(d, cx).await
                        } else {
                            None
                        }
                    },
                    async {
                        if let Some(aid) = arxiv_id {
                            self.fetch_arxiv_id(aid, cx).await
                        } else {
                            None
                        }
                    },
                    async {
                        if *is_courtlistener {
                            self.fetch_courtlistener_search(url, cx).await
                        } else {
                            None
                        }
                    },
                );
                for item in [tr, cr, oa, upw, ax, cl].into_iter().flatten() {
                    records.push(item);
                }

                if doi.is_none() && arxiv_id.is_none() {
                    let mut parsed_cit: Option<PartialSourceRecord> = None;
                    if let Some(q) = req
                        .query
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && *s != url)
                    {
                        if let Some(cit) = parse_legal_citation(q) {
                            parsed_cit = Some(cit.clone());
                            records.push(cit);
                        }
                    }

                    // If translation-server /web returned nothing (e.g. Cloudflare 403/500),
                    // fall back to Crossref + OpenAlex bibliographic search when we have metadata hints.
                    if records.iter().all(|r| r.source == "citation_parser") {
                        let bib_q = if let Some(t) = req
                            .title
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            let mut parts = vec![t.to_string()];
                            if !req.authors.is_empty() {
                                parts.push(req.authors.join(" "));
                            }
                            if let Some(y) = req.year {
                                parts.push(y.to_string());
                            }
                            parts.join(" ")
                        } else if let Some(cit) = &parsed_cit {
                            let mut parts = Vec::new();
                            if let Some(t) = cit.title.as_deref().filter(|s| !s.is_empty()) {
                                parts.push(t.to_string());
                            }
                            for c in &cit.creators {
                                let d = c.display_name();
                                if !d.is_empty() {
                                    parts.push(d);
                                }
                            }
                            if let Some(y) = cit.published_other.as_deref() {
                                parts.push(y.to_string());
                            }
                            parts.join(" ")
                        } else if let Some(q) = req
                            .query
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && *s != url)
                        {
                            q.to_string()
                        } else {
                            String::new()
                        };

                        if !bib_q.trim().is_empty() {
                            let (cr_q, oa_q) = tokio::join!(
                                self.fetch_crossref_query(&bib_q, cx),
                                self.fetch_openalex_query(&bib_q, cx),
                            );
                            for item in [cr_q, oa_q].into_iter().flatten() {
                                records.push(item);
                            }
                        }
                    }
                }
            }
            QueryClassification::Bibliographic { query } => {
                if let Some(cit) = parse_legal_citation(query) {
                    records.push(cit);
                }
                let loc_cql = format!("dc.title=\"{}\"", query.replace('"', " "));
                let (cr, oa, doab, oapen, ol, gb, loc, cl, ax) = tokio::join!(
                    self.fetch_crossref_query(query, cx),
                    self.fetch_openalex_query(query, cx),
                    self.fetch_dspace_search(
                        &self.upstream.doab_base_url,
                        "doab",
                        query,
                        Some(query),
                        cx
                    ),
                    self.fetch_dspace_search(
                        &self.upstream.oapen_base_url,
                        "oapen",
                        query,
                        Some(query),
                        cx
                    ),
                    self.fetch_openlibrary_search(query, cx),
                    self.fetch_google_books(query, Some(query), cx),
                    self.fetch_loc_sru(&loc_cql, Some(query), cx),
                    self.fetch_courtlistener_search(query, cx),
                    async {
                        if req.item_type.as_deref() == Some("preprint")
                            || query.to_ascii_lowercase().contains("arxiv")
                        {
                            self.fetch_arxiv_search(query, cx).await
                        } else {
                            None
                        }
                    },
                );
                for item in [cr, oa, doab, oapen, ol, gb, loc, cl, ax]
                    .into_iter()
                    .flatten()
                {
                    records.push(item);
                }

                // Follow up with Unpaywall if a DOI was discovered in Crossref/OpenAlex.
                if let Some(found_doi) = records.iter().find_map(|r| r.doi.clone()) {
                    if let Some(upw) = self.fetch_unpaywall_doi(&found_doi, cx).await {
                        records.push(upw);
                    }
                }
            }
        }

        let mut merged = merge_source_records(req, &class, records);
        if merged.title.trim().is_empty() {
            return Err(ZotError::NotFound(
                "no bibliographic metadata resolved from any upstream catalogue".to_string(),
            ));
        }

        // Inject user-supplied pdf_url at highest priority if provided.
        if let Some(manual_pdf) = req
            .pdf_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            merged.pdf_candidates.insert(
                0,
                PdfCandidate {
                    url: manual_pdf.to_string(),
                    host_type: None,
                    source: "request".to_string(),
                    tier: 0,
                },
            );
        }
        rank_pdf_candidates_in_place(&mut merged.pdf_candidates);

        Ok(merged)
    }

    async fn fetch_crossref_doi(&self, doi: &str, cx: &Context) -> Option<PartialSourceRecord> {
        let base = self.upstream.crossref_base_url.trim_end_matches('/');
        let url = format!("{base}/works/{}", urlencoding::encode(doi.trim()));
        let val = self.get_json_opt(&url, &[], cx).await?;
        let msg = val.get("message").unwrap_or(&val);
        parse_crossref_work(msg)
    }

    async fn fetch_crossref_isbn(&self, isbn: &str, cx: &Context) -> Option<PartialSourceRecord> {
        let base = self.upstream.crossref_base_url.trim_end_matches('/');
        let url = format!(
            "{base}/works?filter=isbn:{}&rows=5",
            urlencoding::encode(isbn)
        );
        let val = self.get_json_opt(&url, &[], cx).await?;
        let items = val
            .get("message")
            .and_then(|m| m.get("items"))
            .and_then(Value::as_array)?;
        items.first().and_then(parse_crossref_work)
    }

    async fn fetch_crossref_query(&self, query: &str, cx: &Context) -> Option<PartialSourceRecord> {
        let base = self.upstream.crossref_base_url.trim_end_matches('/');
        let url = format!(
            "{base}/works?query.bibliographic={}&rows=5",
            urlencoding::encode(query)
        );
        let val = self.get_json_opt(&url, &[], cx).await?;
        let items = val
            .get("message")
            .and_then(|m| m.get("items"))
            .and_then(Value::as_array)?;
        let parsed: Vec<PartialSourceRecord> =
            items.iter().filter_map(parse_crossref_work).collect();
        pick_best_match(parsed, query)
    }

    async fn fetch_openalex_doi(&self, doi: &str, cx: &Context) -> Option<PartialSourceRecord> {
        let base = self.upstream.openalex_base_url.trim_end_matches('/');
        let mut url = format!("{base}/works/https://doi.org/{}", doi.trim());
        if let Some(key) = self
            .upstream
            .openalex_api_key
            .as_deref()
            .filter(|k| !k.trim().is_empty())
        {
            url.push_str(&format!("?api_key={}", urlencoding::encode(key.trim())));
        }
        let val = self.get_json_opt(&url, &[], cx).await?;
        parse_openalex_work(&val)
    }

    async fn fetch_openalex_query(&self, query: &str, cx: &Context) -> Option<PartialSourceRecord> {
        let base = self.upstream.openalex_base_url.trim_end_matches('/');
        let mut parsed_url = url::Url::parse(&format!("{base}/works")).ok()?;
        {
            let mut qp = parsed_url.query_pairs_mut();
            qp.append_pair("search", query.trim());
            qp.append_pair("per-page", "5");
            if let Some(key) = self
                .upstream
                .openalex_api_key
                .as_deref()
                .filter(|k| !k.trim().is_empty())
            {
                qp.append_pair("api_key", key.trim());
            }
        }
        let val = self.get_json_opt(parsed_url.as_str(), &[], cx).await?;
        let items = val.get("results").and_then(Value::as_array)?;
        let parsed: Vec<PartialSourceRecord> =
            items.iter().filter_map(parse_openalex_work).collect();
        pick_best_match(parsed, query)
    }

    async fn fetch_unpaywall_doi(&self, doi: &str, cx: &Context) -> Option<PartialSourceRecord> {
        let base = self.upstream.unpaywall_base_url.trim_end_matches('/');
        let email = self
            .upstream
            .unpaywall_email
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if email.is_none() && base.contains("api.unpaywall.org") {
            return None;
        }
        let path_prefix = if base.ends_with("/v2") {
            base.to_string()
        } else {
            format!("{base}/v2")
        };
        let mut url = format!("{path_prefix}/{}", urlencoding::encode(doi.trim()));
        if let Some(em) = email {
            url.push_str(&format!("?email={}", urlencoding::encode(em)));
        }
        let val = self.get_json_opt(&url, &[], cx).await?;
        parse_unpaywall_work(&val)
    }

    async fn fetch_dspace_search(
        &self,
        base_url: &str,
        source_name: &str,
        query: &str,
        score_query: Option<&str>,
        cx: &Context,
    ) -> Option<PartialSourceRecord> {
        let base = base_url.trim_end_matches('/');
        let mut url = url::Url::parse(&format!("{base}/rest/search")).ok()?;
        url.query_pairs_mut()
            .append_pair("query", query)
            .append_pair("expand", "metadata,bitstreams");
        let val = self.get_json_opt(url.as_str(), &[], cx).await?;
        let arr = val
            .as_array()
            .or_else(|| val.get("items").and_then(Value::as_array))?;
        let parsed: Vec<PartialSourceRecord> = arr
            .iter()
            .filter_map(|v| parse_dspace_item(v, source_name, base))
            .collect();
        if let Some(sq) = score_query {
            pick_best_match(parsed, sq)
        } else {
            parsed.into_iter().next()
        }
    }

    async fn fetch_openlibrary_isbn(
        &self,
        isbn: &str,
        cx: &Context,
    ) -> Option<PartialSourceRecord> {
        let base = self.upstream.openlibrary_base_url.trim_end_matches('/');
        let bibkey = format!("ISBN:{isbn}");
        let mut url = url::Url::parse(&format!("{base}/api/books")).ok()?;
        url.query_pairs_mut()
            .append_pair("bibkeys", &bibkey)
            .append_pair("format", "json")
            .append_pair("jscmd", "data");
        let val = self.get_json_opt(url.as_str(), &[], cx).await?;
        let book = val
            .get(&bibkey)
            .or_else(|| val.as_object().and_then(|m| m.values().next()))?;
        parse_openlibrary_book(book, Some(isbn))
    }

    async fn fetch_openlibrary_search(
        &self,
        query: &str,
        cx: &Context,
    ) -> Option<PartialSourceRecord> {
        let base = self.upstream.openlibrary_base_url.trim_end_matches('/');
        let mut url = url::Url::parse(&format!("{base}/search.json")).ok()?;
        url.query_pairs_mut()
            .append_pair("q", query.trim())
            .append_pair("limit", "5");
        let val = self.get_json_opt(url.as_str(), &[], cx).await?;
        let docs = val.get("docs").and_then(Value::as_array)?;
        let parsed: Vec<PartialSourceRecord> =
            docs.iter().filter_map(parse_openlibrary_doc).collect();
        pick_best_match(parsed, query)
    }

    async fn fetch_google_books(
        &self,
        query: &str,
        score_query: Option<&str>,
        cx: &Context,
    ) -> Option<PartialSourceRecord> {
        let base = self.upstream.google_books_base_url.trim_end_matches('/');
        let mut url = url::Url::parse(&format!("{base}/volumes")).ok()?;
        url.query_pairs_mut()
            .append_pair("q", query.trim())
            .append_pair("maxResults", "5");
        let val = self.get_json_opt(url.as_str(), &[], cx).await?;
        let items = val.get("items").and_then(Value::as_array)?;
        let parsed: Vec<PartialSourceRecord> =
            items.iter().filter_map(parse_google_books_volume).collect();
        if let Some(sq) = score_query {
            pick_best_match(parsed, sq)
        } else {
            parsed.into_iter().next()
        }
    }

    async fn fetch_loc_sru(
        &self,
        cql_query: &str,
        score_query: Option<&str>,
        cx: &Context,
    ) -> Option<PartialSourceRecord> {
        let base = self.upstream.loc_sru_base_url.trim_end_matches('/');
        let mut url = url::Url::parse(base).ok()?;
        url.query_pairs_mut()
            .append_pair("version", "1.1")
            .append_pair("operation", "searchRetrieve")
            .append_pair("query", cql_query)
            .append_pair("maximumRecords", "5")
            .append_pair("recordSchema", "marcxml");
        let xml = self.get_text_opt(url.as_str(), &[], cx).await?;
        let parsed = parse_loc_marcxml_records(&xml);
        if let Some(sq) = score_query {
            pick_best_match(parsed, sq)
        } else {
            parsed.into_iter().next()
        }
    }

    async fn fetch_courtlistener_search(
        &self,
        query: &str,
        cx: &Context,
    ) -> Option<PartialSourceRecord> {
        let base = self.upstream.courtlistener_base_url.trim_end_matches('/');
        let mut url = url::Url::parse(&format!("{base}/search/")).ok()?;
        url.query_pairs_mut()
            .append_pair("q", query.trim())
            .append_pair("type", "o");

        let mut headers = Vec::new();
        if let Some(key) = self
            .upstream
            .courtlistener_api_key
            .as_deref()
            .filter(|k| !k.trim().is_empty())
        {
            headers.push(("Authorization", format!("Token {}", key.trim())));
        }
        let val = self.get_json_opt(url.as_str(), &headers, cx).await?;
        let results = val.get("results").and_then(Value::as_array)?;
        let first = results.first()?;
        let mut rec = parse_courtlistener_result(first, base)?;

        // Follow opinion detail endpoint if opinion id is available and no download_url yet.
        let opinion_id = first
            .get("opinions")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|op| op.get("id"))
            .and_then(Value::as_u64)
            .or_else(|| first.get("opinion_id").and_then(Value::as_u64));
        if let Some(oid) = opinion_id {
            let op_url = format!("{base}/opinions/{oid}/");
            if let Some(op_val) = self.get_json_opt(&op_url, &headers, cx).await {
                if let Some(dl) = op_val
                    .get("download_url")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    rec.pdf_urls
                        .push((dl.to_string(), Some("repository".to_string())));
                }
            }
        }

        Some(rec)
    }

    async fn fetch_arxiv_id(&self, arxiv_id: &str, cx: &Context) -> Option<PartialSourceRecord> {
        let base = self.arxiv_base_url.trim_end_matches('/');
        let mut url = url::Url::parse(&format!("{base}/query")).ok()?;
        url.query_pairs_mut()
            .append_pair("id_list", arxiv_id.trim());
        let xml = self.get_text_opt(url.as_str(), &[], cx).await?;
        parse_arxiv_atom_xml(&xml).into_iter().next()
    }

    async fn fetch_arxiv_search(&self, query: &str, cx: &Context) -> Option<PartialSourceRecord> {
        let base = self.arxiv_base_url.trim_end_matches('/');
        let mut url = url::Url::parse(&format!("{base}/query")).ok()?;
        url.query_pairs_mut()
            .append_pair("search_query", &format!("all:{}", query.trim()))
            .append_pair("max_results", "5");
        let xml = self.get_text_opt(url.as_str(), &[], cx).await?;
        let parsed = parse_arxiv_atom_xml(&xml);
        pick_best_match(parsed, query)
    }

    async fn fetch_translation_search(
        &self,
        identifier: &str,
        cx: &Context,
    ) -> Option<PartialSourceRecord> {
        let base = self
            .upstream
            .translation_url
            .as_deref()
            .map(|s| s.trim().trim_end_matches('/'))
            .filter(|s| !s.is_empty())?;
        let url = format!("{base}/search");
        self.post_translation(&url, identifier, cx).await
    }

    async fn fetch_translation_web(
        &self,
        target_url: &str,
        cx: &Context,
    ) -> Option<PartialSourceRecord> {
        let base = self
            .upstream
            .translation_url
            .as_deref()
            .map(|s| s.trim().trim_end_matches('/'))
            .filter(|s| !s.is_empty())?;
        let url = format!("{base}/web");
        self.post_translation(&url, target_url, cx).await
    }

    async fn post_translation(
        &self,
        endpoint: &str,
        body_text: &str,
        cx: &Context,
    ) -> Option<PartialSourceRecord> {
        let req = self
            .http
            .request(reqwest::Method::POST, endpoint)
            .ok()?
            .header("Content-Type", "text/plain")
            .body(body_text.to_string())
            .build()
            .ok()?;
        let resp = self.http.execute(req, cx).await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let val: Value = resp.json().await.ok()?;
        let item = match &val {
            Value::Array(arr) => arr.first()?,
            obj @ Value::Object(_) => obj,
            _ => return None,
        };
        parse_translation_server_item(item)
    }

    async fn get_json_opt(
        &self,
        url: &str,
        headers: &[(&str, String)],
        cx: &Context,
    ) -> Option<Value> {
        let mut builder = self.http.request(reqwest::Method::GET, url).ok()?;
        for (k, v) in headers {
            builder = builder.header(*k, v);
        }
        let req = builder.build().ok()?;
        let resp = self.http.execute(req, cx).await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.json().await.ok()
    }

    async fn get_text_opt(
        &self,
        url: &str,
        headers: &[(&str, String)],
        cx: &Context,
    ) -> Option<String> {
        let mut builder = self.http.request(reqwest::Method::GET, url).ok()?;
        for (k, v) in headers {
            builder = builder.header(*k, v);
        }
        let req = builder.build().ok()?;
        let resp = self.http.execute(req, cx).await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.text().await.ok()
    }
}

/// Classify an `IngestWorkRequest` into DOI, arXiv, ISBN, URL, or Bibliographic query.
pub fn classify_ingest_request(req: &IngestWorkRequest) -> Result<QueryClassification> {
    if let Some(raw_doi) = req.doi.as_deref().and_then(normalize_doi) {
        let arxiv_id = extract_arxiv_from_doi(&raw_doi);
        return Ok(QueryClassification::Doi {
            doi: raw_doi,
            arxiv_id,
        });
    }
    if let Some(raw_arxiv) = req.arxiv_id.as_deref().and_then(normalize_arxiv_id) {
        return Ok(QueryClassification::Arxiv {
            doi: format!("10.48550/arxiv.{raw_arxiv}"),
            arxiv_id: raw_arxiv,
        });
    }
    if let Some(raw_isbn) = req.isbn.as_deref().and_then(normalize_isbn) {
        return Ok(QueryClassification::Isbn { isbn: raw_isbn });
    }
    if let Some(raw_url) = req.url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(classify_url(raw_url));
    }

    if let Some(raw_q) = req
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if raw_q.starts_with("http://") || raw_q.starts_with("https://") {
            return Ok(classify_url(raw_q));
        }
        if let Some(aid) = normalize_arxiv_id(raw_q) {
            return Ok(QueryClassification::Arxiv {
                doi: format!("10.48550/arxiv.{aid}"),
                arxiv_id: aid,
            });
        }
        if let Some(doi) = normalize_doi(raw_q) {
            let arxiv_id = extract_arxiv_from_doi(&doi);
            return Ok(QueryClassification::Doi { doi, arxiv_id });
        }
        if let Some(isbn) = normalize_isbn(raw_q) {
            return Ok(QueryClassification::Isbn { isbn });
        }
        return Ok(QueryClassification::Bibliographic {
            query: raw_q.to_string(),
        });
    }

    // Construct query from explicit title/authors/year if provided without `query`.
    let mut parts = Vec::new();
    if let Some(t) = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(t.to_string());
    }
    if !req.authors.is_empty() {
        parts.push(req.authors.join(" "));
    }
    if let Some(y) = req.year {
        parts.push(y.to_string());
    }
    let joined = parts.join(" ").trim().to_string();
    if joined.is_empty() {
        return Err(ZotError::InvalidInput(
            "ingest_work requires one of 'query', 'doi', 'isbn', 'arxiv_id', 'url', or 'title'"
                .to_string(),
        ));
    }
    Ok(QueryClassification::Bibliographic { query: joined })
}

fn classify_url(raw_url: &str) -> QueryClassification {
    if let Some(aid) = extract_arxiv_from_url(raw_url) {
        return QueryClassification::Arxiv {
            doi: format!("10.48550/arxiv.{aid}"),
            arxiv_id: aid,
        };
    }
    if let Some(doi) = normalize_doi(raw_url) {
        let arxiv_id = extract_arxiv_from_doi(&doi);
        return QueryClassification::Doi { doi, arxiv_id };
    }
    let lower = raw_url.to_ascii_lowercase();
    QueryClassification::Url {
        url: raw_url.to_string(),
        doi: None,
        arxiv_id: None,
        is_courtlistener: lower.contains("courtlistener.com"),
    }
}

/// Normalize an arXiv identifier (`arXiv:2301.12345v2`, `https://arxiv.org/abs/...`, `2301.12345`).
pub fn normalize_arxiv_id(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    if let Some(aid) = extract_arxiv_from_url(s) {
        return Some(aid);
    }
    let lower = s.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("arxiv:") {
        let offset = s.len() - rest.len();
        s = s[offset..].trim();
    }
    if let Some(aid) = s
        .strip_prefix("10.48550/arXiv.")
        .or_else(|| s.strip_prefix("10.48550/arxiv."))
    {
        s = aid;
    }
    let re_new = Regex::new(r"^\d{4}\.\d{4,5}(?:v\d+)?$").ok()?;
    let re_old = Regex::new(r"^[a-z-]+(?:\.[A-Z]{2})?/\d{7}(?:v\d+)?$").ok()?;
    if re_new.is_match(s) || re_old.is_match(s) {
        Some(s.to_string())
    } else {
        None
    }
}

fn extract_arxiv_from_url(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if !host.ends_with("arxiv.org") {
        return None;
    }
    let path = parsed.path().trim_matches('/');
    let rest = path
        .strip_prefix("abs/")
        .or_else(|| path.strip_prefix("pdf/"))?;
    let clean = rest.strip_suffix(".pdf").unwrap_or(rest).trim();
    if clean.is_empty() {
        None
    } else {
        Some(clean.to_string())
    }
}

fn extract_arxiv_from_doi(doi: &str) -> Option<String> {
    let lower = doi.trim().to_ascii_lowercase();
    lower
        .strip_prefix("10.48550/arxiv.")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Normalize an ISBN-10 or ISBN-13 string (only when unambiguously an ISBN).
pub fn normalize_isbn(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let explicit_prefix = trimmed.to_ascii_lowercase().starts_with("isbn");
    let stripped = trimmed
        .strip_prefix("isbn:")
        .or_else(|| trimmed.strip_prefix("ISBN:"))
        .or_else(|| trimmed.strip_prefix("isbn"))
        .or_else(|| trimmed.strip_prefix("ISBN"))
        .unwrap_or(trimmed)
        .trim();

    if !explicit_prefix
        && !stripped
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '-' | ' ' | 'X' | 'x'))
    {
        return None;
    }

    let cleaned: String = stripped
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == 'X' || *c == 'x')
        .map(|c| c.to_ascii_uppercase())
        .collect();

    if cleaned.len() == 13 && (cleaned.starts_with("978") || cleaned.starts_with("979")) {
        if cleaned.chars().all(|c| c.is_ascii_digit()) {
            return Some(cleaned);
        }
    } else if cleaned.len() == 10 {
        let first_9_digits = cleaned[..9].chars().all(|c| c.is_ascii_digit());
        let last_ok = cleaned
            .chars()
            .last()
            .is_some_and(|c| c.is_ascii_digit() || c == 'X');
        if first_9_digits && last_ok {
            return Some(cleaned);
        }
    }
    None
}

/// Strip JATS/XML/HTML tags and run HTML entity unescaping up to 5 passes.
pub fn clean_scholarly_text(raw: &str, strip_xml_tags: bool) -> String {
    let mut s = raw.to_string();
    if strip_xml_tags {
        s = strip_xml_and_jats_tags(&s);
    } else {
        s = strip_jats_inline_tags(&s);
    }
    for _ in 0..5 {
        let next = unescape_html_entities_once(&s);
        if next == s {
            break;
        }
        s = next;
    }
    if strip_xml_tags {
        s = strip_xml_and_jats_tags(&s);
    } else {
        s = strip_jats_inline_tags(&s);
    }
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_xml_and_jats_tags(input: &str) -> String {
    let re = Regex::new(r"</?[a-zA-Z][a-zA-Z0-9:_-]*(?:\s[^<>]*)?/?>").expect("tag regex");
    re.replace_all(input, " ").into_owned()
}

fn strip_jats_inline_tags(input: &str) -> String {
    let re = Regex::new(
        r"</?(?:jats:[a-zA-Z0-9_-]+|i|b|em|strong|sup|sub|scp|italic|bold|span|p)(?:\s[^<>]*)?/?>",
    )
    .expect("inline tag regex");
    re.replace_all(input, " ").into_owned()
}

fn unescape_html_entities_once(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let named = [
        ("&amp;", "&"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&apos;", "'"),
        ("&nbsp;", " "),
        ("&ndash;", "\u{2013}"),
        ("&mdash;", "\u{2014}"),
        ("&lsquo;", "\u{2018}"),
        ("&rsquo;", "\u{2019}"),
        ("&ldquo;", "\u{201C}"),
        ("&rdquo;", "\u{201D}"),
        ("&hellip;", "\u{2026}"),
        ("&copy;", "\u{00A9}"),
        ("&reg;", "\u{00AE}"),
        ("&trade;", "\u{2122}"),
        ("&times;", "\u{00D7}"),
        ("&divide;", "\u{00F7}"),
        ("&plusmn;", "\u{00B1}"),
        ("&deg;", "\u{00B0}"),
        ("&micro;", "\u{00B5}"),
        ("&sect;", "\u{00A7}"),
        ("&para;", "\u{00B6}"),
        ("&eacute;", "\u{00E9}"),
        ("&egrave;", "\u{00E8}"),
        ("&aacute;", "\u{00E1}"),
        ("&agrave;", "\u{00E0}"),
        ("&uuml;", "\u{00FC}"),
        ("&ouml;", "\u{00F6}"),
        ("&auml;", "\u{00E4}"),
        ("&ccedil;", "\u{00E7}"),
        ("&ntilde;", "\u{00F1}"),
    ];
    let mut s = input.to_string();
    for (pat, rep) in named {
        if s.contains(pat) {
            s = s.replace(pat, rep);
        }
    }

    let dec_re = Regex::new(r"&#([0-9]{1,7});").expect("dec entity regex");
    s = dec_re
        .replace_all(&s, |caps: &regex::Captures<'_>| {
            caps[1]
                .parse::<u32>()
                .ok()
                .and_then(char::from_u32)
                .map(|c| c.to_string())
                .unwrap_or_else(|| caps[0].to_string())
        })
        .into_owned();

    let hex_re = Regex::new(r"&#[xX]([0-9a-fA-F]{1,6});").expect("hex entity regex");
    s = hex_re
        .replace_all(&s, |caps: &regex::Captures<'_>| {
            u32::from_str_radix(&caps[1], 16)
                .ok()
                .and_then(char::from_u32)
                .map(|c| c.to_string())
                .unwrap_or_else(|| caps[0].to_string())
        })
        .into_owned();

    s
}

/// Generate a Better BibTeX-compatible `{Author}{Camel3}{Year}` citation key
/// using NFKD diacritic folding and library-wide SQLite collision disambiguation
/// (`a..z` for `1..=26`, then `27..`).
pub fn generate_unique_citation_key(
    creators: &[ZoteroCreator],
    title: &str,
    year: Option<i32>,
    db: &Database,
    library_id: &str,
    exclude_item_key: Option<&str>,
) -> Result<String> {
    let base = build_base_citation_key(creators, title, year);
    let matches = db.filter_items_sql(
        &ItemSqlFilter {
            library_id: Some(library_id.to_string()),
            citation_key: Some(base.clone()),
            exclude_attachments_and_notes: true,
            ..Default::default()
        },
        10_000,
    )?;
    if matches.is_empty() {
        return Ok(base);
    }

    let items = db.get_items_by_keys(&matches)?;
    let used: HashSet<String> = items
        .into_iter()
        .filter(|it| exclude_item_key != Some(it.item_key.as_str()))
        .map(|it| it.citation_key.to_ascii_lowercase())
        .collect();

    if !used.contains(&base.to_ascii_lowercase()) {
        return Ok(base);
    }

    for idx in 1..=26usize {
        let suffix = (b'a' + (idx - 1) as u8) as char;
        let cand = format!("{base}{suffix}");
        if !used.contains(&cand.to_ascii_lowercase()) {
            return Ok(cand);
        }
    }
    let mut num = 27usize;
    loop {
        let cand = format!("{base}{num}");
        if !used.contains(&cand.to_ascii_lowercase()) {
            return Ok(cand);
        }
        num += 1;
    }
}

/// Build the base `{Author}{Camel3}{Year}` Better BibTeX key without collision suffix.
pub fn build_base_citation_key(
    creators: &[ZoteroCreator],
    title: &str,
    year: Option<i32>,
) -> String {
    let author_raw = creators
        .first()
        .map(|c| {
            c.last_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| c.name.as_deref().map(str::trim).filter(|s| !s.is_empty()))
                .or_else(|| {
                    c.first_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or("Unknown")
        })
        .unwrap_or("Unknown");

    let author_tokens = nfkd_ascii_tokens(author_raw);
    let author_part: String = if author_tokens.is_empty() {
        "Unknown".to_string()
    } else if creators
        .first()
        .is_some_and(|c| c.last_name.as_deref().unwrap_or("").trim().is_empty())
    {
        // Corporate / single-name creator: first significant token capitalized
        let first_sig = author_tokens
            .iter()
            .find(|t| !ENGLISH_STOP_WORDS.contains(&t.as_str()))
            .or_else(|| author_tokens.first())
            .cloned()
            .unwrap_or_else(|| "Unknown".to_string());
        capitalize_ascii_word(&first_sig)
    } else {
        author_tokens
            .into_iter()
            .map(|t| capitalize_ascii_word(&t))
            .collect()
    };

    let title_tokens = nfkd_ascii_tokens(title);
    let mut content_words: Vec<String> = title_tokens
        .iter()
        .filter(|t| !ENGLISH_STOP_WORDS.contains(&t.as_str()))
        .take(3)
        .map(|t| capitalize_ascii_word(t))
        .collect();
    if content_words.is_empty() {
        content_words = title_tokens
            .iter()
            .take(3)
            .map(|t| capitalize_ascii_word(t))
            .collect();
    }
    let camel3: String = content_words.concat();

    let year_part = year.map(|y| y.to_string()).unwrap_or_default();
    let combined = format!("{author_part}{camel3}{year_part}");
    if combined.is_empty() {
        "Untitled".to_string()
    } else {
        combined
    }
}

fn nfkd_ascii_tokens(input: &str) -> Vec<String> {
    let mut folded = String::with_capacity(input.len());
    for ch in input.nfkd() {
        if is_combining_mark(ch) {
            continue;
        }
        match ch {
            'ø' | 'Ø' => folded.push('o'),
            'ł' | 'Ł' => folded.push('l'),
            'đ' | 'Đ' | 'ð' | 'Ð' => folded.push('d'),
            'ß' => folded.push_str("ss"),
            'æ' | 'Æ' => folded.push_str("ae"),
            'œ' | 'Œ' => folded.push_str("oe"),
            'þ' | 'Þ' => folded.push_str("th"),
            c if c.is_ascii_alphanumeric() => folded.push(c.to_ascii_lowercase()),
            _ => folded.push(' '),
        }
    }
    folded
        .split_whitespace()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn capitalize_ascii_word(word: &str) -> String {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = String::with_capacity(word.len());
    out.push(first.to_ascii_uppercase());
    for c in chars {
        out.push(c.to_ascii_lowercase());
    }
    out
}

/// Rank candidate OA PDF URLs so green OA repositories precede publisher WAF domains.
pub fn rank_pdf_candidates_in_place(candidates: &mut Vec<PdfCandidate>) {
    for cand in candidates.iter_mut() {
        if cand.tier == 0 {
            continue;
        }
        cand.tier = classify_pdf_url_tier(&cand.url, cand.host_type.as_deref());
    }
    candidates.sort_by(|a, b| a.tier.cmp(&b.tier).then_with(|| a.url.cmp(&b.url)));

    let mut seen = HashSet::new();
    candidates.retain(|c| seen.insert(c.url.clone()));
}

/// Classify a candidate PDF URL into Tier 1 (Green OA Repository), Tier 2 (Neutral), or Tier 3 (Publisher WAF).
pub fn classify_pdf_url_tier(raw_url: &str, host_type: Option<&str>) -> u8 {
    if host_type
        .map(str::trim)
        .is_some_and(|ht| ht.eq_ignore_ascii_case("repository"))
    {
        return 1;
    }

    let parsed = url::Url::parse(raw_url).ok();
    let host = parsed
        .as_ref()
        .and_then(|u| u.host_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let path = parsed
        .as_ref()
        .map(|u| u.path().to_ascii_lowercase())
        .unwrap_or_default();

    if GREEN_OA_DOMAINS
        .iter()
        .any(|dom| host == *dom || host.ends_with(&format!(".{dom}")))
    {
        return 1;
    }
    if host.ends_with(".edu")
        || host.ends_with(".ac.uk")
        || host.ends_with(".edu.au")
        || host.contains("eprints")
        || host.contains("dspace")
        || host.contains("repository")
        || path.contains("/eprints")
        || path.contains("/dspace")
        || path.contains("/repository")
    {
        return 1;
    }
    if PUBLISHER_WAF_DOMAINS
        .iter()
        .any(|dom| host == *dom || host.ends_with(&format!(".{dom}")))
    {
        return 3;
    }
    2
}

/// Execute `ingest_work`: resolve metadata across catalogues, deduplicate against SQLite,
/// attempt repo-first PDF download, create/patch Zotero item without `linked_url` clutter on 403,
/// and write through to SQLite WAL + FTS5 (+ `EmbeddingQueue` on PDF success).
pub async fn ingest_work(
    services: &IngestServices<'_>,
    req: &IngestWorkRequest,
    cx: &Context,
) -> Result<IngestWorkResult> {
    if services.zotero.profile().mode == ZoteroMode::Offline {
        return Err(ZotError::Config(
            "ingest_work cannot run in ZOTMCP_MODE=offline".to_string(),
        ));
    }

    let library_id = services.zotero.profile().library_id.clone();
    let work = services.resolver.resolve_work(req, cx).await?;

    let mut effective_tags = clean_nonempty_vec(&req.tags);
    if effective_tags.is_empty() {
        effective_tags.push(DEFAULT_INGEST_TAG.to_string());
    }
    let effective_collections = clean_nonempty_vec(&req.collection_keys);

    // Check existing-item deduplication in SQLite
    if let Some(existing) = find_duplicate_item(services.db, &library_id, &work)? {
        return handle_existing_duplicate(
            services,
            existing,
            &work,
            &effective_collections,
            &effective_tags,
            req.skip_pdf,
            cx,
        )
        .await;
    }

    // Attempt repo-first PDF waterfall download BEFORE posting parent item so partial tags
    // are clean on first POST and no `linked_url` clutter is ever created.
    let mut pdf_attempts = Vec::new();
    let mut downloaded_pdf: Option<Vec<u8>> = None;
    if !req.skip_pdf {
        for cand in &work.pdf_candidates {
            match download_verified_pdf(&services.resolver.http, &cand.url, cx).await {
                Ok(bytes) => {
                    pdf_attempts.push(format!("OK {} ({})", cand.url, cand.source));
                    downloaded_pdf = Some(bytes);
                    break;
                }
                Err(err) => {
                    pdf_attempts.push(format!("FAIL {} ({}): {}", cand.url, cand.source, err));
                }
            }
        }
    }

    if downloaded_pdf.is_none() && !effective_tags.iter().any(|t| t == PARTIAL_STATUS_TAG) {
        effective_tags.push(PARTIAL_STATUS_TAG.to_string());
    }

    let citation_key = generate_unique_citation_key(
        &work.creators,
        &work.title,
        work.year,
        services.db,
        &library_id,
        None,
    )?;

    let extra_str = build_extra_string(&work);
    let zotero_payload = build_zotero_item_payload(
        &work,
        &citation_key,
        &effective_collections,
        &effective_tags,
        extra_str.as_deref(),
    );

    let post_resp = services
        .zotero
        .post_items(std::slice::from_ref(&zotero_payload), None, cx)
        .await?;
    let (item_key, item_version) = extract_posted_item_key_and_version(&post_resp)?;

    let raw_item_json = json!({
        "key": item_key,
        "version": item_version,
        "data": merge_key_version(&zotero_payload, &item_key, item_version),
    });

    let creators_str = format_creators_for_db(&work.creators);
    let mut item_rec = ItemRecord {
        item_key: item_key.clone(),
        library_id: library_id.clone(),
        parent_item_key: None,
        item_type: work.item_type.clone(),
        title: work.title.clone(),
        creators: creators_str,
        year: work.year,
        date_raw: work.date.clone(),
        doi: work.doi.clone(),
        citation_key: citation_key.clone(),
        abstract_text: work.abstract_note.clone().unwrap_or_default(),
        url: work.url.clone(),
        extra: extra_str.clone(),
        bib_csl: None,
        status: if downloaded_pdf.is_some() {
            "complete".to_string()
        } else {
            "partial".to_string()
        },
        indexed_pages: 0,
        total_pages: 0,
        indexed_chars: 0,
        version: item_version,
        raw_json: raw_item_json.to_string(),
        tags: effective_tags.clone(),
        collections: effective_collections.clone(),
    };

    services.db.upsert_item(&item_rec)?;

    let mut attachment_key = None;
    if let Some(pdf_bytes) = downloaded_pdf {
        let filename = format!("{citation_key}.pdf");
        let attached = attach_pdf_bytes_internal(
            services,
            &mut item_rec,
            &pdf_bytes,
            &filename,
            current_mtime_ms(),
            cx,
        )
        .await?;
        attachment_key = Some(attached.attachment_key);
    }

    Ok(IngestWorkResult {
        item_key,
        citation_key,
        status: item_rec.status,
        deduplicated: false,
        attachment_key,
        title: item_rec.title,
        doi: item_rec.doi,
        isbn: work.isbn,
        date: item_rec.date_raw,
        extra: item_rec.extra,
        collections: item_rec.collections,
        tags: item_rec.tags,
        publisher_url: work.publisher_url,
        libkey_url: work.libkey_url,
        sources_matched: work.sources_matched,
        pdf_attempts,
    })
}

async fn handle_existing_duplicate(
    services: &IngestServices<'_>,
    mut existing: ItemRecord,
    work: &NormalizedWork,
    requested_collections: &[String],
    requested_tags: &[String],
    skip_pdf: bool,
    cx: &Context,
) -> Result<IngestWorkResult> {
    let mut patch_map = Map::new();

    // Add missing collection keys additively
    let mut merged_cols = existing.collections.clone();
    let mut cols_changed = false;
    for col in requested_collections {
        if !merged_cols.iter().any(|c| c == col) {
            merged_cols.push(col.clone());
            cols_changed = true;
        }
    }
    if cols_changed {
        patch_map.insert(
            "collections".to_string(),
            Value::Array(merged_cols.iter().map(|c| json!(c)).collect()),
        );
    }

    // Add missing tags additively
    let mut merged_tags = existing.tags.clone();
    let mut tags_changed = false;
    for tag in requested_tags {
        if !merged_tags.iter().any(|t| t == tag) {
            merged_tags.push(tag.clone());
            tags_changed = true;
        }
    }

    // Check whether existing item already has PDF/fulltext
    let existing_ft = services.db.get_fulltext_for_parent(&existing.item_key)?;
    let has_pdf = !existing_ft.is_empty()
        || !find_child_pdf_attachments(services.db, &existing.library_id, &existing.item_key)?
            .is_empty();

    let mut pdf_attempts = Vec::new();
    let mut downloaded_pdf: Option<Vec<u8>> = None;
    if !has_pdf && !skip_pdf {
        for cand in &work.pdf_candidates {
            match download_verified_pdf(&services.resolver.http, &cand.url, cx).await {
                Ok(bytes) => {
                    pdf_attempts.push(format!("OK {} ({})", cand.url, cand.source));
                    downloaded_pdf = Some(bytes);
                    break;
                }
                Err(err) => {
                    pdf_attempts.push(format!("FAIL {} ({}): {}", cand.url, cand.source, err));
                }
            }
        }
        if downloaded_pdf.is_none() && !merged_tags.iter().any(|t| t == PARTIAL_STATUS_TAG) {
            merged_tags.push(PARTIAL_STATUS_TAG.to_string());
            tags_changed = true;
        }
    }

    if downloaded_pdf.is_some() && merged_tags.iter().any(|t| t == PARTIAL_STATUS_TAG) {
        merged_tags.retain(|t| t != PARTIAL_STATUS_TAG);
        tags_changed = true;
    }

    if tags_changed {
        patch_map.insert(
            "tags".to_string(),
            Value::Array(merged_tags.iter().map(|t| json!({"tag": t})).collect()),
        );
    }

    if !patch_map.is_empty() {
        let new_ver = services
            .zotero
            .patch_item(
                &existing.item_key,
                &Value::Object(patch_map.clone()),
                existing.version,
                cx,
            )
            .await?;
        existing.version = new_ver.unwrap_or(existing.version + 1);
        existing.collections = merged_cols;
        existing.tags = merged_tags;
        existing.raw_json =
            apply_patch_to_raw_json(&existing.raw_json, &patch_map, existing.version);
        services.db.upsert_item(&existing)?;
    }

    let mut attachment_key = existing_ft.first().map(|f| f.attachment_key.clone());
    if let Some(pdf_bytes) = downloaded_pdf {
        let filename = format!("{}.pdf", existing.citation_key);
        let attached = attach_pdf_bytes_internal(
            services,
            &mut existing,
            &pdf_bytes,
            &filename,
            current_mtime_ms(),
            cx,
        )
        .await?;
        attachment_key = Some(attached.attachment_key);
    }

    Ok(IngestWorkResult {
        item_key: existing.item_key,
        citation_key: existing.citation_key,
        status: existing.status,
        deduplicated: true,
        attachment_key,
        title: existing.title,
        doi: existing.doi,
        isbn: work.isbn.clone(),
        date: existing.date_raw,
        extra: existing.extra,
        collections: existing.collections,
        tags: existing.tags,
        publisher_url: work.publisher_url.clone(),
        libkey_url: work.libkey_url.clone(),
        sources_matched: work.sources_matched.clone(),
        pdf_attempts,
    })
}

/// Execute `attach_pdf`: enforce `local_path` mode guard (`ZoteroMode::Local` only),
/// verify `%PDF-` magic bytes & `<= 100 MB`, deduplicate MD5 against child attachments,
/// upload `imported_file`, extract pages (`lopdf` + optional `OcrProvider`), write `PUT /fulltext`,
/// and commit immediately to SQLite WAL + FTS5 + `EmbeddingQueue`.
pub async fn attach_pdf(
    services: &IngestServices<'_>,
    req: &AttachPdfRequest,
    cx: &Context,
) -> Result<AttachPdfResult> {
    let mode = services.zotero.profile().mode;
    if mode == ZoteroMode::Offline {
        return Err(ZotError::Config(
            "attach_pdf cannot run in ZOTMCP_MODE=offline".to_string(),
        ));
    }

    if let Some(local_path) = req
        .local_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if mode != ZoteroMode::Local {
            return Err(ZotError::InvalidInput(
                "local_path is only permitted when ZOTMCP_MODE=local; Cloud/HTTP mode cannot read local filesystem paths".to_string(),
            ));
        }
        let path = Path::new(local_path);
        let meta = std::fs::metadata(path).map_err(|e| {
            ZotError::InvalidInput(format!("cannot read local_path '{local_path}': {e}"))
        })?;
        if meta.len() as usize > MAX_PDF_BYTES {
            return Err(ZotError::InvalidInput(format!(
                "local PDF '{local_path}' exceeds 100 MB limit ({} bytes)",
                meta.len()
            )));
        }
        let bytes = std::fs::read(path)?;
        let mtime_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or_else(current_mtime_ms);
        let filename = req
            .filename
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                path.file_name()
                    .and_then(|n| n.to_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "document.pdf".to_string());

        let mut parent = resolve_parent_item(
            services.db,
            &services.zotero.profile().library_id,
            &req.item_key,
        )?;
        return attach_pdf_bytes_internal(services, &mut parent, &bytes, &filename, mtime_ms, cx)
            .await;
    }

    let (bytes, derived_filename) = if let Some(url_str) = req
        .pdf_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let b = download_verified_pdf(&services.resolver.http, url_str, cx).await?;
        let fname = url::Url::parse(url_str)
            .ok()
            .and_then(|u| {
                u.path_segments()
                    .and_then(|mut s| s.next_back())
                    .map(str::to_string)
            })
            .filter(|n| n.to_ascii_lowercase().ends_with(".pdf"))
            .unwrap_or_else(|| "document.pdf".to_string());
        (b, fname)
    } else if let Some(b64) = req
        .pdf_base64
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| ZotError::InvalidInput(format!("invalid pdf_base64: {e}")))?;
        (decoded, "document.pdf".to_string())
    } else {
        return Err(ZotError::InvalidInput(
            "attach_pdf requires 'pdf_url', 'local_path' (in local mode), or 'pdf_base64'"
                .to_string(),
        ));
    };

    let mut parent = resolve_parent_item(
        services.db,
        &services.zotero.profile().library_id,
        &req.item_key,
    )?;
    let filename = req
        .filename
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if derived_filename == "document.pdf" && !parent.citation_key.is_empty() {
                format!("{}.pdf", parent.citation_key)
            } else {
                derived_filename
            }
        });

    attach_pdf_bytes_internal(
        services,
        &mut parent,
        &bytes,
        &filename,
        current_mtime_ms(),
        cx,
    )
    .await
}

async fn attach_pdf_bytes_internal(
    services: &IngestServices<'_>,
    parent: &mut ItemRecord,
    pdf_bytes: &[u8],
    filename: &str,
    mtime_ms: u64,
    cx: &Context,
) -> Result<AttachPdfResult> {
    validate_pdf_bytes(pdf_bytes)?;

    let md5_hex = hex::encode(Md5::digest(pdf_bytes));
    let library_id = services.zotero.profile().library_id.clone();

    // Check existing child attachments for MD5 match
    let existing_children = find_child_pdf_attachments(services.db, &library_id, &parent.item_key)?;
    for child in existing_children {
        if extract_md5_from_raw_json(&child.raw_json)
            .is_some_and(|existing_md5| existing_md5.eq_ignore_ascii_case(&md5_hex))
        {
            return Ok(AttachPdfResult {
                item_key: parent.item_key.clone(),
                attachment_key: child.item_key,
                deduplicated: true,
                md5: md5_hex,
                status: parent.status.clone(),
                indexed_pages: parent.indexed_pages,
                total_pages: parent.total_pages,
                indexed_chars: parent.indexed_chars,
                chunks_created: services.db.get_chunks_for_item(&parent.item_key)?.len(),
                used_ocr: false,
            });
        }
    }

    // Create `imported_file` attachment item in Zotero
    let att_payload = json!({
        "itemType": "attachment",
        "parentItem": parent.item_key,
        "linkMode": "imported_file",
        "title": filename,
        "contentType": "application/pdf",
        "filename": filename,
    });
    let post_resp = services.zotero.post_items(&[att_payload], None, cx).await?;
    let (attachment_key, att_version) = extract_posted_item_key_and_version(&post_resp)?;

    // Upload binary attachment via two-step Cloud S3 / Local POST
    services
        .zotero
        .upload_imported_file(&attachment_key, filename, pdf_bytes, mtime_ms, None, cx)
        .await?;

    // Extract text via single-pass `lopdf` (+ optional `OcrProvider`)
    let extracted =
        extract_pdf_with_ocr_fallback(pdf_bytes, services.ocr, DEFAULT_MIN_AVG_CHARS_PER_PAGE, cx)
            .await?;

    // Write back fulltext to Zotero (`PUT /items/<attachmentKey>/fulltext`)
    let combined = extracted.combined_text();
    if !combined.is_empty() {
        match services
            .zotero
            .put_fulltext(
                &attachment_key,
                &combined,
                extracted.indexed_pages,
                extracted.total_pages,
                None,
                cx,
            )
            .await
        {
            Ok(_) => {}
            Err(ZotError::Upstream { status: 403, .. }) => {
                tracing::warn!(
                    attachment_key = %attachment_key,
                    "API key lacks write access for PUT /fulltext; kept local extraction"
                );
            }
            Err(err) => return Err(err),
        }
    }

    // Remove `zotmcp-status/partial` tag if parent had it
    if parent.tags.iter().any(|t| t == PARTIAL_STATUS_TAG) {
        parent.tags.retain(|t| t != PARTIAL_STATUS_TAG);
        let mut patch = Map::new();
        patch.insert(
            "tags".to_string(),
            Value::Array(parent.tags.iter().map(|t| json!({"tag": t})).collect()),
        );
        if let Ok(new_ver) = services
            .zotero
            .patch_item(
                &parent.item_key,
                &Value::Object(patch.clone()),
                parent.version,
                cx,
            )
            .await
        {
            parent.version = new_ver.unwrap_or(parent.version + 1);
            parent.raw_json = apply_patch_to_raw_json(&parent.raw_json, &patch, parent.version);
        }
    }

    // Write attachment item immediately through to SQLite
    let att_raw = json!({
        "key": attachment_key,
        "version": att_version,
        "data": {
            "key": attachment_key,
            "version": att_version,
            "parentItem": parent.item_key,
            "itemType": "attachment",
            "linkMode": "imported_file",
            "title": filename,
            "contentType": "application/pdf",
            "filename": filename,
            "md5": md5_hex,
        }
    });
    let att_rec = ItemRecord {
        item_key: attachment_key.clone(),
        library_id: library_id.clone(),
        parent_item_key: Some(parent.item_key.clone()),
        item_type: "attachment".to_string(),
        title: filename.to_string(),
        creators: String::new(),
        year: None,
        date_raw: None,
        doi: None,
        citation_key: format!("zot:{attachment_key}"),
        abstract_text: String::new(),
        url: None,
        extra: None,
        bib_csl: None,
        status: "complete".to_string(),
        indexed_pages: extracted.indexed_pages,
        total_pages: extracted.total_pages,
        indexed_chars: extracted.indexed_chars,
        version: att_version,
        raw_json: att_raw.to_string(),
        tags: Vec::new(),
        collections: Vec::new(),
    };
    services.db.upsert_item(&att_rec)?;

    // Write fulltext record
    let ft_source = if extracted.used_ocr { "ocr" } else { "lopdf" };
    services.db.upsert_fulltext(&FulltextRecord {
        attachment_key: attachment_key.clone(),
        parent_item_key: Some(parent.item_key.clone()),
        library_id,
        pages: extracted.pages.clone(),
        indexed_pages: extracted.indexed_pages,
        total_pages: extracted.total_pages,
        indexed_chars: extracted.indexed_chars,
        source: ft_source.to_string(),
        version: att_version,
    })?;

    // Chunk pages and refresh FTS5
    let meta = ChunkMetadata {
        item_key: &parent.item_key,
        attachment_key: Some(&attachment_key),
        title: &parent.title,
        creators: &parent.creators,
        year: parent.year,
    };
    let new_chunks = chunk_pages(&extracted.pages, &meta, ChunkConfig::default());
    let (old_ids, inserted_chunks) =
        services
            .db
            .replace_chunks(&parent.item_key, &attachment_key, &new_chunks)?;
    if !old_ids.is_empty() {
        let mut guard = services
            .vectors
            .write()
            .map_err(|_| ZotError::VectorStore("vector store rwlock poisoned".to_string()))?;
        guard.remove_chunk_ids(&old_ids)?;
    }

    parent.status = "complete".to_string();
    parent.indexed_pages = parent.indexed_pages.max(extracted.indexed_pages);
    parent.total_pages = parent.total_pages.max(extracted.total_pages);
    parent.indexed_chars = parent.indexed_chars.max(extracted.indexed_chars);
    services.db.upsert_item(parent)?;

    let chunks_created = inserted_chunks.len();
    services
        .embed_queue
        .enqueue(EmbedJob {
            item_key: parent.item_key.clone(),
            chunks: inserted_chunks,
            indexed_pages: extracted.indexed_pages,
            total_pages: extracted.total_pages,
            indexed_chars: extracted.indexed_chars,
            done: None,
        })
        .await?;

    Ok(AttachPdfResult {
        item_key: parent.item_key.clone(),
        attachment_key,
        deduplicated: false,
        md5: md5_hex,
        status: "complete".to_string(),
        indexed_pages: extracted.indexed_pages,
        total_pages: extracted.total_pages,
        indexed_chars: extracted.indexed_chars,
        chunks_created,
        used_ocr: extracted.used_ocr,
    })
}

/// Execute `update_item`: single-RTT `If-Unmodified-Since-Version` CAS `PATCH /items/<key>`
/// for metadata fields, `add_tags`/`remove_tags`, `add_collections`/`remove_collections`,
/// with immediate SQLite WAL + FTS5 write-through.
pub async fn update_item(
    zotero: &ZoteroClient,
    db: &Database,
    req: &UpdateItemRequest,
    cx: &Context,
) -> Result<UpdateItemResult> {
    if zotero.profile().mode == ZoteroMode::Offline {
        return Err(ZotError::Config(
            "update_item cannot run in ZOTMCP_MODE=offline".to_string(),
        ));
    }

    let library_id = zotero.profile().library_id.clone();
    let mut existing = resolve_parent_item(db, &library_id, &req.item_key)?;
    let expected_version = req.expected_version.unwrap_or(existing.version);

    let mut patch_map = req.fields.clone().unwrap_or_default();

    // Tag diff (unless explicit `tags` array was passed inside `fields`)
    let mut merged_tags = existing.tags.clone();
    if !patch_map.contains_key("tags") && (!req.add_tags.is_empty() || !req.remove_tags.is_empty())
    {
        let remove_set: HashSet<String> = req
            .remove_tags
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        merged_tags.retain(|t| !remove_set.contains(t.trim()));
        for tag in clean_nonempty_vec(&req.add_tags) {
            if !merged_tags.iter().any(|t| t == &tag) {
                merged_tags.push(tag);
            }
        }
        patch_map.insert(
            "tags".to_string(),
            Value::Array(merged_tags.iter().map(|t| json!({"tag": t})).collect()),
        );
    } else if let Some(Value::Array(arr)) = patch_map.get("tags") {
        merged_tags = arr
            .iter()
            .filter_map(|v| {
                v.get("tag")
                    .and_then(Value::as_str)
                    .or_else(|| v.as_str())
                    .map(str::to_string)
            })
            .collect();
    }

    // Collection diff (unless explicit `collections` array was passed inside `fields`)
    let mut merged_cols = existing.collections.clone();
    if !patch_map.contains_key("collections")
        && (!req.add_collections.is_empty() || !req.remove_collections.is_empty())
    {
        let remove_set: HashSet<String> = req
            .remove_collections
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        merged_cols.retain(|c| !remove_set.contains(c.trim()));
        for col in clean_nonempty_vec(&req.add_collections) {
            if !merged_cols.iter().any(|c| c == &col) {
                merged_cols.push(col);
            }
        }
        patch_map.insert(
            "collections".to_string(),
            Value::Array(merged_cols.iter().map(|c| json!(c)).collect()),
        );
    } else if let Some(Value::Array(arr)) = patch_map.get("collections") {
        merged_cols = arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
    }

    if patch_map.is_empty() {
        return Ok(UpdateItemResult {
            item_key: existing.item_key,
            updated: false,
            version: existing.version,
            tags: existing.tags,
            collections: existing.collections,
        });
    }

    let new_ver = zotero
        .patch_item(
            &existing.item_key,
            &Value::Object(patch_map.clone()),
            expected_version,
            cx,
        )
        .await?;
    let final_ver = new_ver.unwrap_or(expected_version + 1);

    // Apply patch onto ItemRecord and write through immediately to SQLite + FTS5
    existing.raw_json = apply_patch_to_raw_json(&existing.raw_json, &patch_map, final_ver);
    existing.version = final_ver;
    existing.tags = merged_tags.clone();
    existing.collections = merged_cols.clone();

    if let Some(t) = patch_map
        .get("title")
        .or_else(|| patch_map.get("caseName"))
        .and_then(Value::as_str)
    {
        existing.title = t.to_string();
    }
    if let Some(d) = patch_map
        .get("date")
        .or_else(|| patch_map.get("dateDecided"))
        .and_then(Value::as_str)
    {
        existing.date_raw = Some(d.to_string());
        existing.year = parse_year(Some(d));
    }
    if let Some(abs) = patch_map.get("abstractNote").and_then(Value::as_str) {
        existing.abstract_text = abs.to_string();
    }
    if let Some(u) = patch_map.get("url").and_then(Value::as_str) {
        existing.url = Some(u.to_string());
    }
    if let Some(ex) = patch_map.get("extra").and_then(Value::as_str) {
        existing.extra = Some(ex.to_string());
    }
    if patch_map.contains_key("DOI") || patch_map.contains_key("extra") {
        let doi_field = patch_map
            .get("DOI")
            .and_then(Value::as_str)
            .or(existing.doi.as_deref());
        existing.doi = extract_normalized_doi(doi_field, existing.extra.as_deref());
    }
    if let Some(ck) = patch_map.get("citationKey").and_then(Value::as_str) {
        existing.citation_key =
            effective_citation_key(&existing.item_key, Some(ck), existing.extra.as_deref());
    }
    if let Some(cval) = patch_map.get("creators") {
        existing.creators = format_json_creators(cval);
    }

    db.upsert_item(&existing)?;

    Ok(UpdateItemResult {
        item_key: existing.item_key,
        updated: true,
        version: final_ver,
        tags: merged_tags,
        collections: merged_cols,
    })
}

/// Execute `add_note`: SHA-256 content-hash idempotent Markdown->HTML child note creation
/// via `db.find_note_by_hash`, `ZoteroClient::post_items`, and immediate SQLite + FTS5 write-through.
pub async fn add_note(
    zotero: &ZoteroClient,
    db: &Database,
    req: &AddNoteRequest,
    cx: &Context,
) -> Result<AddNoteResult> {
    if zotero.profile().mode == ZoteroMode::Offline {
        return Err(ZotError::Config(
            "add_note cannot run in ZOTMCP_MODE=offline".to_string(),
        ));
    }
    let content = req.content.trim();
    if content.is_empty() {
        return Err(ZotError::InvalidInput(
            "add_note 'content' cannot be empty".to_string(),
        ));
    }

    let library_id = zotero.profile().library_id.clone();
    let parent = resolve_parent_item(db, &library_id, &req.parent_item_key)?;

    let html = markdown_to_html(content);
    let body_text = strip_html_tags(&html);
    let content_hash = sha256_hex(&body_text);

    if let Some(existing) = db.find_note_by_hash(&parent.item_key, &content_hash)? {
        return Ok(AddNoteResult {
            parent_item_key: parent.item_key,
            note_key: existing.note_key,
            created: false,
            deduplicated: true,
            content_hash,
        });
    }

    let tags_json: Vec<Value> = clean_nonempty_vec(&req.tags)
        .into_iter()
        .map(|t| json!({"tag": t}))
        .collect();
    let note_payload = json!({
        "itemType": "note",
        "parentItem": parent.item_key,
        "note": html,
        "tags": tags_json,
    });

    let post_resp = zotero.post_items(&[note_payload], None, cx).await?;
    let (note_key, version) = extract_posted_item_key_and_version(&post_resp)?;

    db.upsert_note(&NoteRecord {
        note_key: note_key.clone(),
        parent_item_key: parent.item_key.clone(),
        library_id,
        content_hash: content_hash.clone(),
        body_text,
        version,
    })?;

    Ok(AddNoteResult {
        parent_item_key: parent.item_key,
        note_key,
        created: true,
        deduplicated: false,
        content_hash,
    })
}

/// Convert Markdown notes into clean Zotero-compatible HTML.
pub fn markdown_to_html(markdown: &str) -> String {
    let mut html = Vec::new();
    let mut in_ul = false;
    let mut in_ol = false;
    let mut in_code = false;
    let mut code_buf: Vec<String> = Vec::new();
    let mut para_buf: Vec<String> = Vec::new();

    let flush_para = |buf: &mut Vec<String>, out: &mut Vec<String>| {
        if !buf.is_empty() {
            let joined = buf.join(" ");
            out.push(format!("<p>{}</p>", render_inline_markdown(&joined)));
            buf.clear();
        }
    };
    let close_lists = |ul: &mut bool, ol: &mut bool, out: &mut Vec<String>| {
        if *ul {
            out.push("</ul>".to_string());
            *ul = false;
        }
        if *ol {
            out.push("</ol>".to_string());
            *ol = false;
        }
    };

    for raw_line in markdown.replace("\r\n", "\n").lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") {
            flush_para(&mut para_buf, &mut html);
            close_lists(&mut in_ul, &mut in_ol, &mut html);
            if in_code {
                html.push(format!(
                    "<pre><code>{}</code></pre>",
                    escape_html(&code_buf.join("\n"))
                ));
                code_buf.clear();
                in_code = false;
            } else {
                in_code = true;
            }
            continue;
        }
        if in_code {
            code_buf.push(raw_line.to_string());
            continue;
        }
        if trimmed.is_empty() {
            flush_para(&mut para_buf, &mut html);
            close_lists(&mut in_ul, &mut in_ol, &mut html);
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("### ") {
            flush_para(&mut para_buf, &mut html);
            close_lists(&mut in_ul, &mut in_ol, &mut html);
            html.push(format!("<h3>{}</h3>", render_inline_markdown(rest.trim())));
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("## ") {
            flush_para(&mut para_buf, &mut html);
            close_lists(&mut in_ul, &mut in_ol, &mut html);
            html.push(format!("<h2>{}</h2>", render_inline_markdown(rest.trim())));
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("# ") {
            flush_para(&mut para_buf, &mut html);
            close_lists(&mut in_ul, &mut in_ol, &mut html);
            html.push(format!("<h1>{}</h1>", render_inline_markdown(rest.trim())));
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("> ") {
            flush_para(&mut para_buf, &mut html);
            close_lists(&mut in_ul, &mut in_ol, &mut html);
            html.push(format!(
                "<blockquote><p>{}</p></blockquote>",
                render_inline_markdown(rest.trim())
            ));
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            flush_para(&mut para_buf, &mut html);
            if in_ol {
                html.push("</ol>".to_string());
                in_ol = false;
            }
            if !in_ul {
                html.push("<ul>".to_string());
                in_ul = true;
            }
            html.push(format!("<li>{}</li>", render_inline_markdown(rest.trim())));
            continue;
        }
        if let Some(rest) = strip_ordered_list_prefix(trimmed) {
            flush_para(&mut para_buf, &mut html);
            if in_ul {
                html.push("</ul>".to_string());
                in_ul = false;
            }
            if !in_ol {
                html.push("<ol>".to_string());
                in_ol = true;
            }
            html.push(format!("<li>{}</li>", render_inline_markdown(rest.trim())));
            continue;
        }

        close_lists(&mut in_ul, &mut in_ol, &mut html);
        para_buf.push(trimmed.to_string());
    }

    if in_code && !code_buf.is_empty() {
        html.push(format!(
            "<pre><code>{}</code></pre>",
            escape_html(&code_buf.join("\n"))
        ));
    }
    flush_para(&mut para_buf, &mut html);
    close_lists(&mut in_ul, &mut in_ol, &mut html);
    html.join("\n")
}

fn strip_ordered_list_prefix(line: &str) -> Option<&str> {
    let (digits, rest) = line.split_once(". ")?;
    if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
        Some(rest)
    } else {
        None
    }
}

fn render_inline_markdown(text: &str) -> String {
    let mut s = escape_html(text);
    // Inline code `code`
    let code_re = Regex::new(r"`([^`]+)`").expect("inline code regex");
    s = code_re.replace_all(&s, "<code>$1</code>").into_owned();
    // Bold **text**
    let bold_re = Regex::new(r"\*\*([^*]+)\*\*").expect("bold regex");
    s = bold_re.replace_all(&s, "<strong>$1</strong>").into_owned();
    // Italic *text*
    let ital_re = Regex::new(r"\*([^*]+)\*").expect("italic regex");
    s = ital_re.replace_all(&s, "<em>$1</em>").into_owned();
    // Links [label](url)
    let link_re = Regex::new(r"\[([^\]]+)\]\((https?://[^)\s]+)\)").expect("link regex");
    s = link_re
        .replace_all(&s, r#"<a href="$2">$1</a>"#)
        .into_owned();
    s
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn strip_html_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

async fn download_verified_pdf(
    http: &TracedHttpClient,
    url: &str,
    cx: &Context,
) -> Result<Vec<u8>> {
    let req = http.request(reqwest::Method::GET, url)?.build()?;
    let resp = http.execute(req, cx).await?;
    let status = resp.status();
    if !status.is_success() {
        return Err(ZotError::Upstream {
            status: status.as_u16(),
            message: format!("HTTP {} fetching PDF", status.as_u16()),
        });
    }
    if let Some(len) = resp.content_length() {
        if len as usize > MAX_PDF_BYTES {
            return Err(ZotError::InvalidInput(format!(
                "PDF response exceeds 100 MB limit ({len} bytes)"
            )));
        }
    }
    let bytes = resp.bytes().await?.to_vec();
    validate_pdf_bytes(&bytes)?;
    Ok(bytes)
}

fn validate_pdf_bytes(bytes: &[u8]) -> Result<()> {
    if bytes.len() > MAX_PDF_BYTES {
        return Err(ZotError::InvalidInput(format!(
            "PDF exceeds 100 MB limit ({} bytes)",
            bytes.len()
        )));
    }
    if !bytes.starts_with(b"%PDF-") {
        return Err(ZotError::Pdf(
            "payload does not start with %PDF- magic bytes (possible HTML challenge or WAF block)"
                .to_string(),
        ));
    }
    Ok(())
}

fn resolve_parent_item(db: &Database, library_id: &str, key_or_cit: &str) -> Result<ItemRecord> {
    let trimmed = key_or_cit.trim();
    if trimmed.is_empty() {
        return Err(ZotError::InvalidInput(
            "item_key cannot be empty".to_string(),
        ));
    }
    if let Some(item) = db.get_item(trimmed)? {
        return Ok(item);
    }
    let matches = db.filter_items_sql(
        &ItemSqlFilter {
            library_id: Some(library_id.to_string()),
            citation_key: Some(trimmed.to_string()),
            exclude_attachments_and_notes: true,
            ..Default::default()
        },
        5,
    )?;
    if let Some(first) = db
        .get_items_by_keys(&matches)?
        .into_iter()
        .find(|it| it.citation_key == trimmed || it.item_key == trimmed)
    {
        return Ok(first);
    }
    Err(ZotError::NotFound(format!(
        "item '{trimmed}' not found in local SQLite index"
    )))
}

fn find_duplicate_item(
    db: &Database,
    library_id: &str,
    work: &NormalizedWork,
) -> Result<Option<ItemRecord>> {
    // 1) Normalized DOI (indexed column + fallback scan of `extra` for pre-existing DBs)
    if let Some(raw_doi) = &work.doi {
        let norm_doi =
            normalize_doi(raw_doi).unwrap_or_else(|| raw_doi.trim().to_ascii_lowercase());
        let keys = db.filter_items_sql(
            &ItemSqlFilter {
                library_id: Some(library_id.to_string()),
                doi: Some(norm_doi.clone()),
                exclude_attachments_and_notes: true,
                ..Default::default()
            },
            5,
        )?;
        if let Some(item) = db.get_items_by_keys(&keys)?.into_iter().next() {
            return Ok(Some(item));
        }
        if let Some(item) = db.find_item_by_extra_doi(library_id, &norm_doi)? {
            return Ok(Some(item));
        }
    }

    // 2) Normalized ISBN (stored in raw_json data.ISBN or Extra)
    if let Some(target_isbn) = &work.isbn {
        let all_keys = db.filter_items_sql(
            &ItemSqlFilter {
                library_id: Some(library_id.to_string()),
                exclude_attachments_and_notes: true,
                ..Default::default()
            },
            10_000,
        )?;
        for item in db.get_items_by_keys(&all_keys)? {
            if let Some(existing_isbn) = extract_isbn_from_item(&item) {
                if isbns_match(&existing_isbn, target_isbn) {
                    return Ok(Some(item));
                }
            }
        }
    }

    // 3) Editorial-prefix-stripped, subtitle-aware title + first-author surname + year ± 1
    if !work.title.trim().is_empty() {
        if let Some(first_creator) = work.creators.first() {
            let (target_full, target_main, target_sub) = split_title_for_dedup(&work.title);
            let target_surname = first_creator.surname_key();
            let target_author_token = target_surname
                .split_whitespace()
                .last()
                .unwrap_or("")
                .to_string();
            if !target_full.is_empty() && !target_author_token.is_empty() {
                let keys = db.filter_items_sql(
                    &ItemSqlFilter {
                        library_id: Some(library_id.to_string()),
                        author: Some(target_author_token),
                        year_from: work.year.map(|y| y - 1),
                        year_to: work.year.map(|y| y + 1),
                        exclude_attachments_and_notes: true,
                        ..Default::default()
                    },
                    500,
                )?;
                let mut tier_a_matches: Vec<(i32, ItemRecord)> = Vec::new();
                let mut tier_b_matches: Vec<ItemRecord> = Vec::new();
                let target_full_word_count = target_full.split_whitespace().count();

                for item in db.get_items_by_keys(&keys)? {
                    if !surnames_match(first_creator, &item.creators) {
                        continue;
                    }
                    let (year_diff, allow_tier_b) = match (work.year, item.year) {
                        (Some(wy), Some(ey)) => {
                            let diff = (wy - ey).abs();
                            if diff > 1 {
                                continue;
                            }
                            (diff, true)
                        }
                        _ => {
                            if target_full_word_count < 3 {
                                continue;
                            }
                            (2, false)
                        }
                    };

                    let (existing_full, existing_main, existing_sub) =
                        split_title_for_dedup(&item.title);
                    if existing_full == target_full {
                        tier_a_matches.push((year_diff, item));
                    } else if allow_tier_b
                        && target_sub.is_none() != existing_sub.is_none()
                        && existing_main == target_main
                        && is_specific_main_title(&target_main)
                    {
                        tier_b_matches.push(item);
                    }
                }

                if !tier_a_matches.is_empty() {
                    tier_a_matches.sort_by_key(|(diff, _)| *diff);
                    return Ok(tier_a_matches.into_iter().next().map(|(_, item)| item));
                }
                if tier_b_matches.len() == 1 {
                    return Ok(tier_b_matches.into_iter().next());
                }
            }
        }
    }

    // 4) Exact normalized URL fallback for authorless webpages (no DOI/ISBN/creators)
    if work.doi.is_none() && work.isbn.is_none() && work.creators.is_empty() {
        if let Some(target_url) = work.url.as_deref().and_then(normalize_url_for_dedup) {
            let keys = db.filter_items_sql(
                &ItemSqlFilter {
                    library_id: Some(library_id.to_string()),
                    item_type: Some(work.item_type.clone()),
                    exclude_attachments_and_notes: true,
                    ..Default::default()
                },
                2_000,
            )?;
            for item in db.get_items_by_keys(&keys)? {
                if item
                    .url
                    .as_deref()
                    .and_then(normalize_url_for_dedup)
                    .as_deref()
                    == Some(target_url.as_str())
                {
                    return Ok(Some(item));
                }
            }
        }
    }

    Ok(None)
}

fn find_child_pdf_attachments(
    db: &Database,
    library_id: &str,
    parent_key: &str,
) -> Result<Vec<ItemRecord>> {
    let keys = db.filter_items_sql(
        &ItemSqlFilter {
            library_id: Some(library_id.to_string()),
            item_type: Some("attachment".to_string()),
            exclude_attachments_and_notes: false,
            ..Default::default()
        },
        10_000,
    )?;
    let items = db.get_items_by_keys(&keys)?;
    Ok(items
        .into_iter()
        .filter(|it| it.parent_item_key.as_deref() == Some(parent_key))
        .collect())
}

fn extract_md5_from_raw_json(raw_json: &str) -> Option<String> {
    let val: Value = serde_json::from_str(raw_json).ok()?;
    let data = val.get("data").unwrap_or(&val);
    data.get("md5")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub(crate) fn extract_isbn_from_item(item: &ItemRecord) -> Option<String> {
    if let Ok(val) = serde_json::from_str::<Value>(&item.raw_json) {
        let data = val.get("data").unwrap_or(&val);
        if let Some(raw) = data.get("ISBN").and_then(Value::as_str) {
            if let Some(norm) = normalize_isbn(raw) {
                return Some(norm);
            }
        }
    }
    if let Some(extra) = &item.extra {
        for line in extra.lines() {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("isbn") {
                    if let Some(norm) = normalize_isbn(v) {
                        return Some(norm);
                    }
                }
            }
        }
    }
    None
}

fn isbns_match(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    // Compare 9-digit ISBN core when comparing ISBN-10 vs 978-prefixed ISBN-13
    let core = |s: &str| -> Option<String> {
        if s.len() == 13 && s.starts_with("978") {
            Some(s[3..12].to_string())
        } else if s.len() == 10 {
            Some(s[..9].to_string())
        } else {
            None
        }
    };
    matches!((core(a), core(b)), (Some(ca), Some(cb)) if ca == cb)
}

const EDITORIAL_PREFIXES: &[&str] = &[
    "commentary",
    "editorial",
    "perspective",
    "viewpoint",
    "original article",
    "research article",
    "article",
    "essay",
    "feature",
    "short report",
    "brief report",
];

fn strip_editorial_prefix(title: &str) -> &str {
    let original = title.trim();
    let mut cur = original;
    while let Some((prefix, rest)) = cur.split_once(':') {
        let norm_prefix = prefix.trim().to_ascii_lowercase();
        if EDITORIAL_PREFIXES.contains(&norm_prefix.as_str()) {
            let trimmed_rest = rest.trim();
            if trimmed_rest.is_empty() {
                return original;
            }
            cur = trimmed_rest;
        } else {
            break;
        }
    }
    cur
}

fn split_title_for_dedup(title: &str) -> (String, String, Option<String>) {
    let stripped = strip_editorial_prefix(title);
    let full = nfkd_ascii_tokens(stripped).join(" ");
    for delim in [":", " — ", " – ", " - "] {
        if let Some((left, right)) = stripped.split_once(delim) {
            let main_tokens = nfkd_ascii_tokens(left);
            let sub_tokens = nfkd_ascii_tokens(right);
            if !main_tokens.is_empty() && !sub_tokens.is_empty() {
                return (full, main_tokens.join(" "), Some(sub_tokens.join(" ")));
            }
        }
    }
    (full.clone(), full, None)
}

fn is_specific_main_title(main_folded: &str) -> bool {
    if main_folded.len() < 12 {
        return false;
    }
    let non_stop = main_folded
        .split_whitespace()
        .filter(|tok| !ENGLISH_STOP_WORDS.contains(tok))
        .count();
    non_stop >= 2
}

fn first_surname_from_db_creators(creators: &str) -> String {
    let first = creators.split(';').next().unwrap_or("").trim();
    let surname = if let Some((last, _)) = first.split_once(',') {
        last.trim()
    } else {
        first.split_whitespace().last().unwrap_or("")
    };
    fold_diacritics(surname)
}

fn surnames_match(work_creator: &ZoteroCreator, db_creators: &str) -> bool {
    let target = work_creator.surname_key();
    let existing = first_surname_from_db_creators(db_creators);
    if target.is_empty() || existing.is_empty() {
        return false;
    }
    if target == existing {
        return true;
    }
    matches!(
        (target.split_whitespace().last(), existing.split_whitespace().last()),
        (Some(t_last), Some(e_last)) if !t_last.is_empty() && t_last == e_last
    )
}

fn normalize_url_for_dedup(raw: &str) -> Option<String> {
    let mut parsed = url::Url::parse(raw.trim()).ok()?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let _ = parsed.set_scheme(&scheme);
    if let Some(host) = parsed.host_str().map(|h| h.to_ascii_lowercase()) {
        let _ = parsed.set_host(Some(&host));
    }
    if matches!(
        (scheme.as_str(), parsed.port()),
        ("http", Some(80)) | ("https", Some(443))
    ) {
        let _ = parsed.set_port(None);
    }
    let trimmed_path = parsed.path().trim_end_matches('/').to_string();
    parsed.set_path(if trimmed_path.is_empty() {
        "/"
    } else {
        &trimmed_path
    });
    parsed.set_fragment(None);
    Some(parsed.to_string())
}

/// Parse an AGLC, Bluebook, or journal-first law-review citation into a `PartialSourceRecord`.
fn parse_legal_citation(raw: &str) -> Option<PartialSourceRecord> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Extract optional trailing URL.
    let trailing_url_re = Regex::new(r",?\s*(https?://\S+)\s*$").ok()?;
    let (body, extracted_url) = if let Some(caps) = trailing_url_re.captures(trimmed) {
        let m = caps.get(0)?;
        let u = caps.get(1)?.as_str().trim_end_matches([',', ';', '.']);
        (trimmed[..m.start()].trim(), Some(u.to_string()))
    } else {
        (trimmed, None)
    };
    let body = body.trim_end_matches([',', ';']).trim();
    if body.is_empty() {
        return None;
    }

    // Form 1 (volume-first: AGLC & Bluebook):
    // e.g. "(2017) 41(1) Melbourne University Law Review 284"
    //      "40(4) Sydney Law Review 469"
    //      "131 Harv. L. Rev. 1598 (2018)"
    let form1_re = Regex::new(
        r"(?:\(\s*(\d{4})\s*\)\s+)?(\d{1,4})(?:\s*\(\s*(\d{1,3})\s*\))?\s+([A-Z][A-Za-z0-9.&'\-\s]{2,80}?)\s+(\d{1,6}(?:[-–]\d{1,6})?)(?:\s*\(\s*(\d{4})\s*\))?\s*$",
    )
    .ok()?;

    // Form 2 (journal-first):
    // e.g. "Berkeley Tech LJ 27(3) 1259"
    let form2_re = Regex::new(
        r"([A-Z][A-Za-z0-9.&'\-\s]{2,80}?)\s+(\d{1,4})(?:\s*\(\s*(\d{1,3})\s*\))?\s+(\d{1,6}(?:[-–]\d{1,6})?)(?:\s*\(\s*(\d{4})\s*\))?\s*$",
    )
    .ok()?;

    let (prefix_end, mut year, volume, issue, pub_title, pages) =
        if let Some(caps) = form1_re.captures(body) {
            let full = caps.get(0)?;
            let y = caps
                .get(1)
                .or_else(|| caps.get(6))
                .and_then(|m| m.as_str().parse::<i32>().ok());
            (
                full.start(),
                y,
                caps.get(2)?.as_str().trim().to_string(),
                caps.get(3).map(|m| m.as_str().trim().to_string()),
                caps.get(4)?.as_str().trim().to_string(),
                caps.get(5)?.as_str().trim().to_string(),
            )
        } else {
            let caps = form2_re.captures(body)?;
            let full = caps.get(0)?;
            let y = caps.get(5).and_then(|m| m.as_str().parse::<i32>().ok());
            (
                full.start(),
                y,
                caps.get(2)?.as_str().trim().to_string(),
                caps.get(3).map(|m| m.as_str().trim().to_string()),
                caps.get(1)?.as_str().trim().to_string(),
                caps.get(4)?.as_str().trim().to_string(),
            )
        };

    // Validate journal container title.
    if pub_title.is_empty()
        || pub_title.contains(',')
        || !pub_title.chars().any(|c| c.is_ascii_alphabetic())
        || pub_title
            .chars()
            .all(|c| c.is_ascii_digit() || c.is_whitespace())
    {
        return None;
    }

    let prefix = body[..prefix_end].trim_end_matches([',', ';', ' ']).trim();
    if prefix.is_empty() {
        return None;
    }

    // Parse authors and title from prefix.
    let quoted_re = Regex::new(
        r#"^(.*?)["'\u{2018}\u{201C}]([^"'\u{2019}\u{201D}]{4,})["'\u{2019}\u{201D}][,\s]*$"#,
    )
    .ok()?;
    let (authors_raw, title_raw) = if let Some(caps) = quoted_re.captures(prefix) {
        (
            caps.get(1)?.as_str().trim_end_matches([',', ';', ' ']),
            caps.get(2)?.as_str().trim(),
        )
    } else if let Some((left, right)) = prefix.split_once(',') {
        (left.trim(), right.trim())
    } else {
        return None;
    };

    let title = title_raw
        .trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '\u{2018}' | '\u{2019}' | '\u{201C}' | '\u{201D}'
            ) || c == ','
                || c.is_whitespace()
        })
        .to_string();
    if title.len() < 3 {
        return None;
    }

    let mut authors_clean = authors_raw.trim().to_string();
    let trailing_year_re =
        Regex::new(r"(?:\(\s*((?:18|19|20|21)\d{2})\s*\)|((?:18|19|20|21)\d{2}))\s*$").ok()?;
    if let Some(caps) = trailing_year_re.captures(&authors_clean) {
        if year.is_none() {
            year = caps
                .get(1)
                .or_else(|| caps.get(2))
                .and_then(|m| m.as_str().parse::<i32>().ok());
        }
        let m = caps.get(0)?;
        authors_clean = authors_clean[..m.start()].trim().to_string();
    }

    let author_split_re = Regex::new(r"(?i)\s+(?:and|&)\s+|\s*;\s*").ok()?;
    let creators: Vec<ZoteroCreator> = author_split_re
        .split(&authors_clean)
        .filter_map(parse_freeform_creator)
        .collect();

    Some(PartialSourceRecord {
        source: "citation_parser".to_string(),
        item_type: Some("journalArticle".to_string()),
        title: Some(title),
        creators,
        published_other: year.map(|y| y.to_string()),
        url: extracted_url,
        publication_title: Some(pub_title),
        volume: Some(volume),
        issue,
        pages: Some(pages),
        ..Default::default()
    })
}

fn extract_posted_item_key_and_version(
    resp: &crate::zotero::ZoteroResponse<Value>,
) -> Result<(String, u64)> {
    if let Some(failed) = resp.data.get("failed").and_then(Value::as_object) {
        if !failed.is_empty() {
            return Err(ZotError::Upstream {
                status: 400,
                message: format!(
                    "Zotero POST /items rejected item: {}",
                    Value::Object(failed.clone())
                ),
            });
        }
    }

    if let Some(ok_obj) = resp.data.get("successful").and_then(|s| s.get("0")) {
        let key = ok_obj
            .get("key")
            .or_else(|| ok_obj.get("data").and_then(|d| d.get("key")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let ver = ok_obj
            .get("version")
            .or_else(|| ok_obj.get("data").and_then(|d| d.get("version")))
            .and_then(Value::as_u64)
            .or(resp.last_modified_version)
            .unwrap_or(1);
        if let Some(k) = key {
            return Ok((k.to_string(), ver));
        }
    }

    if let Some(k) = resp
        .data
        .get("success")
        .and_then(|s| s.get("0"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok((k.to_string(), resp.last_modified_version.unwrap_or(1)));
    }

    if let Some(k) = resp
        .data
        .get("unchanged")
        .and_then(|s| s.get("0"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok((k.to_string(), resp.last_modified_version.unwrap_or(1)));
    }

    if let Some(k) = resp
        .data
        .get("key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let ver = resp
            .data
            .get("version")
            .and_then(Value::as_u64)
            .or(resp.last_modified_version)
            .unwrap_or(1);
        return Ok((k.to_string(), ver));
    }

    Err(ZotError::Upstream {
        status: 500,
        message: format!("unexpected POST /items response shape: {}", resp.data),
    })
}

fn build_extra_string(work: &NormalizedWork) -> Option<String> {
    let mut lines = Vec::new();
    let mut seen = HashSet::new();

    let mut push_unique = |line: String| {
        let trimmed = line.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_ascii_lowercase()) {
            lines.push(trimmed.to_string());
        }
    };

    if let (Some(print_dt), Some(online_dt)) = (&work.published_print, &work.published_online) {
        if print_dt.trim() != online_dt.trim() {
            push_unique(format!("Original Date: {}", online_dt.trim()));
        }
    }

    if matches!(
        work.item_type.as_str(),
        "book" | "bookSection" | "case" | "webpage"
    ) {
        if let Some(doi) = &work.doi {
            push_unique(format!("DOI: {doi}"));
        }
    }

    for creator in &work.creators {
        if let Some(orcid) = creator
            .orcid
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let clean_orcid = strip_orcid_prefix(orcid);
            let name = creator.display_name();
            if !name.is_empty() && !clean_orcid.is_empty() {
                push_unique(format!("ORCID: {name} {clean_orcid}"));
            }
        }
    }

    for funder in &work.funders {
        let fname = funder.name.trim();
        if fname.is_empty() {
            continue;
        }
        let awards: Vec<&str> = funder
            .awards
            .iter()
            .map(|a| a.trim())
            .filter(|a| !a.is_empty())
            .collect();
        if awards.is_empty() {
            push_unique(format!("Funder: {fname}"));
        } else {
            push_unique(format!("Funder: {fname} ({})", awards.join(", ")));
        }
    }

    for extra in &work.extra_lines {
        for sub in extra.lines() {
            push_unique(sub.to_string());
        }
    }

    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

fn strip_orcid_prefix(raw: &str) -> String {
    let mut s = raw.trim();
    for prefix in ["https://orcid.org/", "http://orcid.org/"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim();
        }
    }
    s.to_string()
}

fn build_zotero_item_payload(
    work: &NormalizedWork,
    citation_key: &str,
    collections: &[String],
    tags: &[String],
    extra: Option<&str>,
) -> Value {
    let mut obj = Map::new();
    obj.insert("itemType".to_string(), json!(work.item_type));
    let creators_json: Vec<Value> = work
        .creators
        .iter()
        .map(ZoteroCreator::to_zotero_json)
        .collect();
    if !creators_json.is_empty() {
        obj.insert("creators".to_string(), Value::Array(creators_json));
    }

    if work.item_type == "case" {
        obj.insert(
            "caseName".to_string(),
            json!(work.case_name.as_deref().unwrap_or(&work.title)),
        );
        if let Some(d) = &work.date {
            obj.insert("dateDecided".to_string(), json!(d));
        }
        if let Some(court) = &work.court {
            obj.insert("court".to_string(), json!(court));
        }
        if let Some(docket) = &work.docket_number {
            obj.insert("docketNumber".to_string(), json!(docket));
        }
        if let Some(rep) = &work.reporter {
            obj.insert("reporter".to_string(), json!(rep));
        }
        if let Some(rv) = &work.reporter_volume {
            obj.insert("reporterVolume".to_string(), json!(rv));
        }
        if let Some(fp) = &work.first_page {
            obj.insert("firstPage".to_string(), json!(fp));
        }
    } else {
        obj.insert("title".to_string(), json!(work.title));
        if let Some(d) = &work.date {
            obj.insert("date".to_string(), json!(d));
        }
    }

    if matches!(
        work.item_type.as_str(),
        "journalArticle" | "conferencePaper" | "preprint" | "report"
    ) {
        if let Some(doi) = &work.doi {
            obj.insert("DOI".to_string(), json!(doi));
        }
    }
    if work.item_type == "journalArticle" {
        if let Some(pub_title) = &work.publication_title {
            obj.insert("publicationTitle".to_string(), json!(pub_title));
        }
        if let Some(abbrev) = &work.journal_abbreviation {
            obj.insert("journalAbbreviation".to_string(), json!(abbrev));
        }
        if let Some(vol) = &work.volume {
            obj.insert("volume".to_string(), json!(vol));
        }
        if let Some(iss) = &work.issue {
            obj.insert("issue".to_string(), json!(iss));
        }
        if let Some(pages) = &work.pages {
            obj.insert("pages".to_string(), json!(pages));
        }
    } else if work.item_type == "conferencePaper" {
        if let Some(pub_title) = &work.publication_title {
            obj.insert("proceedingsTitle".to_string(), json!(pub_title));
        }
        if let Some(pages) = &work.pages {
            obj.insert("pages".to_string(), json!(pages));
        }
    } else if work.item_type == "preprint" {
        if let Some(aid) = &work.arxiv_id {
            obj.insert("repository".to_string(), json!("arXiv"));
            obj.insert("archiveID".to_string(), json!(format!("arXiv:{aid}")));
        }
    } else if work.item_type == "book" {
        if let Some(isbn) = &work.isbn {
            obj.insert("ISBN".to_string(), json!(isbn));
        }
        if let Some(pub_name) = &work.publisher {
            obj.insert("publisher".to_string(), json!(pub_name));
        }
    }

    if let Some(abs) = &work.abstract_note {
        if !abs.is_empty() {
            obj.insert("abstractNote".to_string(), json!(abs));
        }
    }
    if let Some(u) = &work.url {
        obj.insert("url".to_string(), json!(u));
    }
    if let Some(ex) = extra {
        obj.insert("extra".to_string(), json!(ex));
    }
    obj.insert("citationKey".to_string(), json!(citation_key));
    obj.insert(
        "collections".to_string(),
        Value::Array(collections.iter().map(|c| json!(c)).collect()),
    );
    obj.insert(
        "tags".to_string(),
        Value::Array(tags.iter().map(|t| json!({"tag": t})).collect()),
    );

    Value::Object(obj)
}

fn merge_key_version(data_obj: &Value, key: &str, version: u64) -> Value {
    let mut map = data_obj.as_object().cloned().unwrap_or_default();
    map.insert("key".to_string(), json!(key));
    map.insert("version".to_string(), json!(version));
    Value::Object(map)
}

fn apply_patch_to_raw_json(raw_json: &str, patch: &Map<String, Value>, new_version: u64) -> String {
    let mut root: Value = serde_json::from_str(raw_json).unwrap_or_else(|_| json!({}));
    if let Some(root_obj) = root.as_object_mut() {
        root_obj.insert("version".to_string(), json!(new_version));
        let data_val = root_obj.entry("data").or_insert_with(|| json!({}));
        if let Some(data_obj) = data_val.as_object_mut() {
            data_obj.insert("version".to_string(), json!(new_version));
            for (k, v) in patch {
                data_obj.insert(k.clone(), v.clone());
            }
        }
    }
    root.to_string()
}

fn merge_source_records(
    req: &IngestWorkRequest,
    class: &QueryClassification,
    records: Vec<PartialSourceRecord>,
) -> NormalizedWork {
    // Precedence order for merging bibliographic fields:
    // Crossref > arXiv > OpenAlex > LoC > DOAB > OAPEN > OpenLibrary > GoogleBooks > CourtListener > translation-server > Unpaywall
    let source_rank = |name: &str| -> u8 {
        match name {
            "crossref" => 0,
            "arxiv" => 1,
            "openalex" => 2,
            "loc" => 3,
            "doab" => 4,
            "oapen" => 5,
            "openlibrary" => 6,
            "google_books" => 7,
            "courtlistener" => 8,
            "translation_server" => 9,
            "unpaywall" => 10,
            "citation_parser" => 11,
            _ => 12,
        }
    };

    let mut sorted = records;
    sorted.sort_by_key(|r| source_rank(&r.source));

    let mut out = NormalizedWork::default();
    for r in &sorted {
        if !out.sources_matched.contains(&r.source) {
            out.sources_matched.push(r.source.clone());
        }
    }

    // Item type: explicit override > CourtListener case > Crossref/arXiv/book catalogues > translation-server > journalArticle
    let is_case = sorted
        .iter()
        .any(|r| r.item_type.as_deref() == Some("case"));
    out.item_type = req
        .item_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            if is_case {
                Some("case".to_string())
            } else {
                sorted.iter().find_map(|r| r.item_type.clone())
            }
        })
        .unwrap_or_else(|| match class {
            QueryClassification::Arxiv { .. } => "preprint".to_string(),
            QueryClassification::Isbn { .. } => "book".to_string(),
            QueryClassification::Url { .. } => "webpage".to_string(),
            _ => "journalArticle".to_string(),
        });

    let raw_title = sorted
        .iter()
        .find_map(|r| r.title.as_deref().map(str::trim).filter(|s| !s.is_empty()))
        .or_else(|| {
            req.title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");
    out.title = clean_scholarly_text(raw_title, false);

    // Date precedence: Crossref published-print > Crossref published-online > Crossref published > other sources (preserving print over translation-server online date)
    out.published_print = sorted.iter().find_map(|r| r.published_print.clone());
    out.published_online = sorted.iter().find_map(|r| r.published_online.clone());
    let fallback_date = sorted.iter().find_map(|r| r.published_other.clone());
    out.date = out
        .published_print
        .clone()
        .or_else(|| out.published_online.clone())
        .or(fallback_date)
        .or_else(|| req.year.map(|y| y.to_string()));
    out.year = parse_year(out.date.as_deref()).or(req.year);

    out.doi = sorted
        .iter()
        .find_map(|r| r.doi.clone())
        .or_else(|| match class {
            QueryClassification::Doi { doi, .. } | QueryClassification::Arxiv { doi, .. } => {
                Some(doi.clone())
            }
            QueryClassification::Url { doi, .. } => doi.clone(),
            _ => None,
        });
    out.isbn = sorted
        .iter()
        .find_map(|r| r.isbn.clone())
        .or_else(|| match class {
            QueryClassification::Isbn { isbn } => Some(isbn.clone()),
            _ => None,
        });
    out.arxiv_id = sorted
        .iter()
        .find_map(|r| r.arxiv_id.clone())
        .or_else(|| match class {
            QueryClassification::Arxiv { arxiv_id, .. } => Some(arxiv_id.clone()),
            QueryClassification::Doi { arxiv_id, .. }
            | QueryClassification::Url { arxiv_id, .. } => arxiv_id.clone(),
            _ => None,
        });

    // Creators: prefer richest creator list; enrich ORCIDs from any other source
    let mut best_creators = sorted
        .iter()
        .find(|r| !r.creators.is_empty())
        .map(|r| r.creators.clone())
        .unwrap_or_default();
    if best_creators.is_empty() && !req.authors.is_empty() {
        best_creators = req
            .authors
            .iter()
            .filter_map(|a| parse_freeform_creator(a))
            .collect();
    }
    for r in &sorted {
        for c_other in &r.creators {
            if let Some(orcid) = &c_other.orcid {
                let target_last = c_other.surname_key();
                for c in &mut best_creators {
                    if c.orcid.is_none()
                        && !target_last.is_empty()
                        && c.surname_key() == target_last
                    {
                        c.orcid = Some(orcid.clone());
                    }
                }
            }
        }
    }
    out.creators = best_creators;

    // Clean scholarly metadata fields with up to 5 HTML entity unescape passes (+ JATS strip on abstract)
    out.publication_title = sorted
        .iter()
        .find_map(|r| r.publication_title.clone())
        .map(|s| clean_scholarly_text(&s, false))
        .filter(|s| !s.is_empty());
    out.journal_abbreviation = sorted
        .iter()
        .find_map(|r| r.journal_abbreviation.clone())
        .map(|s| clean_scholarly_text(&s, false))
        .filter(|s| !s.is_empty());
    out.publisher = sorted
        .iter()
        .find_map(|r| r.publisher.clone())
        .map(|s| clean_scholarly_text(&s, false))
        .filter(|s| !s.is_empty());
    out.volume = sorted.iter().find_map(|r| r.volume.clone());
    out.issue = sorted.iter().find_map(|r| r.issue.clone());
    out.pages = sorted.iter().find_map(|r| r.pages.clone());

    out.abstract_note = sorted
        .iter()
        .filter_map(|r| r.abstract_note.as_deref())
        .map(|s| clean_scholarly_text(s, true))
        .find(|s| !s.is_empty());

    for r in &sorted {
        for f in &r.funders {
            if !out
                .funders
                .iter()
                .any(|existing| existing.name.eq_ignore_ascii_case(&f.name))
            {
                out.funders.push(f.clone());
            }
        }
        out.extra_lines.extend(r.extra_lines.clone());
    }

    // Legal case fields
    out.case_name = sorted.iter().find_map(|r| r.case_name.clone());
    out.court = sorted.iter().find_map(|r| r.court.clone());
    out.docket_number = sorted.iter().find_map(|r| r.docket_number.clone());
    out.reporter = sorted.iter().find_map(|r| r.reporter.clone());
    out.reporter_volume = sorted.iter().find_map(|r| r.reporter_volume.clone());
    out.first_page = sorted.iter().find_map(|r| r.first_page.clone());

    out.url = sorted
        .iter()
        .find_map(|r| r.url.clone())
        .or_else(|| {
            req.url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .or_else(|| out.doi.as_ref().map(|d| format!("https://doi.org/{d}")))
        .or_else(|| match class {
            QueryClassification::Url { url, .. } => Some(url.clone()),
            _ => None,
        });

    out.publisher_url = out
        .doi
        .as_ref()
        .map(|d| format!("https://doi.org/{d}"))
        .or_else(|| out.url.clone());
    out.libkey_url = out.doi.as_ref().map(|d| format!("https://libkey.io/{d}"));

    for r in &sorted {
        for (u, host_type) in &r.pdf_urls {
            let trimmed = u.trim();
            if trimmed.is_empty() {
                continue;
            }
            out.pdf_candidates.push(PdfCandidate {
                url: trimmed.to_string(),
                host_type: host_type.clone(),
                source: r.source.clone(),
                tier: classify_pdf_url_tier(trimmed, host_type.as_deref()),
            });
        }
    }

    out
}

fn parse_crossref_work(msg: &Value) -> Option<PartialSourceRecord> {
    if !msg.is_object() {
        return None;
    }
    let title = msg
        .get("title")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .map(str::to_string);
    let doi = msg
        .get("DOI")
        .and_then(Value::as_str)
        .and_then(normalize_doi);
    let isbn = msg
        .get("ISBN")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .and_then(normalize_isbn);

    let cr_type = msg.get("type").and_then(Value::as_str).unwrap_or("");
    let item_type = Some(
        match cr_type {
            "book" | "monograph" | "edited-book" => "book",
            "book-chapter" => "bookSection",
            "proceedings-article" => "conferencePaper",
            "posted-content" => "preprint",
            "report" => "report",
            _ => "journalArticle",
        }
        .to_string(),
    );

    let mut creators = Vec::new();
    if let Some(arr) = msg.get("author").and_then(Value::as_array) {
        for a in arr {
            let given = a
                .get("given")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let family = a
                .get("family")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let name = a
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let orcid = a
                .get("ORCID")
                .and_then(Value::as_str)
                .map(strip_orcid_prefix)
                .filter(|s| !s.is_empty());
            if given.is_some() || family.is_some() || name.is_some() {
                creators.push(ZoteroCreator {
                    creator_type: "author".to_string(),
                    first_name: given,
                    last_name: family,
                    name,
                    orcid,
                });
            }
        }
    }

    let mut funders = Vec::new();
    if let Some(arr) = msg.get("funder").and_then(Value::as_array) {
        for f in arr {
            let Some(name) = f
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let awards = f
                .get("award")
                .and_then(Value::as_array)
                .map(|aw| {
                    aw.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            funders.push(FunderInfo {
                name: name.to_string(),
                awards,
            });
        }
    }

    let published_print = parse_crossref_date_parts(msg.get("published-print"));
    let published_online = parse_crossref_date_parts(msg.get("published-online"));
    let published_other = parse_crossref_date_parts(msg.get("published"))
        .or_else(|| parse_crossref_date_parts(msg.get("issued")));

    let mut pdf_urls = Vec::new();
    if let Some(links) = msg.get("link").and_then(Value::as_array) {
        for link in links {
            let ct = link
                .get("content-type")
                .and_then(Value::as_str)
                .unwrap_or("");
            if ct.contains("pdf") || ct == "unspecified" {
                if let Some(u) = link.get("URL").and_then(Value::as_str) {
                    pdf_urls.push((u.to_string(), None));
                }
            }
        }
    }

    Some(PartialSourceRecord {
        source: "crossref".to_string(),
        item_type,
        title,
        creators,
        published_print,
        published_online,
        published_other,
        doi,
        isbn,
        url: msg.get("URL").and_then(Value::as_str).map(str::to_string),
        publication_title: msg
            .get("container-title")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .map(str::to_string),
        journal_abbreviation: msg
            .get("short-container-title")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .map(str::to_string),
        publisher: msg
            .get("publisher")
            .and_then(Value::as_str)
            .map(str::to_string),
        volume: msg
            .get("volume")
            .and_then(Value::as_str)
            .map(str::to_string),
        issue: msg.get("issue").and_then(Value::as_str).map(str::to_string),
        pages: msg.get("page").and_then(Value::as_str).map(str::to_string),
        abstract_note: msg
            .get("abstract")
            .and_then(Value::as_str)
            .map(str::to_string),
        funders,
        pdf_urls,
        ..Default::default()
    })
}

fn parse_crossref_date_parts(val: Option<&Value>) -> Option<String> {
    let parts = val?.get("date-parts")?.as_array()?.first()?.as_array()?;
    let y = parts.first()?.as_i64()?;
    match (
        parts.get(1).and_then(Value::as_i64),
        parts.get(2).and_then(Value::as_i64),
    ) {
        (Some(m), Some(d)) => Some(format!("{y:04}-{m:02}-{d:02}")),
        (Some(m), None) => Some(format!("{y:04}-{m:02}")),
        _ => Some(format!("{y:04}")),
    }
}

fn parse_openalex_work(val: &Value) -> Option<PartialSourceRecord> {
    if !val.is_object() {
        return None;
    }
    let title = val
        .get("title")
        .or_else(|| val.get("display_name"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let doi = val
        .get("doi")
        .and_then(Value::as_str)
        .and_then(normalize_doi);
    let oa_type = val.get("type").and_then(Value::as_str).unwrap_or("");
    let item_type = Some(
        match oa_type {
            "book" | "monograph" => "book",
            "book-chapter" => "bookSection",
            "preprint" => "preprint",
            "report" => "report",
            _ => "journalArticle",
        }
        .to_string(),
    );

    let mut creators = Vec::new();
    if let Some(arr) = val.get("authorships").and_then(Value::as_array) {
        for a in arr {
            let author_obj = a.get("author");
            let disp = author_obj
                .and_then(|au| au.get("display_name"))
                .or_else(|| a.get("raw_author_name"))
                .and_then(Value::as_str);
            let orcid = author_obj
                .and_then(|au| au.get("orcid"))
                .and_then(Value::as_str)
                .map(strip_orcid_prefix)
                .filter(|s| !s.is_empty());
            if let Some(name) = disp {
                if let Some(mut c) = parse_freeform_creator(name) {
                    c.orcid = orcid;
                    creators.push(c);
                }
            }
        }
    }

    let bib = val.get("biblio");
    let first_p = bib
        .and_then(|b| b.get("first_page"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let last_p = bib
        .and_then(|b| b.get("last_page"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let pages = match (first_p, last_p) {
        (Some(f), Some(l)) if f != l => Some(format!("{f}-{l}")),
        (Some(f), _) => Some(f.to_string()),
        _ => None,
    };

    let mut pdf_urls = Vec::new();
    if let Some(best) = val.get("best_oa_location") {
        let ht = best
            .get("source")
            .and_then(|s| s.get("type"))
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(u) = best.get("pdf_url").and_then(Value::as_str) {
            pdf_urls.push((u.to_string(), ht));
        }
    }
    if let Some(locs) = val.get("locations").and_then(Value::as_array) {
        for loc in locs {
            let ht = loc
                .get("source")
                .and_then(|s| s.get("type"))
                .and_then(Value::as_str)
                .map(str::to_string);
            if let Some(u) = loc.get("pdf_url").and_then(Value::as_str) {
                pdf_urls.push((u.to_string(), ht));
            }
        }
    }
    if let Some(u) = val
        .get("open_access")
        .and_then(|o| o.get("oa_url"))
        .and_then(Value::as_str)
    {
        pdf_urls.push((u.to_string(), None));
    }

    let abstract_note = val
        .get("abstract_inverted_index")
        .and_then(crate::openalex::reconstruct_abstract);

    Some(PartialSourceRecord {
        source: "openalex".to_string(),
        item_type,
        title,
        creators,
        published_other: val
            .get("publication_date")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                val.get("publication_year")
                    .and_then(Value::as_i64)
                    .map(|y| y.to_string())
            }),
        doi,
        publication_title: val
            .get("primary_location")
            .and_then(|pl| pl.get("source"))
            .and_then(|s| s.get("display_name"))
            .and_then(Value::as_str)
            .map(str::to_string),
        volume: bib
            .and_then(|b| b.get("volume"))
            .and_then(Value::as_str)
            .map(str::to_string),
        issue: bib
            .and_then(|b| b.get("issue"))
            .and_then(Value::as_str)
            .map(str::to_string),
        pages,
        abstract_note,
        pdf_urls,
        ..Default::default()
    })
}

fn parse_unpaywall_work(val: &Value) -> Option<PartialSourceRecord> {
    if !val.is_object() {
        return None;
    }
    let mut pdf_urls = Vec::new();
    if let Some(best) = val.get("best_oa_location") {
        let ht = best
            .get("host_type")
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(u) = best.get("url_for_pdf").and_then(Value::as_str) {
            pdf_urls.push((u.to_string(), ht));
        }
    }
    if let Some(locs) = val.get("oa_locations").and_then(Value::as_array) {
        for loc in locs {
            let ht = loc
                .get("host_type")
                .and_then(Value::as_str)
                .map(str::to_string);
            if let Some(u) = loc.get("url_for_pdf").and_then(Value::as_str) {
                pdf_urls.push((u.to_string(), ht));
            }
        }
    }

    Some(PartialSourceRecord {
        source: "unpaywall".to_string(),
        title: val.get("title").and_then(Value::as_str).map(str::to_string),
        doi: val
            .get("doi")
            .and_then(Value::as_str)
            .and_then(normalize_doi),
        published_other: val
            .get("published_date")
            .and_then(Value::as_str)
            .map(str::to_string),
        publication_title: val
            .get("journal_name")
            .and_then(Value::as_str)
            .map(str::to_string),
        publisher: val
            .get("publisher")
            .and_then(Value::as_str)
            .map(str::to_string),
        pdf_urls,
        ..Default::default()
    })
}

fn parse_dspace_item(
    val: &Value,
    source_name: &str,
    base_url: &str,
) -> Option<PartialSourceRecord> {
    let mut title = val.get("name").and_then(Value::as_str).map(str::to_string);
    let mut creators = Vec::new();
    let mut doi = None;
    let mut isbn = None;
    let mut publisher = None;
    let mut date = None;
    let mut abstract_note = None;

    if let Some(meta) = val.get("metadata").and_then(Value::as_array) {
        for entry in meta {
            let k = entry
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let Some(v) = entry
                .get("value")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            match k.as_str() {
                "dc.title" => title = Some(v.to_string()),
                "dc.contributor.author" | "dc.creator" => {
                    if let Some(c) = parse_freeform_creator(v) {
                        creators.push(c);
                    }
                }
                "dc.identifier.doi" | "oapen.identifier.doi" => {
                    doi = doi.or_else(|| normalize_doi(v));
                }
                "dc.identifier.isbn" => {
                    isbn = isbn.or_else(|| normalize_isbn(v));
                }
                "dc.publisher" | "publisher.name" => {
                    publisher = publisher.or_else(|| Some(v.to_string()));
                }
                "dc.date.issued" => {
                    date = date.or_else(|| Some(v.to_string()));
                }
                "dc.description.abstract" | "dc.description" => {
                    abstract_note = abstract_note.or_else(|| Some(v.to_string()));
                }
                _ => {}
            }
        }
    }

    let mut pdf_urls = Vec::new();
    if let Some(bits) = val.get("bitstreams").and_then(Value::as_array) {
        for b in bits {
            let mime = b.get("mimeType").and_then(Value::as_str).unwrap_or("");
            let name = b.get("name").and_then(Value::as_str).unwrap_or("");
            if mime.contains("pdf") || name.to_ascii_lowercase().ends_with(".pdf") {
                if let Some(link) = b.get("retrieveLink").and_then(Value::as_str) {
                    let full = if link.starts_with("http") {
                        link.to_string()
                    } else {
                        format!("{base_url}/{}", link.trim_start_matches('/'))
                    };
                    pdf_urls.push((full, Some("repository".to_string())));
                }
            }
        }
    }

    title.as_ref()?;
    Some(PartialSourceRecord {
        source: source_name.to_string(),
        item_type: Some("book".to_string()),
        title,
        creators,
        published_other: date,
        doi,
        isbn,
        publisher,
        abstract_note,
        pdf_urls,
        ..Default::default()
    })
}

fn parse_openlibrary_book(val: &Value, fallback_isbn: Option<&str>) -> Option<PartialSourceRecord> {
    let title = val.get("title").and_then(Value::as_str)?.to_string();
    let creators = val
        .get("authors")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|a| a.get("name").and_then(Value::as_str))
                .filter_map(parse_freeform_creator)
                .collect()
        })
        .unwrap_or_default();
    let publisher = val
        .get("publishers")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let isbn = val
        .get("identifiers")
        .and_then(|ids| ids.get("isbn_13").or_else(|| ids.get("isbn_10")))
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .and_then(normalize_isbn)
        .or_else(|| fallback_isbn.map(str::to_string));
    Some(PartialSourceRecord {
        source: "openlibrary".to_string(),
        item_type: Some("book".to_string()),
        title: Some(title),
        creators,
        published_other: val
            .get("publish_date")
            .and_then(Value::as_str)
            .map(str::to_string),
        isbn,
        url: val.get("url").and_then(Value::as_str).map(str::to_string),
        publisher,
        ..Default::default()
    })
}

fn parse_openlibrary_doc(doc: &Value) -> Option<PartialSourceRecord> {
    let title = doc.get("title").and_then(Value::as_str)?.to_string();
    let creators = doc
        .get("author_name")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter_map(parse_freeform_creator)
                .collect()
        })
        .unwrap_or_default();
    let isbn = doc
        .get("isbn")
        .and_then(Value::as_array)
        .and_then(|a| a.iter().filter_map(Value::as_str).find_map(normalize_isbn));
    let publisher = doc
        .get("publisher")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .map(str::to_string);
    let published_other = doc
        .get("first_publish_year")
        .and_then(Value::as_i64)
        .map(|y| y.to_string());
    Some(PartialSourceRecord {
        source: "openlibrary".to_string(),
        item_type: Some("book".to_string()),
        title: Some(title),
        creators,
        published_other,
        isbn,
        publisher,
        ..Default::default()
    })
}

fn parse_google_books_volume(val: &Value) -> Option<PartialSourceRecord> {
    let info = val.get("volumeInfo")?;
    let raw_title = info.get("title").and_then(Value::as_str)?;
    let title = match info.get("subtitle").and_then(Value::as_str) {
        Some(sub) if !sub.trim().is_empty() => format!("{raw_title}: {sub}"),
        _ => raw_title.to_string(),
    };
    let creators = info
        .get("authors")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter_map(parse_freeform_creator)
                .collect()
        })
        .unwrap_or_default();
    let isbn = info
        .get("industryIdentifiers")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .filter_map(|id| id.get("identifier").and_then(Value::as_str))
                .find_map(normalize_isbn)
        });
    let mut pdf_urls = Vec::new();
    if let Some(dl) = val
        .get("accessInfo")
        .and_then(|a| a.get("pdf"))
        .and_then(|p| p.get("downloadLink"))
        .and_then(Value::as_str)
    {
        pdf_urls.push((dl.to_string(), None));
    }

    Some(PartialSourceRecord {
        source: "google_books".to_string(),
        item_type: Some("book".to_string()),
        title: Some(title),
        creators,
        published_other: info
            .get("publishedDate")
            .and_then(Value::as_str)
            .map(str::to_string),
        isbn,
        url: info
            .get("infoLink")
            .and_then(Value::as_str)
            .map(str::to_string),
        publisher: info
            .get("publisher")
            .and_then(Value::as_str)
            .map(str::to_string),
        abstract_note: info
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_string),
        pdf_urls,
        ..Default::default()
    })
}

/// Parse LoC SRU MARCXML response records using `quick-xml`.
fn parse_loc_marcxml_records(xml: &str) -> Vec<PartialSourceRecord> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut out = Vec::new();
    let mut in_record = false;
    let mut current_tag = String::new();
    let mut current_sub = String::new();
    let mut buf = Vec::new();

    let mut title_a = String::new();
    let mut title_b = String::new();
    let mut creators: Vec<ZoteroCreator> = Vec::new();
    let mut isbn: Option<String> = None;
    let mut publisher: Option<String> = None;
    let mut date: Option<String> = None;
    let mut abstract_note: Option<String> = None;
    let mut url: Option<String> = None;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let local = e.local_name();
                match local.as_ref() {
                    b"record" => {
                        in_record = true;
                        title_a.clear();
                        title_b.clear();
                        creators.clear();
                        isbn = None;
                        publisher = None;
                        date = None;
                        abstract_note = None;
                        url = None;
                    }
                    b"datafield" if in_record => {
                        current_tag.clear();
                        for attr in e.attributes().flatten() {
                            if attr.key.local_name().as_ref() == b"tag" {
                                current_tag = String::from_utf8_lossy(&attr.value).to_string();
                            }
                        }
                    }
                    b"subfield" if in_record => {
                        current_sub.clear();
                        for attr in e.attributes().flatten() {
                            if attr.key.local_name().as_ref() == b"code" {
                                current_sub = String::from_utf8_lossy(&attr.value).to_string();
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(e))
                if in_record && !current_tag.is_empty() && !current_sub.is_empty() =>
            {
                if let Ok(text) = e.unescape() {
                    let val = text.trim();
                    if !val.is_empty() {
                        match (current_tag.as_str(), current_sub.as_str()) {
                            ("020", "a") => {
                                let candidate = val.split_whitespace().next().unwrap_or(val);
                                if isbn.is_none() {
                                    isbn = normalize_isbn(candidate);
                                }
                            }
                            ("100" | "700", "a") => {
                                if let Some(c) =
                                    parse_freeform_creator(val.trim_end_matches([',', '.']))
                                {
                                    creators.push(c);
                                }
                            }
                            ("110", "a") => {
                                creators.push(ZoteroCreator {
                                    creator_type: "author".to_string(),
                                    first_name: None,
                                    last_name: None,
                                    name: Some(val.trim_end_matches([',', '.']).to_string()),
                                    orcid: None,
                                });
                            }
                            ("245", "a") => {
                                title_a = val.trim_end_matches(['/', ':', ' ']).to_string()
                            }
                            ("245", "b") => {
                                title_b = val.trim_end_matches(['/', ':', ' ']).to_string()
                            }
                            ("260" | "264", "b") => {
                                if publisher.is_none() {
                                    publisher =
                                        Some(val.trim_end_matches([',', ';', '.']).to_string());
                                }
                            }
                            ("260" | "264", "c") => {
                                if date.is_none() {
                                    date = Some(
                                        val.trim_matches(|c: char| !c.is_ascii_alphanumeric())
                                            .to_string(),
                                    );
                                }
                            }
                            ("520", "a") => {
                                if abstract_note.is_none() {
                                    abstract_note = Some(val.to_string());
                                }
                            }
                            ("856", "u") if url.is_none() => {
                                url = Some(val.to_string());
                            }
                            _ => {}
                        }
                    }
                }
            }
            Ok(Event::End(e)) => {
                let local = e.local_name();
                match local.as_ref() {
                    b"subfield" => current_sub.clear(),
                    b"datafield" => current_tag.clear(),
                    b"record" if in_record => {
                        in_record = false;
                        let full_title = match (title_a.is_empty(), title_b.is_empty()) {
                            (false, false) => Some(format!("{title_a}: {title_b}")),
                            (false, true) => Some(title_a.clone()),
                            _ => None,
                        };
                        if full_title.is_some() {
                            let pdf_urls = url
                                .as_ref()
                                .filter(|u| u.to_ascii_lowercase().ends_with(".pdf"))
                                .map(|u| vec![(u.clone(), None)])
                                .unwrap_or_default();
                            out.push(PartialSourceRecord {
                                source: "loc".to_string(),
                                item_type: Some("book".to_string()),
                                title: full_title,
                                creators: creators.clone(),
                                published_other: date.clone(),
                                isbn: isbn.clone(),
                                url: url.clone(),
                                publisher: publisher.clone(),
                                abstract_note: abstract_note.clone(),
                                pdf_urls,
                                ..Default::default()
                            });
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

/// Parse arXiv Atom XML feed entries using `quick-xml`.
fn parse_arxiv_atom_xml(xml: &str) -> Vec<PartialSourceRecord> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut out = Vec::new();
    let mut in_entry = false;
    let mut in_author = false;
    let mut current_el = String::new();
    let mut buf = Vec::new();

    let mut id_url = String::new();
    let mut title = String::new();
    let mut summary = String::new();
    let mut published = String::new();
    let mut doi = None;
    let mut creators = Vec::new();
    let mut pdf_urls = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let local = String::from_utf8_lossy(e.local_name().as_ref()).to_string();
                match local.as_str() {
                    "entry" => {
                        in_entry = true;
                        id_url.clear();
                        title.clear();
                        summary.clear();
                        published.clear();
                        doi = None;
                        creators.clear();
                        pdf_urls.clear();
                    }
                    "author" if in_entry => in_author = true,
                    "link" if in_entry => {
                        let mut href = None;
                        let mut title_attr = None;
                        let mut type_attr = None;
                        for attr in e.attributes().flatten() {
                            match attr.key.local_name().as_ref() {
                                b"href" => {
                                    href = Some(String::from_utf8_lossy(&attr.value).to_string())
                                }
                                b"title" => {
                                    title_attr =
                                        Some(String::from_utf8_lossy(&attr.value).to_string())
                                }
                                b"type" => {
                                    type_attr =
                                        Some(String::from_utf8_lossy(&attr.value).to_string())
                                }
                                _ => {}
                            }
                        }
                        if let Some(h) = href {
                            if title_attr.as_deref() == Some("pdf")
                                || type_attr.as_deref() == Some("application/pdf")
                            {
                                pdf_urls.push((h, Some("repository".to_string())));
                            }
                        }
                    }
                    other if in_entry => current_el = other.to_string(),
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) if in_entry => {
                if e.local_name().as_ref() == b"link" {
                    let mut href = None;
                    let mut title_attr = None;
                    let mut type_attr = None;
                    for attr in e.attributes().flatten() {
                        match attr.key.local_name().as_ref() {
                            b"href" => {
                                href = Some(String::from_utf8_lossy(&attr.value).to_string())
                            }
                            b"title" => {
                                title_attr = Some(String::from_utf8_lossy(&attr.value).to_string())
                            }
                            b"type" => {
                                type_attr = Some(String::from_utf8_lossy(&attr.value).to_string())
                            }
                            _ => {}
                        }
                    }
                    if let Some(h) = href {
                        if title_attr.as_deref() == Some("pdf")
                            || type_attr.as_deref() == Some("application/pdf")
                        {
                            pdf_urls.push((h, Some("repository".to_string())));
                        }
                    }
                }
            }
            Ok(Event::Text(e)) if in_entry && !current_el.is_empty() => {
                if let Ok(text) = e.unescape() {
                    let val = text.trim();
                    if !val.is_empty() {
                        match (in_author, current_el.as_str()) {
                            (true, "name") => {
                                if let Some(c) = parse_freeform_creator(val) {
                                    creators.push(c);
                                }
                            }
                            (false, "id") => id_url = val.to_string(),
                            (false, "title") => {
                                if !title.is_empty() {
                                    title.push(' ');
                                }
                                title.push_str(val);
                            }
                            (false, "summary") => {
                                if !summary.is_empty() {
                                    summary.push(' ');
                                }
                                summary.push_str(val);
                            }
                            (false, "published") => {
                                if published.is_empty() {
                                    published = val.chars().take(10).collect();
                                }
                            }
                            (false, "doi") => doi = normalize_doi(val),
                            _ => {}
                        }
                    }
                }
            }
            Ok(Event::End(e)) => {
                let local = String::from_utf8_lossy(e.local_name().as_ref()).to_string();
                match local.as_str() {
                    "author" => in_author = false,
                    "entry" if in_entry => {
                        in_entry = false;
                        if !title.trim().is_empty() {
                            let arxiv_id = extract_arxiv_from_url(&id_url);
                            if pdf_urls.is_empty() {
                                if let Some(aid) = &arxiv_id {
                                    pdf_urls.push((
                                        format!("https://arxiv.org/pdf/{aid}.pdf"),
                                        Some("repository".to_string()),
                                    ));
                                }
                            }
                            let eff_doi = doi.clone().or_else(|| {
                                arxiv_id.as_ref().map(|aid| format!("10.48550/arxiv.{aid}"))
                            });
                            out.push(PartialSourceRecord {
                                source: "arxiv".to_string(),
                                item_type: Some("preprint".to_string()),
                                title: Some(title.split_whitespace().collect::<Vec<_>>().join(" ")),
                                creators: creators.clone(),
                                published_other: if published.is_empty() {
                                    None
                                } else {
                                    Some(published.clone())
                                },
                                doi: eff_doi,
                                arxiv_id,
                                url: if id_url.is_empty() {
                                    None
                                } else {
                                    Some(id_url.clone())
                                },
                                abstract_note: if summary.trim().is_empty() {
                                    None
                                } else {
                                    Some(summary.split_whitespace().collect::<Vec<_>>().join(" "))
                                },
                                pdf_urls: pdf_urls.clone(),
                                ..Default::default()
                            });
                        }
                    }
                    _ => current_el.clear(),
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

fn parse_courtlistener_result(val: &Value, base_url: &str) -> Option<PartialSourceRecord> {
    let case_name = val
        .get("caseName")
        .or_else(|| val.get("case_name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let court = val
        .get("court")
        .or_else(|| val.get("court_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let date = val
        .get("dateFiled")
        .or_else(|| val.get("date_filed"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let docket_number = val
        .get("docketNumber")
        .or_else(|| val.get("docket_number"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let citation = val
        .get("citation")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .map(str::to_string);
    let url = val.get("absolute_url").and_then(Value::as_str).map(|u| {
        if u.starts_with("http") {
            u.to_string()
        } else {
            let host_root = url::Url::parse(base_url)
                .ok()
                .map(|p| format!("{}://{}", p.scheme(), p.host_str().unwrap_or("")))
                .unwrap_or_else(|| "https://www.courtlistener.com".to_string());
            format!("{host_root}{u}")
        }
    });

    let mut pdf_urls = Vec::new();
    if let Some(dl) = val
        .get("download_url")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        pdf_urls.push((dl.to_string(), Some("repository".to_string())));
    }
    if let Some(ops) = val.get("opinions").and_then(Value::as_array) {
        for op in ops {
            if let Some(dl) = op
                .get("download_url")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                pdf_urls.push((dl.to_string(), Some("repository".to_string())));
            }
        }
    }

    let creators = court
        .as_ref()
        .map(|c| {
            vec![ZoteroCreator {
                creator_type: "author".to_string(),
                first_name: None,
                last_name: None,
                name: Some(c.clone()),
                orcid: None,
            }]
        })
        .unwrap_or_default();

    Some(PartialSourceRecord {
        source: "courtlistener".to_string(),
        item_type: Some("case".to_string()),
        title: Some(case_name.clone()),
        creators,
        published_other: date,
        url,
        abstract_note: val
            .get("snippet")
            .and_then(Value::as_str)
            .map(str::to_string),
        case_name: Some(case_name),
        court,
        docket_number,
        reporter: citation,
        pdf_urls,
        ..Default::default()
    })
}

fn parse_translation_server_item(val: &Value) -> Option<PartialSourceRecord> {
    if !val.is_object() {
        return None;
    }
    let title = val
        .get("title")
        .or_else(|| val.get("caseName"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let creators = val
        .get("creators")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|c| {
                    let ct = c
                        .get("creatorType")
                        .and_then(Value::as_str)
                        .unwrap_or("author")
                        .to_string();
                    let first = c
                        .get("firstName")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let last = c
                        .get("lastName")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let name = c
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    if first.is_some() || last.is_some() || name.is_some() {
                        Some(ZoteroCreator {
                            creator_type: ct,
                            first_name: first,
                            last_name: last,
                            name,
                            orcid: None,
                        })
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    let mut pdf_urls = Vec::new();
    if let Some(atts) = val.get("attachments").and_then(Value::as_array) {
        for att in atts {
            let mime = att.get("mimeType").and_then(Value::as_str).unwrap_or("");
            if mime.contains("pdf") {
                if let Some(u) = att.get("url").and_then(Value::as_str) {
                    pdf_urls.push((u.to_string(), None));
                }
            }
        }
    }

    Some(PartialSourceRecord {
        source: "translation_server".to_string(),
        item_type: val
            .get("itemType")
            .and_then(Value::as_str)
            .map(str::to_string),
        title,
        creators,
        published_other: val.get("date").and_then(Value::as_str).map(str::to_string),
        doi: val
            .get("DOI")
            .and_then(Value::as_str)
            .and_then(normalize_doi),
        isbn: val
            .get("ISBN")
            .and_then(Value::as_str)
            .and_then(normalize_isbn),
        url: val.get("url").and_then(Value::as_str).map(str::to_string),
        publication_title: val
            .get("publicationTitle")
            .and_then(Value::as_str)
            .map(str::to_string),
        journal_abbreviation: val
            .get("journalAbbreviation")
            .and_then(Value::as_str)
            .map(str::to_string),
        publisher: val
            .get("publisher")
            .and_then(Value::as_str)
            .map(str::to_string),
        volume: val
            .get("volume")
            .and_then(Value::as_str)
            .map(str::to_string),
        issue: val.get("issue").and_then(Value::as_str).map(str::to_string),
        pages: val.get("pages").and_then(Value::as_str).map(str::to_string),
        abstract_note: val
            .get("abstractNote")
            .and_then(Value::as_str)
            .map(str::to_string),
        pdf_urls,
        ..Default::default()
    })
}

fn pick_best_match(
    candidates: Vec<PartialSourceRecord>,
    query: &str,
) -> Option<PartialSourceRecord> {
    let q_tokens: HashSet<String> = nfkd_ascii_tokens(query)
        .into_iter()
        .filter(|t| !ENGLISH_STOP_WORDS.contains(&t.as_str()))
        .collect();
    if q_tokens.is_empty() {
        return candidates.into_iter().next();
    }

    let mut best: Option<(usize, PartialSourceRecord)> = None;
    for cand in candidates {
        let mut text = cand.title.clone().unwrap_or_default();
        for c in &cand.creators {
            text.push(' ');
            text.push_str(&c.display_name());
        }
        if let Some(d) = &cand.published_other {
            text.push(' ');
            text.push_str(d);
        }
        let cand_tokens: HashSet<String> = nfkd_ascii_tokens(&text).into_iter().collect();
        let overlap = q_tokens.intersection(&cand_tokens).count();
        if overlap == 0 {
            continue;
        }
        if best.as_ref().is_none_or(|(b_score, _)| overlap > *b_score) {
            best = Some((overlap, cand));
        }
    }
    best.map(|(_, r)| r)
}

fn parse_freeform_creator(raw: &str) -> Option<ZoteroCreator> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((last, first)) = trimmed.split_once(',') {
        let l = last.trim();
        let f = first.trim();
        return Some(ZoteroCreator {
            creator_type: "author".to_string(),
            first_name: if f.is_empty() {
                None
            } else {
                Some(f.to_string())
            },
            last_name: if l.is_empty() {
                None
            } else {
                Some(l.to_string())
            },
            name: None,
            orcid: None,
        });
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() == 1 {
        return Some(ZoteroCreator {
            creator_type: "author".to_string(),
            first_name: None,
            last_name: Some(parts[0].to_string()),
            name: None,
            orcid: None,
        });
    }
    let last = parts.last()?.to_string();
    let first = parts[..parts.len() - 1].join(" ");
    Some(ZoteroCreator {
        creator_type: "author".to_string(),
        first_name: Some(first),
        last_name: Some(last),
        name: None,
        orcid: None,
    })
}

fn format_creators_for_db(creators: &[ZoteroCreator]) -> String {
    creators
        .iter()
        .filter_map(|c| {
            if let Some(name) = c.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                return Some(name.to_string());
            }
            match (
                c.last_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
                c.first_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
            ) {
                (Some(l), Some(f)) => Some(format!("{l}, {f}")),
                (Some(l), None) => Some(l.to_string()),
                (None, Some(f)) => Some(f.to_string()),
                (None, None) => None,
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn format_json_creators(val: &Value) -> String {
    let Some(arr) = val.as_array() else {
        return String::new();
    };
    arr.iter()
        .filter_map(|c| {
            if let Some(n) = c
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                return Some(n.to_string());
            }
            let l = c
                .get("lastName")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let f = c
                .get("firstName")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            match (l.is_empty(), f.is_empty()) {
                (false, false) => Some(format!("{l}, {f}")),
                (false, true) => Some(l.to_string()),
                (true, false) => Some(f.to_string()),
                (true, true) => None,
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn clean_nonempty_vec(items: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for s in items {
        let trimmed = s.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn current_mtime_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{LibraryProfile, LibraryType};
    use crate::embedder::{Embedder, MockEmbedder};
    use crate::sync::spawn_embedding_worker;
    use axum::body::Bytes;
    use axum::extract::{Path as AxPath, Query};
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::{get, patch, post, put};
    use axum::Router;
    use lopdf::content::{Content, Operation};
    use lopdf::{dictionary, Document, Object, Stream};
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    fn make_pdf_bytes(text: &str) -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
        });
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let content = Content {
            operations: vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![50.into(), 700.into()]),
                Operation::new("Tj", vec![Object::string_literal(text)]),
                Operation::new("ET", vec![]),
            ],
        };
        let stream_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
        let p1 = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            "Contents" => stream_id,
            "Resources" => resources_id,
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![p1.into()],
                "Count" => 1,
            }),
        );
        let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", catalog_id);
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        out
    }

    fn mock_upstream(base: &str) -> UpstreamConfig {
        UpstreamConfig {
            translation_url: Some(format!("{base}/translator")),
            openalex_api_key: None,
            openalex_base_url: format!("{base}/openalex"),
            unpaywall_email: Some("test@example.org".to_string()),
            unpaywall_base_url: format!("{base}/unpaywall"),
            crossref_base_url: format!("{base}/crossref"),
            doab_base_url: format!("{base}/doab"),
            oapen_base_url: format!("{base}/oapen"),
            openlibrary_base_url: format!("{base}/openlibrary"),
            google_books_base_url: format!("{base}/gbooks"),
            loc_sru_base_url: format!("{base}/loc"),
            courtlistener_base_url: format!("{base}/courtlistener"),
            courtlistener_api_key: Some("cl-token".to_string()),
            mistral_api_key: None,
            mistral_base_url: base.to_string(),
        }
    }

    fn test_profile(mode: ZoteroMode, base_url: &str) -> LibraryProfile {
        LibraryProfile {
            name: "test".to_string(),
            mode,
            library_type: LibraryType::Group,
            library_id: "777".to_string(),
            api_key: Some("zot-key".to_string()),
            api_base: format!("{base_url}/zotero"),
            stream_url: "wss://127.0.0.1:0".to_string(),
            local_url: format!("{base_url}/zotero"),
            db_path: PathBuf::from("/tmp/ingest-test.db"),
            vectors_path: PathBuf::from("/tmp/ingest-test.sq8"),
            allow_delete: false,
            sync_writeback_fulltext: false,
        }
    }

    #[test]
    fn citation_key_diacritics_stopwords_and_28_way_collision_disambiguation() {
        let db = Database::open_in_memory().unwrap();
        let creators = vec![ZoteroCreator {
            creator_type: "author".to_string(),
            first_name: Some("Łukasz".to_string()),
            last_name: Some("Müller".to_string()),
            name: None,
            orcid: None,
        }];
        let title = "The Governance of Algorithmic Systems in the Cloud";

        // 0th -> MullerGovernanceAlgorithmicSystems2024
        let k0 =
            generate_unique_citation_key(&creators, title, Some(2024), &db, "777", None).unwrap();
        assert_eq!(k0, "MullerGovernanceAlgorithmicSystems2024");

        // Insert 27 colliding keys: base + a..z
        for idx in 0..=26usize {
            let ck = if idx == 0 {
                k0.clone()
            } else {
                format!("{k0}{}", (b'a' + (idx - 1) as u8) as char)
            };
            db.upsert_item(&ItemRecord {
                item_key: format!("KEY{idx:02}"),
                library_id: "777".to_string(),
                parent_item_key: None,
                item_type: "journalArticle".to_string(),
                title: title.to_string(),
                creators: "Müller, Łukasz".to_string(),
                year: Some(2024),
                date_raw: Some("2024".to_string()),
                doi: None,
                citation_key: ck,
                abstract_text: String::new(),
                url: None,
                extra: None,
                bib_csl: None,
                status: "partial".to_string(),
                indexed_pages: 0,
                total_pages: 0,
                indexed_chars: 0,
                version: 1,
                raw_json: "{}".to_string(),
                tags: Vec::new(),
                collections: Vec::new(),
            })
            .unwrap();
        }

        // 28th -> ...202427
        let k27 =
            generate_unique_citation_key(&creators, title, Some(2024), &db, "777", None).unwrap();
        assert_eq!(k27, format!("{k0}27"));
    }

    #[test]
    fn cleans_jats_tags_and_loops_html_entities_and_ranks_green_oa_ahead_of_waf() {
        let dirty = "<jats:p>Algorithmic &amp;amp;amp; Legal &amp;lt;b&amp;gt;Review&amp;lt;/b&amp;gt; &#x2014; Part &amp;#39;I&amp;#39;</jats:p>";
        assert_eq!(
            clean_scholarly_text(dirty, true),
            "Algorithmic & Legal Review \u{2014} Part 'I'"
        );

        let mut cands = vec![
            PdfCandidate {
                url: "https://onlinelibrary.wiley.com/doi/pdf/10.1000/x".to_string(),
                host_type: Some("publisher".to_string()),
                source: "unpaywall".to_string(),
                tier: 99,
            },
            PdfCandidate {
                url: "https://www.sciencedirect.com/science/article/pii/123".to_string(),
                host_type: Some("publisher".to_string()),
                source: "openalex".to_string(),
                tier: 99,
            },
            PdfCandidate {
                url: "https://arxiv.org/pdf/2401.0001.pdf".to_string(),
                host_type: Some("repository".to_string()),
                source: "arxiv".to_string(),
                tier: 99,
            },
            PdfCandidate {
                url: "https://eprints.example.ac.uk/123/paper.pdf".to_string(),
                host_type: None,
                source: "unpaywall".to_string(),
                tier: 99,
            },
        ];
        rank_pdf_candidates_in_place(&mut cands);
        assert_eq!(cands[0].tier, 1);
        assert_eq!(cands[1].tier, 1);
        assert!(cands[2].tier > 1 && cands[3].tier == 3);
    }

    #[test]
    fn parses_loc_marcxml_and_arxiv_atom_xml_via_quick_xml() {
        let marc = r#"<?xml version="1.0" encoding="UTF-8"?>
        <zs:searchRetrieveResponse xmlns:zs="http://www.loc.gov/zing/srw/">
          <zs:records>
            <zs:record>
              <zs:recordData>
                <record xmlns="http://www.loc.gov/MARC21/slim">
                  <datafield tag="020" ind1=" " ind2=" "><subfield code="a">9780262043892 (hardcover)</subfield></datafield>
                  <datafield tag="100" ind1="1" ind2=" "><subfield code="a">Gillespie, Tarleton,</subfield></datafield>
                  <datafield tag="245" ind1="1" ind2="0"><subfield code="a">Custodians of the Internet :</subfield><subfield code="b">platforms, content moderation, and the hidden decisions that shape social media /</subfield></datafield>
                  <datafield tag="264" ind1=" " ind2="1"><subfield code="b">Yale University Press,</subfield><subfield code="c">2018.</subfield></datafield>
                </record>
              </zs:recordData>
            </zs:record>
          </zs:records>
        </zs:searchRetrieveResponse>"#;
        let loc_recs = parse_loc_marcxml_records(marc);
        assert_eq!(loc_recs.len(), 1);
        assert_eq!(loc_recs[0].isbn.as_deref(), Some("9780262043892"));
        assert_eq!(
            loc_recs[0].title.as_deref(),
            Some("Custodians of the Internet: platforms, content moderation, and the hidden decisions that shape social media")
        );
        assert_eq!(
            loc_recs[0].publisher.as_deref(),
            Some("Yale University Press")
        );

        let atom = r#"<?xml version="1.0" encoding="UTF-8"?>
        <feed xmlns="http://www.w3.org/2005/Atom" xmlns:arxiv="http://arxiv.org/schemas/atom">
          <entry>
            <id>http://arxiv.org/abs/2402.12345v1</id>
            <published>2024-02-19T12:00:00Z</published>
            <title>Constitutional AI Governance</title>
            <summary>We examine open governance mechanisms.</summary>
            <author><name>Ada Lovelace</name></author>
            <link title="pdf" href="http://arxiv.org/pdf/2402.12345v1" type="application/pdf"/>
          </entry>
        </feed>"#;
        let ax_recs = parse_arxiv_atom_xml(atom);
        assert_eq!(ax_recs.len(), 1);
        assert_eq!(ax_recs[0].arxiv_id.as_deref(), Some("2402.12345v1"));
        assert_eq!(
            ax_recs[0].pdf_urls[0].0,
            "http://arxiv.org/pdf/2402.12345v1"
        );
    }

    #[tokio::test]
    async fn ingest_work_merges_crossref_print_date_extra_repo_pdf_and_deduplicates_without_clutter(
    ) {
        let pdf_bytes = make_pdf_bytes("Green repository PDF content for platform regulation.");
        let pdf_for_repo = pdf_bytes.clone();

        let posted_items: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let patched_items: Arc<Mutex<Vec<(String, Value, String)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let waf_hits = Arc::new(AtomicUsize::new(0));
        let repo_hits = Arc::new(AtomicUsize::new(0));
        let next_key = Arc::new(AtomicUsize::new(1));

        let posted_ref = posted_items.clone();
        let patched_ref = patched_items.clone();
        let waf_hits_srv = waf_hits.clone();
        let repo_hits_srv = repo_hits.clone();
        let next_key_srv = next_key.clone();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let base_for_router = base_url.clone();

        let app = Router::new()
            .route(
                "/crossref/works/{*doi}",
                get(|| async {
                    axum::Json(json!({
                        "message": {
                            "type": "journal-article",
                            "title": ["Platform &amp;amp; Governance"],
                            "container-title": ["Journal of &amp;amp; Law"],
                            "short-container-title": ["J. &amp; Law"],
                            "publisher": "Academic &amp;amp; Press",
                            "abstract": "<jats:p>Abstract with &amp;amp;lt;i&amp;amp;gt;JATS&amp;amp;lt;/i&amp;amp;gt; &amp;amp; entities.</jats:p>",
                            "DOI": "10.1000/gov.2024.1",
                            "published-print": {"date-parts": [[2024, 6, 1]]},
                            "published-online": {"date-parts": [[2023, 11, 15]]},
                            "author": [
                                {"given": "Ada", "family": "Lovelace", "ORCID": "https://orcid.org/0000-0002-1825-0097"}
                            ],
                            "funder": [
                                {"name": "Australian Research Council", "award": ["DP2401001"]}
                            ],
                            "volume": "12",
                            "issue": "2",
                            "page": "10-30"
                        }
                    }))
                }),
            )
            .route(
                "/openalex/works/{*id}",
                get(|| async {
                    axum::Json(json!({
                        "id": "https://openalex.org/W42",
                        "doi": "https://doi.org/10.1000/gov.2024.1",
                        "title": "Platform & Governance",
                        "publication_year": 2023
                    }))
                }),
            )
            .route(
                "/unpaywall/v2/{*doi}",
                get(move || {
                    let b = base_for_router.clone();
                    async move {
                        axum::Json(json!({
                            "doi": "10.1000/gov.2024.1",
                            "oa_locations": [
                                {"url_for_pdf": format!("{b}/waf/publisher.pdf"), "host_type": "publisher"},
                                {"url_for_pdf": format!("{b}/repository/green.pdf"), "host_type": "repository"}
                            ]
                        }))
                    }
                }),
            )
            .route(
                "/translator/search",
                post(|| async {
                    axum::Json(json!([{
                        "itemType": "journalArticle",
                        "title": "Platform & Governance",
                        "date": "2023-11-15"
                    }]))
                }),
            )
            .route(
                "/waf/publisher.pdf",
                get(move || {
                    let hits = waf_hits_srv.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        (StatusCode::FORBIDDEN, "<html>Cloudflare 403</html>")
                    }
                }),
            )
            .route(
                "/repository/green.pdf",
                get(move || {
                    let hits = repo_hits_srv.clone();
                    let bytes = pdf_for_repo.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        ([(axum::http::header::CONTENT_TYPE, "application/pdf")], bytes)
                    }
                }),
            )
            .route(
                "/zotero/groups/777/items",
                post(move |axum::Json(items): axum::Json<Vec<Value>>| {
                    let posted = posted_ref.clone();
                    let nk = next_key_srv.clone();
                    async move {
                        posted.lock().unwrap().extend(items.clone());
                        let k_idx = nk.fetch_add(1, Ordering::SeqCst);
                        let key = format!("ITEM{k_idx:04}");
                        (
                            [("Last-Modified-Version", "10")],
                            axum::Json(json!({
                                "successful": {
                                    "0": { "key": key, "version": 10 }
                                },
                                "failed": {}
                            })),
                        )
                    }
                }),
            )
            .route(
                "/zotero/groups/777/items/{key}",
                patch(
                    move |AxPath(key): AxPath<String>,
                          headers: HeaderMap,
                          axum::Json(body): axum::Json<Value>| {
                        let patched = patched_ref.clone();
                        async move {
                            let ver = headers
                                .get("if-unmodified-since-version")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_string();
                            patched.lock().unwrap().push((key, body, ver));
                            ([("Last-Modified-Version", "11")], StatusCode::NO_CONTENT)
                        }
                    },
                ),
            )
            .route(
                "/zotero/groups/777/items/{key}/file",
                post(|| async { axum::Json(json!({ "exists": 1 })) }),
            )
            .route(
                "/zotero/groups/777/items/{key}/fulltext",
                put(|| async { ([("Last-Modified-Version", "12")], StatusCode::NO_CONTENT) }),
            );

        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let db = Database::open_in_memory().unwrap();
        let vectors = Arc::new(RwLock::new(VectorStore::in_memory(16).unwrap()));
        let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder::new(16));
        let (embed_queue, _worker) =
            spawn_embedding_worker(db.clone(), vectors.clone(), Some(embedder));
        let http = TracedHttpClient::new(None).unwrap();
        let zotero = ZoteroClient::new(test_profile(ZoteroMode::Cloud, &base_url), http.clone());
        let resolver = IngestResolver::new(mock_upstream(&base_url), http);
        let services = IngestServices {
            zotero: &zotero,
            db: &db,
            vectors: &vectors,
            embed_queue: &embed_queue,
            ocr: None,
            resolver: &resolver,
        };
        let cx = Context::new();

        // First ingest: resolves DOI, picks repo PDF before WAF (0 WAF hits!), writes print date + Extra + fulltext
        let res = ingest_work(
            &services,
            &IngestWorkRequest {
                query: Some("https://doi.org/10.1000/gov.2024.1".to_string()),
                collection_keys: vec!["COL_A".to_string()],
                ..Default::default()
            },
            &cx,
        )
        .await
        .unwrap();

        assert!(!res.deduplicated);
        assert_eq!(res.status, "complete");
        assert_eq!(res.date.as_deref(), Some("2024-06-01"));
        assert_eq!(res.title, "Platform & Governance");
        assert_eq!(res.tags, vec!["ingested"]);
        assert_eq!(res.collections, vec!["COL_A"]);
        assert_eq!(res.citation_key, "LovelacePlatformGovernance2024");
        let extra = res.extra.as_deref().unwrap();
        assert!(extra.contains("Original Date: 2023-11-15"));
        assert!(extra.contains("ORCID: Ada Lovelace 0000-0002-1825-0097"));
        assert!(extra.contains("Funder: Australian Research Council (DP2401001)"));
        // Green OA repository tried ahead of WAF so WAF was never even touched!
        assert_eq!(repo_hits.load(Ordering::SeqCst), 1);
        assert_eq!(waf_hits.load(Ordering::SeqCst), 0);

        // Verify HTML entity unescaping & JATS stripping in stored SQLite record
        let stored = db.get_item(&res.item_key).unwrap().unwrap();
        assert_eq!(stored.abstract_text, "Abstract with JATS & entities.");
        assert!(!db.search_fts("regulation", 5, None).unwrap().is_empty());

        // Second ingest with same DOI + new collection/tag: deduplicates, patches additively via CAS, no duplicate item!
        let dup_res = ingest_work(
            &services,
            &IngestWorkRequest {
                doi: Some("10.1000/gov.2024.1".to_string()),
                collection_keys: vec!["COL_B".to_string()],
                tags: vec!["priority".to_string()],
                ..Default::default()
            },
            &cx,
        )
        .await
        .unwrap();

        assert!(dup_res.deduplicated);
        assert_eq!(dup_res.item_key, res.item_key);
        assert_eq!(dup_res.collections, vec!["COL_A", "COL_B"]);
        assert_eq!(dup_res.tags, vec!["ingested", "priority"]);
        assert_eq!(patched_items.lock().unwrap().len(), 1);
        assert_eq!(patched_items.lock().unwrap()[0].2, "10");
        // Only parent item + attachment item were posted (never a duplicate parent item!)
        assert_eq!(posted_items.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn partial_ingest_never_creates_linked_url_clutter_and_attaches_pdf_plus_note_and_update()
    {
        let posted_items: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let posted_ref = posted_items.clone();
        let next_key = Arc::new(AtomicUsize::new(1));
        let nk_srv = next_key.clone();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let base_for_router = base_url.clone();

        let pdf_bytes = make_pdf_bytes("Attached later PDF fulltext content.");
        let pdf_for_attach = pdf_bytes.clone();

        let app = Router::new()
            .route(
                "/crossref/works/{*doi}",
                get(|| async {
                    axum::Json(json!({
                        "message": {
                            "type": "journal-article",
                            "title": ["Paywalled Article"],
                            "DOI": "10.1000/paywall.1",
                            "published-print": {"date-parts": [[2025]]},
                            "author": [{"given": "Grace", "family": "Hopper"}]
                        }
                    }))
                }),
            )
            .route(
                "/openalex/works/{*id}",
                get(|| async { StatusCode::NOT_FOUND }),
            )
            .route(
                "/unpaywall/v2/{*doi}",
                get(move || {
                    let b = base_for_router.clone();
                    async move {
                        axum::Json(json!({
                            "doi": "10.1000/paywall.1",
                            "oa_locations": [
                                {"url_for_pdf": format!("{b}/waf/403.pdf"), "host_type": "publisher"}
                            ]
                        }))
                    }
                }),
            )
            .route(
                "/translator/search",
                post(|| async { StatusCode::NOT_FOUND }),
            )
            .route(
                "/waf/403.pdf",
                get(|| async { (StatusCode::FORBIDDEN, "Access Denied") }),
            )
            .route(
                "/late.pdf",
                get(move || {
                    let b = pdf_for_attach.clone();
                    async move { ([(axum::http::header::CONTENT_TYPE, "application/pdf")], b) }
                }),
            )
            .route(
                "/zotero/groups/777/items",
                post(move |axum::Json(items): axum::Json<Vec<Value>>| {
                    let posted = posted_ref.clone();
                    let nk = nk_srv.clone();
                    async move {
                        posted.lock().unwrap().extend(items);
                        let k_idx = nk.fetch_add(1, Ordering::SeqCst);
                        let key = format!("OBJ{k_idx:04}");
                        (
                            [("Last-Modified-Version", "20")],
                            axum::Json(json!({
                                "successful": {"0": {"key": key, "version": 20}},
                                "failed": {}
                            })),
                        )
                    }
                }),
            )
            .route(
                "/zotero/groups/777/items/{key}",
                patch(|| async { ([("Last-Modified-Version", "21")], StatusCode::NO_CONTENT) }),
            )
            .route(
                "/zotero/groups/777/items/{key}/file",
                post(|| async { axum::Json(json!({ "exists": 1 })) }),
            )
            .route(
                "/zotero/groups/777/items/{key}/fulltext",
                put(|| async { ([("Last-Modified-Version", "22")], StatusCode::NO_CONTENT) }),
            );

        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let db = Database::open_in_memory().unwrap();
        let vectors = Arc::new(RwLock::new(VectorStore::in_memory(16).unwrap()));
        let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder::new(16));
        let (embed_queue, _worker) =
            spawn_embedding_worker(db.clone(), vectors.clone(), Some(embedder));
        let http = TracedHttpClient::new(None).unwrap();
        let cloud_zotero =
            ZoteroClient::new(test_profile(ZoteroMode::Cloud, &base_url), http.clone());
        let resolver = IngestResolver::new(mock_upstream(&base_url), http.clone());
        let services = IngestServices {
            zotero: &cloud_zotero,
            db: &db,
            vectors: &vectors,
            embed_queue: &embed_queue,
            ocr: None,
            resolver: &resolver,
        };
        let cx = Context::new();

        // 1) Ingest fails PDF with 403 -> status=partial, zotmcp-status/partial tag, ZERO linked_url attachments
        let partial = ingest_work(
            &services,
            &IngestWorkRequest {
                doi: Some("10.1000/paywall.1".to_string()),
                ..Default::default()
            },
            &cx,
        )
        .await
        .unwrap();
        assert_eq!(partial.status, "partial");
        assert!(partial.tags.contains(&PARTIAL_STATUS_TAG.to_string()));
        assert_eq!(
            partial.publisher_url.as_deref(),
            Some("https://doi.org/10.1000/paywall.1")
        );
        assert_eq!(
            partial.libkey_url.as_deref(),
            Some("https://libkey.io/10.1000/paywall.1")
        );
        assert!(partial.attachment_key.is_none());
        assert!(!posted_items
            .lock()
            .unwrap()
            .iter()
            .any(|v| v.get("linkMode").and_then(Value::as_str) == Some("linked_url")));

        // 2) attach_pdf rejects local_path in Cloud mode
        let local_err = attach_pdf(
            &services,
            &AttachPdfRequest {
                item_key: partial.item_key.clone(),
                local_path: Some("/tmp/forbidden.pdf".to_string()),
                ..Default::default()
            },
            &cx,
        )
        .await
        .unwrap_err();
        assert!(matches!(local_err, ZotError::InvalidInput(_)));

        // 3) attach_pdf succeeds via URL and MD5-deduplicates on repeat call
        let att1 = attach_pdf(
            &services,
            &AttachPdfRequest {
                item_key: partial.item_key.clone(),
                pdf_url: Some(format!("{base_url}/late.pdf")),
                ..Default::default()
            },
            &cx,
        )
        .await
        .unwrap();
        assert!(!att1.deduplicated);
        assert_eq!(att1.status, "complete");

        let att2 = attach_pdf(
            &services,
            &AttachPdfRequest {
                item_key: partial.item_key.clone(),
                pdf_url: Some(format!("{base_url}/late.pdf")),
                ..Default::default()
            },
            &cx,
        )
        .await
        .unwrap();
        assert!(att2.deduplicated);
        assert_eq!(att2.attachment_key, att1.attachment_key);

        // 4) add_note is SHA-256 content-hash idempotent and writes through to FTS5
        let note1 = add_note(
            &cloud_zotero,
            &db,
            &AddNoteRequest {
                parent_item_key: partial.item_key.clone(),
                content: "# Analytical Summary\n\nKey **constitutional** finding.".to_string(),
                tags: vec!["review".to_string()],
                ..Default::default()
            },
            &cx,
        )
        .await
        .unwrap();
        assert!(note1.created);
        assert!(!note1.deduplicated);
        assert!(!db.search_fts("constitutional", 5, None).unwrap().is_empty());

        let note2 = add_note(
            &cloud_zotero,
            &db,
            &AddNoteRequest {
                parent_item_key: partial.item_key.clone(),
                content: "# Analytical Summary\n\nKey **constitutional** finding.".to_string(),
                ..Default::default()
            },
            &cx,
        )
        .await
        .unwrap();
        assert!(!note2.created);
        assert!(note2.deduplicated);
        assert_eq!(note2.note_key, note1.note_key);

        // 5) update_item patches fields, tags, and collections and writes through to SQLite
        let mut fields = Map::new();
        fields.insert("title".to_string(), json!("Updated Paywalled Article"));
        let upd = update_item(
            &cloud_zotero,
            &db,
            &UpdateItemRequest {
                item_key: partial.item_key.clone(),
                fields: Some(fields),
                add_tags: vec!["verified".to_string()],
                add_collections: vec!["C_NEW".to_string()],
                ..Default::default()
            },
            &cx,
        )
        .await
        .unwrap();
        assert!(upd.updated);
        assert!(upd.tags.contains(&"verified".to_string()));
        assert!(upd.collections.contains(&"C_NEW".to_string()));
        assert_eq!(
            db.get_item(&partial.item_key).unwrap().unwrap().title,
            "Updated Paywalled Article"
        );
    }

    #[tokio::test]
    async fn local_mode_attach_pdf_accepts_local_file_path_and_multi_catalogue_fanout_works() {
        let tmp_pdf =
            std::env::temp_dir().join(format!("zotmcp-local-{}.pdf", uuid::Uuid::new_v4()));
        let pdf_bytes = make_pdf_bytes("Local mode PDF extracted directly.");
        std::fs::write(&tmp_pdf, &pdf_bytes).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        let app = Router::new()
            .route(
                "/doab/rest/search",
                get(|| async {
                    axum::Json(json!([{
                        "name": "Open Access Monograph",
                        "metadata": [
                            {"key": "dc.title", "value": "Open Access Monograph"},
                            {"key": "dc.contributor.author", "value": "Smith, Jane"},
                            {"key": "dc.identifier.isbn", "value": "9780123456786"},
                            {"key": "dc.date.issued", "value": "2024"}
                        ],
                        "bitstreams": []
                    }]))
                }),
            )
            .route(
                "/courtlistener/search/",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    assert!(q.contains_key("q"));
                    axum::Json(json!({
                        "results": [{
                            "caseName": "Doe v. Platform",
                            "court": "N.D. Cal.",
                            "dateFiled": "2024-05-01",
                            "docketNumber": "3:24-cv-001",
                            "opinions": [{"id": 88}]
                        }]
                    }))
                }),
            )
            .route(
                "/courtlistener/opinions/88/",
                get(|| async {
                    axum::Json(json!({"id": 88, "download_url": "https://storage.courtlistener.com/pdf/88.pdf"}))
                }),
            )
            .route("/crossref/{*rest}", get(|| async { StatusCode::NOT_FOUND }))
            .route("/openalex/{*rest}", get(|| async { StatusCode::NOT_FOUND }))
            .route("/oapen/{*rest}", get(|| async { StatusCode::NOT_FOUND }))
            .route("/openlibrary/{*rest}", get(|| async { StatusCode::NOT_FOUND }))
            .route("/gbooks/{*rest}", get(|| async { StatusCode::NOT_FOUND }))
            .route("/loc", get(|| async { StatusCode::NOT_FOUND }))
            .route("/translator/{*rest}", post(|| async { StatusCode::NOT_FOUND }))
            .route(
                "/zotero/groups/777/items",
                post(|| async {
                    (
                        [("Last-Modified-Version", "30")],
                        axum::Json(json!({"successful": {"0": {"key": "LOCATT1", "version": 30}}, "failed": {}})),
                    )
                }),
            )
            .route(
                "/zotero/groups/777/items/LOCATT1/file",
                post(|headers: HeaderMap, body: Bytes| async move {
                    assert_eq!(
                        headers.get("zotero-allowed-request").and_then(|v| v.to_str().ok()),
                        Some("1")
                    );
                    assert!(body.starts_with(b"%PDF-"));
                    StatusCode::NO_CONTENT
                }),
            )
            .route(
                "/zotero/groups/777/items/LOCATT1/fulltext",
                put(|| async { ([("Last-Modified-Version", "31")], StatusCode::NO_CONTENT) }),
            );

        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let db = Database::open_in_memory().unwrap();
        let vectors = Arc::new(RwLock::new(VectorStore::in_memory(16).unwrap()));
        let (embed_queue, _worker) = spawn_embedding_worker(db.clone(), vectors.clone(), None);
        let http = TracedHttpClient::new(None).unwrap();
        let local_zotero =
            ZoteroClient::new(test_profile(ZoteroMode::Local, &base_url), http.clone());
        let resolver = IngestResolver::new(mock_upstream(&base_url), http);
        let services = IngestServices {
            zotero: &local_zotero,
            db: &db,
            vectors: &vectors,
            embed_queue: &embed_queue,
            ocr: None,
            resolver: &resolver,
        };
        let cx = Context::new();

        // Test ISBN resolution from DOAB + Bibliographic CourtListener
        let isbn_work = resolver
            .resolve_work(
                &IngestWorkRequest {
                    isbn: Some("978-0-12-345678-6".to_string()),
                    ..Default::default()
                },
                &cx,
            )
            .await
            .unwrap();
        assert_eq!(isbn_work.title, "Open Access Monograph");
        assert!(isbn_work.sources_matched.contains(&"doab".to_string()));

        let case_work = resolver
            .resolve_work(
                &IngestWorkRequest {
                    query: Some("Doe v. Platform".to_string()),
                    ..Default::default()
                },
                &cx,
            )
            .await
            .unwrap();
        assert_eq!(case_work.item_type, "case");
        assert_eq!(case_work.court.as_deref(), Some("N.D. Cal."));
        assert_eq!(
            case_work.pdf_candidates[0].url,
            "https://storage.courtlistener.com/pdf/88.pdf"
        );
        assert_eq!(case_work.pdf_candidates[0].tier, 1);

        // Seed parent item and attach local PDF in Local mode
        db.upsert_item(&ItemRecord {
            item_key: "PARLOC1".to_string(),
            library_id: "777".to_string(),
            parent_item_key: None,
            item_type: "journalArticle".to_string(),
            title: "Local Item".to_string(),
            creators: "Smith, Jane".to_string(),
            year: Some(2024),
            date_raw: Some("2024".to_string()),
            doi: None,
            citation_key: "SmithLocalItem2024".to_string(),
            abstract_text: String::new(),
            url: None,
            extra: None,
            bib_csl: None,
            status: "partial".to_string(),
            indexed_pages: 0,
            total_pages: 0,
            indexed_chars: 0,
            version: 1,
            raw_json: "{}".to_string(),
            tags: Vec::new(),
            collections: Vec::new(),
        })
        .unwrap();

        let local_att = attach_pdf(
            &services,
            &AttachPdfRequest {
                item_key: "PARLOC1".to_string(),
                local_path: Some(tmp_pdf.to_string_lossy().to_string()),
                ..Default::default()
            },
            &cx,
        )
        .await
        .unwrap();
        assert_eq!(local_att.attachment_key, "LOCATT1");
        assert_eq!(local_att.status, "complete");

        let _ = std::fs::remove_file(&tmp_pdf);
    }

    #[tokio::test]
    async fn otel_child_spans_isbn_title_author_year_dedup_and_magic_bytes_guard() {
        use crate::telemetry::TelemetryRuntime;
        use opentelemetry::trace::SpanKind;
        use opentelemetry_sdk::trace::InMemorySpanExporter;

        let pdf_bytes = make_pdf_bytes("OAPEN open book PDF text for dedup test.");
        let pdf_for_oapen = pdf_bytes.clone();
        let patched: Arc<Mutex<Vec<(String, Value, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let patched_srv = patched.clone();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let base_srv = base_url.clone();

        let app = Router::new()
            .route(
                "/oapen/rest/search",
                get(move || {
                    let b = base_srv.clone();
                    async move {
                        axum::Json(json!([{
                            "name": "Digital Constitutionalism",
                            "metadata": [
                                {"key": "dc.title", "value": "Digital Constitutionalism"},
                                {"key": "dc.contributor.author", "value": "Suzor, Nicolas"},
                                {"key": "dc.identifier.isbn", "value": "9781108498036"},
                                {"key": "dc.date.issued", "value": "2020"}
                            ],
                            "bitstreams": [{
                                "mimeType": "application/pdf",
                                "name": "book.pdf",
                                "retrieveLink": format!("{b}/oapen/book.pdf")
                            }]
                        }]))
                    }
                }),
            )
            .route(
                "/oapen/book.pdf",
                get(move || {
                    let bytes = pdf_for_oapen.clone();
                    async move { ([(axum::http::header::CONTENT_TYPE, "application/pdf")], bytes) }
                }),
            )
            .route(
                "/openlibrary/api/books",
                get(|| async {
                    axum::Json(json!({
                        "ISBN:9781108498036": {
                            "title": "Digital Constitutionalism",
                            "authors": [{"name": "Nicolas Suzor"}],
                            "publishers": [{"name": "Cambridge University Press"}],
                            "publish_date": "2020"
                        }
                    }))
                }),
            )
            .route(
                "/gbooks/volumes",
                get(|| async {
                    axum::Json(json!({
                        "items": [{
                            "volumeInfo": {
                                "title": "Digital Constitutionalism",
                                "authors": ["Nicolas Suzor"],
                                "publishedDate": "2020"
                            }
                        }]
                    }))
                }),
            )
            .route(
                "/translator/web",
                post(|| async {
                    axum::Json(json!([{
                        "itemType": "webpage",
                        "title": "Web Policy Brief",
                        "date": "2024-09-01",
                        "url": "https://example.org/brief"
                    }]))
                }),
            )
            .route("/html-not-pdf", get(|| async { (StatusCode::OK, "<html>not a pdf</html>") }))
            .route("/crossref/{*rest}", get(|| async { StatusCode::NOT_FOUND }))
            .route("/openalex/{*rest}", get(|| async { StatusCode::NOT_FOUND }))
            .route("/unpaywall/{*rest}", get(|| async { StatusCode::NOT_FOUND }))
            .route("/doab/{*rest}", get(|| async { StatusCode::NOT_FOUND }))
            .route("/loc", get(|| async { StatusCode::NOT_FOUND }))
            .route("/courtlistener/{*rest}", get(|| async { StatusCode::NOT_FOUND }))
            .route("/translator/search", post(|| async { StatusCode::NOT_FOUND }))
            .route(
                "/zotero/groups/777/items",
                post(|| async {
                    (
                        [("Last-Modified-Version", "40")],
                        axum::Json(json!({"successful": {"0": {"key": "ATTBOOK1", "version": 40}}, "failed": {}})),
                    )
                }),
            )
            .route(
                "/zotero/groups/777/items/EXISTING_ISBN",
                patch(
                    move |headers: HeaderMap, axum::Json(body): axum::Json<Value>| {
                        let p = patched_srv.clone();
                        async move {
                            let ver = headers
                                .get("if-unmodified-since-version")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_string();
                            p.lock().unwrap().push(("EXISTING_ISBN".to_string(), body, ver));
                            ([("Last-Modified-Version", "41")], StatusCode::NO_CONTENT)
                        }
                    },
                ),
            )
            .route(
                "/zotero/groups/777/items/{key}/file",
                post(|| async { axum::Json(json!({ "exists": 1 })) }),
            )
            .route(
                "/zotero/groups/777/items/{key}/fulltext",
                put(|| async { ([("Last-Modified-Version", "42")], StatusCode::NO_CONTENT) }),
            );

        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let exporter = InMemorySpanExporter::default();
        let runtime = TelemetryRuntime::for_tests(exporter.clone(), Some("ingest-test"));
        let http = TracedHttpClient::new(Some(&runtime)).unwrap();

        let db = Database::open_in_memory().unwrap();
        let vectors = Arc::new(RwLock::new(VectorStore::in_memory(16).unwrap()));
        let (embed_queue, _worker) = spawn_embedding_worker(db.clone(), vectors.clone(), None);
        let zotero = ZoteroClient::new(test_profile(ZoteroMode::Cloud, &base_url), http.clone());
        let resolver = IngestResolver::new(mock_upstream(&base_url), http);
        let services = IngestServices {
            zotero: &zotero,
            db: &db,
            vectors: &vectors,
            embed_queue: &embed_queue,
            ocr: None,
            resolver: &resolver,
        };

        // Seed existing ISBN item in SQLite (partial, missing COL_NEW and PDF)
        db.upsert_item(&ItemRecord {
            item_key: "EXISTING_ISBN".to_string(),
            library_id: "777".to_string(),
            parent_item_key: None,
            item_type: "book".to_string(),
            title: "Digital Constitutionalism".to_string(),
            creators: "Suzor, Nicolas".to_string(),
            year: Some(2020),
            date_raw: Some("2020".to_string()),
            doi: None,
            citation_key: "SuzorDigitalConstitutionalism2020".to_string(),
            abstract_text: String::new(),
            url: None,
            extra: None,
            bib_csl: None,
            status: "partial".to_string(),
            indexed_pages: 0,
            total_pages: 0,
            indexed_chars: 0,
            version: 5,
            raw_json: json!({"data": {"ISBN": "978-1-108-49803-6"}}).to_string(),
            tags: vec![PARTIAL_STATUS_TAG.to_string()],
            collections: vec!["COL_OLD".to_string()],
        })
        .unwrap();

        let cx = Context::new();
        // 1) ISBN dedup + additive patch + OAPEN PDF attach + OTel child spans
        let isbn_res = ingest_work(
            &services,
            &IngestWorkRequest {
                isbn: Some("9781108498036".to_string()),
                collection_keys: vec!["COL_NEW".to_string()],
                tags: vec!["monograph".to_string()],
                ..Default::default()
            },
            &cx,
        )
        .await
        .unwrap();
        assert!(isbn_res.deduplicated);
        assert_eq!(isbn_res.item_key, "EXISTING_ISBN");
        assert_eq!(isbn_res.status, "complete");
        assert_eq!(isbn_res.collections, vec!["COL_OLD", "COL_NEW"]);
        assert!(isbn_res.tags.contains(&"monograph".to_string()));
        assert!(!isbn_res.tags.contains(&PARTIAL_STATUS_TAG.to_string()));
        assert_eq!(isbn_res.attachment_key.as_deref(), Some("ATTBOOK1"));
        assert!(!patched.lock().unwrap().is_empty());

        // 2) Title + first author + year dedup on bibliographic query
        let tay_res = ingest_work(
            &services,
            &IngestWorkRequest {
                query: Some("Digital Constitutionalism Suzor 2020".to_string()),
                ..Default::default()
            },
            &cx,
        )
        .await
        .unwrap();
        assert!(tay_res.deduplicated);
        assert_eq!(tay_res.item_key, "EXISTING_ISBN");

        // 3) translation-server /web resolution for URL
        let web_work = resolver
            .resolve_work(
                &IngestWorkRequest {
                    url: Some("https://example.org/brief".to_string()),
                    ..Default::default()
                },
                &cx,
            )
            .await
            .unwrap();
        assert_eq!(web_work.item_type, "webpage");
        assert_eq!(web_work.title, "Web Policy Brief");

        // 4) Non-%PDF- payload rejected cleanly
        let bad_pdf_err = attach_pdf(
            &services,
            &AttachPdfRequest {
                item_key: "EXISTING_ISBN".to_string(),
                pdf_url: Some(format!("{base_url}/html-not-pdf")),
                ..Default::default()
            },
            &cx,
        )
        .await
        .unwrap_err();
        assert!(matches!(bad_pdf_err, ZotError::Pdf(_)));

        // Verify TracedHttpClient emitted OTel SpanKind::Client child spans
        runtime.force_flush().unwrap();
        let spans = exporter.get_finished_spans().unwrap();
        assert!(
            spans
                .iter()
                .filter(|s| s.span_kind == SpanKind::Client)
                .count()
                >= 5,
            "expected child OTel HTTP spans for concurrent fan-out and Zotero writes"
        );
    }

    #[test]
    fn parses_aglc_bluebook_journal_first_and_rejects_non_citations() {
        let aglc = parse_legal_citation(
            "Mason and Czapski, Regulating Cyber-Racism, (2017) 41(1) Melbourne University Law Review 284, https://www.austlii.edu.au/au/journals/MULR/2017/26.html",
        )
        .expect("AGLC citation must parse");
        assert_eq!(aglc.source, "citation_parser");
        assert_eq!(aglc.item_type.as_deref(), Some("journalArticle"));
        assert_eq!(aglc.title.as_deref(), Some("Regulating Cyber-Racism"));
        assert_eq!(aglc.creators.len(), 2);
        assert_eq!(aglc.creators[0].surname_key(), "mason");
        assert_eq!(aglc.creators[1].surname_key(), "czapski");
        assert_eq!(aglc.published_other.as_deref(), Some("2017"));
        assert_eq!(
            aglc.publication_title.as_deref(),
            Some("Melbourne University Law Review")
        );
        assert_eq!(aglc.volume.as_deref(), Some("41"));
        assert_eq!(aglc.issue.as_deref(), Some("1"));
        assert_eq!(aglc.pages.as_deref(), Some("284"));
        assert_eq!(
            aglc.url.as_deref(),
            Some("https://www.austlii.edu.au/au/journals/MULR/2017/26.html")
        );

        let no_paren_year = parse_legal_citation(
            "Pappalardo and Suzor 2018, The Liability of Australian Online Intermediaries, 40(4) Sydney Law Review 469",
        )
        .expect("law citation with year after authors must parse");
        assert_eq!(
            no_paren_year.title.as_deref(),
            Some("The Liability of Australian Online Intermediaries")
        );
        assert_eq!(no_paren_year.published_other.as_deref(), Some("2018"));
        assert_eq!(
            no_paren_year.publication_title.as_deref(),
            Some("Sydney Law Review")
        );
        assert_eq!(no_paren_year.volume.as_deref(), Some("40"));
        assert_eq!(no_paren_year.issue.as_deref(), Some("4"));
        assert_eq!(no_paren_year.pages.as_deref(), Some("469"));

        let bluebook = parse_legal_citation(
            "Kate Klonick, \"The New Governors\", 131 Harv. L. Rev. 1598 (2018)",
        )
        .expect("Bluebook citation must parse");
        assert_eq!(bluebook.title.as_deref(), Some("The New Governors"));
        assert_eq!(bluebook.publication_title.as_deref(), Some("Harv. L. Rev."));
        assert_eq!(bluebook.volume.as_deref(), Some("131"));
        assert_eq!(bluebook.issue, None);
        assert_eq!(bluebook.pages.as_deref(), Some("1598"));
        assert_eq!(bluebook.published_other.as_deref(), Some("2018"));

        let journal_first = parse_legal_citation(
            "Picker 2012, Private Digital Libraries and Orphan Works, Berkeley Tech LJ 27(3) 1259",
        )
        .expect("journal-first citation must parse");
        assert_eq!(
            journal_first.title.as_deref(),
            Some("Private Digital Libraries and Orphan Works")
        );
        assert_eq!(
            journal_first.publication_title.as_deref(),
            Some("Berkeley Tech LJ")
        );
        assert_eq!(journal_first.volume.as_deref(), Some("27"));
        assert_eq!(journal_first.issue.as_deref(), Some("3"));
        assert_eq!(journal_first.pages.as_deref(), Some("1259"));
        assert_eq!(journal_first.published_other.as_deref(), Some("2012"));

        assert!(parse_legal_citation("Digital Constitutionalism Suzor 2020").is_none());
        assert!(parse_legal_citation("Plain search query without citation").is_none());
    }

    #[test]
    fn dedup_matcher_handles_extra_doi_editorial_prefix_subtitles_and_negative_controls() {
        let db = Database::open_in_memory().unwrap();
        let lib = "9000001";

        let seed = |key: &str,
                    title: &str,
                    creators: &str,
                    year: Option<i32>,
                    doi: Option<&str>,
                    extra: Option<&str>,
                    url: Option<&str>| {
            db.upsert_item(&ItemRecord {
                item_key: key.to_string(),
                library_id: lib.to_string(),
                parent_item_key: None,
                item_type: "journalArticle".to_string(),
                title: title.to_string(),
                creators: creators.to_string(),
                year,
                date_raw: year.map(|y| y.to_string()),
                doi: doi.map(str::to_string),
                citation_key: format!("cit_{key}"),
                abstract_text: String::new(),
                url: url.map(str::to_string),
                extra: extra.map(str::to_string),
                bib_csl: None,
                status: "complete".to_string(),
                indexed_pages: 0,
                total_pages: 0,
                indexed_chars: 0,
                version: 1,
                raw_json: "{}".to_string(),
                tags: Vec::new(),
                collections: Vec::new(),
            })
            .unwrap();
        };

        seed(
            "POEL2019",
            "Platformisation",
            "Poell, Thomas; Nieborg, David; Dijck, José van",
            Some(2019),
            None,
            Some("DOI: 10.14763/2019.4.1425"),
            Some("https://policyreview.info/concepts/platformisation"),
        );
        seed(
            "GILL2020",
            "Commentary: Content moderation, AI, and the question of scale",
            "Gillespie, Tarleton",
            Some(2020),
            None,
            None,
            None,
        );
        seed(
            "KLON2018",
            "THE NEW GOVERNORS: THE PEOPLE, RULES, AND PROCESSES GOVERNING ONLINE SPEECH",
            "Klonick, Kate",
            Some(2017),
            None,
            None,
            None,
        );
        seed(
            "SUZO2018",
            "Digital Constitutionalism: Using the Rule of Law to Evaluate the Legitimacy of Governance by Platforms",
            "Suzor, Nicolas",
            Some(2018),
            None,
            None,
            None,
        );
        seed(
            "CELE2018",
            "\"Digital constitutionalism\": Mapping the constitutional response to Digital Technology's Challenges",
            "Celeste, Edoardo",
            Some(2018),
            None,
            None,
            None,
        );
        seed(
            "GILL2022",
            "Do Not Recommend? Reduction as a Form of Content Moderation",
            "Gillespie, Tarleton",
            Some(2022),
            None,
            None,
            None,
        );
        seed(
            "CRAW2016",
            "What is a flag for? Social media reporting tools and the vocabulary of complaint",
            "Crawford, Kate; Gillespie, Tarleton",
            Some(2014),
            None,
            None,
            None,
        );

        // DOI-in-extra
        let poel = find_duplicate_item(
            &db,
            lib,
            &NormalizedWork {
                item_type: "journalArticle".to_string(),
                title: "Platformisation".to_string(),
                doi: Some("10.14763/2019.4.1425".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(poel.as_ref().map(|i| i.item_key.as_str()), Some("POEL2019"));

        // Editorial prefix stripping ("Commentary:")
        let gill = find_duplicate_item(
            &db,
            lib,
            &NormalizedWork {
                item_type: "journalArticle".to_string(),
                title: "Content moderation, AI, and the question of scale".to_string(),
                creators: vec![ZoteroCreator {
                    creator_type: "author".to_string(),
                    first_name: Some("Tarleton".to_string()),
                    last_name: Some("Gillespie".to_string()),
                    name: None,
                    orcid: None,
                }],
                year: Some(2020),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(gill.as_ref().map(|i| i.item_key.as_str()), Some("GILL2020"));

        // Uppercase + year ± 1 + one-sided subtitle match
        let klon = find_duplicate_item(
            &db,
            lib,
            &NormalizedWork {
                item_type: "journalArticle".to_string(),
                title: "The New Governors".to_string(),
                creators: vec![ZoteroCreator {
                    creator_type: "author".to_string(),
                    first_name: Some("Kate".to_string()),
                    last_name: Some("Klonick".to_string()),
                    name: None,
                    orcid: None,
                }],
                year: Some(2018),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(klon.as_ref().map(|i| i.item_key.as_str()), Some("KLON2018"));

        // Negative control: both titles have subtitles that differ -> MUST NOT match
        let cele2019 = find_duplicate_item(
            &db,
            lib,
            &NormalizedWork {
                item_type: "journalArticle".to_string(),
                title: "Digital constitutionalism: a new systematic theorisation".to_string(),
                creators: vec![ZoteroCreator {
                    creator_type: "author".to_string(),
                    first_name: Some("Edoardo".to_string()),
                    last_name: Some("Celeste".to_string()),
                    name: None,
                    orcid: None,
                }],
                year: Some(2019),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(cele2019.is_none());

        // Negative control: Corrigendum must NOT strip editorial prefix and match original
        let corrigendum = find_duplicate_item(
            &db,
            lib,
            &NormalizedWork {
                item_type: "journalArticle".to_string(),
                title: "Corrigendum: Content moderation, AI, and the question of scale".to_string(),
                creators: vec![ZoteroCreator {
                    creator_type: "author".to_string(),
                    first_name: Some("Tarleton".to_string()),
                    last_name: Some("Gillespie".to_string()),
                    name: None,
                    orcid: None,
                }],
                year: Some(2020),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(corrigendum.is_none());
    }
}
