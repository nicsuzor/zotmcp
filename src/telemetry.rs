//! Stage 3 OpenTelemetry tracing, W3C trace/baggage extraction, and traced HTTP client.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::OnceLock;
use std::time::Duration;

use axum::http::{HeaderMap, HeaderName, HeaderValue};
use opentelemetry::baggage::BaggageExt;
use opentelemetry::propagation::{Extractor, Injector, TextMapPropagator};
use opentelemetry::trace::{
    Span, SpanBuilder, SpanKind, Status, TraceContextExt, Tracer, TracerProvider,
};
use opentelemetry::{global, Context, KeyValue};
use opentelemetry_http::{Bytes, HttpClient, HttpError, Request, Response};
use opentelemetry_otlp::{Protocol, WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::propagation::{BaggagePropagator, TraceContextPropagator};
use opentelemetry_sdk::trace::{
    InMemorySpanExporter, Sampler, SdkTracer, SdkTracerProvider, SimpleSpanProcessor,
};
use opentelemetry_sdk::Resource;
use serde_json::{json, Value};
use tracing_subscriber::EnvFilter;
use url::Url;

use crate::error::{Result, ZotError};

/// Maximum serialized JSON byte length before structured truncation for OTel attributes.
pub const MAX_OTEL_JSON_BYTES: usize = 8192;

/// Strict allowlist of W3C baggage / session correlation keys permitted onto spans.
pub const ALLOWED_BAGGAGE_KEYS: &[&str] = &[
    "session.id",
    "agent.id",
    "parent.session.id",
    "prompt.id",
    "gen_ai.conversation.id",
    "agent.parent_run",
    "antigravity.google/conversation_id",
    "antigravity.google/root_conversation_id",
    "conversation_id",
    "root_conversation_id",
];

/// Resolved OTLP exporter configuration loaded from environment variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtlpConfig {
    pub traces_endpoint: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub project_name: Option<String>,
    pub require_otlp: bool,
}

impl OtlpConfig {
    /// Load OTLP settings from process environment variables.
    pub fn from_env(require_otlp_flag: bool) -> Result<Self> {
        Self::from_lookup(|k| std::env::var(k).ok(), require_otlp_flag)
    }

    /// Load OTLP settings from a deterministic lookup function (for hermetic tests).
    pub fn from_lookup<F>(lookup: F, require_otlp_flag: bool) -> Result<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        let get = |k: &str| -> Option<String> {
            lookup(k).and_then(|v| {
                let t = v.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(t.to_string())
                }
            })
        };

        let require_otlp = match get("ZOTMCP_REQUIRE_OTLP") {
            Some(v) => match v.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" | "on" => true,
                "false" | "0" | "no" | "off" => false,
                other => {
                    return Err(ZotError::Telemetry(format!(
                        "invalid boolean '{other}' for ZOTMCP_REQUIRE_OTLP"
                    )));
                }
            },
            None => require_otlp_flag,
        };

        let mut headers = BTreeMap::new();
        if let Some(raw_headers) =
            get("OTEL_EXPORTER_OTLP_TRACES_HEADERS").or_else(|| get("OTEL_EXPORTER_OTLP_HEADERS"))
        {
            for pair in raw_headers
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let Some((k, v)) = pair.split_once('=') else {
                    return Err(ZotError::Telemetry(format!(
                        "invalid OTLP header entry '{pair}'; expected key=value"
                    )));
                };
                let key = k.trim();
                let val = urlencoding::decode(v.trim())
                    .map(|c| c.into_owned())
                    .unwrap_or_else(|_| v.trim().to_string());
                if key.is_empty() || val.is_empty() {
                    return Err(ZotError::Telemetry(format!(
                        "empty OTLP header key or value in '{pair}'"
                    )));
                }
                headers.insert(key.to_string(), val);
            }
        }

        let cf_id = get("CF_ACCESS_CLIENT_ID");
        let cf_secret = get("CF_ACCESS_CLIENT_SECRET");
        match (cf_id, cf_secret) {
            (Some(id), Some(secret)) => {
                headers.insert("CF-Access-Client-Id".to_string(), id);
                headers.insert("CF-Access-Client-Secret".to_string(), secret);
            }
            (Some(_), None) | (None, Some(_)) => {
                return Err(ZotError::Telemetry(
                    "CF_ACCESS_CLIENT_ID and CF_ACCESS_CLIENT_SECRET must both be set when either is provided".to_string(),
                ));
            }
            (None, None) => {}
        }

        let traces_endpoint = if let Some(ep) = get("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT") {
            Some(validate_http_endpoint(&ep, false)?)
        } else if let Some(ep) = get("OTEL_EXPORTER_OTLP_ENDPOINT") {
            Some(validate_http_endpoint(&ep, true)?)
        } else if let Some(ep) = get("GENAI_ENGINE_TRACE_ENDPOINT") {
            if let Some(proto) = get("GENAI_ENGINE_TRACE_PROTOCOL") {
                if !proto.eq_ignore_ascii_case("http/protobuf") {
                    return Err(ZotError::Telemetry(format!(
                        "unsupported GENAI_ENGINE_TRACE_PROTOCOL '{proto}'; expected http/protobuf"
                    )));
                }
            }
            if let Some(api_key) = get("GENAI_ENGINE_API_KEY") {
                headers
                    .entry("Authorization".to_string())
                    .or_insert_with(|| format!("Bearer {api_key}"));
            }
            Some(validate_http_endpoint(&ep, true)?)
        } else {
            None
        };

        if require_otlp && traces_endpoint.is_none() {
            return Err(ZotError::Telemetry(
                "ZOTMCP_REQUIRE_OTLP=true but neither OTEL_EXPORTER_OTLP_ENDPOINT, OTEL_EXPORTER_OTLP_TRACES_ENDPOINT, nor GENAI_ENGINE_TRACE_ENDPOINT is configured".to_string(),
            ));
        }

        Ok(Self {
            traces_endpoint,
            headers,
            project_name: get("PHOENIX_MCP_PROJECT"),
            require_otlp,
        })
    }
}

fn validate_http_endpoint(raw: &str, append_v1_traces_if_base: bool) -> Result<String> {
    let mut parsed = Url::parse(raw)
        .map_err(|e| ZotError::Telemetry(format!("invalid OTLP endpoint URL '{raw}': {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ZotError::Telemetry(format!(
            "OTLP endpoint '{raw}' must use http or https scheme"
        )));
    }
    if parsed.host_str().is_none() {
        return Err(ZotError::Telemetry(format!(
            "OTLP endpoint '{raw}' is missing host"
        )));
    }
    if append_v1_traces_if_base {
        let path = parsed.path().trim_end_matches('/');
        if path.is_empty() || !path.ends_with("/v1/traces") {
            let new_path = if path.is_empty() {
                "/v1/traces".to_string()
            } else {
                format!("{path}/v1/traces")
            };
            parsed.set_path(&new_path);
        }
    }
    Ok(parsed.to_string())
}

/// Async reqwest-backed `opentelemetry_http::HttpClient` that bridges onto a Tokio runtime
/// and injects all configured OTLP headers directly.
#[derive(Debug)]
struct TokioOtlpHttpClient {
    client: reqwest::Client,
    extra_headers: HeaderMap,
    handle: Option<tokio::runtime::Handle>,
}

impl TokioOtlpHttpClient {
    fn new(headers: &BTreeMap<String, String>) -> Result<Self> {
        let mut header_map = HeaderMap::new();
        for (k, v) in headers {
            let name = HeaderName::from_str(k)
                .map_err(|e| ZotError::Telemetry(format!("invalid OTLP header name '{k}': {e}")))?;
            let val = HeaderValue::from_str(v).map_err(|e| {
                ZotError::Telemetry(format!("invalid OTLP header value for '{k}': {e}"))
            })?;
            header_map.insert(name, val);
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| ZotError::Telemetry(format!("failed to build OTLP HTTP client: {e}")))?;
        Ok(Self {
            client,
            extra_headers: header_map,
            handle: tokio::runtime::Handle::try_current().ok(),
        })
    }

    fn runtime_fallback() -> &'static tokio::runtime::Runtime {
        static FALLBACK_RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
        FALLBACK_RT.get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .expect("fallback Tokio runtime for OTLP exporter")
        })
    }
}

#[async_trait::async_trait]
impl HttpClient for TokioOtlpHttpClient {
    async fn send_bytes(
        &self,
        mut request: Request<Bytes>,
    ) -> std::result::Result<Response<Bytes>, HttpError> {
        for (k, v) in &self.extra_headers {
            request
                .headers_mut()
                .entry(k.clone())
                .or_insert_with(|| v.clone());
        }
        let client = self.client.clone();
        let fut = async move {
            let req: reqwest::Request = request.try_into()?;
            let mut resp = client.execute(req).await?.error_for_status()?;
            let headers = std::mem::take(resp.headers_mut());
            let status = resp.status();
            let body = resp.bytes().await?;
            let mut http_resp = axum::http::Response::builder().status(status).body(body)?;
            *http_resp.headers_mut() = headers;
            Ok::<Response<Bytes>, HttpError>(http_resp)
        };
        if let Some(handle) = &self.handle {
            handle.spawn(fut).await?
        } else {
            Self::runtime_fallback().spawn(fut).await?
        }
    }
}

/// Active OpenTelemetry runtime owning the `SdkTracerProvider` and HTTP client factory.
#[derive(Clone, Debug)]
pub struct TelemetryRuntime {
    provider: SdkTracerProvider,
    tracer: SdkTracer,
}

impl TelemetryRuntime {
    /// Initialize production OTLP telemetry from `OtlpConfig` using `Sampler::AlwaysOn`.
    pub fn init(config: &OtlpConfig) -> Result<Self> {
        let resource = build_resource(config.project_name.as_deref());
        let mut builder = SdkTracerProvider::builder()
            .with_sampler(Sampler::AlwaysOn)
            .with_resource(resource);

        if let Some(endpoint) = &config.traces_endpoint {
            let http_client = TokioOtlpHttpClient::new(&config.headers)?;
            let exporter = opentelemetry_otlp::SpanExporter::builder()
                .with_http()
                .with_protocol(Protocol::HttpBinary)
                .with_endpoint(endpoint.clone())
                .with_http_client(http_client)
                .build()
                .map_err(|e| {
                    ZotError::Telemetry(format!("OTLP span exporter build failed: {e}"))
                })?;
            builder = builder.with_batch_exporter(exporter);
        }

        let provider = builder.build();
        let tracer = provider.tracer("zotmcp");
        Ok(Self { provider, tracer })
    }

    /// Initialize isolated in-memory telemetry for hermetic tests using `Sampler::AlwaysOn`.
    pub fn for_tests(exporter: InMemorySpanExporter, project_name: Option<&str>) -> Self {
        let resource = build_resource(project_name);
        let provider = SdkTracerProvider::builder()
            .with_sampler(Sampler::AlwaysOn)
            .with_resource(resource)
            .with_span_processor(SimpleSpanProcessor::new(Box::new(exporter)))
            .build();
        let tracer = provider.tracer("zotmcp");
        Self { provider, tracer }
    }

    /// Install this runtime's provider and W3C propagators globally.
    pub fn install_global(&self) {
        global::set_tracer_provider(self.provider.clone());
        global::set_text_map_propagator(TraceContextPropagator::new());
    }

    pub fn provider(&self) -> &SdkTracerProvider {
        &self.provider
    }

    pub fn tracer(&self) -> &SdkTracer {
        &self.tracer
    }

    pub fn force_flush(&self) -> Result<()> {
        self.provider
            .force_flush()
            .map_err(|e| ZotError::Telemetry(format!("force_flush failed: {e}")))
    }

    pub fn shutdown(&self) -> Result<()> {
        self.provider
            .shutdown()
            .map_err(|e| ZotError::Telemetry(format!("telemetry shutdown failed: {e}")))
    }
}

fn build_resource(project_name: Option<&str>) -> Resource {
    let mut attrs = vec![
        KeyValue::new("service.name", "zotmcp"),
        KeyValue::new("service.version", env!("CARGO_PKG_VERSION")),
    ];
    if let Some(proj) = project_name.map(str::trim).filter(|s| !s.is_empty()) {
        attrs.push(KeyValue::new(
            "openinference.project.name",
            proj.to_string(),
        ));
    }
    Resource::builder().with_attributes(attrs).build()
}

/// Initialize tracing-subscriber strictly on `stderr` with ANSI disabled for MCP `stdio` safety.
pub fn init_stderr_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();
}

/// Trait abstracting HTTP header access for `extract_trace_context`.
pub trait HeaderLookup {
    fn get_case_insensitive(&self, key: &str) -> Option<&str>;
}

impl HeaderLookup for HeaderMap {
    fn get_case_insensitive(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(|v| v.to_str().ok())
    }
}

impl HeaderLookup for BTreeMap<String, String> {
    fn get_case_insensitive(&self, key: &str) -> Option<&str> {
        self.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }
}

impl HeaderLookup for HashMap<String, String> {
    fn get_case_insensitive(&self, key: &str) -> Option<&str> {
        self.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }
}

impl<T: HeaderLookup> HeaderLookup for &T {
    fn get_case_insensitive(&self, key: &str) -> Option<&str> {
        (*self).get_case_insensitive(key)
    }
}

struct MergedTraceExtractor {
    traceparent: Option<String>,
    tracestate: Option<String>,
}

impl Extractor for MergedTraceExtractor {
    fn get(&self, key: &str) -> Option<&str> {
        if key.eq_ignore_ascii_case("traceparent") {
            self.traceparent.as_deref()
        } else if key.eq_ignore_ascii_case("tracestate") {
            self.tracestate.as_deref()
        } else {
            None
        }
    }

    fn keys(&self) -> Vec<&str> {
        let mut keys = Vec::new();
        if self.traceparent.is_some() {
            keys.push("traceparent");
        }
        if self.tracestate.is_some() {
            keys.push("tracestate");
        }
        keys
    }
}

struct BaggageHeaderExtractor<'a>(&'a str);

impl Extractor for BaggageHeaderExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        if key.eq_ignore_ascii_case("baggage") {
            Some(self.0)
        } else {
            None
        }
    }

    fn keys(&self) -> Vec<&str> {
        vec!["baggage"]
    }
}

/// Result of extracting incoming traceparent, tracestate, allowlisted baggage, and `_session`.
#[derive(Debug, Clone)]
pub struct ExtractedTraceContext {
    pub context: Context,
    pub parent_sampled: Option<bool>,
    pub baggage_attributes: BTreeMap<String, String>,
}

/// Extract trace context by merging `params._meta` over HTTP headers (`traceparent`,
/// `tracestate`, `baggage` even when `traceparent` is absent) and `arguments._session`.
pub fn extract_trace_context<H: HeaderLookup>(
    params_meta: Option<&Value>,
    http_headers: &H,
    args_session: Option<&Value>,
) -> ExtractedTraceContext {
    let meta_str = |k: &str| -> Option<String> {
        params_meta
            .and_then(|m| m.get(k))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };

    let traceparent = meta_str("traceparent").or_else(|| {
        http_headers
            .get_case_insensitive("traceparent")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    });
    let tracestate = meta_str("tracestate").or_else(|| {
        http_headers
            .get_case_insensitive("tracestate")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    });

    let extractor = MergedTraceExtractor {
        traceparent,
        tracestate,
    };
    let propagator = TraceContextPropagator::new();
    let mut cx = propagator.extract(&extractor);
    let remote_sc = cx.span().span_context().clone();
    let parent_sampled = if remote_sc.is_valid() {
        Some(remote_sc.is_sampled())
    } else {
        None
    };

    // Merge allowlisted baggage independently of traceparent presence:
    // HTTP header baggage < params._meta.baggage < direct allowlisted params._meta keys < _session
    let mut merged_baggage = BTreeMap::new();
    if let Some(http_baggage) = http_headers.get_case_insensitive("baggage") {
        collect_allowed_baggage_from_header(http_baggage, &mut merged_baggage);
    }
    if let Some(meta_baggage) = meta_str("baggage") {
        collect_allowed_baggage_from_header(&meta_baggage, &mut merged_baggage);
    }
    if let Some(Value::Object(meta_obj)) = params_meta {
        for (k, v) in meta_obj {
            if let Some(s) = value_as_correlation_str(v) {
                insert_if_allowed_baggage(k, &s, &mut merged_baggage);
            }
        }
    }
    if let Some(Value::Object(sess)) = args_session {
        for (src, dst) in [
            ("session_id", "session.id"),
            ("agent_id", "agent.id"),
            ("prompt_id", "prompt.id"),
        ] {
            if let Some(s) = sess.get(src).and_then(value_as_correlation_str) {
                insert_if_allowed_baggage(dst, &s, &mut merged_baggage);
            }
        }
    }

    if !merged_baggage.is_empty() {
        let kv_list: Vec<KeyValue> = merged_baggage
            .iter()
            .map(|(k, v)| KeyValue::new(k.clone(), v.clone()))
            .collect();
        cx = cx.with_baggage(kv_list);
    }

    ExtractedTraceContext {
        context: cx,
        parent_sampled,
        baggage_attributes: merged_baggage,
    }
}

fn value_as_correlation_str(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn collect_allowed_baggage_from_header(header_val: &str, out: &mut BTreeMap<String, String>) {
    let baggage_prop = BaggagePropagator::new();
    let extracted_cx = baggage_prop.extract(&BaggageHeaderExtractor(header_val));
    for (k, (v, _meta)) in extracted_cx.baggage() {
        let val_str = v.as_str();
        insert_if_allowed_baggage(k.as_str(), val_str.as_ref(), out);
    }
}

fn insert_if_allowed_baggage(key: &str, val: &str, out: &mut BTreeMap<String, String>) {
    let trimmed_key = key.trim();
    let trimmed_val = val.trim();
    if trimmed_val.is_empty() {
        return;
    }
    if !ALLOWED_BAGGAGE_KEYS.contains(&trimmed_key) {
        return;
    }
    if is_path_like_value(trimmed_val) {
        return;
    }
    out.insert(trimmed_key.to_string(), trimmed_val.to_string());
}

/// Reject values resembling filesystem paths (`/`, `~`, `file://`, `C:\`).
pub fn is_path_like_value(val: &str) -> bool {
    let trimmed = val.trim();
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.starts_with('~') {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("file:") {
        return true;
    }
    let bytes = trimmed.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Serialize a JSON value for OTel attributes, wrapping outputs > 8192 bytes in valid JSON.
pub fn format_otel_json_value(value: &Value) -> String {
    let serialized = serde_json::to_string(value).unwrap_or_else(|_| "null".to_string());
    if serialized.len() <= MAX_OTEL_JSON_BYTES {
        return serialized;
    }
    let total_bytes = serialized.len();
    // Reserve space for wrapper JSON keys and escaped preview characters.
    let preview = utf8_safe_prefix(&serialized, 4096);
    serde_json::to_string(&json!({
        "_truncated": true,
        "total_bytes": total_bytes,
        "preview": preview,
    }))
    .unwrap_or_else(|_| {
        format!(r#"{{"_truncated":true,"total_bytes":{total_bytes},"preview":""}}"#)
    })
}

fn utf8_safe_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    &s[..idx]
}

/// Active `SpanKind::Server` guard for an MCP `tools/call` invocation.
pub struct ToolSpan {
    span: opentelemetry_sdk::trace::Span,
    context: Context,
}

impl ToolSpan {
    /// Start a `tools/call <tool_name>` server span attached to `extracted.context`.
    pub fn start(
        runtime: &TelemetryRuntime,
        tool_name: &str,
        protocol_version: &str,
        input: &Value,
        extracted: &ExtractedTraceContext,
    ) -> Self {
        let mut attrs = vec![
            KeyValue::new("gen_ai.operation.name", "execute_tool"),
            KeyValue::new("gen_ai.tool.name", tool_name.to_string()),
            KeyValue::new("mcp.method.name", "tools/call"),
            KeyValue::new("mcp.protocol.version", protocol_version.to_string()),
            KeyValue::new("openinference.span.kind", "TOOL"),
            KeyValue::new("input.value", format_otel_json_value(input)),
        ];
        if let Some(sampled) = extracted.parent_sampled {
            attrs.push(KeyValue::new("trace.parent_sampled", sampled));
        }
        for (k, v) in &extracted.baggage_attributes {
            attrs.push(KeyValue::new(k.clone(), v.clone()));
        }

        let builder = SpanBuilder::from_name(format!("tools/call {tool_name}"))
            .with_kind(SpanKind::Server)
            .with_attributes(attrs);
        let span = runtime
            .tracer()
            .build_with_context(builder, &extracted.context);
        // Attach the started span context so child HTTP/internal operations link under it.
        // We construct a lightweight handle via SpanContext propagation when running async tasks.
        let sc = span.span_context().clone();
        let mut child_cx = extracted.context.clone().with_remote_span_context(sc);
        if !extracted.baggage_attributes.is_empty() {
            let kvs: Vec<KeyValue> = extracted
                .baggage_attributes
                .iter()
                .map(|(k, v)| KeyValue::new(k.clone(), v.clone()))
                .collect();
            child_cx = child_cx.with_baggage(kvs);
        }
        Self {
            span,
            context: child_cx,
        }
    }

    pub fn context(&self) -> &Context {
        &self.context
    }

    /// Record output payload, byte size, and error status, then end the span.
    pub fn finish(mut self, output: &Value, is_error: bool, error_message: Option<&str>) {
        let serialized_len = serde_json::to_vec(output).map(|b| b.len()).unwrap_or(0);
        self.span
            .set_attribute(KeyValue::new("mcp.response_bytes", serialized_len as i64));
        self.span.set_attribute(KeyValue::new(
            "output.value",
            format_otel_json_value(output),
        ));
        if is_error {
            self.span.set_status(Status::error(
                error_message.unwrap_or("tool execution failed").to_string(),
            ));
        } else {
            self.span.set_status(Status::Ok);
        }
        self.span.end();
    }
}

/// Run an async tool handler under a Stage 3 `tools/call <tool_name>` server span.
pub async fn run_with_tool_span<F, Fut>(
    runtime: &TelemetryRuntime,
    tool_name: &str,
    protocol_version: &str,
    input: &Value,
    extracted: &ExtractedTraceContext,
    f: F,
) -> (Value, bool)
where
    F: FnOnce(Context) -> Fut,
    Fut: Future<Output = std::result::Result<Value, String>>,
{
    let span = ToolSpan::start(runtime, tool_name, protocol_version, input, extracted);
    let cx = span.context().clone();
    match f(cx).await {
        Ok(val) => {
            span.finish(&val, false, None);
            (val, false)
        }
        Err(msg) => {
            let err_val = json!({ "error": msg });
            span.finish(&err_val, true, Some(&msg));
            (err_val, true)
        }
    }
}

/// Pooled `reqwest::Client` wrapper emitting `SpanKind::Client` spans and propagating `traceparent`.
#[derive(Clone, Debug)]
pub struct TracedHttpClient {
    client: reqwest::Client,
    tracer: Option<SdkTracer>,
}

impl TracedHttpClient {
    /// Build a pooled `TracedHttpClient` bound to an optional `TelemetryRuntime`.
    pub fn new(runtime: Option<&TelemetryRuntime>) -> Result<Self> {
        let client = reqwest::Client::builder()
            .pool_max_idle_per_host(16)
            .timeout(Duration::from_secs(60))
            .build()?;
        Ok(Self {
            client,
            tracer: runtime.map(|r| r.tracer().clone()),
        })
    }

    pub fn with_client(client: reqwest::Client, runtime: Option<&TelemetryRuntime>) -> Self {
        Self {
            client,
            tracer: runtime.map(|r| r.tracer().clone()),
        }
    }

    pub fn raw_client(&self) -> &reqwest::Client {
        &self.client
    }

    /// Execute a `reqwest::Request` inside a child `SpanKind::Client` span.
    pub async fn execute(
        &self,
        mut request: reqwest::Request,
        parent_cx: &Context,
    ) -> Result<reqwest::Response> {
        let method = request.method().as_str().to_string();
        let url_str = sanitize_url_for_span(request.url());
        let span_name = format!("HTTP {method}");

        let attrs = vec![
            KeyValue::new("http.request.method", method),
            KeyValue::new("url.full", url_str),
        ];

        let mut span = if let Some(tracer) = &self.tracer {
            let builder = SpanBuilder::from_name(span_name)
                .with_kind(SpanKind::Client)
                .with_attributes(attrs);
            Some(tracer.build_with_context(builder, parent_cx))
        } else {
            None
        };

        if let Some(active_span) = &span {
            let outbound_cx = parent_cx
                .clone()
                .with_remote_span_context(active_span.span_context().clone());
            let mut injector = ReqwestHeaderInjector(request.headers_mut());
            TraceContextPropagator::new().inject_context(&outbound_cx, &mut injector);
            BaggagePropagator::new().inject_context(&outbound_cx, &mut injector);
        } else {
            let mut injector = ReqwestHeaderInjector(request.headers_mut());
            TraceContextPropagator::new().inject_context(parent_cx, &mut injector);
        }

        match self.client.execute(request).await {
            Ok(resp) => {
                let code = resp.status().as_u16();
                if let Some(s) = &mut span {
                    s.set_attribute(KeyValue::new("http.response.status_code", i64::from(code)));
                    if resp.status().is_server_error() {
                        s.set_status(Status::error(format!("HTTP {code}")));
                    } else {
                        s.set_status(Status::Ok);
                    }
                    s.end();
                }
                Ok(resp)
            }
            Err(err) => {
                if let Some(s) = &mut span {
                    s.set_status(Status::error(err.to_string()));
                    s.end();
                }
                Err(ZotError::Http(err))
            }
        }
    }

    pub fn request(&self, method: reqwest::Method, url: &str) -> Result<reqwest::RequestBuilder> {
        let parsed = Url::parse(url)
            .map_err(|e| ZotError::InvalidInput(format!("invalid URL '{url}': {e}")))?;
        Ok(self.client.request(method, parsed))
    }

    pub async fn send_builder(
        &self,
        builder: reqwest::RequestBuilder,
        parent_cx: &Context,
    ) -> Result<reqwest::Response> {
        let req = builder.build()?;
        self.execute(req, parent_cx).await
    }
}

fn sanitize_url_for_span(url: &Url) -> String {
    let mut clean = url.clone();
    if !clean.username().is_empty() || clean.password().is_some() {
        let _ = clean.set_username("");
        let _ = clean.set_password(None);
    }
    clean.to_string()
}

struct ReqwestHeaderInjector<'a>(&'a mut reqwest::header::HeaderMap);

impl Injector for ReqwestHeaderInjector<'_> {
    fn set(&mut self, key: &str, value: String) {
        if value.is_empty() {
            return;
        }
        if let (Ok(name), Ok(val)) = (
            reqwest::header::HeaderName::from_bytes(key.as_bytes()),
            reqwest::header::HeaderValue::from_str(&value),
        ) {
            self.0.insert(name, val);
        }
    }
}

/// Boxed future alias when callers wrap telemetry tasks.
pub type BoxTelemetryFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::trace::SpanKind;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn otlp_config_requires_endpoint_when_required() {
        let env = HashMap::<String, String>::new();
        let err = OtlpConfig::from_lookup(|k| env.get(k).cloned(), true).unwrap_err();
        assert!(err.to_string().contains("ZOTMCP_REQUIRE_OTLP=true"));

        let ok = OtlpConfig::from_lookup(|k| env.get(k).cloned(), false).unwrap();
        assert!(ok.traces_endpoint.is_none());
    }

    #[test]
    fn otlp_config_supports_genai_engine_and_paired_cf_headers() {
        let mut env = HashMap::new();
        env.insert(
            "GENAI_ENGINE_TRACE_ENDPOINT".to_string(),
            "https://trace.example.org".to_string(),
        );
        env.insert(
            "GENAI_ENGINE_TRACE_PROTOCOL".to_string(),
            "http/protobuf".to_string(),
        );
        env.insert(
            "GENAI_ENGINE_API_KEY".to_string(),
            "secret-token".to_string(),
        );
        env.insert("PHOENIX_MCP_PROJECT".to_string(), "zotmcp-proj".to_string());
        env.insert("CF_ACCESS_CLIENT_ID".to_string(), "cf-id".to_string());
        env.insert("CF_ACCESS_CLIENT_SECRET".to_string(), "cf-sec".to_string());

        let cfg = OtlpConfig::from_lookup(|k| env.get(k).cloned(), true).unwrap();
        assert_eq!(
            cfg.traces_endpoint.as_deref(),
            Some("https://trace.example.org/v1/traces")
        );
        assert_eq!(
            cfg.headers.get("Authorization").map(String::as_str),
            Some("Bearer secret-token")
        );
        assert_eq!(
            cfg.headers.get("CF-Access-Client-Id").map(String::as_str),
            Some("cf-id")
        );
        assert_eq!(
            cfg.headers
                .get("CF-Access-Client-Secret")
                .map(String::as_str),
            Some("cf-sec")
        );
        assert_eq!(cfg.project_name.as_deref(), Some("zotmcp-proj"));

        // Mismatched CF headers fail fast
        env.remove("CF_ACCESS_CLIENT_SECRET");
        assert!(OtlpConfig::from_lookup(|k| env.get(k).cloned(), false).is_err());
    }

    #[test]
    fn extract_trace_context_merges_and_filters_allowlist_and_paths() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "traceparent",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
                .parse()
                .unwrap(),
        );
        headers.insert(
            "baggage",
            "session.id=http-sess,artifacts_dir=/tmp/bad,agent.id=http-agent"
                .parse()
                .unwrap(),
        );

        let meta = json!({
            "traceparent": "00-11111111111111111111111111111111-2222222222222222-00",
            "baggage": "session.id=meta-sess,prompt.id=~/secret,conversation_id=conv-1"
        });
        let session = json!({
            "session_id": "sess-final",
            "agent_id": "agent-final",
            "prompt_id": "prompt-ok"
        });

        let extracted = extract_trace_context(Some(&meta), &headers, Some(&session));
        assert_eq!(extracted.parent_sampled, Some(false));
        assert_eq!(
            extracted
                .context
                .span()
                .span_context()
                .trace_id()
                .to_string(),
            "11111111111111111111111111111111"
        );
        assert_eq!(
            extracted
                .baggage_attributes
                .get("session.id")
                .map(String::as_str),
            Some("sess-final")
        );
        assert_eq!(
            extracted
                .baggage_attributes
                .get("agent.id")
                .map(String::as_str),
            Some("agent-final")
        );
        assert_eq!(
            extracted
                .baggage_attributes
                .get("prompt.id")
                .map(String::as_str),
            Some("prompt-ok")
        );
        assert_eq!(
            extracted
                .baggage_attributes
                .get("conversation_id")
                .map(String::as_str),
            Some("conv-1")
        );
        assert!(!extracted.baggage_attributes.contains_key("artifacts_dir"));
    }

    #[test]
    fn extract_trace_context_keeps_baggage_without_traceparent_and_rejects_paths() {
        let mut headers = HashMap::new();
        headers.insert(
            "baggage".to_string(),
            "agent.parent_run=run-42,gen_ai.conversation.id=file:///etc/passwd,root_conversation_id=C:\\win,parent.session.id=parent-9".to_string(),
        );

        let extracted = extract_trace_context(None, &headers, None);
        assert_eq!(extracted.parent_sampled, None);
        assert_eq!(
            extracted
                .baggage_attributes
                .get("agent.parent_run")
                .map(String::as_str),
            Some("run-42")
        );
        assert_eq!(
            extracted
                .baggage_attributes
                .get("parent.session.id")
                .map(String::as_str),
            Some("parent-9")
        );
        assert!(!extracted
            .baggage_attributes
            .contains_key("gen_ai.conversation.id"));
        assert!(!extracted
            .baggage_attributes
            .contains_key("root_conversation_id"));
    }

    #[test]
    fn format_otel_json_value_truncates_utf8_safely_into_valid_json() {
        let small = json!({"ok": true});
        assert_eq!(format_otel_json_value(&small), r#"{"ok":true}"#);

        let big_text = "é".repeat(5000);
        let big = json!({ "text": big_text });
        let formatted = format_otel_json_value(&big);
        let parsed: Value = serde_json::from_str(&formatted).expect("valid JSON");
        assert_eq!(parsed["_truncated"], json!(true));
        assert!(parsed["total_bytes"].as_u64().unwrap() > MAX_OTEL_JSON_BYTES as u64);
        assert!(!parsed["preview"].as_str().unwrap().is_empty());
    }

    #[tokio::test]
    async fn always_on_sampler_records_unsampled_parent_and_traced_http_client_propagates() {
        let exporter = InMemorySpanExporter::default();
        let runtime = TelemetryRuntime::for_tests(exporter.clone(), Some("test-proj"));

        // Local mock HTTP server reading traceparent header
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = socket.read(&mut buf).await.unwrap();
            let req_text = String::from_utf8_lossy(&buf[..n]).to_string();
            let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
            socket.write_all(resp.as_bytes()).await.unwrap();
            req_text
        });

        let headers = HeaderMap::new();
        let meta = json!({
            "traceparent": "00-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bbbbbbbbbbbbbbbb-00"
        });
        let extracted = extract_trace_context(Some(&meta), &headers, None);
        assert_eq!(extracted.parent_sampled, Some(false));

        let http_client = TracedHttpClient::new(Some(&runtime)).unwrap();
        let input = json!({"query": "test"});
        let span = ToolSpan::start(&runtime, "search_library", "2025-11-25", &input, &extracted);
        let req = http_client
            .request(reqwest::Method::GET, &format!("http://{addr}/ping"))
            .unwrap()
            .build()
            .unwrap();
        let resp = http_client.execute(req, span.context()).await.unwrap();
        assert_eq!(resp.status(), 200);
        span.finish(&json!({"hits": 0}), false, None);

        let raw_req = server_task.await.unwrap().to_ascii_lowercase();
        assert!(raw_req.contains("traceparent: 00-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-"));

        runtime.force_flush().unwrap();
        let spans = exporter.get_finished_spans().unwrap();
        assert_eq!(spans.len(), 2);

        let client_span = spans
            .iter()
            .find(|s| s.span_kind == SpanKind::Client)
            .unwrap();
        let server_span = spans
            .iter()
            .find(|s| s.span_kind == SpanKind::Server)
            .unwrap();
        assert_eq!(server_span.name, "tools/call search_library");
        assert_eq!(client_span.name, "HTTP GET");
        assert_eq!(
            client_span.parent_span_id,
            server_span.span_context.span_id()
        );
        assert!(server_span
            .attributes
            .iter()
            .any(|kv| kv.key.as_str() == "trace.parent_sampled" && kv.value == false.into()));
    }

    #[tokio::test]
    async fn tool_span_and_5xx_http_set_error_status() {
        let exporter = InMemorySpanExporter::default();
        let runtime = TelemetryRuntime::for_tests(exporter.clone(), None);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 2048];
            let _ = socket.read(&mut buf).await.unwrap();
            socket
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\nContent-Length: 3\r\n\r\nbad")
                .await
                .unwrap();
        });

        let http = TracedHttpClient::new(Some(&runtime)).unwrap();
        let headers = HeaderMap::new();
        let extracted = extract_trace_context(None, &headers, None);
        let (val, is_err) = run_with_tool_span(
            &runtime,
            "failing_tool",
            "2025-11-25",
            &json!({"x": 1}),
            &extracted,
            |cx| async move {
                let req = http
                    .request(reqwest::Method::GET, &format!("http://{addr}/fail"))
                    .unwrap()
                    .build()
                    .unwrap();
                let resp = http.execute(req, &cx).await.unwrap();
                assert_eq!(resp.status(), 502);
                Err("upstream 502".to_string())
            },
        )
        .await;
        assert!(is_err);
        assert_eq!(val["error"], "upstream 502");

        runtime.force_flush().unwrap();
        let spans = exporter.get_finished_spans().unwrap();
        assert_eq!(spans.len(), 2);
        assert!(spans
            .iter()
            .all(|s| matches!(s.status, Status::Error { .. })));
    }
}
