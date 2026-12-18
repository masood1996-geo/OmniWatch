//! Sweep engine: runs every adapter with a hard timeout, normalizes events,
//! applies optional LLM correlation and notifies the observer (history/SSE/alerts).

use crate::config::Config;
use crate::live::SharedClients;
use crate::model::{
    iso, normalize_event, retain_fresh, FetchClass, OmniEvent, SourceHealthState, SourceStatus,
    SweepResult,
};
use crate::sources::health::HealthTracker;
use crate::sources::{Adapter, AdapterCtx};
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use super::llm::evaluate_intelligence;

#[derive(Debug, Clone)]
pub struct SweepOutcome {
    pub result: SweepResult,
    pub new_events: Vec<OmniEvent>,
}

pub type ObserverFn = Arc<dyn Fn(SweepOutcome) -> BoxFuture<'static, ()> + Send + Sync>;
pub type ClockFn = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

#[derive(Clone)]
struct CacheEntry {
    last_run_at_ms: i64,
    events: Vec<OmniEvent>,
}

struct EngineState {
    last_sweep: Option<SweepResult>,
    previous_events: Vec<OmniEvent>,
}

pub struct SweepEngine {
    cfg: Arc<Config>,
    clients: Arc<SharedClients>,
    adapters: Vec<Adapter>,
    health: Mutex<HealthTracker>,
    cache: Mutex<HashMap<String, CacheEntry>>,
    state: Mutex<EngineState>,
    run_lock: tokio::sync::Mutex<()>,
    adapter_timeout_ms: u64,
    now_fn: ClockFn,
    observer: RwLock<Option<ObserverFn>>,
}

impl SweepEngine {
    pub fn new(cfg: Arc<Config>, clients: Arc<SharedClients>, adapters: Vec<Adapter>) -> Arc<Self> {
        Self::with_now(cfg, clients, adapters, Arc::new(Utc::now))
    }

    pub fn with_now(
        cfg: Arc<Config>,
        clients: Arc<SharedClients>,
        adapters: Vec<Adapter>,
        now_fn: ClockFn,
    ) -> Arc<Self> {
        let health =
            HealthTracker::new(&adapters.iter().map(|a| a.meta.clone()).collect::<Vec<_>>());
        Arc::new(Self {
            adapter_timeout_ms: cfg.adapter_timeout_ms,
            cfg,
            clients,
            adapters,
            health: Mutex::new(health),
            cache: Mutex::new(HashMap::new()),
            state: Mutex::new(EngineState {
                last_sweep: None,
                previous_events: Vec::new(),
            }),
            run_lock: tokio::sync::Mutex::new(()),
            now_fn,
            observer: RwLock::new(None),
        })
    }

    pub fn set_observer(&self, observer: ObserverFn) {
        *self.observer.write().expect("observer lock") = Some(observer);
    }

    pub fn adapters(&self) -> &[Adapter] {
        &self.adapters
    }

    pub fn last_sweep(&self) -> Option<SweepResult> {
        self.state
            .lock()
            .expect("engine state lock")
            .last_sweep
            .clone()
    }

    pub fn previous_events(&self) -> Vec<OmniEvent> {
        self.state
            .lock()
            .expect("engine state lock")
            .previous_events
            .clone()
    }

    pub fn health_all(&self) -> Vec<SourceHealthState> {
        self.health.lock().expect("health lock").all()
    }

    /// Run one sweep. Concurrent callers are serialized (each performs its own sweep
    /// after the in-flight one finishes) instead of silently receiving a stale result.
    pub async fn run(&self) -> SweepResult {
        let _run_guard = self.run_lock.lock().await;
        let started = Instant::now();
        let now_dt = (self.now_fn)();
        let now_ms = now_dt.timestamp_millis();

        let mut events_by_adapter: Vec<Vec<OmniEvent>> =
            (0..self.adapters.len()).map(|_| Vec::new()).collect();
        let mut jobs: Vec<(usize, Adapter, AdapterCtx)> = Vec::new();
        {
            let mut health = self.health.lock().expect("health lock");
            let cache = self.cache.lock().expect("cache lock");
            for (i, adapter) in self.adapters.iter().enumerate() {
                let meta = &adapter.meta;
                if meta.fetch_class == FetchClass::Disabled {
                    health.mark_disabled(
                        &meta.id,
                        meta.disabled_reason.as_deref().unwrap_or("disabled"),
                    );
                    continue;
                }
                if health.is_circuit_open(&meta.id, now_dt) {
                    let until = health
                        .get(&meta.id)
                        .and_then(|s| s.circuit_open_until.clone())
                        .unwrap_or_default();
                    health.mark_skipped(&meta.id, &format!("Circuit open until {until}"));
                    continue;
                }
                if let Some(entry) = cache.get(&meta.id) {
                    if now_ms - entry.last_run_at_ms < meta.refresh_ms as i64 {
                        health.mark_cached(&meta.id, entry.events.len(), meta.refresh_ms, now_dt);
                        events_by_adapter[i] = entry.events.clone();
                        continue;
                    }
                }
                let ctx = AdapterCtx {
                    now: now_dt,
                    http: self.clients.http.clone(),
                    cfg: self.cfg.clone(),
                    clients: self.clients.clone(),
                };
                jobs.push((i, adapter.clone(), ctx));
            }
        }

        let timeout_ms = self.adapter_timeout_ms;
        let mut set = tokio::task::JoinSet::new();
        for (i, adapter, ctx) in jobs {
            set.spawn(async move {
                let adapter_started = Instant::now();
                let outcome = match tokio::time::timeout(
                    Duration::from_millis(timeout_ms),
                    (adapter.fetch)(ctx),
                )
                .await
                {
                    Ok(Ok(events)) => Ok((events, adapter_started.elapsed().as_millis() as u64)),
                    Ok(Err(err)) => Err(err.to_string()),
                    Err(_) => Err(format!(
                        "{} timed out after {timeout_ms}ms",
                        adapter.meta.id
                    )),
                };
                (i, adapter.meta, outcome)
            });
        }

        while let Some(joined) = set.join_next().await {
            match joined {
                Ok((i, meta, Ok((raw_events, latency_ms)))) => {
                    let fetched_at = (self.now_fn)();
                    let mut normalized: Vec<OmniEvent> = raw_events
                        .into_iter()
                        .map(|raw| normalize_event(raw, &meta, fetched_at))
                        .collect();
                    let stale = retain_fresh(&mut normalized, meta.max_age_ms, fetched_at);
                    if stale > 0 {
                        tracing::debug!("[Sweep] {}: dropped {stale} stale rows", meta.id);
                    }
                    let completed_at = (self.now_fn)();
                    self.health.lock().expect("health lock").mark_success(
                        &meta.id,
                        normalized.len(),
                        latency_ms,
                        completed_at,
                    );
                    self.cache.lock().expect("cache lock").insert(
                        meta.id.clone(),
                        CacheEntry {
                            last_run_at_ms: completed_at.timestamp_millis(),
                            events: normalized.clone(),
                        },
                    );
                    events_by_adapter[i] = normalized;
                }
                Ok((_, meta, Err(message))) => {
                    self.health.lock().expect("health lock").mark_failure(
                        &meta.id,
                        &message,
                        (self.now_fn)(),
                    );
                }
                Err(join_error) => {
                    tracing::error!("[Sweep] adapter task failed: {join_error}");
                }
            }
        }

        // Cached rows age between fetches, so freshness is re-checked at assembly time.
        let assembled_at = (self.now_fn)();
        let mut all_events: Vec<OmniEvent> = Vec::new();
        for (i, mut list) in events_by_adapter.into_iter().enumerate() {
            if let Some(adapter) = self.adapters.get(i) {
                retain_fresh(&mut list, adapter.meta.max_age_ms, assembled_at);
            }
            all_events.extend(list);
        }
        let correlated = evaluate_intelligence(&self.clients, &self.cfg, all_events).await;

        let previous_events = self
            .state
            .lock()
            .expect("engine state lock")
            .last_sweep
            .as_ref()
            .map(|s| s.events.clone())
            .unwrap_or_default();
        let previous_ids: HashSet<&str> = previous_events.iter().map(|e| e.id.as_str()).collect();
        let new_events: Vec<OmniEvent> = correlated
            .iter()
            .filter(|e| !previous_ids.contains(e.id.as_str()))
            .cloned()
            .collect();

        let sources = self.health.lock().expect("health lock").stats();
        let live_sources = self
            .adapters
            .iter()
            .filter(|a| a.meta.fetch_class == FetchClass::Live)
            .count();
        let disabled_sources = self
            .adapters
            .iter()
            .filter(|a| a.meta.fetch_class == FetchClass::Disabled)
            .count();
        // A source whose circuit is open is still failing; "skipped" must not read as healthy.
        let error_sources = sources
            .values()
            .filter(|s| {
                s.status == SourceStatus::Error
                    || (s.status == SourceStatus::Skipped && s.consecutive_failures > 0)
            })
            .count();
        let result = SweepResult {
            events: correlated,
            timestamp: iso((self.now_fn)()),
            duration_ms: started.elapsed().as_millis() as u64,
            sources,
            total_sources: self.adapters.len(),
            live_sources,
            disabled_sources,
            error_sources,
        };
        {
            let mut state = self.state.lock().expect("engine state lock");
            state.previous_events = previous_events;
            state.last_sweep = Some(result.clone());
        }
        tracing::info!(
            "[Sweep] {} signals from {}/{} live sources ({} disabled) in {}ms",
            result.events.len(),
            live_sources.saturating_sub(error_sources),
            live_sources,
            disabled_sources,
            result.duration_ms
        );
        let observer = self.observer.read().expect("observer lock").clone();
        if let Some(observer) = observer {
            observer(SweepOutcome {
                result: result.clone(),
                new_events,
            })
            .await;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Severity;
    use crate::sources::static_adapter;
    use serde_json::json;

    fn event(id: &str) -> OmniEvent {
        OmniEvent::new(
            id,
            "fake",
            "Fake test event",
            Severity::Critical,
            "conflict",
        )
        .coords(Some(crate::model::Coordinates {
            longitude: 5.0,
            latitude: 5.0,
        }))
        .source_time(Some("2026-09-27T10:00:00.000Z".to_string()))
    }

    fn test_cfg() -> Arc<Config> {
        let mut cfg = Config::for_tests();
        cfg.adapter_timeout_ms = 2_000;
        Arc::new(cfg)
    }

    #[tokio::test]
    async fn stale_rows_are_dropped_by_max_age() {
        let fresh = OmniEvent::new("fresh", "fake", "Fresh", Severity::Major, "radiation")
            .source_time(Some("2026-09-27T09:00:00.000Z".to_string()));
        let stale = OmniEvent::new("stale", "fake", "Stale", Severity::Critical, "radiation")
            .source_time(Some("2020-09-07T02:44:57.000Z".to_string()));
        let undated = OmniEvent::new(
            "undated",
            "fake",
            "No provider time",
            Severity::Minor,
            "radiation",
        );
        let mut adapter = static_adapter(
            "fake",
            "Fake",
            FetchClass::Live,
            vec![fresh, stale, undated],
        );
        adapter.meta.max_age_ms = Some(2 * crate::sources::DAY_MS);
        let fixed = DateTime::parse_from_rfc3339("2026-09-27T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let engine = SweepEngine::with_now(
            test_cfg(),
            SharedClients::new(),
            vec![adapter],
            Arc::new(move || fixed),
        );
        let result = engine.run().await;
        let ids: Vec<&str> = result.events.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, vec!["fresh", "undated"]);
    }

    #[tokio::test]
    async fn run_attaches_provenance_and_skips_disabled() {
        let disabled = static_adapter(
            "fake-disabled",
            "Disabled adapter",
            FetchClass::Live,
            vec![event("x")],
        );
        let mut disabled = disabled;
        disabled.meta.fetch_class = FetchClass::Disabled;
        disabled.meta.disabled_reason = Some("no key".into());
        let fixed = DateTime::parse_from_rfc3339("2026-09-27T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let engine = SweepEngine::with_now(
            test_cfg(),
            SharedClients::new(),
            vec![
                static_adapter(
                    "fake",
                    "Fake adapter",
                    FetchClass::Live,
                    vec![event("fake-1")],
                ),
                disabled,
            ],
            Arc::new(move || fixed),
        );
        let result = engine.run().await;
        assert_eq!(result.events.len(), 1);
        let provenance = result.events[0].provenance.as_ref().unwrap();
        assert_eq!(provenance.fetch_class, FetchClass::Live);
        assert_eq!(provenance.provider, "Test provider");
        assert_eq!(provenance.license, "CC0");
        assert_eq!(
            provenance.source_timestamp.as_deref(),
            Some("2026-09-27T10:00:00.000Z")
        );
        assert_eq!(
            result.sources["fake-disabled"].status,
            SourceStatus::Disabled
        );
        assert_eq!(result.total_sources, 2);
    }

    #[tokio::test]
    async fn observer_receives_new_events_only_once() {
        let engine = SweepEngine::new(
            test_cfg(),
            SharedClients::new(),
            vec![static_adapter(
                "fake",
                "Fake adapter",
                FetchClass::Live,
                vec![event("fake-1")],
            )],
        );
        let calls = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let calls_clone = calls.clone();
        engine.set_observer(Arc::new(move |outcome| {
            let calls = calls_clone.clone();
            Box::pin(async move {
                calls
                    .lock()
                    .unwrap()
                    .push(outcome.new_events.iter().map(|e| e.id.clone()).collect());
            })
        }));
        engine.run().await;
        engine.run().await;
        // The adapter caches for 60s, so the second sweep is a cache hit but still delivered.
        let calls = calls.lock().unwrap();
        assert_eq!(calls[0], vec!["fake-1"]);
        assert!(calls[1].is_empty());
        let _ = json!({});
    }

    #[tokio::test]
    async fn failing_adapter_marks_health_error() {
        let mut failing = static_adapter("bad", "Bad", FetchClass::Live, vec![]);
        failing.fetch = Arc::new(|_| Box::pin(async { Err(anyhow::anyhow!("boom")) }));
        let engine = SweepEngine::with_now(
            test_cfg(),
            SharedClients::new(),
            vec![failing],
            Arc::new(Utc::now),
        );
        let result = engine.run().await;
        assert_eq!(result.error_sources, 1);
        assert_eq!(result.sources["bad"].status, SourceStatus::Error);
        assert_eq!(result.sources["bad"].reason.as_deref(), Some("boom"));
        assert_eq!(result.events.len(), 0);
    }
}
