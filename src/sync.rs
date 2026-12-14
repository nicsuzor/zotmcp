//! Delta sync engine, WebSocket stream subscriber, Tier-1/Tier-2 PDF indexing, and async embedding worker.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use opentelemetry::Context;
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{interval, sleep};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

use crate::chunker::{chunk_pages, ChunkConfig, ChunkMetadata};
use crate::config::ZoteroMode;
use crate::db::{
    effective_citation_key, extract_normalized_doi, parse_year, sha256_hex, AnnotationRecord,
    ChunkRecord, CollectionRecord, Database, FulltextRecord, ItemRecord, NoteRecord,
};
use crate::embedder::Embedder;
use crate::error::{Result, ZotError};
use crate::pdf::{extract_pdf_with_ocr_fallback, OcrProvider, DEFAULT_MIN_AVG_CHARS_PER_PAGE};
use crate::vectors::VectorStore;
use crate::zotero::ZoteroClient;

const EMBED_QUEUE_CAPACITY: usize = 256;

/// Background job queued onto the bounded `mpsc` embedding worker.
#[derive(Debug)]
pub struct EmbedJob {
    pub item_key: String,
    pub chunks: Vec<ChunkRecord>,
    pub indexed_pages: u32,
    pub total_pages: u32,
    pub indexed_chars: u64,
    pub done: Option<oneshot::Sender<Result<usize>>>,
}

/// Summary of one `sync_once` execution.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncReport {
    pub since_version: u64,
    pub new_version: u64,
    pub server_id: Option<String>,
    pub collections_synced: usize,
    pub items_synced: usize,
    pub notes_synced: usize,
    pub annotations_synced: usize,
    pub fulltext_tier1: usize,
    pub fulltext_tier2_extracted: usize,
    pub fulltext_writebacks: usize,
    pub chunks_queued: usize,
    pub deletions_applied: usize,
    pub offline: bool,
}

/// Handle for the bounded `mpsc` async embedding worker.
#[derive(Clone, Debug)]
pub struct EmbeddingQueue {
    tx: mpsc::Sender<EmbedJob>,
    pending: Arc<AtomicUsize>,
}

impl EmbeddingQueue {
    pub async fn enqueue(&self, job: EmbedJob) -> Result<()> {
        self.pending.fetch_add(1, Ordering::SeqCst);
        if let Err(e) = self.tx.send(job).await {
            self.pending.fetch_sub(1, Ordering::SeqCst);
            return Err(ZotError::Model(format!(
                "embedding worker channel closed: {e}"
            )));
        }
        Ok(())
    }

    pub fn try_enqueue(&self, job: EmbedJob) -> Result<()> {
        self.pending.fetch_add(1, Ordering::SeqCst);
        if let Err(e) = self.tx.try_send(job) {
            self.pending.fetch_sub(1, Ordering::SeqCst);
            return Err(ZotError::Model(format!(
                "embedding queue full or closed: {e}"
            )));
        }
        Ok(())
    }

    pub fn pending_jobs(&self) -> usize {
        self.pending.load(Ordering::SeqCst)
    }
}

/// Spawn the bounded `mpsc` background worker that embeds chunks into `vectors.sq8`
/// and transitions items to `status = "complete"`.
pub fn spawn_embedding_worker(
    db: Database,
    vectors: Arc<RwLock<VectorStore>>,
    embedder: Option<Arc<dyn Embedder>>,
) -> (EmbeddingQueue, tokio::task::JoinHandle<()>) {
    let (tx, mut rx) = mpsc::channel::<EmbedJob>(EMBED_QUEUE_CAPACITY);
    let pending = Arc::new(AtomicUsize::new(0));
    let pending_worker = pending.clone();
    let handle = tokio::spawn(async move {
        let cx = Context::new();
        while let Some(job) = rx.recv().await {
            let res = process_embed_job(&db, &vectors, embedder.as_ref(), &job, &cx).await;
            if let Err(err) = &res {
                tracing::warn!(item_key = %job.item_key, error = %err, "embedding job failed");
            }
            pending_worker.fetch_sub(1, Ordering::SeqCst);
            if let Some(done_tx) = job.done {
                let _ = done_tx.send(res);
            }
        }
    });
    (EmbeddingQueue { tx, pending }, handle)
}

async fn process_embed_job(
    db: &Database,
    vectors: &Arc<RwLock<VectorStore>>,
    embedder: Option<&Arc<dyn Embedder>>,
    job: &EmbedJob,
    cx: &Context,
) -> Result<usize> {
    if job.chunks.is_empty() {
        db.update_item_status_and_counts(
            &job.item_key,
            "complete",
            job.indexed_pages,
            job.total_pages,
            job.indexed_chars,
        )?;
        return Ok(0);
    }

    let Some(emb) = embedder else {
        db.update_item_status_and_counts(
            &job.item_key,
            "complete",
            job.indexed_pages,
            job.total_pages,
            job.indexed_chars,
        )?;
        return Ok(0);
    };

    let texts: Vec<String> = job
        .chunks
        .iter()
        .map(|c| format!("{}\n{}", c.header, c.content))
        .collect();
    let vecs = emb.embed_documents(&texts, cx).await?;
    if vecs.len() != job.chunks.len() {
        return Err(ZotError::Model(format!(
            "embedder returned {} vectors for {} chunks",
            vecs.len(),
            job.chunks.len()
        )));
    }
    let pairs: Vec<(i64, Vec<f32>)> = job
        .chunks
        .iter()
        .zip(vecs)
        .map(|(c, v)| (c.id, v))
        .collect();
    let count = pairs.len();
    {
        let mut guard = vectors
            .write()
            .map_err(|_| ZotError::VectorStore("vector store rwlock poisoned".to_string()))?;
        guard.append_batch(&pairs)?;
    }
    db.update_item_status_and_counts(
        &job.item_key,
        "complete",
        job.indexed_pages,
        job.total_pages,
        job.indexed_chars,
    )?;
    Ok(count)
}

/// Coordinator for Zotero delta sync, WebSocket notifications, and Tier-1/Tier-2 fulltext indexing.
#[derive(Clone)]
pub struct SyncEngine {
    pub zotero: ZoteroClient,
    pub db: Database,
    pub vectors: Arc<RwLock<VectorStore>>,
    pub embed_queue: EmbeddingQueue,
    pub ocr: Option<Arc<dyn OcrProvider>>,
    pub stream_connected: Arc<AtomicBool>,
}

impl SyncEngine {
    pub fn new(
        zotero: ZoteroClient,
        db: Database,
        vectors: Arc<RwLock<VectorStore>>,
        embed_queue: EmbeddingQueue,
        ocr: Option<Arc<dyn OcrProvider>>,
    ) -> Self {
        Self {
            zotero,
            db,
            vectors,
            embed_queue,
            ocr,
            stream_connected: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn is_stream_connected(&self) -> bool {
        self.stream_connected.load(Ordering::SeqCst)
    }

    /// Execute one incremental delta sync (`?since=<ver>&include=data,bib`).
    pub async fn sync_once(&self, cx: &Context) -> Result<SyncReport> {
        let profile = self.zotero.profile();
        if profile.mode == ZoteroMode::Offline {
            return Ok(SyncReport {
                offline: true,
                ..Default::default()
            });
        }

        let library_id = profile.library_id.clone();
        let existing_state = self.db.get_sync_state(&library_id)?;
        let mut since_ver = existing_state.as_ref().map(|s| s.last_version).unwrap_or(0);
        let stored_server_id = existing_state.and_then(|s| s.server_id);

        // 1) Collections delta (and detect Zotero-Server-ID reset)
        let mut col_resp = self.zotero.get_collections_since(since_ver, cx).await?;
        let mut active_server_id = col_resp.server_id.clone().or(stored_server_id.clone());
        let mut server_id_reset = false;
        if let (Some(prev), Some(curr)) = (&stored_server_id, &col_resp.server_id) {
            if prev != curr && since_ver > 0 {
                tracing::warn!(
                    prev,
                    curr,
                    "Zotero-Server-ID changed; resetting cursor to 0"
                );
                since_ver = 0;
                server_id_reset = true;
                col_resp = self.zotero.get_collections_since(0, cx).await?;
                active_server_id = col_resp.server_id.clone();
            }
        }

        let mut max_ver = col_resp.last_modified_version.unwrap_or(since_ver);
        let mut report = SyncReport {
            since_version: since_ver,
            new_version: max_ver,
            server_id: active_server_id.clone(),
            ..Default::default()
        };

        for raw_col in &col_resp.data {
            if let Some(col) = parse_collection(raw_col, &library_id) {
                max_ver = max_ver.max(col.version);
                let already_current = !server_id_reset
                    && self
                        .db
                        .get_collection_version(&col.collection_key)?
                        .is_some_and(|v| v >= col.version);
                if !already_current {
                    self.db.upsert_collection(&col)?;
                    report.collections_synced += 1;
                }
            }
        }

        // 2) Stream items delta page-by-page (`?since=<ver>&include=data,bib`), persisting
        //    each page incrementally into SQLite before requesting the next page.
        let mut seen_keys: HashSet<String> = HashSet::new();
        let mut referenced_parents: HashSet<String> = HashSet::new();
        let mut pdf_attachments: HashMap<String, AttachmentInfo> = HashMap::new();
        let mut deferred_annotations: Vec<Value> = Vec::new();

        let items_meta = self
            .zotero
            .stream_items_since(since_ver, cx, |page, page_meta| {
                if let Some(v) = page_meta.last_modified_version {
                    max_ver = max_ver.max(v);
                }
                if page_meta.server_id.is_some() {
                    active_server_id = page_meta.server_id.clone();
                }
                let mut sweep = ItemSweepState {
                    library_id: &library_id,
                    server_id_reset,
                    max_ver: &mut max_ver,
                    seen_keys: &mut seen_keys,
                    referenced_parents: &mut referenced_parents,
                    pdf_attachments: &mut pdf_attachments,
                    deferred_annotations: &mut deferred_annotations,
                    report: &mut report,
                };
                self.process_item_batch(&page, &mut sweep)
            })
            .await?;
        if let Some(v) = items_meta.last_modified_version {
            max_ver = max_ver.max(v);
        }
        if items_meta.server_id.is_some() {
            active_server_id = items_meta.server_id.clone();
        }

        // Resolve any missing parents referenced across pages in 50-key batches.
        let mut fetched_missing = HashSet::new();
        loop {
            let mut missing_parents: Vec<String> = referenced_parents
                .iter()
                .filter(|parent| {
                    !seen_keys.contains(*parent)
                        && !fetched_missing.contains(*parent)
                        && self
                            .db
                            .get_item_version_and_status(parent)
                            .ok()
                            .flatten()
                            .is_none()
                })
                .cloned()
                .collect();
            if missing_parents.is_empty() {
                break;
            }
            missing_parents.sort();
            missing_parents.dedup();
            for p in &missing_parents {
                fetched_missing.insert(p.clone());
            }
            let batch_resp = self.zotero.get_items_batch(&missing_parents, cx).await?;
            if let Some(v) = batch_resp.last_modified_version {
                max_ver = max_ver.max(v);
            }
            if batch_resp.server_id.is_some() {
                active_server_id = batch_resp.server_id.clone();
            }
            if batch_resp.data.is_empty() {
                break;
            }
            let mut sweep = ItemSweepState {
                library_id: &library_id,
                server_id_reset,
                max_ver: &mut max_ver,
                seen_keys: &mut seen_keys,
                referenced_parents: &mut referenced_parents,
                pdf_attachments: &mut pdf_attachments,
                deferred_annotations: &mut deferred_annotations,
                report: &mut report,
            };
            self.process_item_batch(&batch_resp.data, &mut sweep)?;
        }

        // Persist any annotations whose attachment item arrived on a later page or batch.
        for raw in deferred_annotations {
            self.persist_annotation_raw(&raw, &library_id, server_id_reset, &mut report, false)?;
        }

        // 3) Fulltext delta (`/fulltext?since=<ver>`) + Tier-1/Tier-2 extraction + optional PUT writeback
        let ft_resp = self.zotero.get_fulltext_since(since_ver, cx).await?;
        if let Some(v) = ft_resp.last_modified_version {
            max_ver = max_ver.max(v);
        }
        for (att_key, ft_ver) in ft_resp.data {
            max_ver = max_ver.max(ft_ver);
            pdf_attachments
                .entry(att_key.clone())
                .and_modify(|existing| {
                    existing.version = existing.version.max(ft_ver);
                })
                .or_insert_with(|| {
                    let parent_item_key = self
                        .db
                        .get_item(&att_key)
                        .ok()
                        .flatten()
                        .and_then(|it| it.parent_item_key);
                    AttachmentInfo {
                        attachment_key: att_key,
                        parent_item_key,
                        version: ft_ver,
                    }
                });
        }

        for info in pdf_attachments.values() {
            self.sync_attachment_fulltext(info, &library_id, server_id_reset, &mut report, cx)
                .await?;
        }

        // 4) Deletions (`/deleted?since=<ver>`)
        let del_resp = self.zotero.get_deleted_since(since_ver, cx).await?;
        if let Some(v) = del_resp.last_modified_version {
            max_ver = max_ver.max(v);
        }
        if !del_resp.data.items.is_empty() || !del_resp.data.collections.is_empty() {
            let removed_chunks = self
                .db
                .apply_deletions(&del_resp.data.items, &del_resp.data.collections)?;
            report.deletions_applied = del_resp.data.items.len() + del_resp.data.collections.len();
            if !removed_chunks.is_empty() {
                let mut guard = self.vectors.write().map_err(|_| {
                    ZotError::VectorStore("vector store rwlock poisoned".to_string())
                })?;
                guard.remove_chunk_ids(&removed_chunks)?;
            }
        }

        report.new_version = max_ver;
        report.server_id = active_server_id.clone();
        self.db
            .upsert_sync_state(&library_id, active_server_id.as_deref(), max_ver)?;

        Ok(report)
    }

    fn process_item_batch(
        &self,
        raw_items: &[Value],
        sweep: &mut ItemSweepState<'_>,
    ) -> Result<()> {
        let mut batch_notes: Vec<NoteRecord> = Vec::new();
        let mut batch_annotations: Vec<Value> = Vec::new();

        for raw in raw_items {
            let data = raw.get("data").unwrap_or(raw);
            let key = raw
                .get("key")
                .or_else(|| data.get("key"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if key.is_empty() {
                continue;
            }
            sweep.seen_keys.insert(key.clone());
            if let Some(parent) = data
                .get("parentItem")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                sweep.referenced_parents.insert(parent.to_string());
            }

            let item_type = data
                .get("itemType")
                .and_then(Value::as_str)
                .unwrap_or("document");
            let version = raw
                .get("version")
                .or_else(|| data.get("version"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            *sweep.max_ver = (*sweep.max_ver).max(version);

            match item_type {
                "note" => {
                    if let Some(parent_key) = data
                        .get("parentItem")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        let body = strip_html_tags(
                            data.get("note").and_then(Value::as_str).unwrap_or_default(),
                        );
                        batch_notes.push(NoteRecord {
                            note_key: key,
                            parent_item_key: parent_key.to_string(),
                            library_id: sweep.library_id.to_string(),
                            content_hash: sha256_hex(&body),
                            body_text: body,
                            version,
                        });
                    }
                }
                "annotation" => {
                    batch_annotations.push(raw.clone());
                }
                _ => {
                    if item_type == "attachment" && is_pdf_attachment(data) {
                        let parent_item_key = data
                            .get("parentItem")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        sweep
                            .pdf_attachments
                            .entry(key.clone())
                            .and_modify(|existing| {
                                existing.version = existing.version.max(version);
                                if existing.parent_item_key.is_none() {
                                    existing.parent_item_key = parent_item_key.clone();
                                }
                            })
                            .or_insert_with(|| AttachmentInfo {
                                attachment_key: key.clone(),
                                parent_item_key,
                                version,
                            });
                    }

                    let already_current = !sweep.server_id_reset
                        && self
                            .db
                            .get_item_version_and_status(&key)?
                            .is_some_and(|(v, _)| v >= version);
                    if !already_current {
                        if let Some(rec) = parse_item_record(raw, sweep.library_id) {
                            self.db.upsert_item(&rec)?;
                            sweep.report.items_synced += 1;
                        }
                    }
                }
            }
        }

        for note in &batch_notes {
            let already_current = !sweep.server_id_reset
                && self
                    .db
                    .get_note_version(&note.note_key)?
                    .is_some_and(|v| v >= note.version);
            if !already_current && self.db.upsert_note(note)? {
                sweep.report.notes_synced += 1;
            }
        }

        for raw in batch_annotations {
            if !self.persist_annotation_raw(
                &raw,
                sweep.library_id,
                sweep.server_id_reset,
                sweep.report,
                true,
            )? {
                sweep.deferred_annotations.push(raw);
            }
        }

        Ok(())
    }

    fn persist_annotation_raw(
        &self,
        raw: &Value,
        library_id: &str,
        server_id_reset: bool,
        report: &mut SyncReport,
        defer_if_attachment_missing: bool,
    ) -> Result<bool> {
        let data = raw.get("data").unwrap_or(raw);
        let key = raw
            .get("key")
            .or_else(|| data.get("key"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if key.is_empty() {
            return Ok(true);
        }
        let version = raw
            .get("version")
            .or_else(|| data.get("version"))
            .and_then(Value::as_u64)
            .unwrap_or(0);

        let attachment_key = data
            .get("parentItem")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let resolved_parent = if let Some(ak) = attachment_key.as_deref() {
            match self.db.get_item(ak)? {
                Some(att) => att.parent_item_key.or_else(|| Some(ak.to_string())),
                None if defer_if_attachment_missing => return Ok(false),
                None => Some(ak.to_string()),
            }
        } else {
            None
        };

        let Some(parent_item_key) = resolved_parent.filter(|s| !s.is_empty()) else {
            return Ok(true);
        };

        let already_current = !server_id_reset
            && self
                .db
                .get_annotation_version(&key)?
                .is_some_and(|v| v >= version);
        if already_current {
            return Ok(true);
        }

        let ann = AnnotationRecord {
            annotation_key: key,
            parent_item_key,
            attachment_key,
            library_id: library_id.to_string(),
            annotation_type: data
                .get("annotationType")
                .and_then(Value::as_str)
                .unwrap_or("highlight")
                .to_string(),
            text: data
                .get("annotationText")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            comment: data
                .get("annotationComment")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            page_label: data
                .get("annotationPageLabel")
                .and_then(Value::as_str)
                .map(str::to_string),
            color: data
                .get("annotationColor")
                .and_then(Value::as_str)
                .map(str::to_string),
            version,
            raw_json: raw.to_string(),
        };
        self.db.upsert_annotation(&ann)?;
        report.annotations_synced += 1;
        Ok(true)
    }

    fn is_attachment_fulltext_up_to_date(
        &self,
        info: &AttachmentInfo,
        target_item_key: &str,
    ) -> Result<bool> {
        let Some(ft) = self.db.get_fulltext(&info.attachment_key)? else {
            return Ok(false);
        };
        if ft.version < info.version {
            return Ok(false);
        }
        let ft_complete = if ft.source == "zotero" {
            !ft.pages.is_empty() && (ft.total_pages == 0 || ft.indexed_pages >= ft.total_pages)
        } else {
            true
        };
        if !ft_complete {
            return Ok(false);
        }
        if ft.indexed_chars > 0
            && self
                .db
                .get_attachment_chunk_ids(target_item_key, &info.attachment_key)?
                .is_empty()
        {
            return Ok(false);
        }
        let target_complete = self
            .db
            .get_item_version_and_status(target_item_key)?
            .is_some_and(|(_, status)| status == "complete");
        Ok(target_complete)
    }

    async fn sync_attachment_fulltext(
        &self,
        info: &AttachmentInfo,
        library_id: &str,
        server_id_reset: bool,
        report: &mut SyncReport,
        cx: &Context,
    ) -> Result<()> {
        let target_item_key = info
            .parent_item_key
            .as_deref()
            .unwrap_or(&info.attachment_key);
        if !server_id_reset && self.is_attachment_fulltext_up_to_date(info, target_item_key)? {
            return Ok(());
        }

        let outcome = sync_or_extract_attachment_fulltext(
            &self.zotero,
            &self.db,
            &self.vectors,
            &self.embed_queue,
            self.ocr.as_deref(),
            &info.attachment_key,
            info.parent_item_key.as_deref(),
            library_id,
            info.version,
            cx,
        )
        .await?;
        let Some(out) = outcome else {
            return Ok(());
        };
        if out.used_tier1 {
            report.fulltext_tier1 += 1;
        } else {
            report.fulltext_tier2_extracted += 1;
            if out.wrote_back {
                report.fulltext_writebacks += 1;
            }
        }
        report.chunks_queued += out.chunks_queued;
        Ok(())
    }

    /// Run the real-time `tokio-tungstenite` WebSocket stream subscriber with jittered reconnect
    /// and periodic fallback polling.
    pub async fn run_stream_subscriber(
        &self,
        fallback_poll_interval: Duration,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let mut attempt = 0u32;
        let mut poll = interval(fallback_poll_interval);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            if *shutdown.borrow() {
                break;
            }
            let profile = self.zotero.profile();
            if profile.mode == ZoteroMode::Offline {
                let _ = shutdown.changed().await;
                continue;
            }

            let stream_url = profile.stream_url.clone();
            let topic = match profile.stream_topic() {
                Ok(t) => t,
                Err(err) => {
                    tracing::warn!(error = %err, "cannot derive stream topic");
                    break;
                }
            };

            match connect_async(&stream_url).await {
                Ok((ws_stream, _)) => {
                    attempt = 0;
                    let (mut write, mut read) = ws_stream.split();
                    let sub_msg = if let Some(key) = &profile.api_key {
                        json!({
                            "action": "createSubscriptions",
                            "subscriptions": [{
                                "apiKey": key,
                                "topics": [topic]
                            }]
                        })
                    } else {
                        json!({
                            "action": "createSubscriptions",
                            "subscriptions": [{
                                "topics": [topic]
                            }]
                        })
                    };
                    if let Err(err) = write.send(Message::Text(sub_msg.to_string().into())).await {
                        tracing::warn!(error = %err, "failed to send createSubscriptions");
                        self.stream_connected.store(false, Ordering::SeqCst);
                    } else {
                        self.stream_connected.store(true, Ordering::SeqCst);
                        loop {
                            tokio::select! {
                                _ = shutdown.changed() => {
                                    self.stream_connected.store(false, Ordering::SeqCst);
                                    let _ = write.close().await;
                                    return;
                                }
                                _ = poll.tick() => {
                                    if let Err(err) = self.sync_once(&Context::new()).await {
                                        tracing::warn!(error = %err, "fallback poll sync_once failed");
                                    }
                                }
                                msg = read.next() => {
                                    match msg {
                                        Some(Ok(Message::Text(txt))) => {
                                            if is_topic_updated_event(&txt) {
                                                if let Err(err) = self.sync_once(&Context::new()).await {
                                                    tracing::warn!(error = %err, "stream-triggered sync_once failed");
                                                }
                                            }
                                        }
                                        Some(Ok(Message::Ping(p))) => {
                                            let _ = write.send(Message::Pong(p)).await;
                                        }
                                        Some(Ok(Message::Close(_))) | None => {
                                            break;
                                        }
                                        Some(Err(err)) => {
                                            tracing::warn!(error = %err, "WebSocket stream error");
                                            break;
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                        self.stream_connected.store(false, Ordering::SeqCst);
                    }
                }
                Err(err) => {
                    self.stream_connected.store(false, Ordering::SeqCst);
                    tracing::warn!(error = %err, "WebSocket stream connect failed");
                }
            }

            let base_secs = (1u64 << attempt.min(6)).min(60);
            attempt = attempt.saturating_add(1);
            let jitter_ms = rand::rng().random_range(100..900);
            let wait = Duration::from_secs(base_secs) + Duration::from_millis(jitter_ms);

            tokio::select! {
                _ = shutdown.changed() => break,
                _ = sleep(wait) => {}
                _ = poll.tick() => {
                    if let Err(err) = self.sync_once(&Context::new()).await {
                        tracing::warn!(error = %err, "disconnected fallback poll sync_once failed");
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct FulltextSyncOutcome {
    pub record: FulltextRecord,
    pub used_tier1: bool,
    pub wrote_back: bool,
    pub chunks_queued: usize,
}

/// Shared Tier-1 (`/fulltext`) -> Tier-2 (`lopdf` + optional OCR + `PUT /fulltext`) extraction,
/// SQLite/FTS5 chunk write-through, and async embedding enqueue for both `sync_once` and `read_fulltext`.
#[allow(clippy::too_many_arguments)]
pub async fn sync_or_extract_attachment_fulltext(
    zotero: &ZoteroClient,
    db: &Database,
    vectors: &Arc<RwLock<VectorStore>>,
    embed_queue: &EmbeddingQueue,
    ocr: Option<&dyn OcrProvider>,
    attachment_key: &str,
    parent_item_key: Option<&str>,
    library_id: &str,
    version: u64,
    cx: &Context,
) -> Result<Option<FulltextSyncOutcome>> {
    let target_item_key = parent_item_key
        .map(str::to_string)
        .unwrap_or_else(|| attachment_key.to_string());
    let parent_item = db.get_item(&target_item_key)?;

    let remote_ft = zotero.get_item_fulltext(attachment_key, cx).await?;

    let tier1_complete = remote_ft.as_ref().is_some_and(|ft| {
        !ft.content.trim().is_empty() && (ft.total_pages == 0 || ft.indexed_pages >= ft.total_pages)
    });

    let mut used_tier1 = false;
    let mut wrote_back = false;
    let (pages, indexed_pages, total_pages, indexed_chars, source) = if tier1_complete {
        used_tier1 = true;
        let ft = remote_ft.unwrap();
        let pages = split_zotero_fulltext_pages(&ft.content);
        let indexed_chars: u64 = pages.iter().map(|(_, t)| t.chars().count() as u64).sum();
        let indexed_pages = if ft.indexed_pages > 0 {
            ft.indexed_pages
        } else {
            pages.len() as u32
        };
        let total_pages = ft.total_pages.max(indexed_pages);
        (pages, indexed_pages, total_pages, indexed_chars, "zotero")
    } else {
        let pdf_bytes = match zotero.download_attachment_file(attachment_key, cx).await {
            Ok(b) => b,
            Err(err) => {
                tracing::warn!(attachment_key = %attachment_key, error = %err, "failed to download attachment PDF");
                return Ok(None);
            }
        };
        let extracted =
            extract_pdf_with_ocr_fallback(&pdf_bytes, ocr, DEFAULT_MIN_AVG_CHARS_PER_PAGE, cx)
                .await?;

        let combined = extracted.combined_text();
        if !combined.is_empty() && zotero.profile().sync_writeback_fulltext {
            match zotero
                .put_fulltext(
                    attachment_key,
                    &combined,
                    extracted.indexed_pages,
                    extracted.total_pages,
                    None,
                    cx,
                )
                .await
            {
                Ok(_) => {
                    wrote_back = true;
                }
                Err(ZotError::Upstream { status: 403, .. }) => {
                    tracing::warn!(
                        attachment_key = %attachment_key,
                        "API key lacks write access for PUT /fulltext writeback; kept local extraction"
                    );
                }
                Err(err) => return Err(err),
            }
        }

        let src = if extracted.used_ocr { "ocr" } else { "lopdf" };
        (
            extracted.pages,
            extracted.indexed_pages,
            extracted.total_pages,
            extracted.indexed_chars,
            src,
        )
    };

    let record = FulltextRecord {
        attachment_key: attachment_key.to_string(),
        parent_item_key: parent_item_key.map(str::to_string),
        library_id: library_id.to_string(),
        pages: pages.clone(),
        indexed_pages,
        total_pages,
        indexed_chars,
        source: source.to_string(),
        version,
    };
    db.upsert_fulltext(&record)?;

    let (title, creators, year) = parent_item
        .as_ref()
        .map(|p| (p.title.as_str(), p.creators.as_str(), p.year))
        .unwrap_or(("", "", None));
    let meta = ChunkMetadata {
        item_key: &target_item_key,
        attachment_key: Some(attachment_key),
        title,
        creators,
        year,
    };
    let new_chunks = chunk_pages(&pages, &meta, ChunkConfig::default());
    let (old_ids, inserted_chunks) =
        db.replace_chunks(&target_item_key, attachment_key, &new_chunks)?;

    if !old_ids.is_empty() {
        let mut guard = vectors
            .write()
            .map_err(|_| ZotError::VectorStore("vector store rwlock poisoned".to_string()))?;
        guard.remove_chunk_ids(&old_ids)?;
    }

    let chunks_queued = inserted_chunks.len();
    embed_queue
        .enqueue(EmbedJob {
            item_key: target_item_key,
            chunks: inserted_chunks,
            indexed_pages,
            total_pages,
            indexed_chars,
            done: None,
        })
        .await?;

    Ok(Some(FulltextSyncOutcome {
        record,
        used_tier1,
        wrote_back,
        chunks_queued,
    }))
}

struct ItemSweepState<'a> {
    library_id: &'a str,
    server_id_reset: bool,
    max_ver: &'a mut u64,
    seen_keys: &'a mut HashSet<String>,
    referenced_parents: &'a mut HashSet<String>,
    pdf_attachments: &'a mut HashMap<String, AttachmentInfo>,
    deferred_annotations: &'a mut Vec<Value>,
    report: &'a mut SyncReport,
}

#[derive(Debug, Clone)]
struct AttachmentInfo {
    attachment_key: String,
    parent_item_key: Option<String>,
    version: u64,
}

fn is_topic_updated_event(raw: &str) -> bool {
    if let Ok(val) = serde_json::from_str::<Value>(raw) {
        return val.get("event").and_then(Value::as_str) == Some("topicUpdated");
    }
    raw.contains("topicUpdated")
}

fn split_zotero_fulltext_pages(content: &str) -> Vec<(u32, String)> {
    if content.contains('\x0c') {
        content
            .split('\x0c')
            .enumerate()
            .map(|(i, p)| ((i + 1) as u32, p.trim().to_string()))
            .filter(|(_, p)| !p.is_empty())
            .collect()
    } else {
        vec![(1, content.trim().to_string())]
    }
}

fn parse_collection(raw: &Value, library_id: &str) -> Option<CollectionRecord> {
    let data = raw.get("data").unwrap_or(raw);
    let key = raw
        .get("key")
        .or_else(|| data.get("key"))
        .and_then(Value::as_str)?
        .to_string();
    let name = data
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let parent_key = data
        .get("parentCollection")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let version = raw
        .get("version")
        .or_else(|| data.get("version"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Some(CollectionRecord {
        collection_key: key,
        library_id: library_id.to_string(),
        name,
        parent_key,
        version,
        raw_json: raw.to_string(),
    })
}

pub(crate) fn parse_item_record(raw: &Value, library_id: &str) -> Option<ItemRecord> {
    let data = raw.get("data").unwrap_or(raw);
    let item_key = raw
        .get("key")
        .or_else(|| data.get("key"))
        .and_then(Value::as_str)?
        .to_string();
    let item_type = data
        .get("itemType")
        .and_then(Value::as_str)
        .unwrap_or("document")
        .to_string();
    let parent_item_key = data
        .get("parentItem")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let title = data
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let creators = format_creators(data.get("creators"));
    let date_raw = data.get("date").and_then(Value::as_str).map(str::to_string);
    let year = parse_year(date_raw.as_deref());
    let extra = data
        .get("extra")
        .and_then(Value::as_str)
        .map(str::to_string);
    let doi_field = data.get("DOI").and_then(Value::as_str);
    let doi = extract_normalized_doi(doi_field, extra.as_deref());
    let cit_field = data.get("citationKey").and_then(Value::as_str);
    let citation_key = effective_citation_key(&item_key, cit_field, extra.as_deref());
    let abstract_text = data
        .get("abstractNote")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let url = data.get("url").and_then(Value::as_str).map(str::to_string);
    let bib_csl = raw.get("bib").map(|b| match b {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    });
    let version = raw
        .get("version")
        .or_else(|| data.get("version"))
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let tags = data
        .get("tags")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|t| t.get("tag").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let collections = data
        .get("collections")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|c| c.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    Some(ItemRecord {
        item_key,
        library_id: library_id.to_string(),
        parent_item_key,
        item_type,
        title,
        creators,
        year,
        date_raw,
        doi,
        citation_key,
        abstract_text,
        url,
        extra,
        bib_csl,
        status: "partial".to_string(),
        indexed_pages: 0,
        total_pages: 0,
        indexed_chars: 0,
        version,
        raw_json: raw.to_string(),
        tags,
        collections,
    })
}

fn format_creators(val: Option<&Value>) -> String {
    let Some(arr) = val.and_then(Value::as_array) else {
        return String::new();
    };
    let mut names = Vec::new();
    for c in arr {
        if let Some(name) = c
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            names.push(name.to_string());
            continue;
        }
        let last = c
            .get("lastName")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let first = c
            .get("firstName")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        match (last.is_empty(), first.is_empty()) {
            (false, false) => names.push(format!("{last}, {first}")),
            (false, true) => names.push(last.to_string()),
            (true, false) => names.push(first.to_string()),
            (true, true) => {}
        }
    }
    names.join("; ")
}

fn is_pdf_attachment(data: &Value) -> bool {
    let ct = data
        .get("contentType")
        .and_then(Value::as_str)
        .unwrap_or("");
    if ct.eq_ignore_ascii_case("application/pdf") {
        return true;
    }
    let filename = data.get("filename").and_then(Value::as_str).unwrap_or("");
    filename.to_ascii_lowercase().ends_with(".pdf")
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{LibraryProfile, LibraryType};
    use crate::embedder::MockEmbedder;
    use crate::telemetry::TracedHttpClient;
    use axum::{routing::get, Router};
    use lopdf::content::{Content, Operation};
    use lopdf::{dictionary, Document, Object, Stream};
    use std::path::PathBuf;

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

    #[tokio::test]
    async fn sync_once_and_websocket_stream_trigger_tier2_writeback_and_embedding() {
        let pdf_bytes = make_pdf_bytes("Tier two extracted PDF fulltext paragraph");
        let writeback_seen = Arc::new(AtomicBool::new(false));
        let writeback_flag = writeback_seen.clone();

        let state = Arc::new((pdf_bytes, writeback_flag));
        let st_items = state.clone();

        let app = Router::new()
            .route(
                "/groups/42/collections",
                get(|| async {
                    (
                        [("Last-Modified-Version", "10"), ("Zotero-Server-ID", "s1")],
                        axum::Json(json!([])),
                    )
                }),
            )
            .route(
                "/groups/42/items",
                get(|| async {
                    (
                        [("Last-Modified-Version", "10"), ("Zotero-Server-ID", "s1")],
                        axum::Json(json!([
                            {
                                "key": "PAR1",
                                "version": 10,
                                "data": {
                                    "key": "PAR1",
                                    "itemType": "journalArticle",
                                    "title": "Stream Sync Article",
                                    "creators": [{"lastName": "Doe", "firstName": "Ada"}],
                                    "date": "2025",
                                    "citationKey": "doe2025stream"
                                },
                                "bib": "<div>Doe (2025)</div>"
                            },
                            {
                                "key": "ATT1",
                                "version": 10,
                                "data": {
                                    "key": "ATT1",
                                    "parentItem": "PAR1",
                                    "itemType": "attachment",
                                    "contentType": "application/pdf",
                                    "filename": "paper.pdf"
                                }
                            }
                        ])),
                    )
                }),
            )
            .route(
                "/groups/42/fulltext",
                get(|| async {
                    (
                        [("Last-Modified-Version", "10")],
                        axum::Json(json!({"ATT1": 10})),
                    )
                }),
            )
            .route(
                "/groups/42/items/ATT1/fulltext",
                get(|| async {
                    axum::Json(json!({
                        "content": "partial",
                        "indexedPages": 0,
                        "totalPages": 1
                    }))
                })
                .put(move |axum::Json(body): axum::Json<Value>| {
                    let wb = st_items.1.clone();
                    async move {
                        if body["indexedPages"].as_u64() == Some(1) {
                            wb.store(true, Ordering::SeqCst);
                        }
                        (
                            [("Last-Modified-Version", "11")],
                            axum::http::StatusCode::NO_CONTENT,
                        )
                    }
                }),
            )
            .route(
                "/groups/42/items/ATT1/file",
                get(move || {
                    let bytes = state.0.clone();
                    async move { bytes }
                }),
            )
            .route(
                "/groups/42/deleted",
                get(|| async {
                    (
                        [("Last-Modified-Version", "10")],
                        axum::Json(json!({"items":[],"collections":[]})),
                    )
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let ws_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((stream, _)) = ws_listener.accept().await {
                if let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await {
                    if let Some(Ok(Message::Text(_))) = ws.next().await {
                        let _ = ws
                            .send(Message::Text(
                                r#"{"event":"topicUpdated","topic":"/groups/42"}"#.into(),
                            ))
                            .await;
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        });

        let profile = LibraryProfile {
            name: "test".to_string(),
            mode: ZoteroMode::Cloud,
            library_type: LibraryType::Group,
            library_id: "42".to_string(),
            api_key: Some("tok".to_string()),
            api_base: format!("http://{addr}"),
            stream_url: format!("ws://{ws_addr}/ws"),
            local_url: format!("http://{addr}"),
            db_path: PathBuf::from("/tmp/sync.db"),
            vectors_path: PathBuf::from("/tmp/sync.sq8"),
            allow_delete: false,
            sync_writeback_fulltext: true,
        };

        let db = Database::open_in_memory().unwrap();
        let vectors = Arc::new(RwLock::new(VectorStore::in_memory(16).unwrap()));
        let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder::new(16));
        let (queue, _worker) = spawn_embedding_worker(db.clone(), vectors.clone(), Some(embedder));
        let http = TracedHttpClient::new(None).unwrap();
        let client = ZoteroClient::new(profile, http);
        let engine = SyncEngine::new(client, db.clone(), vectors.clone(), queue, None);

        let (shut_tx, shut_rx) = watch::channel(false);
        let sub_engine = engine.clone();
        let sub_handle = tokio::spawn(async move {
            sub_engine
                .run_stream_subscriber(Duration::from_secs(30), shut_rx)
                .await;
        });

        // Wait until stream connects & processes topicUpdated -> sync_once + embedding worker
        for _ in 0..40 {
            if engine.is_stream_connected()
                && writeback_seen.load(Ordering::SeqCst)
                && db
                    .get_item("PAR1")
                    .unwrap()
                    .is_some_and(|i| i.status == "complete")
            {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
        let _ = shut_tx.send(true);
        let _ = sub_handle.await;

        assert!(writeback_seen.load(Ordering::SeqCst));
        let par = db.get_item("PAR1").unwrap().unwrap();
        assert_eq!(par.status, "complete");
        assert_eq!(par.citation_key, "doe2025stream");
        assert!(!vectors.read().unwrap().is_empty());
    }

    struct CountingEmbedder {
        inner: MockEmbedder,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl Embedder for CountingEmbedder {
        fn model_name(&self) -> &str {
            self.inner.model_name()
        }

        fn dim(&self) -> usize {
            self.inner.dim()
        }

        async fn embed_documents(&self, texts: &[String], cx: &Context) -> Result<Vec<Vec<f32>>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.inner.embed_documents(texts, cx).await
        }

        async fn embed_query(&self, query: &str, cx: &Context) -> Result<Vec<f32>> {
            self.inner.embed_query(query, cx).await
        }
    }

    #[tokio::test]
    async fn sync_once_persists_pages_incrementally_and_skips_reembedding_on_retry() {
        use axum::extract::{Path as AxPath, Query};
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        use std::sync::Mutex;

        // Part (a): Page 1 (100 items, Total-Results: 101) persists before Page 2 fails (HTTP 400).
        let dir_a = tempfile::Builder::new()
            .prefix("zotmcp_sync_a_")
            .tempdir_in(std::env::temp_dir())
            .unwrap();
        let db_path_a = dir_a.path().join("zotmcp.db");
        let vectors_path_a = dir_a.path().join("vectors.sq8");

        let app_a = Router::new()
            .route(
                "/groups/42/collections",
                get(|| async {
                    (
                        [("Last-Modified-Version", "10"), ("Zotero-Server-ID", "s1")],
                        axum::Json(json!([])),
                    )
                }),
            )
            .route(
                "/groups/42/items",
                get(|Query(params): Query<HashMap<String, String>>| async move {
                    let start = params
                        .get("start")
                        .and_then(|s| s.parse::<usize>().ok())
                        .unwrap_or(0);
                    if start == 0 {
                        let items: Vec<Value> = (0..100)
                            .map(|i| {
                                let key = format!("ITEM_{i:03}");
                                json!({
                                    "key": key,
                                    "version": 10,
                                    "data": {
                                        "key": key,
                                        "itemType": "journalArticle",
                                        "title": format!("Item {i}")
                                    }
                                })
                            })
                            .collect();
                        (
                            StatusCode::OK,
                            [
                                ("Last-Modified-Version", "10"),
                                ("Zotero-Server-ID", "s1"),
                                ("Total-Results", "101"),
                            ],
                            axum::Json(Value::Array(items)),
                        )
                            .into_response()
                    } else {
                        (StatusCode::BAD_REQUEST, "bad page 2").into_response()
                    }
                }),
            );

        let listener_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_a = listener_a.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener_a, app_a).await.unwrap();
        });

        let profile_a = LibraryProfile {
            name: "test-a".to_string(),
            mode: ZoteroMode::Cloud,
            library_type: LibraryType::Group,
            library_id: "42".to_string(),
            api_key: Some("tok".to_string()),
            api_base: format!("http://{addr_a}"),
            stream_url: "wss://127.0.0.1:0".to_string(),
            local_url: format!("http://{addr_a}"),
            db_path: db_path_a.clone(),
            vectors_path: vectors_path_a.clone(),
            allow_delete: false,
            sync_writeback_fulltext: false,
        };
        let db_a = Database::open(&db_path_a).unwrap();
        let vectors_a = Arc::new(RwLock::new(
            VectorStore::open_or_create(&vectors_path_a, 16).unwrap(),
        ));
        let embedder_a: Arc<dyn Embedder> = Arc::new(MockEmbedder::new(16));
        let (queue_a, _worker_a) =
            spawn_embedding_worker(db_a.clone(), vectors_a.clone(), Some(embedder_a));
        let http_a = TracedHttpClient::new(None).unwrap();
        let engine_a = SyncEngine::new(
            ZoteroClient::new(profile_a, http_a),
            db_a.clone(),
            vectors_a,
            queue_a,
            None,
        );

        let res_a = engine_a.sync_once(&Context::new()).await;
        assert!(res_a.is_err(), "expected page 2 HTTP 400 to fail sync_once");
        assert!(
            db_a.get_item("ITEM_000").unwrap().is_some(),
            "expected page 1 items to persist before page 2 failure"
        );
        let last_ver_a = db_a
            .get_sync_state("42")
            .unwrap()
            .map(|s| s.last_version)
            .unwrap_or(0);
        assert_eq!(last_ver_a, 0);

        // Part (b): Sync 1 fails on /deleted (400) after P_DONE/ATT_DONE embed; Sync 2 retries
        // from since_ver=0 without re-fetching or re-embedding ATT_DONE.
        let dir_b = tempfile::Builder::new()
            .prefix("zotmcp_sync_b_")
            .tempdir_in(std::env::temp_dir())
            .unwrap();
        let db_path_b = dir_b.path().join("zotmcp.db");
        let vectors_path_b = dir_b.path().join("vectors.sq8");

        let phase = Arc::new(AtomicUsize::new(0));
        let ft_calls: Arc<Mutex<HashMap<String, usize>>> = Arc::new(Mutex::new(HashMap::new()));
        let file_calls: Arc<Mutex<HashMap<String, usize>>> = Arc::new(Mutex::new(HashMap::new()));

        let phase_col = phase.clone();
        let phase_items = phase.clone();
        let phase_ft_list = phase.clone();
        let phase_del = phase.clone();
        let ft_calls_srv = ft_calls.clone();
        let file_calls_srv = file_calls.clone();

        let app_b = Router::new()
            .route(
                "/groups/42/collections",
                get(move || {
                    let p = phase_col.clone();
                    async move {
                        let ver = if p.load(Ordering::SeqCst) == 0 {
                            "10"
                        } else {
                            "11"
                        };
                        (
                            [("Last-Modified-Version", ver), ("Zotero-Server-ID", "s1")],
                            axum::Json(json!([])),
                        )
                    }
                }),
            )
            .route(
                "/groups/42/items",
                get(move || {
                    let p = phase_items.clone();
                    async move {
                        let done_pair = vec![
                            json!({
                                "key": "P_DONE",
                                "version": 10,
                                "data": {
                                    "key": "P_DONE",
                                    "itemType": "journalArticle",
                                    "title": "Done Paper",
                                    "creators": [{"lastName": "Ada", "firstName": "Lovelace"}],
                                    "date": "2024"
                                }
                            }),
                            json!({
                                "key": "ATT_DONE",
                                "version": 10,
                                "data": {
                                    "key": "ATT_DONE",
                                    "parentItem": "P_DONE",
                                    "itemType": "attachment",
                                    "contentType": "application/pdf",
                                    "filename": "done.pdf"
                                }
                            }),
                        ];
                        if p.load(Ordering::SeqCst) == 0 {
                            (
                                [("Last-Modified-Version", "10"), ("Zotero-Server-ID", "s1")],
                                axum::Json(Value::Array(done_pair)),
                            )
                        } else {
                            let mut all = done_pair;
                            all.push(json!({
                                "key": "P_NEW",
                                "version": 11,
                                "data": {
                                    "key": "P_NEW",
                                    "itemType": "journalArticle",
                                    "title": "New Paper",
                                    "creators": [{"lastName": "Grace", "firstName": "Hopper"}],
                                    "date": "2025"
                                }
                            }));
                            all.push(json!({
                                "key": "ATT_NEW",
                                "version": 11,
                                "data": {
                                    "key": "ATT_NEW",
                                    "parentItem": "P_NEW",
                                    "itemType": "attachment",
                                    "contentType": "application/pdf",
                                    "filename": "new.pdf"
                                }
                            }));
                            (
                                [("Last-Modified-Version", "11"), ("Zotero-Server-ID", "s1")],
                                axum::Json(Value::Array(all)),
                            )
                        }
                    }
                }),
            )
            .route(
                "/groups/42/fulltext",
                get(move || {
                    let p = phase_ft_list.clone();
                    async move {
                        if p.load(Ordering::SeqCst) == 0 {
                            (
                                [("Last-Modified-Version", "10")],
                                axum::Json(json!({"ATT_DONE": 10})),
                            )
                        } else {
                            (
                                [("Last-Modified-Version", "11")],
                                axum::Json(json!({"ATT_DONE": 10, "ATT_NEW": 11})),
                            )
                        }
                    }
                }),
            )
            .route(
                "/groups/42/items/{key}/fulltext",
                get(move |AxPath(key): AxPath<String>| {
                    let calls = ft_calls_srv.clone();
                    async move {
                        *calls.lock().unwrap().entry(key.clone()).or_insert(0) += 1;
                        let content = match key.as_str() {
                            "ATT_DONE" => {
                                "Done paper extracted page one content.\x0cDone paper page two."
                            }
                            _ => "New paper extracted page one content.",
                        };
                        axum::Json(json!({
                            "content": content,
                            "indexedPages": 1,
                            "totalPages": 1
                        }))
                    }
                }),
            )
            .route(
                "/groups/42/items/{key}/file",
                get(move |AxPath(key): AxPath<String>| {
                    let calls = file_calls_srv.clone();
                    async move {
                        *calls.lock().unwrap().entry(key).or_insert(0) += 1;
                        (StatusCode::NOT_FOUND, "not used for tier1")
                    }
                }),
            )
            .route(
                "/groups/42/deleted",
                get(move || {
                    let p = phase_del.clone();
                    async move {
                        if p.load(Ordering::SeqCst) == 0 {
                            (StatusCode::BAD_REQUEST, "forced deleted failure").into_response()
                        } else {
                            (
                                StatusCode::OK,
                                [("Last-Modified-Version", "11")],
                                axum::Json(json!({"items": [], "collections": []})),
                            )
                                .into_response()
                        }
                    }
                }),
            );

        let listener_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_b = listener_b.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener_b, app_b).await.unwrap();
        });

        let profile_b = LibraryProfile {
            name: "test-b".to_string(),
            mode: ZoteroMode::Cloud,
            library_type: LibraryType::Group,
            library_id: "42".to_string(),
            api_key: Some("tok".to_string()),
            api_base: format!("http://{addr_b}"),
            stream_url: "wss://127.0.0.1:0".to_string(),
            local_url: format!("http://{addr_b}"),
            db_path: db_path_b.clone(),
            vectors_path: vectors_path_b.clone(),
            allow_delete: false,
            sync_writeback_fulltext: false,
        };
        let db_b = Database::open(&db_path_b).unwrap();
        let vectors_b = Arc::new(RwLock::new(
            VectorStore::open_or_create(&vectors_path_b, 16).unwrap(),
        ));
        let embed_calls = Arc::new(AtomicUsize::new(0));
        let embedder_b: Arc<dyn Embedder> = Arc::new(CountingEmbedder {
            inner: MockEmbedder::new(16),
            calls: embed_calls.clone(),
        });
        let (queue_b, _worker_b) =
            spawn_embedding_worker(db_b.clone(), vectors_b.clone(), Some(embedder_b));
        let http_b = TracedHttpClient::new(None).unwrap();
        let engine_b = SyncEngine::new(
            ZoteroClient::new(profile_b, http_b),
            db_b.clone(),
            vectors_b,
            queue_b,
            None,
        );

        let res1 = engine_b.sync_once(&Context::new()).await;
        assert!(res1.is_err(), "expected /deleted HTTP 400 to fail sync 1");
        let ver_after_1 = db_b
            .get_sync_state("42")
            .unwrap()
            .map(|s| s.last_version)
            .unwrap_or(0);
        assert_eq!(ver_after_1, 0);

        for _ in 0..40 {
            if db_b
                .get_item("P_DONE")
                .unwrap()
                .is_some_and(|i| i.status == "complete")
            {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(db_b.get_item("P_DONE").unwrap().unwrap().status, "complete");
        assert_eq!(embed_calls.load(Ordering::SeqCst), 1);

        let ft_done_after_1 = *ft_calls.lock().unwrap().get("ATT_DONE").unwrap_or(&0);
        let file_done_after_1 = *file_calls.lock().unwrap().get("ATT_DONE").unwrap_or(&0);
        assert_eq!(ft_done_after_1, 1);
        assert_eq!(file_done_after_1, 0);

        // Sync 2: retry from since_ver = 0 with P_DONE/ATT_DONE unchanged and P_NEW/ATT_NEW added.
        phase.store(1, Ordering::SeqCst);
        let rep2 = engine_b.sync_once(&Context::new()).await.unwrap();
        assert!(rep2.new_version >= 11);
        assert_eq!(
            db_b.get_item("P_DONE").unwrap().unwrap().status,
            "complete",
            "P_DONE should stay complete without reverting to partial on retry"
        );

        for _ in 0..40 {
            if db_b
                .get_item("P_NEW")
                .unwrap()
                .is_some_and(|i| i.status == "complete")
            {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }

        assert!(db_b.get_sync_state("42").unwrap().unwrap().last_version >= 11);
        assert_eq!(db_b.get_item("P_DONE").unwrap().unwrap().status, "complete");
        assert_eq!(db_b.get_item("P_NEW").unwrap().unwrap().status, "complete");
        assert_eq!(
            *ft_calls.lock().unwrap().get("ATT_DONE").unwrap_or(&0),
            ft_done_after_1,
            "ATT_DONE should have 0 extra /fulltext fetches on retry"
        );
        assert_eq!(
            *file_calls.lock().unwrap().get("ATT_DONE").unwrap_or(&0),
            file_done_after_1,
            "ATT_DONE should have 0 extra /file fetches on retry"
        );
        assert_eq!(
            embed_calls.load(Ordering::SeqCst),
            2,
            "only ATT_NEW should be embedded on retry"
        );
    }

    fn make_two_page_pdf_bytes(p1_text: &str, p2_text: &str) -> Vec<u8> {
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
        let mut kids = Vec::new();
        for text in [p1_text, p2_text] {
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
            let page_id = doc.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
                "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
                "Contents" => stream_id,
                "Resources" => resources_id,
            });
            kids.push(page_id.into());
        }
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => kids,
                "Count" => 2,
            }),
        );
        let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", catalog_id);
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        out
    }

    #[tokio::test]
    async fn sync_once_is_get_only_when_fulltext_writeback_unset_or_false() {
        use axum::extract::Path as AxPath;
        use axum::http::{Method, StatusCode};
        use axum::middleware::{self, Next};
        use axum::response::IntoResponse;
        use std::sync::Mutex;

        let pdf_bytes = Arc::new(make_two_page_pdf_bytes(
            "Readonly sync page one corpus.",
            "Readonly sync page two archival.",
        ));
        let non_get_requests: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let non_get_mw = non_get_requests.clone();
        let pdf_srv = pdf_bytes.clone();

        let app = Router::new()
            .route(
                "/groups/42/collections",
                get(|| async {
                    (
                        [("Last-Modified-Version", "10"), ("Zotero-Server-ID", "s1")],
                        axum::Json(json!([])),
                    )
                }),
            )
            .route(
                "/groups/42/items",
                get(|| async {
                    (
                        [("Last-Modified-Version", "10"), ("Zotero-Server-ID", "s1")],
                        axum::Json(json!([
                            {
                                "key": "PAR_404",
                                "version": 10,
                                "data": {
                                    "key": "PAR_404",
                                    "itemType": "journalArticle",
                                    "title": "Article Missing Fulltext",
                                    "creators": [{"lastName": "Ada", "firstName": "Lovelace"}],
                                    "date": "2025"
                                }
                            },
                            {
                                "key": "ATT_404",
                                "version": 10,
                                "data": {
                                    "key": "ATT_404",
                                    "parentItem": "PAR_404",
                                    "itemType": "attachment",
                                    "contentType": "application/pdf",
                                    "filename": "missing.pdf"
                                }
                            },
                            {
                                "key": "PAR_PARTIAL",
                                "version": 10,
                                "data": {
                                    "key": "PAR_PARTIAL",
                                    "itemType": "journalArticle",
                                    "title": "Article Partial Fulltext",
                                    "creators": [{"lastName": "Grace", "firstName": "Hopper"}],
                                    "date": "2025"
                                }
                            },
                            {
                                "key": "ATT_PARTIAL",
                                "version": 10,
                                "data": {
                                    "key": "ATT_PARTIAL",
                                    "parentItem": "PAR_PARTIAL",
                                    "itemType": "attachment",
                                    "contentType": "application/pdf",
                                    "filename": "partial.pdf"
                                }
                            }
                        ])),
                    )
                }),
            )
            .route(
                "/groups/42/fulltext",
                get(|| async {
                    (
                        [("Last-Modified-Version", "10")],
                        axum::Json(json!({"ATT_404": 10, "ATT_PARTIAL": 10})),
                    )
                }),
            )
            .route(
                "/groups/42/items/{key}/fulltext",
                get(|AxPath(key): AxPath<String>| async move {
                    if key == "ATT_PARTIAL" {
                        (
                            StatusCode::OK,
                            axum::Json(json!({
                                "content": "Only page one",
                                "indexedPages": 1,
                                "totalPages": 2
                            })),
                        )
                            .into_response()
                    } else {
                        (StatusCode::NOT_FOUND, "not indexed").into_response()
                    }
                })
                .put(|| async { ([("Last-Modified-Version", "11")], StatusCode::NO_CONTENT) }),
            )
            .route(
                "/groups/42/items/{key}/file",
                get(move || {
                    let bytes = pdf_srv.clone();
                    async move { bytes.as_ref().clone() }
                }),
            )
            .route(
                "/groups/42/deleted",
                get(|| async {
                    (
                        [("Last-Modified-Version", "10")],
                        axum::Json(json!({"items": [], "collections": []})),
                    )
                }),
            )
            .layer(middleware::from_fn(
                move |req: axum::extract::Request, next: Next| {
                    let log = non_get_mw.clone();
                    async move {
                        if req.method() != Method::GET {
                            log.lock()
                                .unwrap()
                                .push((req.method().to_string(), req.uri().path().to_string()));
                        }
                        next.run(req).await
                    }
                },
            ));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        for explicit_false in [None, Some("false")] {
            non_get_requests.lock().unwrap().clear();
            let dir = tempfile::Builder::new()
                .prefix("zotmcp_ro_sync_")
                .tempdir_in(std::env::temp_dir())
                .unwrap();
            let db_path = dir.path().join("zotmcp.db");
            let vectors_path = dir.path().join("vectors.sq8");

            let mut env = HashMap::new();
            env.insert("ZOTMCP_MODE".to_string(), "cloud".to_string());
            env.insert("ZOTERO_LIBRARY_TYPE".to_string(), "group".to_string());
            env.insert("ZOTERO_LIBRARY_ID".to_string(), "42".to_string());
            env.insert("ZOTERO_API_KEY".to_string(), "tok".to_string());
            env.insert("ZOTERO_API_BASE".to_string(), format!("http://{addr}"));
            env.insert(
                "ZOTERO_STREAM_URL".to_string(),
                "wss://127.0.0.1:0".to_string(),
            );
            env.insert("ZOTERO_LOCAL_URL".to_string(), format!("http://{addr}"));
            env.insert("ZOTMCP_DB_PATH".to_string(), db_path.display().to_string());
            env.insert(
                "ZOTMCP_VECTORS_PATH".to_string(),
                vectors_path.display().to_string(),
            );
            if let Some(val) = explicit_false {
                env.insert(
                    "ZOTMCP_SYNC_WRITEBACK_FULLTEXT".to_string(),
                    val.to_string(),
                );
            }

            let cfg = crate::config::AppConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
            let profile = cfg.profile(None).unwrap().clone();
            let db = Database::open(&profile.db_path).unwrap();
            let vectors = Arc::new(RwLock::new(
                VectorStore::open_or_create(&profile.vectors_path, 16).unwrap(),
            ));
            let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder::new(16));
            let (queue, _worker) =
                spawn_embedding_worker(db.clone(), vectors.clone(), Some(embedder));
            let http = TracedHttpClient::new(None).unwrap();
            let engine = SyncEngine::new(
                ZoteroClient::new(profile, http),
                db.clone(),
                vectors,
                queue,
                None,
            );

            let report = engine.sync_once(&Context::new()).await.unwrap();
            assert_eq!(
                non_get_requests.lock().unwrap().as_slice(),
                &[],
                "default sync_once must issue zero PUT/POST/PATCH/DELETE requests (explicit_false={explicit_false:?})"
            );
            assert_eq!(report.fulltext_writebacks, 0);
            assert_eq!(report.fulltext_tier2_extracted, 2);

            for _ in 0..40 {
                let done_404 = db
                    .get_item("PAR_404")
                    .unwrap()
                    .is_some_and(|i| i.status == "complete");
                let done_partial = db
                    .get_item("PAR_PARTIAL")
                    .unwrap()
                    .is_some_and(|i| i.status == "complete");
                if done_404 && done_partial {
                    break;
                }
                sleep(Duration::from_millis(50)).await;
            }

            let ft_404 = db.get_fulltext("ATT_404").unwrap().unwrap();
            assert_eq!(ft_404.indexed_pages, 2);
            assert_eq!(ft_404.total_pages, 2);
            assert_eq!(ft_404.source, "lopdf");

            let ft_part = db.get_fulltext("ATT_PARTIAL").unwrap().unwrap();
            assert_eq!(ft_part.indexed_pages, 2);
            assert_eq!(ft_part.total_pages, 2);
            assert_eq!(ft_part.source, "lopdf");

            assert!(!db.get_chunks_for_item("PAR_404").unwrap().is_empty());
            assert!(!db.get_chunks_for_item("PAR_PARTIAL").unwrap().is_empty());
            let fts_hits = db.search_fts("archival", 10, None).unwrap();
            assert_eq!(fts_hits.len(), 2);
        }
    }

    #[tokio::test]
    async fn sync_once_retry_extracts_fulltext_for_attachment_persisted_on_crashed_page() {
        use axum::extract::Query;
        use axum::http::StatusCode;
        use axum::response::IntoResponse;

        let pdf_bytes = Arc::new(make_pdf_bytes(
            "Recovered attachment fulltext after page crash.",
        ));
        let fail_page2 = Arc::new(AtomicBool::new(true));
        let fail_flag = fail_page2.clone();
        let pdf_srv = pdf_bytes.clone();

        let app = Router::new()
            .route(
                "/groups/42/collections",
                get(|| async {
                    (
                        [("Last-Modified-Version", "10"), ("Zotero-Server-ID", "s1")],
                        axum::Json(json!([])),
                    )
                }),
            )
            .route(
                "/groups/42/items",
                get(move |Query(params): Query<HashMap<String, String>>| {
                    let fail = fail_flag.clone();
                    async move {
                        let start = params
                            .get("start")
                            .and_then(|s| s.parse::<usize>().ok())
                            .unwrap_or(0);
                        if start == 0 {
                            let mut items = vec![
                                json!({
                                    "key": "PAR_CRASH",
                                    "version": 10,
                                    "data": {
                                        "key": "PAR_CRASH",
                                        "itemType": "journalArticle",
                                        "title": "Crash Recovery Paper",
                                        "date": "2025"
                                    }
                                }),
                                json!({
                                    "key": "ATT_CRASH",
                                    "version": 10,
                                    "data": {
                                        "key": "ATT_CRASH",
                                        "parentItem": "PAR_CRASH",
                                        "itemType": "attachment",
                                        "contentType": "application/pdf",
                                        "filename": "crash.pdf"
                                    }
                                }),
                            ];
                            for i in 2..100 {
                                let key = format!("FILL_{i:03}");
                                items.push(json!({
                                    "key": key,
                                    "version": 10,
                                    "data": {
                                        "key": key,
                                        "itemType": "journalArticle",
                                        "title": format!("Filler {i}")
                                    }
                                }));
                            }
                            (
                                StatusCode::OK,
                                [
                                    ("Last-Modified-Version", "10"),
                                    ("Zotero-Server-ID", "s1"),
                                    ("Total-Results", "101"),
                                ],
                                axum::Json(Value::Array(items)),
                            )
                                .into_response()
                        } else if fail.load(Ordering::SeqCst) {
                            (StatusCode::BAD_REQUEST, "page 2 crash").into_response()
                        } else {
                            (
                                StatusCode::OK,
                                [
                                    ("Last-Modified-Version", "10"),
                                    ("Zotero-Server-ID", "s1"),
                                    ("Total-Results", "101"),
                                ],
                                axum::Json(json!([{
                                    "key": "TAIL_100",
                                    "version": 10,
                                    "data": {
                                        "key": "TAIL_100",
                                        "itemType": "journalArticle",
                                        "title": "Tail Item"
                                    }
                                }])),
                            )
                                .into_response()
                        }
                    }
                }),
            )
            .route(
                "/groups/42/fulltext",
                get(|| async { ([("Last-Modified-Version", "10")], axum::Json(json!({}))) }),
            )
            .route(
                "/groups/42/items/ATT_CRASH/fulltext",
                get(|| async { (StatusCode::NOT_FOUND, "no tier1") }),
            )
            .route(
                "/groups/42/items/ATT_CRASH/file",
                get(move || {
                    let bytes = pdf_srv.clone();
                    async move { bytes.as_ref().clone() }
                }),
            )
            .route(
                "/groups/42/deleted",
                get(|| async {
                    (
                        [("Last-Modified-Version", "10")],
                        axum::Json(json!({"items": [], "collections": []})),
                    )
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir = tempfile::Builder::new()
            .prefix("zotmcp_att_crash_")
            .tempdir_in(std::env::temp_dir())
            .unwrap();
        let db_path = dir.path().join("zotmcp.db");
        let vectors_path = dir.path().join("vectors.sq8");

        let profile = LibraryProfile {
            name: "crash".to_string(),
            mode: ZoteroMode::Cloud,
            library_type: LibraryType::Group,
            library_id: "42".to_string(),
            api_key: Some("tok".to_string()),
            api_base: format!("http://{addr}"),
            stream_url: "wss://127.0.0.1:0".to_string(),
            local_url: format!("http://{addr}"),
            db_path: db_path.clone(),
            vectors_path: vectors_path.clone(),
            allow_delete: false,
            sync_writeback_fulltext: false,
        };
        let db = Database::open(&db_path).unwrap();
        let vectors = Arc::new(RwLock::new(
            VectorStore::open_or_create(&vectors_path, 16).unwrap(),
        ));
        let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder::new(16));
        let (queue, _worker) = spawn_embedding_worker(db.clone(), vectors.clone(), Some(embedder));
        let http = TracedHttpClient::new(None).unwrap();
        let engine = SyncEngine::new(
            ZoteroClient::new(profile, http),
            db.clone(),
            vectors,
            queue,
            None,
        );

        // Sync 1 persists PAR_CRASH and ATT_CRASH ItemRecords on Page 1, then fails on Page 2.
        assert!(engine.sync_once(&Context::new()).await.is_err());
        assert!(db.get_item("ATT_CRASH").unwrap().is_some());
        assert!(db.get_fulltext("ATT_CRASH").unwrap().is_none());

        // Sync 2 recovers and MUST extract ATT_CRASH fulltext despite ATT_CRASH ItemRecord already existing at v10.
        fail_page2.store(false, Ordering::SeqCst);
        let report = engine.sync_once(&Context::new()).await.unwrap();
        assert_eq!(report.fulltext_tier2_extracted, 1);

        for _ in 0..40 {
            if db
                .get_item("PAR_CRASH")
                .unwrap()
                .is_some_and(|i| i.status == "complete")
            {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            db.get_item("PAR_CRASH").unwrap().unwrap().status,
            "complete"
        );
        assert!(db.get_fulltext("ATT_CRASH").unwrap().is_some());
        assert!(!db.get_chunks_for_item("PAR_CRASH").unwrap().is_empty());
    }
}
