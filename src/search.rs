//! 3-arm hybrid retrieval engine: Arm A SQL predicates, Arm B FTS5 BM25, Arm C SQ8 vectors,
//! RRF (k=60) & TM2C2 fusion, and graceful Reranker pass.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use opentelemetry::Context;
use serde::{Deserialize, Serialize};

use crate::db::{ChunkRecord, Database, ItemRecord, ItemSqlFilter};
use crate::embedder::{Embedder, Reranker};
use crate::error::Result;
use crate::vectors::VectorStore;

/// Score fusion strategy across FTS5 (Arm B) and SQ8 vector similarity (Arm C).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum FusionMode {
    Rrf { k: f32 },
    Tm2c2 { alpha: f32 },
}

impl Default for FusionMode {
    fn default() -> Self {
        Self::Rrf { k: 60.0 }
    }
}

/// Request parameters for `search_library`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SearchRequest {
    pub query: Option<String>,
    pub library_id: Option<String>,
    pub doi: Option<String>,
    pub citation_key: Option<String>,
    pub citation_keys: Option<Vec<String>>,
    pub collection_key: Option<String>,
    pub recursive_collections: Option<bool>,
    pub tags: Option<Vec<String>>,
    pub item_type: Option<String>,
    pub year_from: Option<i32>,
    pub year_to: Option<i32>,
    /// Diacritic-folded author filter (never overwrites `query`).
    pub author: Option<String>,
    /// Diacritic-folded title filter (never overwrites `query`).
    pub title: Option<String>,
    /// Optional seed item key for Arm C centroid vector similarity.
    pub similar_to_key: Option<String>,
    /// Retrieval mode: `"hybrid"` (default), `"semantic"`, `"lexical"`, `"metadata"`, `"rrf"`, or `"tm2c2"`.
    pub mode: Option<String>,
    #[serde(default)]
    pub fusion: FusionMode,
    pub include_snippets: Option<bool>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub rerank: Option<bool>,
}

/// Single retrieved library hit with provenance and deep-link metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub item_key: String,
    pub citation_key: String,
    pub doi: Option<String>,
    pub title: String,
    pub creators: String,
    pub year: Option<i32>,
    pub item_type: String,
    pub score: f64,
    pub matched_arms: Vec<String>,
    pub snippet: Option<String>,
    pub page_num: Option<u32>,
    pub section: Option<String>,
    pub deep_link: Option<String>,
    pub bib_csl: Option<String>,
}

/// Full hybrid search output including degradation telemetry flags.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResponse {
    pub hits: Vec<SearchHit>,
    pub total_matched: usize,
    pub reranker_degraded: bool,
    pub embedder_degraded: bool,
    pub fusion: FusionMode,
}

/// Execute 3-arm hybrid retrieval (`Arm A SQL`, `Arm B FTS5`, `Arm C SQ8`) + fusion + optional reranker.
pub async fn search_library(
    db: &Database,
    vectors: &Arc<RwLock<VectorStore>>,
    embedder: Option<&Arc<dyn Embedder>>,
    reranker: Option<&Arc<dyn Reranker>>,
    req: &SearchRequest,
    cx: &Context,
) -> Result<SearchResponse> {
    let limit = req.limit.unwrap_or(15).clamp(1, 100);
    let offset = req.offset.unwrap_or(0);
    let overfetch = ((limit + offset) * 4).max(20);
    let mode_norm = req
        .mode
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "hybrid".to_string());
    let fusion = match mode_norm.as_str() {
        "tm2c2" => FusionMode::Tm2c2 { alpha: 0.5 },
        "rrf" => FusionMode::Rrf { k: 60.0 },
        _ => req.fusion,
    };
    let run_fts = !matches!(mode_norm.as_str(), "semantic" | "vector" | "metadata");
    let run_vec = !matches!(mode_norm.as_str(), "lexical" | "fts" | "fts5" | "metadata");
    let include_snippets = req.include_snippets.unwrap_or(true);

    let query_text = req
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    // Arm A: SQL predicate filtering (author and title filters stay strictly inside Arm A,
    // never overwriting or clobbering `req.query`).
    let metadata_fallback_title = if mode_norm == "metadata"
        && req.title.is_none()
        && req.author.is_none()
        && req.doi.is_none()
        && req.citation_key.is_none()
    {
        query_text.clone()
    } else {
        req.title.clone()
    };

    let sql_filter = ItemSqlFilter {
        library_id: req.library_id.clone(),
        doi: req.doi.clone(),
        citation_key: req.citation_key.clone(),
        citation_keys: req.citation_keys.clone(),
        collection_key: req.collection_key.clone(),
        recursive_collections: req.recursive_collections,
        tags: req.tags.clone(),
        item_type: req.item_type.clone(),
        year_from: req.year_from,
        year_to: req.year_to,
        author: req.author.clone(),
        title: metadata_fallback_title,
        exclude_attachments_and_notes: true,
    };

    let has_sql_filters = !sql_filter.is_empty();
    let allowed_items: Option<HashSet<String>> = if has_sql_filters || req.library_id.is_some() {
        let matched = db.filter_items_sql(&sql_filter, 10_000)?;
        if matched.is_empty() {
            return Ok(SearchResponse {
                hits: Vec::new(),
                total_matched: 0,
                reranker_degraded: false,
                embedder_degraded: false,
                fusion,
            });
        }
        Some(matched.into_iter().collect())
    } else {
        None
    };

    // Filter-only path when neither text query nor `similar_to_key` is present (or mode == "metadata").
    if mode_norm == "metadata" || (query_text.is_none() && req.similar_to_key.is_none()) {
        let all_keys = db.filter_items_sql(&sql_filter, (limit + offset).max(10_000))?;
        let total = all_keys.len();
        let page_keys: Vec<String> = all_keys.into_iter().skip(offset).take(limit).collect();
        let items = db.get_items_by_keys(&page_keys)?;
        let hits: Vec<SearchHit> = items
            .into_iter()
            .map(|item| {
                let mut h = hit_from_item(item, 1.0, vec!["sql".to_string()], None);
                if !include_snippets {
                    h.snippet = None;
                }
                h
            })
            .collect();
        return Ok(SearchResponse {
            hits,
            total_matched: total,
            reranker_degraded: false,
            embedder_degraded: false,
            fusion,
        });
    }

    // Arm B: FTS5 weighted bm25() with 4x over-fetch
    let fts_hits = if run_fts {
        if let Some(q) = &query_text {
            db.search_fts(q, overfetch, allowed_items.as_ref())?
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    // Arm C: SQ8 vector similarity (via `similar_to_key` centroid or `embed_query`) with 4x over-fetch
    let mut embedder_degraded = false;
    let query_vec: Option<Vec<f32>> = if !run_vec {
        None
    } else if let Some(seed_key) = req
        .similar_to_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        centroid_for_item(db, vectors, seed_key)?
    } else if let Some(q) = &query_text {
        let has_vectors = {
            let guard = vectors.read().map_err(|_| {
                crate::error::ZotError::VectorStore("vector store rwlock poisoned".to_string())
            })?;
            !guard.is_empty()
        };
        if has_vectors {
            if let Some(emb) = embedder {
                match emb.embed_query(q, cx).await {
                    Ok(v) => Some(v),
                    Err(err) => {
                        tracing::warn!(error = %err, "embed_query failed; degrading to FTS5/SQL");
                        embedder_degraded = true;
                        None
                    }
                }
            } else {
                embedder_degraded = true;
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    let mut vec_item_scores: Vec<(String, f32)> = Vec::new();
    let mut best_chunk_by_item: HashMap<String, ChunkRecord> = HashMap::new();

    if let Some(qv) = query_vec {
        let allowed_chunk_ids = if let Some(items) = &allowed_items {
            Some(db.get_chunk_ids_for_items(items)?)
        } else {
            None
        };

        let raw_chunk_hits = {
            let guard = vectors.read().map_err(|_| {
                crate::error::ZotError::VectorStore("vector store rwlock poisoned".to_string())
            })?;
            if qv.len() != guard.dim() {
                tracing::warn!(
                    query_dim = qv.len(),
                    store_dim = guard.dim(),
                    "query embedding dim mismatch; skipping vector arm"
                );
                embedder_degraded = true;
                Vec::new()
            } else {
                guard.search(&qv, overfetch * 4, allowed_chunk_ids.as_ref())?
            }
        };

        if !raw_chunk_hits.is_empty() {
            let cids: Vec<i64> = raw_chunk_hits.iter().map(|(id, _)| *id).collect();
            let chunks = db.get_chunks_by_ids(&cids)?;
            let chunk_map: HashMap<i64, ChunkRecord> =
                chunks.into_iter().map(|c| (c.id, c)).collect();

            let mut best_score_by_item: HashMap<String, f32> = HashMap::new();
            for (cid, sim) in raw_chunk_hits {
                let Some(chunk) = chunk_map.get(&cid) else {
                    continue;
                };
                if req.similar_to_key.as_deref() == Some(chunk.item_key.as_str()) {
                    continue;
                }
                let replace = best_score_by_item
                    .get(&chunk.item_key)
                    .is_none_or(|&prev| sim > prev);
                if replace {
                    best_score_by_item.insert(chunk.item_key.clone(), sim);
                    best_chunk_by_item.insert(chunk.item_key.clone(), chunk.clone());
                }
            }
            vec_item_scores = best_score_by_item.into_iter().collect();
            vec_item_scores.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.0.cmp(&b.0))
            });
            vec_item_scores.truncate(overfetch);
        }
    }

    // Fuse Arm B + Arm C candidates
    let mut fused = fuse_candidates(&fts_hits, &vec_item_scores, fusion);
    if fused.is_empty() {
        return Ok(SearchResponse {
            hits: Vec::new(),
            total_matched: 0,
            reranker_degraded: false,
            embedder_degraded,
            fusion,
        });
    }

    let candidate_keys: Vec<String> = fused
        .iter()
        .take(overfetch)
        .map(|c| c.item_key.clone())
        .collect();
    let items = db.get_items_by_keys(&candidate_keys)?;
    let item_map: HashMap<String, ItemRecord> = items
        .into_iter()
        .map(|it| (it.item_key.clone(), it))
        .collect();

    let mut hits: Vec<SearchHit> = Vec::new();
    for cand in fused.drain(..).take(overfetch) {
        let Some(item) = item_map.get(&cand.item_key) else {
            continue;
        };
        if matches!(
            item.item_type.as_str(),
            "attachment" | "note" | "annotation"
        ) {
            continue;
        }
        let mut arms = cand.arms;
        if has_sql_filters {
            arms.push("sql".to_string());
        }
        let chunk = best_chunk_by_item.get(&cand.item_key);
        let mut hit = hit_from_item(item.clone(), cand.score, arms, chunk);
        if !include_snippets {
            hit.snippet = None;
        }
        hits.push(hit);
    }

    // Optional Reranker pass with graceful fallback
    let mut reranker_degraded = false;
    if req.rerank.unwrap_or(true) && !hits.is_empty() {
        if let (Some(rr), Some(q)) = (reranker, &query_text) {
            let docs: Vec<String> = hits
                .iter()
                .map(|h| {
                    let snip = h.snippet.as_deref().unwrap_or("");
                    format!("{} | {} | {}", h.title, h.creators, snip)
                })
                .collect();
            match rr.rerank(q, &docs, limit + offset, cx).await {
                Ok(reranked) if !reranked.is_empty() => {
                    let mut reordered = Vec::with_capacity(reranked.len());
                    let mut seen = HashSet::new();
                    for rs in reranked {
                        if rs.index < hits.len() && seen.insert(rs.index) {
                            let mut h = hits[rs.index].clone();
                            h.score = f64::from(rs.score);
                            h.matched_arms.push("rerank".to_string());
                            reordered.push(h);
                        }
                    }
                    for (idx, h) in hits.iter().enumerate() {
                        if reordered.len() >= limit + offset {
                            break;
                        }
                        if seen.insert(idx) {
                            reordered.push(h.clone());
                        }
                    }
                    hits = reordered;
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(error = %err, "reranker failed; returning fused ranking");
                    reranker_degraded = true;
                }
            }
        }
    }

    let total_matched = hits.len();
    hits = hits.into_iter().skip(offset).take(limit).collect();

    Ok(SearchResponse {
        hits,
        total_matched,
        reranker_degraded,
        embedder_degraded,
        fusion,
    })
}

fn centroid_for_item(
    db: &Database,
    vectors: &Arc<RwLock<VectorStore>>,
    seed_key: &str,
) -> Result<Option<Vec<f32>>> {
    let chunks = db.get_chunks_for_item(seed_key)?;
    if chunks.is_empty() {
        return Ok(None);
    }
    let guard = vectors.read().map_err(|_| {
        crate::error::ZotError::VectorStore("vector store rwlock poisoned".to_string())
    })?;
    let dim = guard.dim();
    let mut sum = vec![0.0_f32; dim];
    let mut count = 0usize;
    for c in chunks {
        if let Some(v) = guard.get_vector(c.id) {
            if v.len() == dim {
                for (acc, x) in sum.iter_mut().zip(v.iter()) {
                    *acc += x;
                }
                count += 1;
            }
        }
    }
    if count == 0 {
        return Ok(None);
    }
    let norm: f32 = sum.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in &mut sum {
            *x /= norm;
        }
    }
    Ok(Some(sum))
}

struct FusedCandidate {
    item_key: String,
    score: f64,
    arms: Vec<String>,
}

fn fuse_candidates(
    fts_hits: &[crate::db::FtsHit],
    vec_hits: &[(String, f32)],
    fusion: FusionMode,
) -> Vec<FusedCandidate> {
    let mut fts_rank: HashMap<&str, usize> = HashMap::new();
    let mut fts_score: HashMap<&str, f64> = HashMap::new();
    for (idx, h) in fts_hits.iter().enumerate() {
        fts_rank.insert(h.item_key.as_str(), idx + 1);
        fts_score.insert(h.item_key.as_str(), h.score);
    }

    let mut vec_rank: HashMap<&str, usize> = HashMap::new();
    let mut vec_score: HashMap<&str, f64> = HashMap::new();
    for (idx, (key, sim)) in vec_hits.iter().enumerate() {
        vec_rank.insert(key.as_str(), idx + 1);
        vec_score.insert(key.as_str(), f64::from(*sim));
    }

    let mut union_keys: Vec<&str> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for h in fts_hits {
        if seen.insert(h.item_key.as_str()) {
            union_keys.push(h.item_key.as_str());
        }
    }
    for (k, _) in vec_hits {
        if seen.insert(k.as_str()) {
            union_keys.push(k.as_str());
        }
    }

    let (fts_min, fts_max) = min_max(fts_score.values().copied());
    let (vec_min, vec_max) = min_max(vec_score.values().copied());
    let has_fts = !fts_hits.is_empty();
    let has_vec = !vec_hits.is_empty();

    let mut out: Vec<FusedCandidate> = union_keys
        .into_iter()
        .map(|key| {
            let mut arms = Vec::new();
            if fts_rank.contains_key(key) {
                arms.push("fts5".to_string());
            }
            if vec_rank.contains_key(key) {
                arms.push("sq8".to_string());
            }
            let score = match fusion {
                FusionMode::Rrf { k } => {
                    let kf = f64::from(k.max(1.0));
                    let s_b = fts_rank
                        .get(key)
                        .map(|&r| 1.0 / (kf + r as f64))
                        .unwrap_or(0.0);
                    let s_c = vec_rank
                        .get(key)
                        .map(|&r| 1.0 / (kf + r as f64))
                        .unwrap_or(0.0);
                    s_b + s_c
                }
                FusionMode::Tm2c2 { alpha } => {
                    let a = f64::from(alpha.clamp(0.0, 1.0));
                    let nb = fts_score
                        .get(key)
                        .map(|&s| min_max_norm(s, fts_min, fts_max))
                        .unwrap_or(0.0);
                    let nc = vec_score
                        .get(key)
                        .map(|&s| min_max_norm(s, vec_min, vec_max))
                        .unwrap_or(0.0);
                    match (has_fts, has_vec) {
                        (true, true) => a * nc + (1.0 - a) * nb,
                        (true, false) => nb,
                        (false, true) => nc,
                        (false, false) => 0.0,
                    }
                }
            };
            FusedCandidate {
                item_key: key.to_string(),
                score,
                arms,
            }
        })
        .collect();

    out.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.item_key.cmp(&b.item_key))
    });
    out
}

fn min_max(iter: impl Iterator<Item = f64>) -> (f64, f64) {
    let mut min_v = f64::INFINITY;
    let mut max_v = f64::NEG_INFINITY;
    for v in iter {
        if v < min_v {
            min_v = v;
        }
        if v > max_v {
            max_v = v;
        }
    }
    (min_v, max_v)
}

fn min_max_norm(v: f64, min_v: f64, max_v: f64) -> f64 {
    if !min_v.is_finite() || !max_v.is_finite() {
        return 0.0;
    }
    let span = max_v - min_v;
    if span <= 1e-12 {
        1.0
    } else {
        ((v - min_v) / span).clamp(0.0, 1.0)
    }
}

fn hit_from_item(
    item: ItemRecord,
    score: f64,
    matched_arms: Vec<String>,
    chunk: Option<&ChunkRecord>,
) -> SearchHit {
    let (snippet, page_num, section, deep_link) = if let Some(c) = chunk {
        (
            Some(format!("{}\n{}", c.header, truncate_chars(&c.content, 400))),
            c.page_num,
            c.section.clone(),
            c.deep_link.clone(),
        )
    } else {
        let abs = if item.abstract_text.trim().is_empty() {
            None
        } else {
            Some(truncate_chars(&item.abstract_text, 400))
        };
        (abs, None, None, None)
    };
    SearchHit {
        item_key: item.item_key,
        citation_key: item.citation_key,
        doi: item.doi,
        title: item.title,
        creators: item.creators,
        year: item.year,
        item_type: item.item_type,
        score,
        matched_arms,
        snippet,
        page_num,
        section,
        deep_link,
        bib_csl: item.bib_csl,
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars).collect();
    out.push_str("...");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::NewChunk;
    use crate::embedder::{MockEmbedder, MockReranker};

    #[tokio::test]
    async fn three_arm_hybrid_search_author_never_clobbers_query_and_reranker_degrades_gracefully()
    {
        let db = Database::open_in_memory().unwrap();
        let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder::new(32));
        let vectors = Arc::new(RwLock::new(VectorStore::in_memory(32).unwrap()));
        let cx = Context::new();

        let item1 = ItemRecord {
            item_key: "K1".to_string(),
            library_id: "1".to_string(),
            parent_item_key: None,
            item_type: "journalArticle".to_string(),
            title: "Constitutional Principles for Platforms".to_string(),
            creators: "López, María".to_string(),
            year: Some(2023),
            date_raw: Some("2023".to_string()),
            doi: Some("10.1000/k1".to_string()),
            citation_key: "lopez2023".to_string(),
            abstract_text: "Algorithmic moderation transparency and appeals".to_string(),
            url: None,
            extra: None,
            bib_csl: None,
            status: "complete".to_string(),
            indexed_pages: 1,
            total_pages: 1,
            indexed_chars: 120,
            version: 1,
            raw_json: "{}".to_string(),
            tags: vec!["governance".to_string()],
            collections: Vec::new(),
        };
        let item2 = ItemRecord {
            item_key: "K2".to_string(),
            library_id: "1".to_string(),
            parent_item_key: None,
            item_type: "journalArticle".to_string(),
            title: "Other Work by Same Author".to_string(),
            creators: "López, María".to_string(),
            year: Some(2022),
            date_raw: Some("2022".to_string()),
            doi: None,
            citation_key: "lopez2022".to_string(),
            abstract_text: "Botanical taxonomy in alpine lakes".to_string(),
            url: None,
            extra: None,
            bib_csl: None,
            status: "complete".to_string(),
            indexed_pages: 1,
            total_pages: 1,
            indexed_chars: 80,
            version: 1,
            raw_json: "{}".to_string(),
            tags: Vec::new(),
            collections: Vec::new(),
        };
        db.upsert_item(&item1).unwrap();
        db.upsert_item(&item2).unwrap();

        let (_, c1) = db
            .replace_chunks(
                "K1",
                "ATT1",
                &[NewChunk {
                    item_key: "K1".to_string(),
                    attachment_key: "ATT1".to_string(),
                    chunk_index: 0,
                    page_num: Some(1),
                    section: Some("Intro".to_string()),
                    header: "[Constitutional Principles | López (2023) | Intro | p. 1]".to_string(),
                    content: "Algorithmic moderation transparency and procedural due process"
                        .to_string(),
                    deep_link: Some("zotero://open-pdf/library/items/ATT1?page=1".to_string()),
                    token_count: 10,
                }],
            )
            .unwrap();
        let (_, c2) = db
            .replace_chunks(
                "K2",
                "ATT2",
                &[NewChunk {
                    item_key: "K2".to_string(),
                    attachment_key: "ATT2".to_string(),
                    chunk_index: 0,
                    page_num: Some(1),
                    section: None,
                    header: "[Other Work | López (2022) | p. 1]".to_string(),
                    content: "Alpine moss ecology and glacial water".to_string(),
                    deep_link: Some("zotero://open-pdf/library/items/ATT2?page=1".to_string()),
                    token_count: 8,
                }],
            )
            .unwrap();

        let embs = embedder
            .embed_documents(&[c1[0].content.clone(), c2[0].content.clone()], &cx)
            .await
            .unwrap();
        vectors
            .write()
            .unwrap()
            .append_batch(&[(c1[0].id, embs[0].clone()), (c2[0].id, embs[1].clone())])
            .unwrap();

        let failing_reranker: Arc<dyn Reranker> = Arc::new(MockReranker::failing());
        let resp = search_library(
            &db,
            &vectors,
            Some(&embedder),
            Some(&failing_reranker),
            &SearchRequest {
                query: Some("algorithmic moderation transparency".to_string()),
                author: Some("Lopez".to_string()),
                fusion: FusionMode::Tm2c2 { alpha: 0.5 },
                ..Default::default()
            },
            &cx,
        )
        .await
        .unwrap();

        assert!(resp.reranker_degraded);
        assert!(!resp.embedder_degraded);
        assert_eq!(resp.hits[0].item_key, "K1");
        assert!(resp.hits[0].matched_arms.contains(&"sql".to_string()));
        assert!(resp.hits[0].matched_arms.contains(&"fts5".to_string()));
        assert!(resp.hits[0].matched_arms.contains(&"sq8".to_string()));

        // Similar-to-key centroid search
        let sim_resp = search_library(
            &db,
            &vectors,
            Some(&embedder),
            None,
            &SearchRequest {
                similar_to_key: Some("K1".to_string()),
                ..Default::default()
            },
            &cx,
        )
        .await
        .unwrap();
        assert_eq!(sim_resp.hits.len(), 1);
        assert_eq!(sim_resp.hits[0].item_key, "K2");
    }
}
