//! Per-source health and circuit breaker. Mirrors the TypeScript behavior, with one
//! fix: cached responses keep an accurate latency/note instead of reporting 0 ms.

use crate::model::{iso, FetchClass, SourceHealthState, SourceStatus, SweepSourceStats};
use chrono::{DateTime, Duration, Utc};
use std::collections::HashMap;

use super::AdapterMeta;

pub const FAILURE_THRESHOLD: u32 = 3;
pub const BASE_BACKOFF_MS: i64 = 30_000;
pub const MAX_BACKOFF_MS: i64 = 30 * 60 * 1000;

#[derive(Debug, Clone)]
pub struct HealthTracker {
    states: HashMap<String, SourceHealthState>,
    order: Vec<String>,
}

impl HealthTracker {
    pub fn new(adapters: &[AdapterMeta]) -> Self {
        let mut states = HashMap::new();
        let mut order = Vec::new();
        for adapter in adapters {
            let disabled = adapter.fetch_class == FetchClass::Disabled;
            states.insert(
                adapter.id.clone(),
                SourceHealthState {
                    id: adapter.id.clone(),
                    label: adapter.label.clone(),
                    tier: adapter.tier,
                    fetch_class: adapter.fetch_class,
                    provider: adapter.provider.clone(),
                    license: adapter.license.clone(),
                    attribution: adapter.attribution.clone(),
                    status: if disabled {
                        SourceStatus::Disabled
                    } else {
                        SourceStatus::Skipped
                    },
                    count: 0,
                    latency_ms: 0,
                    last_success_at: None,
                    last_error_at: None,
                    last_error: None,
                    consecutive_failures: 0,
                    circuit_open_until: None,
                    notes: if disabled {
                        adapter.disabled_reason.clone()
                    } else {
                        adapter.notes.clone()
                    },
                },
            );
            order.push(adapter.id.clone());
        }
        Self { states, order }
    }

    pub fn get(&self, id: &str) -> Option<&SourceHealthState> {
        self.states.get(id)
    }

    pub fn all(&self) -> Vec<SourceHealthState> {
        self.order
            .iter()
            .filter_map(|id| self.states.get(id).cloned())
            .collect()
    }

    pub fn mark_disabled(&mut self, id: &str, reason: &str) {
        if let Some(state) = self.states.get_mut(id) {
            state.status = SourceStatus::Disabled;
            state.notes = Some(reason.to_string());
        }
    }

    pub fn is_circuit_open(&self, id: &str, now: DateTime<Utc>) -> bool {
        self.states
            .get(id)
            .and_then(|s| s.circuit_open_until.as_deref())
            .and_then(crate::sources::helpers::parse_time_str)
            .and_then(|ts| DateTime::parse_from_rfc3339(&ts).ok())
            .map(|until| until.with_timezone(&Utc) > now)
            .unwrap_or(false)
    }

    pub fn mark_skipped(&mut self, id: &str, reason: &str) {
        if let Some(state) = self.states.get_mut(id) {
            state.status = SourceStatus::Skipped;
            state.notes = Some(reason.to_string());
        }
    }

    pub fn mark_success(&mut self, id: &str, count: usize, latency_ms: u64, now: DateTime<Utc>) {
        if let Some(state) = self.states.get_mut(id) {
            state.status = SourceStatus::Ok;
            state.count = count;
            state.latency_ms = latency_ms;
            state.last_success_at = Some(iso(now));
            state.consecutive_failures = 0;
            state.circuit_open_until = None;
            state.notes = None;
        }
    }

    /// Cache hit: successful (no network) but keep latency/notes informative.
    pub fn mark_cached(&mut self, id: &str, count: usize, refresh_ms: u64, now: DateTime<Utc>) {
        if let Some(state) = self.states.get_mut(id) {
            state.status = SourceStatus::Ok;
            state.count = count;
            state.last_success_at = Some(iso(now));
            state.consecutive_failures = 0;
            state.circuit_open_until = None;
            state.notes = Some(format!(
                "Cached (refresh every {} min)",
                (refresh_ms / 60_000).max(1)
            ));
        }
    }

    pub fn mark_failure(&mut self, id: &str, error: &str, now: DateTime<Utc>) {
        if state_exists(&mut self.states, id) {
            let state = self.states.get_mut(id).expect("checked above");
            state.status = SourceStatus::Error;
            state.count = 0;
            state.last_error_at = Some(iso(now));
            state.last_error = Some(error.to_string());
            state.consecutive_failures = state.consecutive_failures.saturating_add(1);
            if state.consecutive_failures >= FAILURE_THRESHOLD {
                let over = state.consecutive_failures - FAILURE_THRESHOLD;
                let backoff =
                    (BASE_BACKOFF_MS.saturating_mul(1i64 << over.min(20))).min(MAX_BACKOFF_MS);
                let until = now + Duration::milliseconds(backoff);
                state.circuit_open_until = Some(iso(until));
            }
        }
    }

    pub fn stats(&self) -> HashMap<String, SweepSourceStats> {
        let mut out = HashMap::new();
        for id in &self.order {
            if let Some(state) = self.states.get(id) {
                out.insert(
                    state.id.clone(),
                    SweepSourceStats {
                        status: state.status,
                        count: state.count,
                        fetch_class: state.fetch_class,
                        latency_ms: state.latency_ms,
                        last_success_at: state.last_success_at.clone(),
                        last_error_at: state.last_error_at.clone(),
                        consecutive_failures: state.consecutive_failures,
                        reason: match state.status {
                            SourceStatus::Error => Some(
                                state
                                    .last_error
                                    .clone()
                                    .unwrap_or_else(|| "error".to_string()),
                            ),
                            _ => state.notes.clone(),
                        },
                    },
                );
            }
        }
        out
    }
}

fn state_exists(states: &mut HashMap<String, SourceHealthState>, id: &str) -> bool {
    states.contains_key(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter(id: &str, class: FetchClass) -> AdapterMeta {
        AdapterMeta::new(id, "Test", 1, class).disabled_reason("no key")
    }

    #[test]
    fn circuit_opens_after_three_failures_and_resets() {
        let mut h = HealthTracker::new(&[adapter("a", FetchClass::Live)]);
        let now = Utc::now();
        h.mark_failure("a", "boom", now);
        h.mark_failure("a", "boom", now);
        assert!(!h.is_circuit_open("a", now));
        h.mark_failure("a", "boom", now);
        assert!(h.is_circuit_open("a", now));
        assert!(!h.is_circuit_open("a", now + Duration::minutes(31)));
        h.mark_success("a", 3, 12, now);
        assert!(!h.is_circuit_open("a", now));
        assert_eq!(h.get("a").unwrap().status, SourceStatus::Ok);
    }

    #[test]
    fn disabled_sources_are_reported_disabled() {
        let h = HealthTracker::new(&[adapter("a", FetchClass::Disabled)]);
        let state = h.get("a").unwrap();
        assert_eq!(state.status, SourceStatus::Disabled);
        assert_eq!(state.notes.as_deref(), Some("no key"));
    }
}
