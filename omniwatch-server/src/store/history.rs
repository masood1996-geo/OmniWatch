//! SQLite persistence. Schema is kept compatible with the TypeScript server so an
//! existing `omniwatch.db` can be opened by the Rust server without migration.

use crate::model::{iso, FetchClass, OmniEvent, Severity, SweepResult};
use anyhow::{Context, Result};
use base64::Engine;
use chrono::{Duration, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

const MAX_PAGE_LIMIT: usize = 500;
const MAX_SWEEPS_LIMIT: usize = 200;

#[derive(Debug, Clone, Default)]
pub struct EventQuery {
    pub source: Option<String>,
    pub severity: Option<String>,
    pub event_type: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub limit: Option<i64>,
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EventPage {
    pub items: Vec<OmniEvent>,
    pub next_cursor: Option<String>,
    pub total: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SweepRow {
    pub id: i64,
    pub timestamp: String,
    pub duration_ms: i64,
    pub total_sources: i64,
    pub live_sources: i64,
    pub disabled_sources: i64,
    pub error_sources: i64,
    pub event_count: i64,
}

fn encode_cursor(first_seen_at: &str, id: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!("{first_seen_at}|{id}"))
}

fn decode_cursor(cursor: &str) -> Option<(String, String)> {
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cursor)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(cursor))
        .ok()?;
    let text = String::from_utf8(raw).ok()?;
    let (first_seen_at, id) = text.split_once('|')?;
    if first_seen_at.is_empty() || id.is_empty() {
        return None;
    }
    Some((first_seen_at.to_string(), id.to_string()))
}

pub struct HistoryStore {
    conn: Mutex<Connection>,
    retention_days: u32,
}

impl HistoryStore {
    pub fn open(path: &str, retention_days: u32) -> Result<Arc<Self>> {
        if path != ":memory:" {
            if let Some(parent) = Path::new(path).parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent).with_context(|| {
                        format!("creating history directory {}", parent.display())
                    })?;
                }
            }
        }
        let conn = Connection::open(path).with_context(|| format!("opening history db {path}"))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        let store = Arc::new(Self {
            conn: Mutex::new(conn),
            retention_days: retention_days.max(1),
        });
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS sweeps (
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              timestamp TEXT NOT NULL,
              duration_ms INTEGER NOT NULL,
              total_sources INTEGER NOT NULL,
              live_sources INTEGER NOT NULL,
              disabled_sources INTEGER NOT NULL,
              error_sources INTEGER NOT NULL,
              event_count INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS events (
              id TEXT PRIMARY KEY,
              first_seen_at TEXT NOT NULL,
              last_seen_at TEXT NOT NULL,
              source TEXT NOT NULL,
              severity TEXT NOT NULL,
              title TEXT NOT NULL,
              event_type TEXT NOT NULL,
              longitude REAL,
              latitude REAL,
              source_timestamp TEXT,
              fetched_at TEXT NOT NULL,
              provenance TEXT,
              metadata TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_events_first_seen ON events (first_seen_at DESC, id DESC);
            CREATE INDEX IF NOT EXISTS idx_events_source ON events (source);
            CREATE INDEX IF NOT EXISTS idx_events_severity ON events (severity);
            CREATE TABLE IF NOT EXISTS source_health (
              source_id TEXT PRIMARY KEY,
              status TEXT NOT NULL,
              count INTEGER NOT NULL,
              latency_ms INTEGER NOT NULL,
              last_success_at TEXT,
              last_error_at TEXT,
              consecutive_failures INTEGER NOT NULL,
              reason TEXT,
              updated_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS meta (
              key TEXT PRIMARY KEY,
              value TEXT NOT NULL
            );
            "#,
        )?;
        // v3.1: rows carry their data kind (signal/track/reference/series).
        let has_kind: bool = conn
            .prepare("SELECT 1 FROM pragma_table_info('events') WHERE name = 'kind'")?
            .exists([])?;
        if !has_kind {
            conn.execute_batch(
                "ALTER TABLE events ADD COLUMN kind TEXT NOT NULL DEFAULT 'signal';
                 CREATE INDEX IF NOT EXISTS idx_events_kind ON events (kind);",
            )?;
        }
        Ok(())
    }

    /// Run a closure with exclusive access to the connection. Keep closures short and
    /// never await while holding the lock.
    pub fn with_conn<T>(
        &self,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        f(&conn)
    }

    pub fn record_sweep(&self, sweep: &SweepResult) -> Result<()> {
        {
            let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
            let tx = conn.transaction()?;
            let now = sweep.timestamp.as_str();
            tx.execute(
                "INSERT INTO sweeps (timestamp, duration_ms, total_sources, live_sources, disabled_sources, error_sources, event_count)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    sweep.timestamp,
                    sweep.duration_ms as i64,
                    sweep.total_sources as i64,
                    sweep.live_sources as i64,
                    sweep.disabled_sources as i64,
                    sweep.error_sources as i64,
                    sweep.events.len() as i64,
                ],
            )?;
            {
                let mut upsert_event = tx.prepare(
                    r#"
                    INSERT INTO events (id, first_seen_at, last_seen_at, source, severity, title, event_type, longitude, latitude, source_timestamp, fetched_at, provenance, metadata, kind)
                    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                    ON CONFLICT(id) DO UPDATE SET
                      kind = excluded.kind,
                      last_seen_at = excluded.last_seen_at,
                      severity = excluded.severity,
                      title = excluded.title,
                      fetched_at = excluded.fetched_at,
                      provenance = excluded.provenance,
                      metadata = excluded.metadata
                    "#,
                )?;
                for event in &sweep.events {
                    upsert_event.execute(params![
                        event.id,
                        now,
                        now,
                        event.source,
                        event.severity.as_str(),
                        event.title,
                        event.event_type,
                        event.coordinates.map(|c| c.longitude),
                        event.coordinates.map(|c| c.latitude),
                        event.source_timestamp,
                        event.fetched_at.as_deref().unwrap_or(now),
                        event
                            .provenance
                            .as_ref()
                            .map(|p| serde_json::to_string(p).unwrap_or_default()),
                        serde_json::to_string(&event.metadata).unwrap_or_else(|_| "{}".to_string()),
                        event.kind.as_str(),
                    ])?;
                }
            }
            {
                let mut upsert_health = tx.prepare(
                    r#"
                    INSERT INTO source_health (source_id, status, count, latency_ms, last_success_at, last_error_at, consecutive_failures, reason, updated_at)
                    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                    ON CONFLICT(source_id) DO UPDATE SET
                      status = excluded.status, count = excluded.count, latency_ms = excluded.latency_ms,
                      last_success_at = excluded.last_success_at, last_error_at = excluded.last_error_at,
                      consecutive_failures = excluded.consecutive_failures, reason = excluded.reason, updated_at = excluded.updated_at
                    "#,
                )?;
                for (source_id, stats) in &sweep.sources {
                    let status = match stats.status {
                        crate::model::SourceStatus::Ok => "ok",
                        crate::model::SourceStatus::Error => "error",
                        crate::model::SourceStatus::Disabled => "disabled",
                        crate::model::SourceStatus::Skipped => "skipped",
                    };
                    upsert_health.execute(params![
                        source_id,
                        status,
                        stats.count as i64,
                        stats.latency_ms as i64,
                        stats.last_success_at,
                        stats.last_error_at,
                        stats.consecutive_failures as i64,
                        stats.reason,
                        now,
                    ])?;
                }
            }
            tx.commit()?;
        }
        self.purge_old()?;
        Ok(())
    }

    pub fn get_sweeps(&self, limit: i64) -> rusqlite::Result<Vec<SweepRow>> {
        let limit = limit.clamp(1, MAX_SWEEPS_LIMIT as i64);
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = conn.prepare(
            "SELECT id, timestamp, duration_ms, total_sources, live_sources, disabled_sources, error_sources, event_count
             FROM sweeps ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], |row| {
            Ok(SweepRow {
                id: row.get(0)?,
                timestamp: row.get(1)?,
                duration_ms: row.get(2)?,
                total_sources: row.get(3)?,
                live_sources: row.get(4)?,
                disabled_sources: row.get(5)?,
                error_sources: row.get(6)?,
                event_count: row.get(7)?,
            })
        })?;
        rows.collect()
    }

    pub fn get_events(&self, query: &EventQuery) -> rusqlite::Result<EventPage> {
        let limit = query.limit.unwrap_or(100).clamp(1, MAX_PAGE_LIMIT as i64) as usize;
        // (sql clause with placeholder index, value) for the non-cursor filters.
        let mut filters: Vec<(String, String)> = Vec::new();
        for (column, value) in [
            ("source =", &query.source),
            ("severity =", &query.severity),
            ("event_type =", &query.event_type),
            ("first_seen_at >=", &query.since),
            ("first_seen_at <=", &query.until),
        ] {
            if let Some(value) = value {
                if !value.is_empty() {
                    filters.push((column.to_string(), value.clone()));
                }
            }
        }
        let mut filter_clauses: Vec<String> = Vec::new();
        let mut filter_params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        for (index, (column, value)) in filters.iter().enumerate() {
            filter_clauses.push(format!("{column} ?{}", index + 1));
            filter_params.push(Box::new(value.clone()));
        }

        let filter_where = if filter_clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", filter_clauses.join(" AND "))
        };
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let total: i64 = {
            let mut stmt = conn.prepare(&format!("SELECT COUNT(*) FROM events {filter_where}"))?;
            let refs: Vec<&dyn rusqlite::ToSql> =
                filter_params.iter().map(|p| p.as_ref()).collect();
            stmt.query_row(refs.as_slice(), |row| row.get(0))?
        };

        let mut positional: Vec<Box<dyn rusqlite::ToSql>> = filters
            .iter()
            .map(|(_, value)| Box::new(value.clone()) as Box<dyn rusqlite::ToSql>)
            .collect();
        let mut page_filter_clauses = filter_clauses.clone();
        if let Some(cursor) = query.cursor.as_deref() {
            if let Some((first_seen_at, id)) = decode_cursor(cursor) {
                let seen_index = positional.len() + 1;
                let id_index = positional.len() + 2;
                page_filter_clauses.push(format!(
                    "(first_seen_at < ?{seen_index} OR (first_seen_at = ?{seen_index} AND id < ?{id_index}))"
                ));
                positional.push(Box::new(first_seen_at));
                positional.push(Box::new(id));
            }
        }
        let page_where = if page_filter_clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", page_filter_clauses.join(" AND "))
        };
        let limit_index = positional.len() + 1;
        let mut stmt = conn.prepare(&format!(
            "SELECT * FROM events {page_where} ORDER BY first_seen_at DESC, id DESC LIMIT ?{limit_index}"
        ))?;
        positional.push(Box::new((limit + 1) as i64));
        let refs: Vec<&dyn rusqlite::ToSql> = positional.iter().map(|p| p.as_ref()).collect();
        let mut rows = stmt.query(refs.as_slice())?;
        let mut page_rows: Vec<(String, OmniEvent)> = Vec::new();
        while let Some(row) = rows.next()? {
            let first_seen_at: String = row.get("first_seen_at")?;
            let event = row_to_event(row)?;
            page_rows.push((first_seen_at, event));
        }
        let has_more = page_rows.len() > limit;
        if has_more {
            page_rows.truncate(limit);
        }
        let next_cursor = if has_more {
            page_rows
                .last()
                .map(|(first_seen_at, event)| encode_cursor(first_seen_at, &event.id))
        } else {
            None
        };
        let items = page_rows.into_iter().map(|(_, event)| event).collect();
        Ok(EventPage {
            items,
            next_cursor,
            total,
        })
    }

    pub fn get_event_by_id(&self, id: &str) -> rusqlite::Result<Option<OmniEvent>> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = conn.prepare("SELECT * FROM events WHERE id = ?1")?;
        stmt.query_row(params![id], row_to_event).optional()
    }

    pub fn count_events(&self) -> rusqlite::Result<i64> {
        self.with_conn(|conn| conn.query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0)))
    }

    pub fn purge_old(&self) -> Result<usize> {
        let cutoff = iso(Utc::now() - Duration::days(self.retention_days as i64));
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let events = conn.execute(
            "DELETE FROM events WHERE last_seen_at < ?1",
            params![cutoff],
        )?;
        let sweeps = conn.execute("DELETE FROM sweeps WHERE timestamp < ?1", params![cutoff])?;
        Ok(events + sweeps)
    }
}

fn row_to_event(row: &rusqlite::Row<'_>) -> rusqlite::Result<OmniEvent> {
    let longitude: Option<f64> = row.get("longitude")?;
    let latitude: Option<f64> = row.get("latitude")?;
    let source_timestamp: Option<String> = row.get("source_timestamp")?;
    let first_seen_at: String = row.get("first_seen_at")?;
    let metadata_text: Option<String> = row.get("metadata")?;
    let provenance_text: Option<String> = row.get("provenance")?;
    let severity_text: String = row.get("severity")?;
    let metadata: Value = metadata_text
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
    let provenance = provenance_text.and_then(|t| serde_json::from_str(&t).ok());
    Ok(OmniEvent {
        id: row.get("id")?,
        source: row.get("source")?,
        title: row.get("title")?,
        severity: Severity::parse(&severity_text).unwrap_or(Severity::Minor),
        coordinates: match (longitude, latitude) {
            (Some(longitude), Some(latitude)) => Some(crate::model::Coordinates {
                longitude,
                latitude,
            }),
            _ => None,
        },
        timestamp: source_timestamp
            .clone()
            .unwrap_or_else(|| first_seen_at.clone()),
        source_timestamp,
        fetched_at: row.get("fetched_at")?,
        event_type: row.get("event_type")?,
        kind: row
            .get::<_, Option<String>>("kind")
            .ok()
            .flatten()
            .and_then(|k| crate::model::DataKind::parse(&k))
            .unwrap_or_default(),
        metadata,
        provenance,
    })
}

/// Parse "severity" query values strictly (used by handlers to return 400 instead of
/// silently returning an empty list).
pub fn parse_severity_filter(value: &str) -> Option<Severity> {
    Severity::parse(value)
}

pub fn parse_fetch_class_filter(value: &str) -> Option<FetchClass> {
    match value {
        "live" => Some(FetchClass::Live),
        "delayed" => Some(FetchClass::Delayed),
        "static" => Some(FetchClass::Static),
        "simulated" => Some(FetchClass::Simulated),
        "disabled" => Some(FetchClass::Disabled),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Coordinates, SourceStatus, SweepSourceStats};
    use std::collections::HashMap;

    fn sweep_event(id: &str, title: &str) -> OmniEvent {
        OmniEvent::new(id, "usgs", title, Severity::Major, "earthquake")
            .coords(Some(Coordinates {
                longitude: 1.5,
                latitude: 2.5,
            }))
            .source_time(Some("2026-09-27T10:00:00.000Z".into()))
    }

    fn sweep(events: Vec<OmniEvent>) -> SweepResult {
        let mut sources = HashMap::new();
        sources.insert(
            "usgs".to_string(),
            SweepSourceStats {
                status: SourceStatus::Ok,
                count: events.len(),
                fetch_class: FetchClass::Live,
                latency_ms: 12,
                last_success_at: Some("2026-09-27T10:00:00.000Z".into()),
                last_error_at: None,
                consecutive_failures: 0,
                reason: None,
            },
        );
        SweepResult {
            timestamp: "2026-09-27T10:00:00.000Z".into(),
            duration_ms: 5,
            sources,
            total_sources: 1,
            live_sources: 1,
            disabled_sources: 0,
            error_sources: 0,
            events,
        }
    }

    #[test]
    fn record_upsert_and_paginate() {
        let store = HistoryStore::open(":memory:", 3650).unwrap();
        store
            .record_sweep(&sweep(vec![
                sweep_event("a", "One"),
                sweep_event("b", "Two"),
                sweep_event("c", "Three"),
            ]))
            .unwrap();
        store
            .record_sweep(&sweep(vec![sweep_event("a", "One updated")]))
            .unwrap();
        assert_eq!(store.count_events().unwrap(), 3);
        let page1 = store
            .get_events(&EventQuery {
                limit: Some(2),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page1.items.len(), 2);
        assert_eq!(page1.total, 3);
        let cursor = page1.next_cursor.clone().unwrap();
        let page2 = store
            .get_events(&EventQuery {
                limit: Some(2),
                cursor: Some(cursor),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page2.items.len(), 1);
        assert!(page2.next_cursor.is_none());
        let updated = store.get_event_by_id("a").unwrap().unwrap();
        assert_eq!(updated.title, "One updated");
        assert_eq!(store.get_sweeps(10).unwrap().len(), 2);
    }

    #[test]
    fn filters_and_cursor_roundtrip() {
        let store = HistoryStore::open(":memory:", 3650).unwrap();
        store
            .record_sweep(&sweep(vec![
                sweep_event("a", "One"),
                OmniEvent::new("x", "other", "Other", Severity::Minor, "news")
                    .source_time(Some("2026-09-27T10:00:00.000Z".into())),
            ]))
            .unwrap();
        let page = store
            .get_events(&EventQuery {
                source: Some("usgs".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.items[0].id, "a");
        let encoded = encode_cursor("2026-09-27T10:00:00.000Z", "a");
        assert_eq!(
            decode_cursor(&encoded),
            Some(("2026-09-27T10:00:00.000Z".to_string(), "a".to_string()))
        );
        assert!(decode_cursor("not-base64!").is_none());
        let bad = store
            .get_events(&EventQuery {
                cursor: Some("garbage".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            bad.items.len(),
            2,
            "an undecodable cursor is ignored, not applied"
        );
    }
}
