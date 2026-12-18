//! Core domain types shared by the sweep pipeline, HTTP API and SQLite store.

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;

use crate::sources::AdapterMeta;

pub const GEO_TYPES: &[&str] = &[
    "earthquake",
    "fire",
    "firmsfire",
    "weather",
    "volcano",
    "radiation",
    "maritime",
    "military",
    "conflict",
    "flight",
    "satellite",
    "airquality",
];

pub fn iso(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FetchClass {
    Live,
    Delayed,
    Static,
    Simulated,
    Disabled,
}

impl FetchClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            FetchClass::Live => "live",
            FetchClass::Delayed => "delayed",
            FetchClass::Static => "static",
            FetchClass::Simulated => "simulated",
            FetchClass::Disabled => "disabled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Minor,
    Moderate,
    Major,
    Critical,
}

impl Severity {
    pub const ALL: [Severity; 4] = [
        Severity::Minor,
        Severity::Moderate,
        Severity::Major,
        Severity::Critical,
    ];

    pub fn rank(self) -> u8 {
        match self {
            Severity::Minor => 0,
            Severity::Moderate => 1,
            Severity::Major => 2,
            Severity::Critical => 3,
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "minor" => Some(Severity::Minor),
            "moderate" => Some(Severity::Moderate),
            "major" => Some(Severity::Major),
            "critical" => Some(Severity::Critical),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Severity::Minor => "minor",
            Severity::Moderate => "moderate",
            Severity::Major => "major",
            Severity::Critical => "critical",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Coordinates {
    pub longitude: f64,
    pub latitude: f64,
}

/// What an adapter's rows *are*. Only `Signal` rows are discrete, time-bound events that
/// belong in feeds, counts, alerts and severity summaries. `Track` rows are moving positions
/// (aircraft, vessels, satellites, trains), `Reference` rows are static context layers
/// (bases, datacenters, receivers, cameras) and `Series` rows are periodic values
/// (prices, yields, indices) that only mean something against their own history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DataKind {
    #[default]
    Signal,
    Track,
    Reference,
    Series,
}

impl DataKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            DataKind::Signal => "signal",
            DataKind::Track => "track",
            DataKind::Reference => "reference",
            DataKind::Series => "series",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "signal" => Some(DataKind::Signal),
            "track" => Some(DataKind::Track),
            "reference" => Some(DataKind::Reference),
            "series" => Some(DataKind::Series),
            _ => None,
        }
    }
}

/// Whether an event's `timestamp` is the provider's event time or our fetch time.
/// Added in the Rust rewrite so consumers can tell event time from fetch time without guessing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TimestampBasis {
    Source,
    Fetch,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventProvenance {
    pub fetch_class: FetchClass,
    pub fetched_at: String,
    pub source_timestamp: Option<String>,
    pub provider: String,
    pub source_id: String,
    pub license: String,
    pub attribution: String,
    pub confidence: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verified_as_of: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp_basis: Option<TimestampBasis>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OmniEvent {
    pub id: String,
    pub source: String,
    pub title: String,
    pub severity: Severity,
    #[serde(default)]
    pub coordinates: Option<Coordinates>,
    pub timestamp: String,
    #[serde(default)]
    pub source_timestamp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched_at: Option<String>,
    pub event_type: String,
    #[serde(default)]
    pub kind: DataKind,
    #[serde(default = "empty_metadata")]
    pub metadata: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<EventProvenance>,
}

fn empty_metadata() -> Value {
    json!({})
}

impl OmniEvent {
    /// Build an event with its metadata as a JSON object. The timestamp is filled by
    /// `source_time`, `source_time_or_now` or `fetch_time`.
    pub fn new(
        id: impl Into<String>,
        source: impl Into<String>,
        title: impl Into<String>,
        severity: Severity,
        event_type: &str,
    ) -> Self {
        Self {
            id: id.into(),
            source: source.into(),
            title: title.into(),
            severity,
            coordinates: None,
            timestamp: String::new(),
            source_timestamp: None,
            fetched_at: None,
            event_type: event_type.to_string(),
            kind: DataKind::Signal,
            metadata: empty_metadata(),
            provenance: None,
        }
    }

    pub fn coords(mut self, coordinates: Option<Coordinates>) -> Self {
        self.coordinates = coordinates;
        self
    }

    pub fn with_coords(mut self, longitude: f64, latitude: f64) -> Self {
        self.coordinates = Some(Coordinates {
            longitude,
            latitude,
        });
        self
    }

    /// Provider event time is known (or explicitly absent); timestamp mirrors source timestamp.
    pub fn source_time(mut self, source_timestamp: Option<String>) -> Self {
        self.timestamp = source_timestamp.clone().unwrap_or_default();
        self.source_timestamp = source_timestamp;
        self
    }

    /// Provider event time, falling back to fetch time when the provider omitted it.
    pub fn source_time_or_now(
        mut self,
        source_timestamp: Option<String>,
        now: DateTime<Utc>,
    ) -> Self {
        self.timestamp = source_timestamp.clone().unwrap_or_else(|| iso(now));
        self.source_timestamp = source_timestamp;
        self
    }

    /// The event carries no provider time; timestamp is our fetch time and sourceTimestamp stays null.
    pub fn fetch_time(mut self, now: DateTime<Utc>) -> Self {
        self.timestamp = iso(now);
        self.source_timestamp = None;
        self
    }

    pub fn meta(mut self, metadata: Value) -> Self {
        self.metadata = metadata;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceStatus {
    Ok,
    Error,
    Disabled,
    Skipped,
}

impl SourceStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            SourceStatus::Ok => "ok",
            SourceStatus::Error => "error",
            SourceStatus::Disabled => "disabled",
            SourceStatus::Skipped => "skipped",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceHealthState {
    pub id: String,
    pub label: String,
    pub tier: u8,
    pub fetch_class: FetchClass,
    pub provider: String,
    pub license: String,
    pub attribution: String,
    pub status: SourceStatus,
    pub count: usize,
    pub latency_ms: u64,
    pub last_success_at: Option<String>,
    pub last_error_at: Option<String>,
    pub last_error: Option<String>,
    pub consecutive_failures: u32,
    pub circuit_open_until: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SweepSourceStats {
    pub status: SourceStatus,
    pub count: usize,
    pub fetch_class: FetchClass,
    pub latency_ms: u64,
    pub last_success_at: Option<String>,
    pub last_error_at: Option<String>,
    pub consecutive_failures: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SweepResult {
    pub events: Vec<OmniEvent>,
    pub timestamp: String,
    pub duration_ms: u64,
    pub sources: HashMap<String, SweepSourceStats>,
    pub total_sources: usize,
    pub live_sources: usize,
    pub disabled_sources: usize,
    pub error_sources: usize,
}

/// Parse a provider timestamp (RFC 3339) into UTC.
pub fn parse_utc(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw.trim())
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// True when the event carries a provider time older than `max_age_ms`. Events stamped with
/// fetch time (no provider time) or with unparseable times are never treated as stale here.
pub fn is_stale(event: &OmniEvent, max_age_ms: u64, now: DateTime<Utc>) -> bool {
    let Some(ts) = event.source_timestamp.as_deref().and_then(parse_utc) else {
        return false;
    };
    (now - ts).num_milliseconds() > max_age_ms as i64
}

/// Drop stale events in place; returns how many were removed.
pub fn retain_fresh(
    events: &mut Vec<OmniEvent>,
    max_age_ms: Option<u64>,
    now: DateTime<Utc>,
) -> usize {
    let Some(max_age_ms) = max_age_ms else {
        return 0;
    };
    let before = events.len();
    events.retain(|e| !is_stale(e, max_age_ms, now));
    before - events.len()
}

/// Normalize an adapter event exactly once at the sweep boundary: fill the fetch time,
/// attach provenance and apply the documented confidence penalties.
pub fn normalize_event(
    raw: OmniEvent,
    adapter: &AdapterMeta,
    fetched_at: DateTime<Utc>,
) -> OmniEvent {
    let fetched_iso = iso(fetched_at);
    let source_timestamp = raw.source_timestamp.clone();
    let mut confidence = adapter.confidence;
    if raw.coordinates.is_none() && GEO_TYPES.contains(&raw.event_type.as_str()) {
        confidence -= 0.15;
    }
    if source_timestamp.is_none() {
        confidence -= 0.10;
    }
    let confidence = (confidence.clamp(0.0, 1.0) * 100.0).round() / 100.0;
    let timestamp = if raw.timestamp.trim().is_empty() {
        fetched_iso.clone()
    } else {
        raw.timestamp.clone()
    };
    let basis = if source_timestamp.is_some() {
        TimestampBasis::Source
    } else {
        TimestampBasis::Fetch
    };
    // Reference layers are context, not incidents: they never carry an alarm level.
    let severity = if adapter.kind == DataKind::Reference {
        Severity::Minor
    } else {
        raw.severity
    };
    OmniEvent {
        timestamp,
        severity,
        kind: adapter.kind,
        fetched_at: Some(fetched_iso.clone()),
        source_timestamp: source_timestamp.clone(),
        provenance: Some(EventProvenance {
            fetch_class: adapter.fetch_class,
            fetched_at: fetched_iso,
            source_timestamp,
            provider: adapter.provider.clone(),
            source_id: adapter.id.clone(),
            license: adapter.license.clone(),
            attribution: adapter.attribution.clone(),
            confidence,
            verified_as_of: None,
            status_note: adapter.notes.clone(),
            timestamp_basis: Some(basis),
        }),
        ..raw
    }
}
