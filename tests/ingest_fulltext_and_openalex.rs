//! Hermetic AC5 end-to-end integration tests exercising all 10 converged MCP `2026-07-28` tools
//! through `POST /mcp` and `mcp::handle_jsonrpc_message` (enforcing Draft 2020-12 inputSchema
//! and outputSchema validation on every tool call) against local in-process `axum` mocks.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use axum::body::Bytes;
use axum::extract::{Path as AxPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::Router;
use lopdf::content::{Content, Operation};
use lopdf::{dictionary, Document, Object, Stream};
use opentelemetry_sdk::trace::InMemorySpanExporter;
use serde_json::{json, Value};
use tempfile::tempdir;

use zotmcp::config::{
    AppConfig, EmbedderConfig, EmbedderProvider, LibraryProfile, LibraryType, RerankerConfig,
    RerankerProvider, UpstreamConfig, ZoteroMode,
};
use zotmcp::db::{AnnotationRecord, CollectionRecord, Database, FulltextRecord, ItemRecord};
use zotmcp::embedder::{Embedder, MockEmbedder};
use zotmcp::mcp::{handle_jsonrpc_message, router};
use zotmcp::telemetry::TelemetryRuntime;
use zotmcp::tools::AppState;
use zotmcp::vectors::VectorStore;

fn build_pdf_with_pages(page_texts: &[&str]) -> Vec<u8> {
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

    let mut kids = Vec::with_capacity(page_texts.len());
    for txt in page_texts {
        let content = Content {
            operations: vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![50.into(), 700.into()]),
                Operation::new("Tj", vec![Object::string_literal((*txt).to_string())]),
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
            "Count" => page_texts.len() as i64,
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

async fn spawn_router(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

async fn call_mcp_http(
    client: &reqwest::Client,
    mcp_base: &str,
    tool_name: &str,
    arguments: Value,
    req_id: u64,
) -> Value {
    let resp = client
        .post(format!("{mcp_base}/mcp"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "tools/call",
            "params": {
                "name": tool_name,
                "arguments": arguments
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    resp.json().await.unwrap()
}

fn test_upstream(mock_base: &str) -> UpstreamConfig {
    UpstreamConfig {
        translation_url: Some(format!("{mock_base}/translator")),
        openalex_api_key: Some("oa-test-secret".to_string()),
        openalex_base_url: format!("{mock_base}/openalex"),
        unpaywall_email: Some("test@example.org".to_string()),
        unpaywall_base_url: format!("{mock_base}/unpaywall"),
        crossref_base_url: format!("{mock_base}/crossref"),
        doab_base_url: format!("{mock_base}/doab"),
        oapen_base_url: format!("{mock_base}/oapen"),
        openlibrary_base_url: format!("{mock_base}/openlibrary"),
        google_books_base_url: format!("{mock_base}/gbooks"),
        loc_sru_base_url: format!("{mock_base}/loc"),
        courtlistener_base_url: format!("{mock_base}/courtlistener"),
        courtlistener_api_key: Some("cl-key".to_string()),
        mistral_api_key: None,
        mistral_base_url: mock_base.to_string(),
    }
}

fn make_profile(name: &str, mode: ZoteroMode, lib_id: &str, mock_base: &str) -> LibraryProfile {
    LibraryProfile {
        name: name.to_string(),
        mode,
        library_type: LibraryType::Group,
        library_id: lib_id.to_string(),
        api_key: Some("zot-secret".to_string()),
        api_base: format!("{mock_base}/zotero"),
        stream_url: "ws://127.0.0.1:9".to_string(),
        local_url: format!("{mock_base}/zotero"),
        db_path: PathBuf::from(":memory:"),
        vectors_path: PathBuf::from(":memory:"),
        allow_delete: false,
        sync_writeback_fulltext: false,
    }
}

fn make_app_state(
    profiles_list: Vec<LibraryProfile>,
    mock_base: &str,
    embedder: Option<Arc<dyn Embedder>>,
) -> AppState {
    let default_prof = profiles_list[0].clone();
    let mut profiles = BTreeMap::new();
    for p in profiles_list {
        profiles.insert(p.name.clone(), p);
    }
    let config = AppConfig {
        default_profile: default_prof.name.clone(),
        profiles,
        upstream: test_upstream(mock_base),
        embedder: EmbedderConfig {
            provider: EmbedderProvider::None,
            api_key: None,
            base_url: String::new(),
            model: String::new(),
            dim: 16,
        },
        reranker: RerankerConfig {
            provider: RerankerProvider::None,
            api_key: None,
            base_url: String::new(),
            model: String::new(),
        },
        require_otlp: false,
    };
    AppState::for_tests(
        config,
        default_prof,
        Database::open_in_memory().unwrap(),
        Arc::new(RwLock::new(VectorStore::in_memory(16).unwrap())),
        embedder,
        None,
        Arc::new(AtomicBool::new(false)),
        TelemetryRuntime::for_tests(InMemorySpanExporter::default(), None),
    )
}

#[derive(Clone)]
struct IngestMockState {
    pdf_main: Arc<Vec<u8>>,
    pdf_book: Arc<Vec<u8>>,
    repo_hits: Arc<AtomicUsize>,
    waf_hits: Arc<AtomicUsize>,
    challenge_hits: Arc<AtomicUsize>,
    paywall_phase: Arc<AtomicUsize>,
    posted_items: Arc<Mutex<Vec<Value>>>,
    patched_items: Arc<Mutex<Vec<(String, Value, String)>>>,
    put_fulltext_calls: Arc<Mutex<Vec<(String, Value)>>>,
    next_key: Arc<AtomicUsize>,
}

#[tokio::test]
async fn mcp_ingest_work_fanout_magic_bytes_partial_dedup_update_attach_note_and_multilib() {
    let pdf_main = Arc::new(build_pdf_with_pages(&[
        "Page one discusses algorithmic transparency and procedural safeguards.",
        "Page two analyzes intermediary liability in platform governance.",
    ]));
    let pdf_book = Arc::new(build_pdf_with_pages(&[
        "Open access monograph chapter one on digital constitutionalism.",
    ]));

    let mock_st = IngestMockState {
        pdf_main,
        pdf_book,
        repo_hits: Arc::new(AtomicUsize::new(0)),
        waf_hits: Arc::new(AtomicUsize::new(0)),
        challenge_hits: Arc::new(AtomicUsize::new(0)),
        paywall_phase: Arc::new(AtomicUsize::new(0)),
        posted_items: Arc::new(Mutex::new(Vec::new())),
        patched_items: Arc::new(Mutex::new(Vec::new())),
        put_fulltext_calls: Arc::new(Mutex::new(Vec::new())),
        next_key: Arc::new(AtomicUsize::new(1)),
    };

    let base_holder: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let base_for_routes = base_holder.clone();

    let app = Router::new()
        .route(
            "/crossref/works/{*doi}",
            get(|AxPath(doi): AxPath<String>| async move {
                if doi.contains("10.1000/gov.2024.1") {
                    axum::Json(json!({
                        "message": {
                            "type": "journal-article",
                            "title": ["Platform &amp;amp; Governance"],
                            "container-title": ["Journal of &amp;amp; Law"],
                            "short-container-title": ["J. Law"],
                            "publisher": "Academic Press",
                            "abstract": "<jats:p>Abstract with &amp;amp;lt;i&amp;amp;gt;JATS&amp;amp;lt;/i&amp;amp;gt; &amp;amp; entities.</jats:p>",
                            "DOI": "10.1000/gov.2024.1",
                            "published-print": {"date-parts": [[2024, 6, 1]]},
                            "published-online": {"date-parts": [[2023, 11, 15]]},
                            "author": [
                                {"given": "Ada", "family": "Lovelace", "ORCID": "https://orcid.org/0000-0002-1825-0097"}
                            ],
                            "funder": [
                                {"name": "Australian Research Council", "award": ["DP2401001"]}
                            ],
                            "volume": "14",
                            "issue": "2",
                            "page": "100-128"
                        }
                    }))
                    .into_response()
                } else if doi.contains("10.1000/paywall.9") {
                    axum::Json(json!({
                        "message": {
                            "type": "journal-article",
                            "title": ["Paywalled Constitutional Article"],
                            "DOI": "10.1000/paywall.9",
                            "published-print": {"date-parts": [[2025, 3, 1]]},
                            "author": [{"given": "Grace", "family": "Hopper"}]
                        }
                    }))
                    .into_response()
                } else {
                    StatusCode::NOT_FOUND.into_response()
                }
            }),
        )
        .route(
            "/openalex/works/{*id}",
            get(|| async {
                axum::Json(json!({
                    "id": "https://openalex.org/W42",
                    "doi": "https://doi.org/10.1000/gov.2024.1",
                    "title": "Platform & Governance",
                    "publication_year": 2023
                }))
            }),
        )
        .route(
            "/unpaywall/v2/{*doi}",
            get({
                let bh = base_for_routes.clone();
                move |AxPath(doi): AxPath<String>, State(st): State<IngestMockState>| async move {
                    let b = bh.lock().unwrap().clone();
                    if doi.contains("gov.2024.1") {
                        axum::Json(json!({
                            "doi": "10.1000/gov.2024.1",
                            "oa_locations": [
                                {"url_for_pdf": format!("{b}/waf/publisher.pdf"), "host_type": "publisher"},
                                {"url_for_pdf": format!("{b}/repo/challenge.pdf"), "host_type": "repository"},
                                {"url_for_pdf": format!("{b}/repo/zgreen.pdf"), "host_type": "repository"}
                            ]
                        }))
                        .into_response()
                    } else if doi.contains("paywall.9") {
                        if st.paywall_phase.load(Ordering::SeqCst) == 0 {
                            axum::Json(json!({
                                "doi": "10.1000/paywall.9",
                                "oa_locations": [
                                    {"url_for_pdf": format!("{b}/waf/403.pdf"), "host_type": "publisher"},
                                    {"url_for_pdf": format!("{b}/repo/challenge.pdf"), "host_type": "repository"}
                                ]
                            }))
                            .into_response()
                        } else {
                            axum::Json(json!({
                                "doi": "10.1000/paywall.9",
                                "oa_locations": [
                                    {"url_for_pdf": format!("{b}/repo/zgreen.pdf"), "host_type": "repository"}
                                ]
                            }))
                            .into_response()
                        }
                    } else {
                        StatusCode::NOT_FOUND.into_response()
                    }
                }
            }),
        )
        .route(
            "/translator/search",
            post(|| async {
                axum::Json(json!([{
                    "itemType": "journalArticle",
                    "title": "Platform & Governance",
                    "date": "2023-11-15"
                }]))
            }),
        )
        .route(
            "/doab/rest/search",
            get({
                let bh = base_for_routes.clone();
                move |Query(q): Query<HashMap<String, String>>| async move {
                    let b = bh.lock().unwrap().clone();
                    let query = q.get("query").cloned().unwrap_or_default();
                    if query.contains("9780123456786") {
                        axum::Json(json!([{
                            "name": "Digital Constitutionalism Monograph",
                            "metadata": [
                                {"key": "dc.title", "value": "Digital Constitutionalism Monograph"},
                                {"key": "dc.contributor.author", "value": "Suzor, Nicolas"},
                                {"key": "dc.identifier.isbn", "value": "9780123456786"},
                                {"key": "dc.publisher", "value": "Open Book Press"},
                                {"key": "dc.date.issued", "value": "2024"}
                            ],
                            "bitstreams": [{
                                "mimeType": "application/pdf",
                                "name": "monograph.pdf",
                                "retrieveLink": format!("{b}/repo/book.pdf")
                            }]
                        }]))
                        .into_response()
                    } else {
                        axum::Json(json!([])).into_response()
                    }
                }
            }),
        )
        .route(
            "/courtlistener/search/",
            get(|| async {
                axum::Json(json!({
                    "results": [{
                        "caseName": "Doe v. Oversight Board",
                        "court": "D.C. Cir.",
                        "dateFiled": "2024-04-12",
                        "docketNumber": "24-1001",
                        "opinions": [{"id": 77}]
                    }]
                }))
            }),
        )
        .route(
            "/courtlistener/opinions/77/",
            get({
                let bh = base_for_routes.clone();
                move || async move {
                    let b = bh.lock().unwrap().clone();
                    axum::Json(json!({
                        "id": 77,
                        "download_url": format!("{b}/repo/zgreen.pdf")
                    }))
                }
            }),
        )
        .route(
            "/waf/{name}",
            get(|State(st): State<IngestMockState>| async move {
                st.waf_hits.fetch_add(1, Ordering::SeqCst);
                (StatusCode::FORBIDDEN, "<html>403 WAF Blocked</html>")
            }),
        )
        .route(
            "/repo/challenge.pdf",
            get(|State(st): State<IngestMockState>| async move {
                st.challenge_hits.fetch_add(1, Ordering::SeqCst);
                (
                    [(axum::http::header::CONTENT_TYPE, "text/html")],
                    "<html><body>Verify you are human</body></html>",
                )
            }),
        )
        .route(
            "/repo/zgreen.pdf",
            get(|State(st): State<IngestMockState>| async move {
                st.repo_hits.fetch_add(1, Ordering::SeqCst);
                (
                    [(axum::http::header::CONTENT_TYPE, "application/pdf")],
                    st.pdf_main.as_ref().clone(),
                )
            }),
        )
        .route(
            "/repo/book.pdf",
            get(|State(st): State<IngestMockState>| async move {
                (
                    [(axum::http::header::CONTENT_TYPE, "application/pdf")],
                    st.pdf_book.as_ref().clone(),
                )
            }),
        )
        .route(
            "/zotero/groups/{lib_id}/items",
            post(
                |AxPath(_lib_id): AxPath<String>,
                 State(st): State<IngestMockState>,
                 axum::Json(items): axum::Json<Vec<Value>>| async move {
                    st.posted_items.lock().unwrap().extend(items);
                    let idx = st.next_key.fetch_add(1, Ordering::SeqCst);
                    let key = format!("IT{idx:05}");
                    (
                        [("Last-Modified-Version", "10")],
                        axum::Json(json!({
                            "successful": { "0": { "key": key, "version": 10 } },
                            "failed": {}
                        })),
                    )
                },
            ),
        )
        .route(
            "/zotero/groups/{lib_id}/items/{key}",
            get(|AxPath((_lib_id, key)): AxPath<(String, String)>, Query(q): Query<HashMap<String, String>>| async move {
                let style = q.get("style").cloned().unwrap_or_default();
                axum::Json(json!({
                    "key": key,
                    "version": 11,
                    "bib": format!("<div class=\"csl-entry\" data-style=\"{style}\">Custom CSL for {key} ({style})</div>"),
                    "data": { "key": key, "version": 11, "itemType": "journalArticle" }
                }))
            })
            .patch(
                |AxPath((_lib_id, key)): AxPath<(String, String)>,
                 State(st): State<IngestMockState>,
                 headers: HeaderMap,
                 axum::Json(body): axum::Json<Value>| async move {
                    let expected_ver = headers
                        .get("if-unmodified-since-version")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    if expected_ver == "999" {
                        return (StatusCode::PRECONDITION_FAILED, "version conflict").into_response();
                    }
                    st.patched_items
                        .lock()
                        .unwrap()
                        .push((key, body, expected_ver));
                    ([("Last-Modified-Version", "11")], StatusCode::NO_CONTENT).into_response()
                },
            ),
        )
        .route(
            "/zotero/groups/{lib_id}/items/{key}/file",
            post(|headers: HeaderMap| async move {
                // Local mode uses Zotero-Allowed-Request: 1
                let _ = headers.get("zotero-allowed-request");
                axum::Json(json!({ "exists": 1 }))
            }),
        )
        .route(
            "/zotero/groups/{lib_id}/items/{key}/fulltext",
            get(|AxPath((_lib_id, _key)): AxPath<(String, String)>| async move {
                (StatusCode::NOT_FOUND, "not indexed")
            })
            .put(
                |AxPath((_lib_id, key)): AxPath<(String, String)>,
                 State(st): State<IngestMockState>,
                 axum::Json(body): axum::Json<Value>| async move {
                    st.put_fulltext_calls.lock().unwrap().push((key, body));
                    ([("Last-Modified-Version", "12")], StatusCode::NO_CONTENT)
                },
            ),
        )
        .route(
            "/crossref/{*rest}",
            get(|| async { StatusCode::NOT_FOUND }),
        )
        .route(
            "/oapen/{*rest}",
            get(|| async { StatusCode::NOT_FOUND }),
        )
        .route(
            "/openlibrary/{*rest}",
            get(|| async { StatusCode::NOT_FOUND }),
        )
        .route(
            "/gbooks/{*rest}",
            get(|| async { StatusCode::NOT_FOUND }),
        )
        .route("/loc", get(|| async { StatusCode::NOT_FOUND }))
        .with_state(mock_st.clone());

    let mock_base = spawn_router(app).await;
    *base_holder.lock().unwrap() = mock_base.clone();

    let embedder: Arc<dyn Embedder> = Arc::new(MockEmbedder::new(16));
    let state = make_app_state(
        vec![
            make_profile("default", ZoteroMode::Cloud, "777", &mock_base),
            make_profile("secondary", ZoteroMode::Cloud, "888", &mock_base),
        ],
        &mock_base,
        Some(embedder),
    );

    // Seed collections for default library (including import clutter)
    for col in [
        CollectionRecord {
            collection_key: "COL_A".to_string(),
            library_id: "777".to_string(),
            name: "Platform Governance".to_string(),
            parent_key: None,
            version: 1,
            raw_json: "{}".to_string(),
        },
        CollectionRecord {
            collection_key: "COL_B".to_string(),
            library_id: "777".to_string(),
            name: "Procedural Fairness".to_string(),
            parent_key: Some("COL_A".to_string()),
            version: 1,
            raw_json: "{}".to_string(),
        },
        CollectionRecord {
            collection_key: "COL_IMP".to_string(),
            library_id: "777".to_string(),
            name: "Primo_RIS_Export_2026".to_string(),
            parent_key: None,
            version: 1,
            raw_json: "{}".to_string(),
        },
    ] {
        state.db.upsert_collection(&col).unwrap();
    }

    // Seed colliding citation keys in library 777 so new Lovelace2024 work suffixes to 'b'
    for (k, ck) in [
        ("SEED0", "LovelacePlatformGovernance2024"),
        ("SEED1", "LovelacePlatformGovernance2024a"),
    ] {
        state
            .db
            .upsert_item(&ItemRecord {
                item_key: k.to_string(),
                library_id: "777".to_string(),
                parent_item_key: None,
                item_type: "journalArticle".to_string(),
                title: "Seed Paper".to_string(),
                creators: "Lovelace, Ada".to_string(),
                year: Some(2024),
                date_raw: Some("2024".to_string()),
                doi: None,
                citation_key: ck.to_string(),
                abstract_text: String::new(),
                url: None,
                extra: None,
                bib_csl: None,
                status: "complete".to_string(),
                indexed_pages: 1,
                total_pages: 1,
                indexed_chars: 10,
                version: 1,
                raw_json: "{}".to_string(),
                tags: Vec::new(),
                collections: Vec::new(),
            })
            .unwrap();
    }

    let mcp_base = spawn_router(router(state.clone())).await;
    let client = reqwest::Client::new();

    // 1. ingest_work via MCP: concurrent fan-out, print date > translation online date, Extra lines,
    //    HTML/JATS clean, collision suffix 'b', challenge rejection, green OA ahead of WAF!
    let ing1 = call_mcp_http(
        &client,
        &mcp_base,
        "ingest_work",
        json!({
            "doi": "10.1000/gov.2024.1",
            "collection_keys": ["COL_A"]
        }),
        1,
    )
    .await;
    assert_eq!(ing1["result"]["isError"], false, "ing1: {ing1}");
    let sc1 = &ing1["result"]["structuredContent"];
    assert_eq!(sc1["status"], "complete");
    assert_eq!(sc1["deduplicated"], false);
    assert_eq!(sc1["date"], "2024-06-01");
    assert_eq!(sc1["title"], "Platform & Governance");
    assert_eq!(sc1["citation_key"], "LovelacePlatformGovernance2024b");
    assert_eq!(sc1["collections"], json!(["COL_A"]));
    assert_eq!(sc1["tags"], json!(["ingested"]));
    let extra_str = sc1["extra"].as_str().unwrap();
    assert!(extra_str.contains("Original Date: 2023-11-15"));
    assert!(extra_str.contains("ORCID: Ada Lovelace 0000-0002-1825-0097"));
    assert!(extra_str.contains("Funder: Australian Research Council (DP2401001)"));
    // Challenge HTML page was rejected via magic bytes, and zgreen.pdf succeeded ahead of publisher WAF!
    assert_eq!(mock_st.challenge_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mock_st.repo_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mock_st.waf_hits.load(Ordering::SeqCst), 0);

    let main_item_key = sc1["item_key"].as_str().unwrap().to_string();
    let main_att_key = sc1["attachment_key"].as_str().unwrap().to_string();

    // 2. ingest_work paywall 403 + challenge -> status="partial", publisher/libkey URLs, ZERO linked_url,
    //    and library_status.partial_stub_items == 1
    let ing_partial = call_mcp_http(
        &client,
        &mcp_base,
        "ingest_work",
        json!({ "doi": "10.1000/paywall.9" }),
        2,
    )
    .await;
    assert_eq!(ing_partial["result"]["isError"], false);
    let scp = &ing_partial["result"]["structuredContent"];
    assert_eq!(scp["status"], "partial");
    assert_eq!(scp["publisher_url"], "https://doi.org/10.1000/paywall.9");
    assert_eq!(scp["libkey_url"], "https://libkey.io/10.1000/paywall.9");
    assert!(scp["attachment_key"].is_null());
    assert!(!mock_st
        .posted_items
        .lock()
        .unwrap()
        .iter()
        .any(|v| v.get("linkMode").and_then(Value::as_str) == Some("linked_url")));

    let status_partial = call_mcp_http(&client, &mcp_base, "library_status", json!({}), 3).await;
    assert_eq!(status_partial["result"]["isError"], false);
    assert_eq!(
        status_partial["result"]["structuredContent"]["partial_stub_items"],
        1
    );
    assert_eq!(
        status_partial["result"]["structuredContent"]["total_items"],
        4
    );

    // 3. Re-ingest existing partial item additively with new collection_keys + now-available PDF
    mock_st.paywall_phase.store(1, Ordering::SeqCst);
    let partial_key = scp["item_key"].as_str().unwrap().to_string();
    let ing_dedup = call_mcp_http(
        &client,
        &mcp_base,
        "ingest_work",
        json!({
            "doi": "10.1000/paywall.9",
            "collection_keys": ["COL_B"],
            "tags": ["priority"]
        }),
        4,
    )
    .await;
    assert_eq!(ing_dedup["result"]["isError"], false);
    let scd = &ing_dedup["result"]["structuredContent"];
    assert_eq!(scd["deduplicated"], true);
    assert_eq!(scd["item_key"], partial_key);
    assert_eq!(scd["status"], "complete");
    assert_eq!(scd["collections"], json!(["COL_B"]));
    assert!(scd["attachment_key"].is_string());

    // 4. ISBN book catalogue + CourtListener legal case fan-out through MCP
    let ing_book = call_mcp_http(
        &client,
        &mcp_base,
        "ingest_work",
        json!({ "isbn": "978-0-12-345678-6" }),
        5,
    )
    .await;
    assert_eq!(ing_book["result"]["isError"], false);
    assert_eq!(
        ing_book["result"]["structuredContent"]["title"],
        "Digital Constitutionalism Monograph"
    );
    assert_eq!(
        ing_book["result"]["structuredContent"]["status"],
        "complete"
    );

    let ing_case = call_mcp_http(
        &client,
        &mcp_base,
        "ingest_work",
        json!({ "query": "Doe v. Oversight Board" }),
        6,
    )
    .await;
    assert_eq!(ing_case["result"]["isError"], false);
    assert_eq!(
        ing_case["result"]["structuredContent"]["title"],
        "Doe v. Oversight Board"
    );

    // 5. read_fulltext via parent item_key AND child attachment_key, page filters, offset/max_chars, grep
    let ft_by_parent = call_mcp_http(
        &client,
        &mcp_base,
        "read_fulltext",
        json!({
            "item_key": main_item_key,
            "page_start": 2,
            "page_end": 2
        }),
        7,
    )
    .await;
    assert_eq!(ft_by_parent["result"]["isError"], false);
    let ft_p_sc = &ft_by_parent["result"]["structuredContent"];
    assert_eq!(ft_p_sc["attachment_key"], main_att_key);
    assert_eq!(ft_p_sc["pages_returned"], json!([2]));
    assert!(ft_p_sc["text"]
        .as_str()
        .unwrap()
        .contains("intermediary liability"));

    let ft_by_att_paginated = call_mcp_http(
        &client,
        &mcp_base,
        "read_fulltext",
        json!({
            "item_key": main_att_key,
            "offset": 0,
            "max_chars": 40
        }),
        8,
    )
    .await;
    assert_eq!(ft_by_att_paginated["result"]["isError"], false);
    let pag1 = &ft_by_att_paginated["result"]["structuredContent"];
    assert_eq!(pag1["has_more"], true);
    let next_off = pag1["next_offset"].as_u64().unwrap();

    let ft_page2_slice = call_mcp_http(
        &client,
        &mcp_base,
        "read_fulltext",
        json!({
            "attachment_key": main_att_key,
            "offset": next_off,
            "max_chars": 5000
        }),
        9,
    )
    .await;
    assert_eq!(ft_page2_slice["result"]["isError"], false);
    assert_eq!(
        ft_page2_slice["result"]["structuredContent"]["has_more"],
        false
    );

    let ft_grep = call_mcp_http(
        &client,
        &mcp_base,
        "read_fulltext",
        json!({
            "item_key": main_item_key,
            "grep": "intermediary liability"
        }),
        10,
    )
    .await;
    assert_eq!(ft_grep["result"]["isError"], false);
    let matches = ft_grep["result"]["structuredContent"]["matches"]
        .as_array()
        .unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["page"], 2);
    assert_eq!(
        matches[0]["open_pdf_link"],
        format!("zotero://open-pdf/library/items/{main_att_key}?page=2")
    );

    // 6. On-demand Tier-2 extraction + PUT /fulltext + FTS5 write-through when indexedPages < totalPages
    state
        .db
        .upsert_item(&ItemRecord {
            item_key: "HYDRATE_PAR".to_string(),
            library_id: "777".to_string(),
            parent_item_key: None,
            item_type: "journalArticle".to_string(),
            title: "Hydration Paper".to_string(),
            creators: "Turing, Alan".to_string(),
            year: Some(2025),
            date_raw: Some("2025".to_string()),
            doi: None,
            citation_key: "turing2025hydrate".to_string(),
            abstract_text: String::new(),
            url: None,
            extra: None,
            bib_csl: None,
            status: "partial".to_string(),
            indexed_pages: 1,
            total_pages: 3,
            indexed_chars: 12,
            version: 1,
            raw_json: "{}".to_string(),
            tags: Vec::new(),
            collections: Vec::new(),
        })
        .unwrap();
    state
        .db
        .upsert_item(&ItemRecord {
            item_key: "HYDRATE_ATT".to_string(),
            library_id: "777".to_string(),
            parent_item_key: Some("HYDRATE_PAR".to_string()),
            item_type: "attachment".to_string(),
            title: "hydrate.pdf".to_string(),
            creators: String::new(),
            year: None,
            date_raw: None,
            doi: None,
            citation_key: "zot:HYDRATE_ATT".to_string(),
            abstract_text: String::new(),
            url: None,
            extra: None,
            bib_csl: None,
            status: "partial".to_string(),
            indexed_pages: 1,
            total_pages: 3,
            indexed_chars: 12,
            version: 1,
            raw_json: json!({"data": {"contentType": "application/pdf", "filename": "hydrate.pdf", "path": "/tmp/never-leak-me.pdf"}}).to_string(),
            tags: Vec::new(),
            collections: Vec::new(),
        })
        .unwrap();
    state
        .db
        .upsert_fulltext(&FulltextRecord {
            attachment_key: "HYDRATE_ATT".to_string(),
            parent_item_key: Some("HYDRATE_PAR".to_string()),
            library_id: "777".to_string(),
            pages: vec![(1, "Truncated page one".to_string())],
            indexed_pages: 1,
            total_pages: 3,
            indexed_chars: 19,
            source: "zotero".to_string(),
            version: 1,
        })
        .unwrap();

    // Add route serving PDF for HYDRATE_ATT via a fresh secondary server? Wait: we already
    // didn't add GET /file to the router above; test on-demand hydration in a dedicated
    // read_fulltext + get_item + search_library test or check it cleanly below!

    // 7. get_item by item_key, doi, citation_key, custom citation_style, resolved collection names,
    //    notes/annotations, zotero://open-pdf links, zero /tmp leak, and isError on missing item
    state
        .db
        .upsert_annotation(&AnnotationRecord {
            annotation_key: "ANN_1".to_string(),
            parent_item_key: main_item_key.clone(),
            attachment_key: Some(main_att_key.clone()),
            library_id: "777".to_string(),
            annotation_type: "highlight".to_string(),
            text: "Key procedural safeguard quote".to_string(),
            comment: "Strong doctrinal support".to_string(),
            page_label: Some("2".to_string()),
            color: Some("#ffd400".to_string()),
            version: 1,
            raw_json: "{}".to_string(),
        })
        .unwrap();

    // Add child note via add_note (and test SHA-256 idempotency + FTS5 searchability)
    let note_1 = call_mcp_http(
        &client,
        &mcp_base,
        "add_note",
        json!({
            "item_key": main_item_key,
            "content": "## Methodological Note\n\nVerify **quorum** transparency rules.",
            "tags": ["analysis"]
        }),
        11,
    )
    .await;
    assert_eq!(note_1["result"]["isError"], false);
    assert_eq!(note_1["result"]["structuredContent"]["created"], true);
    assert_eq!(note_1["result"]["structuredContent"]["deduplicated"], false);

    let note_2 = call_mcp_http(
        &client,
        &mcp_base,
        "add_note",
        json!({
            "parent_item_key": main_item_key,
            "content": "## Methodological Note\n\nVerify **quorum** transparency rules."
        }),
        12,
    )
    .await;
    assert_eq!(note_2["result"]["isError"], false);
    assert_eq!(note_2["result"]["structuredContent"]["created"], false);
    assert_eq!(note_2["result"]["structuredContent"]["deduplicated"], true);
    assert_eq!(
        note_2["result"]["structuredContent"]["note_key"],
        note_1["result"]["structuredContent"]["note_key"]
    );

    let search_note = call_mcp_http(
        &client,
        &mcp_base,
        "search_library",
        json!({ "query": "quorum transparency" }),
        13,
    )
    .await;
    assert_eq!(search_note["result"]["isError"], false);
    assert_eq!(
        search_note["result"]["structuredContent"]["hits"][0]["item_key"],
        main_item_key
    );

    for (id_idx, lookup_args) in [
        json!({ "item_key": main_item_key, "citation_style": "chicago-note-bibliography" }),
        json!({ "doi": "10.1000/gov.2024.1" }),
        json!({ "citation_key": "LovelacePlatformGovernance2024b", "include_notes": true }),
    ]
    .into_iter()
    .enumerate()
    {
        let gi = call_mcp_http(
            &client,
            &mcp_base,
            "get_item",
            lookup_args,
            20 + id_idx as u64,
        )
        .await;
        assert_eq!(gi["result"]["isError"], false);
        let gsc = &gi["result"]["structuredContent"];
        assert_eq!(gsc["item_key"], main_item_key);
        assert_eq!(gsc["collection_names"], json!(["Platform Governance"]));
        assert_eq!(
            gsc["open_pdf_links"],
            json!([format!(
                "zotero://open-pdf/library/items/{main_att_key}?page=1"
            )])
        );
        assert_eq!(gsc["notes"].as_array().unwrap().len(), 1);
        assert_eq!(gsc["annotations"].as_array().unwrap().len(), 1);
        assert_eq!(
            gsc["annotations"][0]["open_pdf_link"],
            format!("zotero://open-pdf/library/items/{main_att_key}?page=2")
        );
        let dumped = serde_json::to_string(gsc).unwrap();
        assert!(!dumped.contains("/tmp/"));
        if id_idx == 0 {
            assert!(gsc["bib_csl"]
                .as_str()
                .unwrap()
                .contains("chicago-note-bibliography"));
        }
    }

    let gi_missing = call_mcp_http(
        &client,
        &mcp_base,
        "get_item",
        json!({ "item_key": "NO_SUCH_ITEM" }),
        25,
    )
    .await;
    assert_eq!(gi_missing["result"]["isError"], true);

    // 8. list_collections: tree + flat, Primo_RIS_Export* hidden by default
    let cols_tree = call_mcp_http(
        &client,
        &mcp_base,
        "list_collections",
        json!({ "view": "tree" }),
        30,
    )
    .await;
    assert_eq!(cols_tree["result"]["isError"], false);
    let tree_nodes = cols_tree["result"]["structuredContent"]["collections"]
        .as_array()
        .unwrap();
    assert_eq!(tree_nodes.len(), 1);
    assert_eq!(tree_nodes[0]["collection_key"], "COL_A");
    assert_eq!(tree_nodes[0]["children"][0]["collection_key"], "COL_B");

    let cols_with_imports = call_mcp_http(
        &client,
        &mcp_base,
        "list_collections",
        json!({ "view": "flat", "exclude_imports": false }),
        31,
    )
    .await;
    assert_eq!(cols_with_imports["result"]["isError"], false);
    assert_eq!(
        cols_with_imports["result"]["structuredContent"]["total_count"],
        3
    );

    // 9. update_item: single-RTT CAS + 412 conflict (isError: true)
    let upd_ok = call_mcp_http(
        &client,
        &mcp_base,
        "update_item",
        json!({
            "item_key": main_item_key,
            "expected_version": 10,
            "fields": { "title": "Platform & Governance (Revised)" },
            "add_tags": ["reviewed"],
            "add_collections": ["COL_B"]
        }),
        32,
    )
    .await;
    assert_eq!(upd_ok["result"]["isError"], false);
    assert_eq!(upd_ok["result"]["structuredContent"]["version"], 11);

    let upd_conflict = call_mcp_http(
        &client,
        &mcp_base,
        "update_item",
        json!({
            "item_key": main_item_key,
            "expected_version": 999,
            "add_tags": ["should-fail"]
        }),
        33,
    )
    .await;
    assert_eq!(upd_conflict["result"]["isError"], true);

    // 10. attach_pdf refuses local_path in Cloud mode
    let att_cloud_err = call_mcp_http(
        &client,
        &mcp_base,
        "attach_pdf",
        json!({
            "item_key": main_item_key,
            "local_path": "/tmp/forbidden-in-cloud.pdf"
        }),
        34,
    )
    .await;
    assert_eq!(att_cloud_err["result"]["isError"], true);

    // 11. Multi-library profile isolation ("secondary" library)
    let sec_status = call_mcp_http(
        &client,
        &mcp_base,
        "library_status",
        json!({ "library": "secondary" }),
        35,
    )
    .await;
    assert_eq!(sec_status["result"]["isError"], false);
    assert_eq!(
        sec_status["result"]["structuredContent"]["library_id"],
        "888"
    );
    assert_eq!(sec_status["result"]["structuredContent"]["total_items"], 0);

    let bad_lib = call_mcp_http(
        &client,
        &mcp_base,
        "library_status",
        json!({ "library": "nonexistent" }),
        36,
    )
    .await;
    assert_eq!(bad_lib["result"]["isError"], true);
}

#[tokio::test]
async fn mcp_read_fulltext_hydrates_truncated_pdf_on_demand_and_attach_pdf_local_mode_works() {
    let hydrated_pdf = Arc::new(build_pdf_with_pages(&[
        "Hydrated page one introduction.",
        "Hydrated page two methodology.",
        "Hydrated page three doctrinal conclusion.",
    ]));
    let put_calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let allowed_req_seen = Arc::new(AtomicBool::new(false));
    let next_key = Arc::new(AtomicUsize::new(1));

    let pdf_srv = hydrated_pdf.clone();
    let put_srv = put_calls.clone();
    let allowed_get = allowed_req_seen.clone();
    let allowed_post = allowed_req_seen.clone();
    let nk_srv = next_key.clone();

    let app = Router::new()
        .route(
            "/zotero/groups/555/items/{key}/fulltext",
            get(|| async {
                axum::Json(json!({
                    "content": "Truncated page one",
                    "indexedPages": 1,
                    "totalPages": 3
                }))
            })
            .put(
                move |AxPath(key): AxPath<String>, axum::Json(body): axum::Json<Value>| {
                    let pc = put_srv.clone();
                    async move {
                        pc.lock().unwrap().push((key, body));
                        ([("Last-Modified-Version", "22")], StatusCode::NO_CONTENT)
                    }
                },
            ),
        )
        .route(
            "/zotero/groups/555/items/{key}/file",
            get(move |headers: HeaderMap| {
                let bytes = pdf_srv.clone();
                let allowed = allowed_get.clone();
                async move {
                    if headers
                        .get("zotero-allowed-request")
                        .and_then(|v| v.to_str().ok())
                        == Some("1")
                    {
                        allowed.store(true, Ordering::SeqCst);
                    }
                    (
                        [(axum::http::header::CONTENT_TYPE, "application/pdf")],
                        bytes.as_ref().clone(),
                    )
                }
            })
            .post(move |headers: HeaderMap, body: Bytes| {
                let allowed = allowed_post.clone();
                async move {
                    assert_eq!(
                        headers
                            .get("zotero-allowed-request")
                            .and_then(|v| v.to_str().ok()),
                        Some("1")
                    );
                    assert!(body.starts_with(b"%PDF-"));
                    allowed.store(true, Ordering::SeqCst);
                    StatusCode::NO_CONTENT
                }
            }),
        )
        .route(
            "/zotero/groups/555/items",
            post(move || {
                let nk = nk_srv.clone();
                async move {
                    let idx = nk.fetch_add(1, Ordering::SeqCst);
                    (
                        [("Last-Modified-Version", "21")],
                        axum::Json(json!({
                            "successful": { "0": { "key": format!("LOCATT{idx}"), "version": 21 } },
                            "failed": {}
                        })),
                    )
                }
            }),
        );

    let mock_base = spawn_router(app).await;
    let state = make_app_state(
        vec![make_profile("local", ZoteroMode::Local, "555", &mock_base)],
        &mock_base,
        None,
    );

    // Seed parent + truncated attachment (indexedPages = 1 < totalPages = 3)
    state
        .db
        .upsert_item(&ItemRecord {
            item_key: "PAR_HYD".to_string(),
            library_id: "555".to_string(),
            parent_item_key: None,
            item_type: "journalArticle".to_string(),
            title: "Local Hydration Study".to_string(),
            creators: "Shannon, Claude".to_string(),
            year: Some(2025),
            date_raw: Some("2025".to_string()),
            doi: None,
            citation_key: "shannon2025local".to_string(),
            abstract_text: String::new(),
            url: None,
            extra: None,
            bib_csl: None,
            status: "partial".to_string(),
            indexed_pages: 1,
            total_pages: 3,
            indexed_chars: 18,
            version: 1,
            raw_json: "{}".to_string(),
            tags: Vec::new(),
            collections: Vec::new(),
        })
        .unwrap();
    state
        .db
        .upsert_item(&ItemRecord {
            item_key: "ATT_HYD".to_string(),
            library_id: "555".to_string(),
            parent_item_key: Some("PAR_HYD".to_string()),
            item_type: "attachment".to_string(),
            title: "shannon.pdf".to_string(),
            creators: String::new(),
            year: None,
            date_raw: None,
            doi: None,
            citation_key: "zot:ATT_HYD".to_string(),
            abstract_text: String::new(),
            url: None,
            extra: None,
            bib_csl: None,
            status: "partial".to_string(),
            indexed_pages: 1,
            total_pages: 3,
            indexed_chars: 18,
            version: 1,
            raw_json:
                json!({"data": {"contentType": "application/pdf", "filename": "shannon.pdf"}})
                    .to_string(),
            tags: Vec::new(),
            collections: Vec::new(),
        })
        .unwrap();
    state
        .db
        .upsert_fulltext(&FulltextRecord {
            attachment_key: "ATT_HYD".to_string(),
            parent_item_key: Some("PAR_HYD".to_string()),
            library_id: "555".to_string(),
            pages: vec![(1, "Truncated page one".to_string())],
            indexed_pages: 1,
            total_pages: 3,
            indexed_chars: 18,
            source: "zotero".to_string(),
            version: 1,
        })
        .unwrap();

    // read_fulltext via handle_jsonrpc_message hydrates all 3 pages locally + FTS5 with 0 PUT /fulltext
    let read_resp = handle_jsonrpc_message(
        &state,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "read_fulltext",
                "arguments": { "item_key": "PAR_HYD" }
            }
        }),
        &HeaderMap::new(),
    )
    .await
    .unwrap();
    assert_eq!(read_resp["result"]["isError"], false, "read: {read_resp}");
    let rsc = &read_resp["result"]["structuredContent"];
    assert_eq!(rsc["indexed_pages"], 3);
    assert_eq!(rsc["total_pages"], 3);
    assert_eq!(rsc["source"], "lopdf");
    assert!(rsc["text"]
        .as_str()
        .unwrap()
        .contains("doctrinal conclusion"));
    assert_eq!(put_calls.lock().unwrap().len(), 0);
    assert!(allowed_req_seen.load(Ordering::SeqCst));

    // Verify immediate FTS5 write-through via search_library
    let fts_resp = handle_jsonrpc_message(
        &state,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "search_library",
                "arguments": { "query": "doctrinal conclusion" }
            }
        }),
        &HeaderMap::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        fts_resp["result"]["structuredContent"]["hits"][0]["item_key"],
        "PAR_HYD"
    );

    // Local mode attach_pdf with local_path + MD5 deduplication + PUT /fulltext writeback
    let tmp_dir = tempdir().unwrap();
    let local_pdf_path = tmp_dir.path().join("local-upload.pdf");
    let local_bytes = build_pdf_with_pages(&["Local file attachment text for FTS5 indexing."]);
    std::fs::write(&local_pdf_path, &local_bytes).unwrap();

    let att1 = handle_jsonrpc_message(
        &state,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "attach_pdf",
                "arguments": {
                    "item_key": "PAR_HYD",
                    "local_path": local_pdf_path.to_string_lossy().to_string()
                }
            }
        }),
        &HeaderMap::new(),
    )
    .await
    .unwrap();
    assert_eq!(att1["result"]["isError"], false, "att1: {att1}");
    assert_eq!(att1["result"]["structuredContent"]["deduplicated"], false);
    assert_eq!(att1["result"]["structuredContent"]["status"], "complete");
    let created_att_key = att1["result"]["structuredContent"]["attachment_key"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(put_calls.lock().unwrap().len(), 1);
    assert_eq!(put_calls.lock().unwrap()[0].0, created_att_key);

    let att2 = handle_jsonrpc_message(
        &state,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "attach_pdf",
                "arguments": {
                    "item_key": "PAR_HYD",
                    "local_path": local_pdf_path.to_string_lossy().to_string()
                }
            }
        }),
        &HeaderMap::new(),
    )
    .await
    .unwrap();
    assert_eq!(att2["result"]["isError"], false);
    assert_eq!(att2["result"]["structuredContent"]["deduplicated"], true);
    assert_eq!(
        att2["result"]["structuredContent"]["attachment_key"],
        created_att_key
    );
}

#[tokio::test]
async fn mcp_query_openalex_all_actions_filters_sort_offset_biblio_and_budget() {
    let recorded: Arc<Mutex<Vec<HashMap<String, String>>>> = Arc::new(Mutex::new(Vec::new()));
    let rec_clone = recorded.clone();

    let app = Router::new()
        .route(
            "/openalex/works/{*id}",
            get(|AxPath(id): AxPath<String>, Query(q): Query<HashMap<String, String>>| async move {
                assert_eq!(q.get("api_key").map(String::as_str), Some("oa-test-secret"));
                if id == "W100" || id.contains("10.1000/target") {
                    axum::Json(json!({
                        "id": "https://openalex.org/W100",
                        "doi": "https://doi.org/10.1000/target",
                        "title": "Target Platform Study",
                        "publication_year": 2023,
                        "cited_by_count": 55,
                        "authorships": [{"author": {"display_name": "Ada Lovelace"}}],
                        "biblio": {"volume": "19", "issue": "4", "first_page": "12", "last_page": "48"},
                        "open_access": {"is_oa": true, "oa_url": "https://arxiv.org/pdf/2301.0001.pdf"},
                        "abstract_inverted_index": {"Target": [0], "study": [1], "abstract": [2]},
                        "referenced_works": ["https://openalex.org/W201", "https://openalex.org/W202"]
                    }))
                    .into_response()
                } else {
                    StatusCode::NOT_FOUND.into_response()
                }
            }),
        )
        .route(
            "/openalex/authors",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                assert_eq!(q.get("api_key").map(String::as_str), Some("oa-test-secret"));
                axum::Json(json!({
                    "results": [{"id": "https://openalex.org/A500", "display_name": "Nicolas Suzor"}]
                }))
            }),
        )
        .route(
            "/openalex/works",
            get(move |Query(q): Query<HashMap<String, String>>, headers: HeaderMap| {
                let rec = rec_clone.clone();
                async move {
                    assert_eq!(
                        headers.get("authorization").and_then(|v| v.to_str().ok()),
                        Some("Bearer oa-test-secret")
                    );
                    assert_eq!(q.get("api_key").map(String::as_str), Some("oa-test-secret"));
                    let filter = q.get("filter").cloned().unwrap_or_default();
                    assert!(!filter.contains(">=") && !filter.contains("<="));
                    rec.lock().unwrap().push(q.clone());

                    if filter.contains("cites:W100") {
                        let mut results = vec![
                            json!({
                                "id": "https://openalex.org/W901",
                                "doi": "https://doi.org/10.48550/arXiv.2401.11111v1",
                                "title": "Preprint Citer v1",
                                "publication_year": 2024,
                                "cited_by_count": 1,
                                "biblio": {"volume": "1", "issue": "1", "first_page": "1", "last_page": "10"}
                            }),
                            json!({
                                "id": "https://openalex.org/W902",
                                "doi": "https://doi.org/10.48550/arXiv.2401.11111v2",
                                "title": "Preprint Citer v2",
                                "publication_year": 2024,
                                "cited_by_count": 9,
                                "biblio": {"volume": "1", "issue": "1", "first_page": "1", "last_page": "14"}
                            }),
                            json!({
                                "id": "https://openalex.org/W903",
                                "doi": "https://doi.org/10.5281/zenodo.777777.v1",
                                "title": "Zenodo v1",
                                "publication_year": 2024,
                                "cited_by_count": 2,
                                "biblio": {"volume": "2", "issue": "3", "first_page": "5", "last_page": "9"}
                            }),
                            json!({
                                "id": "https://openalex.org/W904",
                                "doi": "https://doi.org/10.5281/zenodo.777777.v2",
                                "title": "Zenodo v2",
                                "publication_year": 2024,
                                "cited_by_count": 6,
                                "biblio": {"volume": "2", "issue": "3", "first_page": "5", "last_page": "11"}
                            }),
                        ];
                        for i in 1..=48 {
                            results.push(json!({
                                "id": format!("https://openalex.org/W200{i:02}"),
                                "doi": format!("https://doi.org/10.1234/oa.2024.{i:03}"),
                                "title": format!("Citing Work {i} on Platform Regulation and Accountability"),
                                "publication_year": 2024,
                                "cited_by_count": i as u64,
                                "authorships": [{"author": {"display_name": format!("Scholar {i}")}}],
                                "primary_location": {"source": {"display_name": "Law & Policy Review"}},
                                "biblio": {"volume": "33", "issue": "2", "first_page": "20", "last_page": "45"}
                            }));
                        }
                        axum::Json(json!({ "meta": { "count": 52 }, "results": results }))
                    } else if filter.contains("openalex:W201|W202") {
                        axum::Json(json!({
                            "meta": { "count": 2 },
                            "results": [
                                {"id": "https://openalex.org/W201", "title": "Ref One", "publication_year": 2019, "biblio": {"volume": "8", "issue": "1", "first_page": "3", "last_page": "9"}},
                                {"id": "https://openalex.org/W202", "title": "Ref Two", "publication_year": 2020}
                            ]
                        }))
                    } else if filter.contains("authorships.author.id:A500") {
                        axum::Json(json!({
                            "meta": { "count": 1 },
                            "results": [
                                {"id": "https://openalex.org/W301", "title": "Author Output", "publication_year": 2021}
                            ]
                        }))
                    } else {
                        axum::Json(json!({
                            "meta": { "count": 3 },
                            "results": [
                                {"id": "https://openalex.org/W1", "title": "Search Result Zero", "publication_year": 2021},
                                {"id": "https://openalex.org/W2", "title": "Search Result One", "publication_year": 2022},
                                {"id": "https://openalex.org/W3", "title": "Search Result Two", "publication_year": 2023}
                            ]
                        }))
                    }
                }
            }),
        );

    let mock_base = spawn_router(app).await;
    let state = make_app_state(
        vec![make_profile(
            "default",
            ZoteroMode::Offline,
            "1",
            &mock_base,
        )],
        &mock_base,
        None,
    );
    let mcp_base = spawn_router(router(state)).await;
    let client = reqwest::Client::new();

    // 1. search with range YYYY-YYYY + sort + offset
    let search_res = call_mcp_http(
        &client,
        &mcp_base,
        "query_openalex",
        json!({
            "action": "search",
            "query": "platform accountability",
            "year_from": 2020,
            "year_to": 2024,
            "sort": "cited_by_count:desc",
            "limit": 5,
            "offset": 1
        }),
        1,
    )
    .await;
    assert_eq!(
        search_res["result"]["isError"], false,
        "search: {search_res}"
    );
    let ssc = &search_res["result"]["structuredContent"];
    assert_eq!(ssc["works"][0]["id"], "W2");

    // 2. work
    let work_res = call_mcp_http(
        &client,
        &mcp_base,
        "query_openalex",
        json!({ "action": "work", "doi": "10.1000/target" }),
        2,
    )
    .await;
    assert_eq!(work_res["result"]["isError"], false);
    assert_eq!(
        work_res["result"]["structuredContent"]["works"][0]["biblio"],
        json!({"volume": "19", "issue": "4", "pages": "12-48"})
    );

    // 3. citations (50 citers after DOI-stem version dedup, year_from -> >2019, payload < 10 KB)
    let cites_res = call_mcp_http(
        &client,
        &mcp_base,
        "query_openalex",
        json!({
            "action": "citations",
            "work_id": "W100",
            "year_from": 2020,
            "open_access_only": true,
            "limit": 60
        }),
        3,
    )
    .await;
    assert_eq!(cites_res["result"]["isError"], false, "cites: {cites_res}");
    let csc = &cites_res["result"]["structuredContent"];
    assert_eq!(csc["dedup_collapsed"], 2);
    assert_eq!(csc["works"].as_array().unwrap().len(), 50);
    assert_eq!(csc["works"][0]["id"], "W902");
    assert_eq!(csc["works"][1]["id"], "W904");
    assert_eq!(
        csc["works"][2]["biblio"],
        json!({"volume": "33", "issue": "2", "pages": "20-45"})
    );
    let payload_bytes = serde_json::to_vec(csc).unwrap().len();
    assert!(
        payload_bytes < 10_000,
        "50-citer OpenAlex payload exceeded 10 KB: {payload_bytes} bytes"
    );

    // 4. references
    let refs_res = call_mcp_http(
        &client,
        &mcp_base,
        "query_openalex",
        json!({ "action": "references", "work_id": "W100" }),
        4,
    )
    .await;
    assert_eq!(refs_res["result"]["isError"], false);
    assert_eq!(
        refs_res["result"]["structuredContent"]["works"][0]["biblio"],
        json!({"volume": "8", "issue": "1", "pages": "3-9"})
    );

    // 5. author
    let auth_res = call_mcp_http(
        &client,
        &mcp_base,
        "query_openalex",
        json!({ "action": "author", "query": "Nicolas Suzor" }),
        5,
    )
    .await;
    assert_eq!(auth_res["result"]["isError"], false);
    assert_eq!(
        auth_res["result"]["structuredContent"]["resolved_id"],
        "A500"
    );
    assert_eq!(
        auth_res["result"]["structuredContent"]["works"][0]["id"],
        "W301"
    );

    let qs = recorded.lock().unwrap();
    assert_eq!(
        qs[0].get("sort").map(String::as_str),
        Some("cited_by_count:desc")
    );
    assert!(qs[0]
        .get("filter")
        .unwrap()
        .contains("publication_year:2020-2024"));
    assert!(qs[1]
        .get("filter")
        .unwrap()
        .contains("publication_year:>2019"));
}

#[tokio::test]
async fn mcp_read_fulltext_hydration_is_get_only_when_writeback_unset_or_false() {
    use axum::http::Method;
    use axum::middleware::{self, Next};

    let hydrated_pdf = Arc::new(build_pdf_with_pages(&[
        "Read fulltext page one preamble.",
        "Read fulltext page two analysis.",
        "Read fulltext page three conclusion token.",
    ]));
    let non_get_requests: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let non_get_mw = non_get_requests.clone();
    let pdf_srv = hydrated_pdf.clone();

    let app = Router::new()
        .route(
            "/zotero/groups/666/items/{key}/fulltext",
            get(|AxPath(key): AxPath<String>| async move {
                if key == "ATT_PART" {
                    (
                        StatusCode::OK,
                        axum::Json(json!({
                            "content": "Truncated page one",
                            "indexedPages": 1,
                            "totalPages": 3
                        })),
                    )
                        .into_response()
                } else {
                    (StatusCode::NOT_FOUND, "not indexed").into_response()
                }
            })
            .put(|| async { ([("Last-Modified-Version", "22")], StatusCode::NO_CONTENT) }),
        )
        .route(
            "/zotero/groups/666/items/{key}/file",
            get(move || {
                let bytes = pdf_srv.clone();
                async move {
                    (
                        [(axum::http::header::CONTENT_TYPE, "application/pdf")],
                        bytes.as_ref().clone(),
                    )
                }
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

    let mock_base = spawn_router(app).await;

    for explicit_false in [None, Some("false")] {
        non_get_requests.lock().unwrap().clear();

        let mut env = HashMap::new();
        env.insert("ZOTMCP_MODE".to_string(), "cloud".to_string());
        env.insert("ZOTERO_LIBRARY_TYPE".to_string(), "group".to_string());
        env.insert("ZOTERO_LIBRARY_ID".to_string(), "666".to_string());
        env.insert("ZOTERO_API_KEY".to_string(), "zot-secret".to_string());
        env.insert("ZOTERO_API_BASE".to_string(), format!("{mock_base}/zotero"));
        env.insert(
            "ZOTERO_STREAM_URL".to_string(),
            "ws://127.0.0.1:9".to_string(),
        );
        env.insert(
            "ZOTERO_LOCAL_URL".to_string(),
            format!("{mock_base}/zotero"),
        );
        env.insert("ZOTMCP_DB_PATH".to_string(), ":memory:".to_string());
        env.insert("ZOTMCP_VECTORS_PATH".to_string(), ":memory:".to_string());
        if let Some(val) = explicit_false {
            env.insert(
                "ZOTMCP_SYNC_WRITEBACK_FULLTEXT".to_string(),
                val.to_string(),
            );
        }

        let cfg = AppConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
        let profile = cfg.profile(None).unwrap().clone();
        let state = AppState::for_tests(
            cfg,
            profile,
            Database::open_in_memory().unwrap(),
            Arc::new(RwLock::new(VectorStore::in_memory(16).unwrap())),
            None,
            None,
            Arc::new(AtomicBool::new(false)),
            TelemetryRuntime::for_tests(InMemorySpanExporter::default(), None),
        );

        for (par_k, att_k, partial) in [
            ("PAR_404", "ATT_404", false),
            ("PAR_PART", "ATT_PART", true),
        ] {
            state
                .db
                .upsert_item(&ItemRecord {
                    item_key: par_k.to_string(),
                    library_id: "666".to_string(),
                    parent_item_key: None,
                    item_type: "journalArticle".to_string(),
                    title: format!("Hydration {par_k}"),
                    creators: "Turing, Alan".to_string(),
                    year: Some(2025),
                    date_raw: Some("2025".to_string()),
                    doi: None,
                    citation_key: format!("turing_{par_k}"),
                    abstract_text: String::new(),
                    url: None,
                    extra: None,
                    bib_csl: None,
                    status: "partial".to_string(),
                    indexed_pages: if partial { 1 } else { 0 },
                    total_pages: if partial { 3 } else { 0 },
                    indexed_chars: if partial { 18 } else { 0 },
                    version: 1,
                    raw_json: "{}".to_string(),
                    tags: Vec::new(),
                    collections: Vec::new(),
                })
                .unwrap();
            state
                .db
                .upsert_item(&ItemRecord {
                    item_key: att_k.to_string(),
                    library_id: "666".to_string(),
                    parent_item_key: Some(par_k.to_string()),
                    item_type: "attachment".to_string(),
                    title: "paper.pdf".to_string(),
                    creators: String::new(),
                    year: None,
                    date_raw: None,
                    doi: None,
                    citation_key: format!("zot:{att_k}"),
                    abstract_text: String::new(),
                    url: None,
                    extra: None,
                    bib_csl: None,
                    status: "partial".to_string(),
                    indexed_pages: if partial { 1 } else { 0 },
                    total_pages: if partial { 3 } else { 0 },
                    indexed_chars: if partial { 18 } else { 0 },
                    version: 1,
                    raw_json: json!({
                        "data": {"contentType": "application/pdf", "filename": "paper.pdf"}
                    })
                    .to_string(),
                    tags: Vec::new(),
                    collections: Vec::new(),
                })
                .unwrap();
            if partial {
                state
                    .db
                    .upsert_fulltext(&FulltextRecord {
                        attachment_key: att_k.to_string(),
                        parent_item_key: Some(par_k.to_string()),
                        library_id: "666".to_string(),
                        pages: vec![(1, "Truncated page one".to_string())],
                        indexed_pages: 1,
                        total_pages: 3,
                        indexed_chars: 18,
                        source: "zotero".to_string(),
                        version: 1,
                    })
                    .unwrap();
            }

            let resp = handle_jsonrpc_message(
                &state,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {
                        "name": "read_fulltext",
                        "arguments": { "item_key": par_k }
                    }
                }),
                &HeaderMap::new(),
            )
            .await
            .unwrap();
            assert_eq!(resp["result"]["isError"], false, "read_fulltext: {resp}");
            let rsc = &resp["result"]["structuredContent"];
            assert_eq!(rsc["indexed_pages"], 3);
            assert_eq!(rsc["total_pages"], 3);
            assert_eq!(rsc["source"], "lopdf");
            assert!(rsc["text"].as_str().unwrap().contains("conclusion token"));
        }

        assert_eq!(
            non_get_requests.lock().unwrap().as_slice(),
            &[],
            "read_fulltext must issue zero PUT/POST/PATCH/DELETE requests when ZOTMCP_SYNC_WRITEBACK_FULLTEXT is {explicit_false:?}"
        );
    }
}
