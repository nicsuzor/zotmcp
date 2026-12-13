//! SQLite WAL database schema, FTS5 indexing, diacritic folding, and SEP-2663 task persistence.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use chrono::Utc;
use regex::Regex;
use rusqlite::{params, params_from_iter, types::Value as SqlValue, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

use crate::error::{Result, ZotError};

/// Fold Unicode diacritics and normalize whitespace/case for accent-insensitive SQL filters.
pub fn fold_diacritics(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = true;
    for ch in input.nfd() {
        if is_combining_mark(ch) {
            continue;
        }
        let mapped: &str = match ch {
            'ø' | 'Ø' => "o",
            'ł' | 'Ł' => "l",
            'đ' | 'Đ' | 'ð' | 'Ð' => "d",
            'ß' => "ss",
            'æ' | 'Æ' => "ae",
            'œ' | 'Œ' => "oe",
            'þ' | 'Þ' => "th",
            _ => "",
        };
        if !mapped.is_empty() {
            out.push_str(mapped);
            prev_space = false;
            continue;
        }
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_space = false;
        }
    }
    out.trim().to_string()
}

/// Extract and normalize a DOI from a Zotero item's `DOI` field or `Extra` lines.
pub fn extract_normalized_doi(doi_field: Option<&str>, extra: Option<&str>) -> Option<String> {
    if let Some(raw) = doi_field {
        if let Some(norm) = normalize_doi(raw) {
            return Some(norm);
        }
    }
    if let Some(extra_text) = extra {
        for line in extra_text.lines() {
            let trimmed = line.trim();
            if let Some((key, val)) = trimmed.split_once(':') {
                if key.trim().eq_ignore_ascii_case("doi") {
                    if let Some(norm) = normalize_doi(val) {
                        return Some(norm);
                    }
                }
            }
        }
    }
    None
}

/// Normalize a DOI string by stripping URL/prefix wrappers and trailing punctuation.
pub fn normalize_doi(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    for prefix in [
        "https://doi.org/",
        "http://doi.org/",
        "https://dx.doi.org/",
        "http://dx.doi.org/",
        "doi:",
        "DOI:",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim();
        }
    }
    let s = s.trim_matches(|c: char| c.is_whitespace() || matches!(c, '.' | ',' | ';' | ')' | '>'));
    if s.starts_with("10.") && s.contains('/') && s.len() > 6 {
        Some(s.to_ascii_lowercase())
    } else {
        None
    }
}

/// Resolve the effective citation key:
/// 1. Schema v42 `citationKey` field
/// 2. `Extra` `Citation Key:` / `citationKey:` / `tex.citationKey:` line
/// 3. Fallback `zot:<item_key>` so unkeyed items are never dropped.
pub fn effective_citation_key(
    item_key: &str,
    citation_key_field: Option<&str>,
    extra: Option<&str>,
) -> String {
    if let Some(ck) = citation_key_field.map(str::trim).filter(|s| !s.is_empty()) {
        return ck.to_string();
    }
    if let Some(extra_text) = extra {
        for line in extra_text.lines() {
            let trimmed = line.trim();
            if let Some((key, val)) = trimmed.split_once(':') {
                let k = key.trim().to_ascii_lowercase();
                if matches!(
                    k.as_str(),
                    "citation key" | "citationkey" | "tex.citationkey"
                ) {
                    let v = val.trim();
                    if !v.is_empty() {
                        return v.to_string();
                    }
                }
            }
        }
    }
    format!("zot:{item_key}")
}

/// Compute lowercase hex SHA-256 digest of a string (for note idempotency).
pub fn sha256_hex(content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    hex::encode(hasher.finalize())
}

/// Extract 4-digit publication year from a Zotero date string.
pub fn parse_year(date_str: Option<&str>) -> Option<i32> {
    let raw = date_str?.trim();
    let re = Regex::new(r"\b(1[0-9]{3}|20[0-9]{2}|21[0-9]{2})\b").ok()?;
    re.find(raw).and_then(|m| m.as_str().parse::<i32>().ok())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncState {
    pub library_id: String,
    pub server_id: Option<String>,
    pub last_version: u64,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollectionRecord {
    pub collection_key: String,
    pub library_id: String,
    pub name: String,
    pub parent_key: Option<String>,
    pub version: u64,
    pub raw_json: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ItemRecord {
    pub item_key: String,
    pub library_id: String,
    pub parent_item_key: Option<String>,
    pub item_type: String,
    pub title: String,
    pub creators: String,
    pub year: Option<i32>,
    pub date_raw: Option<String>,
    pub doi: Option<String>,
    pub citation_key: String,
    pub abstract_text: String,
    pub url: Option<String>,
    pub extra: Option<String>,
    pub bib_csl: Option<String>,
    pub status: String,
    pub indexed_pages: u32,
    pub total_pages: u32,
    pub indexed_chars: u64,
    pub version: u64,
    pub raw_json: String,
    pub tags: Vec<String>,
    pub collections: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoteRecord {
    pub note_key: String,
    pub parent_item_key: String,
    pub library_id: String,
    pub content_hash: String,
    pub body_text: String,
    pub version: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnnotationRecord {
    pub annotation_key: String,
    pub parent_item_key: String,
    pub attachment_key: Option<String>,
    pub library_id: String,
    pub annotation_type: String,
    pub text: String,
    pub comment: String,
    pub page_label: Option<String>,
    pub color: Option<String>,
    pub version: u64,
    pub raw_json: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FulltextRecord {
    pub attachment_key: String,
    pub parent_item_key: Option<String>,
    pub library_id: String,
    pub pages: Vec<(u32, String)>,
    pub indexed_pages: u32,
    pub total_pages: u32,
    pub indexed_chars: u64,
    pub source: String,
    pub version: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkRecord {
    pub id: i64,
    pub item_key: String,
    pub attachment_key: String,
    pub chunk_index: u32,
    pub page_num: Option<u32>,
    pub section: Option<String>,
    pub header: String,
    pub content: String,
    pub deep_link: Option<String>,
    pub token_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewChunk {
    pub item_key: String,
    pub attachment_key: String,
    pub chunk_index: u32,
    pub page_num: Option<u32>,
    pub section: Option<String>,
    pub header: String,
    pub content: String,
    pub deep_link: Option<String>,
    pub token_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpTaskRecord {
    pub task_id: String,
    pub status: String,
    pub status_message: Option<String>,
    pub tool_name: String,
    pub request_json: String,
    pub result_json: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub ttl_ms: Option<i64>,
    pub poll_interval_ms: Option<i64>,
}

/// Filter parameters for Arm A SQL candidate filtering.
#[derive(Debug, Clone, Default)]
pub struct ItemSqlFilter {
    pub library_id: Option<String>,
    pub doi: Option<String>,
    pub citation_key: Option<String>,
    pub citation_keys: Option<Vec<String>>,
    pub collection_key: Option<String>,
    pub tags: Option<Vec<String>>,
    pub item_type: Option<String>,
    pub year_from: Option<i32>,
    pub year_to: Option<i32>,
    pub author: Option<String>,
    pub title: Option<String>,
    pub exclude_attachments_and_notes: bool,
}

impl ItemSqlFilter {
    pub fn is_empty(&self) -> bool {
        self.doi.is_none()
            && self.citation_key.is_none()
            && self.citation_keys.as_ref().is_none_or(Vec::is_empty)
            && self.collection_key.is_none()
            && self.tags.as_ref().is_none_or(Vec::is_empty)
            && self.item_type.is_none()
            && self.year_from.is_none()
            && self.year_to.is_none()
            && self.author.as_ref().is_none_or(|s| s.trim().is_empty())
            && self.title.as_ref().is_none_or(|s| s.trim().is_empty())
    }
}

#[derive(Debug, Clone)]
pub struct FtsHit {
    pub item_key: String,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryStats {
    pub item_count: u64,
    pub collection_count: u64,
    pub fulltext_count: u64,
    pub chunk_count: u64,
    pub complete_items: u64,
    pub partial_items: u64,
    pub last_version: u64,
    pub server_id: Option<String>,
}

/// Thread-safe handle to SQLite WAL database (`zotmcp.db`).
#[derive(Clone, Debug)]
pub struct Database {
    conn: Arc<Mutex<Connection>>,
}

impl Database {
    /// Open or create a WAL-mode SQLite database on disk and initialize schema.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path)?;
        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        db.init_pragmas_and_schema(true)?;
        Ok(db)
    }

    /// Open an isolated in-memory SQLite database (for tests).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        db.init_pragmas_and_schema(false)?;
        Ok(db)
    }

    fn init_pragmas_and_schema(&self, wal_mode: bool) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| ZotError::VectorStore("database mutex poisoned".to_string()))?;
        if wal_mode {
            conn.pragma_update(None, "journal_mode", "WAL")?;
        }
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;

        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS sync_state (
                library_id TEXT PRIMARY KEY,
                server_id TEXT,
                last_version INTEGER NOT NULL DEFAULT 0,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS collections (
                collection_key TEXT PRIMARY KEY,
                library_id TEXT NOT NULL,
                name TEXT NOT NULL,
                parent_key TEXT,
                version INTEGER NOT NULL DEFAULT 0,
                raw_json TEXT NOT NULL DEFAULT '{}'
            );
            CREATE INDEX IF NOT EXISTS idx_collections_parent ON collections(parent_key);

            CREATE TABLE IF NOT EXISTS items (
                item_key TEXT PRIMARY KEY,
                library_id TEXT NOT NULL,
                parent_item_key TEXT,
                item_type TEXT NOT NULL,
                title TEXT NOT NULL DEFAULT '',
                title_folded TEXT NOT NULL DEFAULT '',
                creators TEXT NOT NULL DEFAULT '',
                creators_folded TEXT NOT NULL DEFAULT '',
                year INTEGER,
                date_raw TEXT,
                doi TEXT,
                citation_key TEXT NOT NULL,
                abstract_text TEXT NOT NULL DEFAULT '',
                url TEXT,
                extra TEXT,
                bib_csl TEXT,
                status TEXT NOT NULL DEFAULT 'partial',
                indexed_pages INTEGER NOT NULL DEFAULT 0,
                total_pages INTEGER NOT NULL DEFAULT 0,
                indexed_chars INTEGER NOT NULL DEFAULT 0,
                version INTEGER NOT NULL DEFAULT 0,
                raw_json TEXT NOT NULL DEFAULT '{}',
                updated_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_items_library ON items(library_id);
            CREATE INDEX IF NOT EXISTS idx_items_doi ON items(doi);
            CREATE INDEX IF NOT EXISTS idx_items_citkey ON items(citation_key);
            CREATE INDEX IF NOT EXISTS idx_items_parent ON items(parent_item_key);
            CREATE INDEX IF NOT EXISTS idx_items_year ON items(year);
            CREATE INDEX IF NOT EXISTS idx_items_type ON items(item_type);

            CREATE TABLE IF NOT EXISTS item_tags (
                item_key TEXT NOT NULL,
                tag TEXT NOT NULL,
                tag_folded TEXT NOT NULL,
                tag_type INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (item_key, tag)
            );
            CREATE INDEX IF NOT EXISTS idx_item_tags_folded ON item_tags(tag_folded);

            CREATE TABLE IF NOT EXISTS item_collections (
                item_key TEXT NOT NULL,
                collection_key TEXT NOT NULL,
                PRIMARY KEY (item_key, collection_key)
            );
            CREATE INDEX IF NOT EXISTS idx_item_collections_col ON item_collections(collection_key);

            CREATE TABLE IF NOT EXISTS notes (
                note_key TEXT PRIMARY KEY,
                parent_item_key TEXT NOT NULL,
                library_id TEXT NOT NULL,
                content_hash TEXT NOT NULL,
                body_text TEXT NOT NULL,
                version INTEGER NOT NULL DEFAULT 0,
                updated_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_notes_parent_hash ON notes(parent_item_key, content_hash);

            CREATE TABLE IF NOT EXISTS annotations (
                annotation_key TEXT PRIMARY KEY,
                parent_item_key TEXT NOT NULL,
                attachment_key TEXT,
                library_id TEXT NOT NULL,
                annotation_type TEXT NOT NULL,
                text TEXT NOT NULL DEFAULT '',
                comment TEXT NOT NULL DEFAULT '',
                page_label TEXT,
                color TEXT,
                version INTEGER NOT NULL DEFAULT 0,
                raw_json TEXT NOT NULL DEFAULT '{}'
            );
            CREATE INDEX IF NOT EXISTS idx_annotations_parent ON annotations(parent_item_key);

            CREATE TABLE IF NOT EXISTS fulltext (
                attachment_key TEXT PRIMARY KEY,
                parent_item_key TEXT,
                library_id TEXT NOT NULL,
                pages_json TEXT NOT NULL,
                indexed_pages INTEGER NOT NULL DEFAULT 0,
                total_pages INTEGER NOT NULL DEFAULT 0,
                indexed_chars INTEGER NOT NULL DEFAULT 0,
                source TEXT NOT NULL DEFAULT 'zotero',
                version INTEGER NOT NULL DEFAULT 0,
                updated_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_fulltext_parent ON fulltext(parent_item_key);

            CREATE TABLE IF NOT EXISTS chunks (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                item_key TEXT NOT NULL,
                attachment_key TEXT NOT NULL DEFAULT '',
                chunk_index INTEGER NOT NULL,
                page_num INTEGER,
                section TEXT,
                header TEXT NOT NULL,
                content TEXT NOT NULL,
                deep_link TEXT,
                token_count INTEGER NOT NULL DEFAULT 0,
                UNIQUE (item_key, attachment_key, chunk_index)
            );
            CREATE INDEX IF NOT EXISTS idx_chunks_item ON chunks(item_key);

            CREATE VIRTUAL TABLE IF NOT EXISTS items_fts USING fts5(
                item_key UNINDEXED,
                title,
                creators,
                citation_key,
                metadata_text,
                fulltext_chunks,
                tokenize='unicode61 remove_diacritics 2'
            );

            CREATE TABLE IF NOT EXISTS mcp_tasks (
                task_id TEXT PRIMARY KEY,
                status TEXT NOT NULL,
                status_message TEXT,
                tool_name TEXT NOT NULL,
                request_json TEXT NOT NULL,
                result_json TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                ttl_ms INTEGER,
                poll_interval_ms INTEGER
            );
            "#,
        )?;
        Ok(())
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| ZotError::VectorStore("database mutex poisoned".to_string()))
    }

    pub fn get_sync_state(&self, library_id: &str) -> Result<Option<SyncState>> {
        let conn = self.lock()?;
        let row = conn
            .query_row(
                "SELECT library_id, server_id, last_version, updated_at FROM sync_state WHERE library_id = ?1",
                params![library_id],
                |r| {
                    Ok(SyncState {
                        library_id: r.get(0)?,
                        server_id: r.get(1)?,
                        last_version: r.get::<_, i64>(2)? as u64,
                        updated_at: r.get(3)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn upsert_sync_state(
        &self,
        library_id: &str,
        server_id: Option<&str>,
        last_version: u64,
    ) -> Result<()> {
        let conn = self.lock()?;
        let now = Utc::now().to_rfc3339();
        conn.execute(
            r#"
            INSERT INTO sync_state (library_id, server_id, last_version, updated_at)
            VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT(library_id) DO UPDATE SET
                server_id = COALESCE(excluded.server_id, sync_state.server_id),
                last_version = excluded.last_version,
                updated_at = excluded.updated_at
            "#,
            params![library_id, server_id, last_version as i64, now],
        )?;
        Ok(())
    }

    pub fn upsert_collection(&self, col: &CollectionRecord) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            r#"
            INSERT INTO collections (collection_key, library_id, name, parent_key, version, raw_json)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ON CONFLICT(collection_key) DO UPDATE SET
                library_id = excluded.library_id,
                name = excluded.name,
                parent_key = excluded.parent_key,
                version = excluded.version,
                raw_json = excluded.raw_json
            "#,
            params![
                col.collection_key,
                col.library_id,
                col.name,
                col.parent_key,
                col.version as i64,
                col.raw_json
            ],
        )?;
        Ok(())
    }

    /// Recursively collect `collection_key` and all descendant collection keys via CTE.
    pub fn collection_descendants(&self, collection_key: &str) -> Result<Vec<String>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            r#"
            WITH RECURSIVE sub(key) AS (
                SELECT ?1
                UNION ALL
                SELECT c.collection_key
                FROM collections c
                JOIN sub s ON c.parent_key = s.key
            )
            SELECT DISTINCT key FROM sub
            "#,
        )?;
        let rows = stmt.query_map(params![collection_key], |r| r.get::<_, String>(0))?;
        let mut keys = Vec::new();
        for r in rows {
            keys.push(r?);
        }
        Ok(keys)
    }

    /// Upsert an item, its tags and collections, and immediately refresh its FTS5 surrogate row.
    pub fn upsert_item(&self, item: &ItemRecord) -> Result<()> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let now = Utc::now().to_rfc3339();
        let title_folded = fold_diacritics(&item.title);
        let creators_folded = fold_diacritics(&item.creators);
        let doi_norm = item.doi.as_deref().and_then(normalize_doi);

        tx.execute(
            r#"
            INSERT INTO items (
                item_key, library_id, parent_item_key, item_type, title, title_folded,
                creators, creators_folded, year, date_raw, doi, citation_key,
                abstract_text, url, extra, bib_csl, status, indexed_pages,
                total_pages, indexed_chars, version, raw_json, updated_at
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6,
                ?7, ?8, ?9, ?10, ?11, ?12,
                ?13, ?14, ?15, ?16, ?17, ?18,
                ?19, ?20, ?21, ?22, ?23
            )
            ON CONFLICT(item_key) DO UPDATE SET
                library_id = excluded.library_id,
                parent_item_key = excluded.parent_item_key,
                item_type = excluded.item_type,
                title = excluded.title,
                title_folded = excluded.title_folded,
                creators = excluded.creators,
                creators_folded = excluded.creators_folded,
                year = excluded.year,
                date_raw = excluded.date_raw,
                doi = excluded.doi,
                citation_key = excluded.citation_key,
                abstract_text = excluded.abstract_text,
                url = excluded.url,
                extra = excluded.extra,
                bib_csl = COALESCE(excluded.bib_csl, items.bib_csl),
                status = excluded.status,
                indexed_pages = MAX(items.indexed_pages, excluded.indexed_pages),
                total_pages = MAX(items.total_pages, excluded.total_pages),
                indexed_chars = MAX(items.indexed_chars, excluded.indexed_chars),
                version = excluded.version,
                raw_json = excluded.raw_json,
                updated_at = excluded.updated_at
            "#,
            params![
                item.item_key,
                item.library_id,
                item.parent_item_key,
                item.item_type,
                item.title,
                title_folded,
                item.creators,
                creators_folded,
                item.year,
                item.date_raw,
                doi_norm,
                item.citation_key,
                item.abstract_text,
                item.url,
                item.extra,
                item.bib_csl,
                item.status,
                item.indexed_pages as i64,
                item.total_pages as i64,
                item.indexed_chars as i64,
                item.version as i64,
                item.raw_json,
                now
            ],
        )?;

        tx.execute(
            "DELETE FROM item_tags WHERE item_key = ?1",
            params![item.item_key],
        )?;
        for tag in &item.tags {
            let trimmed = tag.trim();
            if trimmed.is_empty() {
                continue;
            }
            tx.execute(
                "INSERT OR IGNORE INTO item_tags (item_key, tag, tag_folded, tag_type) VALUES (?1, ?2, ?3, 0)",
                params![item.item_key, trimmed, fold_diacritics(trimmed)],
            )?;
        }

        tx.execute(
            "DELETE FROM item_collections WHERE item_key = ?1",
            params![item.item_key],
        )?;
        for col in &item.collections {
            let trimmed = col.trim();
            if trimmed.is_empty() {
                continue;
            }
            tx.execute(
                "INSERT OR IGNORE INTO item_collections (item_key, collection_key) VALUES (?1, ?2)",
                params![item.item_key, trimmed],
            )?;
        }

        rebuild_fts_in_tx(&tx, &item.item_key)?;
        tx.commit()?;
        Ok(())
    }

    pub fn get_item(&self, item_key: &str) -> Result<Option<ItemRecord>> {
        let conn = self.lock()?;
        get_item_with_conn(&conn, item_key)
    }

    pub fn update_item_status_and_counts(
        &self,
        item_key: &str,
        status: &str,
        indexed_pages: u32,
        total_pages: u32,
        indexed_chars: u64,
    ) -> Result<()> {
        let conn = self.lock()?;
        let now = Utc::now().to_rfc3339();
        conn.execute(
            r#"
            UPDATE items
            SET status = ?2,
                indexed_pages = MAX(indexed_pages, ?3),
                total_pages = MAX(total_pages, ?4),
                indexed_chars = MAX(indexed_chars, ?5),
                updated_at = ?6
            WHERE item_key = ?1
            "#,
            params![
                item_key,
                status,
                indexed_pages as i64,
                total_pages as i64,
                indexed_chars as i64,
                now
            ],
        )?;
        Ok(())
    }

    /// Check whether a note with identical content hash already exists under `parent_item_key`.
    pub fn find_note_by_hash(
        &self,
        parent_item_key: &str,
        content_hash: &str,
    ) -> Result<Option<NoteRecord>> {
        let conn = self.lock()?;
        let row = conn
            .query_row(
                "SELECT note_key, parent_item_key, library_id, content_hash, body_text, version FROM notes WHERE parent_item_key = ?1 AND content_hash = ?2 LIMIT 1",
                params![parent_item_key, content_hash],
                |r| {
                    Ok(NoteRecord {
                        note_key: r.get(0)?,
                        parent_item_key: r.get(1)?,
                        library_id: r.get(2)?,
                        content_hash: r.get(3)?,
                        body_text: r.get(4)?,
                        version: r.get::<_, i64>(5)? as u64,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// Upsert a child note idempotently by `(parent_item_key, content_hash)` and refresh parent FTS.
    pub fn upsert_note(&self, note: &NoteRecord) -> Result<bool> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let existing_key: Option<String> = tx
            .query_row(
                "SELECT note_key FROM notes WHERE parent_item_key = ?1 AND content_hash = ?2 LIMIT 1",
                params![note.parent_item_key, note.content_hash],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(prev_key) = existing_key {
            if prev_key != note.note_key {
                // Identical content already stored for this parent; avoid duplicate note row.
                return Ok(false);
            }
        }
        let now = Utc::now().to_rfc3339();
        tx.execute(
            r#"
            INSERT INTO notes (note_key, parent_item_key, library_id, content_hash, body_text, version, updated_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            ON CONFLICT(note_key) DO UPDATE SET
                parent_item_key = excluded.parent_item_key,
                library_id = excluded.library_id,
                content_hash = excluded.content_hash,
                body_text = excluded.body_text,
                version = excluded.version,
                updated_at = excluded.updated_at
            "#,
            params![
                note.note_key,
                note.parent_item_key,
                note.library_id,
                note.content_hash,
                note.body_text,
                note.version as i64,
                now
            ],
        )?;
        rebuild_fts_in_tx(&tx, &note.parent_item_key)?;
        tx.commit()?;
        Ok(true)
    }

    pub fn upsert_annotation(&self, ann: &AnnotationRecord) -> Result<()> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        tx.execute(
            r#"
            INSERT INTO annotations (
                annotation_key, parent_item_key, attachment_key, library_id,
                annotation_type, text, comment, page_label, color, version, raw_json
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
            ON CONFLICT(annotation_key) DO UPDATE SET
                parent_item_key = excluded.parent_item_key,
                attachment_key = excluded.attachment_key,
                library_id = excluded.library_id,
                annotation_type = excluded.annotation_type,
                text = excluded.text,
                comment = excluded.comment,
                page_label = excluded.page_label,
                color = excluded.color,
                version = excluded.version,
                raw_json = excluded.raw_json
            "#,
            params![
                ann.annotation_key,
                ann.parent_item_key,
                ann.attachment_key,
                ann.library_id,
                ann.annotation_type,
                ann.text,
                ann.comment,
                ann.page_label,
                ann.color,
                ann.version as i64,
                ann.raw_json
            ],
        )?;
        rebuild_fts_in_tx(&tx, &ann.parent_item_key)?;
        tx.commit()?;
        Ok(())
    }

    pub fn upsert_fulltext(&self, ft: &FulltextRecord) -> Result<()> {
        let conn = self.lock()?;
        let pages_json = serde_json::to_string(&ft.pages)?;
        let now = Utc::now().to_rfc3339();
        conn.execute(
            r#"
            INSERT INTO fulltext (
                attachment_key, parent_item_key, library_id, pages_json,
                indexed_pages, total_pages, indexed_chars, source, version, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
            ON CONFLICT(attachment_key) DO UPDATE SET
                parent_item_key = COALESCE(excluded.parent_item_key, fulltext.parent_item_key),
                library_id = excluded.library_id,
                pages_json = excluded.pages_json,
                indexed_pages = excluded.indexed_pages,
                total_pages = excluded.total_pages,
                indexed_chars = excluded.indexed_chars,
                source = excluded.source,
                version = excluded.version,
                updated_at = excluded.updated_at
            "#,
            params![
                ft.attachment_key,
                ft.parent_item_key,
                ft.library_id,
                pages_json,
                ft.indexed_pages as i64,
                ft.total_pages as i64,
                ft.indexed_chars as i64,
                ft.source,
                ft.version as i64,
                now
            ],
        )?;
        if let Some(parent_key) = &ft.parent_item_key {
            conn.execute(
                r#"
                UPDATE items
                SET indexed_pages = MAX(indexed_pages, ?2),
                    total_pages = MAX(total_pages, ?3),
                    indexed_chars = MAX(indexed_chars, ?4),
                    updated_at = ?5
                WHERE item_key = ?1
                "#,
                params![
                    parent_key,
                    ft.indexed_pages as i64,
                    ft.total_pages as i64,
                    ft.indexed_chars as i64,
                    now
                ],
            )?;
        }
        Ok(())
    }

    pub fn get_fulltext(&self, attachment_key: &str) -> Result<Option<FulltextRecord>> {
        let conn = self.lock()?;
        let row = conn
            .query_row(
                r#"
                SELECT attachment_key, parent_item_key, library_id, pages_json,
                       indexed_pages, total_pages, indexed_chars, source, version
                FROM fulltext WHERE attachment_key = ?1
                "#,
                params![attachment_key],
                |r| {
                    let pages_json: String = r.get(3)?;
                    let pages: Vec<(u32, String)> =
                        serde_json::from_str(&pages_json).unwrap_or_default();
                    Ok(FulltextRecord {
                        attachment_key: r.get(0)?,
                        parent_item_key: r.get(1)?,
                        library_id: r.get(2)?,
                        pages,
                        indexed_pages: r.get::<_, i64>(4)? as u32,
                        total_pages: r.get::<_, i64>(5)? as u32,
                        indexed_chars: r.get::<_, i64>(6)? as u64,
                        source: r.get(7)?,
                        version: r.get::<_, i64>(8)? as u64,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn get_fulltext_for_parent(&self, parent_item_key: &str) -> Result<Vec<FulltextRecord>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            r#"
            SELECT attachment_key, parent_item_key, library_id, pages_json,
                   indexed_pages, total_pages, indexed_chars, source, version
            FROM fulltext WHERE parent_item_key = ?1
            ORDER BY attachment_key
            "#,
        )?;
        let rows = stmt.query_map(params![parent_item_key], |r| {
            let pages_json: String = r.get(3)?;
            let pages: Vec<(u32, String)> = serde_json::from_str(&pages_json).unwrap_or_default();
            Ok(FulltextRecord {
                attachment_key: r.get(0)?,
                parent_item_key: r.get(1)?,
                library_id: r.get(2)?,
                pages,
                indexed_pages: r.get::<_, i64>(4)? as u32,
                total_pages: r.get::<_, i64>(5)? as u32,
                indexed_chars: r.get::<_, i64>(6)? as u64,
                source: r.get(7)?,
                version: r.get::<_, i64>(8)? as u64,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Replace all chunks for `(item_key, attachment_key)`, refresh FTS5, and return old & new chunk IDs.
    pub fn replace_chunks(
        &self,
        item_key: &str,
        attachment_key: &str,
        new_chunks: &[NewChunk],
    ) -> Result<(Vec<i64>, Vec<ChunkRecord>)> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;

        let mut old_ids = Vec::new();
        {
            let mut stmt =
                tx.prepare("SELECT id FROM chunks WHERE item_key = ?1 AND attachment_key = ?2")?;
            let rows = stmt.query_map(params![item_key, attachment_key], |r| r.get::<_, i64>(0))?;
            for r in rows {
                old_ids.push(r?);
            }
        }

        tx.execute(
            "DELETE FROM chunks WHERE item_key = ?1 AND attachment_key = ?2",
            params![item_key, attachment_key],
        )?;

        let mut inserted = Vec::with_capacity(new_chunks.len());
        for c in new_chunks {
            tx.execute(
                r#"
                INSERT INTO chunks (
                    item_key, attachment_key, chunk_index, page_num, section,
                    header, content, deep_link, token_count
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                "#,
                params![
                    c.item_key,
                    c.attachment_key,
                    c.chunk_index as i64,
                    c.page_num.map(i64::from),
                    c.section,
                    c.header,
                    c.content,
                    c.deep_link,
                    c.token_count as i64,
                ],
            )?;
            let id = tx.last_insert_rowid();
            inserted.push(ChunkRecord {
                id,
                item_key: c.item_key.clone(),
                attachment_key: c.attachment_key.clone(),
                chunk_index: c.chunk_index,
                page_num: c.page_num,
                section: c.section.clone(),
                header: c.header.clone(),
                content: c.content.clone(),
                deep_link: c.deep_link.clone(),
                token_count: c.token_count,
            });
        }

        rebuild_fts_in_tx(&tx, item_key)?;
        tx.commit()?;
        Ok((old_ids, inserted))
    }

    pub fn get_chunks_for_item(&self, item_key: &str) -> Result<Vec<ChunkRecord>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            r#"
            SELECT id, item_key, attachment_key, chunk_index, page_num, section,
                   header, content, deep_link, token_count
            FROM chunks WHERE item_key = ?1 ORDER BY attachment_key, chunk_index
            "#,
        )?;
        let rows = stmt.query_map(params![item_key], row_to_chunk)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_chunks_by_ids(&self, chunk_ids: &[i64]) -> Result<Vec<ChunkRecord>> {
        if chunk_ids.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock()?;
        let placeholders = vec!["?"; chunk_ids.len()].join(",");
        let sql = format!(
            "SELECT id, item_key, attachment_key, chunk_index, page_num, section, header, content, deep_link, token_count FROM chunks WHERE id IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(chunk_ids.iter().copied()), row_to_chunk)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_chunk_ids_for_items(&self, item_keys: &HashSet<String>) -> Result<HashSet<i64>> {
        if item_keys.is_empty() {
            return Ok(HashSet::new());
        }
        let conn = self.lock()?;
        let placeholders = vec!["?"; item_keys.len()].join(",");
        let sql = format!("SELECT id FROM chunks WHERE item_key IN ({placeholders})");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(item_keys.iter().cloned()), |r| {
            r.get::<_, i64>(0)
        })?;
        let mut ids = HashSet::new();
        for r in rows {
            ids.insert(r?);
        }
        Ok(ids)
    }

    /// Delete items, collections, notes, annotations, fulltext, and chunks reported by `/deleted`,
    /// returning removed chunk IDs so the vector store can remove tombstones.
    pub fn apply_deletions(
        &self,
        deleted_items: &[String],
        deleted_collections: &[String],
    ) -> Result<Vec<i64>> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let mut removed_chunk_ids = Vec::new();

        for key in deleted_items {
            {
                let mut stmt =
                    tx.prepare("SELECT id FROM chunks WHERE item_key = ?1 OR attachment_key = ?1")?;
                let rows = stmt.query_map(params![key], |r| r.get::<_, i64>(0))?;
                for r in rows {
                    removed_chunk_ids.push(r?);
                }
            }
            let affected_parent: Option<String> = tx
                .query_row(
                    "SELECT parent_item_key FROM notes WHERE note_key = ?1 UNION SELECT parent_item_key FROM annotations WHERE annotation_key = ?1 LIMIT 1",
                    params![key],
                    |r| r.get(0),
                )
                .optional()?;

            tx.execute(
                "DELETE FROM chunks WHERE item_key = ?1 OR attachment_key = ?1",
                params![key],
            )?;
            tx.execute(
                "DELETE FROM fulltext WHERE attachment_key = ?1 OR parent_item_key = ?1",
                params![key],
            )?;
            tx.execute(
                "DELETE FROM annotations WHERE annotation_key = ?1 OR parent_item_key = ?1",
                params![key],
            )?;
            tx.execute(
                "DELETE FROM notes WHERE note_key = ?1 OR parent_item_key = ?1",
                params![key],
            )?;
            tx.execute("DELETE FROM item_tags WHERE item_key = ?1", params![key])?;
            tx.execute(
                "DELETE FROM item_collections WHERE item_key = ?1",
                params![key],
            )?;
            tx.execute("DELETE FROM items_fts WHERE item_key = ?1", params![key])?;
            tx.execute("DELETE FROM items WHERE item_key = ?1", params![key])?;

            if let Some(parent_key) = affected_parent {
                rebuild_fts_in_tx(&tx, &parent_key)?;
            }
        }

        for col_key in deleted_collections {
            tx.execute(
                "DELETE FROM item_collections WHERE collection_key = ?1",
                params![col_key],
            )?;
            tx.execute(
                "DELETE FROM collections WHERE collection_key = ?1",
                params![col_key],
            )?;
        }

        tx.commit()?;
        Ok(removed_chunk_ids)
    }

    /// Arm A: SQL predicate filter returning matching `item_key`s in order of recency/title.
    pub fn filter_items_sql(&self, filter: &ItemSqlFilter, limit: usize) -> Result<Vec<String>> {
        let mut clauses: Vec<String> = Vec::new();
        let mut values: Vec<SqlValue> = Vec::new();

        if let Some(lib) = &filter.library_id {
            clauses.push("i.library_id = ?".to_string());
            values.push(SqlValue::Text(lib.clone()));
        }
        if filter.exclude_attachments_and_notes {
            clauses.push("i.item_type NOT IN ('attachment', 'note', 'annotation')".to_string());
        }
        if let Some(doi) = &filter.doi {
            let norm = normalize_doi(doi).unwrap_or_else(|| doi.trim().to_ascii_lowercase());
            clauses.push("i.doi = ?".to_string());
            values.push(SqlValue::Text(norm));
        }
        if let Some(cit) = filter
            .citation_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            // Exact or prefix match on citation_key (including `zot:<key>`)
            clauses.push("(i.citation_key = ? OR i.citation_key LIKE ?)".to_string());
            values.push(SqlValue::Text(cit.to_string()));
            values.push(SqlValue::Text(format!("{}%", escape_like(cit))));
        }
        if let Some(allow) = &filter.citation_keys {
            let cleaned: Vec<String> = allow
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if !cleaned.is_empty() {
                let ph = vec!["?"; cleaned.len()].join(",");
                clauses.push(format!("i.citation_key IN ({ph})"));
                for ck in cleaned {
                    values.push(SqlValue::Text(ck));
                }
            }
        }
        if let Some(col_key) = filter
            .collection_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let descendants = self.collection_descendants(col_key)?;
            let ph = vec!["?"; descendants.len()].join(",");
            clauses.push(format!(
                "EXISTS (SELECT 1 FROM item_collections ic WHERE ic.item_key = i.item_key AND ic.collection_key IN ({ph}))"
            ));
            for d in descendants {
                values.push(SqlValue::Text(d));
            }
        }
        if let Some(tags) = &filter.tags {
            for tag in tags.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
                clauses.push(
                    "EXISTS (SELECT 1 FROM item_tags it WHERE it.item_key = i.item_key AND it.tag_folded = ?)"
                        .to_string(),
                );
                values.push(SqlValue::Text(fold_diacritics(tag)));
            }
        }
        if let Some(itype) = filter
            .item_type
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            clauses.push("LOWER(i.item_type) = LOWER(?)".to_string());
            values.push(SqlValue::Text(itype.to_string()));
        }
        if let Some(yf) = filter.year_from {
            clauses.push("i.year >= ?".to_string());
            values.push(SqlValue::Integer(i64::from(yf)));
        }
        if let Some(yt) = filter.year_to {
            clauses.push("i.year <= ?".to_string());
            values.push(SqlValue::Integer(i64::from(yt)));
        }
        if let Some(author) = filter
            .author
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            for tok in fold_diacritics(author).split_whitespace() {
                clauses.push("i.creators_folded LIKE ? ESCAPE '\\'".to_string());
                values.push(SqlValue::Text(format!("%{}%", escape_like(tok))));
            }
        }
        if let Some(title) = filter
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            for tok in fold_diacritics(title).split_whitespace() {
                clauses.push("i.title_folded LIKE ? ESCAPE '\\'".to_string());
                values.push(SqlValue::Text(format!("%{}%", escape_like(tok))));
            }
        }

        let where_sql = if clauses.is_empty() {
            "1=1".to_string()
        } else {
            clauses.join(" AND ")
        };
        let sql = format!(
            "SELECT i.item_key FROM items i WHERE {where_sql} ORDER BY COALESCE(i.year, 0) DESC, i.title ASC LIMIT ?"
        );
        values.push(SqlValue::Integer(limit as i64));

        let conn = self.lock()?;
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(values), |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Arm B: FTS5 weighted `bm25()` search (`title`=10.0, `creators`=8.0, `citation_key`=8.0,
    /// `metadata_text`=4.0, `fulltext_chunks`=1.0), optionally restricted to `allowed_keys`.
    pub fn search_fts(
        &self,
        query: &str,
        limit: usize,
        allowed_keys: Option<&HashSet<String>>,
    ) -> Result<Vec<FtsHit>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        if let Some(allowed) = allowed_keys {
            if allowed.is_empty() {
                return Ok(Vec::new());
            }
        }
        let tokens = tokenize_for_fts(query);
        if tokens.is_empty() {
            return Ok(Vec::new());
        }

        let and_expr = tokens
            .iter()
            .map(|t| format!("\"{}\"", t.replace('"', "")))
            .collect::<Vec<_>>()
            .join(" ");

        let mut hits = self.run_fts_query(&and_expr, limit, allowed_keys)?;
        if hits.len() < limit && tokens.len() > 1 {
            let or_expr = tokens
                .iter()
                .map(|t| format!("\"{}\"", t.replace('"', "")))
                .collect::<Vec<_>>()
                .join(" OR ");
            let extra = self.run_fts_query(&or_expr, limit, allowed_keys)?;
            let mut seen: HashSet<String> = hits.iter().map(|h| h.item_key.clone()).collect();
            for h in extra {
                if seen.insert(h.item_key.clone()) {
                    // Slight discount for partial OR fallback below full AND hits
                    hits.push(FtsHit {
                        item_key: h.item_key,
                        score: h.score * 0.65,
                    });
                    if hits.len() >= limit {
                        break;
                    }
                }
            }
        }
        Ok(hits)
    }

    fn run_fts_query(
        &self,
        match_expr: &str,
        limit: usize,
        allowed_keys: Option<&HashSet<String>>,
    ) -> Result<Vec<FtsHit>> {
        let conn = self.lock()?;
        let mut values: Vec<SqlValue> = vec![SqlValue::Text(match_expr.to_string())];
        let filter_sql = if let Some(allowed) = allowed_keys {
            let ph = vec!["?"; allowed.len()].join(",");
            for k in allowed {
                values.push(SqlValue::Text(k.clone()));
            }
            format!("AND item_key IN ({ph})")
        } else {
            String::new()
        };
        values.push(SqlValue::Integer(limit as i64));

        // 6 FTS5 columns: (item_key UNINDEXED, title, creators, citation_key, metadata_text, fulltext_chunks)
        let sql = format!(
            r#"
            SELECT item_key, -bm25(items_fts, 0.0, 10.0, 8.0, 8.0, 4.0, 1.0) AS relevance
            FROM items_fts
            WHERE items_fts MATCH ?
            {filter_sql}
            ORDER BY relevance DESC
            LIMIT ?
            "#
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(values), |r| {
            Ok(FtsHit {
                item_key: r.get(0)?,
                score: r.get::<_, f64>(1)?.max(0.0),
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_items_by_keys(&self, item_keys: &[String]) -> Result<Vec<ItemRecord>> {
        if item_keys.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock()?;
        let mut out = Vec::with_capacity(item_keys.len());
        for key in item_keys {
            if let Some(item) = get_item_with_conn(&conn, key)? {
                out.push(item);
            }
        }
        Ok(out)
    }

    pub fn upsert_mcp_task(&self, task: &McpTaskRecord) -> Result<()> {
        let conn = self.lock()?;
        conn.execute(
            r#"
            INSERT INTO mcp_tasks (
                task_id, status, status_message, tool_name, request_json,
                result_json, created_at, updated_at, ttl_ms, poll_interval_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
            ON CONFLICT(task_id) DO UPDATE SET
                status = excluded.status,
                status_message = excluded.status_message,
                result_json = excluded.result_json,
                updated_at = excluded.updated_at
            "#,
            params![
                task.task_id,
                task.status,
                task.status_message,
                task.tool_name,
                task.request_json,
                task.result_json,
                task.created_at,
                task.updated_at,
                task.ttl_ms,
                task.poll_interval_ms
            ],
        )?;
        Ok(())
    }

    pub fn get_mcp_task(&self, task_id: &str) -> Result<Option<McpTaskRecord>> {
        let conn = self.lock()?;
        let row = conn
            .query_row(
                r#"
                SELECT task_id, status, status_message, tool_name, request_json,
                       result_json, created_at, updated_at, ttl_ms, poll_interval_ms
                FROM mcp_tasks WHERE task_id = ?1
                "#,
                params![task_id],
                |r| {
                    Ok(McpTaskRecord {
                        task_id: r.get(0)?,
                        status: r.get(1)?,
                        status_message: r.get(2)?,
                        tool_name: r.get(3)?,
                        request_json: r.get(4)?,
                        result_json: r.get(5)?,
                        created_at: r.get(6)?,
                        updated_at: r.get(7)?,
                        ttl_ms: r.get(8)?,
                        poll_interval_ms: r.get(9)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn library_stats(&self, library_id: &str) -> Result<LibraryStats> {
        let conn = self.lock()?;
        let item_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM items WHERE item_type NOT IN ('attachment', 'note', 'annotation')",
            [],
            |r| r.get(0),
        )?;
        let collection_count: i64 =
            conn.query_row("SELECT COUNT(*) FROM collections", [], |r| r.get(0))?;
        let fulltext_count: i64 =
            conn.query_row("SELECT COUNT(*) FROM fulltext", [], |r| r.get(0))?;
        let chunk_count: i64 = conn.query_row("SELECT COUNT(*) FROM chunks", [], |r| r.get(0))?;
        let complete_items: i64 = conn.query_row(
            "SELECT COUNT(*) FROM items WHERE status = 'complete' AND item_type NOT IN ('attachment', 'note', 'annotation')",
            [],
            |r| r.get(0),
        )?;
        let partial_items: i64 = conn.query_row(
            "SELECT COUNT(*) FROM items WHERE status = 'partial' AND item_type NOT IN ('attachment', 'note', 'annotation')",
            [],
            |r| r.get(0),
        )?;
        let sync = conn
            .query_row(
                "SELECT last_version, server_id FROM sync_state WHERE library_id = ?1",
                params![library_id],
                |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, Option<String>>(1)?)),
            )
            .optional()?;
        let (last_version, server_id) = sync.unwrap_or((0, None));
        Ok(LibraryStats {
            item_count: item_count as u64,
            collection_count: collection_count as u64,
            fulltext_count: fulltext_count as u64,
            chunk_count: chunk_count as u64,
            complete_items: complete_items as u64,
            partial_items: partial_items as u64,
            last_version,
            server_id,
        })
    }
}

fn get_item_with_conn(conn: &Connection, item_key: &str) -> Result<Option<ItemRecord>> {
    let base = conn
        .query_row(
            r#"
            SELECT item_key, library_id, parent_item_key, item_type, title, creators,
                   year, date_raw, doi, citation_key, abstract_text, url, extra,
                   bib_csl, status, indexed_pages, total_pages, indexed_chars,
                   version, raw_json
            FROM items WHERE item_key = ?1
            "#,
            params![item_key],
            |r| {
                Ok(ItemRecord {
                    item_key: r.get(0)?,
                    library_id: r.get(1)?,
                    parent_item_key: r.get(2)?,
                    item_type: r.get(3)?,
                    title: r.get(4)?,
                    creators: r.get(5)?,
                    year: r.get(6)?,
                    date_raw: r.get(7)?,
                    doi: r.get(8)?,
                    citation_key: r.get(9)?,
                    abstract_text: r.get(10)?,
                    url: r.get(11)?,
                    extra: r.get(12)?,
                    bib_csl: r.get(13)?,
                    status: r.get(14)?,
                    indexed_pages: r.get::<_, i64>(15)? as u32,
                    total_pages: r.get::<_, i64>(16)? as u32,
                    indexed_chars: r.get::<_, i64>(17)? as u64,
                    version: r.get::<_, i64>(18)? as u64,
                    raw_json: r.get(19)?,
                    tags: Vec::new(),
                    collections: Vec::new(),
                })
            },
        )
        .optional()?;

    let Some(mut item) = base else {
        return Ok(None);
    };

    {
        let mut stmt =
            conn.prepare("SELECT tag FROM item_tags WHERE item_key = ?1 ORDER BY tag")?;
        let rows = stmt.query_map(params![item_key], |r| r.get::<_, String>(0))?;
        for r in rows {
            item.tags.push(r?);
        }
    }
    {
        let mut stmt = conn.prepare(
            "SELECT collection_key FROM item_collections WHERE item_key = ?1 ORDER BY collection_key",
        )?;
        let rows = stmt.query_map(params![item_key], |r| r.get::<_, String>(0))?;
        for r in rows {
            item.collections.push(r?);
        }
    }

    Ok(Some(item))
}

fn rebuild_fts_in_tx(tx: &rusqlite::Transaction<'_>, item_key: &str) -> Result<()> {
    let row: Option<(String, String, String, String)> = tx
        .query_row(
            "SELECT title, creators, citation_key, abstract_text FROM items WHERE item_key = ?1",
            params![item_key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((title, creators, citation_key, abstract_text)) = row else {
        return Ok(());
    };

    let mut meta_parts = Vec::new();
    if !abstract_text.trim().is_empty() {
        meta_parts.push(abstract_text);
    }

    {
        let mut stmt = tx.prepare("SELECT tag FROM item_tags WHERE item_key = ?1")?;
        let tags: Vec<String> = stmt
            .query_map(params![item_key], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if !tags.is_empty() {
            meta_parts.push(tags.join(" "));
        }
    }
    {
        let mut stmt = tx.prepare("SELECT body_text FROM notes WHERE parent_item_key = ?1")?;
        let notes: Vec<String> = stmt
            .query_map(params![item_key], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for n in notes {
            if !n.trim().is_empty() {
                meta_parts.push(n);
            }
        }
    }
    {
        let mut stmt =
            tx.prepare("SELECT text, comment FROM annotations WHERE parent_item_key = ?1")?;
        let anns = stmt.query_map(params![item_key], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for a in anns {
            let (t, c) = a?;
            if !t.trim().is_empty() {
                meta_parts.push(t);
            }
            if !c.trim().is_empty() {
                meta_parts.push(c);
            }
        }
    }

    let mut chunk_parts = Vec::new();
    {
        let mut stmt = tx.prepare(
            "SELECT header, content FROM chunks WHERE item_key = ?1 ORDER BY attachment_key, chunk_index",
        )?;
        let rows = stmt.query_map(params![item_key], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for r in rows {
            let (h, c) = r?;
            chunk_parts.push(format!("{h}\n{c}"));
        }
    }

    let metadata_text = meta_parts.join("\n");
    let fulltext_chunks = chunk_parts.join("\n");

    tx.execute(
        "DELETE FROM items_fts WHERE item_key = ?1",
        params![item_key],
    )?;
    tx.execute(
        "INSERT INTO items_fts (item_key, title, creators, citation_key, metadata_text, fulltext_chunks) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![item_key, title, creators, citation_key, metadata_text, fulltext_chunks],
    )?;
    Ok(())
}

fn row_to_chunk(r: &rusqlite::Row<'_>) -> rusqlite::Result<ChunkRecord> {
    Ok(ChunkRecord {
        id: r.get(0)?,
        item_key: r.get(1)?,
        attachment_key: r.get(2)?,
        chunk_index: r.get::<_, i64>(3)? as u32,
        page_num: r.get::<_, Option<i64>>(4)?.map(|p| p as u32),
        section: r.get(5)?,
        header: r.get(6)?,
        content: r.get(7)?,
        deep_link: r.get(8)?,
        token_count: r.get::<_, i64>(9)? as u32,
    })
}

fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn tokenize_for_fts(query: &str) -> Vec<String> {
    query
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .map(|s| s.trim_matches('-').trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_item(key: &str, title: &str, creators: &str, cit: &str) -> ItemRecord {
        ItemRecord {
            item_key: key.to_string(),
            library_id: "1".to_string(),
            parent_item_key: None,
            item_type: "journalArticle".to_string(),
            title: title.to_string(),
            creators: creators.to_string(),
            year: Some(2024),
            date_raw: Some("2024".to_string()),
            doi: None,
            citation_key: cit.to_string(),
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
        }
    }

    #[test]
    fn fts5_diacritics_and_bm25_column_weights() {
        let db = Database::open_in_memory().unwrap();

        // Title match should outweigh body/abstract match via 10.0 vs 4.0/1.0 bm25 weights
        let mut title_match = sample_item(
            "ITEM0001",
            "Governance in José's Café Network",
            "Müller, Łukasz",
            "muller2024governance",
        );
        title_match.abstract_text = "General infrastructure study".to_string();
        db.upsert_item(&title_match).unwrap();

        let mut abstract_match = sample_item(
            "ITEM0002",
            "Platform Regulation Overview",
            "Doe, Jane",
            "doe2024platform",
        );
        abstract_match.abstract_text =
            "A brief note mentioning Jose cafe governance in passing".to_string();
        db.upsert_item(&abstract_match).unwrap();

        // Accent-insensitive FTS5 search
        let hits = db.search_fts("Jose Cafe", 10, None).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].item_key, "ITEM0001");
        assert!(hits[0].score > hits[1].score);

        // Diacritic-folded SQL author filter
        let sql_hits = db
            .filter_items_sql(
                &ItemSqlFilter {
                    author: Some("Muller Lukasz".to_string()),
                    ..Default::default()
                },
                10,
            )
            .unwrap();
        assert_eq!(sql_hits, vec!["ITEM0001".to_string()]);
    }

    #[test]
    fn extracts_doi_citation_key_and_recursive_collections() {
        assert_eq!(
            extract_normalized_doi(
                None,
                Some("Citation Key: author2019\nDOI: https://doi.org/10.1177/12345.")
            ),
            Some("10.1177/12345".to_string())
        );
        assert_eq!(
            effective_citation_key(
                "ABC12345",
                Some("schemaKey"),
                Some("Citation Key: extraKey")
            ),
            "schemaKey"
        );
        assert_eq!(
            effective_citation_key("ABC12345", None, Some("Citation Key: extraKey")),
            "extraKey"
        );
        assert_eq!(
            effective_citation_key("ABC12345", None, None),
            "zot:ABC12345"
        );

        let db = Database::open_in_memory().unwrap();
        db.upsert_collection(&CollectionRecord {
            collection_key: "ROOTCOL".to_string(),
            library_id: "1".to_string(),
            name: "Root".to_string(),
            parent_key: None,
            version: 1,
            raw_json: "{}".to_string(),
        })
        .unwrap();
        db.upsert_collection(&CollectionRecord {
            collection_key: "CHILDCOL".to_string(),
            library_id: "1".to_string(),
            name: "Child".to_string(),
            parent_key: Some("ROOTCOL".to_string()),
            version: 1,
            raw_json: "{}".to_string(),
        })
        .unwrap();
        let mut item = sample_item("IT1", "Nested Item", "Alice", "zot:IT1");
        item.collections = vec!["CHILDCOL".to_string()];
        db.upsert_item(&item).unwrap();

        let keys = db
            .filter_items_sql(
                &ItemSqlFilter {
                    collection_key: Some("ROOTCOL".to_string()),
                    ..Default::default()
                },
                10,
            )
            .unwrap();
        assert_eq!(keys, vec!["IT1".to_string()]);
    }

    #[test]
    fn notes_are_content_hash_idempotent_and_tasks_persist() {
        let db = Database::open_in_memory().unwrap();
        db.upsert_item(&sample_item("P1", "Parent", "Bob", "bob2024"))
            .unwrap();

        let hash = sha256_hex("My analytical note");
        let inserted1 = db
            .upsert_note(&NoteRecord {
                note_key: "N1".to_string(),
                parent_item_key: "P1".to_string(),
                library_id: "1".to_string(),
                content_hash: hash.clone(),
                body_text: "My analytical note".to_string(),
                version: 1,
            })
            .unwrap();
        let inserted2 = db
            .upsert_note(&NoteRecord {
                note_key: "N2".to_string(),
                parent_item_key: "P1".to_string(),
                library_id: "1".to_string(),
                content_hash: hash,
                body_text: "My analytical note".to_string(),
                version: 1,
            })
            .unwrap();
        assert!(inserted1);
        assert!(!inserted2);

        let task = McpTaskRecord {
            task_id: "t-1".to_string(),
            status: "working".to_string(),
            status_message: Some("running".to_string()),
            tool_name: "sync".to_string(),
            request_json: "{}".to_string(),
            result_json: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            ttl_ms: Some(60_000),
            poll_interval_ms: Some(1_000),
        };
        db.upsert_mcp_task(&task).unwrap();
        assert_eq!(db.get_mcp_task("t-1").unwrap().unwrap().status, "working");
    }
}
