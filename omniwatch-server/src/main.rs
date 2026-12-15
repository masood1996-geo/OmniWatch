use anyhow::Context;
use omniwatch_server::config::Config;
use omniwatch_server::sources::registry::build_registry;
use omniwatch_server::AppContext;
use std::sync::Arc;
use std::time::Duration;
use tracing_subscriber::EnvFilter;

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .compact()
        .try_init();
}

async fn wait_for_shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_tracing();
    let cfg = Arc::new(Config::load());
    let adapters = build_registry(&cfg);
    let ctx = AppContext::build(cfg.clone(), adapters).context("bootstrapping OmniWatch")?;
    let router = omniwatch_server::http::build_router(ctx.clone());

    let listener = tokio::net::TcpListener::bind(("0.0.0.0", cfg.port))
        .await
        .with_context(|| format!("binding port {}", cfg.port))?;
    tracing::info!(
        "[OmniWatch] listening on http://localhost:{} (runtime=rust v{})",
        cfg.port,
        omniwatch_server::VERSION
    );
    tracing::info!(
        "[OmniWatch] CORS: {} | rate limit: {}/min | admin key: {} | client dir: {}",
        cfg.cors_origin.as_deref().unwrap_or("deny-remote"),
        cfg.rate_limit_per_min,
        if cfg.admin_api_key.is_empty() {
            "not set"
        } else {
            "set"
        },
        ctx.client_dir
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "not found (API only)".to_string())
    );

    // Initial sweep + periodic sweeps. run() serializes concurrent callers.
    let sweep_engine = ctx.engine.clone();
    let sweep_shutdown = ctx.shutdown.clone();
    let refresh_interval_ms = cfg.refresh_interval_ms;
    tokio::spawn(async move {
        let first = sweep_engine.run().await;
        tracing::info!(
            "[Sweep] initial sweep: {} signals in {}ms",
            first.events.len(),
            first.duration_ms
        );
        let mut interval = tokio::time::interval(Duration::from_millis(refresh_interval_ms));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await; // consume the immediate tick
        loop {
            tokio::select! {
                _ = sweep_shutdown.cancelled() => break,
                _ = interval.tick() => {
                    let result = sweep_engine.run().await;
                    tracing::info!(
                        "[Sweep] periodic sweep: {} signals, {} error sources",
                        result.events.len(),
                        result.error_sources
                    );
                }
            }
        }
    });

    ctx.live.start(ctx.shutdown.clone());

    let shutdown_ctx = ctx.clone();
    let server = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        wait_for_shutdown_signal().await;
        tracing::info!("[OmniWatch] shutdown requested");
        shutdown_ctx.shutdown.cancel();
    });
    if let Err(err) = server.await {
        tracing::error!("[OmniWatch] server error: {err}");
    }
    ctx.shutdown.cancel();
    ctx.live.stop();
    // Flush the SQLite WAL before exit.
    if let Err(err) = ctx
        .store
        .with_conn(|conn| conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)"))
    {
        tracing::warn!("[OmniWatch] WAL checkpoint failed: {err}");
    }
    Ok(())
}
