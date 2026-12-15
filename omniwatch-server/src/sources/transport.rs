//! Aircraft, vessel, rail and satellite adapters.

use super::helpers::*;
use super::AdapterCtx;
use crate::config::Config;
use crate::live::SharedClients;
use crate::model::{iso, Coordinates, OmniEvent, Severity};
use anyhow::{anyhow, bail};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{json, Value};
use std::time::Duration;

// ---------------------------------------------------------------------------
// adsb.lol
// ---------------------------------------------------------------------------

pub const ADSB_MIL_URL: &str = "https://api.adsb.lol/v2/mil";

pub async fn adsb(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let payload = get_json(
        &ctx,
        ADSB_MIL_URL,
        &[("Accept", "application/json")],
        15_000,
    )
    .await?;
    let mut events = Vec::new();
    for craft in varr(&payload, "ac").iter().take(150) {
        let Some(coordinates) = coord_from_values(vnum(craft, "lat"), vnum(craft, "lon")) else {
            continue;
        };
        let hex = vstr(craft, "hex").unwrap_or("").to_ascii_lowercase();
        if hex.is_empty() {
            continue;
        }
        let callsign = vstr(craft, "flight").unwrap_or("").trim();
        let callsign = if callsign.is_empty() {
            "No Callsign"
        } else {
            callsign
        };
        let kind = vstr(craft, "r")
            .or_else(|| vstr(craft, "t"))
            .unwrap_or("Unknown");
        let seen_pos = vnum(craft, "seen_pos").filter(|v| v.is_finite());
        let source_ts = seen_pos
            .map(|s| ctx.now - chrono::Duration::milliseconds((s * 1000.0) as i64))
            .map(iso);
        events.push(
            OmniEvent::new(
                format!("adsb-{hex}"),
                "adsb.lol",
                format!("Military Aircraft: {kind} ({callsign})"),
                Severity::Moderate,
                "military",
            )
            .coords(Some(coordinates))
            .source_time_or_now(source_ts, ctx.now)
            .meta(json!({
                "altitude": craft.get("alt_baro"),
                "speed": craft.get("gs"),
                "heading": craft.get("track"),
                "hex": hex,
                "type": craft.get("t"),
                "registration": craft.get("r"),
            })),
        );
    }
    Ok(events)
}

// ---------------------------------------------------------------------------
// OpenSky
// ---------------------------------------------------------------------------

const OPENSKY_TOKEN_URL: &str =
    "https://auth.opensky-network.org/auth/realms/opensky-network/protocol/openid-connect/token";
const OPENSKY_API_URL: &str = "https://opensky-network.org/api/states/all";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenSkyState {
    pub icao24: String,
    pub callsign: String,
    pub origin_country: String,
    pub longitude: f64,
    pub latitude: f64,
    pub baro_altitude: Option<f64>,
    pub on_ground: bool,
    pub velocity: Option<f64>,
    pub heading: Option<f64>,
    pub vertical_rate: Option<f64>,
    pub time_position: Option<f64>,
}

pub fn has_opensky_credentials(cfg: &Config) -> bool {
    !cfg.opensky.client_id.is_empty() && !cfg.opensky.client_secret.is_empty()
}

impl SharedClients {
    async fn opensky_token(&self, cfg: &Config, timeout_ms: u64) -> anyhow::Result<String> {
        let now_ms = Utc::now().timestamp_millis();
        {
            let cache = self.opensky_token.lock().expect("opensky token lock");
            if let Some((token, expires_at)) = cache.as_ref() {
                if now_ms < *expires_at - 60_000 {
                    return Ok(token.clone());
                }
            }
        }
        let body = post_form_with(
            &self.http,
            OPENSKY_TOKEN_URL,
            &[
                ("grant_type", "client_credentials"),
                ("client_id", cfg.opensky.client_id.as_str()),
                ("client_secret", cfg.opensky.client_secret.as_str()),
            ],
            &[("Content-Type", "application/x-www-form-urlencoded")],
            timeout_ms,
        )
        .await?;
        let data: Value = serde_json::from_str(&body)
            .map_err(|e| anyhow!("invalid OpenSky token response: {e}"))?;
        let token = vstr(&data, "access_token")
            .ok_or_else(|| anyhow!("OpenSky token response missing access_token"))?
            .to_string();
        let expires_in = vnum(&data, "expires_in").unwrap_or(1800.0);
        let mut cache = self.opensky_token.lock().expect("opensky token lock");
        *cache = Some((token.clone(), now_ms + (expires_in * 1000.0) as i64));
        Ok(token)
    }

    fn clear_opensky_token(&self) {
        *self.opensky_token.lock().expect("opensky token lock") = None;
    }
}

/// Fetch OpenSky state vectors. `bbox` is the preformatted query suffix used by the
/// original implementation (`lamin=..&lomin=..&lamax=..&lomax=..`).
pub async fn fetch_opensky_states(
    clients: &SharedClients,
    cfg: &Config,
    bbox: Option<&str>,
    allow_anonymous: bool,
    timeout_ms: u64,
) -> anyhow::Result<(Vec<OpenSkyState>, bool)> {
    let authenticated = has_opensky_credentials(cfg);
    if !authenticated && !allow_anonymous {
        bail!("OpenSky credentials not configured (OPENSKY_CLIENT_ID/OPENSKY_CLIENT_SECRET)");
    }
    let mut headers: Vec<(&str, &str)> = vec![("Accept", "application/json")];
    let token = if authenticated {
        Some(clients.opensky_token(cfg, timeout_ms).await?)
    } else {
        None
    };
    let bearer;
    if let Some(token) = &token {
        bearer = format!("Bearer {token}");
        headers.push(("Authorization", bearer.as_str()));
    }
    let url = match bbox {
        Some(b) if !b.is_empty() => format!("{OPENSKY_API_URL}?{}", b.trim_start_matches('?')),
        _ => OPENSKY_API_URL.to_string(),
    };
    let data = match get_json_with(&clients.http, &url, &headers, timeout_ms).await {
        Ok(data) => data,
        Err(err) => {
            if err.to_string().contains("HTTP 401") || err.to_string().contains("HTTP 403") {
                clients.clear_opensky_token();
            }
            return Err(err);
        }
    };
    let mut states = Vec::new();
    for row in varr(&data, "states") {
        let Some(cols) = row.as_array() else { continue };
        let (Some(lon), Some(lat)) = (cols.get(5).and_then(as_f64), cols.get(6).and_then(as_f64))
        else {
            continue;
        };
        let Some(coordinates) = valid_coord(lon, lat) else {
            continue;
        };
        let text = |idx: usize| -> String {
            cols.get(idx)
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    _ => String::new(),
                })
                .unwrap_or_default()
        };
        states.push(OpenSkyState {
            icao24: text(0),
            callsign: text(1).trim().to_string(),
            origin_country: text(2),
            longitude: coordinates.longitude,
            latitude: coordinates.latitude,
            baro_altitude: cols.get(7).and_then(as_f64),
            on_ground: cols.get(8).and_then(Value::as_bool).unwrap_or(false),
            velocity: cols.get(9).and_then(as_f64),
            heading: cols.get(10).and_then(as_f64),
            vertical_rate: cols.get(11).and_then(as_f64),
            time_position: cols.get(3).and_then(as_f64),
        });
    }
    Ok((states, authenticated))
}

pub async fn opensky(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    if ctx.cfg.opensky.bbox.is_empty() {
        bail!("OPENSKY_BBOX not set");
    }
    let (states, authenticated) = fetch_opensky_states(
        &ctx.clients,
        &ctx.cfg,
        Some(&ctx.cfg.opensky.bbox),
        ctx.cfg.opensky.allow_anonymous,
        15_000,
    )
    .await?;
    let mut events = Vec::new();
    for state in states.into_iter().filter(|s| !s.on_ground).take(120) {
        let source_ts = state.time_position.and_then(parse_time_num);
        let altitude = state
            .baro_altitude
            .map(|a| format!("{:.0} ft", a * 3.281))
            .unwrap_or_else(|| "N/A".to_string());
        let speed = state
            .velocity
            .map(|v| format!("{:.0} kts", v * 1.944))
            .unwrap_or_else(|| "N/A".to_string());
        let callsign = if state.callsign.is_empty() {
            state.icao24.clone()
        } else {
            state.callsign.clone()
        };
        events.push(
            OmniEvent::new(
                format!("opensky-{}", state.icao24),
                "opensky",
                format!("Flight {callsign} ({})", state.origin_country),
                Severity::Minor,
                "flight",
            )
            .coords(Some(Coordinates {
                longitude: state.longitude,
                latitude: state.latitude,
            }))
            .source_time_or_now(source_ts, ctx.now)
            .meta(json!({
                "callsign": state.callsign,
                "origin": state.origin_country,
                "altitude": altitude,
                "speed": speed,
                "heading": state.heading.map(|h| format!("{h:.0}")),
                "authenticated": authenticated,
            })),
        );
    }
    Ok(events)
}

// ---------------------------------------------------------------------------
// CelesTrak TLE -> SGP4 positions
// ---------------------------------------------------------------------------

pub fn tle_epoch_to_iso(line1: &str) -> Option<String> {
    let raw = line1.get(18..32)?.trim();
    if raw.len() != 7 || !raw.as_bytes().get(2).map(|b| *b == b'.').unwrap_or(false) {
        return None;
    }
    let yy: i32 = raw[0..2].parse().ok()?;
    let day: f64 = raw[2..].parse().ok()?;
    let year = if yy >= 57 { 1900 + yy } else { 2000 + yy };
    let jan1 = chrono::NaiveDate::from_ymd_opt(year, 1, 1)?.and_hms_opt(0, 0, 0)?;
    let base = DateTime::<Utc>::from_naive_utc_and_offset(jan1, Utc);
    Some(iso(base
        + chrono::Duration::milliseconds(
            ((day - 1.0) * 86_400_000.0) as i64,
        )))
}

fn gmst_degrees(at: DateTime<Utc>) -> f64 {
    let jd = at.timestamp() as f64 / 86_400.0 + 2440587.5;
    let d = jd - 2451545.0;
    let t = d / 36525.0;
    (280.46061837 + 360.98564736629 * d + 0.000387933 * t * t - t * t * t / 38_710_000.0)
        .rem_euclid(360.0)
}

/// Normalize a 3-line-per-satellite TLE text into propagated map events.
pub fn normalize_tle(
    text: &str,
    at: DateTime<Utc>,
    now: DateTime<Utc>,
    limit: usize,
) -> Vec<OmniEvent> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let mut events = Vec::new();
    let mut i = 0;
    while i + 2 < lines.len() && events.len() < limit {
        let name = lines[i];
        let line1 = lines[i + 1];
        let line2 = lines[i + 2];
        i += 3;
        if !line1.starts_with("1 ") || !line2.starts_with("2 ") {
            continue;
        }
        let Ok(elements) =
            sgp4::Elements::from_tle(Some(name.to_string()), line1.as_bytes(), line2.as_bytes())
        else {
            continue;
        };
        let Ok(constants) = sgp4::Constants::from_elements(&elements) else {
            continue;
        };
        let Ok(minutes) = elements.datetime_to_minutes_since_epoch(&at.naive_utc()) else {
            continue;
        };
        let Ok(prediction) = constants.propagate(minutes) else {
            continue;
        };
        let [x, y, z] = prediction.position;
        let gmst = gmst_degrees(at).to_radians();
        let x_ecef = x * gmst.cos() + y * gmst.sin();
        let y_ecef = -x * gmst.sin() + y * gmst.cos();
        let z_ecef = z;
        let r = (x_ecef * x_ecef + y_ecef * y_ecef + z_ecef * z_ecef).sqrt();
        let latitude = (z_ecef / r).asin().to_degrees();
        let longitude = y_ecef.atan2(x_ecef).to_degrees();
        let Some(coordinates) = valid_coord(longitude, latitude) else {
            continue;
        };
        let altitude = r - 6378.137;
        let epoch = tle_epoch_to_iso(line1);
        let mut event = OmniEvent::new(
            format!(
                "sat-{}",
                name.split_whitespace().collect::<Vec<_>>().join("-")
            ),
            "celestrak",
            format!("MILSAT: {name}"),
            Severity::Moderate,
            "satellite",
        )
        .coords(Some(coordinates))
        .meta(json!({
            "altitude": format!("{altitude:.2} km"),
            "elementEpoch": epoch,
        }));
        event.timestamp = iso(now);
        event.source_timestamp = epoch;
        events.push(event);
    }
    events
}

pub async fn celestrak(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let text = get_text(
        &ctx,
        "https://celestrak.org/NORAD/elements/gp.php?GROUP=military&FORMAT=tle",
        &[],
        12_000,
    )
    .await?;
    Ok(normalize_tle(&text, ctx.now, ctx.now, 15))
}

// ---------------------------------------------------------------------------
// AISStream (general + carrier MMSI-filtered clients)
// ---------------------------------------------------------------------------

pub async fn maritime(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    if ctx.cfg.aisstream.api_key.is_empty() {
        bail!("AISSTREAM_API_KEY not set");
    }
    let Some(client) = ctx.clients.ais.ensure_general(&ctx.cfg) else {
        bail!("AIS client unavailable");
    };
    let ttl = ctx.cfg.aisstream.snapshot_ttl_ms as i64;
    let now_ms = Utc::now().timestamp_millis();
    let mut positions = client.snapshot(now_ms, ttl, 200);
    if positions.is_empty() {
        tokio::time::sleep(Duration::from_secs(4)).await;
        positions = client.snapshot(Utc::now().timestamp_millis(), ttl, 200);
    }
    let events = positions
        .into_iter()
        .take(50)
        .filter_map(|p| {
            let coordinates = valid_coord(p.lon, p.lat)?;
            let timestamp = p.time_utc.clone().unwrap_or_else(|| {
                iso(DateTime::from_timestamp_millis(p.received_at).unwrap_or(ctx.now))
            });
            Some(
                OmniEvent::new(
                    format!("maritime-{}", p.mmsi),
                    "aisstream",
                    format!(
                        "Vessel {} (MMSI {})",
                        if p.name.is_empty() { &p.mmsi } else { &p.name },
                        p.mmsi
                    ),
                    Severity::Minor,
                    "maritime",
                )
                .coords(Some(coordinates))
                .source_time(Some(timestamp))
                .meta(json!({
                    "sog": p.sog,
                    "cog": p.cog,
                    "trueHeading": p.heading,
                    "navStatus": p.nav_status,
                    "snapshotAgeSeconds": ((Utc::now().timestamp_millis() - p.received_at).max(0) + 500) / 1000,
                }))
            )
        })
        .collect();
    Ok(events)
}

pub async fn carriers(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    if ctx.cfg.aisstream.api_key.is_empty() {
        bail!("Disabled: requires AISSTREAM_API_KEY and CARRIER_MMSIS (verified MMSI list)");
    }
    if ctx.cfg.features.carrier_mmsis.is_empty() {
        bail!("Disabled: no verified MMSI list configured. Set CARRIER_MMSIS to track specific hulls via AIS; positions are shown only when a vessel is broadcasting.");
    }
    let Some(client) = ctx.clients.ais.ensure_carrier(&ctx.cfg) else {
        bail!("Disabled: AIS client unavailable");
    };
    let ttl = ctx.cfg.aisstream.snapshot_ttl_ms as i64;
    let mut positions = client.snapshot(Utc::now().timestamp_millis(), ttl, 50);
    if positions.is_empty() {
        tokio::time::sleep(Duration::from_secs(4)).await;
        positions = client.snapshot(Utc::now().timestamp_millis(), ttl, 50);
    }
    let events = positions
        .into_iter()
        .filter_map(|p| {
            let coordinates = valid_coord(p.lon, p.lat)?;
            let timestamp = p.time_utc.clone().unwrap_or_else(|| {
                iso(DateTime::from_timestamp_millis(p.received_at).unwrap_or(ctx.now))
            });
            Some(
                OmniEvent::new(
                    format!("carrier-{}", p.mmsi),
                    "carrier-ais",
                    format!(
                        "⚓ {}",
                        if p.name.is_empty() {
                            format!("Vessel MMSI {}", p.mmsi)
                        } else {
                            p.name.clone()
                        }
                    ),
                    Severity::Major,
                    "maritime",
                )
                .coords(Some(coordinates))
                .source_time(Some(timestamp))
                .meta(json!({
                    "mmsi": p.mmsi,
                    "sog": p.sog,
                    "cog": p.cog,
                    "navStatus": p.nav_status,
                    "note": "AIS position; reported only when the vessel is transmitting",
                })),
            )
        })
        .collect();
    Ok(events)
}

// ---------------------------------------------------------------------------
// Global Fishing Watch
// ---------------------------------------------------------------------------

pub async fn gfw(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let key = ctx.cfg.keys.gfw.clone();
    if key.is_empty() {
        bail!("GFW_API_KEY not set");
    }
    let url = "https://gateway.api.globalfishingwatch.org/v3/events?limit=30&datasets[0]=public-global-fishing-events:latest";
    let bearer = format!("Bearer {key}");
    let data = get_json(&ctx, url, &[("Authorization", bearer.as_str())], 20_000).await?;
    let entries = varr(&data, "entries");
    let events = entries
        .iter()
        .map(|entry| {
            let date = to_iso(entry.get("start"));
            let vessel = entry.get("vessel");
            let vessel_name = vessel
                .and_then(|v| vstr(v, "name").or_else(|| vstr(v, "id")))
                .unwrap_or("unknown vessel");
            let event_type = vstr(entry, "type").unwrap_or("fishing");
            let coordinates = entry
                .get("position")
                .and_then(|p| coord_from_values(vnum(p, "lon"), vnum(p, "lat")))
                .or_else(|| coord_from_values(vnum(entry, "lon"), vnum(entry, "lat")));
            let id = vstr(entry, "id")
                .map(|s| s.to_string())
                .or_else(|| {
                    entry
                        .get("id")
                        .and_then(|v| v.as_i64())
                        .map(|n| n.to_string())
                })
                .unwrap_or_else(|| {
                    hash_id(&[
                        vessel.and_then(|v| vstr(v, "id")).unwrap_or(""),
                        vstr(entry, "start").unwrap_or(""),
                        &vnum(entry, "lat")
                            .map(|v| format!("{v}"))
                            .unwrap_or_default(),
                        &vnum(entry, "lon")
                            .map(|v| format!("{v}"))
                            .unwrap_or_default(),
                    ])
                });
            OmniEvent::new(
                format!("gfw-{id}"),
                "gfw",
                format!("🐟 Fishing event: {vessel_name} ({event_type})"),
                if event_type == "encounters" || event_type == "loitering" {
                    Severity::Major
                } else {
                    Severity::Minor
                },
                "maritime",
            )
            .coords(coordinates)
            .source_time_or_now(date, ctx.now)
            .meta(json!({
                "flag": vessel.and_then(|v| v.get("flag")),
                "type": entry.get("type"),
                "durationHours": entry.get("durationHours"),
                "source": "Global Fishing Watch v3 API",
            }))
        })
        .collect();
    Ok(events)
}

// ---------------------------------------------------------------------------
// DigiTraffic
// ---------------------------------------------------------------------------

pub async fn digitraffic(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let data = get_json(
        &ctx,
        "https://rata.digitraffic.fi/api/v1/train-locations/latest/",
        &[],
        8_000,
    )
    .await?;
    let mut events = Vec::new();
    for train in as_array(&data).iter().take(30) {
        let Some(coordinates) = train
            .get("location")
            .and_then(|l| l.get("coordinates"))
            .and_then(Value::as_array)
            .and_then(|c| coord_from_values(c.first().and_then(as_f64), c.get(1).and_then(as_f64)))
        else {
            continue;
        };
        let number = train
            .get("trainNumber")
            .map(value_to_string)
            .unwrap_or_default();
        let timestamp = to_iso(train.get("timestamp"));
        events.push(
            OmniEvent::new(
                format!("digitraffic-{number}"),
                "digitraffic",
                format!("🚆 Finnish Rail #{number}"),
                Severity::Minor,
                "infrastructure",
            )
            .coords(Some(coordinates))
            .source_time_or_now(timestamp, ctx.now)
            .meta(json!({
                "trainNumber": train.get("trainNumber"),
                "speed": vnum(train, "speed").map(|s| format!("{s} km/h")).unwrap_or_else(|| "N/A".to_string()),
                "departureDate": train.get("departureDate"),
            })),
        );
    }
    Ok(events)
}
