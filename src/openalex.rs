//! OpenAlex discovery client foundation with lean default projections.

use opentelemetry::Context;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::UpstreamConfig;
use crate::error::{Result, ZotError};
use crate::telemetry::TracedHttpClient;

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
            api_key: upstream.openalex_api_key.clone(),
            http,
        }
    }

    pub async fn search_works(
        &self,
        query: &str,
        per_page: usize,
        cx: &Context,
    ) -> Result<Vec<LeanOpenAlexWork>> {
        let mut url = url::Url::parse(&format!("{}/works", self.base_url))
            .map_err(|e| ZotError::InvalidInput(format!("invalid OpenAlex base URL: {e}")))?;
        {
            let mut qp = url.query_pairs_mut();
            qp.append_pair("search", query.trim());
            qp.append_pair("per-page", &per_page.clamp(1, 50).to_string());
        }
        let mut req_builder = self.http.request(reqwest::Method::GET, url.as_str())?;
        if let Some(key) = &self.api_key {
            req_builder = req_builder.header("Authorization", format!("Bearer {key}"));
        }
        let resp = self.http.execute(req_builder.build()?, cx).await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ZotError::Upstream {
                status: status.as_u16(),
                message: format!("OpenAlex search failed: {body}"),
            });
        }
        let val: Value = resp.json().await?;
        let results = val
            .get("results")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(results
            .into_iter()
            .map(|w| LeanOpenAlexWork {
                id: w
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                doi: w.get("doi").and_then(Value::as_str).map(str::to_string),
                title: w.get("title").and_then(Value::as_str).map(str::to_string),
                publication_year: w
                    .get("publication_year")
                    .and_then(Value::as_i64)
                    .map(|y| y as i32),
                cited_by_count: w.get("cited_by_count").and_then(Value::as_u64),
            })
            .collect())
    }
}
