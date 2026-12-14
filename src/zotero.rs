//! Zotero Cloud API v3 and Zotero 10 Local API client with concurrency, backoff, CAS, and guards.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use md5::{Digest as _, Md5};
use opentelemetry::Context;
use rand::Rng;
use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Semaphore;
use tokio::time::{sleep, Instant};
use url::Url;
use uuid::Uuid;

use crate::config::{LibraryProfile, ZoteroMode};
use crate::error::{Result, ZotError};
use crate::telemetry::TracedHttpClient;

/// Maximum binary size accepted by Zotero local upload (< 4 GiB).
pub const MAX_LOCAL_BINARY_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_WRITE_CONCURRENCY: usize = 4;
const MAX_RETRIES: usize = 5;

/// Metadata headers returned for a Zotero API response or paginated sweep.
#[derive(Debug, Clone, Default)]
pub struct ZoteroPageMeta {
    pub last_modified_version: Option<u64>,
    pub server_id: Option<String>,
    pub total_results: Option<u64>,
}

/// Parsed Zotero API response paired with version & server-id headers.
#[derive(Debug, Clone)]
pub struct ZoteroResponse<T> {
    pub data: T,
    pub last_modified_version: Option<u64>,
    pub server_id: Option<String>,
    pub total_results: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct ZoteroDeleted {
    #[serde(default)]
    pub collections: Vec<String>,
    #[serde(default)]
    pub items: Vec<String>,
    #[serde(default)]
    pub searches: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ZoteroFulltextPayload {
    #[serde(default)]
    pub content: String,
    #[serde(rename = "indexedPages", default)]
    pub indexed_pages: u32,
    #[serde(rename = "totalPages", default)]
    pub total_pages: u32,
    #[serde(rename = "indexedChars", default)]
    pub indexed_chars: u64,
    #[serde(rename = "totalChars", default)]
    pub total_chars: u64,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum FileUploadAuthResponse {
    Exists {
        exists: u8,
    },
    Authorized {
        url: String,
        prefix: String,
        suffix: String,
        #[serde(rename = "contentType")]
        content_type: String,
        #[serde(rename = "uploadKey")]
        upload_key: String,
    },
}

/// Async client for Zotero Cloud v3 and Zotero 10 Local API.
#[derive(Clone, Debug)]
pub struct ZoteroClient {
    profile: LibraryProfile,
    http: TracedHttpClient,
    write_semaphore: Arc<Semaphore>,
    backoff_until: Arc<Mutex<Option<Instant>>>,
}

impl ZoteroClient {
    pub fn new(profile: LibraryProfile, http: TracedHttpClient) -> Self {
        Self {
            profile,
            http,
            write_semaphore: Arc::new(Semaphore::new(MAX_WRITE_CONCURRENCY)),
            backoff_until: Arc::new(Mutex::new(None)),
        }
    }

    pub fn profile(&self) -> &LibraryProfile {
        &self.profile
    }

    /// Generate a 32-character lowercase hexadecimal `Zotero-Write-Token`.
    pub fn new_write_token() -> String {
        Uuid::new_v4().simple().to_string()
    }

    fn base_api_url(&self) -> Result<String> {
        let prefix = self.profile.library_prefix()?;
        let root = match self.profile.mode {
            ZoteroMode::Cloud => self.profile.api_base.trim_end_matches('/'),
            ZoteroMode::Local => self.profile.local_url.trim_end_matches('/'),
            ZoteroMode::Offline => {
                return Err(ZotError::Config(
                    "Zotero network calls are disabled in ZOTMCP_MODE=offline".to_string(),
                ));
            }
        };
        Ok(format!("{root}/{prefix}"))
    }

    fn local_authorize_url(&self) -> Result<String> {
        let parsed = Url::parse(&self.profile.local_url).map_err(|e| {
            ZotError::Config(format!(
                "invalid ZOTERO_LOCAL_URL '{}': {e}",
                self.profile.local_url
            ))
        })?;
        let host = parsed
            .host_str()
            .ok_or_else(|| ZotError::Config("ZOTERO_LOCAL_URL missing host".to_string()))?;
        let port = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
        Ok(format!(
            "{}://{}{}/local/authorize",
            parsed.scheme(),
            host,
            port
        ))
    }

    fn build_headers(
        &self,
        write_token: Option<&str>,
        expected_version: Option<u64>,
    ) -> Result<HeaderMap> {
        let mut headers = HeaderMap::new();
        headers.insert("Zotero-API-Version", HeaderValue::from_static("3"));
        if self.profile.mode == ZoteroMode::Local {
            headers.insert("Zotero-Allowed-Request", HeaderValue::from_static("1"));
        }
        if let Some(key) = self.profile.api_key.as_deref().filter(|k| !k.is_empty()) {
            let val = HeaderValue::from_str(key)
                .map_err(|e| ZotError::Config(format!("invalid ZOTERO_API_KEY header: {e}")))?;
            headers.insert("Zotero-API-Key", val);
        }
        if let Some(tok) = write_token {
            let val = HeaderValue::from_str(tok)
                .map_err(|e| ZotError::InvalidInput(format!("invalid write token: {e}")))?;
            headers.insert("Zotero-Write-Token", val);
        }
        if let Some(ver) = expected_version {
            let val = HeaderValue::from_str(&ver.to_string())
                .map_err(|e| ZotError::InvalidInput(format!("invalid version header: {e}")))?;
            headers.insert("If-Unmodified-Since-Version", val);
        }
        Ok(headers)
    }

    async fn wait_for_backoff(&self) {
        let target = {
            let guard = self.backoff_until.lock().ok();
            guard.and_then(|g| *g)
        };
        if let Some(until) = target {
            let now = Instant::now();
            if until > now {
                sleep(until - now).await;
            }
        }
    }

    fn record_backoff_headers(&self, headers: &HeaderMap) {
        if let Some(secs) = headers
            .get("Backoff")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
        {
            if secs > 0 {
                let until = Instant::now() + Duration::from_secs(secs);
                if let Ok(mut guard) = self.backoff_until.lock() {
                    let next = guard.map_or(until, |prev| prev.max(until));
                    *guard = Some(next);
                }
            }
        }
    }

    async fn send_with_backoff<F>(&self, mut make_req: F, cx: &Context) -> Result<reqwest::Response>
    where
        F: FnMut() -> Result<reqwest::Request>,
    {
        for attempt in 0..=MAX_RETRIES {
            self.wait_for_backoff().await;
            let req = make_req()?;
            let resp = match self.http.execute(req, cx).await {
                Ok(r) => r,
                Err(ZotError::Http(err))
                    if attempt < MAX_RETRIES && is_retryable_reqwest_error(&err) =>
                {
                    let retry_secs = (1u64 << attempt).min(16);
                    let jitter_ms = rand::rng().random_range(50..250);
                    tracing::warn!(
                        attempt = attempt + 1,
                        max_retries = MAX_RETRIES,
                        error = %err,
                        "transient HTTP transport error; retrying with backoff"
                    );
                    sleep(Duration::from_secs(retry_secs) + Duration::from_millis(jitter_ms)).await;
                    continue;
                }
                Err(err) => return Err(err),
            };
            self.record_backoff_headers(resp.headers());

            let status = resp.status().as_u16();
            if status == 412 {
                let msg = resp.text().await.unwrap_or_default();
                return Err(ZotError::VersionConflict(msg));
            }
            if matches!(status, 429 | 500 | 502 | 503 | 504) {
                let retry_secs =
                    parse_retry_after(resp.headers()).unwrap_or_else(|| (1u64 << attempt).min(16));
                if attempt < MAX_RETRIES {
                    let jitter_ms = rand::rng().random_range(50..250);
                    sleep(Duration::from_secs(retry_secs) + Duration::from_millis(jitter_ms)).await;
                    continue;
                }
                if status == 429 || status == 503 {
                    return Err(ZotError::RateLimited {
                        retry_after_secs: retry_secs,
                    });
                }
            }
            return Ok(resp);
        }
        Err(ZotError::RateLimited {
            retry_after_secs: 8,
        })
    }

    /// Authorize against Zotero 10 Local API (`POST /local/authorize`).
    pub async fn authorize_local(&self, app_name: &str, cx: &Context) -> Result<Value> {
        let url = self.local_authorize_url()?;
        let headers = self.build_headers(None, None)?;
        let payload = json!({ "name": app_name });
        let resp = self
            .send_with_backoff(
                || {
                    Ok(self
                        .http
                        .request(Method::POST, &url)?
                        .headers(headers.clone())
                        .json(&payload)
                        .build()?)
                },
                cx,
            )
            .await?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(ZotError::Upstream {
                status,
                message: format!("POST /local/authorize failed: {body}"),
            });
        }
        let val: Value = resp.json().await.unwrap_or_else(|_| json!({"ok": true}));
        Ok(val)
    }

    /// Fetch collections modified since `since` across all pages.
    pub async fn get_collections_since(
        &self,
        since: u64,
        cx: &Context,
    ) -> Result<ZoteroResponse<Vec<Value>>> {
        let base = format!("{}/collections", self.base_api_url()?);
        self.get_paginated_array(&base, &[("since", since.to_string())], cx)
            .await
    }

    /// Fetch items modified since `since` with `include=data,bib` across all pages.
    pub async fn get_items_since(
        &self,
        since: u64,
        cx: &Context,
    ) -> Result<ZoteroResponse<Vec<Value>>> {
        let base = format!("{}/items", self.base_api_url()?);
        self.get_paginated_array(
            &base,
            &[
                ("since", since.to_string()),
                ("include", "data,bib".to_string()),
            ],
            cx,
        )
        .await
    }

    /// Stream items modified since `since` with `include=data,bib` page-by-page.
    pub async fn stream_items_since<F>(
        &self,
        since: u64,
        cx: &Context,
        on_page: F,
    ) -> Result<ZoteroPageMeta>
    where
        F: FnMut(Vec<Value>, &ZoteroPageMeta) -> Result<()>,
    {
        let base = format!("{}/items", self.base_api_url()?);
        self.stream_paginated_array(
            &base,
            &[
                ("since", since.to_string()),
                ("include", "data,bib".to_string()),
            ],
            cx,
            on_page,
        )
        .await
    }

    /// Fetch specific items by keys in 50-key batches with `include=data,bib`.
    pub async fn get_items_batch(
        &self,
        keys: &[String],
        cx: &Context,
    ) -> Result<ZoteroResponse<Vec<Value>>> {
        if keys.is_empty() {
            return Ok(ZoteroResponse {
                data: Vec::new(),
                last_modified_version: None,
                server_id: None,
                total_results: Some(0),
            });
        }
        let base = format!("{}/items", self.base_api_url()?);
        let headers = self.build_headers(None, None)?;
        let mut all = Vec::new();
        let mut last_ver = None;
        let mut server_id = None;

        for chunk in keys.chunks(50) {
            let joined = chunk.join(",");
            let mut url = Url::parse(&base)
                .map_err(|e| ZotError::InvalidInput(format!("invalid base url: {e}")))?;
            url.query_pairs_mut()
                .append_pair("itemKey", &joined)
                .append_pair("include", "data,bib")
                .append_pair("limit", "50");
            let url_str = url.to_string();
            let resp = self
                .send_with_backoff(
                    || {
                        Ok(self
                            .http
                            .request(Method::GET, &url_str)?
                            .headers(headers.clone())
                            .build()?)
                    },
                    cx,
                )
                .await?;
            let (meta_ver, meta_sid, meta_total) = extract_meta_headers(resp.headers());
            let _ = meta_total;
            last_ver = max_opt(last_ver, meta_ver);
            if meta_sid.is_some() {
                server_id = meta_sid;
            }
            if !resp.status().is_success() {
                let status = resp.status().as_u16();
                let body = resp.text().await.unwrap_or_default();
                return Err(ZotError::Upstream {
                    status,
                    message: format!("GET /items batch failed: {body}"),
                });
            }
            let batch: Vec<Value> = resp.json().await?;
            all.extend(batch);
        }

        let total = all.len() as u64;
        Ok(ZoteroResponse {
            data: all,
            last_modified_version: last_ver,
            server_id,
            total_results: Some(total),
        })
    }

    /// Fetch a single Zotero item with `include=data,bib` and optional CSL `style` (`None` on 404).
    pub async fn get_item_with_bib(
        &self,
        item_key: &str,
        style: Option<&str>,
        cx: &Context,
    ) -> Result<Option<Value>> {
        let key = item_key.trim();
        if key.is_empty() {
            return Err(ZotError::InvalidInput(
                "item_key cannot be empty".to_string(),
            ));
        }
        let mut url = Url::parse(&format!("{}/items/{}", self.base_api_url()?, key))
            .map_err(|e| ZotError::InvalidInput(format!("invalid url: {e}")))?;
        {
            let mut qp = url.query_pairs_mut();
            qp.append_pair("include", "data,bib");
            if let Some(st) = style.map(str::trim).filter(|s| !s.is_empty()) {
                qp.append_pair("style", st);
            }
        }
        let url_str = url.to_string();
        let headers = self.build_headers(None, None)?;
        let resp = self
            .send_with_backoff(
                || {
                    Ok(self
                        .http
                        .request(Method::GET, &url_str)?
                        .headers(headers.clone())
                        .build()?)
                },
                cx,
            )
            .await?;
        if resp.status().as_u16() == 404 {
            return Ok(None);
        }
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(ZotError::Upstream {
                status,
                message: format!("GET /items/{key} failed: {body}"),
            });
        }
        let val: Value = resp.json().await?;
        Ok(Some(val))
    }

    /// Fetch items belonging to a saved search (`GET /searches/<key>/items`).
    pub async fn list_saved_search_items(
        &self,
        search_key: &str,
        cx: &Context,
    ) -> Result<ZoteroResponse<Vec<Value>>> {
        let key = search_key.trim();
        if key.is_empty() {
            return Err(ZotError::InvalidInput(
                "search_key cannot be empty".to_string(),
            ));
        }
        let base = format!("{}/searches/{}/items", self.base_api_url()?, key);
        self.get_paginated_array(&base, &[("include", "data,bib".to_string())], cx)
            .await
    }

    /// Fetch attachment fulltext version map modified since `since`.
    pub async fn get_fulltext_since(
        &self,
        since: u64,
        cx: &Context,
    ) -> Result<ZoteroResponse<HashMap<String, u64>>> {
        let mut url = Url::parse(&format!("{}/fulltext", self.base_api_url()?))
            .map_err(|e| ZotError::InvalidInput(format!("invalid url: {e}")))?;
        url.query_pairs_mut()
            .append_pair("since", &since.to_string());
        let url_str = url.to_string();
        let headers = self.build_headers(None, None)?;
        let resp = self
            .send_with_backoff(
                || {
                    Ok(self
                        .http
                        .request(Method::GET, &url_str)?
                        .headers(headers.clone())
                        .build()?)
                },
                cx,
            )
            .await?;
        let (last_modified_version, server_id, total_results) =
            extract_meta_headers(resp.headers());
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(ZotError::Upstream {
                status,
                message: format!("GET /fulltext?since failed: {body}"),
            });
        }
        let data: HashMap<String, u64> = resp.json().await?;
        Ok(ZoteroResponse {
            data,
            last_modified_version,
            server_id,
            total_results,
        })
    }

    /// Fetch fulltext payload for a specific attachment key (`None` if unindexed / 404).
    pub async fn get_item_fulltext(
        &self,
        attachment_key: &str,
        cx: &Context,
    ) -> Result<Option<ZoteroFulltextPayload>> {
        let url = format!("{}/items/{}/fulltext", self.base_api_url()?, attachment_key);
        let headers = self.build_headers(None, None)?;
        let resp = self
            .send_with_backoff(
                || {
                    Ok(self
                        .http
                        .request(Method::GET, &url)?
                        .headers(headers.clone())
                        .build()?)
                },
                cx,
            )
            .await?;
        if resp.status().as_u16() == 404 {
            return Ok(None);
        }
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(ZotError::Upstream {
                status,
                message: format!("GET /items/{attachment_key}/fulltext failed: {body}"),
            });
        }
        let payload: ZoteroFulltextPayload = resp.json().await?;
        Ok(Some(payload))
    }

    /// Download raw binary attachment file (`GET /items/<attachmentKey>/file`).
    pub async fn download_attachment_file(
        &self,
        attachment_key: &str,
        cx: &Context,
    ) -> Result<Vec<u8>> {
        let url = format!("{}/items/{}/file", self.base_api_url()?, attachment_key);
        let headers = self.build_headers(None, None)?;
        let resp = self
            .send_with_backoff(
                || {
                    Ok(self
                        .http
                        .request(Method::GET, &url)?
                        .headers(headers.clone())
                        .build()?)
                },
                cx,
            )
            .await?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(ZotError::Upstream {
                status,
                message: format!("GET /items/{attachment_key}/file failed: {body}"),
            });
        }
        Ok(resp.bytes().await?.to_vec())
    }

    /// Fetch deleted collections/items since `since`.
    pub async fn get_deleted_since(
        &self,
        since: u64,
        cx: &Context,
    ) -> Result<ZoteroResponse<ZoteroDeleted>> {
        let mut url = Url::parse(&format!("{}/deleted", self.base_api_url()?))
            .map_err(|e| ZotError::InvalidInput(format!("invalid url: {e}")))?;
        url.query_pairs_mut()
            .append_pair("since", &since.to_string());
        let url_str = url.to_string();
        let headers = self.build_headers(None, None)?;
        let resp = self
            .send_with_backoff(
                || {
                    Ok(self
                        .http
                        .request(Method::GET, &url_str)?
                        .headers(headers.clone())
                        .build()?)
                },
                cx,
            )
            .await?;
        let (last_modified_version, server_id, total_results) =
            extract_meta_headers(resp.headers());
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(ZotError::Upstream {
                status,
                message: format!("GET /deleted failed: {body}"),
            });
        }
        let data: ZoteroDeleted = resp.json().await?;
        Ok(ZoteroResponse {
            data,
            last_modified_version,
            server_id,
            total_results,
        })
    }

    /// Write back extracted PDF fulltext to Zotero (`PUT /items/<attachmentKey>/fulltext`).
    pub async fn put_fulltext(
        &self,
        attachment_key: &str,
        content: &str,
        indexed_pages: u32,
        total_pages: u32,
        expected_version: Option<u64>,
        cx: &Context,
    ) -> Result<Option<u64>> {
        let _permit = self
            .write_semaphore
            .acquire()
            .await
            .map_err(|_| ZotError::Config("write semaphore closed".to_string()))?;
        let url = format!("{}/items/{}/fulltext", self.base_api_url()?, attachment_key);
        let token = Self::new_write_token();
        let headers = self.build_headers(Some(&token), expected_version)?;
        let payload = json!({
            "content": content,
            "indexedPages": indexed_pages,
            "totalPages": total_pages,
        });
        let resp = self
            .send_with_backoff(
                || {
                    Ok(self
                        .http
                        .request(Method::PUT, &url)?
                        .headers(headers.clone())
                        .json(&payload)
                        .build()?)
                },
                cx,
            )
            .await?;
        let (ver, _, _) = extract_meta_headers(resp.headers());
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(ZotError::Upstream {
                status,
                message: format!("PUT /items/{attachment_key}/fulltext failed: {body}"),
            });
        }
        Ok(ver)
    }

    /// Create or update Zotero items (`POST /items`) using `Zotero-Write-Token` and optional CAS.
    pub async fn post_items(
        &self,
        items: &[Value],
        expected_version: Option<u64>,
        cx: &Context,
    ) -> Result<ZoteroResponse<Value>> {
        let _permit = self
            .write_semaphore
            .acquire()
            .await
            .map_err(|_| ZotError::Config("write semaphore closed".to_string()))?;
        let url = format!("{}/items", self.base_api_url()?);
        let token = Self::new_write_token();
        let headers = self.build_headers(Some(&token), expected_version)?;
        let payload = Value::Array(items.to_vec());
        let resp = self
            .send_with_backoff(
                || {
                    Ok(self
                        .http
                        .request(Method::POST, &url)?
                        .headers(headers.clone())
                        .json(&payload)
                        .build()?)
                },
                cx,
            )
            .await?;
        let (last_modified_version, server_id, total_results) =
            extract_meta_headers(resp.headers());
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(ZotError::Upstream {
                status,
                message: format!("POST /items failed: {body}"),
            });
        }
        let data: Value = resp.json().await?;
        Ok(ZoteroResponse {
            data,
            last_modified_version,
            server_id,
            total_results,
        })
    }

    /// Patch a single Zotero item (`PATCH /items/<itemKey>`) with single-RTT `If-Unmodified-Since-Version`.
    pub async fn patch_item(
        &self,
        item_key: &str,
        patch: &Value,
        expected_version: u64,
        cx: &Context,
    ) -> Result<Option<u64>> {
        let _permit = self
            .write_semaphore
            .acquire()
            .await
            .map_err(|_| ZotError::Config("write semaphore closed".to_string()))?;
        let url = format!("{}/items/{}", self.base_api_url()?, item_key);
        let token = Self::new_write_token();
        let headers = self.build_headers(Some(&token), Some(expected_version))?;
        let resp = self
            .send_with_backoff(
                || {
                    Ok(self
                        .http
                        .request(Method::PATCH, &url)?
                        .headers(headers.clone())
                        .json(patch)
                        .build()?)
                },
                cx,
            )
            .await?;
        let (ver, _, _) = extract_meta_headers(resp.headers());
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(ZotError::Upstream {
                status,
                message: format!("PATCH /items/{item_key} failed: {body}"),
            });
        }
        Ok(ver)
    }

    /// Delete an item (`DELETE /items/<itemKey>`); blocked unless `ZOTMCP_ALLOW_DELETE=true`.
    pub async fn delete_item(
        &self,
        item_key: &str,
        expected_version: u64,
        cx: &Context,
    ) -> Result<Option<u64>> {
        if !self.profile.allow_delete {
            return Err(ZotError::DeleteForbidden);
        }
        let _permit = self
            .write_semaphore
            .acquire()
            .await
            .map_err(|_| ZotError::Config("write semaphore closed".to_string()))?;
        let url = format!("{}/items/{}", self.base_api_url()?, item_key);
        let headers = self.build_headers(None, Some(expected_version))?;
        let resp = self
            .send_with_backoff(
                || {
                    Ok(self
                        .http
                        .request(Method::DELETE, &url)?
                        .headers(headers.clone())
                        .build()?)
                },
                cx,
            )
            .await?;
        let (ver, _, _) = extract_meta_headers(resp.headers());
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(ZotError::Upstream {
                status,
                message: format!("DELETE /items/{item_key} failed: {body}"),
            });
        }
        Ok(ver)
    }

    /// Two-step Zotero `imported_file` upload (Cloud S3 authorization + register, or `<4 GB` Local binary upload).
    pub async fn upload_imported_file(
        &self,
        attachment_key: &str,
        filename: &str,
        bytes: &[u8],
        mtime_ms: u64,
        if_match_md5: Option<&str>,
        cx: &Context,
    ) -> Result<()> {
        let size = bytes.len() as u64;
        if size >= MAX_LOCAL_BINARY_BYTES {
            return Err(ZotError::InvalidInput(format!(
                "attachment '{filename}' exceeds 4 GiB limit ({size} bytes)"
            )));
        }

        let _permit = self
            .write_semaphore
            .acquire()
            .await
            .map_err(|_| ZotError::Config("write semaphore closed".to_string()))?;

        let md5_hex = hex::encode(Md5::digest(bytes));
        let url = format!("{}/items/{}/file", self.base_api_url()?, attachment_key);
        let mut headers = self.build_headers(None, None)?;
        if let Some(prev_md5) = if_match_md5 {
            let val = HeaderValue::from_str(prev_md5)
                .map_err(|e| ZotError::InvalidInput(format!("invalid If-Match: {e}")))?;
            headers.insert("If-Match", val);
        } else {
            headers.insert("If-None-Match", HeaderValue::from_static("*"));
        }

        if self.profile.mode == ZoteroMode::Local {
            let body_vec = bytes.to_vec();
            let resp = self
                .send_with_backoff(
                    || {
                        Ok(self
                            .http
                            .request(Method::POST, &url)?
                            .headers(headers.clone())
                            .header("Content-Type", "application/octet-stream")
                            .body(body_vec.clone())
                            .build()?)
                    },
                    cx,
                )
                .await?;
            if !resp.status().is_success() {
                let status = resp.status().as_u16();
                let body = resp.text().await.unwrap_or_default();
                return Err(ZotError::Upstream {
                    status,
                    message: format!("local file upload failed: {body}"),
                });
            }
            return Ok(());
        }

        // Step 1: Request upload authorization
        let auth_form = form_urlencoded_pairs(&[
            ("md5", md5_hex.as_str()),
            ("filename", filename),
            ("filesize", &size.to_string()),
            ("mtime", &mtime_ms.to_string()),
        ]);
        let auth_resp = self
            .send_with_backoff(
                || {
                    Ok(self
                        .http
                        .request(Method::POST, &url)?
                        .headers(headers.clone())
                        .header("Content-Type", "application/x-www-form-urlencoded")
                        .body(auth_form.clone())
                        .build()?)
                },
                cx,
            )
            .await?;
        if !auth_resp.status().is_success() {
            let status = auth_resp.status().as_u16();
            let body = auth_resp.text().await.unwrap_or_default();
            return Err(ZotError::Upstream {
                status,
                message: format!("upload authorization failed: {body}"),
            });
        }
        let parsed: FileUploadAuthResponse = auth_resp.json().await?;
        let (upload_url, prefix, suffix, content_type, upload_key) = match parsed {
            FileUploadAuthResponse::Exists { exists: 1 } => return Ok(()),
            FileUploadAuthResponse::Exists { .. } => {
                return Err(ZotError::Upstream {
                    status: 500,
                    message: "unexpected upload exists=0 response".to_string(),
                });
            }
            FileUploadAuthResponse::Authorized {
                url,
                prefix,
                suffix,
                content_type,
                upload_key,
            } => (url, prefix, suffix, content_type, upload_key),
        };

        // Step 2a: Upload payload wrapped with prefix/suffix directly to storage URL
        let mut payload = Vec::with_capacity(prefix.len() + bytes.len() + suffix.len());
        payload.extend_from_slice(prefix.as_bytes());
        payload.extend_from_slice(bytes);
        payload.extend_from_slice(suffix.as_bytes());

        let storage_req = self
            .http
            .request(Method::POST, &upload_url)?
            .header("Content-Type", content_type)
            .body(payload)
            .build()?;
        let storage_resp = self.http.execute(storage_req, cx).await?;
        if !storage_resp.status().is_success() {
            let status = storage_resp.status().as_u16();
            let body = storage_resp.text().await.unwrap_or_default();
            return Err(ZotError::Upstream {
                status,
                message: format!("storage upload failed: {body}"),
            });
        }

        // Step 2b: Register uploadKey back to Zotero
        let reg_form = form_urlencoded_pairs(&[("upload", &upload_key)]);
        let reg_resp = self
            .send_with_backoff(
                || {
                    Ok(self
                        .http
                        .request(Method::POST, &url)?
                        .headers(headers.clone())
                        .header("Content-Type", "application/x-www-form-urlencoded")
                        .body(reg_form.clone())
                        .build()?)
                },
                cx,
            )
            .await?;
        if !reg_resp.status().is_success() {
            let status = reg_resp.status().as_u16();
            let body = reg_resp.text().await.unwrap_or_default();
            return Err(ZotError::Upstream {
                status,
                message: format!("upload registration failed: {body}"),
            });
        }
        Ok(())
    }

    async fn get_paginated_array(
        &self,
        base_url: &str,
        params: &[(&str, String)],
        cx: &Context,
    ) -> Result<ZoteroResponse<Vec<Value>>> {
        let mut all = Vec::new();
        let meta = self
            .stream_paginated_array(base_url, params, cx, |page, _| {
                all.extend(page);
                Ok(())
            })
            .await?;
        Ok(ZoteroResponse {
            data: all,
            last_modified_version: meta.last_modified_version,
            server_id: meta.server_id,
            total_results: meta.total_results,
        })
    }

    async fn stream_paginated_array<F>(
        &self,
        base_url: &str,
        params: &[(&str, String)],
        cx: &Context,
        mut on_page: F,
    ) -> Result<ZoteroPageMeta>
    where
        F: FnMut(Vec<Value>, &ZoteroPageMeta) -> Result<()>,
    {
        let headers = self.build_headers(None, None)?;
        let limit = 100u64;
        let mut start = 0u64;
        let mut last_ver = None;
        let mut server_id = None;
        let mut total_results = None;

        loop {
            let mut url = Url::parse(base_url)
                .map_err(|e| ZotError::InvalidInput(format!("invalid url '{base_url}': {e}")))?;
            {
                let mut qp = url.query_pairs_mut();
                for (k, v) in params {
                    qp.append_pair(k, v);
                }
                qp.append_pair("limit", &limit.to_string());
                qp.append_pair("start", &start.to_string());
            }
            let url_str = url.to_string();
            let resp = self
                .send_with_backoff(
                    || {
                        Ok(self
                            .http
                            .request(Method::GET, &url_str)?
                            .headers(headers.clone())
                            .build()?)
                    },
                    cx,
                )
                .await?;
            let (ver, sid, tot) = extract_meta_headers(resp.headers());
            last_ver = max_opt(last_ver, ver);
            if sid.is_some() {
                server_id = sid;
            }
            if tot.is_some() {
                total_results = tot;
            }
            if !resp.status().is_success() {
                let status = resp.status().as_u16();
                let body = resp.text().await.unwrap_or_default();
                return Err(ZotError::Upstream {
                    status,
                    message: format!("GET {base_url} failed: {body}"),
                });
            }
            let page: Vec<Value> = resp.json().await?;
            let count = page.len() as u64;
            let page_meta = ZoteroPageMeta {
                last_modified_version: last_ver,
                server_id: server_id.clone(),
                total_results,
            };
            on_page(page, &page_meta)?;
            if count < limit {
                break;
            }
            start += count;
            if let Some(tot) = total_results {
                if start >= tot {
                    break;
                }
            }
        }

        Ok(ZoteroPageMeta {
            last_modified_version: last_ver,
            server_id,
            total_results,
        })
    }
}

fn is_retryable_reqwest_error(err: &reqwest::Error) -> bool {
    err.is_timeout() || err.is_connect() || err.is_request() || err.is_body()
}

fn form_urlencoded_pairs(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", urlencoding::encode(k), urlencoding::encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn extract_meta_headers(headers: &HeaderMap) -> (Option<u64>, Option<String>, Option<u64>) {
    let ver = headers
        .get("Last-Modified-Version")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());
    let server_id = headers
        .get("Zotero-Server-ID")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let total = headers
        .get("Total-Results")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());
    (ver, server_id, total)
}

fn parse_retry_after(headers: &HeaderMap) -> Option<u64> {
    headers
        .get("Retry-After")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

fn max_opt(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LibraryType;
    use axum::body::Bytes;
    use axum::http::{HeaderMap as AxHeaders, StatusCode};
    use axum::routing::{get, patch, post};
    use axum::Router;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn test_profile(mode: ZoteroMode, url: String, allow_delete: bool) -> LibraryProfile {
        LibraryProfile {
            name: "test".to_string(),
            mode,
            library_type: LibraryType::Group,
            library_id: "123".to_string(),
            api_key: Some("k".to_string()),
            api_base: url.clone(),
            stream_url: "wss://127.0.0.1:0".to_string(),
            local_url: url,
            db_path: PathBuf::from("/tmp/t.db"),
            vectors_path: PathBuf::from("/tmp/t.sq8"),
            allow_delete,
            sync_writeback_fulltext: false,
        }
    }

    #[tokio::test]
    async fn delete_is_guarded_when_allow_delete_is_false() {
        let http = TracedHttpClient::new(None).unwrap();
        let client = ZoteroClient::new(
            test_profile(ZoteroMode::Cloud, "http://127.0.0.1:9".to_string(), false),
            http,
        );
        let err = client
            .delete_item("ABC", 1, &Context::new())
            .await
            .unwrap_err();
        assert!(matches!(err, ZotError::DeleteForbidden));
        assert_eq!(ZoteroClient::new_write_token().len(), 32);
    }

    #[tokio::test]
    async fn local_authorize_headers_cas_and_412_conflict() {
        let app = Router::new()
            .route(
                "/local/authorize",
                post(|headers: AxHeaders| async move {
                    assert_eq!(
                        headers
                            .get("zotero-allowed-request")
                            .and_then(|v| v.to_str().ok()),
                        Some("1")
                    );
                    (
                        StatusCode::OK,
                        [("Zotero-Server-ID", "srv-1")],
                        axum::Json(json!({"ok": true})),
                    )
                }),
            )
            .route(
                "/groups/123/items/K1",
                patch(|headers: AxHeaders| async move {
                    assert_eq!(
                        headers
                            .get("if-unmodified-since-version")
                            .and_then(|v| v.to_str().ok()),
                        Some("5")
                    );
                    let tok = headers
                        .get("zotero-write-token")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    assert_eq!(tok.len(), 32);
                    (StatusCode::PRECONDITION_FAILED, "conflict")
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let http = TracedHttpClient::new(None).unwrap();
        let client = ZoteroClient::new(
            test_profile(ZoteroMode::Local, format!("http://{addr}"), false),
            http,
        );
        let cx = Context::new();
        let auth = client.authorize_local("zotmcp", &cx).await.unwrap();
        assert_eq!(auth["ok"], json!(true));

        let err = client
            .patch_item("K1", &json!({"title": "New"}), 5, &cx)
            .await
            .unwrap_err();
        assert!(matches!(err, ZotError::VersionConflict(_)));
    }

    #[tokio::test]
    async fn two_step_upload_saved_searches_and_retry_after_work() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let base_srv = base.clone();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_handler = attempts.clone();

        let app = Router::new()
            .route(
                "/groups/123/searches/SRCH1/items",
                get(move || {
                    let att = attempts_handler.clone();
                    async move {
                        if att.fetch_add(1, Ordering::SeqCst) == 0 {
                            return (
                                StatusCode::TOO_MANY_REQUESTS,
                                [("Retry-After", "0"), ("Last-Modified-Version", "0")],
                                "rate limited".to_string(),
                            )
                                .into_response();
                        }
                        (
                            StatusCode::OK,
                            [
                                ("Last-Modified-Version", "7"),
                                ("Zotero-Server-ID", "cloud-1"),
                            ],
                            axum::Json(json!([{
                                "key": "IT1",
                                "version": 7,
                                "data": {"key": "IT1", "itemType": "journalArticle", "title": "Saved"}
                            }])),
                        )
                            .into_response()
                    }
                }),
            )
            .route(
                "/groups/123/items/ATT1/file",
                post(move |body: Bytes| {
                    let b_str = String::from_utf8_lossy(&body).to_string();
                    let srv = base_srv.clone();
                    async move {
                        if b_str.contains("upload=UP123") {
                            StatusCode::NO_CONTENT.into_response()
                        } else {
                            axum::Json(json!({
                                "url": format!("{srv}/s3"),
                                "prefix": "PRE",
                                "suffix": "SUF",
                                "contentType": "application/octet-stream",
                                "uploadKey": "UP123"
                            }))
                            .into_response()
                        }
                    }
                }),
            )
            .route(
                "/s3",
                post(|body: Bytes| async move {
                    assert_eq!(&body[..], b"PREhelloSUF");
                    StatusCode::CREATED
                }),
            );

        use axum::response::IntoResponse;
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let http = TracedHttpClient::new(None).unwrap();
        let client = ZoteroClient::new(test_profile(ZoteroMode::Cloud, base, false), http);
        let cx = Context::new();
        let saved = client.list_saved_search_items("SRCH1", &cx).await.unwrap();
        assert_eq!(saved.data.len(), 1);
        assert_eq!(saved.last_modified_version, Some(7));
        assert_eq!(saved.server_id.as_deref(), Some("cloud-1"));
        assert_eq!(attempts.load(Ordering::SeqCst), 2);

        client
            .upload_imported_file("ATT1", "doc.pdf", b"hello", 1000, None, &cx)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn send_with_backoff_retries_500_502_504_before_success() {
        use axum::response::IntoResponse;

        let calls_500 = Arc::new(AtomicUsize::new(0));
        let calls_502 = Arc::new(AtomicUsize::new(0));
        let calls_504 = Arc::new(AtomicUsize::new(0));

        let c500 = calls_500.clone();
        let c502 = calls_502.clone();
        let c504 = calls_504.clone();

        let app = Router::new()
            .route(
                "/groups/123/items/K500",
                get(move || {
                    let c = c500.clone();
                    async move {
                        if c.fetch_add(1, Ordering::SeqCst) == 0 {
                            (StatusCode::INTERNAL_SERVER_ERROR, "ise").into_response()
                        } else {
                            (
                                StatusCode::OK,
                                axum::Json(
                                    json!({"key": "K500", "version": 1, "data": {"key": "K500"}}),
                                ),
                            )
                                .into_response()
                        }
                    }
                }),
            )
            .route(
                "/groups/123/items/K502",
                get(move || {
                    let c = c502.clone();
                    async move {
                        if c.fetch_add(1, Ordering::SeqCst) == 0 {
                            (StatusCode::BAD_GATEWAY, "bad gw").into_response()
                        } else {
                            (
                                StatusCode::OK,
                                axum::Json(
                                    json!({"key": "K502", "version": 1, "data": {"key": "K502"}}),
                                ),
                            )
                                .into_response()
                        }
                    }
                }),
            )
            .route(
                "/groups/123/items/K504",
                get(move || {
                    let c = c504.clone();
                    async move {
                        if c.fetch_add(1, Ordering::SeqCst) == 0 {
                            (StatusCode::GATEWAY_TIMEOUT, "gw timeout").into_response()
                        } else {
                            (
                                StatusCode::OK,
                                axum::Json(
                                    json!({"key": "K504", "version": 1, "data": {"key": "K504"}}),
                                ),
                            )
                                .into_response()
                        }
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let http = TracedHttpClient::new(None).unwrap();
        let client = ZoteroClient::new(
            test_profile(ZoteroMode::Cloud, format!("http://{addr}"), false),
            http,
        );
        let cx = Context::new();

        let item_500 = client.get_item_with_bib("K500", None, &cx).await.unwrap();
        assert!(item_500.is_some());
        assert_eq!(calls_500.load(Ordering::SeqCst), 2);

        let item_502 = client.get_item_with_bib("K502", None, &cx).await.unwrap();
        assert!(item_502.is_some());
        assert_eq!(calls_502.load(Ordering::SeqCst), 2);

        let item_504 = client.get_item_with_bib("K504", None, &cx).await.unwrap();
        assert!(item_504.is_some());
        assert_eq!(calls_504.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn send_with_backoff_retries_five_consecutive_503_with_retry_after_zero() {
        use axum::response::IntoResponse;

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_srv = calls.clone();

        let app = Router::new().route(
            "/groups/123/items/K503",
            get(move || {
                let c = calls_srv.clone();
                async move {
                    let n = c.fetch_add(1, Ordering::SeqCst);
                    if n < 5 {
                        (
                            StatusCode::SERVICE_UNAVAILABLE,
                            [("Retry-After", "0")],
                            "unavailable",
                        )
                            .into_response()
                    } else {
                        (
                            StatusCode::OK,
                            axum::Json(
                                json!({"key": "K503", "version": 1, "data": {"key": "K503"}}),
                            ),
                        )
                            .into_response()
                    }
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let http = TracedHttpClient::new(None).unwrap();
        let client = ZoteroClient::new(
            test_profile(ZoteroMode::Cloud, format!("http://{addr}"), false),
            http,
        );
        let cx = Context::new();

        let item = client.get_item_with_bib("K503", None, &cx).await.unwrap();
        assert!(item.is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 6);
    }

    #[tokio::test]
    async fn send_with_backoff_retries_transient_tcp_reset() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_srv = attempts.clone();

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let n = attempts_srv.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    drop(stream);
                    continue;
                }
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 1024];
                    loop {
                        match stream.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(k) => {
                                buf.extend_from_slice(&tmp[..k]);
                                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                        }
                    }
                    let body = r#"{"key":"K1","version":1,"data":{"key":"K1"}}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let http = TracedHttpClient::new(None).unwrap();
        let client = ZoteroClient::new(
            test_profile(ZoteroMode::Cloud, format!("http://{addr}"), false),
            http,
        );
        let cx = Context::new();

        let res = client.get_item_with_bib("K1", None, &cx).await;
        assert!(
            res.is_ok(),
            "expected retry after transient TCP reset, got: {res:?}"
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }
}
