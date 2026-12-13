//! OpenAlex discovery client (`query_openalex`) with valid year filter encoding,
//! inverted-index abstract reconstruction, full biblio fields, DOI-stem version
//! deduplication, and compact payload projection (`< 10 KB` for 50 citers).

use std::collections::{HashMap, HashSet};

use opentelemetry::Context;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::UpstreamConfig;
use crate::db::normalize_doi;
use crate::error::{Result, ZotError};
use crate::telemetry::TracedHttpClient;

const MAX_LIST_PAYLOAD_BYTES: usize = 9_800;
const WORK_SELECT_FIELDS: &str = "id,doi,title,publication_year,cited_by_count,authorships,primary_location,biblio,open_access,abstract_inverted_index,referenced_works";
const LIST_SELECT_FIELDS: &str = "id,doi,title,publication_year,cited_by_count,authorships,primary_location,biblio,open_access,abstract_inverted_index";

/// Supported actions for the unified `query_openalex` tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum OpenAlexAction {
    #[default]
    Search,
    Work,
    Citations,
    References,
    Author,
}

impl OpenAlexAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Search => "search",
            Self::Work => "work",
            Self::Citations => "citations",
            Self::References => "references",
            Self::Author => "author",
        }
    }
}

/// Unified request payload for `query_openalex`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OpenAlexRequest {
    #[serde(default)]
    pub action: OpenAlexAction,
    pub query: Option<String>,
    pub work_id: Option<String>,
    pub doi: Option<String>,
    pub author_id: Option<String>,
    pub year_from: Option<i32>,
    pub year_to: Option<i32>,
    pub open_access_only: Option<bool>,
    pub sort: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub include_abstract: Option<bool>,
}

/// Bibliographic volume, issue, and page range metadata from OpenAlex `biblio`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenAlexBiblio {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pages: Option<String>,
}

impl OpenAlexBiblio {
    pub fn is_empty(&self) -> bool {
        self.volume.is_none() && self.issue.is_none() && self.pages.is_none()
    }
}

/// Compact projected OpenAlex work record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenAlexWork {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doi: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authors: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub year: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub venue: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub biblio: Option<OpenAlexBiblio>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cited_by_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_oa: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oa_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub abstract_text: Option<String>,
}

/// Unified response returned by `query_openalex`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenAlexResponse {
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_id: Option<String>,
    pub total_count: usize,
    pub offset: usize,
    pub limit: usize,
    pub dedup_collapsed: usize,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    pub works: Vec<OpenAlexWork>,
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Lean OpenAlex work summary keeping MCP tool responses compact.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeanOpenAlexWork {
    pub id: String,
    pub doi: Option<String>,
    pub title: Option<String>,
    pub publication_year: Option<i32>,
    pub cited_by_count: Option<u64>,
}

/// Async client for the OpenAlex REST API (`OPENALEX_BASE_URL`).
#[derive(Clone, Debug)]
pub struct OpenAlexClient {
    base_url: String,
    api_key: Option<String>,
    http: TracedHttpClient,
}

impl OpenAlexClient {
    pub fn new(upstream: &UpstreamConfig, http: TracedHttpClient) -> Self {
        Self {
            base_url: upstream.openalex_base_url.trim_end_matches('/').to_string(),
            api_key: upstream
                .openalex_api_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            http,
        }
    }

    /// Execute the unified `query_openalex` discovery workflow.
    pub async fn query_openalex(
        &self,
        req: &OpenAlexRequest,
        cx: &Context,
    ) -> Result<OpenAlexResponse> {
        if let (Some(yf), Some(yt)) = (req.year_from, req.year_to) {
            if yf > yt {
                return Err(ZotError::InvalidInput(format!(
                    "year_from ({yf}) cannot exceed year_to ({yt})"
                )));
            }
        }

        let limit = req.limit.unwrap_or(20).clamp(1, 200);
        let offset = req.offset.unwrap_or(0);

        match req.action {
            OpenAlexAction::Search => self.handle_search(req, limit, offset, cx).await,
            OpenAlexAction::Work => self.handle_work(req, cx).await,
            OpenAlexAction::Citations => self.handle_citations(req, limit, offset, cx).await,
            OpenAlexAction::References => self.handle_references(req, limit, offset, cx).await,
            OpenAlexAction::Author => self.handle_author(req, limit, offset, cx).await,
        }
    }

    /// Simple search convenience wrapper returning lean work summaries.
    pub async fn search_works(
        &self,
        query: &str,
        per_page: usize,
        cx: &Context,
    ) -> Result<Vec<LeanOpenAlexWork>> {
        let resp = self
            .query_openalex(
                &OpenAlexRequest {
                    action: OpenAlexAction::Search,
                    query: Some(query.to_string()),
                    limit: Some(per_page.clamp(1, 50)),
                    ..Default::default()
                },
                cx,
            )
            .await?;
        Ok(resp
            .works
            .into_iter()
            .map(|w| LeanOpenAlexWork {
                id: w.id,
                doi: w.doi,
                title: w.title,
                publication_year: w.year,
                cited_by_count: w.cited_by_count,
            })
            .collect())
    }

    async fn handle_search(
        &self,
        req: &OpenAlexRequest,
        limit: usize,
        offset: usize,
        cx: &Context,
    ) -> Result<OpenAlexResponse> {
        let query = clean_opt(req.query.as_deref());
        let doi = req.doi.as_deref().and_then(normalize_doi);
        let author_id = clean_opt(req.author_id.as_deref()).map(|s| normalize_openalex_id(&s));
        let mut filters = build_common_filters(req.year_from, req.year_to, req.open_access_only);
        if let Some(d) = &doi {
            filters.push(format!("doi:https://doi.org/{d}"));
        }
        if let Some(aid) = &author_id {
            filters.push(format!("authorships.author.id:{aid}"));
        }

        if query.is_none() && filters.is_empty() {
            return Err(ZotError::InvalidInput(
                "OpenAlex search requires 'query' or at least one filter".to_string(),
            ));
        }

        let (raw_works, meta_count) = self
            .fetch_works_list(
                query.as_deref(),
                &filters,
                req.sort.as_deref(),
                limit,
                offset,
                cx,
            )
            .await?;

        Ok(build_list_response(
            OpenAlexAction::Search,
            None,
            raw_works,
            meta_count,
            offset,
            limit,
            req.include_abstract,
        ))
    }

    async fn handle_work(&self, req: &OpenAlexRequest, cx: &Context) -> Result<OpenAlexResponse> {
        let raw = self.fetch_single_work_from_req(req, cx).await?;
        let resolved_id = raw
            .get("id")
            .and_then(Value::as_str)
            .map(normalize_openalex_id);
        let max_abs = match req.include_abstract {
            Some(false) => 0,
            _ => 1_500,
        };
        let work = project_work(&raw, true, max_abs, 20);
        Ok(OpenAlexResponse {
            action: OpenAlexAction::Work.as_str().to_string(),
            resolved_id,
            total_count: 1,
            offset: 0,
            limit: 1,
            dedup_collapsed: 0,
            truncated: false,
            works: vec![work],
        })
    }

    async fn handle_citations(
        &self,
        req: &OpenAlexRequest,
        limit: usize,
        offset: usize,
        cx: &Context,
    ) -> Result<OpenAlexResponse> {
        let target_id = self.resolve_work_id(req, cx).await?;
        let mut filters = vec![format!("cites:{target_id}")];
        filters.extend(build_common_filters(
            req.year_from,
            req.year_to,
            req.open_access_only,
        ));

        let (raw_works, meta_count) = self
            .fetch_works_list(
                clean_opt(req.query.as_deref()).as_deref(),
                &filters,
                req.sort.as_deref(),
                limit,
                offset,
                cx,
            )
            .await?;

        Ok(build_list_response(
            OpenAlexAction::Citations,
            Some(target_id),
            raw_works,
            meta_count,
            offset,
            limit,
            req.include_abstract,
        ))
    }

    async fn handle_references(
        &self,
        req: &OpenAlexRequest,
        limit: usize,
        offset: usize,
        cx: &Context,
    ) -> Result<OpenAlexResponse> {
        let work_val = self.fetch_single_work_from_req(req, cx).await?;
        let target_id = work_val
            .get("id")
            .and_then(Value::as_str)
            .map(normalize_openalex_id)
            .or_else(|| clean_opt(req.work_id.as_deref()).map(|s| normalize_openalex_id(&s)));

        let ref_ids: Vec<String> = work_val
            .get("referenced_works")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(normalize_openalex_id)
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        if ref_ids.is_empty() {
            return Ok(OpenAlexResponse {
                action: OpenAlexAction::References.as_str().to_string(),
                resolved_id: target_id,
                total_count: 0,
                offset,
                limit,
                dedup_collapsed: 0,
                truncated: false,
                works: Vec::new(),
            });
        }

        let extra_filters = build_common_filters(req.year_from, req.year_to, req.open_access_only);
        let has_extra_filters =
            !extra_filters.is_empty() || clean_opt(req.sort.as_deref()).is_some();

        let (selected_ids, total_refs) = if has_extra_filters {
            (
                ref_ids.iter().take(200).cloned().collect::<Vec<_>>(),
                ref_ids.len(),
            )
        } else {
            let sliced = ref_ids
                .iter()
                .skip(offset)
                .take(limit)
                .cloned()
                .collect::<Vec<_>>();
            (sliced, ref_ids.len())
        };

        if selected_ids.is_empty() {
            return Ok(OpenAlexResponse {
                action: OpenAlexAction::References.as_str().to_string(),
                resolved_id: target_id,
                total_count: total_refs,
                offset,
                limit,
                dedup_collapsed: 0,
                truncated: false,
                works: Vec::new(),
            });
        }

        let mut all_raw = Vec::new();
        for batch in selected_ids.chunks(50) {
            let mut filters = vec![format!("openalex:{}", batch.join("|"))];
            filters.extend(extra_filters.clone());
            let (batch_works, _) = self
                .fetch_works_list(None, &filters, req.sort.as_deref(), batch.len(), 0, cx)
                .await?;
            all_raw.extend(batch_works);
        }

        if has_extra_filters && offset > 0 {
            if offset >= all_raw.len() {
                all_raw.clear();
            } else {
                all_raw = all_raw.into_iter().skip(offset).take(limit).collect();
            }
        } else if has_extra_filters {
            all_raw.truncate(limit);
        }

        Ok(build_list_response(
            OpenAlexAction::References,
            target_id,
            all_raw,
            Some(total_refs),
            offset,
            limit,
            req.include_abstract,
        ))
    }

    async fn handle_author(
        &self,
        req: &OpenAlexRequest,
        limit: usize,
        offset: usize,
        cx: &Context,
    ) -> Result<OpenAlexResponse> {
        let author_id = if let Some(aid) = clean_opt(req.author_id.as_deref()) {
            normalize_openalex_id(&aid)
        } else if let Some(q) = clean_opt(req.query.as_deref()) {
            match self.resolve_author_id_by_name(&q, cx).await? {
                Some(id) => id,
                None => {
                    return Ok(OpenAlexResponse {
                        action: OpenAlexAction::Author.as_str().to_string(),
                        resolved_id: None,
                        total_count: 0,
                        offset,
                        limit,
                        dedup_collapsed: 0,
                        truncated: false,
                        works: Vec::new(),
                    });
                }
            }
        } else {
            return Err(ZotError::InvalidInput(
                "OpenAlex author action requires 'author_id' or 'query'".to_string(),
            ));
        };

        let mut filters = vec![format!("authorships.author.id:{author_id}")];
        filters.extend(build_common_filters(
            req.year_from,
            req.year_to,
            req.open_access_only,
        ));
        let query_arg = if req.author_id.is_some() {
            clean_opt(req.query.as_deref())
        } else {
            None
        };

        let (raw_works, meta_count) = self
            .fetch_works_list(
                query_arg.as_deref(),
                &filters,
                req.sort.as_deref(),
                limit,
                offset,
                cx,
            )
            .await?;

        Ok(build_list_response(
            OpenAlexAction::Author,
            Some(author_id),
            raw_works,
            meta_count,
            offset,
            limit,
            req.include_abstract,
        ))
    }

    async fn resolve_work_id(&self, req: &OpenAlexRequest, cx: &Context) -> Result<String> {
        if let Some(wid) = clean_opt(req.work_id.as_deref()) {
            let norm = normalize_openalex_id(&wid);
            if !norm.is_empty() {
                return Ok(norm);
            }
        }
        let work = self.fetch_single_work_from_req(req, cx).await?;
        work.get("id")
            .and_then(Value::as_str)
            .map(normalize_openalex_id)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ZotError::NotFound("OpenAlex work response missing 'id'".to_string()))
    }

    async fn fetch_single_work_from_req(
        &self,
        req: &OpenAlexRequest,
        cx: &Context,
    ) -> Result<Value> {
        let path_id = if let Some(wid) = clean_opt(req.work_id.as_deref()) {
            normalize_openalex_id(&wid)
        } else if let Some(raw_doi) = clean_opt(req.doi.as_deref()) {
            let norm = normalize_doi(&raw_doi).ok_or_else(|| {
                ZotError::InvalidInput(format!("invalid DOI for OpenAlex lookup: '{raw_doi}'"))
            })?;
            format!("https://doi.org/{norm}")
        } else {
            return Err(ZotError::InvalidInput(format!(
                "OpenAlex '{}' action requires 'work_id' or 'doi'",
                req.action.as_str()
            )));
        };

        let base_path = format!("{}/works/{path_id}", self.base_url);
        let mut url = url::Url::parse(&base_path)
            .map_err(|e| ZotError::InvalidInput(format!("invalid OpenAlex work URL: {e}")))?;
        {
            let mut qp = url.query_pairs_mut();
            qp.append_pair("select", WORK_SELECT_FIELDS);
            if let Some(key) = &self.api_key {
                qp.append_pair("api_key", key);
            }
        }
        self.get_json(url.as_str(), cx).await
    }

    async fn resolve_author_id_by_name(&self, name: &str, cx: &Context) -> Result<Option<String>> {
        let mut url = url::Url::parse(&format!("{}/authors", self.base_url))
            .map_err(|e| ZotError::InvalidInput(format!("invalid OpenAlex authors URL: {e}")))?;
        {
            let mut qp = url.query_pairs_mut();
            qp.append_pair("search", name.trim());
            qp.append_pair("per-page", "1");
            qp.append_pair("select", "id,display_name");
            if let Some(key) = &self.api_key {
                qp.append_pair("api_key", key);
            }
        }
        let val = self.get_json(url.as_str(), cx).await?;
        let first_id = val
            .get("results")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|a| a.get("id"))
            .and_then(Value::as_str)
            .map(normalize_openalex_id)
            .filter(|s| !s.is_empty());
        Ok(first_id)
    }

    async fn fetch_works_list(
        &self,
        query: Option<&str>,
        filters: &[String],
        sort: Option<&str>,
        limit: usize,
        offset: usize,
        cx: &Context,
    ) -> Result<(Vec<Value>, Option<usize>)> {
        let per_page = limit.clamp(1, 200);
        let mut url = url::Url::parse(&format!("{}/works", self.base_url))
            .map_err(|e| ZotError::InvalidInput(format!("invalid OpenAlex works URL: {e}")))?;
        {
            let mut qp = url.query_pairs_mut();
            if let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) {
                qp.append_pair("search", q);
            }
            if !filters.is_empty() {
                qp.append_pair("filter", &filters.join(","));
            }
            if let Some(s) = sort.map(str::trim).filter(|s| !s.is_empty()) {
                qp.append_pair("sort", s);
            }
            qp.append_pair("per-page", &per_page.to_string());
            if offset > 0 {
                let page = (offset / per_page) + 1;
                qp.append_pair("page", &page.to_string());
            }
            qp.append_pair("select", LIST_SELECT_FIELDS);
            if let Some(key) = &self.api_key {
                qp.append_pair("api_key", key);
            }
        }

        let val = self.get_json(url.as_str(), cx).await?;
        let meta_count = val
            .get("meta")
            .and_then(|m| m.get("count"))
            .and_then(Value::as_u64)
            .map(|c| c as usize);
        let mut results = val
            .get("results")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let intra_offset = offset % per_page;
        if intra_offset > 0 {
            if intra_offset >= results.len() {
                results.clear();
            } else {
                results = results.into_iter().skip(intra_offset).collect();
            }
        }
        results.truncate(limit);
        Ok((results, meta_count))
    }

    async fn get_json(&self, url: &str, cx: &Context) -> Result<Value> {
        let mut req_builder = self.http.request(reqwest::Method::GET, url)?;
        if let Some(key) = &self.api_key {
            req_builder = req_builder.header("Authorization", format!("Bearer {key}"));
        }
        let resp = self.http.execute(req_builder.build()?, cx).await?;
        let status = resp.status();
        if status.as_u16() == 404 {
            let body = resp.text().await.unwrap_or_default();
            return Err(ZotError::NotFound(format!(
                "OpenAlex resource not found: {body}"
            )));
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ZotError::Upstream {
                status: status.as_u16(),
                message: format!("OpenAlex request failed: {body}"),
            });
        }
        Ok(resp.json().await?)
    }
}

/// Top-level helper executing `query_openalex` from `UpstreamConfig` and `TracedHttpClient`.
pub async fn query_openalex(
    upstream: &UpstreamConfig,
    http: TracedHttpClient,
    req: &OpenAlexRequest,
    cx: &Context,
) -> Result<OpenAlexResponse> {
    OpenAlexClient::new(upstream, http)
        .query_openalex(req, cx)
        .await
}

/// Encode OpenAlex `publication_year` filter cleanly (NEVER `>=` or `<=`).
///
/// - Both bounds: `publication_year:{year_from}-{year_to}`
/// - Lower bound only: `publication_year:>{year_from - 1}`
/// - Upper bound only: `publication_year:<{year_to + 1}`
pub fn encode_year_filter(year_from: Option<i32>, year_to: Option<i32>) -> Option<String> {
    match (year_from, year_to) {
        (Some(from), Some(to)) => Some(format!("publication_year:{from}-{to}")),
        (Some(from), None) => Some(format!("publication_year:>{}", from.saturating_sub(1))),
        (None, Some(to)) => Some(format!("publication_year:<{}", to.saturating_add(1))),
        (None, None) => None,
    }
}

/// Reconstruct clean plain text from an OpenAlex `abstract_inverted_index` object.
pub fn reconstruct_abstract(inverted_index: &Value) -> Option<String> {
    let obj = inverted_index.as_object()?;
    if obj.is_empty() {
        return None;
    }
    let mut positions: Vec<(u64, &str)> = Vec::new();
    for (word, indices) in obj {
        let Some(arr) = indices.as_array() else {
            continue;
        };
        for idx_val in arr {
            if let Some(pos) = idx_val.as_u64() {
                positions.push((pos, word.as_str()));
            }
        }
    }
    if positions.is_empty() {
        return None;
    }
    positions.sort_by_key(|(pos, _)| *pos);
    let joined = positions
        .into_iter()
        .map(|(_, w)| w)
        .collect::<Vec<_>>()
        .join(" ");
    let cleaned = joined.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// Normalize a DOI into a canonical version-collapsed stem for preprint/repository deduplication.
///
/// Examples:
/// - `https://doi.org/10.48550/arXiv.2301.12345v2` -> `10.48550/arxiv.2301.12345`
/// - `10.5281/zenodo.123456.v1` -> `10.5281/zenodo.123456`
/// - `10.31219/osf.io/abcde_v2` -> `10.31219/osf.io/abcde`
/// - `10.21203/rs.3.rs-999/v1` -> `10.21203/rs.3.rs-999`
pub fn canonical_doi_stem(raw_doi: &str) -> Option<String> {
    let norm = normalize_doi(raw_doi)?;
    let (stem, _) = split_doi_version_suffix(&norm);
    Some(stem.to_string())
}

fn split_doi_version_suffix(norm_doi: &str) -> (&str, u32) {
    // Explicit separator + version suffix: `.v1`, `_v2`, `/v3`
    if let Some((prefix, ver)) = strip_trailing_sep_version(norm_doi) {
        return (prefix, ver);
    }

    // Bare `v<digits>` suffix on known preprint / repository DOI namespaces
    let is_repo_or_preprint = norm_doi.starts_with("10.48550/")
        || norm_doi.contains("arxiv")
        || norm_doi.contains("zenodo")
        || norm_doi.contains("osf.io")
        || norm_doi.starts_with("10.31219/")
        || norm_doi.starts_with("10.31235/")
        || norm_doi.starts_with("10.31234/")
        || norm_doi.starts_with("10.1101/")
        || norm_doi.starts_with("10.6084/")
        || norm_doi.starts_with("10.21203/")
        || norm_doi.contains("preprint")
        || norm_doi.contains("hal.");

    if is_repo_or_preprint {
        if let Some((prefix, ver)) = strip_trailing_bare_v_digits(norm_doi) {
            return (prefix, ver);
        }
    }

    (norm_doi, 0)
}

fn strip_trailing_sep_version(s: &str) -> Option<(&str, u32)> {
    let bytes = s.as_bytes();
    let mut digit_start = bytes.len();
    while digit_start > 0 && bytes[digit_start - 1].is_ascii_digit() {
        digit_start -= 1;
    }
    if digit_start == bytes.len() || digit_start < 3 {
        return None;
    }
    if bytes[digit_start - 1] != b'v' {
        return None;
    }
    if !matches!(bytes[digit_start - 2], b'.' | b'_' | b'/') {
        return None;
    }
    let stem = &s[..digit_start - 2];
    if !stem.contains('/') {
        return None;
    }
    let ver = s[digit_start..].parse::<u32>().ok()?;
    Some((stem, ver))
}

fn strip_trailing_bare_v_digits(s: &str) -> Option<(&str, u32)> {
    let bytes = s.as_bytes();
    let mut digit_start = bytes.len();
    while digit_start > 0 && bytes[digit_start - 1].is_ascii_digit() {
        digit_start -= 1;
    }
    if digit_start == bytes.len() || digit_start < 2 {
        return None;
    }
    if bytes[digit_start - 1] != b'v' {
        return None;
    }
    let stem = &s[..digit_start - 1];
    if !stem.contains('/') || stem.ends_with('/') {
        return None;
    }
    let ver = s[digit_start..].parse::<u32>().ok()?;
    Some((stem, ver))
}

fn build_common_filters(
    year_from: Option<i32>,
    year_to: Option<i32>,
    open_access_only: Option<bool>,
) -> Vec<String> {
    let mut filters = Vec::new();
    if let Some(yf) = encode_year_filter(year_from, year_to) {
        filters.push(yf);
    }
    if open_access_only == Some(true) {
        filters.push("is_oa:true".to_string());
    }
    filters
}

fn normalize_openalex_id(raw: &str) -> String {
    let mut s = raw.trim();
    for prefix in [
        "https://openalex.org/works/",
        "http://openalex.org/works/",
        "https://openalex.org/authors/",
        "http://openalex.org/authors/",
        "https://openalex.org/",
        "http://openalex.org/",
        "works/",
        "authors/",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim();
        }
    }
    s.trim_matches('/').to_string()
}

fn clean_opt(s: Option<&str>) -> Option<String> {
    s.map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

fn build_list_response(
    action: OpenAlexAction,
    resolved_id: Option<String>,
    raw_works: Vec<Value>,
    meta_count: Option<usize>,
    offset: usize,
    limit: usize,
    include_abstract: Option<bool>,
) -> OpenAlexResponse {
    let count_hint = raw_works.len();
    let max_abs = match include_abstract {
        Some(true) => 240,
        Some(false) => 0,
        None if count_hint <= 15 => 220,
        None => 0,
    };
    let include_oa_url = count_hint <= 20;
    let max_authors = if count_hint <= 15 { 3 } else { 1 };

    let projected: Vec<(OpenAlexWork, u32)> = raw_works
        .iter()
        .map(|raw| {
            let work = project_work(raw, include_oa_url, max_abs, max_authors);
            let ver = work
                .doi
                .as_deref()
                .and_then(normalize_doi)
                .map(|d| split_doi_version_suffix(&d).1)
                .unwrap_or(0);
            (work, ver)
        })
        .collect();

    let (works, dedup_collapsed) = deduplicate_works(projected);
    let total_count = meta_count.unwrap_or(works.len());

    let mut resp = OpenAlexResponse {
        action: action.as_str().to_string(),
        resolved_id,
        total_count,
        offset,
        limit,
        dedup_collapsed,
        truncated: false,
        works,
    };

    enforce_response_budget(&mut resp, MAX_LIST_PAYLOAD_BYTES);
    resp
}

fn deduplicate_works(items: Vec<(OpenAlexWork, u32)>) -> (Vec<OpenAlexWork>, usize) {
    let mut out: Vec<(OpenAlexWork, u32)> = Vec::with_capacity(items.len());
    let mut stem_index: HashMap<String, usize> = HashMap::new();
    let mut id_seen: HashSet<String> = HashSet::new();
    let mut collapsed = 0usize;

    for (work, ver) in items {
        let stem = work.doi.as_deref().and_then(canonical_doi_stem);
        if let Some(stem_key) = stem {
            if let Some(&idx) = stem_index.get(&stem_key) {
                collapsed += 1;
                let replace = should_prefer_work(&work, ver, &out[idx].0, out[idx].1);
                if replace {
                    out[idx] = (work, ver);
                }
                continue;
            }
            if !work.id.is_empty() && !id_seen.insert(work.id.clone()) {
                collapsed += 1;
                continue;
            }
            stem_index.insert(stem_key, out.len());
            out.push((work, ver));
        } else {
            if !work.id.is_empty() && !id_seen.insert(work.id.clone()) {
                collapsed += 1;
                continue;
            }
            out.push((work, ver));
        }
    }

    (out.into_iter().map(|(w, _)| w).collect(), collapsed)
}

fn should_prefer_work(
    cand: &OpenAlexWork,
    cand_ver: u32,
    curr: &OpenAlexWork,
    curr_ver: u32,
) -> bool {
    let cand_cites = cand.cited_by_count.unwrap_or(0);
    let curr_cites = curr.cited_by_count.unwrap_or(0);
    if cand_cites != curr_cites {
        return cand_cites > curr_cites;
    }
    if cand_ver != curr_ver {
        return cand_ver > curr_ver;
    }
    let cand_rich = usize::from(cand.abstract_text.is_some()) + usize::from(cand.biblio.is_some());
    let curr_rich = usize::from(curr.abstract_text.is_some()) + usize::from(curr.biblio.is_some());
    cand_rich > curr_rich
}

fn project_work(
    raw: &Value,
    include_oa_url: bool,
    max_abstract_chars: usize,
    max_authors: usize,
) -> OpenAlexWork {
    let id = raw
        .get("id")
        .and_then(Value::as_str)
        .map(normalize_openalex_id)
        .unwrap_or_default();

    let doi = raw
        .get("doi")
        .and_then(Value::as_str)
        .and_then(normalize_doi);

    let title = raw
        .get("title")
        .or_else(|| raw.get("display_name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, 240));

    let authors = extract_authors(raw.get("authorships"), max_authors);
    let year = raw
        .get("publication_year")
        .and_then(Value::as_i64)
        .map(|y| y as i32);

    let venue = raw
        .get("primary_location")
        .and_then(|pl| pl.get("source"))
        .and_then(|s| s.get("display_name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, 80));

    let biblio = extract_biblio(raw.get("biblio"));
    let cited_by_count = raw.get("cited_by_count").and_then(Value::as_u64);

    let oa_obj = raw.get("open_access");
    let is_oa = oa_obj.and_then(|o| o.get("is_oa")).and_then(Value::as_bool);
    let oa_url = if include_oa_url {
        oa_obj
            .and_then(|o| o.get("oa_url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                raw.get("primary_location")
                    .and_then(|pl| pl.get("pdf_url"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
    } else {
        None
    };

    let abstract_text = if max_abstract_chars > 0 {
        raw.get("abstract_inverted_index")
            .and_then(reconstruct_abstract)
            .or_else(|| {
                raw.get("abstract")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .map(|abs| truncate_chars(&abs, max_abstract_chars))
    } else {
        None
    };

    OpenAlexWork {
        id,
        doi,
        title,
        authors,
        year,
        venue,
        biblio,
        cited_by_count,
        is_oa,
        oa_url,
        abstract_text,
    }
}

fn extract_authors(authorships: Option<&Value>, max_authors: usize) -> Vec<String> {
    let Some(arr) = authorships.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut names: Vec<String> = arr
        .iter()
        .filter_map(|a| {
            a.get("author")
                .and_then(|au| au.get("display_name"))
                .or_else(|| a.get("raw_author_name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .collect();
    if names.len() > max_authors && max_authors > 0 {
        let first = names[0].clone();
        if max_authors == 1 {
            return vec![format!("{first} et al.")];
        }
        names.truncate(max_authors);
        names.push("et al.".to_string());
    }
    names
}

fn extract_biblio(val: Option<&Value>) -> Option<OpenAlexBiblio> {
    let obj = val?.as_object()?;
    let opt_str = |k: &str| -> Option<String> {
        obj.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let volume = opt_str("volume");
    let issue = opt_str("issue");
    let first_page = opt_str("first_page");
    let last_page = opt_str("last_page");
    let pages = match (first_page, last_page) {
        (Some(f), Some(l)) if f == l => Some(f),
        (Some(f), Some(l)) => Some(format!("{f}-{l}")),
        (Some(f), None) => Some(f),
        (None, Some(l)) => Some(l),
        (None, None) => None,
    };
    let bib = OpenAlexBiblio {
        volume,
        issue,
        pages,
    };
    if bib.is_empty() {
        None
    } else {
        Some(bib)
    }
}

fn enforce_response_budget(resp: &mut OpenAlexResponse, max_bytes: usize) {
    let serialized_len = |r: &OpenAlexResponse| -> usize {
        serde_json::to_vec(r).map(|v| v.len()).unwrap_or(usize::MAX)
    };

    if serialized_len(resp) <= max_bytes {
        return;
    }

    // Pass 1: strip abstracts and oa_url from list items, cap authors to 1
    for w in &mut resp.works {
        w.abstract_text = None;
        w.oa_url = None;
        if w.authors.len() > 1 {
            w.authors.truncate(1);
        }
    }
    if serialized_len(resp) <= max_bytes {
        return;
    }

    // Pass 2: drop venue & is_oa, shorten title to 80 chars, simplify author to first item
    for w in &mut resp.works {
        w.venue = None;
        w.is_oa = None;
        if let Some(t) = &w.title {
            w.title = Some(truncate_chars(t, 80));
        }
    }
    if serialized_len(resp) <= max_bytes {
        return;
    }

    // Pass 3: drop cited_by_count & shorten title to 48 chars while preserving biblio
    for w in &mut resp.works {
        w.cited_by_count = None;
        if let Some(t) = &w.title {
            w.title = Some(truncate_chars(t, 48));
        }
        if let Some(first) = w.authors.first_mut() {
            *first = truncate_chars(first, 20);
        }
    }
    if serialized_len(resp) <= max_bytes {
        return;
    }

    // Pass 4: shorten titles to 28 chars & clear authors if still over budget (50+ dense records)
    for w in &mut resp.works {
        w.authors.clear();
        if let Some(t) = &w.title {
            w.title = Some(truncate_chars(t, 28));
        }
    }
    if serialized_len(resp) <= max_bytes {
        return;
    }

    // Last resort: trim trailing works until under budget
    while !resp.works.is_empty() && serialized_len(resp) > max_bytes {
        resp.works.pop();
        resp.truncated = true;
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    if max_chars <= 3 {
        return s.chars().take(max_chars).collect();
    }
    let mut out: String = s.chars().take(max_chars - 3).collect();
    out.push_str("...");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::{Path as AxPath, Query};
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::get;
    use axum::Router;
    use serde_json::json;
    use std::collections::HashMap as StdHashMap;
    use std::sync::{Arc, Mutex};

    fn test_upstream(base_url: String, api_key: Option<String>) -> UpstreamConfig {
        UpstreamConfig {
            translation_url: None,
            openalex_api_key: api_key,
            openalex_base_url: base_url,
            unpaywall_email: None,
            unpaywall_base_url: "http://127.0.0.1:9".to_string(),
            crossref_base_url: "http://127.0.0.1:9".to_string(),
            doab_base_url: "http://127.0.0.1:9".to_string(),
            oapen_base_url: "http://127.0.0.1:9".to_string(),
            openlibrary_base_url: "http://127.0.0.1:9".to_string(),
            google_books_base_url: "http://127.0.0.1:9".to_string(),
            loc_sru_base_url: "http://127.0.0.1:9".to_string(),
            courtlistener_base_url: "http://127.0.0.1:9".to_string(),
            courtlistener_api_key: None,
            mistral_api_key: None,
            mistral_base_url: "http://127.0.0.1:9".to_string(),
        }
    }

    #[test]
    fn year_filter_uses_valid_openalex_syntax_and_never_uses_gte_lte() {
        assert_eq!(
            encode_year_filter(Some(2020), None).as_deref(),
            Some("publication_year:>2019")
        );
        assert_eq!(
            encode_year_filter(None, Some(2024)).as_deref(),
            Some("publication_year:<2025")
        );
        assert_eq!(
            encode_year_filter(Some(2020), Some(2024)).as_deref(),
            Some("publication_year:2020-2024")
        );
        assert_eq!(encode_year_filter(None, None), None);
        for f in [
            encode_year_filter(Some(2020), None),
            encode_year_filter(None, Some(2024)),
            encode_year_filter(Some(2020), Some(2024)),
        ]
        .into_iter()
        .flatten()
        {
            assert!(!f.contains(">="));
            assert!(!f.contains("<="));
        }
    }

    #[test]
    fn reconstructs_inverted_index_and_collapses_doi_version_stems() {
        let idx = json!({
            "Platform": [0],
            "governance": [1, 4],
            "requires": [2],
            "transparent": [3]
        });
        assert_eq!(
            reconstruct_abstract(&idx).as_deref(),
            Some("Platform governance requires transparent governance")
        );

        assert_eq!(
            canonical_doi_stem("https://doi.org/10.48550/arXiv.2301.12345v1"),
            canonical_doi_stem("10.48550/arxiv.2301.12345v2")
        );
        assert_eq!(
            canonical_doi_stem("10.5281/zenodo.7654321.v1"),
            canonical_doi_stem("10.5281/zenodo.7654321.v2")
        );
        assert_eq!(
            canonical_doi_stem("10.31219/osf.io/abcde_v1"),
            canonical_doi_stem("10.31219/osf.io/abcde_v2")
        );
        // Distinct journal DOIs must not collide
        assert_ne!(
            canonical_doi_stem("10.1371/journal.pone.0123451"),
            canonical_doi_stem("10.1371/journal.pone.0123452")
        );
    }

    #[tokio::test]
    async fn citations_dedups_preprint_versions_keeps_biblio_and_stays_under_10kb_for_50_citers() {
        let recorded_queries: Arc<Mutex<Vec<StdHashMap<String, String>>>> =
            Arc::new(Mutex::new(Vec::new()));
        let rec_clone = recorded_queries.clone();

        let app = Router::new().route(
            "/works",
            get(move |Query(params): Query<StdHashMap<String, String>>| {
                let rec = rec_clone.clone();
                async move {
                    let filter = params.get("filter").cloned().unwrap_or_default();
                    if filter.contains(">=") || filter.contains("<=") {
                        return (StatusCode::BAD_REQUEST, "invalid >= or <= filter").into_response();
                    }
                    rec.lock().unwrap().push(params);

                    let mut results = Vec::new();
                    // 2 duplicate versioned arXiv citers + 1 duplicate Zenodo citer + 49 distinct citers = 50 unique after dedup
                    results.push(json!({
                        "id": "https://openalex.org/W9001",
                        "doi": "https://doi.org/10.48550/arXiv.2401.00001v1",
                        "title": "Preprint Citer Version One",
                        "publication_year": 2024,
                        "cited_by_count": 2,
                        "authorships": [{"author": {"display_name": "Ada Lovelace"}}],
                        "biblio": {"volume": "10", "issue": "1", "first_page": "1", "last_page": "15"},
                        "open_access": {"is_oa": true, "oa_url": "https://arxiv.org/pdf/2401.00001v1.pdf"}
                    }));
                    results.push(json!({
                        "id": "https://openalex.org/W9002",
                        "doi": "https://doi.org/10.48550/arXiv.2401.00001v2",
                        "title": "Preprint Citer Version Two",
                        "publication_year": 2024,
                        "cited_by_count": 7,
                        "authorships": [{"author": {"display_name": "Ada Lovelace"}}],
                        "biblio": {"volume": "10", "issue": "1", "first_page": "1", "last_page": "18"},
                        "open_access": {"is_oa": true, "oa_url": "https://arxiv.org/pdf/2401.00001v2.pdf"}
                    }));
                    results.push(json!({
                        "id": "https://openalex.org/W9003",
                        "doi": "https://doi.org/10.5281/zenodo.555555.v1",
                        "title": "Zenodo Dataset Paper v1",
                        "publication_year": 2024,
                        "cited_by_count": 3,
                        "authorships": [{"author": {"display_name": "Grace Hopper"}}],
                        "biblio": {"volume": "2", "issue": "4", "first_page": "20", "last_page": "35"},
                        "open_access": {"is_oa": true}
                    }));
                    results.push(json!({
                        "id": "https://openalex.org/W9004",
                        "doi": "https://doi.org/10.5281/zenodo.555555.v2",
                        "title": "Zenodo Dataset Paper v2",
                        "publication_year": 2024,
                        "cited_by_count": 5,
                        "authorships": [{"author": {"display_name": "Grace Hopper"}}],
                        "biblio": {"volume": "2", "issue": "4", "first_page": "20", "last_page": "36"},
                        "open_access": {"is_oa": true}
                    }));

                    for i in 1..=48 {
                        results.push(json!({
                            "id": format!("https://openalex.org/W1000{i:02}"),
                            "doi": format!("https://doi.org/10.1234/gov.2024.{i:03}"),
                            "title": format!("Empirical Governance Study Number {i} on Algorithmic Moderation and Transparency"),
                            "publication_year": 2024,
                            "cited_by_count": i as u64,
                            "authorships": [
                                {"author": {"display_name": format!("Author {i} One")}},
                                {"author": {"display_name": format!("Author {i} Two")}}
                            ],
                            "primary_location": {"source": {"display_name": "Journal of Platform Law and Policy"}},
                            "biblio": {"volume": "42", "issue": "3", "first_page": "100", "last_page": "125"},
                            "open_access": {"is_oa": true, "oa_url": format!("https://repo.example.org/p{i}.pdf")},
                            "abstract_inverted_index": {"Platform": [0], "rules": [1], "matter": [2]}
                        }));
                    }

                    axum::Json(json!({
                        "meta": {"count": 52},
                        "results": results
                    }))
                    .into_response()
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let upstream = test_upstream(format!("http://{addr}"), Some("oa-secret-key".to_string()));
        let http = TracedHttpClient::new(None).unwrap();
        let cx = Context::new();

        let resp = query_openalex(
            &upstream,
            http,
            &OpenAlexRequest {
                action: OpenAlexAction::Citations,
                work_id: Some("https://openalex.org/W123456".to_string()),
                year_from: Some(2020),
                open_access_only: Some(true),
                limit: Some(60),
                ..Default::default()
            },
            &cx,
        )
        .await
        .unwrap();

        assert_eq!(resp.dedup_collapsed, 2);
        assert_eq!(resp.works.len(), 50);
        assert!(!resp.truncated);
        // Preferred v2 with higher citation count
        assert_eq!(resp.works[0].id, "W9002");
        assert_eq!(resp.works[1].id, "W9004");
        // Full biblio preserved across citers
        let bib = resp.works[2].biblio.as_ref().unwrap();
        assert_eq!(bib.volume.as_deref(), Some("42"));
        assert_eq!(bib.issue.as_deref(), Some("3"));
        assert_eq!(bib.pages.as_deref(), Some("100-125"));

        // Serialized JSON payload strictly < 10 KB for 50 citers
        let json_bytes = serde_json::to_vec(&resp).unwrap();
        assert!(
            json_bytes.len() < 10_000,
            "50-citer payload exceeded 10 KB: {} bytes",
            json_bytes.len()
        );

        // Verified api_key and valid >2019 filter sent
        let q_map = &recorded_queries.lock().unwrap()[0];
        assert_eq!(
            q_map.get("api_key").map(String::as_str),
            Some("oa-secret-key")
        );
        let filter = q_map.get("filter").map(String::as_str).unwrap();
        assert!(filter.contains("cites:W123456"));
        assert!(filter.contains("publication_year:>2019"));
        assert!(filter.contains("is_oa:true"));
    }

    #[tokio::test]
    async fn supports_work_references_search_and_author_actions() {
        let app = Router::new()
            .route(
                "/works/{*id}",
                get(|AxPath(id): AxPath<String>| async move {
                    if id == "W1" || id.contains("10.1000/main") {
                        axum::Json(json!({
                            "id": "https://openalex.org/W1",
                            "doi": "https://doi.org/10.1000/main",
                            "title": "Main Paper",
                            "publication_year": 2023,
                            "cited_by_count": 19,
                            "authorships": [{"author": {"display_name": "Jane Doe"}}],
                            "biblio": {"volume": "7", "issue": "2", "first_page": "44", "last_page": "60"},
                            "open_access": {"is_oa": true, "oa_url": "https://arxiv.org/pdf/2301.0001.pdf"},
                            "abstract_inverted_index": {"Concise": [0], "reconstructed": [1], "abstract": [2]},
                            "referenced_works": [
                                "https://openalex.org/W10",
                                "https://openalex.org/W11"
                            ]
                        }))
                        .into_response()
                    } else {
                        StatusCode::NOT_FOUND.into_response()
                    }
                }),
            )
            .route(
                "/authors",
                get(|Query(params): Query<StdHashMap<String, String>>| async move {
                    assert_eq!(params.get("search").map(String::as_str), Some("Jane Doe"));
                    axum::Json(json!({
                        "results": [{"id": "https://openalex.org/A777", "display_name": "Jane Doe"}]
                    }))
                }),
            )
            .route(
                "/works",
                get(|Query(params): Query<StdHashMap<String, String>>| async move {
                    let filter = params.get("filter").cloned().unwrap_or_default();
                    if filter.contains("openalex:W10|W11") {
                        axum::Json(json!({
                            "meta": {"count": 2},
                            "results": [
                                {"id": "https://openalex.org/W10", "title": "Ref Ten", "publication_year": 2019, "biblio": {"volume": "1", "first_page": "5"}},
                                {"id": "https://openalex.org/W11", "title": "Ref Eleven", "publication_year": 2020, "biblio": {"volume": "2", "issue": "1", "first_page": "8", "last_page": "12"}}
                            ]
                        }))
                    } else if filter.contains("authorships.author.id:A777") {
                        axum::Json(json!({
                            "meta": {"count": 1},
                            "results": [
                                {"id": "https://openalex.org/W55", "title": "Author Paper", "publication_year": 2022}
                            ]
                        }))
                    } else {
                        assert_eq!(params.get("search").map(String::as_str), Some("algorithmic due process"));
                        assert!(filter.contains("publication_year:2020-2024"));
                        axum::Json(json!({
                            "meta": {"count": 1},
                            "results": [
                                {"id": "https://openalex.org/W99", "title": "Algorithmic Due Process", "publication_year": 2021}
                            ]
                        }))
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let upstream = test_upstream(format!("http://{addr}"), None);
        let http = TracedHttpClient::new(None).unwrap();
        let cx = Context::new();

        // 1) work by DOI
        let work_resp = query_openalex(
            &upstream,
            http.clone(),
            &OpenAlexRequest {
                action: OpenAlexAction::Work,
                doi: Some("10.1000/main".to_string()),
                ..Default::default()
            },
            &cx,
        )
        .await
        .unwrap();
        assert_eq!(work_resp.works[0].id, "W1");
        assert_eq!(
            work_resp.works[0].abstract_text.as_deref(),
            Some("Concise reconstructed abstract")
        );
        assert_eq!(
            work_resp.works[0]
                .biblio
                .as_ref()
                .and_then(|b| b.pages.as_deref()),
            Some("44-60")
        );

        // 2) references
        let refs_resp = query_openalex(
            &upstream,
            http.clone(),
            &OpenAlexRequest {
                action: OpenAlexAction::References,
                work_id: Some("W1".to_string()),
                ..Default::default()
            },
            &cx,
        )
        .await
        .unwrap();
        assert_eq!(refs_resp.works.len(), 2);
        assert_eq!(refs_resp.works[0].id, "W10");
        assert_eq!(
            refs_resp.works[0].biblio.as_ref().unwrap().pages.as_deref(),
            Some("5")
        );

        // 3) author by name resolution
        let auth_resp = query_openalex(
            &upstream,
            http.clone(),
            &OpenAlexRequest {
                action: OpenAlexAction::Author,
                query: Some("Jane Doe".to_string()),
                ..Default::default()
            },
            &cx,
        )
        .await
        .unwrap();
        assert_eq!(auth_resp.resolved_id.as_deref(), Some("A777"));
        assert_eq!(auth_resp.works[0].id, "W55");

        // 4) search with year range
        let search_resp = query_openalex(
            &upstream,
            http,
            &OpenAlexRequest {
                action: OpenAlexAction::Search,
                query: Some("algorithmic due process".to_string()),
                year_from: Some(2020),
                year_to: Some(2024),
                ..Default::default()
            },
            &cx,
        )
        .await
        .unwrap();
        assert_eq!(search_resp.works[0].id, "W99");
    }
}
