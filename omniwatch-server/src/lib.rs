//! OmniWatch server (Rust): provenance-tracked OSINT sweep pipeline with history,
//! alerting, SSE and live tracking. The HTTP API is compatible with the Next.js
//! dashboard static export in `omniwatch-client/out`.

pub mod alerts;
pub mod app;
pub mod config;
pub mod error;
pub mod http;
pub mod live;
pub mod model;
pub mod pipeline;
pub mod ratelimit;
pub mod sources;
pub mod sse;
pub mod store;

pub use app::{AppContext, ClientErrorEntry, VERSION};
pub use config::Config;
pub use http::build_router;

/// Build the full HTTP application for a given context.
pub fn create_app(ctx: std::sync::Arc<AppContext>) -> axum::Router {
    http::build_router(ctx)
}
