//! Stored alert rules and delivery. Unlike the TypeScript version, a failed delivery is
//! retried with exponential backoff instead of being permanently marked as delivered.

use crate::model::{iso, OmniEvent, Severity};
use chrono::{Duration, Utc};
use futures_util::future::join_all;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::store::history::HistoryStore;

use super::channels::{format_alert_text, AlertChannel, AlertPayload, ChannelInfo};

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AlertConditions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_severity: Option<Severity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keywords: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bbox: Option<[f64; 4]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sources: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_types: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlertRule {
    pub id: i64,
    pub name: String,
    pub enabled: bool,
    pub conditions: AlertConditions,
    pub channels: Vec<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlertRuleInput {
    pub name: String,
    #[serde(default)]
    pub enabled: Option<bool>,
    pub conditions: AlertConditions,
    #[serde(default)]
    pub channels: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AlertRulePatch {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub conditions: Option<AlertConditions>,
    #[serde(default)]
    pub channels: Option<Vec<String>>,
}

#[derive(Debug, thiserror::Error)]
pub enum AlertError {
    #[error("{0}")]
    Invalid(String),
    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),
}

#[derive(Debug, Clone, Serialize)]
pub struct TestChannelResult {
    pub channel: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EvaluateStats {
    pub matched: usize,
    pub sent: usize,
    pub errors: usize,
}

pub fn event_matches_conditions(event: &OmniEvent, conditions: &AlertConditions) -> bool {
    if let Some(min) = conditions.min_severity {
        if event.severity.rank() < min.rank() {
            return false;
        }
    }
    if let Some(sources) = &conditions.sources {
        if !sources.is_empty() {
            let source_id = event
                .provenance
                .as_ref()
                .map(|p| p.source_id.as_str())
                .unwrap_or(event.source.as_str());
            if !sources.iter().any(|s| s == &event.source || s == source_id) {
                return false;
            }
        }
    }
    if let Some(event_types) = &conditions.event_types {
        if !event_types.is_empty() && !event_types.iter().any(|t| t == &event.event_type) {
            return false;
        }
    }
    if let Some(keywords) = &conditions.keywords {
        if !keywords.is_empty() {
            let description = event
                .metadata
                .get("description")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let haystack = format!("{} {description}", event.title).to_lowercase();
            if !keywords
                .iter()
                .any(|k| haystack.contains(&k.to_lowercase()))
            {
                return false;
            }
        }
    }
    if let Some(bbox) = &conditions.bbox {
        let Some(coords) = &event.coordinates else {
            return false;
        };
        if coords.longitude < bbox[0]
            || coords.longitude > bbox[2]
            || coords.latitude < bbox[1]
            || coords.latitude > bbox[3]
        {
            return false;
        }
    }
    true
}

fn validate_name(name: &str) -> Result<String, AlertError> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 200 {
        return Err(AlertError::Invalid(
            "name must be 1-200 characters".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

fn validate_conditions(conditions: &AlertConditions) -> Result<(), AlertError> {
    let check_list = |name: &str, list: &Option<Vec<String>>, max_len: usize, max_chars: usize| {
        if let Some(items) = list {
            if items.len() > max_len {
                return Err(AlertError::Invalid(format!(
                    "{name} may contain at most {max_len} entries"
                )));
            }
            for item in items {
                if item.trim().is_empty() || item.chars().count() > max_chars {
                    return Err(AlertError::Invalid(format!(
                        "{name} entries must be non-empty and at most {max_chars} characters"
                    )));
                }
            }
        }
        Ok(())
    };
    check_list("keywords", &conditions.keywords, 50, 100)?;
    check_list("sources", &conditions.sources, 100, 100)?;
    check_list("eventTypes", &conditions.event_types, 50, 100)?;
    if let Some(bbox) = conditions.bbox {
        if bbox.iter().any(|v| !v.is_finite()) {
            return Err(AlertError::Invalid(
                "bbox must contain finite numbers".into(),
            ));
        }
        if !(-180.0..=180.0).contains(&bbox[0])
            || !(-90.0..=90.0).contains(&bbox[1])
            || !(-180.0..=180.0).contains(&bbox[2])
            || !(-90.0..=90.0).contains(&bbox[3])
            || bbox[0] > bbox[2]
            || bbox[1] > bbox[3]
        {
            return Err(AlertError::Invalid(
                "bbox must be [minLon,minLat,maxLon,maxLat] with valid ranges".into(),
            ));
        }
    }
    Ok(())
}

pub struct AlertEngine {
    store: Arc<HistoryStore>,
    channels: Vec<AlertChannel>,
}

impl AlertEngine {
    pub fn new(store: Arc<HistoryStore>, channels: Vec<AlertChannel>) -> anyhow::Result<Arc<Self>> {
        store.with_conn(|conn| {
            conn.execute_batch(
                r#"
                CREATE TABLE IF NOT EXISTS alert_rules (
                  id INTEGER PRIMARY KEY AUTOINCREMENT,
                  name TEXT NOT NULL,
                  enabled INTEGER NOT NULL DEFAULT 1,
                  conditions TEXT NOT NULL,
                  channels TEXT NOT NULL DEFAULT '[]',
                  created_at TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS alert_deliveries (
                  rule_id INTEGER NOT NULL,
                  event_id TEXT NOT NULL,
                  channel_id TEXT NOT NULL,
                  status TEXT NOT NULL,
                  sent_at TEXT NOT NULL,
                  error TEXT,
                  attempts INTEGER NOT NULL DEFAULT 1,
                  next_retry_at TEXT,
                  PRIMARY KEY (rule_id, event_id, channel_id)
                );
                "#,
            )?;
            ensure_column(
                conn,
                "alert_deliveries",
                "attempts",
                "INTEGER NOT NULL DEFAULT 1",
            )?;
            ensure_column(conn, "alert_deliveries", "next_retry_at", "TEXT")?;
            Ok(())
        })?;
        Ok(Arc::new(Self { store, channels }))
    }

    pub fn available_channels(&self) -> Vec<ChannelInfo> {
        self.channels
            .iter()
            .map(|c| ChannelInfo {
                id: c.id.clone(),
                label: c.label.clone(),
            })
            .collect()
    }

    fn validate_channels(&self, channels: &[String]) -> Result<(), AlertError> {
        for id in channels {
            if !self.channels.iter().any(|c| &c.id == id) {
                return Err(AlertError::Invalid(format!(
                    "unknown channel '{id}'; available: {}",
                    self.channels
                        .iter()
                        .map(|c| c.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )));
            }
        }
        Ok(())
    }

    pub fn list_rules(&self) -> rusqlite::Result<Vec<AlertRule>> {
        self.store.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT * FROM alert_rules ORDER BY id DESC")?;
            let rows = stmt.query_map([], row_to_rule)?;
            rows.collect()
        })
    }

    pub fn create_rule(&self, input: &AlertRuleInput) -> Result<AlertRule, AlertError> {
        let name = validate_name(&input.name)?;
        validate_conditions(&input.conditions)?;
        let channels = input.channels.clone().unwrap_or_default();
        self.validate_channels(&channels)?;
        let now = iso(Utc::now());
        let conditions_json = serde_json::to_string(&input.conditions)
            .map_err(|e| AlertError::Invalid(e.to_string()))?;
        let channels_json =
            serde_json::to_string(&channels).map_err(|e| AlertError::Invalid(e.to_string()))?;
        let id = self.store.with_conn(|conn| {
            conn.execute(
                "INSERT INTO alert_rules (name, enabled, conditions, channels, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    name,
                    if input.enabled.unwrap_or(true) { 1 } else { 0 },
                    conditions_json,
                    channels_json,
                    now,
                ],
            )?;
            Ok::<i64, rusqlite::Error>(conn.last_insert_rowid())
        })?;
        self.get_rule(id)?
            .ok_or_else(|| AlertError::Invalid("failed to read back created rule".into()))
    }

    pub fn update_rule(
        &self,
        id: i64,
        patch: &AlertRulePatch,
    ) -> Result<Option<AlertRule>, AlertError> {
        let Some(existing) = self.get_rule(id)? else {
            return Ok(None);
        };
        let name = match &patch.name {
            Some(name) => validate_name(name)?,
            None => existing.name.clone(),
        };
        let conditions = match &patch.conditions {
            Some(conditions) => {
                validate_conditions(conditions)?;
                conditions.clone()
            }
            None => existing.conditions.clone(),
        };
        let channels = match &patch.channels {
            Some(channels) => {
                self.validate_channels(channels)?;
                channels.clone()
            }
            None => existing.channels.clone(),
        };
        let enabled = patch.enabled.unwrap_or(existing.enabled);
        let conditions_json =
            serde_json::to_string(&conditions).map_err(|e| AlertError::Invalid(e.to_string()))?;
        let channels_json =
            serde_json::to_string(&channels).map_err(|e| AlertError::Invalid(e.to_string()))?;
        self.store.with_conn(|conn| {
            conn.execute(
                "UPDATE alert_rules SET name = ?1, enabled = ?2, conditions = ?3, channels = ?4 WHERE id = ?5",
                params![name, if enabled { 1 } else { 0 }, conditions_json, channels_json, id],
            )?;
            Ok(())
        })?;
        Ok(self.get_rule(id)?)
    }

    pub fn delete_rule(&self, id: i64) -> rusqlite::Result<bool> {
        self.store.with_conn(|conn| {
            let changed = conn.execute("DELETE FROM alert_rules WHERE id = ?1", params![id])?;
            Ok(changed > 0)
        })
    }

    fn get_rule(&self, id: i64) -> rusqlite::Result<Option<AlertRule>> {
        self.store.with_conn(|conn| {
            conn.query_row(
                "SELECT * FROM alert_rules WHERE id = ?1",
                params![id],
                row_to_rule,
            )
            .optional()
        })
    }

    pub async fn send_test(&self, event: &OmniEvent) -> Vec<TestChannelResult> {
        let futures = self.channels.iter().map(|channel| {
            let payload = AlertPayload {
                rule_id: 0,
                rule_name: "test".to_string(),
                event: event.clone(),
                text: format!(
                    "[OmniWatch] Test alert via {} (synthetic event, not real intelligence)",
                    channel.label
                ),
            };
            async move {
                match (channel.send)(payload).await {
                    Ok(()) => TestChannelResult {
                        channel: channel.id.clone(),
                        status: "sent".to_string(),
                        error: None,
                    },
                    Err(err) => TestChannelResult {
                        channel: channel.id.clone(),
                        status: "error".to_string(),
                        error: Some(err),
                    },
                }
            }
        });
        join_all(futures).await
    }

    pub async fn evaluate(&self, events: &[OmniEvent]) -> Result<EvaluateStats, AlertError> {
        let rules: Vec<AlertRule> = self
            .list_rules()?
            .into_iter()
            .filter(|r| r.enabled)
            .collect();
        let mut stats = EvaluateStats {
            matched: 0,
            sent: 0,
            errors: 0,
        };
        let now = Utc::now();
        for rule in &rules {
            let targets: Vec<&AlertChannel> = self
                .channels
                .iter()
                .filter(|c| rule.channels.is_empty() || rule.channels.contains(&c.id))
                .collect();
            for event in events {
                if !event_matches_conditions(event, &rule.conditions) {
                    continue;
                }
                stats.matched += 1;
                for channel in &targets {
                    let state = self.delivery_state(rule.id, &event.id, &channel.id)?;
                    let attempts = match &state {
                        Some((status, attempts, next_retry_at)) if status == "sent" => continue,
                        Some((_, attempts, next_retry_at)) => {
                            if let Some(next) = next_retry_at
                                .as_deref()
                                .and_then(crate::sources::helpers::parse_time_str)
                                .and_then(|s| chrono::DateTime::parse_from_rfc3339(&s).ok())
                            {
                                if next.with_timezone(&Utc) > now {
                                    continue;
                                }
                            }
                            *attempts
                        }
                        None => 0,
                    };
                    let text = format_alert_text(&rule.name, event);
                    let payload = AlertPayload {
                        rule_id: rule.id,
                        rule_name: rule.name.clone(),
                        event: event.clone(),
                        text: text.clone(),
                    };
                    match (channel.send)(payload).await {
                        Ok(()) => {
                            self.record_delivery(
                                rule.id,
                                &event.id,
                                &channel.id,
                                "sent",
                                None,
                                attempts + 1,
                                None,
                            )?;
                            stats.sent += 1;
                        }
                        Err(err) => {
                            let new_attempts = attempts + 1;
                            let backoff_ms = 30_000u64
                                .saturating_mul(1u64 << new_attempts.min(7))
                                .min(3_600_000);
                            let next = iso(now + Duration::milliseconds(backoff_ms as i64));
                            self.record_delivery(
                                rule.id,
                                &event.id,
                                &channel.id,
                                "error",
                                Some(&err),
                                new_attempts,
                                Some(&next),
                            )?;
                            stats.errors += 1;
                        }
                    }
                }
            }
        }
        Ok(stats)
    }

    fn delivery_state(
        &self,
        rule_id: i64,
        event_id: &str,
        channel_id: &str,
    ) -> rusqlite::Result<Option<(String, i64, Option<String>)>> {
        self.store.with_conn(|conn| {
            conn.query_row(
                "SELECT status, attempts, next_retry_at FROM alert_deliveries WHERE rule_id = ?1 AND event_id = ?2 AND channel_id = ?3",
                params![rule_id, event_id, channel_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn record_delivery(
        &self,
        rule_id: i64,
        event_id: &str,
        channel_id: &str,
        status: &str,
        error: Option<&str>,
        attempts: i64,
        next_retry_at: Option<&str>,
    ) -> rusqlite::Result<()> {
        let now = iso(Utc::now());
        self.store.with_conn(|conn| {
            conn.execute(
                r#"
                INSERT INTO alert_deliveries (rule_id, event_id, channel_id, status, sent_at, error, attempts, next_retry_at)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                ON CONFLICT(rule_id, event_id, channel_id) DO UPDATE SET
                  status = excluded.status, sent_at = excluded.sent_at, error = excluded.error,
                  attempts = excluded.attempts, next_retry_at = excluded.next_retry_at
                "#,
                params![rule_id, event_id, channel_id, status, now, error, attempts, next_retry_at],
            )?;
            Ok(())
        })
    }
}

fn ensure_column(conn: &Connection, table: &str, column: &str, ddl: &str) -> rusqlite::Result<()> {
    let exists = {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let mut rows = stmt.query([])?;
        let mut found = false;
        while let Some(row) = rows.next()? {
            let name: String = row.get(1)?;
            if name == column {
                found = true;
                break;
            }
        }
        found
    };
    if !exists {
        conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {ddl}"))?;
    }
    Ok(())
}

fn row_to_rule(row: &rusqlite::Row<'_>) -> rusqlite::Result<AlertRule> {
    let conditions_text: String = row.get("conditions")?;
    let channels_text: String = row.get("channels")?;
    let conditions: AlertConditions = serde_json::from_str(&conditions_text).unwrap_or_default();
    let channels: Vec<String> = serde_json::from_str(&channels_text).unwrap_or_default();
    Ok(AlertRule {
        id: row.get("id")?,
        name: row.get("name")?,
        enabled: row.get::<_, i64>("enabled")? != 0,
        conditions,
        channels,
        created_at: row.get("created_at")?,
    })
}

/// Build the synthetic test event for `POST /api/alert-rules/test` (clearly labeled simulated).
pub fn synthetic_test_event() -> OmniEvent {
    let now = iso(Utc::now());
    let mut event = OmniEvent::new(
        format!("test-{}", Utc::now().timestamp_millis()),
        "omniwatch-test",
        "OmniWatch alert test event",
        Severity::Critical,
        "infrastructure",
    )
    .coords(Some(crate::model::Coordinates {
        longitude: 0.0,
        latitude: 51.5,
    }))
    .source_time(Some(now.clone()))
    .meta(serde_json::json!({"note": "Synthetic test event; not real intelligence"}));
    event.provenance = Some(crate::model::EventProvenance {
        fetch_class: crate::model::FetchClass::Simulated,
        fetched_at: now.clone(),
        source_timestamp: Some(now.clone()),
        provider: "OmniWatch test harness".to_string(),
        source_id: "test".to_string(),
        license: "n/a".to_string(),
        attribution: "n/a".to_string(),
        confidence: 0.0,
        verified_as_of: None,
        status_note: Some("Synthetic test event".to_string()),
        timestamp_basis: Some(crate::model::TimestampBasis::Source),
    });
    event
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Coordinates;
    use crate::store::history::HistoryStore;
    use futures_util::future::BoxFuture;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    fn event(id: &str, severity: Severity, title: &str) -> OmniEvent {
        OmniEvent::new(id, "usgs", title, severity, "earthquake")
            .coords(Some(Coordinates {
                longitude: 5.0,
                latitude: 5.0,
            }))
            .source_time(Some("2026-09-27T10:00:00.000Z".into()))
    }

    fn capture_channel(id: &str, fail: bool) -> AlertChannel {
        let sends = Arc::new(AtomicUsize::new(0));
        let sends_clone = sends.clone();
        AlertChannel {
            id: id.to_string(),
            label: id.to_string(),
            send: Arc::new(move |_payload| {
                let _ = sends_clone.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    if fail {
                        Err("simulated delivery failure".to_string())
                    } else {
                        Ok(())
                    }
                }) as BoxFuture<'static, Result<(), String>>
            }),
        }
    }

    #[test]
    fn matching_conditions() {
        let ev = event("a", Severity::Critical, "Major attack reported");
        let conditions = AlertConditions {
            min_severity: Some(Severity::Major),
            keywords: Some(vec!["attack".into()]),
            bbox: Some([0.0, 0.0, 10.0, 10.0]),
            sources: Some(vec!["usgs".into()]),
            event_types: Some(vec!["earthquake".into()]),
        };
        assert!(event_matches_conditions(&ev, &conditions));
        assert!(!event_matches_conditions(
            &ev,
            &AlertConditions {
                min_severity: Some(Severity::Critical),
                event_types: Some(vec!["news".into()]),
                ..Default::default()
            }
        ));
        assert!(!event_matches_conditions(
            &ev,
            &AlertConditions {
                bbox: Some([20.0, 20.0, 30.0, 30.0]),
                ..Default::default()
            }
        ));
    }

    #[tokio::test]
    async fn rules_crud_and_delivery_dedupe() {
        let store = HistoryStore::open(":memory:", 3650).unwrap();
        let sent = Arc::new(AtomicUsize::new(0));
        let sent_clone = sent.clone();
        let channel = AlertChannel {
            id: "capture".into(),
            label: "Capture".into(),
            send: Arc::new(move |_payload| {
                let sent = sent_clone.clone();
                Box::pin(async move {
                    sent.fetch_add(1, Ordering::SeqCst);
                    Ok(()) as Result<(), String>
                })
            }),
        };
        let engine = AlertEngine::new(store.clone(), vec![channel]).unwrap();
        let rule = engine
            .create_rule(&AlertRuleInput {
                name: "Critical watch".into(),
                enabled: Some(true),
                conditions: AlertConditions {
                    min_severity: Some(Severity::Critical),
                    ..Default::default()
                },
                channels: Some(vec!["capture".into()]),
            })
            .unwrap();
        assert_eq!(rule.name, "Critical watch");
        // Invalid channel is rejected.
        assert!(matches!(
            engine.create_rule(&AlertRuleInput {
                name: "Bad".into(),
                enabled: None,
                conditions: AlertConditions::default(),
                channels: Some(vec!["nope".into()]),
            }),
            Err(AlertError::Invalid(_))
        ));
        let ev = event("e1", Severity::Critical, "Boom");
        let first = engine.evaluate(std::slice::from_ref(&ev)).await.unwrap();
        assert_eq!((first.matched, first.sent, first.errors), (1, 1, 0));
        let second = engine.evaluate(std::slice::from_ref(&ev)).await.unwrap();
        assert_eq!((second.matched, second.sent), (1, 0));
        assert_eq!(sent.load(Ordering::SeqCst), 1);
        // Disable + list + delete.
        let updated = engine
            .update_rule(
                rule.id,
                &AlertRulePatch {
                    enabled: Some(false),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        assert!(!updated.enabled);
        assert_eq!(engine.list_rules().unwrap().len(), 1);
        assert!(engine.delete_rule(rule.id).unwrap());
        assert!(!engine.delete_rule(rule.id).unwrap());
    }

    #[tokio::test]
    async fn failed_delivery_retries_after_backoff_window() {
        let store = HistoryStore::open(":memory:", 3650).unwrap();
        let engine = AlertEngine::new(store.clone(), vec![capture_channel("fail", true)]).unwrap();
        let rule = engine
            .create_rule(&AlertRuleInput {
                name: "Watch".into(),
                enabled: Some(true),
                conditions: AlertConditions::default(),
                channels: Some(vec!["fail".into()]),
            })
            .unwrap();
        let ev = event("e1", Severity::Minor, "Boom");
        let first = engine.evaluate(std::slice::from_ref(&ev)).await.unwrap();
        assert_eq!(first.errors, 1);
        // Immediate retry is suppressed by the backoff window.
        let second = engine.evaluate(std::slice::from_ref(&ev)).await.unwrap();
        assert_eq!(second.errors, 0);
        // Move the retry time into the past: the failed delivery is retried.
        store
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE alert_deliveries SET next_retry_at = '2000-01-01T00:00:00.000Z' WHERE rule_id = ?1",
                    params![rule.id],
                )
            })
            .unwrap();
        let third = engine.evaluate(&[ev]).await.unwrap();
        assert_eq!(third.errors, 1);
    }

    #[test]
    fn validation_rejects_bad_input() {
        let store = HistoryStore::open(":memory:", 3650).unwrap();
        let engine = AlertEngine::new(store, vec![capture_channel("c", false)]).unwrap();
        for input in [
            AlertRuleInput {
                name: " ".into(),
                enabled: None,
                conditions: AlertConditions::default(),
                channels: None,
            },
            AlertRuleInput {
                name: "x".into(),
                enabled: None,
                conditions: AlertConditions {
                    bbox: Some([10.0, 0.0, 5.0, 1.0]),
                    ..Default::default()
                },
                channels: None,
            },
            AlertRuleInput {
                name: "x".into(),
                enabled: None,
                conditions: AlertConditions {
                    keywords: Some(vec!["".into()]),
                    ..Default::default()
                },
                channels: None,
            },
        ] {
            assert!(matches!(
                engine.create_rule(&input),
                Err(AlertError::Invalid(_))
            ));
        }
        let _ = Mutex::new(());
    }
}
