//! Source adapters: shared types, health tracking and the registry.

pub mod economics;
pub mod health;
pub mod helpers;
pub mod natural;
pub mod registry;
pub mod society;
pub mod strategic;
pub mod transport;

use crate::config::Config;
use crate::live::SharedClients;
use crate::model::{DataKind, FetchClass, OmniEvent};
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use serde::Serialize;
use std::sync::Arc;

pub const MINUTE_MS: u64 = 60_000;
pub const HOUR_MS: u64 = 60 * MINUTE_MS;
pub const DAY_MS: u64 = 24 * HOUR_MS;

#[derive(Clone)]
pub struct AdapterCtx {
    pub now: DateTime<Utc>,
    pub http: reqwest::Client,
    pub cfg: Arc<Config>,
    pub clients: Arc<SharedClients>,
}

#[derive(Debug, Clone)]
pub struct AdapterMeta {
    pub id: String,
    pub label: String,
    pub tier: u8,
    pub fetch_class: FetchClass,
    pub provider: String,
    pub license: String,
    pub attribution: String,
    pub confidence: f64,
    pub refresh_ms: u64,
    pub requires_keys: Vec<String>,
    pub missing_keys: Vec<String>,
    pub disabled_reason: Option<String>,
    pub notes: Option<String>,
    /// What the adapter's rows are (signal / track / reference / series).
    pub kind: DataKind,
    /// Rows whose provider time is older than this are dropped at the sweep boundary.
    pub max_age_ms: Option<u64>,
}

impl AdapterMeta {
    pub fn new(id: &str, label: &str, tier: u8, fetch_class: FetchClass) -> Self {
        Self {
            id: id.to_string(),
            label: label.to_string(),
            tier,
            fetch_class,
            provider: String::new(),
            license: String::new(),
            attribution: String::new(),
            confidence: 0.0,
            refresh_ms: 15 * MINUTE_MS,
            requires_keys: Vec::new(),
            missing_keys: Vec::new(),
            disabled_reason: None,
            notes: None,
            kind: DataKind::Signal,
            max_age_ms: None,
        }
    }

    pub fn provider(mut self, value: &str) -> Self {
        self.provider = value.to_string();
        self
    }

    pub fn license(mut self, value: &str) -> Self {
        self.license = value.to_string();
        self
    }

    pub fn attribution(mut self, value: &str) -> Self {
        self.attribution = value.to_string();
        self
    }

    pub fn confidence(mut self, value: f64) -> Self {
        self.confidence = value;
        self
    }

    pub fn refresh_ms(mut self, value: u64) -> Self {
        self.refresh_ms = value;
        self
    }

    pub fn requires(mut self, keys: &[&str]) -> Self {
        self.requires_keys = keys.iter().map(|k| k.to_string()).collect();
        self
    }

    pub fn notes(mut self, value: &str) -> Self {
        self.notes = Some(value.to_string());
        self
    }

    pub fn disabled_reason(mut self, value: &str) -> Self {
        self.disabled_reason = Some(value.to_string());
        self
    }

    pub fn fetch_class(mut self, value: FetchClass) -> Self {
        self.fetch_class = value;
        self
    }
}

pub type FetchFn =
    Arc<dyn Fn(AdapterCtx) -> BoxFuture<'static, anyhow::Result<Vec<OmniEvent>>> + Send + Sync>;

#[derive(Clone)]
pub struct Adapter {
    pub meta: AdapterMeta,
    pub fetch: FetchFn,
}

impl Adapter {
    pub fn new(meta: AdapterMeta, fetch: FetchFn) -> Self {
        Self { meta, fetch }
    }

    /// Square, serializable view of the adapter for `/api/adapters`.
    pub fn view(&self) -> AdapterView {
        AdapterView {
            id: self.meta.id.clone(),
            label: self.meta.label.clone(),
            tier: self.meta.tier,
            fetch_class: self.meta.fetch_class,
            provider: self.meta.provider.clone(),
            license: self.meta.license.clone(),
            attribution: self.meta.attribution.clone(),
            confidence: self.meta.confidence,
            refresh_ms: self.meta.refresh_ms,
            requires_keys: self.meta.requires_keys.clone(),
            missing_keys: self.meta.missing_keys.clone(),
            disabled_reason: self.meta.disabled_reason.clone(),
            notes: self.meta.notes.clone(),
            kind: self.meta.kind,
            max_age_ms: self.meta.max_age_ms,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdapterView {
    pub id: String,
    pub label: String,
    pub tier: u8,
    pub fetch_class: FetchClass,
    pub provider: String,
    pub license: String,
    pub attribution: String,
    pub confidence: f64,
    pub refresh_ms: u64,
    pub requires_keys: Vec<String>,
    pub missing_keys: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    pub kind: DataKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_age_ms: Option<u64>,
}

pub async fn disabled_source(_ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    anyhow::bail!("source is disabled")
}

/// Test helper: a minimal live adapter that always returns the supplied events.
pub fn static_adapter(
    id: &str,
    label: &str,
    fetch_class: FetchClass,
    events: Vec<OmniEvent>,
) -> Adapter {
    let meta = AdapterMeta::new(id, label, 1, fetch_class)
        .provider("Test provider")
        .license("CC0")
        .attribution("Tests")
        .confidence(0.9)
        .refresh_ms(60_000);
    Adapter::new(
        meta,
        Arc::new(move |_ctx| {
            let events = events.clone();
            Box::pin(async move { Ok(events) })
        }),
    )
}
