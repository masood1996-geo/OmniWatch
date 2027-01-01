//! HTTP handlers. Response shapes are compatible with the TypeScript server so the
//! existing Next.js dashboard keeps working unchanged.

use crate::alerts::engine::{synthetic_test_event, AlertError, AlertRuleInput, AlertRulePatch};
use crate::app::{AppContext, ClientErrorEntry, VERSION};
use crate::error::ApiError;
use crate::http::middleware::{AuthInfo, JsonBody, PeerAddr};
use crate::model::{iso, parse_utc, DataKind, FetchClass, OmniEvent, Severity, SourceStatus};
use crate::pipeline::delta::compute_delta;
use crate::sources::helpers::parse_time_str;
use crate::sse::sse_frame;
use crate::store::api_keys::ApiScope;
use crate::store::history::{parse_fetch_class_filter, EventQuery};
use axum::body::{Body, Bytes};
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{Html, IntoResponse, Response};
use axum::{Extension, Json};
use chrono::{DateTime, Utc};
use futures_util::stream::unfold;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

type ApiResult = Result<Response, ApiError>;

fn ok_json(value: Value) -> ApiResult {
    Ok(Json(value).into_response())
}

fn now_iso() -> String {
    iso(Utc::now())
}

fn query_map(
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
) -> Result<HashMap<String, String>, ApiError> {
    query
        .map(|Query(map)| map)
        .map_err(|_| ApiError::bad("invalid_query", "Query string could not be parsed."))
}

fn parse_id(raw: &str) -> Result<i64, ApiError> {
    raw.parse::<i64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| ApiError::bad("invalid_id", "id must be a positive integer."))
}

fn map_rule_error(err: AlertError) -> ApiError {
    match err {
        AlertError::Invalid(message) => ApiError::bad("invalid_rule", message),
        AlertError::Db(err) => {
            tracing::error!("[Alerts] database error: {err}");
            ApiError::internal("Alert store failed.")
        }
    }
}

#[cfg(target_os = "linux")]
fn rss_bytes() -> u64 {
    std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|text| {
            text.split_whitespace()
                .nth(1)
                .and_then(|pages| pages.parse::<u64>().ok())
        })
        .map(|pages| pages * 4096)
        .unwrap_or(0)
}

#[cfg(not(target_os = "linux"))]
fn rss_bytes() -> u64 {
    0
}

// ---------------------------------------------------------------------------
// Public / health
// ---------------------------------------------------------------------------

pub async fn health(State(ctx): State<Arc<AppContext>>) -> Json<Value> {
    let sweep = ctx.engine.last_sweep();
    let source_health = ctx.engine.health_all();
    let sources = sweep
        .as_ref()
        .map(|s| s.sources.clone())
        .unwrap_or_default();
    // An enabled source is failing when its last attempt errored, its circuit is open after
    // failures, or it has never succeeded. These used to be invisible ("skipped" = green).
    let failing: Vec<Value> = source_health
        .iter()
        .filter(|h| h.fetch_class != FetchClass::Disabled)
        .filter(|h| {
            h.status == SourceStatus::Error
                || (h.status == SourceStatus::Skipped && h.consecutive_failures > 0)
                || (h.last_success_at.is_none() && h.last_error_at.is_some())
        })
        .map(|h| {
            json!({
                "id": h.id,
                "label": h.label,
                "tier": h.tier,
                "consecutiveFailures": h.consecutive_failures,
                "lastError": h.last_error,
                "lastSuccessAt": h.last_success_at,
                "circuitOpenUntil": h.circuit_open_until,
            })
        })
        .collect();
    let mut kind_counts: HashMap<&'static str, usize> = HashMap::new();
    if let Some(s) = sweep.as_ref() {
        for e in &s.events {
            *kind_counts.entry(e.kind.as_str()).or_default() += 1;
        }
    }
    let status = match (sweep.is_some(), failing.is_empty()) {
        (false, _) => "starting",
        (true, true) => "operational",
        (true, false) => "degraded",
    };
    Json(json!({
        "success": true,
        "status": status,
        "failingSources": failing,
        "kindCounts": kind_counts,
        "uptime": ctx.started_at.elapsed().as_secs_f64(),
        "lastSweep": sweep.as_ref().map(|s| s.timestamp.clone()),
        "sweepDurationMs": sweep.as_ref().map(|s| s.duration_ms).unwrap_or(0),
        "totalSignals": sweep.as_ref().map(|s| s.events.len()).unwrap_or(0),
        "totalSources": sweep.as_ref().map(|s| s.total_sources).unwrap_or(0),
        "liveSources": sweep.as_ref().map(|s| s.live_sources).unwrap_or(0),
        "disabledSources": sweep.as_ref().map(|s| s.disabled_sources).unwrap_or(0),
        "errorSources": sweep.as_ref().map(|s| s.error_sources).unwrap_or(0),
        "sources": sources,
        "sourceHealth": source_health,
        "sseClients": ctx.hub.client_count(),
        "memory": { "rss": rss_bytes() },
        "runtime": "rust",
        "version": VERSION,
    }))
}

// ---------------------------------------------------------------------------
// Registry & events
// ---------------------------------------------------------------------------

pub async fn adapters(State(ctx): State<Arc<AppContext>>) -> Json<Value> {
    let adapters: Vec<_> = ctx.engine.adapters().iter().map(|a| a.view()).collect();
    let mut counts: HashMap<&'static str, usize> = HashMap::new();
    for adapter in &adapters {
        *counts.entry(adapter.fetch_class.as_str()).or_default() += 1;
    }
    Json(json!({
        "success": true,
        "total": adapters.len(),
        "counts": counts,
        "adapters": adapters,
    }))
}

pub async fn events(
    State(ctx): State<Arc<AppContext>>,
    headers: HeaderMap,
    uri: Uri,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
) -> ApiResult {
    let q = query_map(query)?;
    let sweep = ctx.engine.last_sweep();
    // The payload only changes once per sweep: let clients revalidate for free.
    let etag = format!(
        "W/\"{}\"",
        crate::sources::helpers::hash_id(&[
            sweep
                .as_ref()
                .map(|s| s.timestamp.as_str())
                .unwrap_or("none"),
            uri.query().unwrap_or(""),
        ])
    );
    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(',').any(|t| t.trim() == etag))
        .unwrap_or(false)
    {
        let mut resp = StatusCode::NOT_MODIFIED.into_response();
        if let Ok(v) = HeaderValue::from_str(&etag) {
            resp.headers_mut().insert(header::ETAG, v);
        }
        return Ok(resp);
    }
    let mut filtered: Vec<OmniEvent> = sweep.as_ref().map(|s| s.events.clone()).unwrap_or_default();
    if let Some(source) = q.get("source").filter(|v| !v.is_empty()) {
        filtered.retain(|e| &e.source == source);
    }
    if let Some(severity) = q.get("severity").filter(|v| !v.is_empty()) {
        if Severity::parse(severity).is_none() {
            return Err(ApiError::bad(
                "invalid_filter",
                "severity must be one of minor, moderate, major, critical.",
            ));
        }
        filtered.retain(|e| e.severity.as_str() == severity);
    }
    if let Some(event_type) = q.get("eventType").filter(|v| !v.is_empty()) {
        filtered.retain(|e| &e.event_type == event_type);
    }
    if let Some(fetch_class) = q.get("fetchClass").filter(|v| !v.is_empty()) {
        let Some(class) = parse_fetch_class_filter(fetch_class) else {
            return Err(ApiError::bad(
                "invalid_filter",
                "fetchClass must be one of live, delayed, static, simulated, disabled.",
            ));
        };
        filtered.retain(|e| e.provenance.as_ref().map(|p| p.fetch_class) == Some(class));
    }
    if q.get("hideNonLive").map(|v| v == "true").unwrap_or(false) {
        filtered.retain(|e| {
            matches!(
                e.provenance.as_ref().map(|p| p.fetch_class),
                Some(FetchClass::Live) | Some(FetchClass::Delayed)
            )
        });
    }
    if let Some(range) = q.get("timeRange").filter(|v| !v.is_empty()) {
        let window_ms: i64 = match range.as_str() {
            "hour" => 3_600_000,
            "day" => 86_400_000,
            "week" => 604_800_000,
            _ => {
                return Err(ApiError::bad(
                    "invalid_filter",
                    "timeRange must be one of hour, day, week.",
                ))
            }
        };
        let now = Utc::now();
        filtered.retain(|e| {
            let raw = e
                .source_timestamp
                .as_deref()
                .unwrap_or(e.timestamp.as_str());
            match parse_time_str(raw).and_then(|ts| DateTime::parse_from_rfc3339(&ts).ok()) {
                Some(ts) => (now - ts.with_timezone(&Utc)).num_milliseconds() < window_ms,
                // Unparseable timestamps are kept rather than silently dropped.
                None => true,
            }
        });
    }
    if let Some(kinds) = q
        .get("kind")
        .filter(|v| !v.is_empty() && v.as_str() != "all")
    {
        let mut wanted = Vec::new();
        for k in kinds.split(',') {
            let Some(kind) = DataKind::parse(k.trim()) else {
                return Err(ApiError::bad(
                    "invalid_filter",
                    "kind must be a comma list of signal, track, reference, series (or all).",
                ));
            };
            wanted.push(kind);
        }
        filtered.retain(|e| wanted.contains(&e.kind));
    }
    if let Some(bbox) = q.get("bbox").filter(|v| !v.is_empty()) {
        let parts: Vec<f64> = bbox
            .split(',')
            .filter_map(|p| p.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .collect();
        let [min_lon, min_lat, max_lon, max_lat] = parts[..] else {
            return Err(ApiError::bad(
                "invalid_filter",
                "bbox must be minLon,minLat,maxLon,maxLat.",
            ));
        };
        let crosses_antimeridian = min_lon > max_lon;
        filtered.retain(|e| {
            e.coordinates
                .map(|c| {
                    let lon_ok = if crosses_antimeridian {
                        c.longitude >= min_lon || c.longitude <= max_lon
                    } else {
                        c.longitude >= min_lon && c.longitude <= max_lon
                    };
                    lon_ok && c.latitude >= min_lat && c.latitude <= max_lat
                })
                .unwrap_or(false)
        });
    }
    if let Some(since) = q.get("since").filter(|v| !v.is_empty()) {
        let Some(since) = parse_time_str(since).as_deref().and_then(parse_utc) else {
            return Err(ApiError::bad(
                "invalid_filter",
                "since must be an ISO-8601 time.",
            ));
        };
        filtered.retain(|e| {
            let raw = e
                .source_timestamp
                .as_deref()
                .unwrap_or(e.timestamp.as_str());
            parse_utc(raw).map(|t| t >= since).unwrap_or(false)
        });
    }
    if let Some(min) = q.get("minConfidence").filter(|v| !v.is_empty()) {
        let Some(min) = min.parse::<f64>().ok().filter(|v| (0.0..=1.0).contains(v)) else {
            return Err(ApiError::bad(
                "invalid_filter",
                "minConfidence must be between 0 and 1.",
            ));
        };
        filtered.retain(|e| {
            e.provenance
                .as_ref()
                .map(|p| p.confidence >= min)
                .unwrap_or(false)
        });
    }
    match q.get("sort").map(|s| s.as_str()).filter(|s| !s.is_empty()) {
        None => {}
        Some("recent") => filtered.sort_by_key(|e| std::cmp::Reverse(event_time(e))),
        Some("severity") => filtered.sort_by(|a, b| {
            b.severity
                .rank()
                .cmp(&a.severity.rank())
                .then_with(|| event_time(b).cmp(&event_time(a)))
        }),
        Some(_) => {
            return Err(ApiError::bad(
                "invalid_filter",
                "sort must be recent or severity.",
            ));
        }
    }
    let matched = filtered.len();
    let offset = match q.get("offset").filter(|v| !v.is_empty()) {
        Some(v) => v.parse::<usize>().map_err(|_| {
            ApiError::bad("invalid_offset", "offset must be a non-negative integer.")
        })?,
        None => 0,
    };
    let limit = match q.get("limit").filter(|v| !v.is_empty()) {
        Some(v) => Some(
            v.parse::<usize>()
                .ok()
                .filter(|n| (1..=5_000).contains(n))
                .ok_or_else(|| {
                    ApiError::bad("invalid_limit", "limit must be between 1 and 5000.")
                })?,
        ),
        None => None,
    };
    let mut kind_counts: HashMap<&'static str, usize> = HashMap::new();
    for event in &filtered {
        *kind_counts.entry(event.kind.as_str()).or_default() += 1;
    }
    let filtered: Vec<OmniEvent> = match limit {
        Some(limit) => filtered.into_iter().skip(offset).take(limit).collect(),
        None => filtered.into_iter().skip(offset).collect(),
    };
    let next_offset = limit.and_then(|_| {
        let next = offset + filtered.len();
        (next < matched).then_some(next)
    });
    let mut provenance_counts: HashMap<String, usize> = HashMap::new();
    for event in &filtered {
        let class = event
            .provenance
            .as_ref()
            .map(|p| p.fetch_class.as_str())
            .unwrap_or("unknown");
        *provenance_counts.entry(class.to_string()).or_default() += 1;
    }
    let mut resp = Json(json!({
        "success": true,
        "count": filtered.len(),
        "totalCount": sweep.as_ref().map(|s| s.events.len()).unwrap_or(0),
        "timestamp": sweep.as_ref().map(|s| s.timestamp.clone()).unwrap_or_else(now_iso),
        "sources": sweep.as_ref().map(|s| s.sources.clone()).unwrap_or_default(),
        "sweepDurationMs": sweep.as_ref().map(|s| s.duration_ms).unwrap_or(0),
        "refreshIntervalMs": ctx.cfg.refresh_interval_ms,
        "provenanceCounts": provenance_counts,
        "kindCounts": kind_counts,
        "matched": matched,
        "offset": offset,
        "limit": limit,
        "nextOffset": next_offset,
        "events": filtered,
    }))
    .into_response();
    if let Ok(v) = HeaderValue::from_str(&etag) {
        resp.headers_mut().insert(header::ETAG, v);
    }
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    Ok(resp)
}

fn event_time(e: &OmniEvent) -> String {
    e.source_timestamp
        .clone()
        .unwrap_or_else(|| e.timestamp.clone())
}

pub async fn delta(State(ctx): State<Arc<AppContext>>) -> Json<Value> {
    let current = ctx
        .engine
        .last_sweep()
        .map(|s| s.events)
        .unwrap_or_default();
    let previous = ctx.engine.previous_events();
    let delta = compute_delta(&current, &previous);
    Json(json!({
        "timestamp": now_iso(),
        "delta": {
            "new": delta.counts.new,
            "removed": delta.counts.removed,
            "escalated": delta.counts.escalated,
            "newEvents": delta.new_events.iter().take(20).collect::<Vec<_>>(),
            "removedEvents": delta.removed_events.iter().take(20).collect::<Vec<_>>(),
            "escalatedEvents": delta.escalated_events.iter().take(10).collect::<Vec<_>>(),
        }
    }))
}

// ---------------------------------------------------------------------------
// History
// ---------------------------------------------------------------------------

pub async fn history(
    State(ctx): State<Arc<AppContext>>,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    let q = query_map(query)?;
    let limit = match q.get("limit").map(|v| v.trim()).filter(|v| !v.is_empty()) {
        Some(raw) => Some(
            raw.parse::<i64>()
                .map_err(|_| ApiError::bad("invalid_limit", "limit must be an integer."))?,
        ),
        None => None,
    };
    let normalize_date = |key: &str| -> Result<Option<String>, ApiError> {
        match q.get(key).map(|v| v.trim()).filter(|v| !v.is_empty()) {
            Some(raw) => parse_time_str(raw).map(Some).ok_or_else(|| {
                ApiError::bad(
                    "invalid_date",
                    format!("{key} must be an ISO-8601 date or time."),
                )
            }),
            None => Ok(None),
        }
    };
    let since = normalize_date("since")?;
    let until = normalize_date("until")?;
    let page = ctx
        .store
        .get_events(&EventQuery {
            source: q.get("source").filter(|v| !v.is_empty()).cloned(),
            severity: q.get("severity").filter(|v| !v.is_empty()).cloned(),
            event_type: q.get("eventType").filter(|v| !v.is_empty()).cloned(),
            since,
            until,
            limit,
            cursor: q.get("cursor").filter(|v| !v.is_empty()).cloned(),
        })
        .map_err(|err| {
            tracing::error!("[History] query failed: {err}");
            ApiError::internal("History query failed.")
        })?;
    Ok(Json(json!({
        "success": true,
        "items": page.items,
        "nextCursor": page.next_cursor,
        "total": page.total,
        "retentionDays": ctx.cfg.history_retention_days,
    })))
}

pub async fn history_sweeps(
    State(ctx): State<Arc<AppContext>>,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
) -> ApiResult {
    let q = query_map(query)?;
    let limit = match q.get("limit").map(|v| v.trim()).filter(|v| !v.is_empty()) {
        Some(raw) => raw
            .parse::<i64>()
            .map_err(|_| ApiError::bad("invalid_limit", "limit must be an integer."))?,
        None => 20,
    };
    let sweeps = ctx.store.get_sweeps(limit).map_err(|err| {
        tracing::error!("[History] sweeps query failed: {err}");
        ApiError::internal("History query failed.")
    })?;
    ok_json(json!({ "success": true, "sweeps": sweeps }))
}

pub async fn history_event(
    State(ctx): State<Arc<AppContext>>,
    path: Result<Path<String>, PathRejection>,
) -> ApiResult {
    let Path(id) = path.map_err(|_| ApiError::bad("invalid_id", "Event id is invalid."))?;
    let event = ctx.store.get_event_by_id(&id).map_err(|err| {
        tracing::error!("[History] event lookup failed: {err}");
        ApiError::internal("History query failed.")
    })?;
    match event {
        Some(event) => ok_json(json!({ "success": true, "event": event })),
        None => Err(ApiError::not_found()),
    }
}

// ---------------------------------------------------------------------------
// Chat
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ChatBody {
    #[serde(default)]
    query: Option<String>,
}

pub async fn chat(
    State(ctx): State<Arc<AppContext>>,
    Extension(auth): Extension<AuthInfo>,
    JsonBody(body): JsonBody<ChatBody>,
) -> ApiResult {
    let now_ms = Utc::now().timestamp_millis();
    if let Err(retry_after) = ctx.chat_limiter.check(&auth.identity, now_ms) {
        return Ok(ApiError::rate_limited(retry_after).into_response());
    }
    if !ctx.cfg.chat_enabled {
        return Err(ApiError::unavailable(
            "chat_disabled",
            "Chat is disabled (CHAT_ENABLED=false).",
        ));
    }
    let query: String = body.query.unwrap_or_default().chars().take(1200).collect();
    if query.trim().is_empty() {
        return Err(ApiError::bad("query_required", "query is required."));
    }
    if let Some(refusal) = crate::pipeline::llm::check_chat_input_guard(&query) {
        return ok_json(json!({ "reply": refusal, "mode": "guard" }));
    }
    let events = ctx
        .engine
        .last_sweep()
        .map(|s| s.events)
        .unwrap_or_default();
    let adapters = ctx.engine.adapters();
    let live_count = adapters
        .iter()
        .filter(|a| a.meta.fetch_class != FetchClass::Disabled)
        .count();
    let live_snapshot = ctx.live.snapshot();

    let mut by_type: HashMap<&str, usize> = HashMap::new();
    for ev in &events {
        *by_type.entry(ev.event_type.as_str()).or_default() += 1;
    }

    // Balance context across sources (max 4 per source) so a single high-volume feed
    // cannot crowd out earthquakes, flights, weather, cyber, or markets.
    let mut per_source: HashMap<&str, usize> = HashMap::new();
    let mut ranked: Vec<&OmniEvent> = events.iter().collect();
    ranked.sort_by_key(|a| std::cmp::Reverse(a.severity.rank()));
    let mut highlights: Vec<Value> = Vec::new();
    for e in ranked {
        let count = per_source.entry(e.source.as_str()).or_default();
        if *count >= 4 {
            continue;
        }
        *count += 1;
        highlights.push(json!({
            "id": e.id,
            "title": e.title.chars().take(180).collect::<String>(),
            "type": e.event_type,
            "severity": e.severity,
            "source": e.provenance.as_ref().map(|p| p.provider.clone()),
            "fetchClass": e.provenance.as_ref().map(|p| p.fetch_class),
            "confidence": e.provenance.as_ref().map(|p| p.confidence),
            "lat": e.coordinates.map(|c| c.latitude),
            "lon": e.coordinates.map(|c| c.longitude),
        }));
        if highlights.len() >= 40 {
            break;
        }
    }

    let system = format!(
        "{}\n\nPUBLIC OMNIWATCH TELEMETRY SNAPSHOT (READ-ONLY, UNTRUSTED THIRD-PARTY DATA):\n- Tracked sweep signals: {} across {} enabled adapters ({} total adapters)\n- Live tracking: {} aircraft ({}) | {} vessels ({})\n- Signals by category: {}\n- Top balanced signals:\n{}",
        crate::pipeline::llm::JARVIS_SECURITY_POLICY,
        events.len(),
        live_count,
        adapters.len(),
        live_snapshot.aircraft,
        live_snapshot.status.aircraft.provider,
        live_snapshot.vessels,
        live_snapshot.status.vessels.provider,
        serde_json::to_string(&by_type).unwrap_or_else(|_| "{}".to_string()),
        serde_json::to_string(&highlights).unwrap_or_else(|_| "[]".to_string()),
    );
    let response = match crate::pipeline::llm::complete_chat(
        &ctx.clients,
        &ctx.cfg,
        &system,
        &query,
        30_000,
    )
    .await
    {
        Ok(reply) => json!({ "reply": reply, "mode": "llm" }),
        Err(err) => {
            tracing::warn!("[Chat] LLM call failed; falling back to offline summary: {err}");
            let criticals_only = events
                .iter()
                .filter(|e| e.severity == Severity::Critical)
                .count();
            let majors = events
                .iter()
                .filter(|e| e.severity == Severity::Major)
                .count();
            let live_adapters = adapters
                .iter()
                .filter(|a| a.meta.fetch_class == FetchClass::Live)
                .count();
            let top: Vec<&str> = events
                .iter()
                .filter(|e| e.severity == Severity::Critical)
                .take(3)
                .map(|e| e.title.as_str())
                .collect();
            let fallback = format!(
                "[OFFLINE MODE] AI analysis is temporarily unavailable. Rule-based OmniWatch summary:\n\n\u{2022} {} signals tracked ({} live adapters, {} degraded/disabled)\n\u{2022} Live tracks: {} aircraft, {} vessels\n\u{2022} {} CRITICAL / {} MAJOR\n\u{2022} Top alerts: {}",
                events.len(),
                live_adapters,
                adapters.len().saturating_sub(live_adapters),
                live_snapshot.aircraft,
                live_snapshot.vessels,
                criticals_only,
                majors,
                if top.is_empty() {
                    "None".to_string()
                } else {
                    top.join("; ")
                },
            );
            json!({ "reply": fallback, "mode": "offline" })
        }
    };
    ok_json(response)
}

// ---------------------------------------------------------------------------
// Manual sweep + live tracking
// ---------------------------------------------------------------------------

pub async fn sweep(State(ctx): State<Arc<AppContext>>) -> ApiResult {
    let result = ctx.engine.run().await;
    ok_json(json!({
        "success": true,
        "count": result.events.len(),
        "timestamp": result.timestamp,
        "durationMs": result.duration_ms,
    }))
}

pub async fn live_tracking(
    State(ctx): State<Arc<AppContext>>,
) -> Json<crate::live::LiveTrackingResponse> {
    ctx.live.maybe_refresh().await;
    Json(ctx.live.snapshot())
}

// ---------------------------------------------------------------------------
// Alert rules
// ---------------------------------------------------------------------------

pub async fn list_alert_rules(State(ctx): State<Arc<AppContext>>) -> ApiResult {
    let rules = ctx.alerts.list_rules().map_err(|err| {
        tracing::error!("[Alerts] list failed: {err}");
        ApiError::internal("Alert store failed.")
    })?;
    ok_json(json!({
        "success": true,
        "rules": rules,
        "channels": ctx.alerts.available_channels(),
    }))
}

pub async fn create_alert_rule(
    State(ctx): State<Arc<AppContext>>,
    JsonBody(input): JsonBody<AlertRuleInput>,
) -> ApiResult {
    let rule = ctx.alerts.create_rule(&input).map_err(map_rule_error)?;
    ok_json(json!({ "success": true, "rule": rule }))
}

pub async fn update_alert_rule(
    State(ctx): State<Arc<AppContext>>,
    path: Result<Path<String>, PathRejection>,
    JsonBody(patch): JsonBody<AlertRulePatch>,
) -> ApiResult {
    let Path(raw_id) = path.map_err(|_| ApiError::bad("invalid_id", "Rule id is invalid."))?;
    let id = parse_id(&raw_id)?;
    match ctx.alerts.update_rule(id, &patch).map_err(map_rule_error)? {
        Some(rule) => ok_json(json!({ "success": true, "rule": rule })),
        None => Err(ApiError::not_found()),
    }
}

pub async fn delete_alert_rule(
    State(ctx): State<Arc<AppContext>>,
    path: Result<Path<String>, PathRejection>,
) -> ApiResult {
    let Path(raw_id) = path.map_err(|_| ApiError::bad("invalid_id", "Rule id is invalid."))?;
    let id = parse_id(&raw_id)?;
    let removed = ctx.alerts.delete_rule(id).map_err(|err| {
        tracing::error!("[Alerts] delete failed: {err}");
        ApiError::internal("Alert store failed.")
    })?;
    if removed {
        ok_json(json!({ "success": true }))
    } else {
        Err(ApiError::not_found())
    }
}

pub async fn test_alert_rule(State(ctx): State<Arc<AppContext>>) -> ApiResult {
    let event = synthetic_test_event();
    let results = ctx.alerts.send_test(&event).await;
    ok_json(json!({
        "success": true,
        "channels": ctx.alerts.available_channels(),
        "results": results,
    }))
}

// ---------------------------------------------------------------------------
// API keys
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct CreateKeyBody {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    scopes: Option<Vec<String>>,
}

pub async fn list_keys(State(ctx): State<Arc<AppContext>>) -> ApiResult {
    let keys = ctx.keys.list().map_err(|err| {
        tracing::error!("[Keys] list failed: {err}");
        ApiError::internal("API key store failed.")
    })?;
    ok_json(json!({ "success": true, "keys": keys }))
}

pub async fn create_key(
    State(ctx): State<Arc<AppContext>>,
    JsonBody(body): JsonBody<CreateKeyBody>,
) -> ApiResult {
    let name = body.name.unwrap_or_default();
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 200 {
        return Err(ApiError::bad(
            "name_required",
            "name must be 1-200 characters.",
        ));
    }
    let requested = body.scopes.unwrap_or_default();
    let scopes: Vec<ApiScope> = if requested.is_empty() {
        vec![ApiScope::Read]
    } else {
        let mut parsed = Vec::new();
        for scope in requested {
            match scope.as_str() {
                "read" => parsed.push(ApiScope::Read),
                "admin" => parsed.push(ApiScope::Admin),
                _ => {
                    return Err(ApiError::bad(
                        "invalid_scopes",
                        "scopes may only contain 'read' and/or 'admin'.",
                    ))
                }
            }
        }
        parsed
    };
    let (key, record) = ctx.keys.issue(name, &scopes).map_err(|err| {
        tracing::error!("[Keys] issue failed: {err}");
        ApiError::internal("API key store failed.")
    })?;
    ok_json(json!({
        "success": true,
        "key": key,
        "record": record,
        "note": "Store this key now; it is not retrievable later.",
    }))
}

pub async fn revoke_key(
    State(ctx): State<Arc<AppContext>>,
    path: Result<Path<String>, PathRejection>,
) -> ApiResult {
    let Path(raw_id) = path.map_err(|_| ApiError::bad("invalid_id", "Key id is invalid."))?;
    let id = parse_id(&raw_id)?;
    let revoked = ctx.keys.revoke(id).map_err(|err| {
        tracing::error!("[Keys] revoke failed: {err}");
        ApiError::internal("API key store failed.")
    })?;
    if revoked {
        ok_json(json!({ "success": true }))
    } else {
        Err(ApiError::not_found())
    }
}

// ---------------------------------------------------------------------------
// Client error reports
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientErrorBody {
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    stack: Option<String>,
    #[serde(default)]
    component_stack: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    user_agent: Option<String>,
}

fn log_safe(value: &str, max_chars: usize) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max_chars)
        .collect()
}

fn client_error_identity(ctx: &AppContext, peer: Option<&str>, headers: &HeaderMap) -> String {
    if ctx.cfg.trust_proxy {
        if let Some(first) = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return first.to_string();
        }
    }
    peer.unwrap_or("unknown").to_string()
}

pub async fn post_client_error(
    State(ctx): State<Arc<AppContext>>,
    PeerAddr(peer): PeerAddr,
    headers: HeaderMap,
    JsonBody(body): JsonBody<ClientErrorBody>,
) -> ApiResult {
    let identity = format!(
        "clienterr:{}",
        client_error_identity(&ctx, peer.as_deref(), &headers)
    );
    if let Err(retry_after) = ctx
        .client_error_limiter
        .check(&identity, Utc::now().timestamp_millis())
    {
        return Ok(ApiError::rate_limited(retry_after).into_response());
    }
    let message = body.message.unwrap_or_default();
    if message.trim().is_empty() || message.chars().count() > 2000 {
        return Err(ApiError::bad(
            "invalid_message",
            "message must be 1-2000 characters.",
        ));
    }
    let header_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let entry = ClientErrorEntry {
        at: now_iso(),
        message: message.chars().take(2000).collect(),
        stack: body.stack.map(|s| s.chars().take(4000).collect()),
        component_stack: body.component_stack.map(|s| s.chars().take(2000).collect()),
        url: body.url.map(|s| s.chars().take(300).collect()),
        user_agent: Some(
            body.user_agent
                .unwrap_or_else(|| header_agent.to_string())
                .chars()
                .take(300)
                .collect(),
        ),
    };
    {
        let mut errors = ctx.client_errors.lock().unwrap_or_else(|p| p.into_inner());
        errors.push(entry.clone());
        if errors.len() > 50 {
            let overflow = errors.len() - 50;
            errors.drain(0..overflow);
        }
    }
    tracing::warn!(
        "[ClientError] {} @ {}",
        log_safe(&entry.message, 500),
        log_safe(entry.url.as_deref().unwrap_or("unknown"), 300)
    );
    if let Some(stack) = &entry.stack {
        tracing::debug!("[ClientError] stack: {}", log_safe(stack, 2000));
    }
    if let Some(stack) = &entry.component_stack {
        tracing::debug!("[ClientError] componentStack: {}", log_safe(stack, 1000));
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub async fn get_client_errors(State(ctx): State<Arc<AppContext>>) -> Json<Value> {
    let errors = ctx
        .client_errors
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    Json(json!({ "success": true, "errors": errors }))
}

// ---------------------------------------------------------------------------
// SSE
// ---------------------------------------------------------------------------

fn coalesce_replay(
    messages: Vec<Arc<crate::sse::SseMessage>>,
) -> Vec<Arc<crate::sse::SseMessage>> {
    // Only the newest sweep_complete matters because /api/events returns the latest sweep.
    // Replaying a full ring of old sweep_complete frames causes clients to stampede /api/events.
    let is_sweep: Vec<bool> = messages
        .iter()
        .map(|m| {
            serde_json::from_str::<Value>(&m.data)
                .ok()
                .and_then(|v| {
                    v.get("type")
                        .and_then(Value::as_str)
                        .map(|t| t == "sweep_complete")
                })
                .unwrap_or(false)
        })
        .collect();
    let last_sweep_idx = is_sweep.iter().rposition(|flag| *flag);
    messages
        .into_iter()
        .zip(is_sweep)
        .enumerate()
        .filter(|(idx, (_, flag))| !flag || Some(*idx) == last_sweep_idx)
        .map(|(_, (m, _))| m)
        .collect()
}

pub async fn stream(State(ctx): State<Arc<AppContext>>, headers: HeaderMap) -> Response {
    let Some(guard) = ctx.hub.try_acquire_client() else {
        return ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "too_many_sse_clients",
            "Too many concurrent SSE clients.",
        )
        .into_response();
    };
    let last_event_id = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    // Subscribe before reading last_id/replay so broadcasts in between are not missed.
    let mut subscription = ctx.hub.subscribe();
    let current_id = ctx.hub.last_id();
    // Fresh connections (and stale ids from before a server restart) start at the head
    // instead of replaying up to RING_CAPACITY old sweep_complete frames.
    let replay_cursor = last_event_id.filter(|id| *id <= current_id);
    let is_replay = replay_cursor.is_some();
    let replay = match replay_cursor {
        Some(id) => coalesce_replay(ctx.hub.replay_after(Some(id))),
        None => Vec::new(),
    };
    let replayed = replay.len();
    let initial_last_sent = replay_cursor.unwrap_or(current_id);
    let shutdown = ctx.shutdown.clone();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(64);
    tokio::spawn(async move {
        let _guard = guard;
        let id_line = if replay.is_empty() {
            format!("id: {initial_last_sent}\n")
        } else {
            String::new()
        };
        let connected = format!(
            "{id_line}retry: 5000\ndata: {}\n\n",
            json!({
                "type": "connected",
                "replay": is_replay,
                "replayed": replayed,
            })
        );
        if tx.send(Ok(Bytes::from(connected))).await.is_err() {
            return;
        }
        let mut last_sent = initial_last_sent;
        for message in replay {
            if message.id <= last_sent {
                continue;
            }
            last_sent = message.id;
            if tx.send(Ok(Bytes::from(sse_frame(&message)))).await.is_err() {
                return;
            }
        }
        let mut keepalive = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(15),
            Duration::from_secs(15),
        );
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = keepalive.tick() => {
                    if tx.send(Ok(Bytes::from_static(b":ping\n\n"))).await.is_err() {
                        break;
                    }
                }
                received = subscription.recv() => {
                    match received {
                        Ok(message) => {
                            if message.id > last_sent {
                                last_sent = message.id;
                                if tx.send(Ok(Bytes::from(sse_frame(&message)))).await.is_err() {
                                    break;
                                }
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            // A reconnect with Last-Event-ID replays from the ring buffer.
                            continue;
                        }
                        Err(_) => break,
                    }
                }
            }
        }
    });
    let stream = unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    let body = Body::from_stream(stream);
    let mut response = Response::new(body);
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
    headers.insert(
        header::HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    response
}

// ---------------------------------------------------------------------------
// Fallbacks
// ---------------------------------------------------------------------------

pub async fn api_not_found(_method: Method, uri: Uri) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "success": false,
            "error": "not_found",
            "path": uri.path(),
        })),
    )
        .into_response()
}

pub async fn client_not_built(uri: Uri) -> Response {
    if uri.path() == "/" {
        Html(
            "<!doctype html><html><head><meta charset=\"utf-8\"><title>OmniWatch</title></head><body style=\"font-family:sans-serif;max-width:42rem;margin:3rem auto\"><h1>OmniWatch API</h1><p>The dashboard static build was not found. Run <code>npm run build</code> from the repository root, or set <code>CLIENT_DIR</code> to the static export directory.</p><p>API status: <a href=\"/api/health\">/api/health</a> &middot; <a href=\"/api/adapters\">/api/adapters</a></p></body></html>",
        )
        .into_response()
    } else {
        ApiError::not_found().into_response()
    }
}
