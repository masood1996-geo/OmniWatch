//! Router assembly and middleware stack.

pub mod handlers;
pub mod middleware;

use crate::app::AppContext;
use axum::extract::DefaultBodyLimit;
use axum::middleware::from_fn_with_state;
use axum::routing::{get, post};
use axum::Router;
use std::sync::Arc;
use tower_http::compression::CompressionLayer;
use tower_http::services::{ServeDir, ServeFile};
use tower_http::trace::TraceLayer;

use middleware::{admin_guard, auth_and_limit, cors_layer, security_headers, sweep_guard};

pub fn build_router(ctx: Arc<AppContext>) -> Router {
    let public = Router::new()
        .route("/health", get(handlers::health))
        .route("/client-errors", post(handlers::post_client_error));

    let protected = Router::new()
        .route("/adapters", get(handlers::adapters))
        .route("/events", get(handlers::events))
        .route("/delta", get(handlers::delta))
        .route("/history", get(handlers::history))
        .route("/history/sweeps", get(handlers::history_sweeps))
        .route("/history/events/{id}", get(handlers::history_event))
        .route("/live-tracking", get(handlers::live_tracking))
        .route("/alert-rules", get(handlers::list_alert_rules))
        .route("/chat", post(handlers::chat))
        .route_layer(from_fn_with_state(ctx.clone(), auth_and_limit));

    let admin = Router::new()
        .route("/alert-rules", post(handlers::create_alert_rule))
        .route(
            "/alert-rules/{id}",
            axum::routing::put(handlers::update_alert_rule).delete(handlers::delete_alert_rule),
        )
        .route("/alert-rules/test", post(handlers::test_alert_rule))
        .route(
            "/admin/keys",
            get(handlers::list_keys).post(handlers::create_key),
        )
        .route(
            "/admin/keys/{id}",
            axum::routing::delete(handlers::revoke_key),
        )
        .route("/client-errors", get(handlers::get_client_errors))
        .route_layer(from_fn_with_state(ctx.clone(), admin_guard));

    let sweep = Router::new()
        .route("/sweep", post(handlers::sweep))
        .route_layer(from_fn_with_state(ctx.clone(), sweep_guard));

    let stream = Router::new()
        .route("/stream", get(handlers::stream))
        .route_layer(from_fn_with_state(ctx.clone(), auth_and_limit));

    // Compress normal API routes, but never the long-lived SSE stream.
    let api = Router::new()
        .merge(public)
        .merge(protected)
        .merge(admin)
        .merge(sweep)
        .layer(CompressionLayer::new().gzip(true))
        .merge(stream)
        .layer(DefaultBodyLimit::max(256 * 1024))
        .fallback(handlers::api_not_found)
        .with_state(ctx.clone());

    let app = Router::new().nest("/api", api);
    let app = match &ctx.client_dir {
        Some(dir) => {
            let index = dir.join("index.html");
            app.fallback_service(ServeDir::new(dir).not_found_service(ServeFile::new(index)))
        }
        None => app.fallback(handlers::client_not_built),
    };
    let app = if let Some(cors) = cors_layer(&ctx.cfg) {
        app.layer(cors)
    } else {
        app
    };
    let app = app.layer(TraceLayer::new_for_http().make_span_with(
        move |request: &axum::extract::Request| {
            // Path only: never log query strings (SSE api_key / provider keys).
            tracing::debug_span!(
                "request",
                method = %request.method(),
                path = %request.uri().path()
            )
        },
    ));
    app.layer(from_fn_with_state(ctx.clone(), security_headers))
}
