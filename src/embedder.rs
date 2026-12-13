//! Async Embedder and Reranker traits with Voyage, Gemini, OpenAI, and deterministic mock implementations.

use std::sync::Arc;

use async_trait::async_trait;
use opentelemetry::Context;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::{EmbedderConfig, EmbedderProvider, RerankerConfig, RerankerProvider};
use crate::error::{Result, ZotError};
use crate::telemetry::TracedHttpClient;

/// Scored candidate returned by a reranker.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RerankScore {
    pub index: usize,
    pub score: f32,
}

/// Async embedding provider abstraction.
#[async_trait]
pub trait Embedder: Send + Sync {
    fn model_name(&self) -> &str;
    fn dim(&self) -> usize;
    async fn embed_documents(&self, texts: &[String], cx: &Context) -> Result<Vec<Vec<f32>>>;
    async fn embed_query(&self, query: &str, cx: &Context) -> Result<Vec<f32>>;
}

/// Async cross-encoder reranker abstraction.
#[async_trait]
pub trait Reranker: Send + Sync {
    fn model_name(&self) -> &str;
    async fn rerank(
        &self,
        query: &str,
        documents: &[String],
        top_n: usize,
        cx: &Context,
    ) -> Result<Vec<RerankScore>>;
}

/// Build an optional `Embedder` from configuration; returns `None` when disabled or unkeyed.
pub fn build_embedder(
    cfg: &EmbedderConfig,
    http: TracedHttpClient,
) -> Result<Option<Arc<dyn Embedder>>> {
    match cfg.provider {
        EmbedderProvider::None => Ok(None),
        EmbedderProvider::Voyage => {
            let Some(key) = cfg.api_key.clone() else {
                return Ok(None);
            };
            Ok(Some(Arc::new(VoyageEmbedder::new(
                http,
                key,
                cfg.base_url.clone(),
                cfg.model.clone(),
                cfg.dim,
            ))))
        }
        EmbedderProvider::Gemini => {
            let Some(key) = cfg.api_key.clone() else {
                return Ok(None);
            };
            Ok(Some(Arc::new(GeminiEmbedder::new(
                http,
                key,
                cfg.base_url.clone(),
                cfg.model.clone(),
                cfg.dim,
            ))))
        }
        EmbedderProvider::OpenAi => {
            let Some(key) = cfg.api_key.clone() else {
                return Ok(None);
            };
            Ok(Some(Arc::new(OpenAiEmbedder::new(
                http,
                key,
                cfg.base_url.clone(),
                cfg.model.clone(),
                cfg.dim,
            ))))
        }
    }
}

/// Build an optional `Reranker` from configuration; returns `None` when disabled or unkeyed.
pub fn build_reranker(
    cfg: &RerankerConfig,
    http: TracedHttpClient,
) -> Result<Option<Arc<dyn Reranker>>> {
    match cfg.provider {
        RerankerProvider::None => Ok(None),
        RerankerProvider::Voyage => {
            let Some(key) = cfg.api_key.clone() else {
                return Ok(None);
            };
            Ok(Some(Arc::new(VoyageReranker::new(
                http,
                key,
                cfg.base_url.clone(),
                cfg.model.clone(),
            ))))
        }
    }
}

/// Voyage AI embedder supporting `voyage-context-4` (`/contextualizedembeddings`) and standard `/embeddings`.
#[derive(Debug, Clone)]
pub struct VoyageEmbedder {
    http: TracedHttpClient,
    api_key: String,
    base_url: String,
    model: String,
    dim: usize,
}

impl VoyageEmbedder {
    pub fn new(
        http: TracedHttpClient,
        api_key: impl Into<String>,
        base_url: impl Into<String>,
        model: impl Into<String>,
        dim: usize,
    ) -> Self {
        Self {
            http,
            api_key: api_key.into(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            model: model.into(),
            dim,
        }
    }

    async fn call_voyage(
        &self,
        texts: &[String],
        input_type: &str,
        cx: &Context,
    ) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let is_contextual = self.model.starts_with("voyage-context");
        let (url, payload) = if is_contextual {
            (
                format!("{}/contextualizedembeddings", self.base_url),
                json!({
                    "inputs": [texts],
                    "model": self.model,
                    "input_type": input_type,
                    "output_dimension": self.dim,
                }),
            )
        } else {
            (
                format!("{}/embeddings", self.base_url),
                json!({
                    "input": texts,
                    "model": self.model,
                    "input_type": input_type,
                    "output_dimension": self.dim,
                }),
            )
        };

        let req = self
            .http
            .request(reqwest::Method::POST, &url)?
            .bearer_auth(&self.api_key)
            .json(&payload)
            .build()?;
        let resp = self.http.execute(req, cx).await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ZotError::Model(format!(
                "Voyage embeddings error ({status}): {body}"
            )));
        }
        let val: Value = resp.json().await?;
        parse_voyage_embeddings(&val, texts.len())
    }
}

fn parse_voyage_embeddings(val: &Value, expected: usize) -> Result<Vec<Vec<f32>>> {
    let data = val
        .get("data")
        .and_then(|v| v.as_array())
        .ok_or_else(|| ZotError::Model("Voyage response missing 'data' array".to_string()))?;

    // Contextualized response: data[0].data[*].embedding
    if let Some(first) = data.first() {
        if let Some(inner) = first.get("data").and_then(|v| v.as_array()) {
            let mut indexed: Vec<(usize, Vec<f32>)> = Vec::with_capacity(inner.len());
            for (fallback_idx, item) in inner.iter().enumerate() {
                let idx = item
                    .get("index")
                    .and_then(|i| i.as_u64())
                    .map(|i| i as usize)
                    .unwrap_or(fallback_idx);
                let emb = extract_f32_array(item.get("embedding"))?;
                indexed.push((idx, emb));
            }
            indexed.sort_by_key(|(idx, _)| *idx);
            let out: Vec<Vec<f32>> = indexed.into_iter().map(|(_, e)| e).collect();
            if out.len() != expected {
                return Err(ZotError::Model(format!(
                    "Voyage contextual embedding count mismatch: expected {expected}, got {}",
                    out.len()
                )));
            }
            return Ok(out);
        }
    }

    // Standard /embeddings response: data[*].embedding
    let mut indexed: Vec<(usize, Vec<f32>)> = Vec::with_capacity(data.len());
    for (fallback_idx, item) in data.iter().enumerate() {
        let idx = item
            .get("index")
            .and_then(|i| i.as_u64())
            .map(|i| i as usize)
            .unwrap_or(fallback_idx);
        let emb = extract_f32_array(item.get("embedding"))?;
        indexed.push((idx, emb));
    }
    indexed.sort_by_key(|(idx, _)| *idx);
    let out: Vec<Vec<f32>> = indexed.into_iter().map(|(_, e)| e).collect();
    if out.len() != expected {
        return Err(ZotError::Model(format!(
            "Voyage embedding count mismatch: expected {expected}, got {}",
            out.len()
        )));
    }
    Ok(out)
}

#[async_trait]
impl Embedder for VoyageEmbedder {
    fn model_name(&self) -> &str {
        &self.model
    }

    fn dim(&self) -> usize {
        self.dim
    }

    async fn embed_documents(&self, texts: &[String], cx: &Context) -> Result<Vec<Vec<f32>>> {
        self.call_voyage(texts, "document", cx).await
    }

    async fn embed_query(&self, query: &str, cx: &Context) -> Result<Vec<f32>> {
        let mut res = self.call_voyage(&[query.to_string()], "query", cx).await?;
        res.pop()
            .ok_or_else(|| ZotError::Model("empty Voyage query embedding".to_string()))
    }
}

/// Voyage AI reranker (`rerank-3`, `rerank-3-lite`, etc.).
#[derive(Debug, Clone)]
pub struct VoyageReranker {
    http: TracedHttpClient,
    api_key: String,
    base_url: String,
    model: String,
}

impl VoyageReranker {
    pub fn new(
        http: TracedHttpClient,
        api_key: impl Into<String>,
        base_url: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            http,
            api_key: api_key.into(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            model: model.into(),
        }
    }
}

#[async_trait]
impl Reranker for VoyageReranker {
    fn model_name(&self) -> &str {
        &self.model
    }

    async fn rerank(
        &self,
        query: &str,
        documents: &[String],
        top_n: usize,
        cx: &Context,
    ) -> Result<Vec<RerankScore>> {
        if documents.is_empty() || top_n == 0 {
            return Ok(Vec::new());
        }
        let url = format!("{}/rerank", self.base_url);
        let payload = json!({
            "model": self.model,
            "query": query,
            "documents": documents,
            "top_n": top_n.min(documents.len()),
        });
        let req = self
            .http
            .request(reqwest::Method::POST, &url)?
            .bearer_auth(&self.api_key)
            .json(&payload)
            .build()?;
        let resp = self.http.execute(req, cx).await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ZotError::Model(format!(
                "Voyage rerank error ({status}): {body}"
            )));
        }
        let val: Value = resp.json().await?;
        let arr = val
            .get("data")
            .or_else(|| val.get("results"))
            .and_then(|v| v.as_array())
            .ok_or_else(|| ZotError::Model("Voyage rerank missing 'data' array".to_string()))?;

        let mut scores = Vec::with_capacity(arr.len());
        for item in arr {
            let idx =
                item.get("index").and_then(|v| v.as_u64()).ok_or_else(|| {
                    ZotError::Model("Voyage rerank item missing index".to_string())
                })? as usize;
            let score = item
                .get("relevance_score")
                .or_else(|| item.get("score"))
                .and_then(|v| v.as_f64())
                .ok_or_else(|| ZotError::Model("Voyage rerank item missing score".to_string()))?
                as f32;
            scores.push(RerankScore { index: idx, score });
        }
        scores.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Ok(scores)
    }
}

/// Google Gemini embedder (`gemini-embedding-2` with Matryoshka Representation Learning `outputDimensionality`).
#[derive(Debug, Clone)]
pub struct GeminiEmbedder {
    http: TracedHttpClient,
    api_key: String,
    base_url: String,
    model: String,
    dim: usize,
}

impl GeminiEmbedder {
    pub fn new(
        http: TracedHttpClient,
        api_key: impl Into<String>,
        base_url: impl Into<String>,
        model: impl Into<String>,
        dim: usize,
    ) -> Self {
        Self {
            http,
            api_key: api_key.into(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            model: model.into(),
            dim,
        }
    }
}

#[async_trait]
impl Embedder for GeminiEmbedder {
    fn model_name(&self) -> &str {
        &self.model
    }

    fn dim(&self) -> usize {
        self.dim
    }

    async fn embed_documents(&self, texts: &[String], cx: &Context) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let url = format!("{}/models/{}:batchEmbedContents", self.base_url, self.model);
        let model_ref = format!("models/{}", self.model);
        let requests: Vec<Value> = texts
            .iter()
            .map(|t| {
                json!({
                    "model": model_ref,
                    "content": { "parts": [{ "text": t }] },
                    "taskType": "RETRIEVAL_DOCUMENT",
                    "outputDimensionality": self.dim,
                })
            })
            .collect();
        let req = self
            .http
            .request(reqwest::Method::POST, &url)?
            .header("x-goog-api-key", &self.api_key)
            .json(&json!({ "requests": requests }))
            .build()?;
        let resp = self.http.execute(req, cx).await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ZotError::Model(format!(
                "Gemini batchEmbedContents error ({status}): {body}"
            )));
        }
        let val: Value = resp.json().await?;
        let arr = val
            .get("embeddings")
            .and_then(|v| v.as_array())
            .ok_or_else(|| ZotError::Model("Gemini response missing 'embeddings'".to_string()))?;
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            out.push(extract_f32_array(item.get("values"))?);
        }
        if out.len() != texts.len() {
            return Err(ZotError::Model(format!(
                "Gemini embedding count mismatch: expected {}, got {}",
                texts.len(),
                out.len()
            )));
        }
        Ok(out)
    }

    async fn embed_query(&self, query: &str, cx: &Context) -> Result<Vec<f32>> {
        let url = format!("{}/models/{}:embedContent", self.base_url, self.model);
        let payload = json!({
            "model": format!("models/{}", self.model),
            "content": { "parts": [{ "text": query }] },
            "taskType": "RETRIEVAL_QUERY",
            "outputDimensionality": self.dim,
        });
        let req = self
            .http
            .request(reqwest::Method::POST, &url)?
            .header("x-goog-api-key", &self.api_key)
            .json(&payload)
            .build()?;
        let resp = self.http.execute(req, cx).await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ZotError::Model(format!(
                "Gemini embedContent error ({status}): {body}"
            )));
        }
        let val: Value = resp.json().await?;
        extract_f32_array(val.get("embedding").and_then(|e| e.get("values")))
    }
}

/// OpenAI-compatible embeddings client (`/v1/embeddings`).
#[derive(Debug, Clone)]
pub struct OpenAiEmbedder {
    http: TracedHttpClient,
    api_key: String,
    base_url: String,
    model: String,
    dim: usize,
}

impl OpenAiEmbedder {
    pub fn new(
        http: TracedHttpClient,
        api_key: impl Into<String>,
        base_url: impl Into<String>,
        model: impl Into<String>,
        dim: usize,
    ) -> Self {
        Self {
            http,
            api_key: api_key.into(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            model: model.into(),
            dim,
        }
    }
}

#[async_trait]
impl Embedder for OpenAiEmbedder {
    fn model_name(&self) -> &str {
        &self.model
    }

    fn dim(&self) -> usize {
        self.dim
    }

    async fn embed_documents(&self, texts: &[String], cx: &Context) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let url = format!("{}/embeddings", self.base_url);
        let payload = json!({
            "model": self.model,
            "input": texts,
            "dimensions": self.dim,
        });
        let req = self
            .http
            .request(reqwest::Method::POST, &url)?
            .bearer_auth(&self.api_key)
            .json(&payload)
            .build()?;
        let resp = self.http.execute(req, cx).await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ZotError::Model(format!(
                "OpenAI embeddings error ({status}): {body}"
            )));
        }
        let val: Value = resp.json().await?;
        parse_voyage_embeddings(&val, texts.len())
    }

    async fn embed_query(&self, query: &str, cx: &Context) -> Result<Vec<f32>> {
        let mut res = self.embed_documents(&[query.to_string()], cx).await?;
        res.pop()
            .ok_or_else(|| ZotError::Model("empty OpenAI query embedding".to_string()))
    }
}

/// Deterministic feature-hashing embedder for hermetic tests and offline similarity.
#[derive(Debug, Clone)]
pub struct MockEmbedder {
    dim: usize,
    model: String,
    fail_queries: bool,
}

impl MockEmbedder {
    pub fn new(dim: usize) -> Self {
        Self {
            dim: dim.max(8),
            model: "mock-embedder-v1".to_string(),
            fail_queries: false,
        }
    }

    pub fn failing(dim: usize) -> Self {
        Self {
            dim: dim.max(8),
            model: "mock-embedder-failing".to_string(),
            fail_queries: true,
        }
    }

    fn encode(&self, text: &str) -> Vec<f32> {
        let mut vec = vec![0.0_f32; self.dim];
        for tok in text
            .split(|c: char| !c.is_alphanumeric())
            .filter(|s| !s.is_empty())
        {
            let lower = tok.to_ascii_lowercase();
            let mut h: u64 = 14695981039346656037;
            for b in lower.as_bytes() {
                h ^= u64::from(*b);
                h = h.wrapping_mul(1099511628211);
            }
            let idx = (h as usize) % self.dim;
            let sign = if (h >> 63) == 0 { 1.0 } else { -1.0 };
            vec[idx] += sign;
        }
        let norm: f32 = vec.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 {
            for v in &mut vec {
                *v /= norm;
            }
        } else {
            vec[0] = 1.0;
        }
        vec
    }
}

#[async_trait]
impl Embedder for MockEmbedder {
    fn model_name(&self) -> &str {
        &self.model
    }

    fn dim(&self) -> usize {
        self.dim
    }

    async fn embed_documents(&self, texts: &[String], _cx: &Context) -> Result<Vec<Vec<f32>>> {
        if self.fail_queries {
            return Err(ZotError::Model("mock embedder failure".to_string()));
        }
        Ok(texts.iter().map(|t| self.encode(t)).collect())
    }

    async fn embed_query(&self, query: &str, _cx: &Context) -> Result<Vec<f32>> {
        if self.fail_queries {
            return Err(ZotError::Model("mock embedder failure".to_string()));
        }
        Ok(self.encode(query))
    }
}

/// Deterministic mock reranker (or failing reranker for testing graceful `reranker_degraded`).
#[derive(Debug, Clone)]
pub struct MockReranker {
    fail: bool,
}

impl MockReranker {
    pub fn ok() -> Self {
        Self { fail: false }
    }

    pub fn failing() -> Self {
        Self { fail: true }
    }
}

#[async_trait]
impl Reranker for MockReranker {
    fn model_name(&self) -> &str {
        "mock-rerank-v1"
    }

    async fn rerank(
        &self,
        query: &str,
        documents: &[String],
        top_n: usize,
        _cx: &Context,
    ) -> Result<Vec<RerankScore>> {
        if self.fail {
            return Err(ZotError::Model("mock reranker outage".to_string()));
        }
        let q_terms: Vec<String> = query
            .split_whitespace()
            .map(str::to_ascii_lowercase)
            .collect();
        let mut scores: Vec<RerankScore> = documents
            .iter()
            .enumerate()
            .map(|(index, doc)| {
                let low = doc.to_ascii_lowercase();
                let overlap = q_terms.iter().filter(|t| low.contains(t.as_str())).count() as f32;
                RerankScore {
                    index,
                    score: overlap / (q_terms.len().max(1) as f32),
                }
            })
            .collect();
        scores.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        scores.truncate(top_n);
        Ok(scores)
    }
}

fn extract_f32_array(val: Option<&Value>) -> Result<Vec<f32>> {
    let arr = val
        .and_then(|v| v.as_array())
        .ok_or_else(|| ZotError::Model("missing embedding float array".to_string()))?;
    let mut out = Vec::with_capacity(arr.len());
    for num in arr {
        let f = num
            .as_f64()
            .ok_or_else(|| ZotError::Model("non-numeric value inside embedding".to_string()))?;
        out.push(f as f32);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::post, Router};

    #[tokio::test]
    async fn voyage_contextual_and_rerank_and_gemini_mrl_work_against_mock_http() {
        let app = Router::new()
            .route(
                "/contextualizedembeddings",
                post(|| async {
                    axum::Json(json!({"data":[{"data":[{"index":0,"embedding":[0.1,0.2,0.3,0.4]}]}]}))
                }),
            )
            .route(
                "/rerank",
                post(|| async {
                    axum::Json(json!({"data":[{"index":1,"relevance_score":0.95},{"index":0,"relevance_score":0.25}]}))
                }),
            )
            .route(
                "/models/gemini-embedding-2:embedContent",
                post(|| async {
                    axum::Json(json!({"embedding":{"values":[0.5,0.6,0.7,0.8]}}))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let http = TracedHttpClient::new(None).unwrap();
        let base = format!("http://{addr}");
        let cx = Context::new();

        let voyage = VoyageEmbedder::new(http.clone(), "vk", &base, "voyage-context-4", 4);
        let q = voyage.embed_query("test", &cx).await.unwrap();
        assert_eq!(q, vec![0.1, 0.2, 0.3, 0.4]);

        let reranker = VoyageReranker::new(http.clone(), "vk", &base, "rerank-3");
        let rr = reranker
            .rerank("q", &["doc0".into(), "doc1".into()], 2, &cx)
            .await
            .unwrap();
        assert_eq!(rr[0].index, 1);

        let gemini = GeminiEmbedder::new(http, "gk", &base, "gemini-embedding-2", 4);
        let gq = gemini.embed_query("test", &cx).await.unwrap();
        assert_eq!(gq, vec![0.5, 0.6, 0.7, 0.8]);
    }
}
