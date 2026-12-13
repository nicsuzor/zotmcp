//! Converged 10-tool MCP `2026-07-28` schemas, multi-library `AppState`, and tool dispatchers.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use opentelemetry::Context;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::{AppConfig, LibraryProfile, ZoteroMode};
use crate::db::{fold_diacritics, CollectionEntry, Database, ItemRecord};
use crate::embedder::{Embedder, Reranker};
use crate::ingest::{
    add_note, attach_pdf, extract_isbn_from_item, ingest_work, update_item, AddNoteRequest,
    AttachPdfRequest, IngestResolver, IngestServices, IngestWorkRequest, UpdateItemRequest,
};
use crate::openalex::{OpenAlexClient, OpenAlexRequest};
use crate::pdf::OcrProvider;
use crate::search::{search_library, FusionMode, SearchRequest};
use crate::sync::{
    parse_item_record, spawn_embedding_worker, sync_or_extract_attachment_fulltext, EmbeddingQueue,
};
use crate::telemetry::{TelemetryRuntime, TracedHttpClient};
use crate::vectors::VectorStore;
use crate::zotero::ZoteroClient;

const DEFAULT_READ_FULLTEXT_MAX_CHARS: usize = 12_000;
const MAX_READ_FULLTEXT_CHARS: usize = 100_000;

/// Per-library runtime state supporting multi-library profile routing.
#[derive(Clone)]
pub struct LibraryRuntime {
    pub profile: LibraryProfile,
    pub db: Database,
    pub vectors: Arc<RwLock<VectorStore>>,
    pub embed_queue: EmbeddingQueue,
    pub stream_connected: Arc<AtomicBool>,
    pub zotero: ZoteroClient,
}

/// Shared server state passed across MCP `stdio` and Streamable HTTP handlers.
#[derive(Clone)]
pub struct AppState {
    pub config: AppConfig,
    pub profile: LibraryProfile,
    pub db: Database,
    pub vectors: Arc<RwLock<VectorStore>>,
    pub embedder: Option<Arc<dyn Embedder>>,
    pub reranker: Option<Arc<dyn Reranker>>,
    pub stream_connected: Arc<AtomicBool>,
    pub telemetry: TelemetryRuntime,
    pub http: TracedHttpClient,
    pub embed_queue: EmbeddingQueue,
    pub ocr: Option<Arc<dyn OcrProvider>>,
    pub default_zotero: ZoteroClient,
    pub libraries: Arc<Mutex<BTreeMap<String, LibraryRuntime>>>,
}

impl AppState {
    /// Construct production [`AppState`] with shared HTTP client, embedding queue, and OCR provider.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: AppConfig,
        profile: LibraryProfile,
        db: Database,
        vectors: Arc<RwLock<VectorStore>>,
        embedder: Option<Arc<dyn Embedder>>,
        reranker: Option<Arc<dyn Reranker>>,
        stream_connected: Arc<AtomicBool>,
        telemetry: TelemetryRuntime,
        http: TracedHttpClient,
        embed_queue: EmbeddingQueue,
        ocr: Option<Arc<dyn OcrProvider>>,
    ) -> Self {
        let default_zotero = ZoteroClient::new(profile.clone(), http.clone());
        Self {
            config,
            profile,
            db,
            vectors,
            embedder,
            reranker,
            stream_connected,
            telemetry,
            http,
            embed_queue,
            ocr,
            default_zotero,
            libraries: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// Construct [`AppState`] for hermetic tests, spawning a local embedding worker automatically.
    #[allow(clippy::too_many_arguments)]
    pub fn for_tests(
        config: AppConfig,
        profile: LibraryProfile,
        db: Database,
        vectors: Arc<RwLock<VectorStore>>,
        embedder: Option<Arc<dyn Embedder>>,
        reranker: Option<Arc<dyn Reranker>>,
        stream_connected: Arc<AtomicBool>,
        telemetry: TelemetryRuntime,
    ) -> Self {
        let http = TracedHttpClient::new(Some(&telemetry))
            .expect("TracedHttpClient initialization must succeed in tests");
        let (embed_queue, _worker) =
            spawn_embedding_worker(db.clone(), vectors.clone(), embedder.clone());
        Self::new(
            config,
            profile,
            db,
            vectors,
            embedder,
            reranker,
            stream_connected,
            telemetry,
            http,
            embed_queue,
            None,
        )
    }

    /// Register an additional pre-built [`LibraryRuntime`] for multi-library profile routing.
    pub fn register_library(&self, runtime: LibraryRuntime) {
        if let Ok(mut guard) = self.libraries.lock() {
            guard.insert(runtime.profile.name.clone(), runtime);
        }
    }

    /// Resolve a target library profile by optional profile name, defaulting to `self.profile`.
    pub fn resolve_library(
        &self,
        library: Option<&str>,
    ) -> std::result::Result<LibraryRuntime, String> {
        let requested = library.map(str::trim).filter(|s| !s.is_empty());
        let Some(name) = requested else {
            return Ok(self.default_runtime());
        };
        if name == self.profile.name {
            return Ok(self.default_runtime());
        }

        if let Ok(guard) = self.libraries.lock() {
            if let Some(existing) = guard.get(name) {
                return Ok(existing.clone());
            }
        }

        let target_profile = self
            .config
            .profile(Some(name))
            .map_err(|e| e.to_string())?
            .clone();

        let is_memory = target_profile.db_path == Path::new(":memory:");
        let db = if !is_memory && target_profile.db_path == self.profile.db_path {
            self.db.clone()
        } else if is_memory {
            Database::open_in_memory().map_err(|e| e.to_string())?
        } else {
            Database::open(&target_profile.db_path).map_err(|e| e.to_string())?
        };

        let dim = self
            .vectors
            .read()
            .map(|g| g.dim())
            .unwrap_or(self.config.embedder.dim.max(1));
        let vec_is_memory = target_profile.vectors_path == Path::new(":memory:");
        let (vectors, embed_queue) = if !vec_is_memory
            && target_profile.vectors_path == self.profile.vectors_path
            && target_profile.db_path == self.profile.db_path
        {
            (self.vectors.clone(), self.embed_queue.clone())
        } else {
            let store = if vec_is_memory {
                VectorStore::in_memory(dim).map_err(|e| e.to_string())?
            } else {
                VectorStore::open_or_create(&target_profile.vectors_path, dim)
                    .map_err(|e| e.to_string())?
            };
            let vec_arc = Arc::new(RwLock::new(store));
            let (queue, _worker) =
                spawn_embedding_worker(db.clone(), vec_arc.clone(), self.embedder.clone());
            (vec_arc, queue)
        };

        let runtime = LibraryRuntime {
            zotero: ZoteroClient::new(target_profile.clone(), self.http.clone()),
            profile: target_profile,
            db,
            vectors,
            embed_queue,
            stream_connected: Arc::new(AtomicBool::new(false)),
        };

        if let Ok(mut guard) = self.libraries.lock() {
            guard.insert(name.to_string(), runtime.clone());
        }
        Ok(runtime)
    }

    fn default_runtime(&self) -> LibraryRuntime {
        LibraryRuntime {
            profile: self.profile.clone(),
            db: self.db.clone(),
            vectors: self.vectors.clone(),
            embed_queue: self.embed_queue.clone(),
            stream_connected: self.stream_connected.clone(),
            zotero: self.default_zotero.clone(),
        }
    }
}

/// Return the converged 10-tool MCP `2026-07-28` catalog in deterministic alphabetical order.
pub fn tool_definitions() -> Value {
    Value::Array(vec![
        def_add_note(),
        def_attach_pdf(),
        def_get_item(),
        def_ingest_work(),
        def_library_status(),
        def_list_collections(),
        def_query_openalex(),
        def_read_fulltext(),
        def_search_library(),
        def_update_item(),
    ])
}

fn ro_annotations() -> Value {
    json!({ "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false })
}

fn ro_open_annotations() -> Value {
    json!({ "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": true })
}

fn wr_closed_annotations() -> Value {
    json!({ "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false })
}

fn wr_open_annotations() -> Value {
    json!({ "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": true })
}

fn opt_str() -> Value {
    json!({ "type": ["string", "null"] })
}

fn opt_int() -> Value {
    json!({ "type": ["integer", "null"] })
}

fn str_arr() -> Value {
    json!({ "type": "array", "items": { "type": "string" } })
}

fn def_add_note() -> Value {
    json!({
        "name": "add_note",
        "description": "Attach a Markdown child note to a Zotero item (SHA-256 idempotent).",
        "annotations": wr_closed_annotations(),
        "inputSchema": {
            "type": "object",
            "properties": {
                "item_key": { "type": "string" },
                "parent_item_key": { "type": "string" },
                "content": { "type": "string", "minLength": 1 },
                "tags": str_arr(),
                "library": { "type": "string" }
            },
            "required": ["content"],
            "anyOf": [
                { "required": ["item_key"] },
                { "required": ["parent_item_key"] }
            ],
            "additionalProperties": false
        },
        "outputSchema": {
            "type": "object",
            "properties": {
                "parent_item_key": { "type": "string" },
                "note_key": { "type": "string" },
                "created": { "type": "boolean" },
                "deduplicated": { "type": "boolean" },
                "content_hash": { "type": "string" }
            },
            "required": ["parent_item_key", "note_key", "created", "deduplicated", "content_hash"],
            "additionalProperties": false
        }
    })
}

fn def_attach_pdf() -> Value {
    json!({
        "name": "attach_pdf",
        "description": "Attach and index a PDF (URL, base64, or local_path in local mode).",
        "annotations": wr_open_annotations(),
        "inputSchema": {
            "type": "object",
            "properties": {
                "item_key": { "type": "string", "minLength": 1 },
                "pdf_url": { "type": "string" },
                "local_path": { "type": "string" },
                "pdf_base64": { "type": "string" },
                "filename": { "type": "string" },
                "library": { "type": "string" }
            },
            "required": ["item_key"],
            "additionalProperties": false
        },
        "outputSchema": {
            "type": "object",
            "properties": {
                "item_key": { "type": "string" },
                "attachment_key": { "type": "string" },
                "deduplicated": { "type": "boolean" },
                "md5": { "type": "string" },
                "status": { "type": "string" },
                "indexed_pages": { "type": "integer" },
                "total_pages": { "type": "integer" },
                "indexed_chars": { "type": "integer" },
                "chunks_created": { "type": "integer" },
                "used_ocr": { "type": "boolean" }
            },
            "required": ["item_key", "attachment_key", "deduplicated", "md5", "status", "chunks_created"],
            "additionalProperties": false
        }
    })
}

fn def_get_item() -> Value {
    let input_schema = json!({
        "type": "object",
        "properties": {
            "item_key": { "type": "string" },
            "doi": { "type": "string" },
            "citation_key": { "type": "string" },
            "detail": { "type": "string", "enum": ["summary", "full"] },
            "include_notes": { "type": "boolean" },
            "citation_style": { "type": "string" },
            "library": { "type": "string" }
        },
        "additionalProperties": false
    });
    let attachment_schema = json!({
        "type": "object",
        "properties": {
            "attachment_key": { "type": "string" },
            "title": { "type": "string" },
            "content_type": opt_str(),
            "filename": opt_str(),
            "indexed_pages": { "type": "integer" },
            "total_pages": { "type": "integer" },
            "indexed_chars": { "type": "integer" },
            "fulltext_source": opt_str(),
            "open_pdf_link": { "type": "string" }
        },
        "required": ["attachment_key", "title", "indexed_pages", "total_pages", "open_pdf_link"],
        "additionalProperties": false
    });
    let note_schema = json!({
        "type": "object",
        "properties": {
            "note_key": { "type": "string" },
            "body_text": { "type": "string" },
            "version": { "type": "integer" }
        },
        "required": ["note_key", "body_text", "version"],
        "additionalProperties": false
    });
    let annotation_schema = json!({
        "type": "object",
        "properties": {
            "annotation_key": { "type": "string" },
            "attachment_key": opt_str(),
            "annotation_type": { "type": "string" },
            "text": { "type": "string" },
            "comment": { "type": "string" },
            "page_label": opt_str(),
            "color": opt_str(),
            "open_pdf_link": opt_str()
        },
        "required": ["annotation_key", "annotation_type", "text", "comment"],
        "additionalProperties": false
    });
    let mut props = serde_json::Map::new();
    for (k, v) in [
        ("item_key", json!({ "type": "string" })),
        ("library_id", json!({ "type": "string" })),
        ("item_type", json!({ "type": "string" })),
        ("title", json!({ "type": "string" })),
        ("creators", json!({ "type": "string" })),
        ("year", opt_int()),
        ("date", opt_str()),
        ("doi", opt_str()),
        ("isbn", opt_str()),
        ("citation_key", json!({ "type": "string" })),
        ("abstract_text", json!({ "type": "string" })),
        ("url", opt_str()),
        ("extra", opt_str()),
        ("bib_csl", opt_str()),
        ("citation_style", opt_str()),
        ("status", json!({ "type": "string" })),
        ("tags", str_arr()),
        ("collection_keys", str_arr()),
        ("collection_names", str_arr()),
        ("open_pdf_links", str_arr()),
        (
            "attachments",
            json!({ "type": "array", "items": attachment_schema }),
        ),
        ("notes", json!({ "type": "array", "items": note_schema })),
        (
            "annotations",
            json!({ "type": "array", "items": annotation_schema }),
        ),
        ("indexed_pages", json!({ "type": "integer" })),
        ("total_pages", json!({ "type": "integer" })),
        ("indexed_chars", json!({ "type": "integer" })),
        ("version", json!({ "type": "integer" })),
    ] {
        props.insert(k.to_string(), v);
    }
    json!({
        "name": "get_item",
        "description": "Get item metadata, CSL citation, collections, attachments, notes, and PDF links.",
        "annotations": ro_annotations(),
        "inputSchema": input_schema,
        "outputSchema": {
            "type": "object",
            "properties": Value::Object(props),
            "required": [
                "item_key", "library_id", "item_type", "title", "citation_key",
                "status", "collection_names", "attachments", "notes", "annotations", "version"
            ],
            "additionalProperties": false
        }
    })
}

fn def_ingest_work() -> Value {
    json!({
        "name": "ingest_work",
        "description": "Resolve metadata across catalogues, deduplicate, fetch OA PDF, and index locally.",
        "annotations": wr_open_annotations(),
        "inputSchema": {
            "type": "object",
            "properties": {
                "query": { "type": "string" },
                "doi": { "type": "string" },
                "isbn": { "type": "string" },
                "arxiv_id": { "type": "string" },
                "url": { "type": "string" },
                "title": { "type": "string" },
                "authors": str_arr(),
                "year": { "type": "integer" },
                "item_type": { "type": "string" },
                "pdf_url": { "type": "string" },
                "collection_keys": str_arr(),
                "tags": str_arr(),
                "skip_pdf": { "type": "boolean" },
                "library": { "type": "string" }
            },
            "additionalProperties": false
        },
        "outputSchema": {
            "type": "object",
            "properties": {
                "item_key": { "type": "string" },
                "citation_key": { "type": "string" },
                "status": { "type": "string" },
                "deduplicated": { "type": "boolean" },
                "attachment_key": opt_str(),
                "title": { "type": "string" },
                "doi": opt_str(),
                "isbn": opt_str(),
                "date": opt_str(),
                "extra": opt_str(),
                "collections": str_arr(),
                "tags": str_arr(),
                "publisher_url": opt_str(),
                "libkey_url": opt_str(),
                "sources_matched": str_arr(),
                "pdf_attempts": str_arr()
            },
            "required": ["item_key", "citation_key", "status", "deduplicated", "title", "collections", "tags"],
            "additionalProperties": false
        }
    })
}

fn def_library_status() -> Value {
    json!({
        "name": "library_status",
        "description": "Return SQLite counts, item types, sync version, vector stats, and embed queue depth.",
        "annotations": ro_annotations(),
        "inputSchema": {
            "type": "object",
            "properties": {
                "library": { "type": "string" }
            },
            "additionalProperties": false
        },
        "outputSchema": {
            "type": "object",
            "properties": {
                "version": { "type": "string" },
                "profile": { "type": "string" },
                "profiles": str_arr(),
                "mode": { "type": "string" },
                "library_id": { "type": "string" },
                "library_version": { "type": "integer" },
                "server_id": opt_str(),
                "stream_connected": { "type": "boolean" },
                "pending_embed_jobs": { "type": "integer" },
                "total_items": { "type": "integer" },
                "indexed_fulltext_items": { "type": "integer" },
                "partial_stub_items": { "type": "integer" },
                "total_chunks": { "type": "integer" },
                "collection_count": { "type": "integer" },
                "vector_count": { "type": "integer" },
                "vector_dim": { "type": "integer" },
                "item_types": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "item_type": { "type": "string" },
                            "count": { "type": "integer" }
                        },
                        "required": ["item_type", "count"],
                        "additionalProperties": false
                    }
                },
                "embedder_configured": { "type": "boolean" },
                "reranker_configured": { "type": "boolean" }
            },
            "required": [
                "version", "profile", "mode", "library_id", "library_version",
                "stream_connected", "pending_embed_jobs", "total_items",
                "indexed_fulltext_items", "partial_stub_items", "total_chunks", "item_types"
            ],
            "additionalProperties": false
        }
    })
}

fn def_list_collections() -> Value {
    json!({
        "name": "list_collections",
        "description": "Browse Zotero collections in tree or flat view with counts and import filtering.",
        "annotations": ro_annotations(),
        "inputSchema": {
            "type": "object",
            "properties": {
                "view": { "type": "string", "enum": ["tree", "flat"] },
                "query": { "type": "string" },
                "parent_key": { "type": "string" },
                "exclude_imports": { "type": "boolean" },
                "include_counts": { "type": "boolean" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500 },
                "offset": { "type": "integer", "minimum": 0 },
                "library": { "type": "string" }
            },
            "additionalProperties": false
        },
        "outputSchema": {
            "type": "object",
            "$defs": {
                "CollectionNode": {
                    "type": "object",
                    "properties": {
                        "collection_key": { "type": "string" },
                        "name": { "type": "string" },
                        "parent_key": opt_str(),
                        "item_count": opt_int(),
                        "children": {
                            "type": "array",
                            "items": { "$ref": "#/$defs/CollectionNode" }
                        }
                    },
                    "required": ["collection_key", "name", "parent_key", "item_count", "children"],
                    "additionalProperties": false
                }
            },
            "properties": {
                "library_id": { "type": "string" },
                "view": { "type": "string", "enum": ["tree", "flat"] },
                "total_count": { "type": "integer" },
                "collections": {
                    "type": "array",
                    "items": { "$ref": "#/$defs/CollectionNode" }
                }
            },
            "required": ["library_id", "view", "total_count", "collections"],
            "additionalProperties": false
        }
    })
}

fn def_query_openalex() -> Value {
    json!({
        "name": "query_openalex",
        "description": "Query OpenAlex works, citations, references, and author publications.",
        "annotations": ro_open_annotations(),
        "inputSchema": {
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["search", "work", "citations", "references", "author"]
                },
                "query": { "type": "string" },
                "work_id": { "type": "string" },
                "doi": { "type": "string" },
                "author_id": { "type": "string" },
                "year_from": { "type": "integer" },
                "year_to": { "type": "integer" },
                "open_access_only": { "type": "boolean" },
                "sort": { "type": "string" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
                "offset": { "type": "integer", "minimum": 0 },
                "include_abstract": { "type": "boolean" }
            },
            "additionalProperties": false
        },
        "outputSchema": {
            "type": "object",
            "properties": {
                "action": { "type": "string" },
                "resolved_id": { "type": "string" },
                "total_count": { "type": "integer" },
                "offset": { "type": "integer" },
                "limit": { "type": "integer" },
                "dedup_collapsed": { "type": "integer" },
                "truncated": { "type": "boolean" },
                "works": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": { "type": "string" },
                            "doi": { "type": "string" },
                            "title": { "type": "string" },
                            "authors": str_arr(),
                            "year": { "type": "integer" },
                            "venue": { "type": "string" },
                            "biblio": {
                                "type": "object",
                                "properties": {
                                    "volume": { "type": "string" },
                                    "issue": { "type": "string" },
                                    "pages": { "type": "string" }
                                },
                                "additionalProperties": false
                            },
                            "cited_by_count": { "type": "integer" },
                            "is_oa": { "type": "boolean" },
                            "oa_url": { "type": "string" },
                            "abstract_text": { "type": "string" }
                        },
                        "required": ["id"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["action", "total_count", "offset", "limit", "dedup_collapsed", "works"],
            "additionalProperties": false
        }
    })
}

fn def_read_fulltext() -> Value {
    json!({
        "name": "read_fulltext",
        "description": "Read or grep paginated fulltext by item_key or attachment_key, extracting on demand.",
        "annotations": ro_annotations(),
        "inputSchema": {
            "type": "object",
            "properties": {
                "item_key": { "type": "string" },
                "attachment_key": { "type": "string" },
                "status_only": { "type": "boolean" },
                "page_start": { "type": "integer", "minimum": 1 },
                "page_end": { "type": "integer", "minimum": 1 },
                "offset": { "type": "integer", "minimum": 0 },
                "max_chars": { "type": "integer", "minimum": 1, "maximum": 100000 },
                "grep": { "type": "string" },
                "library": { "type": "string" }
            },
            "additionalProperties": false
        },
        "outputSchema": {
            "type": "object",
            "properties": {
                "item_key": { "type": "string" },
                "attachment_key": opt_str(),
                "status": { "type": "string" },
                "indexed_pages": { "type": "integer" },
                "total_pages": { "type": "integer" },
                "indexed_chars": { "type": "integer" },
                "source": opt_str(),
                "total_chars": { "type": "integer" },
                "offset": { "type": "integer" },
                "returned_chars": { "type": "integer" },
                "has_more": { "type": "boolean" },
                "next_offset": opt_int(),
                "pages_returned": { "type": "array", "items": { "type": "integer" } },
                "open_pdf_link": opt_str(),
                "text": opt_str(),
                "matches": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "page": { "type": "integer" },
                            "text": { "type": "string" },
                            "open_pdf_link": { "type": "string" }
                        },
                        "required": ["page", "text", "open_pdf_link"],
                        "additionalProperties": false
                    }
                }
            },
            "required": [
                "item_key", "status", "indexed_pages", "total_pages",
                "has_more", "pages_returned", "matches"
            ],
            "additionalProperties": false
        }
    })
}

fn def_search_library() -> Value {
    json!({
        "name": "search_library",
        "description": "3-arm hybrid search (SQL, FTS5 BM25, SQ8 vectors) across the synced library.",
        "annotations": ro_annotations(),
        "inputSchema": {
            "type": "object",
            "properties": {
                "query": { "type": "string" },
                "mode": {
                    "type": "string",
                    "enum": ["hybrid", "semantic", "lexical", "metadata", "rrf", "tm2c2"]
                },
                "author": { "type": "string" },
                "title": { "type": "string" },
                "doi": { "type": "string" },
                "citation_key": { "type": "string" },
                "collection_key": { "type": "string" },
                "recursive_collections": { "type": "boolean" },
                "tags": str_arr(),
                "item_type": { "type": "string" },
                "year_from": { "type": "integer" },
                "year_to": { "type": "integer" },
                "similar_to_key": { "type": "string" },
                "include_snippets": { "type": "boolean" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 100 },
                "offset": { "type": "integer", "minimum": 0 },
                "library": { "type": "string" }
            },
            "additionalProperties": false
        },
        "outputSchema": {
            "type": "object",
            "properties": {
                "hits": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "item_key": { "type": "string" },
                            "citation_key": { "type": "string" },
                            "doi": opt_str(),
                            "title": { "type": "string" },
                            "creators": { "type": "string" },
                            "year": opt_int(),
                            "item_type": { "type": "string" },
                            "score": { "type": "number" },
                            "matched_arms": str_arr(),
                            "snippet": opt_str(),
                            "page_num": opt_int(),
                            "section": opt_str(),
                            "deep_link": opt_str(),
                            "bib_csl": opt_str()
                        },
                        "required": [
                            "item_key", "citation_key", "title", "creators",
                            "item_type", "score", "matched_arms"
                        ],
                        "additionalProperties": false
                    }
                },
                "total_matched": { "type": "integer" },
                "reranker_degraded": { "type": "boolean" },
                "embedder_degraded": { "type": "boolean" },
                "fusion": {
                    "type": "object",
                    "properties": {
                        "mode": { "type": "string", "enum": ["rrf", "tm2c2"] },
                        "k": { "type": "number" },
                        "alpha": { "type": "number" }
                    },
                    "required": ["mode"],
                    "additionalProperties": false
                }
            },
            "required": ["hits", "total_matched", "reranker_degraded", "embedder_degraded", "fusion"],
            "additionalProperties": false
        }
    })
}

fn def_update_item() -> Value {
    json!({
        "name": "update_item",
        "description": "Non-destructively patch metadata fields, tags, and collections using single-RTT CAS.",
        "annotations": wr_closed_annotations(),
        "inputSchema": {
            "type": "object",
            "properties": {
                "item_key": { "type": "string", "minLength": 1 },
                "expected_version": { "type": "integer", "minimum": 0 },
                "fields": { "type": "object", "additionalProperties": true },
                "add_tags": str_arr(),
                "remove_tags": str_arr(),
                "add_collections": str_arr(),
                "remove_collections": str_arr(),
                "library": { "type": "string" }
            },
            "required": ["item_key"],
            "additionalProperties": false
        },
        "outputSchema": {
            "type": "object",
            "properties": {
                "item_key": { "type": "string" },
                "updated": { "type": "boolean" },
                "version": { "type": "integer" },
                "tags": str_arr(),
                "collections": str_arr()
            },
            "required": ["item_key", "updated", "version", "tags", "collections"],
            "additionalProperties": false
        }
    })
}

/// Execute an MCP tool call and return `(json_payload, is_error)`-ready Result for OTel/MCP wrapping.
pub async fn dispatch_tool(
    state: &AppState,
    tool_name: &str,
    arguments: &Value,
    cx: &Context,
) -> std::result::Result<Value, String> {
    match tool_name {
        "add_note" => handle_add_note(state, arguments, cx).await,
        "attach_pdf" => handle_attach_pdf(state, arguments, cx).await,
        "get_item" => handle_get_item(state, arguments, cx).await,
        "ingest_work" => handle_ingest_work(state, arguments, cx).await,
        "library_status" => handle_library_status(state, arguments),
        "list_collections" => handle_list_collections(state, arguments),
        "query_openalex" => handle_query_openalex(state, arguments, cx).await,
        "read_fulltext" => handle_read_fulltext(state, arguments, cx).await,
        "search_library" => handle_search_library(state, arguments, cx).await,
        "update_item" => handle_update_item(state, arguments, cx).await,
        other => Err(format!("unknown tool '{other}'")),
    }
}

#[derive(Debug, Deserialize)]
struct LibraryStatusArgs {
    library: Option<String>,
}

fn handle_library_status(
    state: &AppState,
    arguments: &Value,
) -> std::result::Result<Value, String> {
    let args: LibraryStatusArgs = serde_json::from_value(arguments.clone())
        .map_err(|e| format!("invalid library_status arguments: {e}"))?;
    let lib_rt = state.resolve_library(args.library.as_deref())?;
    let status = lib_rt
        .db
        .library_detailed_status(&lib_rt.profile.library_id)
        .map_err(|e| e.to_string())?;
    let (vector_count, vector_dim) = {
        let guard = lib_rt
            .vectors
            .read()
            .map_err(|_| "vector store rwlock poisoned".to_string())?;
        (guard.len(), guard.dim())
    };
    let profiles: Vec<String> = state.config.profiles.keys().cloned().collect();
    Ok(json!({
        "version": crate::version(),
        "profile": lib_rt.profile.name,
        "profiles": profiles,
        "mode": lib_rt.profile.mode,
        "library_id": lib_rt.profile.library_id,
        "library_version": status.library_version,
        "server_id": status.server_id,
        "stream_connected": lib_rt.stream_connected.load(Ordering::SeqCst),
        "pending_embed_jobs": lib_rt.embed_queue.pending_jobs(),
        "total_items": status.total_items,
        "indexed_fulltext_items": status.indexed_fulltext_items,
        "partial_stub_items": status.partial_stub_items,
        "total_chunks": status.total_chunks,
        "collection_count": status.collection_count,
        "vector_count": vector_count,
        "vector_dim": vector_dim,
        "item_types": status.item_types,
        "embedder_configured": state.embedder.is_some(),
        "reranker_configured": state.reranker.is_some(),
    }))
}

#[derive(Debug, Deserialize)]
struct SearchToolArgs {
    query: Option<String>,
    mode: Option<String>,
    author: Option<String>,
    title: Option<String>,
    doi: Option<String>,
    citation_key: Option<String>,
    collection_key: Option<String>,
    recursive_collections: Option<bool>,
    tags: Option<Vec<String>>,
    item_type: Option<String>,
    year_from: Option<i32>,
    year_to: Option<i32>,
    similar_to_key: Option<String>,
    include_snippets: Option<bool>,
    limit: Option<usize>,
    offset: Option<usize>,
    library: Option<String>,
}

async fn handle_search_library(
    state: &AppState,
    arguments: &Value,
    cx: &Context,
) -> std::result::Result<Value, String> {
    let args: SearchToolArgs = serde_json::from_value(arguments.clone())
        .map_err(|e| format!("invalid search_library arguments: {e}"))?;
    let lib_rt = state.resolve_library(args.library.as_deref())?;
    let req = SearchRequest {
        query: args.query,
        library_id: Some(lib_rt.profile.library_id.clone()),
        doi: args.doi,
        citation_key: args.citation_key,
        citation_keys: None,
        collection_key: args.collection_key,
        recursive_collections: args.recursive_collections,
        tags: args.tags,
        item_type: args.item_type,
        year_from: args.year_from,
        year_to: args.year_to,
        author: args.author,
        title: args.title,
        similar_to_key: args.similar_to_key,
        mode: args.mode,
        fusion: FusionMode::default(),
        include_snippets: args.include_snippets,
        limit: Some(args.limit.unwrap_or(15)),
        offset: args.offset,
        rerank: None,
    };
    let resp = search_library(
        &lib_rt.db,
        &lib_rt.vectors,
        state.embedder.as_ref(),
        state.reranker.as_ref(),
        &req,
        cx,
    )
    .await
    .map_err(|e| e.to_string())?;
    serde_json::to_value(&resp).map_err(|e| e.to_string())
}

#[derive(Debug, Deserialize)]
struct GetItemArgs {
    item_key: Option<String>,
    doi: Option<String>,
    citation_key: Option<String>,
    detail: Option<String>,
    include_notes: Option<bool>,
    citation_style: Option<String>,
    library: Option<String>,
}

async fn handle_get_item(
    state: &AppState,
    arguments: &Value,
    cx: &Context,
) -> std::result::Result<Value, String> {
    let args: GetItemArgs = serde_json::from_value(arguments.clone())
        .map_err(|e| format!("invalid get_item arguments: {e}"))?;

    let has_id = [
        args.item_key.as_deref(),
        args.doi.as_deref(),
        args.citation_key.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(|s| !s.trim().is_empty());
    if !has_id {
        return Err("get_item requires one of 'item_key', 'doi', or 'citation_key'".to_string());
    }

    let detail = args
        .detail
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("full");
    if !matches!(detail, "summary" | "full") {
        return Err(format!(
            "invalid detail '{detail}'; expected 'summary' or 'full'"
        ));
    }

    let lib_rt = state.resolve_library(args.library.as_deref())?;
    let item = lib_rt
        .db
        .find_item_by_identifier(
            &lib_rt.profile.library_id,
            args.item_key.as_deref(),
            args.doi.as_deref(),
            args.citation_key.as_deref(),
        )
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("item not found in library '{}'", lib_rt.profile.name))?;

    let style_clean = args
        .citation_style
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let bib_csl = if let Some(ref style) = style_clean {
        if lib_rt.profile.mode != ZoteroMode::Offline {
            match lib_rt
                .zotero
                .get_item_with_bib(&item.item_key, Some(style), cx)
                .await
            {
                Ok(Some(val)) => extract_bib_field(&val).or_else(|| item.bib_csl.clone()),
                Ok(None) => item.bib_csl.clone(),
                Err(e) => return Err(e.to_string()),
            }
        } else {
            item.bib_csl.clone()
        }
    } else {
        item.bib_csl.clone()
    };

    let collection_names = lib_rt
        .db
        .get_item_collection_names(&lib_rt.profile.library_id, &item.item_key)
        .map_err(|e| e.to_string())?;
    let child_atts = lib_rt
        .db
        .get_child_attachments(&lib_rt.profile.library_id, &item.item_key)
        .map_err(|e| e.to_string())?;
    let fulltexts = lib_rt
        .db
        .get_fulltext_for_parent(&item.item_key)
        .map_err(|e| e.to_string())?;
    let ft_map: HashMap<String, _> = fulltexts
        .into_iter()
        .map(|ft| (ft.attachment_key.clone(), ft))
        .collect();

    let mut attachments_out = Vec::with_capacity(child_atts.len());
    let mut open_pdf_links = Vec::new();
    let mut seen_att_keys = HashSet::new();

    for att in child_atts {
        seen_att_keys.insert(att.item_key.clone());
        let (content_type, filename) = extract_safe_attachment_meta(&att.raw_json);
        let ft_opt = ft_map.get(&att.item_key);
        let indexed_pages = ft_opt.map(|f| f.indexed_pages).unwrap_or(att.indexed_pages);
        let total_pages = ft_opt.map(|f| f.total_pages).unwrap_or(att.total_pages);
        let indexed_chars = ft_opt.map(|f| f.indexed_chars).unwrap_or(att.indexed_chars);
        let fulltext_source = ft_opt.map(|f| f.source.clone());
        let open_pdf_link = format!("zotero://open-pdf/library/items/{}?page=1", att.item_key);
        if is_pdf_meta(content_type.as_deref(), filename.as_deref(), &att.title) || ft_opt.is_some()
        {
            open_pdf_links.push(open_pdf_link.clone());
        }
        attachments_out.push(json!({
            "attachment_key": att.item_key,
            "title": att.title,
            "content_type": content_type,
            "filename": filename,
            "indexed_pages": indexed_pages,
            "total_pages": total_pages,
            "indexed_chars": indexed_chars,
            "fulltext_source": fulltext_source,
            "open_pdf_link": open_pdf_link,
        }));
    }
    for (att_key, ft) in ft_map {
        if !seen_att_keys.contains(&att_key) {
            let link = format!("zotero://open-pdf/library/items/{att_key}?page=1");
            open_pdf_links.push(link.clone());
            attachments_out.push(json!({
                "attachment_key": att_key,
                "title": "attachment.pdf",
                "content_type": "application/pdf",
                "filename": Value::Null,
                "indexed_pages": ft.indexed_pages,
                "total_pages": ft.total_pages,
                "indexed_chars": ft.indexed_chars,
                "fulltext_source": ft.source,
                "open_pdf_link": link,
            }));
        }
    }

    let include_notes = args.include_notes.unwrap_or(detail != "summary");
    let (notes_out, anns_out) = if include_notes {
        let na = lib_rt
            .db
            .get_item_notes_and_annotations(&lib_rt.profile.library_id, &item.item_key)
            .map_err(|e| e.to_string())?;
        let notes: Vec<Value> = na
            .notes
            .into_iter()
            .map(|n| {
                json!({
                    "note_key": n.note_key,
                    "body_text": n.body_text,
                    "version": n.version,
                })
            })
            .collect();
        let anns: Vec<Value> =
            na.annotations
                .into_iter()
                .map(|a| {
                    let page_param = a
                        .page_label
                        .as_deref()
                        .and_then(|p| p.trim().parse::<u32>().ok())
                        .unwrap_or(1);
                    let link = a.attachment_key.as_deref().map(|ak| {
                        format!("zotero://open-pdf/library/items/{ak}?page={page_param}")
                    });
                    json!({
                        "annotation_key": a.annotation_key,
                        "attachment_key": a.attachment_key,
                        "annotation_type": a.annotation_type,
                        "text": a.text,
                        "comment": a.comment,
                        "page_label": a.page_label,
                        "color": a.color,
                        "open_pdf_link": link,
                    })
                })
                .collect();
        (notes, anns)
    } else {
        (Vec::new(), Vec::new())
    };

    let isbn = extract_isbn_from_item(&item);
    let abstract_text = if detail == "summary" {
        truncate_with_ellipsis(&item.abstract_text, 500)
    } else {
        item.abstract_text.clone()
    };
    let extra = if detail == "summary" {
        None
    } else {
        item.extra.clone()
    };

    Ok(json!({
        "item_key": item.item_key,
        "library_id": item.library_id,
        "item_type": item.item_type,
        "title": item.title,
        "creators": item.creators,
        "year": item.year,
        "date": item.date_raw,
        "doi": item.doi,
        "isbn": isbn,
        "citation_key": item.citation_key,
        "abstract_text": abstract_text,
        "url": item.url,
        "extra": extra,
        "bib_csl": bib_csl,
        "citation_style": style_clean,
        "status": item.status,
        "tags": item.tags,
        "collection_keys": item.collections,
        "collection_names": collection_names,
        "open_pdf_links": open_pdf_links,
        "attachments": attachments_out,
        "notes": notes_out,
        "annotations": anns_out,
        "indexed_pages": item.indexed_pages,
        "total_pages": item.total_pages,
        "indexed_chars": item.indexed_chars,
        "version": item.version,
    }))
}

#[derive(Debug, Deserialize)]
struct ReadFulltextArgs {
    item_key: Option<String>,
    attachment_key: Option<String>,
    status_only: Option<bool>,
    page_start: Option<u32>,
    page_end: Option<u32>,
    offset: Option<usize>,
    max_chars: Option<usize>,
    grep: Option<String>,
    library: Option<String>,
}

async fn handle_read_fulltext(
    state: &AppState,
    arguments: &Value,
    cx: &Context,
) -> std::result::Result<Value, String> {
    let args: ReadFulltextArgs = serde_json::from_value(arguments.clone())
        .map_err(|e| format!("invalid read_fulltext arguments: {e}"))?;

    let item_key_arg = args
        .item_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let att_key_arg = args
        .attachment_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if item_key_arg.is_none() && att_key_arg.is_none() {
        return Err("read_fulltext requires 'item_key' or 'attachment_key'".to_string());
    }
    if let (Some(ps), Some(pe)) = (args.page_start, args.page_end) {
        if ps > pe {
            return Err(format!("page_start ({ps}) cannot exceed page_end ({pe})"));
        }
    }

    let status_only = args.status_only.unwrap_or(false);
    let offset = args.offset.unwrap_or(0);
    let max_chars = args
        .max_chars
        .unwrap_or(DEFAULT_READ_FULLTEXT_MAX_CHARS)
        .clamp(1, MAX_READ_FULLTEXT_CHARS);

    let lib_rt = state.resolve_library(args.library.as_deref())?;
    let lib_id = lib_rt.profile.library_id.clone();

    let (parent_key, att_key_opt, att_version) = if let Some(att_k) = att_key_arg {
        let mut att_item = lib_rt.db.get_item(att_k).map_err(|e| e.to_string())?;
        if let Some(ref it) = att_item {
            if it.library_id != lib_id {
                att_item = None;
            }
        }
        let ft_existing = lib_rt.db.get_fulltext(att_k).map_err(|e| e.to_string())?;
        if att_item.is_none() && ft_existing.is_none() {
            if lib_rt.profile.mode != ZoteroMode::Offline {
                if let Some(raw) = lib_rt
                    .zotero
                    .get_item_with_bib(att_k, None, cx)
                    .await
                    .map_err(|e| e.to_string())?
                {
                    if let Some(rec) = parse_item_record(&raw, &lib_id) {
                        lib_rt.db.upsert_item(&rec).map_err(|e| e.to_string())?;
                        att_item = Some(rec);
                    }
                }
            }
            if att_item.is_none() {
                return Err(format!(
                    "attachment '{att_k}' not found in library '{}'",
                    lib_rt.profile.name
                ));
            }
        }
        let parent = att_item
            .as_ref()
            .and_then(|i| i.parent_item_key.clone())
            .or_else(|| ft_existing.as_ref().and_then(|f| f.parent_item_key.clone()))
            .unwrap_or_else(|| att_k.to_string());
        let ver = att_item
            .as_ref()
            .map(|i| i.version)
            .or_else(|| ft_existing.as_ref().map(|f| f.version))
            .unwrap_or(0);
        (parent, Some(att_k.to_string()), ver)
    } else {
        let key = item_key_arg.unwrap();
        let found = lib_rt
            .db
            .find_item_by_identifier(&lib_id, Some(key), None, Some(key))
            .map_err(|e| e.to_string())?
            .ok_or_else(|| {
                format!(
                    "item '{key}' not found in library '{}'",
                    lib_rt.profile.name
                )
            })?;

        if found.item_type == "attachment" {
            let parent = found
                .parent_item_key
                .clone()
                .unwrap_or_else(|| found.item_key.clone());
            (parent, Some(found.item_key), found.version)
        } else {
            let child_atts = lib_rt
                .db
                .get_child_attachments(&lib_id, &found.item_key)
                .map_err(|e| e.to_string())?;
            let fts = lib_rt
                .db
                .get_fulltext_for_parent(&found.item_key)
                .map_err(|e| e.to_string())?;
            let chosen = pick_primary_attachment(&child_atts, &fts);
            match chosen {
                Some((ak, ver)) => (found.item_key, Some(ak), ver),
                None => {
                    if status_only {
                        return Ok(json!({
                            "item_key": found.item_key,
                            "attachment_key": Value::Null,
                            "status": "missing",
                            "indexed_pages": 0,
                            "total_pages": 0,
                            "indexed_chars": 0,
                            "source": Value::Null,
                            "total_chars": 0,
                            "offset": 0,
                            "returned_chars": 0,
                            "has_more": false,
                            "next_offset": Value::Null,
                            "pages_returned": [],
                            "open_pdf_link": Value::Null,
                            "text": Value::Null,
                            "matches": [],
                        }));
                    }
                    return Err(format!(
                        "item '{}' has no PDF attachment or fulltext",
                        found.item_key
                    ));
                }
            }
        }
    };

    let att_key = att_key_opt.expect("attachment key resolved above");
    let mut ft_opt = lib_rt
        .db
        .get_fulltext(&att_key)
        .map_err(|e| e.to_string())?;

    let needs_hydration = ft_opt.as_ref().is_none_or(|ft| {
        ft.pages.is_empty() || (ft.total_pages > 0 && ft.indexed_pages < ft.total_pages)
    });

    if !status_only && needs_hydration && lib_rt.profile.mode != ZoteroMode::Offline {
        if let Some(outcome) = sync_or_extract_attachment_fulltext(
            &lib_rt.zotero,
            &lib_rt.db,
            &lib_rt.vectors,
            &lib_rt.embed_queue,
            state.ocr.as_deref(),
            &att_key,
            Some(&parent_key),
            &lib_id,
            att_version,
            cx,
        )
        .await
        .map_err(|e| e.to_string())?
        {
            if outcome.record.indexed_pages > 0 {
                let _ = lib_rt.db.update_item_status_and_counts(
                    &parent_key,
                    "complete",
                    outcome.record.indexed_pages,
                    outcome.record.total_pages,
                    outcome.record.indexed_chars,
                );
            }
            ft_opt = Some(outcome.record);
        }
    }

    if status_only {
        return Ok(match ft_opt {
            Some(ft) => {
                let st = if ft.total_pages > 0 && ft.indexed_pages < ft.total_pages {
                    "partial"
                } else {
                    "complete"
                };
                json!({
                    "item_key": parent_key,
                    "attachment_key": att_key,
                    "status": st,
                    "indexed_pages": ft.indexed_pages,
                    "total_pages": ft.total_pages,
                    "indexed_chars": ft.indexed_chars,
                    "source": ft.source,
                    "total_chars": ft.indexed_chars,
                    "offset": 0,
                    "returned_chars": 0,
                    "has_more": false,
                    "next_offset": Value::Null,
                    "pages_returned": [],
                    "open_pdf_link": format!("zotero://open-pdf/library/items/{att_key}?page=1"),
                    "text": Value::Null,
                    "matches": [],
                })
            }
            None => json!({
                "item_key": parent_key,
                "attachment_key": att_key,
                "status": "missing",
                "indexed_pages": 0,
                "total_pages": 0,
                "indexed_chars": 0,
                "source": Value::Null,
                "total_chars": 0,
                "offset": 0,
                "returned_chars": 0,
                "has_more": false,
                "next_offset": Value::Null,
                "pages_returned": [],
                "open_pdf_link": format!("zotero://open-pdf/library/items/{att_key}?page=1"),
                "text": Value::Null,
                "matches": [],
            }),
        });
    }

    let ft = ft_opt.ok_or_else(|| format!("fulltext not available for attachment '{att_key}'"))?;

    let filtered_pages: Vec<(u32, String)> = ft
        .pages
        .iter()
        .filter(|(p, _)| args.page_start.is_none_or(|s| *p >= s))
        .filter(|(p, _)| args.page_end.is_none_or(|e| *p <= e))
        .cloned()
        .collect();

    let ft_status = if ft.total_pages > 0 && ft.indexed_pages < ft.total_pages {
        "partial"
    } else {
        "complete"
    };

    if let Some(needle) = args
        .grep
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let needle_folded = fold_diacritics(needle);
        let needle_lower = needle.to_ascii_lowercase();
        let mut all_matches: Vec<(u32, String)> = Vec::new();
        for (page_num, page_text) in &filtered_pages {
            for passage in extract_matching_passages(page_text, &needle_lower, &needle_folded) {
                all_matches.push((*page_num, passage));
            }
        }

        let mut matches_json = Vec::new();
        let mut pages_returned = Vec::new();
        let mut seen_pages = HashSet::new();
        let mut used_chars = 0usize;
        let mut has_more = false;
        let mut next_offset: Option<usize> = None;

        for (idx, (page_num, passage)) in all_matches.iter().enumerate().skip(offset) {
            let p_len = passage.chars().count();
            if !matches_json.is_empty() && used_chars + p_len > max_chars {
                has_more = true;
                next_offset = Some(idx);
                break;
            }
            used_chars += p_len;
            if seen_pages.insert(*page_num) {
                pages_returned.push(*page_num);
            }
            matches_json.push(json!({
                "page": page_num,
                "text": passage,
                "open_pdf_link": format!("zotero://open-pdf/library/items/{att_key}?page={page_num}"),
            }));
        }

        let first_page = pages_returned.first().copied().unwrap_or(1);
        return Ok(json!({
            "item_key": parent_key,
            "attachment_key": att_key,
            "status": ft_status,
            "indexed_pages": ft.indexed_pages,
            "total_pages": ft.total_pages,
            "indexed_chars": ft.indexed_chars,
            "source": ft.source,
            "total_chars": used_chars,
            "offset": offset,
            "returned_chars": used_chars,
            "has_more": has_more,
            "next_offset": next_offset,
            "pages_returned": pages_returned,
            "open_pdf_link": format!("zotero://open-pdf/library/items/{att_key}?page={first_page}"),
            "text": Value::Null,
            "matches": matches_json,
        }));
    }

    let mut formatted_segments = Vec::with_capacity(filtered_pages.len());
    let mut page_spans: Vec<(u32, usize, usize)> = Vec::with_capacity(filtered_pages.len());
    let mut cursor = 0usize;
    for (idx, (page_num, page_text)) in filtered_pages.iter().enumerate() {
        let block = format!("[Page {page_num}]\n{}", page_text.trim());
        let sep_len = if idx > 0 { 2 } else { 0 };
        let start = cursor + sep_len;
        let block_len = block.chars().count();
        let end = start + block_len;
        page_spans.push((*page_num, start, end));
        cursor = end;
        formatted_segments.push(block);
    }

    let combined = formatted_segments.join("\n\n");
    let total_chars = combined.chars().count();
    let slice: String = combined.chars().skip(offset).take(max_chars).collect();
    let returned_chars = slice.chars().count();
    let slice_end = offset + returned_chars;
    let has_more = slice_end < total_chars;
    let next_offset = if has_more { Some(slice_end) } else { None };

    let pages_returned: Vec<u32> = page_spans
        .into_iter()
        .filter(|(_, s, e)| *e > offset && *s < slice_end)
        .map(|(p, _, _)| p)
        .collect();
    let first_page = pages_returned
        .first()
        .copied()
        .or_else(|| filtered_pages.first().map(|(p, _)| *p))
        .unwrap_or(1);

    Ok(json!({
        "item_key": parent_key,
        "attachment_key": att_key,
        "status": ft_status,
        "indexed_pages": ft.indexed_pages,
        "total_pages": ft.total_pages,
        "indexed_chars": ft.indexed_chars,
        "source": ft.source,
        "total_chars": total_chars,
        "offset": offset,
        "returned_chars": returned_chars,
        "has_more": has_more,
        "next_offset": next_offset,
        "pages_returned": pages_returned,
        "open_pdf_link": format!("zotero://open-pdf/library/items/{att_key}?page={first_page}"),
        "text": slice,
        "matches": [],
    }))
}

#[derive(Debug, Deserialize)]
struct ListCollectionsArgs {
    view: Option<String>,
    query: Option<String>,
    parent_key: Option<String>,
    exclude_imports: Option<bool>,
    include_counts: Option<bool>,
    limit: Option<usize>,
    offset: Option<usize>,
    library: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct CollectionTreeNode {
    collection_key: String,
    name: String,
    parent_key: Option<String>,
    item_count: Option<u64>,
    children: Vec<CollectionTreeNode>,
}

fn handle_list_collections(
    state: &AppState,
    arguments: &Value,
) -> std::result::Result<Value, String> {
    let args: ListCollectionsArgs = serde_json::from_value(arguments.clone())
        .map_err(|e| format!("invalid list_collections arguments: {e}"))?;
    let view = args
        .view
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("tree");
    if !matches!(view, "tree" | "flat") {
        return Err(format!("invalid view '{view}'; expected 'tree' or 'flat'"));
    }

    let exclude_imports = args.exclude_imports.unwrap_or(true);
    let include_counts = args.include_counts.unwrap_or(true);
    let limit = args.limit.unwrap_or(200).clamp(1, 500);
    let offset = args.offset.unwrap_or(0);
    let lib_rt = state.resolve_library(args.library.as_deref())?;

    if view == "flat" {
        let all = lib_rt
            .db
            .list_collections_browser(
                &lib_rt.profile.library_id,
                args.query.as_deref(),
                args.parent_key.as_deref(),
                exclude_imports,
                include_counts,
            )
            .map_err(|e| e.to_string())?;
        let total_count = all.len();
        let nodes: Vec<CollectionTreeNode> = all
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|c| CollectionTreeNode {
                collection_key: c.collection_key,
                name: c.name,
                parent_key: c.parent_key,
                item_count: c.item_count,
                children: Vec::new(),
            })
            .collect();
        return Ok(json!({
            "library_id": lib_rt.profile.library_id,
            "view": "flat",
            "total_count": total_count,
            "collections": nodes,
        }));
    }

    // Hierarchical tree view
    let all_visible = lib_rt
        .db
        .list_collections_browser(
            &lib_rt.profile.library_id,
            None,
            None,
            exclude_imports,
            include_counts,
        )
        .map_err(|e| e.to_string())?;

    let q_folded = args
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(fold_diacritics);

    let filtered: Vec<CollectionEntry> = if let Some(ref fq) = q_folded {
        all_visible
            .into_iter()
            .filter(|c| {
                fold_diacritics(&c.name).contains(fq.as_str())
                    || c.collection_key.to_ascii_lowercase().contains(fq.as_str())
            })
            .collect()
    } else {
        all_visible
    };

    let total_count = filtered.len();
    let visible_keys: HashSet<String> = filtered.iter().map(|c| c.collection_key.clone()).collect();
    let mut by_parent: HashMap<Option<String>, Vec<CollectionEntry>> = HashMap::new();
    for entry in &filtered {
        by_parent
            .entry(entry.parent_key.clone())
            .or_default()
            .push(entry.clone());
    }

    let root_entries: Vec<CollectionEntry> = match args.parent_key.as_deref().map(str::trim) {
        Some("") => filtered
            .iter()
            .filter(|c| c.parent_key.is_none())
            .cloned()
            .collect(),
        Some(pk) => filtered
            .iter()
            .filter(|c| c.parent_key.as_deref() == Some(pk))
            .cloned()
            .collect(),
        None => filtered
            .iter()
            .filter(|c| {
                c.parent_key
                    .as_ref()
                    .is_none_or(|p| !visible_keys.contains(p))
            })
            .cloned()
            .collect(),
    };

    let mut visited = HashSet::new();
    let roots: Vec<CollectionTreeNode> = root_entries
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|entry| build_tree_node(entry, &by_parent, &mut visited))
        .collect();

    Ok(json!({
        "library_id": lib_rt.profile.library_id,
        "view": "tree",
        "total_count": total_count,
        "collections": roots,
    }))
}

fn build_tree_node(
    entry: CollectionEntry,
    by_parent: &HashMap<Option<String>, Vec<CollectionEntry>>,
    visited: &mut HashSet<String>,
) -> CollectionTreeNode {
    if !visited.insert(entry.collection_key.clone()) {
        return CollectionTreeNode {
            collection_key: entry.collection_key,
            name: entry.name,
            parent_key: entry.parent_key,
            item_count: entry.item_count,
            children: Vec::new(),
        };
    }
    let children = by_parent
        .get(&Some(entry.collection_key.clone()))
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|child| build_tree_node(child, by_parent, visited))
        .collect();
    CollectionTreeNode {
        collection_key: entry.collection_key,
        name: entry.name,
        parent_key: entry.parent_key,
        item_count: entry.item_count,
        children,
    }
}

async fn handle_ingest_work(
    state: &AppState,
    arguments: &Value,
    cx: &Context,
) -> std::result::Result<Value, String> {
    let req: IngestWorkRequest = serde_json::from_value(arguments.clone())
        .map_err(|e| format!("invalid ingest_work arguments: {e}"))?;
    let lib_rt = state.resolve_library(req.profile.as_deref())?;
    let resolver = IngestResolver::new(state.config.upstream.clone(), state.http.clone());
    let services = IngestServices {
        zotero: &lib_rt.zotero,
        db: &lib_rt.db,
        vectors: &lib_rt.vectors,
        embed_queue: &lib_rt.embed_queue,
        ocr: state.ocr.as_deref(),
        resolver: &resolver,
    };
    let res = ingest_work(&services, &req, cx)
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(&res).map_err(|e| e.to_string())
}

async fn handle_update_item(
    state: &AppState,
    arguments: &Value,
    cx: &Context,
) -> std::result::Result<Value, String> {
    let req: UpdateItemRequest = serde_json::from_value(arguments.clone())
        .map_err(|e| format!("invalid update_item arguments: {e}"))?;
    let lib_rt = state.resolve_library(req.profile.as_deref())?;
    let res = update_item(&lib_rt.zotero, &lib_rt.db, &req, cx)
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(&res).map_err(|e| e.to_string())
}

async fn handle_attach_pdf(
    state: &AppState,
    arguments: &Value,
    cx: &Context,
) -> std::result::Result<Value, String> {
    let req: AttachPdfRequest = serde_json::from_value(arguments.clone())
        .map_err(|e| format!("invalid attach_pdf arguments: {e}"))?;
    let lib_rt = state.resolve_library(req.profile.as_deref())?;
    let resolver = IngestResolver::new(state.config.upstream.clone(), state.http.clone());
    let services = IngestServices {
        zotero: &lib_rt.zotero,
        db: &lib_rt.db,
        vectors: &lib_rt.vectors,
        embed_queue: &lib_rt.embed_queue,
        ocr: state.ocr.as_deref(),
        resolver: &resolver,
    };
    let res = attach_pdf(&services, &req, cx)
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(&res).map_err(|e| e.to_string())
}

async fn handle_add_note(
    state: &AppState,
    arguments: &Value,
    cx: &Context,
) -> std::result::Result<Value, String> {
    let req: AddNoteRequest = serde_json::from_value(arguments.clone())
        .map_err(|e| format!("invalid add_note arguments: {e}"))?;
    let lib_rt = state.resolve_library(req.profile.as_deref())?;
    let res = add_note(&lib_rt.zotero, &lib_rt.db, &req, cx)
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(&res).map_err(|e| e.to_string())
}

async fn handle_query_openalex(
    state: &AppState,
    arguments: &Value,
    cx: &Context,
) -> std::result::Result<Value, String> {
    let req: OpenAlexRequest = serde_json::from_value(arguments.clone())
        .map_err(|e| format!("invalid query_openalex arguments: {e}"))?;
    let client = OpenAlexClient::new(&state.config.upstream, state.http.clone());
    let resp = client
        .query_openalex(&req, cx)
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(&resp).map_err(|e| e.to_string())
}

fn extract_bib_field(raw: &Value) -> Option<String> {
    raw.get("bib").and_then(|b| match b {
        Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        Value::Object(_) | Value::Array(_) => Some(b.to_string()),
        _ => None,
    })
}

fn extract_safe_attachment_meta(raw_json: &str) -> (Option<String>, Option<String>) {
    let Ok(val) = serde_json::from_str::<Value>(raw_json) else {
        return (None, None);
    };
    let data = val.get("data").unwrap_or(&val);
    let content_type = data
        .get("contentType")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let filename = data
        .get("filename")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|raw| {
            Path::new(raw)
                .file_name()
                .and_then(|f| f.to_str())
                .map(str::to_string)
        });
    (content_type, filename)
}

fn is_pdf_meta(content_type: Option<&str>, filename: Option<&str>, title: &str) -> bool {
    content_type.is_some_and(|ct| ct.eq_ignore_ascii_case("application/pdf"))
        || filename.is_some_and(|f| f.to_ascii_lowercase().ends_with(".pdf"))
        || title.to_ascii_lowercase().ends_with(".pdf")
}

fn pick_primary_attachment(
    child_atts: &[ItemRecord],
    fts: &[crate::db::FulltextRecord],
) -> Option<(String, u64)> {
    let ft_keys: HashSet<&str> = fts.iter().map(|f| f.attachment_key.as_str()).collect();
    if let Some(att) = child_atts.iter().find(|a| {
        let (ct, fnm) = extract_safe_attachment_meta(&a.raw_json);
        is_pdf_meta(ct.as_deref(), fnm.as_deref(), &a.title)
            && ft_keys.contains(a.item_key.as_str())
    }) {
        return Some((att.item_key.clone(), att.version));
    }
    if let Some(att) = child_atts.iter().find(|a| {
        let (ct, fnm) = extract_safe_attachment_meta(&a.raw_json);
        is_pdf_meta(ct.as_deref(), fnm.as_deref(), &a.title)
    }) {
        return Some((att.item_key.clone(), att.version));
    }
    if let Some(ft) = fts.first() {
        return Some((ft.attachment_key.clone(), ft.version));
    }
    child_atts
        .first()
        .map(|att| (att.item_key.clone(), att.version))
}

fn extract_matching_passages(
    page_text: &str,
    needle_lower: &str,
    needle_folded: &str,
) -> Vec<String> {
    let mut passages = Vec::new();
    let units: Vec<&str> = if page_text.contains("\n\n") {
        page_text
            .split("\n\n")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect()
    } else {
        page_text
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect()
    };

    for unit in units {
        let lower = unit.to_ascii_lowercase();
        let matched = lower.contains(needle_lower) || fold_diacritics(unit).contains(needle_folded);
        if matched {
            passages.push(truncate_with_ellipsis(unit, 600));
        }
    }
    passages
}

fn truncate_with_ellipsis(s: &str, max_chars: usize) -> String {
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
