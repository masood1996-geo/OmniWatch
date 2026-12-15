//! Live tracking (OpenSky aircraft + AISStream vessels), AIS websocket client and
//! shared stateful clients (OAuth token caches).

use crate::config::Config;
use crate::model::{iso, FetchClass};
use crate::sources::helpers::{as_f64, value_to_string, USER_AGENT};
use crate::sources::transport::{
    fetch_adsb_commercial_tracks, fetch_opensky_states, has_opensky_credentials, OpenSkyState,
};
use chrono::{DateTime, Utc};
use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

pub const AIRCRAFT_REFRESH_MS: i64 = 15_000;
pub const ADSB_HUB_REFRESH_MS: i64 = 30_000;

pub struct SharedClients {
    pub http: reqwest::Client,
    pub(crate) opensky_token: Mutex<Option<(String, i64)>>,
    pub(crate) reddit_token: Mutex<Option<(String, i64)>>,
    pub(crate) acled_token: Mutex<Option<(String, i64)>>,
    pub ais: AisManager,
    /// Correlation LLM circuit breaker: unix ms until which correlation calls are skipped.
    pub llm_correlation_backoff_until: AtomicI64,
}

impl SharedClients {
    pub fn new() -> Arc<Self> {
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .build()
            .expect("failed to build HTTP client");
        Arc::new(Self {
            http,
            opensky_token: Mutex::new(None),
            reddit_token: Mutex::new(None),
            acled_token: Mutex::new(None),
            ais: AisManager::default(),
            llm_correlation_backoff_until: AtomicI64::new(0),
        })
    }
}

#[derive(Debug, Clone)]
pub struct AisPosition {
    pub mmsi: String,
    pub name: String,
    pub lat: f64,
    pub lon: f64,
    pub sog: f64,
    pub cog: f64,
    pub heading: f64,
    pub nav_status: Option<i64>,
    pub received_at: i64,
    pub time_utc: Option<String>,
}

/// A managed AISStream websocket. Positions are kept in memory only within the configured TTL
/// and a hard cap so a long-running server cannot leak memory.
pub struct AisClient {
    api_key: String,
    bboxes: Value,
    ship_mmsis: Vec<String>,
    positions: Mutex<HashMap<String, AisPosition>>,
    connected: AtomicBool,
    subscribed_at: AtomicI64,
    cancel: CancellationToken,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

const AIS_MAX_POSITIONS: usize = 50_000;
const AIS_PRUNE_AGE_MS: i64 = 2 * 60 * 60 * 1000;

impl AisClient {
    pub fn new(api_key: String, bboxes: Value, ship_mmsis: Vec<String>) -> Self {
        Self {
            api_key,
            bboxes,
            ship_mmsis,
            positions: Mutex::new(HashMap::new()),
            connected: AtomicBool::new(false),
            subscribed_at: AtomicI64::new(0),
            cancel: CancellationToken::new(),
            task: Mutex::new(None),
        }
    }

    pub fn start(self: &Arc<Self>) {
        let this = Arc::clone(self);
        let mut guard = self.task.lock().expect("ais task lock");
        if guard.is_some() {
            return;
        }
        *guard = Some(tokio::spawn(async move { this.run().await }));
    }

    pub fn stop(&self) {
        self.cancel.cancel();
        if let Some(handle) = self.task.lock().expect("ais task lock").take() {
            handle.abort();
        }
        self.connected.store(false, Ordering::SeqCst);
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    pub fn last_subscribed_at(&self) -> i64 {
        self.subscribed_at.load(Ordering::SeqCst)
    }

    pub fn snapshot(&self, now_ms: i64, max_age_ms: i64, limit: usize) -> Vec<AisPosition> {
        let min_time = now_ms - max_age_ms;
        let map = self.positions.lock().expect("ais positions lock");
        let mut out: Vec<AisPosition> = map
            .values()
            .filter(|p| p.received_at >= min_time)
            .cloned()
            .collect();
        out.sort_by_key(|p| std::cmp::Reverse(p.received_at));
        out.truncate(limit);
        out
    }

    fn handle_message(&self, text: &str) {
        let Ok(data) = serde_json::from_str::<Value>(text) else {
            return;
        };
        if data.get("MessageType").and_then(Value::as_str) != Some("PositionReport") {
            return;
        }
        let meta = data.get("MetaData").cloned().unwrap_or(Value::Null);
        let Some(report) = data.get("Message").and_then(|m| m.get("PositionReport")) else {
            return;
        };
        let lat = report
            .get("Latitude")
            .and_then(as_f64)
            .or_else(|| meta.get("latitude").and_then(as_f64));
        let lon = report
            .get("Longitude")
            .and_then(as_f64)
            .or_else(|| meta.get("longitude").and_then(as_f64));
        let (Some(lat), Some(lon)) = (lat, lon) else {
            return;
        };
        if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
            return;
        }
        let mmsi = meta
            .get("MMSI")
            .or_else(|| report.get("UserID"))
            .map(value_to_string)
            .unwrap_or_default();
        if mmsi.is_empty() {
            return;
        }
        let name = meta
            .get("ShipName")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let field_num =
            |v: &Value, key: &str| -> f64 { v.get(key).and_then(as_f64).unwrap_or(0.0) };
        let mut heading = field_num(report, "TrueHeading");
        if !heading.is_finite() || !(0.0..=360.0).contains(&heading) {
            heading = 0.0;
        }
        let now_ms = Utc::now().timestamp_millis();
        let position = AisPosition {
            mmsi: mmsi.clone(),
            name,
            lat,
            lon,
            sog: field_num(report, "Sog"),
            cog: field_num(report, "Cog"),
            heading,
            nav_status: report
                .get("NavigationalStatus")
                .and_then(as_f64)
                .filter(|v| v.is_finite())
                .map(|v| v as i64),
            received_at: now_ms,
            time_utc: meta
                .get("time_utc")
                .and_then(Value::as_str)
                .map(|s| s.to_string()),
        };
        let mut map = self.positions.lock().expect("ais positions lock");
        if map.len() >= AIS_MAX_POSITIONS {
            map.retain(|_, p| now_ms - p.received_at <= AIS_PRUNE_AGE_MS);
        }
        map.insert(mmsi, position);
    }

    async fn run(self: Arc<Self>) {
        let mut delay_ms: u64 = 5_000;
        let url = "wss://stream.aisstream.io/v0/stream";
        while !self.cancel.is_cancelled() {
            match tokio_tungstenite::connect_async(url).await {
                Ok((mut ws, _)) => {
                    delay_ms = 5_000;
                    self.connected.store(true, Ordering::SeqCst);
                    let mut subscribe = json!({
                        "APIKey": self.api_key,
                        "BoundingBoxes": self.bboxes,
                    });
                    if !self.ship_mmsis.is_empty() {
                        subscribe["FiltersShipMMSI"] = json!(self.ship_mmsis);
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    if let Err(err) = ws.send(Message::Text(subscribe.to_string().into())).await {
                        tracing::warn!("[AIS] subscribe failed: {err}");
                    } else {
                        self.subscribed_at
                            .store(Utc::now().timestamp_millis(), Ordering::SeqCst);
                        tracing::info!("[AIS] subscribed to stream");
                    }
                    loop {
                        tokio::select! {
                            _ = self.cancel.cancelled() => {
                                let _ = ws.close(None).await;
                                self.connected.store(false, Ordering::SeqCst);
                                return;
                            }
                            message = ws.next() => match message {
                                Some(Ok(Message::Text(text))) => self.handle_message(&text),
                                Some(Ok(Message::Binary(bytes))) => {
                                    if let Ok(text) = String::from_utf8(bytes.to_vec()) {
                                        self.handle_message(&text);
                                    }
                                }
                                Some(Ok(Message::Close(_))) | None => break,
                                Some(Ok(_)) => {}
                                Some(Err(err)) => {
                                    tracing::warn!("[AIS] socket error: {err}");
                                    break;
                                }
                            }
                        }
                    }
                    self.connected.store(false, Ordering::SeqCst);
                    self.subscribed_at.store(0, Ordering::SeqCst);
                    tracing::warn!("[AIS] disconnected; reconnecting in {delay_ms}ms");
                }
                Err(err) => {
                    tracing::warn!("[AIS] connect failed: {err}");
                }
            }
            if self.cancel.is_cancelled() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            delay_ms = (delay_ms * 2).min(120_000);
        }
        self.connected.store(false, Ordering::SeqCst);
    }
}

pub fn default_ais_bboxes() -> Value {
    json!([
        [[34.0, -6.0], [46.5, 42.0]],
        [[11.0, 31.0], [31.0, 60.0]],
        [[-10.0, 105.0], [25.0, 125.0]],
        [[-60.0, -85.0], [15.0, -30.0]]
    ])
}

pub fn parse_bboxes(text: &str) -> Option<Value> {
    if text.trim().is_empty() {
        return None;
    }
    let parsed: Value = serde_json::from_str(text).ok()?;
    let boxes = parsed.as_array()?;
    if boxes.is_empty() {
        return None;
    }
    let valid = boxes.iter().all(|box_| {
        box_.as_array()
            .map(|pair| {
                pair.len() == 2
                    && pair.iter().all(|point| {
                        point
                            .as_array()
                            .map(|coords| {
                                coords.len() == 2
                                    && coords
                                        .iter()
                                        .all(|v| v.as_f64().map(|n| n.is_finite()).unwrap_or(false))
                            })
                            .unwrap_or(false)
                    })
            })
            .unwrap_or(false)
    });
    if valid {
        Some(parsed)
    } else {
        None
    }
}

#[derive(Default)]
struct AisState {
    general: Option<Arc<AisClient>>,
    carrier: Option<Arc<AisClient>>,
}

#[derive(Default)]
pub struct AisManager {
    inner: Mutex<AisState>,
}

impl AisManager {
    pub fn general(&self) -> Option<Arc<AisClient>> {
        self.inner.lock().expect("ais manager lock").general.clone()
    }

    pub fn carrier(&self) -> Option<Arc<AisClient>> {
        self.inner.lock().expect("ais manager lock").carrier.clone()
    }

    pub fn ensure_general(&self, cfg: &Config) -> Option<Arc<AisClient>> {
        if cfg.aisstream.api_key.is_empty() {
            return None;
        }
        let mut guard = self.inner.lock().expect("ais manager lock");
        if guard.general.is_none() {
            let bboxes = parse_bboxes(&cfg.aisstream.bbox_json).unwrap_or_else(default_ais_bboxes);
            let client = Arc::new(AisClient::new(
                cfg.aisstream.api_key.clone(),
                bboxes,
                Vec::new(),
            ));
            client.start();
            guard.general = Some(client);
        }
        guard.general.clone()
    }

    pub fn ensure_carrier(&self, cfg: &Config) -> Option<Arc<AisClient>> {
        if cfg.aisstream.api_key.is_empty() || cfg.features.carrier_mmsis.is_empty() {
            return None;
        }
        let mut guard = self.inner.lock().expect("ais manager lock");
        if guard.carrier.is_none() {
            let bboxes = json!([[[-90.0, -180.0], [90.0, 180.0]]]);
            let client = Arc::new(AisClient::new(
                cfg.aisstream.api_key.clone(),
                bboxes,
                cfg.features.carrier_mmsis.clone(),
            ));
            client.start();
            guard.carrier = Some(client);
        }
        guard.carrier.clone()
    }

    pub fn stop_all(&self) {
        let mut guard = self.inner.lock().expect("ais manager lock");
        if let Some(client) = guard.general.take() {
            client.stop();
        }
        if let Some(client) = guard.carrier.take() {
            client.stop();
        }
    }
}

// ---------------------------------------------------------------------------
// Live tracking
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveTrack {
    pub id: String,
    #[serde(rename = "type")]
    pub track_type: String,
    pub callsign: String,
    pub lat: f64,
    pub lon: f64,
    pub heading: f64,
    pub speed: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub altitude: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_ground: Option<bool>,
    pub timestamp: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mmsi: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveClassStatus {
    pub fetch_class: FetchClass,
    pub provider: String,
    pub license: String,
    pub count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub last_success_at: Option<String>,
    pub stale: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveTrackingResponse {
    pub success: bool,
    pub count: usize,
    pub aircraft: usize,
    pub vessels: usize,
    pub timestamp: String,
    pub tracks: Vec<LiveTrack>,
    pub status: LiveStatusBody,
}

#[derive(Debug, Clone, Serialize)]
pub struct LiveStatusBody {
    pub aircraft: LiveClassStatus,
    pub vessels: LiveClassStatus,
}

struct LiveInner {
    aircraft_tracks: Vec<LiveTrack>,
    last_attempt_ms: i64,
    last_success_at: Option<String>,
    aircraft_note: Option<String>,
    aircraft_error: bool,
}

pub struct LiveTracking {
    cfg: Arc<Config>,
    clients: Arc<SharedClients>,
    inner: Mutex<LiveInner>,
    inflight: tokio::sync::Mutex<()>,
}

impl LiveTracking {
    pub fn new(cfg: Arc<Config>, clients: Arc<SharedClients>) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            clients,
            inner: Mutex::new(LiveInner {
                aircraft_tracks: Vec::new(),
                last_attempt_ms: 0,
                last_success_at: None,
                aircraft_note: None,
                aircraft_error: false,
            }),
            inflight: tokio::sync::Mutex::new(()),
        })
    }

    fn opensky_can_live(&self) -> bool {
        (has_opensky_credentials(&self.cfg) || self.cfg.opensky.allow_anonymous)
            && !self.cfg.opensky.bbox.is_empty()
    }

    fn aircraft_can_live(&self) -> bool {
        self.opensky_can_live() || self.cfg.features.adsb_live_enabled
    }

    fn aircraft_refresh_interval_ms(&self) -> i64 {
        if self.opensky_can_live() {
            AIRCRAFT_REFRESH_MS
        } else {
            ADSB_HUB_REFRESH_MS
        }
    }

    fn aircraft_live_note(&self) -> String {
        if self.opensky_can_live() {
            String::new()
        } else if self.cfg.features.adsb_live_enabled {
            "Live commercial aircraft via adsb.lol (5 global airspace hubs, 30s refresh)"
                .to_string()
        } else if !has_opensky_credentials(&self.cfg) && !self.cfg.opensky.allow_anonymous {
            "OpenSky OAuth2 credentials not configured (OPENSKY_CLIENT_ID/SECRET); live 15s refresh disabled. Anonymous mode is credit-metered and blocked on many cloud hosts.".to_string()
        } else if self.cfg.opensky.bbox.is_empty() {
            "OPENSKY_BBOX required for live refresh so credit use stays bounded.".to_string()
        } else {
            String::new()
        }
    }

    fn aircraft_tracks_from_states(states: &[OpenSkyState], now_ms: i64) -> Vec<LiveTrack> {
        states
            .iter()
            .filter(|s| !s.on_ground)
            .take(200)
            .map(|s| LiveTrack {
                id: format!("aircraft-{}", s.icao24),
                track_type: "aircraft".to_string(),
                callsign: if s.callsign.is_empty() {
                    s.icao24.clone()
                } else {
                    s.callsign.clone()
                },
                lat: s.latitude,
                lon: s.longitude,
                heading: s.heading.unwrap_or(0.0),
                speed: s.velocity.map(|v| (v * 1.944).round()).unwrap_or(0.0),
                altitude: Some(s.baro_altitude.map(|a| (a * 3.281).round()).unwrap_or(0.0)),
                origin: Some(s.origin_country.clone()),
                on_ground: Some(s.on_ground),
                timestamp: now_ms,
                mmsi: None,
            })
            .collect()
    }

    /// Refresh aircraft tracks if the 15s throttle allows it. Both successes and failures
    /// update the attempt timestamp, preventing a failed upstream from being hammered.
    pub async fn maybe_refresh(&self) {
        if !self.aircraft_can_live() {
            return;
        }
        let refresh_ms = self.aircraft_refresh_interval_ms();
        let now_ms = Utc::now().timestamp_millis();
        {
            let inner = self.inner.lock().expect("live tracking lock");
            if now_ms - inner.last_attempt_ms < refresh_ms {
                return;
            }
        }
        let _guard = self.inflight.lock().await;
        let now_ms = Utc::now().timestamp_millis();
        {
            let mut inner = self.inner.lock().expect("live tracking lock");
            if now_ms - inner.last_attempt_ms < refresh_ms {
                return;
            }
            inner.last_attempt_ms = now_ms;
        }
        let result: anyhow::Result<Vec<LiveTrack>> = if self.opensky_can_live() {
            fetch_opensky_states(
                &self.clients,
                &self.cfg,
                Some(&self.cfg.opensky.bbox),
                self.cfg.opensky.allow_anonymous,
                12_000,
            )
            .await
            .map(|(states, _)| Self::aircraft_tracks_from_states(&states, now_ms))
        } else {
            fetch_adsb_commercial_tracks(&self.clients, 10_000).await
        };
        let mut inner = self.inner.lock().expect("live tracking lock");
        match result {
            Ok(tracks) => {
                inner.aircraft_tracks = tracks;
                inner.last_success_at = Some(iso(Utc::now()));
                inner.aircraft_error = false;
                inner.aircraft_note = if self.opensky_can_live() {
                    None
                } else {
                    Some(
                        "Live commercial flights via adsb.lol (5 global hubs, 30s refresh)"
                            .to_string(),
                    )
                };
            }
            Err(err) => {
                inner.aircraft_error = true;
                inner.aircraft_note = Some(format!("Last refresh failed: {err}"));
            }
        }
    }

    fn provider_note(&self, inner: &LiveInner) -> Option<String> {
        if !self.aircraft_can_live() {
            Some(self.aircraft_live_note())
        } else {
            inner.aircraft_note.clone().or_else(|| {
                let note = self.aircraft_live_note();
                (!note.is_empty()).then_some(note)
            })
        }
    }

    pub fn snapshot(&self) -> LiveTrackingResponse {
        let now_ms = Utc::now().timestamp_millis();
        let inner = self.inner.lock().expect("live tracking lock");
        let aircraft_tracks = inner.aircraft_tracks.clone();
        let can_live = self.aircraft_can_live();
        let use_opensky = self.opensky_can_live() || !self.cfg.features.adsb_live_enabled;
        let aircraft_status = LiveClassStatus {
            fetch_class: if can_live {
                FetchClass::Live
            } else {
                FetchClass::Disabled
            },
            provider: if use_opensky {
                "OpenSky Network".to_string()
            } else {
                "adsb.lol (global hubs)".to_string()
            },
            license: if use_opensky {
                "OpenSky Network terms (non-commercial, attribution)".to_string()
            } else {
                "ODbL 1.0 (adsb.lol)".to_string()
            },
            count: aircraft_tracks.len(),
            note: self.provider_note(&inner),
            last_success_at: inner.last_success_at.clone(),
            stale: can_live && inner.aircraft_error,
        };
        drop(inner);

        let ttl = self.cfg.aisstream.snapshot_ttl_ms as i64;
        let client = self.clients.ais.general();
        let positions = client
            .as_ref()
            .map(|c| c.snapshot(now_ms, ttl, 500))
            .unwrap_or_default();
        let vessel_tracks: Vec<LiveTrack> = positions
            .iter()
            .map(|p| LiveTrack {
                id: format!("vessel-{}", p.mmsi),
                track_type: "vessel".to_string(),
                callsign: if p.name.is_empty() {
                    p.mmsi.clone()
                } else {
                    p.name.clone()
                },
                lat: p.lat,
                lon: p.lon,
                heading: if p.heading != 0.0 { p.heading } else { p.cog },
                speed: p.sog.round(),
                altitude: None,
                origin: None,
                on_ground: None,
                timestamp: p.received_at,
                mmsi: Some(p.mmsi.clone()),
            })
            .collect();

        let vessel_status = if self.cfg.aisstream.api_key.is_empty() {
            LiveClassStatus {
                fetch_class: FetchClass::Disabled,
                provider: "AISStream.io".to_string(),
                license: "AISStream terms (free tier, attribution)".to_string(),
                count: 0,
                note: Some("AISSTREAM_API_KEY not configured; no vessel positions are shown. Free key: https://aisstream.io".to_string()),
                last_success_at: None,
                stale: false,
            }
        } else {
            let connected = client.as_ref().map(|c| c.is_connected()).unwrap_or(false);
            let last_success = if connected {
                client.as_ref().map(|c| {
                    let at = c.last_subscribed_at();
                    iso(
                        DateTime::from_timestamp_millis(if at > 0 { at } else { now_ms })
                            .unwrap_or_else(Utc::now),
                    )
                })
            } else {
                None
            };
            LiveClassStatus {
                fetch_class: FetchClass::Live,
                provider: "AISStream.io".to_string(),
                license: "AISStream terms (free tier, attribution)".to_string(),
                count: positions.len(),
                note: Some(if connected {
                    format!(
                        "Managed WebSocket snapshot; positions expire after {} min",
                        (ttl / 60_000).max(1)
                    )
                } else {
                    "WebSocket not connected; showing last known positions within TTL".to_string()
                }),
                last_success_at: last_success,
                stale: !connected,
            }
        };

        let mut tracks = aircraft_tracks;
        let aircraft = tracks.len();
        let vessels = vessel_tracks.len();
        tracks.extend(vessel_tracks);
        LiveTrackingResponse {
            success: true,
            count: tracks.len(),
            aircraft,
            vessels,
            timestamp: iso(Utc::now()),
            tracks,
            status: LiveStatusBody {
                aircraft: aircraft_status,
                vessels: vessel_status,
            },
        }
    }

    /// Start the AIS connections and the 15s refresh loop.
    pub fn start(self: &Arc<Self>, shutdown: CancellationToken) {
        let _ = self.clients.ais.ensure_general(&self.cfg);
        let _ = self.clients.ais.ensure_carrier(&self.cfg);
        let this = Arc::clone(self);
        tokio::spawn(async move {
            this.maybe_refresh().await;
            let mut interval =
                tokio::time::interval(Duration::from_millis(AIRCRAFT_REFRESH_MS as u64));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = interval.tick() => this.maybe_refresh().await,
                }
            }
        });
    }

    pub fn stop(&self) {
        self.clients.ais.stop_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bbox_parsing_is_strict() {
        assert!(parse_bboxes("").is_none());
        assert!(parse_bboxes("not json").is_none());
        assert!(parse_bboxes("[]").is_none());
        assert!(parse_bboxes("[[[0,0],[1]]]").is_none());
        assert!(parse_bboxes("[[[0,0],[1,1]]]").is_some());
    }

    #[test]
    fn ais_client_prunes_and_filters_by_ttl() {
        let client = AisClient::new("k".into(), default_ais_bboxes(), vec![]);
        let now = Utc::now().timestamp_millis();
        client.positions.lock().unwrap().insert(
            "1".into(),
            AisPosition {
                mmsi: "1".into(),
                name: "A".into(),
                lat: 1.0,
                lon: 2.0,
                sog: 0.0,
                cog: 0.0,
                heading: 0.0,
                nav_status: None,
                received_at: now,
                time_utc: None,
            },
        );
        assert_eq!(client.snapshot(now, 1000, 10).len(), 1);
        assert_eq!(client.snapshot(now + 2000, 1000, 10).len(), 0);
        assert!(!client.is_connected());
    }

    #[test]
    fn ais_message_parser_ignores_bad_frames_and_accepts_position() {
        let client = AisClient::new("k".into(), default_ais_bboxes(), vec![]);
        client.handle_message("not json");
        client.handle_message(r#"{"MessageType":"ShipStaticData"}"#);
        client.handle_message(
            r#"{"MessageType":"PositionReport","MetaData":{"MMSI":123,"ShipName":" TEST "},"Message":{"PositionReport":{"Latitude":10.5,"Longitude":20.5,"Sog":12,"Cog":90,"TrueHeading":511}}}"#,
        );
        let positions = client.snapshot(Utc::now().timestamp_millis(), 60_000, 10);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].mmsi, "123");
        assert_eq!(positions[0].heading, 0.0, "511 means not available");
        assert_eq!(positions[0].name, "TEST");
    }
}
