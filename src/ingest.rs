//! Ingestion and metadata resolution foundations across scholarly registries.

use opentelemetry::Context;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::UpstreamConfig;
use crate::error::{Result, ZotError};
use crate::telemetry::TracedHttpClient;

/// Metadata resolver client wired to configurable upstream base URLs.
#[derive(Clone, Debug)]
pub struct IngestResolver {
    pub upstream: UpstreamConfig,
    pub http: TracedHttpClient,
}

/// Minimal resolved bibliographic metadata record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedMetadata {
    pub source: String,
    pub doi: Option<String>,
    pub title: Option<String>,
    pub raw: Value,
}

impl IngestResolver {
    pub fn new(upstream: UpstreamConfig, http: TracedHttpClient) -> Self {
        Self { upstream, http }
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
}
