//! Hermetic 18-case scholarly ingestion and deduplication benchmark (`T01..T08`, `M1..M6`, `N1..N4`).
//! Runs strictly against local in-process `axum` mock servers and ephemeral SQLite storage
//! via MCP `POST /mcp` (`tools/call` `ingest_work`) with Draft 2020-12 schema validation.

use std::collections::BTreeMap;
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
use zotmcp::db::{Database, ItemRecord};
use zotmcp::mcp::router;
use zotmcp::telemetry::TelemetryRuntime;
use zotmcp::tools::AppState;
use zotmcp::vectors::VectorStore;

const TEST_LIB_ID: &str = "9000001";

fn build_pdf_with_text(text: &str) -> Vec<u8> {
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
            Operation::new("Tj", vec![Object::string_literal(text.to_string())]),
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
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1_i64,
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

async fn call_ingest(
    client: &reqwest::Client,
    mcp_base: &str,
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
                "name": "ingest_work",
                "arguments": arguments
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    resp.json().await.unwrap()
}

fn unwrap_tool_ok(rpc: &Value) -> Value {
    assert!(
        rpc.get("error").is_none(),
        "unexpected JSON-RPC error: {rpc}"
    );
    let res = rpc.get("result").expect("missing result");
    assert_eq!(
        res.get("isError").and_then(Value::as_bool),
        Some(false),
        "expected isError=false, got: {rpc}"
    );
    res.get("structuredContent")
        .cloned()
        .expect("missing structuredContent")
}

#[derive(Clone)]
struct BenchMockState {
    base_url: Arc<RwLock<String>>,
    oa_pdf: Arc<Vec<u8>>,
    next_key: Arc<AtomicUsize>,
    version: Arc<AtomicUsize>,
    posted_items: Arc<Mutex<Vec<Value>>>,
    patched_items: Arc<Mutex<Vec<(String, Value)>>>,
}

impl BenchMockState {
    fn new(oa_pdf: Vec<u8>) -> Self {
        Self {
            base_url: Arc::new(RwLock::new(String::new())),
            oa_pdf: Arc::new(oa_pdf),
            next_key: Arc::new(AtomicUsize::new(1)),
            version: Arc::new(AtomicUsize::new(100)),
            posted_items: Arc::new(Mutex::new(Vec::new())),
            patched_items: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn base(&self) -> String {
        self.base_url.read().unwrap().clone()
    }

    fn parent_posts(&self) -> Vec<Value> {
        self.posted_items
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v.get("itemType").and_then(Value::as_str) != Some("attachment"))
            .cloned()
            .collect()
    }

    fn linked_url_posts(&self) -> Vec<Value> {
        self.posted_items
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v.get("linkMode").and_then(Value::as_str) == Some("linked_url"))
            .cloned()
            .collect()
    }

    fn reset_logs(&self) {
        self.posted_items.lock().unwrap().clear();
        self.patched_items.lock().unwrap().clear();
    }
}

fn build_mock_router(state: BenchMockState) -> Router {
    Router::new()
        // Zotero API v3 mock
        .route(
            "/zotero/groups/{lib_id}/items",
            post(mock_zotero_post_items),
        )
        .route(
            "/zotero/groups/{lib_id}/items/{key}",
            axum::routing::patch(mock_zotero_patch_item),
        )
        .route(
            "/zotero/groups/{lib_id}/items/{key}/file",
            post(mock_zotero_upload_file),
        )
        .route(
            "/zotero/groups/{lib_id}/items/{key}/fulltext",
            axum::routing::put(mock_zotero_put_fulltext),
        )
        .route("/zotero/upload-sink", post(mock_upload_sink))
        // Crossref mock
        .route("/crossref/works/{*doi}", get(mock_crossref_doi))
        .route("/crossref/works", get(mock_crossref_query))
        // OpenAlex mock
        .route("/openalex/works/{*rest}", get(mock_openalex_doi))
        .route("/openalex/works", get(mock_openalex_query))
        // Unpaywall mock
        .route("/unpaywall/v2/{*doi}", get(mock_unpaywall_doi))
        // Translation server mock
        .route("/translator/search", post(mock_translator_search))
        .route("/translator/web", post(mock_translator_web))
        // OpenLibrary / Google Books / LoC / DOAB / OAPEN / CourtListener / arXiv mocks
        .route("/openlibrary/api/books", get(mock_openlibrary_books))
        .route("/openlibrary/search.json", get(mock_empty_json_docs))
        .route("/gbooks/volumes", get(mock_empty_json_items))
        .route("/loc", get(mock_empty_xml))
        .route("/doab/rest/search", get(mock_empty_json_array))
        .route("/oapen/rest/search", get(mock_empty_json_array))
        .route("/courtlistener/search/", get(mock_empty_json_results))
        .route("/arxiv/query", get(mock_empty_xml))
        // PDF & WAF endpoints
        .route("/pdfs/poell-2019.pdf", get(mock_oa_pdf))
        .route("/pdfs/waf-blocked.pdf", get(mock_waf_html))
        .with_state(state)
}

async fn mock_zotero_post_items(
    State(st): State<BenchMockState>,
    AxPath(_lib_id): AxPath<String>,
    body: Bytes,
) -> impl IntoResponse {
    let payload: Vec<Value> = serde_json::from_slice(&body).unwrap_or_default();
    let mut successful = serde_json::Map::new();
    for (idx, item) in payload.into_iter().enumerate() {
        st.posted_items.lock().unwrap().push(item.clone());
        let seq = st.next_key.fetch_add(1, Ordering::SeqCst);
        let ver = st.version.fetch_add(1, Ordering::SeqCst);
        let key = format!("NEW{seq:05}");
        let mut data = item;
        if let Some(obj) = data.as_object_mut() {
            obj.insert("key".to_string(), json!(key));
            obj.insert("version".to_string(), json!(ver));
        }
        successful.insert(
            idx.to_string(),
            json!({
                "key": key,
                "version": ver,
                "data": data,
            }),
        );
    }
    let ver = st.version.load(Ordering::SeqCst);
    let mut headers = HeaderMap::new();
    headers.insert("Last-Modified-Version", ver.to_string().parse().unwrap());
    (
        StatusCode::OK,
        headers,
        axum::Json(json!({
            "successful": successful,
            "unchanged": {},
            "failed": {}
        })),
    )
}

async fn mock_zotero_patch_item(
    State(st): State<BenchMockState>,
    AxPath((_lib_id, key)): AxPath<(String, String)>,
    body: Bytes,
) -> impl IntoResponse {
    let patch: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    st.patched_items.lock().unwrap().push((key, patch));
    let ver = st.version.fetch_add(1, Ordering::SeqCst);
    let mut headers = HeaderMap::new();
    headers.insert("Last-Modified-Version", ver.to_string().parse().unwrap());
    (StatusCode::NO_CONTENT, headers, Bytes::new())
}

async fn mock_zotero_upload_file(
    State(st): State<BenchMockState>,
    AxPath((_lib_id, _key)): AxPath<(String, String)>,
    body: Bytes,
) -> impl IntoResponse {
    let text = String::from_utf8_lossy(&body);
    let ver = st.version.fetch_add(1, Ordering::SeqCst);
    let mut headers = HeaderMap::new();
    headers.insert("Last-Modified-Version", ver.to_string().parse().unwrap());
    if text.contains("upload=1") || text.contains("upload=BENCH") {
        return (StatusCode::NO_CONTENT, headers, Bytes::new());
    }
    (
        StatusCode::OK,
        headers,
        Bytes::from(
            json!({
                "url": format!("{}/zotero/upload-sink", st.base()),
                "contentType": "application/pdf",
                "prefix": "",
                "suffix": "",
                "uploadKey": "BENCHKEY1"
            })
            .to_string(),
        ),
    )
}

async fn mock_upload_sink() -> impl IntoResponse {
    (StatusCode::CREATED, Bytes::new())
}

async fn mock_zotero_put_fulltext(State(st): State<BenchMockState>) -> impl IntoResponse {
    let ver = st.version.fetch_add(1, Ordering::SeqCst);
    let mut headers = HeaderMap::new();
    headers.insert("Last-Modified-Version", ver.to_string().parse().unwrap());
    (StatusCode::NO_CONTENT, headers, Bytes::new())
}

async fn mock_crossref_doi(AxPath(raw_doi): AxPath<String>) -> impl IntoResponse {
    let doi = urlencoding::decode(&raw_doi)
        .map(std::borrow::Cow::into_owned)
        .unwrap_or(raw_doi)
        .to_ascii_lowercase();
    match doi.as_str() {
        "10.14763/2019.4.1425" => (
            StatusCode::OK,
            axum::Json(json!({
                "message": {
                    "type": "journal-article",
                    "DOI": "10.14763/2019.4.1425",
                    "title": ["Platformisation"],
                    "author": [
                        {"given": "Thomas", "family": "Poell"},
                        {"given": "David", "family": "Nieborg"},
                        {"given": "José", "family": "van Dijck"}
                    ],
                    "container-title": ["Internet Policy Review"],
                    "volume": "8",
                    "issue": "4",
                    "published-print": {"date-parts": [[2019, 11, 29]]}
                }
            })),
        ),
        "10.1017/9781009599207" => (
            StatusCode::OK,
            axum::Json(json!({
                "message": {
                    "type": "monograph",
                    "DOI": "10.1017/9781009599207",
                    "title": ["Combatting the Code: Regulating Algorithmic Platforms"],
                    "author": [{"given": "Yee-Fui", "family": "Ng"}],
                    "publisher": "Cambridge University Press",
                    "published-print": {"date-parts": [[2025]]}
                }
            })),
        ),
        "10.2139/ssrn.2937985" => (
            StatusCode::OK,
            axum::Json(json!({
                "message": {
                    "type": "journal-article",
                    "DOI": "10.2139/ssrn.2937985",
                    "title": ["The New Governors"],
                    "author": [{"given": "Kate", "family": "Klonick"}],
                    "published-print": {"date-parts": [[2018]]}
                }
            })),
        ),
        "10.1080/1369118x.2019.1573914" => (
            StatusCode::OK,
            axum::Json(json!({
                "message": {
                    "type": "journal-article",
                    "DOI": "10.1080/1369118X.2019.1573914",
                    "title": ["What is platform governance?"],
                    "author": [{"given": "Robert", "family": "Gorwa"}],
                    "container-title": ["Information, Communication & Society"],
                    "published-print": {"date-parts": [[2019, 5, 12]]}
                }
            })),
        ),
        "10.15779/z38140w" => (
            StatusCode::OK,
            axum::Json(json!({
                "message": {
                    "type": "journal-article",
                    "DOI": "10.15779/z38140w",
                    "title": ["Private Digital Libraries and Orphan Works"],
                    "author": [{"given": "Randal C", "family": "Picker"}],
                    "container-title": ["Berkeley Technology Law Journal"],
                    "volume": "27",
                    "issue": "3",
                    "page": "1259",
                    "published-print": {"date-parts": [[2012]]}
                }
            })),
        ),
        "10.1177/2053951720943234" => (
            StatusCode::OK,
            axum::Json(json!({
                "message": {
                    "type": "journal-article",
                    "DOI": "10.1177/2053951720943234",
                    "title": ["Content moderation, AI, and the question of scale"],
                    "author": [{"given": "Tarleton", "family": "Gillespie"}],
                    "container-title": ["Big Data & Society"],
                    "published-print": {"date-parts": [[2020, 7, 1]]}
                }
            })),
        ),
        _ => (StatusCode::NOT_FOUND, axum::Json(json!({}))),
    }
}

async fn mock_crossref_query(Query(params): Query<BTreeMap<String, String>>) -> impl IntoResponse {
    let q = params
        .get("query.bibliographic")
        .or_else(|| params.get("filter"))
        .map(String::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if q.contains("9780807043011") {
        return (
            StatusCode::OK,
            axum::Json(json!({
                "message": {
                    "items": [{
                        "type": "book",
                        "title": ["Where Is Your Body? And Other Essays on Race, Gender, and the Law"],
                        "author": [{"given": "Mari J.", "family": "Matsuda"}],
                        "publisher": "Beacon Press",
                        "ISBN": ["9780807043011"],
                        "published-print": {"date-parts": [[1996]]}
                    }]
                }
            })),
        );
    }
    (
        StatusCode::OK,
        axum::Json(json!({"message": {"items": []}})),
    )
}

async fn mock_openalex_doi(AxPath(rest): AxPath<String>) -> impl IntoResponse {
    let lower = rest.to_ascii_lowercase();
    if lower.contains("10.14763/2019.4.1425") {
        return (
            StatusCode::OK,
            axum::Json(json!({
                "title": "Platformisation",
                "doi": "https://doi.org/10.14763/2019.4.1425",
                "type": "article",
                "publication_date": "2019-11-29",
                "authorships": [
                    {"author": {"display_name": "Thomas Poell"}},
                    {"author": {"display_name": "David Nieborg"}},
                    {"author": {"display_name": "José van Dijck"}}
                ]
            })),
        );
    }
    (StatusCode::NOT_FOUND, axum::Json(json!({})))
}

async fn mock_openalex_query(Query(params): Query<BTreeMap<String, String>>) -> impl IntoResponse {
    let q = params
        .get("search")
        .map(String::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if q.contains("regulating cyber-racism") {
        // T06: OpenAlex holds title & authors with NO DOI and NO journal container.
        return (
            StatusCode::OK,
            axum::Json(json!({
                "results": [{
                    "title": "Regulating Cyber-Racism",
                    "type": "article",
                    "publication_year": 2017,
                    "authorships": [
                        {"author": {"display_name": "Gail Mason"}},
                        {"author": {"display_name": "Natalie Czapski"}}
                    ]
                }]
            })),
        );
    }
    (StatusCode::OK, axum::Json(json!({"results": []})))
}

async fn mock_unpaywall_doi(
    State(st): State<BenchMockState>,
    AxPath(raw_doi): AxPath<String>,
) -> impl IntoResponse {
    let doi = urlencoding::decode(&raw_doi)
        .map(std::borrow::Cow::into_owned)
        .unwrap_or(raw_doi)
        .to_ascii_lowercase();
    match doi.as_str() {
        "10.14763/2019.4.1425" => (
            StatusCode::OK,
            axum::Json(json!({
                "doi": "10.14763/2019.4.1425",
                "is_oa": true,
                "best_oa_location": {
                    "host_type": "repository",
                    "url_for_pdf": format!("{}/pdfs/poell-2019.pdf", st.base())
                }
            })),
        ),
        "10.1017/9781009599207" => (
            StatusCode::OK,
            axum::Json(json!({
                "doi": "10.1017/9781009599207",
                "is_oa": false,
                "oa_locations": []
            })),
        ),
        "10.1177/2053951720943234" => (
            StatusCode::OK,
            axum::Json(json!({
                "doi": "10.1177/2053951720943234",
                "is_oa": false,
                "oa_locations": [{
                    "host_type": "publisher",
                    "url_for_pdf": format!("{}/pdfs/waf-blocked.pdf", st.base())
                }]
            })),
        ),
        _ => (StatusCode::NOT_FOUND, axum::Json(json!({}))),
    }
}

async fn mock_translator_search(body: Bytes) -> impl IntoResponse {
    let term = String::from_utf8_lossy(&body).trim().to_ascii_lowercase();
    if term.contains("10.2139/ssrn.2937985") {
        return (StatusCode::NOT_IMPLEMENTED, axum::Json(json!([])));
    }
    if term.contains("9780807043011") {
        return (
            StatusCode::OK,
            axum::Json(json!([{
                "itemType": "book",
                "title": "Where Is Your Body? And Other Essays on Race, Gender, and the Law",
                "creators": [{"creatorType": "author", "firstName": "Mari J.", "lastName": "Matsuda"}],
                "publisher": "Beacon Press",
                "ISBN": "9780807043011",
                "date": "1996"
            }])),
        );
    }
    (StatusCode::NOT_FOUND, axum::Json(json!([])))
}

async fn mock_translator_web(body: Bytes) -> impl IntoResponse {
    let url = String::from_utf8_lossy(&body).trim().to_ascii_lowercase();
    if url.contains("santaclaraprinciples.org") {
        return (
            StatusCode::OK,
            axum::Json(json!([{
                "itemType": "webpage",
                "title": "The Santa Clara Principles on Transparency and Accountability in Content Moderation",
                "url": "https://santaclaraprinciples.org/",
                "creators": []
            }])),
        );
    }
    if url.contains("ssrn.com") {
        return (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!([])));
    }
    if url.contains("austlii.edu.au") {
        return (StatusCode::FORBIDDEN, axum::Json(json!([])));
    }
    (StatusCode::NOT_FOUND, axum::Json(json!([])))
}

async fn mock_openlibrary_books(
    Query(params): Query<BTreeMap<String, String>>,
) -> impl IntoResponse {
    let bibkeys = params.get("bibkeys").map(String::as_str).unwrap_or("");
    if bibkeys.contains("9780807043011") {
        return (
            StatusCode::OK,
            axum::Json(json!({
                "ISBN:9780807043011": {
                    "title": "Where Is Your Body? And Other Essays on Race, Gender, and the Law",
                    "authors": [{"name": "Mari J. Matsuda"}],
                    "publishers": [{"name": "Beacon Press"}],
                    "publish_date": "1996",
                    "identifiers": {"isbn_13": ["9780807043011"]}
                }
            })),
        );
    }
    (StatusCode::OK, axum::Json(json!({})))
}

async fn mock_oa_pdf(State(st): State<BenchMockState>) -> impl IntoResponse {
    (
        StatusCode::OK,
        [("content-type", "application/pdf")],
        (*st.oa_pdf).clone(),
    )
}

async fn mock_waf_html() -> impl IntoResponse {
    (
        StatusCode::FORBIDDEN,
        [("content-type", "text/html")],
        b"<html><body>Access Denied - Bot Challenge</body></html>".to_vec(),
    )
}

async fn mock_empty_json_docs() -> impl IntoResponse {
    axum::Json(json!({"docs": []}))
}
async fn mock_empty_json_items() -> impl IntoResponse {
    axum::Json(json!({"items": []}))
}
async fn mock_empty_json_array() -> impl IntoResponse {
    axum::Json(json!([]))
}
async fn mock_empty_json_results() -> impl IntoResponse {
    axum::Json(json!({"results": []}))
}
async fn mock_empty_xml() -> impl IntoResponse {
    (StatusCode::OK, "<records/>")
}

#[allow(clippy::too_many_arguments)]
fn seed_item(
    db: &Database,
    key: &str,
    title: &str,
    creators: &str,
    year: Option<i32>,
    doi: Option<&str>,
    extra: Option<&str>,
    url: Option<&str>,
) {
    let raw = json!({
        "key": key,
        "version": 10,
        "data": {
            "key": key,
            "version": 10,
            "itemType": "journalArticle",
            "title": title,
            "DOI": doi.unwrap_or(""),
            "extra": extra.unwrap_or(""),
            "url": url.unwrap_or(""),
            "date": year.map(|y| y.to_string()).unwrap_or_default(),
            "tags": [],
            "collections": []
        }
    });
    db.upsert_item(&ItemRecord {
        item_key: key.to_string(),
        library_id: TEST_LIB_ID.to_string(),
        parent_item_key: None,
        item_type: "journalArticle".to_string(),
        title: title.to_string(),
        creators: creators.to_string(),
        year,
        date_raw: year.map(|y| y.to_string()),
        doi: doi.map(str::to_string),
        citation_key: format!("cit_{key}"),
        abstract_text: String::new(),
        url: url.map(str::to_string),
        extra: extra.map(str::to_string),
        bib_csl: None,
        status: "partial".to_string(),
        indexed_pages: 0,
        total_pages: 0,
        indexed_chars: 0,
        version: 10,
        raw_json: raw.to_string(),
        tags: Vec::new(),
        collections: Vec::new(),
    })
    .unwrap();
}

fn make_app_state(mock_base: &str, db: Database) -> AppState {
    let profile = LibraryProfile {
        name: "default".to_string(),
        mode: ZoteroMode::Cloud,
        library_type: LibraryType::Group,
        library_id: TEST_LIB_ID.to_string(),
        api_key: Some("bench-token".to_string()),
        api_base: format!("{mock_base}/zotero"),
        stream_url: "ws://127.0.0.1:9".to_string(),
        local_url: format!("{mock_base}/zotero"),
        db_path: PathBuf::from(":memory:"),
        vectors_path: PathBuf::from(":memory:"),
        allow_delete: false,
        sync_writeback_fulltext: false,
    };
    let mut profiles = BTreeMap::new();
    profiles.insert(profile.name.clone(), profile.clone());
    let config = AppConfig {
        default_profile: profile.name.clone(),
        profiles,
        upstream: UpstreamConfig {
            translation_url: Some(format!("{mock_base}/translator")),
            openalex_api_key: None,
            openalex_base_url: format!("{mock_base}/openalex"),
            unpaywall_email: Some("bench@example.org".to_string()),
            unpaywall_base_url: format!("{mock_base}/unpaywall"),
            crossref_base_url: format!("{mock_base}/crossref"),
            doab_base_url: format!("{mock_base}/doab"),
            oapen_base_url: format!("{mock_base}/oapen"),
            openlibrary_base_url: format!("{mock_base}/openlibrary"),
            google_books_base_url: format!("{mock_base}/gbooks"),
            loc_sru_base_url: format!("{mock_base}/loc"),
            courtlistener_base_url: format!("{mock_base}/courtlistener"),
            courtlistener_api_key: None,
            mistral_api_key: None,
            mistral_base_url: mock_base.to_string(),
        },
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
        profile,
        db,
        Arc::new(RwLock::new(VectorStore::in_memory(16).unwrap())),
        None,
        None,
        Arc::new(AtomicBool::new(false)),
        TelemetryRuntime::for_tests(InMemorySpanExporter::default(), None),
    )
}

fn seed_corpus(db: &Database) {
    seed_item(
        db,
        "POEL2019",
        "Platformisation",
        "Poell, Thomas; Nieborg, David; Dijck, José van",
        Some(2019),
        None,
        Some("DOI: 10.14763/2019.4.1425"),
        Some("https://policyreview.info/concepts/platformisation"),
    );
    seed_item(
        db,
        "KLON2018",
        "THE NEW GOVERNORS: THE PEOPLE, RULES, AND PROCESSES GOVERNING ONLINE SPEECH",
        "Klonick, Kate",
        Some(2017),
        None,
        None,
        Some("https://www.jstor.org/stable/44865879"),
    );
    seed_item(
        db,
        "PAPP2018",
        "The liability of Australian online intermediaries",
        "Pappalardo, Kylie M.; Suzor, Nicolas P.",
        Some(2018),
        None,
        None,
        Some("http://www.austlii.edu.au/au/journals/SydLawRw/2018/19.pdf"),
    );
    seed_item(
        db,
        "GORW2019",
        "What is platform governance?",
        "Gorwa, Robert",
        Some(2019),
        Some("10.1080/1369118x.2019.1573914"),
        None,
        Some("https://doi.org/10.1080/1369118X.2019.1573914"),
    );
    seed_item(
        db,
        "PICK2012",
        "Private Digital Libraries and Orphan Works",
        "Picker, Randal C",
        Some(2012),
        None,
        None,
        Some("https://heinonline.org/HOL/P?h=hein.journals/berktech27&i=1293"),
    );
    seed_item(
        db,
        "GILL2020",
        "Commentary: Content moderation, AI, and the question of scale",
        "Gillespie, Tarleton",
        Some(2020),
        None,
        None,
        None,
    );
    seed_item(
        db,
        "CELE2019",
        "Digital constitutionalism: a new systematic theorisation",
        "Celeste, Edoardo",
        Some(2019),
        None,
        None,
        None,
    );
    seed_item(
        db,
        "SUZO2018",
        "Digital Constitutionalism: Using the Rule of Law to Evaluate the Legitimacy of Governance by Platforms",
        "Suzor, Nicolas",
        Some(2018),
        None,
        None,
        None,
    );
    seed_item(
        db,
        "CELE2018",
        "\"Digital constitutionalism\": Mapping the constitutional response to Digital Technology's Challenges",
        "Celeste, Edoardo",
        Some(2018),
        None,
        None,
        None,
    );
    seed_item(
        db,
        "SUZ22018",
        "Evaluating the legitimacy of platform governance: A review of research and a shared research agenda",
        "Suzor, Nicolas P.; Geelen, Tess Van; West, Sarah Myers",
        Some(2018),
        None,
        None,
        None,
    );
    seed_item(
        db,
        "GILL2022",
        "Do Not Recommend? Reduction as a Form of Content Moderation",
        "Gillespie, Tarleton",
        Some(2022),
        None,
        None,
        None,
    );
    seed_item(
        db,
        "CRAW2016",
        "What is a flag for? Social media reporting tools and the vocabulary of complaint",
        "Crawford, Kate; Gillespie, Tarleton",
        Some(2014),
        None,
        None,
        None,
    );
}

#[tokio::test]
async fn benchmark_18_cases_t01_to_t08_m1_to_m6_n1_to_n4_hermetic() {
    let tmp = tempdir().unwrap();
    let db_path = tmp.path().join("bench.db");
    let db = Database::open(&db_path).unwrap();
    seed_corpus(&db);

    // Force POEL2019 items.doi to NULL via raw SQL to exercise pre-existing DB Extra fallback (T01/M6).
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE items SET doi = NULL WHERE item_key = 'POEL2019'",
            [],
        )
        .unwrap();
    }

    let mock_state = BenchMockState::new(build_pdf_with_text("Platformisation OA PDF content"));
    let mock_base = spawn_router(build_mock_router(mock_state.clone())).await;
    *mock_state.base_url.write().unwrap() = mock_base.clone();

    let app_state = make_app_state(&mock_base, db);
    let mcp_base = spawn_router(router(app_state)).await;
    let client = reqwest::Client::new();
    let mut seq = 1_u64;

    // T01: DOI journal article with OA PDF matching existing POEL2019 (DOI only in Extra).
    mock_state.reset_logs();
    let t01 = unwrap_tool_ok(
        &call_ingest(
            &client,
            &mcp_base,
            json!({"doi": "10.14763/2019.4.1425"}),
            seq,
        )
        .await,
    );
    seq += 1;
    assert_eq!(t01["deduplicated"], true, "T01 must deduplicate: {t01}");
    assert_eq!(t01["item_key"], "POEL2019", "T01 must match POEL2019");
    assert!(
        t01["attachment_key"].is_string(),
        "T01 must attach OA PDF: {t01}"
    );
    assert!(
        mock_state.parent_posts().is_empty(),
        "T01 must not POST a duplicate parent item"
    );

    // M6: Same POEL2019 check with items.doi forced NULL again and skip_pdf=true.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE items SET doi = NULL WHERE item_key = 'POEL2019'",
            [],
        )
        .unwrap();
    }
    mock_state.reset_logs();
    let m6 = unwrap_tool_ok(
        &call_ingest(
            &client,
            &mcp_base,
            json!({"doi": "10.14763/2019.4.1425", "skip_pdf": true}),
            seq,
        )
        .await,
    );
    seq += 1;
    assert_eq!(m6["deduplicated"], true, "M6 must deduplicate: {m6}");
    assert_eq!(m6["item_key"], "POEL2019", "M6 must match POEL2019");
    assert!(mock_state.parent_posts().is_empty());

    // T02: DOI book with no lawful PDF (is_oa=false).
    mock_state.reset_logs();
    let t02 = unwrap_tool_ok(
        &call_ingest(
            &client,
            &mcp_base,
            json!({"doi": "10.1017/9781009599207"}),
            seq,
        )
        .await,
    );
    seq += 1;
    assert_eq!(
        t02["deduplicated"], false,
        "T02 must create new item: {t02}"
    );
    assert_eq!(t02["status"], "partial", "T02 must be partial");
    assert!(t02["attachment_key"].is_null(), "T02 must have no PDF");
    assert!(
        t02["extra"]
            .as_str()
            .unwrap_or("")
            .to_ascii_lowercase()
            .contains("10.1017/9781009599207"),
        "T02 book must keep DOI in Extra: {t02}"
    );
    assert_eq!(mock_state.parent_posts()[0]["itemType"], "book");
    assert!(
        mock_state.linked_url_posts().is_empty(),
        "T02 must create zero linked_url attachments"
    );

    // T03: URL-only authorless webpage, then re-ingest must deduplicate by normalized URL.
    mock_state.reset_logs();
    let t03 = unwrap_tool_ok(
        &call_ingest(
            &client,
            &mcp_base,
            json!({"url": "https://santaclaraprinciples.org/"}),
            seq,
        )
        .await,
    );
    seq += 1;
    assert_eq!(t03["deduplicated"], false, "T03 first ingest creates");
    assert_eq!(mock_state.parent_posts()[0]["itemType"], "webpage");
    assert_eq!(
        mock_state.parent_posts()[0]["url"],
        "https://santaclaraprinciples.org/"
    );
    assert!(
        mock_state.parent_posts()[0]
            .get("creators")
            .and_then(Value::as_array)
            .is_none_or(|a| a.is_empty()),
        "T03 should have no authors"
    );
    mock_state.reset_logs();
    let t03_re = unwrap_tool_ok(
        &call_ingest(
            &client,
            &mcp_base,
            json!({"url": "https://santaclaraprinciples.org"}),
            seq,
        )
        .await,
    );
    seq += 1;
    assert_eq!(
        t03_re["deduplicated"], true,
        "T03 re-ingest must deduplicate by normalized URL"
    );
    assert_eq!(t03_re["item_key"], t03["item_key"]);
    assert!(mock_state.parent_posts().is_empty());

    // T04: ISBN book (Matsuda 1996, no PDF).
    mock_state.reset_logs();
    let t04 = unwrap_tool_ok(
        &call_ingest(&client, &mcp_base, json!({"isbn": "9780807043011"}), seq).await,
    );
    seq += 1;
    assert_eq!(t04["deduplicated"], false, "T04 creates new book");
    assert_eq!(t04["isbn"], "9780807043011");
    assert!(t04["attachment_key"].is_null());
    assert_eq!(mock_state.parent_posts()[0]["itemType"], "book");

    // T05: SSRN DOI/URL where translation-server returns 501/500, matching existing KLON2018.
    mock_state.reset_logs();
    let t05 = unwrap_tool_ok(
        &call_ingest(
            &client,
            &mcp_base,
            json!({"doi": "10.2139/ssrn.2937985", "skip_pdf": true}),
            seq,
        )
        .await,
    );
    seq += 1;
    assert_eq!(t05["deduplicated"], true, "T05 must match KLON2018: {t05}");
    assert_eq!(t05["item_key"], "KLON2018");
    assert!(mock_state.parent_posts().is_empty());

    // Pure SSRN URL returning 500 with no fallback metadata must fail cleanly without POST.
    mock_state.reset_logs();
    let ssrn_err = call_ingest(
        &client,
        &mcp_base,
        json!({"url": "https://papers.ssrn.com/sol3/papers.cfm?abstract_id=2937985"}),
        seq,
    )
    .await;
    seq += 1;
    assert_eq!(
        ssrn_err["result"]["isError"], true,
        "pure SSRN 500 without fallback metadata must fail cleanly"
    );
    assert!(mock_state.parent_posts().is_empty());

    // T06: No-DOI AustLII law article (translator 403, OpenAlex lacks container/DOI -> citation parser fills).
    mock_state.reset_logs();
    let t06 = unwrap_tool_ok(
        &call_ingest(
            &client,
            &mcp_base,
            json!({
                "url": "https://www.austlii.edu.au/au/journals/MULR/2017/26.html",
                "query": "Mason and Czapski, Regulating Cyber-Racism, (2017) 41(1) Melbourne University Law Review 284, https://www.austlii.edu.au/au/journals/MULR/2017/26.html",
                "skip_pdf": true
            }),
            seq,
        )
        .await,
    );
    seq += 1;
    assert_eq!(t06["deduplicated"], false, "T06 creates new item: {t06}");
    assert!(t06["doi"].is_null(), "T06 must have no DOI");
    let t06_post = &mock_state.parent_posts()[0];
    assert_eq!(t06_post["itemType"], "journalArticle");
    assert_eq!(
        t06_post["publicationTitle"],
        "Melbourne University Law Review"
    );
    assert_eq!(t06_post["volume"], "41");
    assert_eq!(t06_post["issue"], "1");
    assert_eq!(t06_post["pages"], "284");
    assert_eq!(
        t06_post["url"],
        "https://www.austlii.edu.au/au/journals/MULR/2017/26.html"
    );

    // T07: No lawful PDF + publisher WAF returning 403 HTML -> clean partial item, zero linked_url.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute("DELETE FROM items WHERE item_key = 'GILL2020'", [])
            .unwrap();
    }
    mock_state.reset_logs();
    let t07 = unwrap_tool_ok(
        &call_ingest(
            &client,
            &mcp_base,
            json!({"doi": "10.1177/2053951720943234"}),
            seq,
        )
        .await,
    );
    seq += 1;
    assert_eq!(t07["deduplicated"], false);
    assert_eq!(t07["status"], "partial");
    assert!(t07["attachment_key"].is_null());
    assert!(t07["tags"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t == "zotmcp-status/partial"));
    assert!(mock_state.linked_url_posts().is_empty());

    // Restore GILL2020 for M5/N3 tests.
    let db_restore = Database::open(&db_path).unwrap();
    seed_item(
        &db_restore,
        "GILL2020",
        "Commentary: Content moderation, AI, and the question of scale",
        "Gillespie, Tarleton",
        Some(2020),
        None,
        None,
        None,
    );
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "DELETE FROM items WHERE doi = '10.1177/2053951720943234'",
            [],
        )
        .unwrap();
    }

    // T08: Absent from all online catalogues; citation parser resolves & matches PAPP2018.
    mock_state.reset_logs();
    let t08 = unwrap_tool_ok(
        &call_ingest(
            &client,
            &mcp_base,
            json!({
                "query": "Pappalardo and Suzor 2018, The Liability of Australian Online Intermediaries, 40(4) Sydney Law Review 469",
                "skip_pdf": true
            }),
            seq,
        )
        .await,
    );
    seq += 1;
    assert_eq!(t08["deduplicated"], true, "T08 must match PAPP2018: {t08}");
    assert_eq!(t08["item_key"], "PAPP2018");
    assert!(mock_state.parent_posts().is_empty());

    // M1: DOI match (case-insensitive) -> GORW2019.
    mock_state.reset_logs();
    let m1 = unwrap_tool_ok(
        &call_ingest(
            &client,
            &mcp_base,
            json!({"doi": "10.1080/1369118X.2019.1573914", "skip_pdf": true}),
            seq,
        )
        .await,
    );
    seq += 1;
    assert_eq!(m1["deduplicated"], true);
    assert_eq!(m1["item_key"], "GORW2019");
    assert!(mock_state.parent_posts().is_empty());

    // M2: Picker 2012 DOI -> PICK2012 (library record only has HeinOnline URL, no DOI).
    mock_state.reset_logs();
    let m2 = unwrap_tool_ok(
        &call_ingest(
            &client,
            &mcp_base,
            json!({"doi": "10.15779/z38140w", "skip_pdf": true}),
            seq,
        )
        .await,
    );
    seq += 1;
    assert_eq!(m2["deduplicated"], true, "M2 must match PICK2012: {m2}");
    assert_eq!(m2["item_key"], "PICK2012");
    assert!(mock_state.parent_posts().is_empty());

    // M3: Pappalardo and Suzor 2018 with different AustLII URL (/20.pdf vs library /19.pdf) -> PAPP2018.
    mock_state.reset_logs();
    let m3 = unwrap_tool_ok(
        &call_ingest(
            &client,
            &mcp_base,
            json!({
                "url": "http://classic.austlii.edu.au/au/journals/SydLawRw/2018/20.pdf",
                "title": "The Liability of Australian Online Intermediaries",
                "authors": ["Kylie Pappalardo", "Nicolas Suzor"],
                "year": 2018,
                "skip_pdf": true
            }),
            seq,
        )
        .await,
    );
    seq += 1;
    assert_eq!(m3["deduplicated"], true, "M3 must match PAPP2018: {m3}");
    assert_eq!(m3["item_key"], "PAPP2018");
    assert!(mock_state.parent_posts().is_empty());

    // M4: Klonick 2018 SSRN DOI -> KLON2018 (uppercase title + subtitle + year 2017/2018).
    mock_state.reset_logs();
    let m4 = unwrap_tool_ok(
        &call_ingest(
            &client,
            &mcp_base,
            json!({"doi": "10.2139/ssrn.2937985", "skip_pdf": true}),
            seq,
        )
        .await,
    );
    seq += 1;
    assert_eq!(m4["deduplicated"], true, "M4 must match KLON2018: {m4}");
    assert_eq!(m4["item_key"], "KLON2018");
    assert!(mock_state.parent_posts().is_empty());

    // M5: Gillespie 2020 with editorial "Commentary:" prefix and DOI withheld -> GILL2020.
    mock_state.reset_logs();
    let m5 = unwrap_tool_ok(
        &call_ingest(
            &client,
            &mcp_base,
            json!({"doi": "10.1177/2053951720943234", "skip_pdf": true}),
            seq,
        )
        .await,
    );
    seq += 1;
    assert_eq!(m5["deduplicated"], true, "M5 must match GILL2020: {m5}");
    assert_eq!(m5["item_key"], "GILL2020");
    assert!(mock_state.parent_posts().is_empty());

    // N1: Near-duplicate titles (DOIs withheld): matches only CELE2019; when absent, matches neither SUZO2018 nor CELE2018.
    mock_state.reset_logs();
    let n1_hit = unwrap_tool_ok(
        &call_ingest(
            &client,
            &mcp_base,
            json!({
                "title": "Digital constitutionalism: a new systematic theorisation",
                "authors": ["Edoardo Celeste"],
                "year": 2019,
                "skip_pdf": true
            }),
            seq,
        )
        .await,
    );
    seq += 1;
    assert_eq!(n1_hit["deduplicated"], true);
    assert_eq!(n1_hit["item_key"], "CELE2019");
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute("DELETE FROM items WHERE item_key = 'CELE2019'", [])
            .unwrap();
    }
    mock_state.reset_logs();
    let n1_miss = unwrap_tool_ok(
        &call_ingest(
            &client,
            &mcp_base,
            json!({
                "title": "Digital constitutionalism: a new systematic theorisation",
                "authors": ["Edoardo Celeste"],
                "year": 2019,
                "skip_pdf": true
            }),
            seq,
        )
        .await,
    );
    seq += 1;
    assert_eq!(
        n1_miss["deduplicated"], false,
        "N1 must NOT match SUZO2018 or CELE2018: {n1_miss}"
    );
    assert_ne!(n1_miss["item_key"], "SUZO2018");
    assert_ne!(n1_miss["item_key"], "CELE2018");

    // N2: Same author/year works: each matches only itself, and nothing when absent.
    for (key, title, authors, year) in [
        (
            "SUZO2018",
            "Digital Constitutionalism: Using the Rule of Law to Evaluate the Legitimacy of Governance by Platforms",
            json!(["Nicolas Suzor"]),
            2018,
        ),
        (
            "SUZ22018",
            "Evaluating the legitimacy of platform governance: A review of research and a shared research agenda",
            json!(["Nicolas P. Suzor", "Tess Van Geelen", "Sarah Myers West"]),
            2018,
        ),
        (
            "PAPP2018",
            "The liability of Australian online intermediaries",
            json!(["Kylie M. Pappalardo", "Nicolas P. Suzor"]),
            2018,
        ),
    ] {
        let hit = unwrap_tool_ok(
            &call_ingest(
                &client,
                &mcp_base,
                json!({"title": title, "authors": authors, "year": year, "skip_pdf": true}),
                seq,
            )
            .await,
        );
        seq += 1;
        assert_eq!(hit["deduplicated"], true, "N2 {key} must match self");
        assert_eq!(hit["item_key"], key);

        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute("DELETE FROM items WHERE item_key = ?1", [key])
                .unwrap();
        }
        let miss = unwrap_tool_ok(
            &call_ingest(
                &client,
                &mcp_base,
                json!({"title": title, "authors": authors, "year": year, "skip_pdf": true}),
                seq,
            )
            .await,
        );
        seq += 1;
        assert_eq!(miss["deduplicated"], false, "N2 {key} absent must not cross-match");
    }

    // N3: Same first author, adjacent years: zero cross-matches.
    for (key, title, authors, year) in [
        (
            "GILL2020",
            "Content moderation, AI, and the question of scale",
            json!(["Tarleton Gillespie"]),
            2020,
        ),
        (
            "GILL2022",
            "Do Not Recommend? Reduction as a Form of Content Moderation",
            json!(["Tarleton Gillespie"]),
            2022,
        ),
        (
            "CRAW2016",
            "What is a flag for? Social media reporting tools and the vocabulary of complaint",
            json!(["Kate Crawford", "Tarleton Gillespie"]),
            2016,
        ),
    ] {
        if key == "CRAW2016" {
            // Seeded at 2014 vs 2016 input (year diff 2) -> must NOT cross-match GILL2020/GILL2022.
            let miss = unwrap_tool_ok(
                &call_ingest(
                    &client,
                    &mcp_base,
                    json!({"title": title, "authors": authors, "year": year, "skip_pdf": true}),
                    seq,
                )
                .await,
            );
            seq += 1;
            assert_eq!(
                miss["deduplicated"], false,
                "N3 CRAW2016 (2016 vs 2014) must not cross-match"
            );
            continue;
        }
        let hit = unwrap_tool_ok(
            &call_ingest(
                &client,
                &mcp_base,
                json!({"title": title, "authors": authors, "year": year, "skip_pdf": true}),
                seq,
            )
            .await,
        );
        seq += 1;
        assert_eq!(hit["deduplicated"], true, "N3 {key} must match self");
        assert_eq!(hit["item_key"], key);

        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute("DELETE FROM items WHERE item_key = ?1", [key])
                .unwrap();
        }
        let miss = unwrap_tool_ok(
            &call_ingest(
                &client,
                &mcp_base,
                json!({"title": title, "authors": authors, "year": year, "skip_pdf": true}),
                seq,
            )
            .await,
        );
        seq += 1;
        assert_eq!(
            miss["deduplicated"], false,
            "N3 {key} absent must not cross-match"
        );
    }

    // N4: Genuinely new works against full seeded corpus match nothing.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "DELETE FROM items WHERE doi = '10.1017/9781009599207' OR url = 'https://www.austlii.edu.au/au/journals/MULR/2017/26.html'",
            [],
        )
        .unwrap();
    }
    mock_state.reset_logs();
    let n4_ng = unwrap_tool_ok(
        &call_ingest(
            &client,
            &mcp_base,
            json!({"doi": "10.1017/9781009599207", "skip_pdf": true}),
            seq,
        )
        .await,
    );
    seq += 1;
    assert_eq!(
        n4_ng["deduplicated"], false,
        "N4 Ng 2025 must match nothing"
    );

    let n4_mason = unwrap_tool_ok(
        &call_ingest(
            &client,
            &mcp_base,
            json!({
                "url": "https://www.austlii.edu.au/au/journals/MULR/2017/26.html",
                "query": "Mason and Czapski, Regulating Cyber-Racism, (2017) 41(1) Melbourne University Law Review 284, https://www.austlii.edu.au/au/journals/MULR/2017/26.html",
                "skip_pdf": true
            }),
            seq,
        )
        .await,
    );
    assert_eq!(
        n4_mason["deduplicated"], false,
        "N4 Mason & Czapski 2017 must match nothing"
    );
}
