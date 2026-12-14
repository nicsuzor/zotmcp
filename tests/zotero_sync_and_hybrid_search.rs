//! Hermetic AC4 integration tests for Zotero Cloud v3 delta sync, 50-key batch fetch,
//! real-time WebSocket `topicUpdated` push sync, Zotero 10 Local API headers & `Zotero-Server-ID`
//! cursor reset, Tier-1 vs Tier-2 >100-page PDF extraction + PUT writeback, diacritic-folded FTS5,
//! SQ8 vectors + RRF/TM2C2 + degraded reranker fallback, `zot:<item_key>` fallback, recursive CTE,
//! and `search_library(query=..., author=...)` query preservation.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use axum::extract::{Path as AxPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::Router;
use futures_util::{SinkExt, StreamExt};
use lopdf::content::{Content, Operation};
use lopdf::{dictionary, Document, Object, Stream};
use opentelemetry::Context;
use opentelemetry_sdk::trace::InMemorySpanExporter;
use serde_json::{json, Value};
use tempfile::tempdir;
use tokio::sync::watch;
use tokio::time::sleep;
use tokio_tungstenite::tungstenite::Message;

use zotmcp::config::{AppConfig, LibraryProfile, LibraryType, ZoteroMode};
use zotmcp::db::Database;
use zotmcp::embedder::{Embedder, MockEmbedder, MockReranker, Reranker};
use zotmcp::mcp::handle_jsonrpc_message;
use zotmcp::search::{search_library, FusionMode, SearchRequest};
use zotmcp::sync::{spawn_embedding_worker, SyncEngine};
use zotmcp::telemetry::{TelemetryRuntime, TracedHttpClient};
use zotmcp::tools::AppState;
use zotmcp::vectors::VectorStore;
use zotmcp::zotero::ZoteroClient;

fn build_synthetic_pdf(num_pages: usize) -> Vec<u8> {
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

    let mut kids = Vec::with_capacity(num_pages);
    for p in 1..=num_pages {
        let text = format!(
            "Page {p}: Comparative platform governance, intermediary liability, algorithmic transparency, and procedural safeguards across digital ecosystems."
        );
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
            "Count" => num_pages as i64,
        }),
    );
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);
    let mut out = Vec::new();
    doc.save_to(&mut out).unwrap();
    out
}

#[derive(Clone)]
struct CloudMockState {
    pdf_105_pages: Arc<Vec<u8>>,
    sync_phase: Arc<AtomicUsize>,
    batch_sizes: Arc<Mutex<Vec<usize>>>,
    tier1_file_fetched: Arc<AtomicBool>,
    put_fulltext_payloads: Arc<Mutex<Vec<(String, Value)>>>,
    items_since_seen: Arc<Mutex<Vec<String>>>,
}

#[tokio::test]
async fn cloud_delta_sync_50_key_batches_tier1_vs_tier2_large_pdf_and_hybrid_search() {
    let pdf_bytes = Arc::new(build_synthetic_pdf(105));
    let mock_state = CloudMockState {
        pdf_105_pages: pdf_bytes,
        sync_phase: Arc::new(AtomicUsize::new(0)),
        batch_sizes: Arc::new(Mutex::new(Vec::new())),
        tier1_file_fetched: Arc::new(AtomicBool::new(false)),
        put_fulltext_payloads: Arc::new(Mutex::new(Vec::new())),
        items_since_seen: Arc::new(Mutex::new(Vec::new())),
    };

    let app = Router::new()
        .route(
            "/groups/77/collections",
            get(|| async {
                (
                    [("Last-Modified-Version", "10"), ("Zotero-Server-ID", "cloud-s1")],
                    axum::Json(json!([
                        {
                            "key": "ROOT",
                            "version": 1,
                            "data": { "key": "ROOT", "name": "Digital Governance", "parentCollection": false }
                        },
                        {
                            "key": "CHILD",
                            "version": 2,
                            "data": { "key": "CHILD", "name": "Platforms", "parentCollection": "ROOT" }
                        },
                        {
                            "key": "GRANDCHILD",
                            "version": 3,
                            "data": { "key": "GRANDCHILD", "name": "Intermediaries", "parentCollection": "CHILD" }
                        },
                        {
                            "key": "IMP1",
                            "version": 4,
                            "data": { "key": "IMP1", "name": "Primo_RIS_Export_2026", "parentCollection": false }
                        },
                        {
                            "key": "IMP2",
                            "version": 5,
                            "data": { "key": "IMP2", "name": "Exported Items - Archive", "parentCollection": false }
                        }
                    ])),
                )
            }),
        )
        .route(
            "/groups/77/items",
            get(
                |State(st): State<CloudMockState>, Query(params): Query<HashMap<String, String>>| async move {
                    if let Some(item_keys) = params.get("itemKey") {
                        assert_eq!(params.get("include").map(String::as_str), Some("data,bib"));
                        assert_eq!(params.get("limit").map(String::as_str), Some("50"));
                        let keys: Vec<&str> = item_keys.split(',').filter(|s| !s.is_empty()).collect();
                        assert!(keys.len() <= 50);
                        st.batch_sizes.lock().unwrap().push(keys.len());
                        let batch_items: Vec<Value> = keys
                            .into_iter()
                            .map(|k| {
                                json!({
                                    "key": k,
                                    "version": 10,
                                    "data": {
                                        "key": k,
                                        "itemType": "journalArticle",
                                        "title": format!("Batch Parent {k}"),
                                        "creators": [{"lastName": "Batcher", "firstName": "A."}],
                                        "date": "2024"
                                    }
                                })
                            })
                            .collect();
                        return (
                            [("Last-Modified-Version", "10"), ("Zotero-Server-ID", "cloud-s1")],
                            axum::Json(Value::Array(batch_items)),
                        )
                            .into_response();
                    }

                    assert_eq!(params.get("include").map(String::as_str), Some("data,bib"));
                    let since = params.get("since").cloned().unwrap_or_default();
                    st.items_since_seen.lock().unwrap().push(since.clone());

                    if st.sync_phase.load(Ordering::SeqCst) == 0 {
                        let mut items = vec![
                            json!({
                                "key": "SUZOR1",
                                "version": 10,
                                "data": {
                                    "key": "SUZOR1",
                                    "itemType": "journalArticle",
                                    "title": "Platform Governance and Intermediary Liability",
                                    "creators": [{"lastName": "Suzor", "firstName": "Nicolas"}],
                                    "date": "2019",
                                    "DOI": "10.1000/suzor2019",
                                    "citationKey": "suzor2019platform",
                                    "abstractNote": "Platform governance standards and transparency obligations.",
                                    "collections": ["GRANDCHILD"],
                                    "tags": [{"tag": "governance"}]
                                },
                                "bib": "<div>Suzor (2019)</div>"
                            }),
                            json!({
                                "key": "SUZOR2",
                                "version": 10,
                                "data": {
                                    "key": "SUZOR2",
                                    "itemType": "journalArticle",
                                    "title": "Alpine Lichen Taxonomy in Cold Fjords",
                                    "creators": [{"lastName": "Suzor", "firstName": "Nicolas"}],
                                    "date": "2020",
                                    "abstractNote": "Botanical taxonomy without digital networks."
                                }
                            }),
                            json!({
                                "key": "CAFE1",
                                "version": 10,
                                "data": {
                                    "key": "CAFE1",
                                    "itemType": "journalArticle",
                                    "title": "Gouvernance du Café Numérique",
                                    "creators": [{"lastName": "Müller", "firstName": "José"}],
                                    "date": "2024",
                                    "citationKey": "muller2024cafe",
                                    "abstractNote": "Cafe regulation and digital cafe spaces."
                                }
                            }),
                            json!({
                                "key": "ATT_T1",
                                "version": 10,
                                "data": {
                                    "key": "ATT_T1",
                                    "parentItem": "SUZOR1",
                                    "itemType": "attachment",
                                    "contentType": "application/pdf",
                                    "filename": "suzor2019.pdf"
                                }
                            }),
                            json!({
                                "key": "ATT_T2",
                                "version": 10,
                                "data": {
                                    "key": "ATT_T2",
                                    "parentItem": "CAFE1",
                                    "itemType": "attachment",
                                    "contentType": "application/pdf",
                                    "filename": "cafe_105_pages.pdf"
                                }
                            }),
                        ];
                        // Add 55 child notes whose parent keys (MP00..MP54) are missing from this response,
                        // triggering 2 batch requests (50 + 5) with include=data,bib.
                        for idx in 0..55 {
                            items.push(json!({
                                "key": format!("NMP{idx:02}"),
                                "version": 10,
                                "data": {
                                    "key": format!("NMP{idx:02}"),
                                    "parentItem": format!("MP{idx:02}"),
                                    "itemType": "note",
                                    "note": format!("<p>Note for {idx}</p>")
                                }
                            }));
                        }
                        (
                            [("Last-Modified-Version", "10"), ("Zotero-Server-ID", "cloud-s1")],
                            axum::Json(Value::Array(items)),
                        )
                            .into_response()
                    } else {
                        (
                            [("Last-Modified-Version", "15"), ("Zotero-Server-ID", "cloud-s1")],
                            axum::Json(json!([])),
                        )
                            .into_response()
                    }
                },
            ),
        )
        .route(
            "/groups/77/fulltext",
            get(|State(st): State<CloudMockState>| async move {
                if st.sync_phase.load(Ordering::SeqCst) == 0 {
                    (
                        [("Last-Modified-Version", "10")],
                        axum::Json(json!({"ATT_T1": 10, "ATT_T2": 10})),
                    )
                } else {
                    ([("Last-Modified-Version", "15")], axum::Json(json!({})))
                }
            }),
        )
        .route(
            "/groups/77/items/{att_key}/fulltext",
            get(|AxPath(att_key): AxPath<String>| async move {
                if att_key == "ATT_T1" {
                    (
                        StatusCode::OK,
                        axum::Json(json!({
                            "content": "Platform governance requires clear notice and appeal procedures for content moderation.\x0cAlgorithmic amplification and intermediary liability rules shape public discourse online.",
                            "indexedPages": 2,
                            "totalPages": 2
                        })),
                    )
                        .into_response()
                } else {
                    (StatusCode::NOT_FOUND, "not indexed").into_response()
                }
            })
            .put(
                |AxPath(att_key): AxPath<String>,
                 State(st): State<CloudMockState>,
                 headers: HeaderMap,
                 axum::Json(body): axum::Json<Value>| async move {
                    let tok = headers
                        .get("zotero-write-token")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    assert_eq!(tok.len(), 32);
                    st.put_fulltext_payloads.lock().unwrap().push((att_key, body));
                    ([("Last-Modified-Version", "11")], StatusCode::NO_CONTENT)
                },
            ),
        )
        .route(
            "/groups/77/items/{att_key}/file",
            get(
                |AxPath(att_key): AxPath<String>, State(st): State<CloudMockState>| async move {
                    if att_key == "ATT_T1" {
                        st.tier1_file_fetched.store(true, Ordering::SeqCst);
                    }
                    st.pdf_105_pages.as_ref().clone()
                },
            ),
        )
        .route(
            "/groups/77/deleted",
            get(|State(st): State<CloudMockState>| async move {
                if st.sync_phase.load(Ordering::SeqCst) == 0 {
                    (
                        [("Last-Modified-Version", "10")],
                        axum::Json(json!({"items": [], "collections": []})),
                    )
                } else {
                    (
                        [("Last-Modified-Version", "15")],
                        axum::Json(json!({"items": ["SUZOR2"], "collections": []})),
                    )
                }
            }),
        )
        .with_state(mock_state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let dir = tempdir().unwrap();
    let db_path = dir.path().join("zotmcp.db");
    let vec_path = dir.path().join("vectors.sq8");

    let profile = LibraryProfile {
        name: "default".to_string(),
        mode: ZoteroMode::Cloud,
        library_type: LibraryType::Group,
        library_id: "77".to_string(),
        api_key: Some("test-api-key".to_string()),
        api_base: format!("http://{addr}"),
        stream_url: "ws://127.0.0.1:9".to_string(),
        local_url: format!("http://{addr}"),
        db_path: db_path.clone(),
        vectors_path: vec_path.clone(),
        allow_delete: false,
        sync_writeback_fulltext: true,
    };

    let db = Database::open(&db_path).unwrap();
    let vectors = Arc::new(RwLock::new(
        VectorStore::open_or_create(&vec_path, 32).unwrap(),
    ));
    let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder::new(32));
    let (queue, worker_handle) =
        spawn_embedding_worker(db.clone(), vectors.clone(), Some(embedder.clone()));

    let http = TracedHttpClient::new(None).unwrap();
    let zotero = ZoteroClient::new(profile.clone(), http);
    let engine = SyncEngine::new(zotero, db.clone(), vectors.clone(), queue, None);

    let cx = Context::new();
    let report = engine.sync_once(&cx).await.unwrap();
    assert_eq!(report.fulltext_tier1, 1);
    assert_eq!(report.fulltext_tier2_extracted, 1);
    assert_eq!(report.fulltext_writebacks, 1);
    assert!(!mock_state.tier1_file_fetched.load(Ordering::SeqCst));
    assert_eq!(mock_state.batch_sizes.lock().unwrap().as_slice(), &[50, 5]);

    // Wait for async embedding worker to finish indexing all chunks and setting complete status
    for _ in 0..80 {
        let s1 = db.get_item("SUZOR1").unwrap().unwrap();
        let c1 = db.get_item("CAFE1").unwrap().unwrap();
        if s1.status == "complete" && c1.status == "complete" {
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }

    // Verify Tier-2 105-page PDF writeback and SQLite persistence
    {
        let writebacks = mock_state.put_fulltext_payloads.lock().unwrap();
        assert_eq!(writebacks.len(), 1);
        assert_eq!(writebacks[0].0, "ATT_T2");
        assert_eq!(writebacks[0].1["indexedPages"], 105);
        assert_eq!(writebacks[0].1["totalPages"], 105);
    }
    let ft_t2 = db.get_fulltext("ATT_T2").unwrap().unwrap();
    assert_eq!(ft_t2.indexed_pages, 105);
    assert_eq!(ft_t2.total_pages, 105);
    assert_eq!(ft_t2.source, "lopdf");

    // Provisional `zot:<item_key>` fallback for unkeyed items
    let unkeyed = db.get_item("SUZOR2").unwrap().unwrap();
    assert_eq!(unkeyed.citation_key, "zot:SUZOR2");
    assert_eq!(
        db.find_item_by_identifier("77", None, None, Some("zot:SUZOR2"))
            .unwrap()
            .unwrap()
            .item_key,
        "SUZOR2"
    );

    // Import collection filtering in collection browser
    let visible_cols = db
        .list_collections_browser("77", None, None, true, true)
        .unwrap();
    assert_eq!(visible_cols.len(), 3);
    assert!(!visible_cols
        .iter()
        .any(|c| c.name.starts_with("Primo_RIS_Export") || c.name.starts_with("Exported Items")));
    let all_cols = db
        .list_collections_browser("77", None, None, false, false)
        .unwrap();
    assert_eq!(all_cols.len(), 5);

    // Recursive collection CTE: ROOT -> CHILD -> GRANDCHILD finds SUZOR1
    let col_resp = search_library(
        &db,
        &vectors,
        Some(&embedder),
        None,
        &SearchRequest {
            collection_key: Some("ROOT".to_string()),
            ..Default::default()
        },
        &cx,
    )
    .await
    .unwrap();
    assert_eq!(col_resp.hits.len(), 1);
    assert_eq!(col_resp.hits[0].item_key, "SUZOR1");

    // `search_library(query="platform governance", author="Suzor")` preserves `query` without clobbering
    let suzor_resp = search_library(
        &db,
        &vectors,
        Some(&embedder),
        None,
        &SearchRequest {
            query: Some("platform governance".to_string()),
            author: Some("Suzor".to_string()),
            ..Default::default()
        },
        &cx,
    )
    .await
    .unwrap();
    assert!(!suzor_resp.hits.is_empty());
    assert_eq!(suzor_resp.hits[0].item_key, "SUZOR1");
    assert!(suzor_resp.hits[0].matched_arms.contains(&"sql".to_string()));
    assert!(suzor_resp.hits[0]
        .matched_arms
        .contains(&"fts5".to_string()));

    // Verify MCP tools/call `search_library` with `query` + `author` returns same top item
    let mut profiles = BTreeMap::new();
    profiles.insert("default".to_string(), profile.clone());
    let base_cfg = AppConfig::from_lookup(|_| None).unwrap();
    let app_state = AppState::for_tests(
        AppConfig {
            default_profile: "default".to_string(),
            profiles,
            upstream: base_cfg.upstream,
            embedder: base_cfg.embedder,
            reranker: base_cfg.reranker,
            require_otlp: false,
        },
        profile.clone(),
        db.clone(),
        vectors.clone(),
        Some(embedder.clone()),
        None,
        Arc::new(AtomicBool::new(false)),
        TelemetryRuntime::for_tests(InMemorySpanExporter::default(), None),
    );
    let mcp_search = handle_jsonrpc_message(
        &app_state,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "search_library",
                "arguments": {
                    "query": "platform governance",
                    "author": "Suzor"
                }
            }
        }),
        &HeaderMap::new(),
    )
    .await
    .unwrap();
    assert_eq!(mcp_search["result"]["isError"], false);
    assert_eq!(
        mcp_search["result"]["structuredContent"]["hits"][0]["item_key"],
        "SUZOR1"
    );

    // Diacritic-folded FTS5 (`café` <-> `cafe`)
    let cafe_hits_ascii = search_library(
        &db,
        &vectors,
        Some(&embedder),
        None,
        &SearchRequest {
            query: Some("cafe numerique".to_string()),
            ..Default::default()
        },
        &cx,
    )
    .await
    .unwrap();
    assert_eq!(cafe_hits_ascii.hits[0].item_key, "CAFE1");

    let cafe_hits_accent = search_library(
        &db,
        &vectors,
        Some(&embedder),
        None,
        &SearchRequest {
            query: Some("café regulation".to_string()),
            ..Default::default()
        },
        &cx,
    )
    .await
    .unwrap();
    assert_eq!(cafe_hits_accent.hits[0].item_key, "CAFE1");

    // Reload persisted vectors.sq8 from disk + test RRF, TM2C2, and degraded reranker fallback
    let reloaded_vecs = Arc::new(RwLock::new(VectorStore::load(&vec_path).unwrap()));
    assert!(!reloaded_vecs.read().unwrap().is_empty());
    let failing_rr: Arc<dyn Reranker> = Arc::new(MockReranker::failing());

    for fusion in [
        FusionMode::Rrf { k: 60.0 },
        FusionMode::Tm2c2 { alpha: 0.5 },
    ] {
        let resp = search_library(
            &db,
            &reloaded_vecs,
            Some(&embedder),
            Some(&failing_rr),
            &SearchRequest {
                query: Some("platform governance".to_string()),
                fusion,
                ..Default::default()
            },
            &cx,
        )
        .await
        .unwrap();
        assert!(resp.reranker_degraded);
        assert!(!resp.embedder_degraded);
        assert_eq!(resp.hits[0].item_key, "SUZOR1");
    }

    // Incremental delta sync (`since=10`) applies deletions cleanly
    mock_state.sync_phase.store(1, Ordering::SeqCst);
    let del_report = engine.sync_once(&cx).await.unwrap();
    assert_eq!(del_report.since_version, 10);
    assert_eq!(del_report.deletions_applied, 1);
    assert!(db.get_item("SUZOR2").unwrap().is_none());
    assert_eq!(
        mock_state.items_since_seen.lock().unwrap().as_slice(),
        &["0".to_string(), "10".to_string()]
    );

    drop(engine);
    drop(app_state);
    let _ = worker_handle.await;
}

#[tokio::test]
async fn websocket_topic_updated_triggers_push_sync_and_write_through_visibility() {
    let app = Router::new()
        .route(
            "/groups/88/collections",
            get(|| async {
                (
                    [
                        ("Last-Modified-Version", "5"),
                        ("Zotero-Server-ID", "ws-srv"),
                    ],
                    axum::Json(json!([])),
                )
            }),
        )
        .route(
            "/groups/88/items",
            get(|| async {
                (
                    [
                        ("Last-Modified-Version", "5"),
                        ("Zotero-Server-ID", "ws-srv"),
                    ],
                    axum::Json(json!([{
                        "key": "WS_ITEM",
                        "version": 5,
                        "data": {
                            "key": "WS_ITEM",
                            "itemType": "journalArticle",
                            "title": "Realtime Push Sync Paper",
                            "creators": [{"lastName": "Stream", "firstName": "Ada"}],
                            "date": "2026",
                            "citationKey": "stream2026push",
                            "abstractNote": "WebSocket topicUpdated write-through visibility."
                        }
                    }])),
                )
            }),
        )
        .route(
            "/groups/88/fulltext",
            get(|| async { ([("Last-Modified-Version", "5")], axum::Json(json!({}))) }),
        )
        .route(
            "/groups/88/deleted",
            get(|| async {
                (
                    [("Last-Modified-Version", "5")],
                    axum::Json(json!({"items": [], "collections": []})),
                )
            }),
        );

    let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(http_listener, app).await.unwrap();
    });

    let ws_topic_ok = Arc::new(AtomicBool::new(false));
    let ws_topic_flag = ws_topic_ok.clone();
    let ws_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((stream, _)) = ws_listener.accept().await {
            if let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await {
                if let Some(Ok(Message::Text(sub_txt))) = ws.next().await {
                    if sub_txt.contains("/groups/88") && sub_txt.contains("createSubscriptions") {
                        ws_topic_flag.store(true, Ordering::SeqCst);
                    }
                    let _ = ws
                        .send(Message::Text(
                            r#"{"event":"topicUpdated","topic":"/groups/88"}"#.into(),
                        ))
                        .await;
                }
                sleep(Duration::from_millis(250)).await;
            }
        }
    });

    let profile = LibraryProfile {
        name: "ws".to_string(),
        mode: ZoteroMode::Cloud,
        library_type: LibraryType::Group,
        library_id: "88".to_string(),
        api_key: Some("ws-key".to_string()),
        api_base: format!("http://{http_addr}"),
        stream_url: format!("ws://{ws_addr}/ws"),
        local_url: format!("http://{http_addr}"),
        db_path: PathBuf::from(":memory:"),
        vectors_path: PathBuf::from(":memory:"),
        allow_delete: false,
        sync_writeback_fulltext: false,
    };

    let db = Database::open_in_memory().unwrap();
    let vectors = Arc::new(RwLock::new(VectorStore::in_memory(16).unwrap()));
    let (queue, worker_handle) = spawn_embedding_worker(db.clone(), vectors.clone(), None);
    let http = TracedHttpClient::new(None).unwrap();
    let engine = SyncEngine::new(
        ZoteroClient::new(profile, http),
        db.clone(),
        vectors.clone(),
        queue,
        None,
    );

    let (shut_tx, shut_rx) = watch::channel(false);
    let bg_engine = engine.clone();
    let bg_handle = tokio::spawn(async move {
        bg_engine
            .run_stream_subscriber(Duration::from_secs(30), shut_rx)
            .await;
    });

    for _ in 0..40 {
        if db.get_item("WS_ITEM").unwrap().is_some() {
            break;
        }
        sleep(Duration::from_millis(30)).await;
    }

    let _ = shut_tx.send(true);
    let _ = bg_handle.await;

    assert!(ws_topic_ok.load(Ordering::SeqCst));
    let found = db
        .find_item_by_identifier("88", None, None, Some("stream2026push"))
        .unwrap()
        .expect("WS_ITEM must be immediately visible after push sync");
    assert_eq!(found.item_key, "WS_ITEM");

    let search = search_library(
        &db,
        &vectors,
        None,
        None,
        &SearchRequest {
            query: Some("Realtime Push Sync".to_string()),
            ..Default::default()
        },
        &Context::new(),
    )
    .await
    .unwrap();
    assert_eq!(search.hits[0].item_key, "WS_ITEM");

    drop(engine);
    let _ = worker_handle.await;
}

#[derive(Clone)]
struct LocalApiMockState {
    server_phase: Arc<AtomicUsize>,
    since_history: Arc<Mutex<Vec<u64>>>,
}

#[tokio::test]
async fn zotero_10_local_api_headers_and_server_id_cursor_reset() {
    let st = LocalApiMockState {
        server_phase: Arc::new(AtomicUsize::new(0)),
        since_history: Arc::new(Mutex::new(Vec::new())),
    };

    let assert_local_hdr = |headers: &HeaderMap| {
        assert_eq!(
            headers
                .get("zotero-allowed-request")
                .and_then(|v| v.to_str().ok()),
            Some("1"),
            "missing Zotero-Allowed-Request: 1 header"
        );
    };

    let app = Router::new()
        .route(
            "/local/authorize",
            post(move |headers: HeaderMap| async move {
                assert_local_hdr(&headers);
                (
                    StatusCode::OK,
                    [("Zotero-Server-ID", "local-srv-A")],
                    axum::Json(json!({"ok": true})),
                )
            }),
        )
        .route(
            "/groups/99/collections",
            get(
                move |State(st): State<LocalApiMockState>,
                      headers: HeaderMap,
                      Query(q): Query<HashMap<String, String>>| async move {
                    assert_local_hdr(&headers);
                    let since = q
                        .get("since")
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or(0);
                    st.since_history.lock().unwrap().push(since);
                    let phase = st.server_phase.load(Ordering::SeqCst);
                    let (srv, ver) = if phase == 0 {
                        ("local-srv-A", "25")
                    } else {
                        ("local-srv-B", "3")
                    };
                    (
                        [("Last-Modified-Version", ver), ("Zotero-Server-ID", srv)],
                        axum::Json(json!([])),
                    )
                },
            ),
        )
        .route(
            "/groups/99/items",
            get(
                move |State(st): State<LocalApiMockState>, headers: HeaderMap| async move {
                    assert_local_hdr(&headers);
                    if st.server_phase.load(Ordering::SeqCst) == 0 {
                        (
                            [
                                ("Last-Modified-Version", "25"),
                                ("Zotero-Server-ID", "local-srv-A"),
                            ],
                            axum::Json(json!([{
                                "key": "LOC1",
                                "version": 25,
                                "data": {
                                    "key": "LOC1",
                                    "itemType": "journalArticle",
                                    "title": "Local Library A Item",
                                    "citationKey": "locA25"
                                }
                            }])),
                        )
                    } else {
                        (
                            [
                                ("Last-Modified-Version", "3"),
                                ("Zotero-Server-ID", "local-srv-B"),
                            ],
                            axum::Json(json!([{
                                "key": "LOC2",
                                "version": 3,
                                "data": {
                                    "key": "LOC2",
                                    "itemType": "journalArticle",
                                    "title": "Local Library B Item",
                                    "citationKey": "locB03"
                                }
                            }])),
                        )
                    }
                },
            ),
        )
        .route(
            "/groups/99/fulltext",
            get(
                move |State(st): State<LocalApiMockState>, headers: HeaderMap| async move {
                    assert_local_hdr(&headers);
                    let ver = if st.server_phase.load(Ordering::SeqCst) == 0 {
                        "25"
                    } else {
                        "3"
                    };
                    ([("Last-Modified-Version", ver)], axum::Json(json!({})))
                },
            ),
        )
        .route(
            "/groups/99/deleted",
            get(
                move |State(st): State<LocalApiMockState>, headers: HeaderMap| async move {
                    assert_local_hdr(&headers);
                    let ver = if st.server_phase.load(Ordering::SeqCst) == 0 {
                        "25"
                    } else {
                        "3"
                    };
                    (
                        [("Last-Modified-Version", ver)],
                        axum::Json(json!({"items": [], "collections": []})),
                    )
                },
            ),
        )
        .with_state(st.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let profile = LibraryProfile {
        name: "local".to_string(),
        mode: ZoteroMode::Local,
        library_type: LibraryType::Group,
        library_id: "99".to_string(),
        api_key: None,
        api_base: format!("http://{addr}"),
        stream_url: "ws://127.0.0.1:9".to_string(),
        local_url: format!("http://{addr}"),
        db_path: PathBuf::from(":memory:"),
        vectors_path: PathBuf::from(":memory:"),
        allow_delete: false,
        sync_writeback_fulltext: false,
    };

    let db = Database::open_in_memory().unwrap();
    let vectors = Arc::new(RwLock::new(VectorStore::in_memory(16).unwrap()));
    let (queue, worker_handle) = spawn_embedding_worker(db.clone(), vectors.clone(), None);
    let http = TracedHttpClient::new(None).unwrap();
    let client = ZoteroClient::new(profile, http);
    let cx = Context::new();

    let auth = client.authorize_local("zotmcp", &cx).await.unwrap();
    assert_eq!(auth["ok"], true);

    let engine = SyncEngine::new(client, db.clone(), vectors, queue, None);
    let r1 = engine.sync_once(&cx).await.unwrap();
    assert_eq!(r1.server_id.as_deref(), Some("local-srv-A"));
    assert_eq!(r1.new_version, 25);

    // Switch Zotero-Server-ID -> SyncEngine detects server change and resets cursor to 0!
    st.server_phase.store(1, Ordering::SeqCst);
    let r2 = engine.sync_once(&cx).await.unwrap();
    assert_eq!(r2.since_version, 0);
    assert_eq!(r2.new_version, 3);
    assert_eq!(r2.server_id.as_deref(), Some("local-srv-B"));
    assert!(db.get_item("LOC2").unwrap().is_some());

    let state_row = db.get_sync_state("99").unwrap().unwrap();
    assert_eq!(state_row.server_id.as_deref(), Some("local-srv-B"));
    assert_eq!(state_row.last_version, 3);
    assert_eq!(st.since_history.lock().unwrap().as_slice(), &[0, 25, 0]);

    drop(engine);
    let _ = worker_handle.await;
}
