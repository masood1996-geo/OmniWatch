//! Application state and dependency wiring.

use crate::alerts::channels::build_channels;
use crate::alerts::engine::AlertEngine;
use crate::config::Config;
use crate::live::{LiveTracking, SharedClients};
use crate::pipeline::sweep::{ObserverFn, SweepEngine, SweepOutcome};
use crate::ratelimit::RateLimiter;
use crate::sources::Adapter;
use crate::sse::SseHub;
use crate::store::api_keys::ApiKeyStore;
use crate::store::history::HistoryStore;
use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio_util::sync::CancellationToken;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientErrorEntry {
    pub at: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stack: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub component_stack: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
}

pub struct AppContext {
    pub cfg: Arc<Config>,
    pub clients: Arc<SharedClients>,
    pub engine: Arc<SweepEngine>,
    pub store: Arc<HistoryStore>,
    pub alerts: Arc<AlertEngine>,
    pub keys: Arc<ApiKeyStore>,
    pub hub: Arc<SseHub>,
    pub live: Arc<LiveTracking>,
    pub limiter: Arc<RateLimiter>,
    pub chat_limiter: Arc<RateLimiter>,
    pub client_error_limiter: Arc<RateLimiter>,
    pub client_errors: Arc<Mutex<Vec<ClientErrorEntry>>>,
    pub started_at: Instant,
    pub shutdown: CancellationToken,
    pub client_dir: Option<PathBuf>,
}

impl AppContext {
    /// Wire all shared state. The sweep observer persists sweeps, broadcasts SSE frames
    /// and kicks off alert evaluation for newly seen events.
    pub fn build(cfg: Arc<Config>, adapters: Vec<Adapter>) -> Result<Arc<Self>> {
        let clients = SharedClients::new();
        let store = HistoryStore::open(&cfg.history_db_path, cfg.history_retention_days)
            .with_context(|| format!("opening history store {}", cfg.history_db_path))?;
        let keys = ApiKeyStore::new(store.clone())?;
        let channels = build_channels(&cfg, &clients.http);
        let alerts = AlertEngine::new(store.clone(), channels)?;
        let engine = SweepEngine::new(cfg.clone(), clients.clone(), adapters);
        let hub = SseHub::new(cfg.max_sse_clients);
        let live = LiveTracking::new(cfg.clone(), clients.clone());
        let limiter = RateLimiter::new(cfg.rate_limit_per_min, 60_000);
        let chat_limiter = RateLimiter::new(cfg.chat_rate_limit_per_min, 60_000);
        let client_error_limiter = RateLimiter::new(30, 60_000);

        let observer: ObserverFn = {
            let store = store.clone();
            let hub = hub.clone();
            let alerts = alerts.clone();
            Arc::new(move |outcome: SweepOutcome| {
                let store = store.clone();
                let hub = hub.clone();
                let alerts = alerts.clone();
                Box::pin(async move {
                    if let Err(err) = store.record_sweep(&outcome.result) {
                        tracing::warn!("[History] Record failed: {err}");
                    }
                    hub.broadcast(&json!({
                        "type": "sweep_complete",
                        "count": outcome.result.events.len(),
                        "timestamp": outcome.result.timestamp,
                        "durationMs": outcome.result.duration_ms,
                        "errorSources": outcome.result.error_sources,
                    }));
                    let new_events = outcome.new_events;
                    if !new_events.is_empty() {
                        tokio::spawn(async move {
                            match alerts.evaluate(&new_events).await {
                                Ok(stats) if stats.sent > 0 || stats.errors > 0 => {
                                    tracing::info!(
                                        "[Alerts] sent={} errors={}",
                                        stats.sent,
                                        stats.errors
                                    );
                                }
                                Ok(_) => {}
                                Err(err) => tracing::warn!("[Alerts] evaluation failed: {err}"),
                            }
                        });
                    }
                })
            })
        };
        engine.set_observer(observer);

        let client_dir = find_client_dir();
        Ok(Arc::new(Self {
            cfg,
            clients,
            engine,
            store,
            alerts,
            keys,
            hub,
            live,
            limiter,
            chat_limiter,
            client_error_limiter,
            client_errors: Arc::new(Mutex::new(Vec::new())),
            started_at: Instant::now(),
            shutdown: CancellationToken::new(),
            client_dir,
        }))
    }
}

fn find_client_dir() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(dir) = std::env::var("CLIENT_DIR") {
        if !dir.trim().is_empty() {
            candidates.push(PathBuf::from(dir));
        }
    }
    for relative in [
        "omniwatch-client/out",
        "../omniwatch-client/out",
        "../../omniwatch-client/out",
        "client/out",
        "../client/out",
    ] {
        candidates.push(PathBuf::from(relative));
    }
    if let Some(dir) = option_env!("CARGO_MANIFEST_DIR") {
        let base = Path::new(dir);
        candidates.push(base.join("../omniwatch-client/out"));
        candidates.push(base.join("client/out"));
    }
    candidates
        .into_iter()
        .find(|path| path.join("index.html").exists())
}
