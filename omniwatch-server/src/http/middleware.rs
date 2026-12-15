//! Auth, rate limiting, admin guards, CORS and security headers.

use crate::app::AppContext;
use crate::error::ApiError;
use crate::store::api_keys::{safe_compare, ApiScope};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, FromRequest, FromRequestParts, Request, State};
use axum::http::header::{self, HeaderValue};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde::de::DeserializeOwned;
use std::net::SocketAddr;
use std::sync::Arc;
use tower_http::cors::{AllowOrigin, CorsLayer};

/// Optional peer address extractor (works with or without
/// `into_make_service_with_connect_info`, which tests do not use).
pub struct PeerAddr(pub Option<String>);

impl<S> FromRequestParts<S> for PeerAddr
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        let addr = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(addr)| addr.ip().to_string());
        Ok(PeerAddr(addr))
    }
}

#[derive(Debug, Clone)]
pub struct AuthInfo {
    pub api_key_id: Option<i64>,
    pub scopes: Vec<ApiScope>,
    /// Rate-limit identity: `key:<id>`, `admin:<ip>` or `ip:<addr>`.
    pub identity: String,
    pub is_admin: bool,
}

impl AuthInfo {
    pub fn has_scope(&self, scope: ApiScope) -> bool {
        self.scopes.contains(&scope)
    }
}

pub fn parse_bearer(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    if raw.is_empty() {
        return None;
    }
    let token = if raw.len() >= 7 && raw[..7].eq_ignore_ascii_case("bearer ") {
        raw[7..].trim()
    } else {
        raw
    };
    (!token.is_empty()).then(|| token.to_string())
}

fn query_param(query: Option<&str>, key: &str) -> Option<String> {
    for pair in query?.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            return urlencoding::decode(v).ok().map(|s| s.into_owned());
        }
    }
    None
}

pub fn client_ip(req: &Request, cfg: &crate::config::Config) -> String {
    if cfg.trust_proxy {
        if let Some(value) = req
            .headers()
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
        {
            if let Some(first) = value.split(',').next() {
                let first = first.trim();
                if !first.is_empty() {
                    return first.to_string();
                }
            }
        }
        if let Some(value) = req.headers().get("x-real-ip").and_then(|v| v.to_str().ok()) {
            if !value.trim().is_empty() {
                return value.trim().to_string();
            }
        }
    }
    req.extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Resolve optional API-key auth, enforce `REQUIRE_API_KEY`, then apply the general
/// token-bucket rate limit. Inserts `AuthInfo` into request extensions.
pub async fn auth_and_limit(
    State(ctx): State<Arc<AppContext>>,
    mut req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    let mut token = parse_bearer(req.headers());
    // EventSource cannot set headers; only the SSE route accepts a query-string key.
    if token.is_none() && path.ends_with("/stream") {
        token = query_param(req.uri().query(), "api_key");
    }
    let ip = client_ip(&req, &ctx.cfg);
    let mut info = AuthInfo {
        api_key_id: None,
        scopes: Vec::new(),
        identity: format!("ip:{ip}"),
        is_admin: false,
    };
    if let Some(token) = token {
        if token.starts_with("ow_") {
            match ctx.keys.verify(&token) {
                Some(record) => {
                    info.api_key_id = Some(record.id);
                    info.identity = format!("key:{}", record.id);
                    info.is_admin = record.scopes.contains(&ApiScope::Admin);
                    info.scopes = record.scopes;
                }
                None => {
                    // Count invalid-key attempts against the caller's IP bucket.
                    if let Err(retry_after) = ctx
                        .limiter
                        .check(&format!("ip:{ip}"), chrono::Utc::now().timestamp_millis())
                    {
                        return ApiError::rate_limited(retry_after).into_response();
                    }
                    return ApiError::unauthorized(
                        "invalid_api_key",
                        "API key is invalid or revoked.",
                    )
                    .into_response();
                }
            }
        } else if !ctx.cfg.admin_api_key.is_empty() && safe_compare(&token, &ctx.cfg.admin_api_key)
        {
            info.is_admin = true;
            info.identity = format!("admin:{ip}");
            info.scopes = vec![ApiScope::Read, ApiScope::Admin];
        } else if ctx.cfg.require_api_key {
            return ApiError::unauthorized(
                "api_key_required",
                "An API key is required for this endpoint.",
            )
            .into_response();
        }
    } else if ctx.cfg.require_api_key {
        return ApiError::unauthorized(
            "api_key_required",
            "An API key is required for this endpoint.",
        )
        .into_response();
    }
    let now_ms = chrono::Utc::now().timestamp_millis();
    if let Err(retry_after) = ctx.limiter.check(&info.identity, now_ms) {
        return ApiError::rate_limited(retry_after).into_response();
    }
    req.extensions_mut().insert(info);
    next.run(req).await
}

fn admin_candidate(req: &Request) -> Option<String> {
    if let Some(value) = req
        .headers()
        .get("x-admin-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        return Some(value.to_string());
    }
    parse_bearer(req.headers())
}

enum AdminCheck {
    Ok,
    Unauthorized,
    NotConfigured,
}

fn check_admin(ctx: &AppContext, req: &Request) -> AdminCheck {
    let candidate = admin_candidate(req);
    let matches_admin_key = !ctx.cfg.admin_api_key.is_empty()
        && candidate
            .as_deref()
            .map(|c| safe_compare(c, &ctx.cfg.admin_api_key))
            .unwrap_or(false);
    if matches_admin_key {
        return AdminCheck::Ok;
    }
    // Improvement: issueable admin-scoped API keys also work on admin endpoints.
    if let Some(token) = candidate.as_deref().filter(|c| c.starts_with("ow_")) {
        if let Some(record) = ctx.keys.verify(token) {
            if record.scopes.contains(&ApiScope::Admin) {
                return AdminCheck::Ok;
            }
        }
    }
    if ctx.cfg.admin_api_key.is_empty() {
        AdminCheck::NotConfigured
    } else {
        AdminCheck::Unauthorized
    }
}

pub async fn admin_guard(State(ctx): State<Arc<AppContext>>, req: Request, next: Next) -> Response {
    let ip = client_ip(&req, &ctx.cfg);
    if let Err(retry_after) = ctx.limiter.check(
        &format!("admin-ip:{ip}"),
        chrono::Utc::now().timestamp_millis(),
    ) {
        return ApiError::rate_limited(retry_after).into_response();
    }
    match check_admin(&ctx, &req) {
        AdminCheck::Ok => next.run(req).await,
        AdminCheck::Unauthorized => {
            ApiError::unauthorized("unauthorized", "Valid ADMIN_API_KEY required.").into_response()
        }
        AdminCheck::NotConfigured => ApiError::unavailable(
            "admin_key_not_configured",
            "ADMIN_API_KEY is not set; administrative endpoints are locked.",
        )
        .into_response(),
    }
}

/// Manual sweeps: when no admin key is configured they are allowed only in
/// non-production environments (same behavior as before) — the default remains locked.
pub async fn sweep_guard(State(ctx): State<Arc<AppContext>>, req: Request, next: Next) -> Response {
    let ip = client_ip(&req, &ctx.cfg);
    if let Err(retry_after) = ctx.limiter.check(
        &format!("admin-ip:{ip}"),
        chrono::Utc::now().timestamp_millis(),
    ) {
        return ApiError::rate_limited(retry_after).into_response();
    }
    if ctx.cfg.admin_api_key.is_empty() && !ctx.cfg.production() && admin_candidate(&req).is_none()
    {
        return next.run(req).await;
    }
    match check_admin(&ctx, &req) {
        AdminCheck::Ok => next.run(req).await,
        AdminCheck::Unauthorized => {
            ApiError::unauthorized("unauthorized", "Valid ADMIN_API_KEY required.").into_response()
        }
        AdminCheck::NotConfigured => ApiError::unavailable(
            "admin_key_not_configured",
            "Set ADMIN_API_KEY to enable manual sweeps.",
        )
        .into_response(),
    }
}

pub async fn security_headers(
    State(ctx): State<Arc<AppContext>>,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        "permissions-policy",
        HeaderValue::from_static("geolocation=(), camera=(), microphone=()"),
    );
    headers.insert(
        "cross-origin-opener-policy",
        HeaderValue::from_static("same-origin"),
    );
    if let Ok(value) = HeaderValue::from_str(&uuid::Uuid::new_v4().to_string()) {
        headers.insert("x-request-id", value);
    }
    if ctx.cfg.production() {
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(
                "default-src 'self'; img-src 'self' data: blob: https:; style-src 'self' 'unsafe-inline'; script-src 'self' 'unsafe-inline'; connect-src 'self' https: blob: data:; worker-src 'self' blob:; child-src 'self' blob:; font-src 'self' data: https:; frame-ancestors 'none'; object-src 'none'; base-uri 'self'; form-action 'self'",
            ),
        );
        if ctx.cfg.hsts {
            headers.insert(
                header::STRICT_TRANSPORT_SECURITY,
                HeaderValue::from_static("max-age=31536000; includeSubDomains"),
            );
        }
    }
    if path.starts_with("/api/") && !path.ends_with("/stream") {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    } else if path.starts_with("/_next/static/") {
        // Content-hashed build assets never change for a given URL.
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=31536000, immutable"),
        );
    } else if !path.starts_with("/api/") && !headers.contains_key(header::CACHE_CONTROL) {
        // HTML shell / RSC payloads must revalidate so new deploys load new chunks.
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    }
    res
}

pub fn cors_layer(cfg: &crate::config::Config) -> Option<CorsLayer> {
    match &cfg.cors_origin {
        None => None,
        Some(origin) if origin.trim() == "*" => Some(
            CorsLayer::new()
                .allow_origin(tower_http::cors::Any)
                .allow_methods(tower_http::cors::Any)
                .allow_headers(tower_http::cors::Any)
                .expose_headers([axum::http::HeaderName::from_static("retry-after")]),
        ),
        Some(origins) => {
            let parsed: Vec<HeaderValue> = origins
                .split(',')
                .map(str::trim)
                .filter(|o| !o.is_empty())
                .filter_map(|o| HeaderValue::from_str(o).ok())
                .collect();
            if parsed.is_empty() {
                return None;
            }
            Some(
                CorsLayer::new()
                    .allow_origin(AllowOrigin::list(parsed))
                    .allow_methods([
                        Method::GET,
                        Method::POST,
                        Method::PUT,
                        Method::DELETE,
                        Method::OPTIONS,
                    ])
                    .allow_headers([
                        header::AUTHORIZATION,
                        header::CONTENT_TYPE,
                        header::ACCEPT,
                        header::HeaderName::from_static("x-admin-key"),
                        header::HeaderName::from_static("last-event-id"),
                    ])
                    .expose_headers([axum::http::HeaderName::from_static("retry-after")]),
            )
        }
    }
}

/// JSON body extractor with JSON error responses and a clear 413.
pub struct JsonBody<T>(pub T);

impl<S, T> FromRequest<S> for JsonBody<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = match Bytes::from_request(req, state).await {
            Ok(bytes) => bytes,
            Err(rejection) => {
                let response = rejection.into_response();
                if response.status() == StatusCode::PAYLOAD_TOO_LARGE {
                    return Err(ApiError::payload_too_large());
                }
                return Err(ApiError::bad(
                    "invalid_body",
                    "Request body could not be read.",
                ));
            }
        };
        let value = serde_json::from_slice::<T>(&bytes)
            .map_err(|err| ApiError::bad("invalid_json", format!("Invalid JSON body: {err}")))?;
        Ok(JsonBody(value))
    }
}
