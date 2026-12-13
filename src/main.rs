//! ZotMCP binary entrypoint (`serve --transport http|stdio`, `sync --once`).

use std::sync::{Arc, RwLock};
use std::time::Duration;

use clap::Parser;
use opentelemetry::Context;
use tokio::sync::watch;

use zotmcp::cli::{Cli, Commands, Transport};
use zotmcp::config::{AppConfig, ZoteroMode};
use zotmcp::db::Database;
use zotmcp::embedder::{build_embedder, build_reranker};
use zotmcp::error::Result;
use zotmcp::mcp::{run_http, run_stdio};
use zotmcp::pdf::MistralOcrProvider;
use zotmcp::sync::{spawn_embedding_worker, SyncEngine};
use zotmcp::telemetry::{init_stderr_tracing, OtlpConfig, TelemetryRuntime, TracedHttpClient};
use zotmcp::tools::AppState;
use zotmcp::vectors::VectorStore;
use zotmcp::zotero::ZoteroClient;

#[tokio::main]
async fn main() {
    init_stderr_tracing();
    if let Err(err) = run().await {
        tracing::error!(error = %err, "zotmcp exited with error");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    let config = AppConfig::from_env()?;
    let otlp_cfg = OtlpConfig::from_env(config.require_otlp)?;
    let telemetry = TelemetryRuntime::init(&otlp_cfg)?;
    telemetry.install_global();

    let http = TracedHttpClient::new(Some(&telemetry))?;
    let embedder = build_embedder(&config.embedder, http.clone())?;
    let reranker = build_reranker(&config.reranker, http.clone())?;

    let profile_name = match &cli.command {
        Commands::Serve(args) => args.profile.as_deref(),
        Commands::Sync(args) => args.profile.as_deref(),
    };
    let profile = config.profile(profile_name)?.clone();

    let db = Database::open(&profile.db_path)?;
    let vec_dim = embedder
        .as_ref()
        .map(|e| e.dim())
        .unwrap_or(config.embedder.dim);
    let vectors = Arc::new(RwLock::new(VectorStore::open_or_create(
        &profile.vectors_path,
        vec_dim,
    )?));

    let ocr: Option<Arc<dyn zotmcp::pdf::OcrProvider>> =
        config.upstream.mistral_api_key.as_ref().map(|key| {
            Arc::new(MistralOcrProvider::new(
                http.clone(),
                key.clone(),
                config.upstream.mistral_base_url.clone(),
            )) as Arc<dyn zotmcp::pdf::OcrProvider>
        });

    let (embed_queue, worker_handle) =
        spawn_embedding_worker(db.clone(), vectors.clone(), embedder.clone());
    let zotero = ZoteroClient::new(profile.clone(), http.clone());
    let sync_engine = SyncEngine::new(
        zotero,
        db.clone(),
        vectors.clone(),
        embed_queue.clone(),
        ocr.clone(),
    );

    match cli.command {
        Commands::Sync(args) => {
            if args.once {
                let report = sync_engine.sync_once(&Context::new()).await?;
                tracing::info!(?report, "sync --once completed");
            } else {
                let (_shut_tx, shut_rx) = watch::channel(false);
                sync_engine
                    .run_stream_subscriber(Duration::from_secs(60), shut_rx)
                    .await;
            }
        }
        Commands::Serve(args) => {
            let (shut_tx, shut_rx) = watch::channel(false);
            let bg_engine = sync_engine.clone();
            let stream_task = if profile.mode != ZoteroMode::Offline {
                Some(tokio::spawn(async move {
                    bg_engine
                        .run_stream_subscriber(Duration::from_secs(60), shut_rx)
                        .await;
                }))
            } else {
                None
            };

            let state = AppState::new(
                config,
                profile,
                db,
                vectors,
                embedder,
                reranker,
                sync_engine.stream_connected.clone(),
                telemetry.clone(),
                http,
                embed_queue,
                ocr,
            );

            let res = match args.transport {
                Transport::Stdio => run_stdio(state).await,
                Transport::Http => run_http(state, args.bind).await,
            };

            let _ = shut_tx.send(true);
            if let Some(t) = stream_task {
                let _ = t.await;
            }
            res?;
        }
    }

    drop(sync_engine);
    let _ = worker_handle.await;
    telemetry.shutdown()?;
    Ok(())
}
