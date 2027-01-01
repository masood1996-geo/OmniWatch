//! Aircraft, vessel, rail and satellite adapters.

use super::helpers::*;
use super::AdapterCtx;
use crate::config::Config;
use crate::live::{LiveTrack, SharedClients};
use crate::model::{iso, Coordinates, OmniEvent, Severity};
use anyhow::{anyhow, bail};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;

// ---------------------------------------------------------------------------
// adsb.lol (+ adsb.fi fallback)
// ---------------------------------------------------------------------------

pub const ADSB_MIL_URL: &str = "https://api.adsb.lol/v2/mil";
pub const ADSB_FI_MIL_URL: &str = "https://opendata.adsb.fi/api/v2/mil";

const COMMERCIAL_HUBS: [(&str, f64, f64, u32); 5] = [
    ("Europe", 50.11, 8.68, 250),
    ("US East", 40.64, -73.78, 250),
    ("US West", 33.94, -118.41, 250),
    ("Middle East", 25.25, 55.36, 250),
    ("East Asia", 35.55, 139.78, 250),
];

pub fn parse_adsb_mil(payload: &Value, now: DateTime<Utc>, limit: usize) -> Vec<OmniEvent> {
    let list = if !varr(payload, "ac").is_empty() {
        varr(payload, "ac")
    } else {
        varr(payload, "aircraft")
    };
    let mut events = Vec::new();
    for craft in list {
        if events.len() >= limit {
            break;
        }
        // coord_from_values takes (longitude, latitude).
        let Some(coordinates) = coord_from_values(vnum(craft, "lon"), vnum(craft, "lat")) else {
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
        let kind = vstr(craft, "desc")
            .or_else(|| vstr(craft, "t"))
            .or_else(|| vstr(craft, "r"))
            .unwrap_or("Unknown");
        let seen_pos = vnum(craft, "seen_pos").filter(|v| v.is_finite());
        let source_ts = seen_pos
            .map(|s| now - chrono::Duration::milliseconds((s * 1000.0) as i64))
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
            .source_time_or_now(source_ts, now)
            .meta(json!({
                "altitude": craft.get("alt_baro"),
                "speed": craft.get("gs"),
                "heading": craft.get("track"),
                "hex": hex,
                "type": craft.get("t"),
                "registration": craft.get("r"),
                "description": craft.get("desc"),
            })),
        );
    }
    events
}

pub async fn adsb(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let mut last_err = None;
    for url in [ADSB_MIL_URL, ADSB_FI_MIL_URL] {
        match get_json(&ctx, url, &[("Accept", "application/json")], 15_000).await {
            Ok(payload) => {
                let events = parse_adsb_mil(&payload, ctx.now, 200);
                if !events.is_empty() {
                    return Ok(events);
                }
            }
            Err(err) => last_err = Some(err),
        }
    }
    if let Some(err) = last_err {
        return Err(err);
    }
    Ok(Vec::new())
}

/// Fetch live commercial/civilian aircraft from keyless adsb.lol global aviation hubs.
pub async fn fetch_adsb_commercial_tracks(
    clients: &SharedClients,
    timeout_ms: u64,
) -> anyhow::Result<Vec<crate::live::LiveTrack>> {
    use futures_util::future::join_all;
    use std::collections::HashSet;

    let now_ms = Utc::now().timestamp_millis();
    let futures = COMMERCIAL_HUBS.iter().map(|(region, lat, lon, dist)| {
        let http = clients.http.clone();
        let region = *region;
        let url = format!("https://api.adsb.lol/v2/point/{lat}/{lon}/{dist}");
        async move {
            let payload =
                get_json_with(&http, &url, &[("Accept", "application/json")], timeout_ms).await?;
            let list = if !varr(&payload, "ac").is_empty() {
                varr(&payload, "ac")
            } else {
                varr(&payload, "aircraft")
            };
            let mut hub_tracks = Vec::new();
            for craft in list {
                if hub_tracks.len() >= 70 {
                    break;
                }
                let Some(coords) = coord_from_values(vnum(craft, "lon"), vnum(craft, "lat")) else {
                    continue;
                };
                if craft.get("alt_baro").and_then(Value::as_str) == Some("ground") {
                    continue;
                }
                let speed = vnum(craft, "gs").filter(|v| v.is_finite()).unwrap_or(0.0);
                if speed < 35.0 {
                    continue;
                }
                let hex = vstr(craft, "hex").unwrap_or("").trim().to_ascii_lowercase();
                if hex.is_empty() {
                    continue;
                }
                let flight = vstr(craft, "flight").unwrap_or("").trim();
                let callsign = if flight.is_empty() {
                    hex.to_ascii_uppercase()
                } else {
                    flight.to_string()
                };
                let alt = vnum(craft, "alt_baro")
                    .or_else(|| vnum(craft, "alt_geom"))
                    .filter(|v| v.is_finite())
                    .map(|v| v.round());
                let heading = vnum(craft, "track")
                    .or_else(|| vnum(craft, "true_heading"))
                    .filter(|v| v.is_finite())
                    .unwrap_or(0.0);
                let kind = vstr(craft, "desc")
                    .or_else(|| vstr(craft, "t"))
                    .map(|t| format!("{t} ({region})"))
                    .unwrap_or_else(|| region.to_string());
                hub_tracks.push(crate::live::LiveTrack {
                    id: format!("aircraft-{hex}"),
                    track_type: "aircraft".to_string(),
                    callsign,
                    lat: coords.latitude,
                    lon: coords.longitude,
                    heading,
                    speed: speed.round(),
                    altitude: alt,
                    origin: Some(kind),
                    on_ground: Some(false),
                    timestamp: now_ms,
                    mmsi: None,
                });
            }
            Ok::<_, anyhow::Error>(hub_tracks)
        }
    });

    let results = join_all(futures).await;
    let mut tracks = Vec::new();
    let mut seen = HashSet::new();
    let mut last_err = None;
    for res in results {
        match res {
            Ok(hub_tracks) => {
                for t in hub_tracks {
                    if seen.insert(t.id.clone()) {
                        tracks.push(t);
                    }
                }
            }
            Err(err) => last_err = Some(err),
        }
    }
    if tracks.is_empty() {
        if let Some(err) = last_err {
            return Err(err);
        }
    }
    Ok(tracks)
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

pub async fn maritime(_ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    bail!("AISStream.io permanently shut down on 2026-12-31; live vessel WebSocket feed is unavailable");
}

pub async fn carriers(_ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    bail!("AISStream.io permanently shut down on 2026-12-31; live carrier WebSocket feed is unavailable");
}

// ---------------------------------------------------------------------------
// Fintraffic DigiTraffic Marine AIS (keyless, CC BY 4.0, Baltic Sea)
// ---------------------------------------------------------------------------

pub const DIGITRAFFIC_AIS_LOCATIONS_URL: &str = "https://meri.digitraffic.fi/api/ais/v1/locations";
pub const DIGITRAFFIC_AIS_VESSELS_URL: &str = "https://meri.digitraffic.fi/api/ais/v1/vessels";
const DIGITRAFFIC_USER_HEADER: (&str, &str) = ("Digitraffic-User", "OmniWatch/3.1");
const DIGITRAFFIC_MAX_AGE_MS: i64 = 6 * 60 * 60 * 1000;

#[derive(Debug, Clone)]
pub struct DigitrafficVessel {
    pub mmsi: String,
    pub name: String,
    pub destination: Option<String>,
    pub lat: f64,
    pub lon: f64,
    pub heading: f64,
    pub sog: f64,
    pub cog: f64,
    pub nav_stat: Option<i64>,
    pub timestamp_ms: i64,
}

pub fn parse_digitraffic_vessels(payload: &Value) -> HashMap<String, (String, Option<String>)> {
    let mut map = HashMap::new();
    for item in as_array(payload) {
        let Some(mmsi) = item.get("mmsi").map(value_to_string).filter(|s| !s.is_empty()) else {
            continue;
        };
        let name = vstr(item, "name").unwrap_or("").trim().to_string();
        let destination = vstr(item, "destination")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        if !name.is_empty() || destination.is_some() {
            map.insert(mmsi, (name, destination));
        }
    }
    map
}

pub fn parse_digitraffic_ais(
    locations: &Value,
    metadata: &HashMap<String, (String, Option<String>)>,
    now_ms: i64,
    limit: usize,
) -> Vec<DigitrafficVessel> {
    let mut out = Vec::new();
    for feature in varr(locations, "features") {
        let Some(coords) = feature
            .get("geometry")
            .and_then(|g| g.get("coordinates"))
            .and_then(Value::as_array)
            .and_then(|c| coord_from_values(c.first().and_then(as_f64), c.get(1).and_then(as_f64)))
        else {
            continue;
        };
        let props = feature.get("properties").unwrap_or(&Value::Null);
        let mmsi = feature
            .get("mmsi")
            .or_else(|| props.get("mmsi"))
            .map(value_to_string)
            .unwrap_or_default();
        if mmsi.is_empty() {
            continue;
        }
        let ts_ms = props
            .get("timestampExternal")
            .and_then(as_f64)
            .map(|v| v as i64)
            .unwrap_or(now_ms);
        if now_ms - ts_ms > DIGITRAFFIC_MAX_AGE_MS || ts_ms > now_ms + 300_000 {
            continue;
        }
        let sog = vnum(props, "sog").unwrap_or(0.0).max(0.0);
        let cog = vnum(props, "cog").unwrap_or(0.0);
        let heading = match vnum(props, "heading") {
            Some(h) if (0.0..360.0).contains(&h) => h,
            _ => cog,
        };
        let (name, destination) = metadata
            .get(&mmsi)
            .map(|(n, d)| {
                let label = if n.is_empty() { mmsi.clone() } else { n.clone() };
                (label, d.clone())
            })
            .unwrap_or_else(|| (mmsi.clone(), None));
        out.push(DigitrafficVessel {
            mmsi,
            name,
            destination,
            lat: coords.latitude,
            lon: coords.longitude,
            heading,
            sog,
            cog,
            nav_stat: props.get("navStat").and_then(Value::as_i64),
            timestamp_ms: ts_ms,
        });
    }
    // Rank underway vessels and freshest timestamps first.
    out.sort_by(|a, b| {
        let moving_a = a.sog > 0.5;
        let moving_b = b.sog > 0.5;
        moving_b
            .cmp(&moving_a)
            .then_with(|| b.timestamp_ms.cmp(&a.timestamp_ms))
    });
    out.truncate(limit);
    out
}

pub async fn fetch_digitraffic_vessels(
    clients: &SharedClients,
    timeout_ms: u64,
    limit: usize,
) -> anyhow::Result<Vec<DigitrafficVessel>> {
    let headers = [DIGITRAFFIC_USER_HEADER, ("Accept", "application/json")];
    let (loc_res, meta_res) = tokio::join!(
        get_json_with(&clients.http, DIGITRAFFIC_AIS_LOCATIONS_URL, &headers, timeout_ms),
        get_json_with(&clients.http, DIGITRAFFIC_AIS_VESSELS_URL, &headers, timeout_ms),
    );
    let locations = loc_res?;
    let metadata = meta_res
        .as_ref()
        .map(parse_digitraffic_vessels)
        .unwrap_or_default();
    Ok(parse_digitraffic_ais(
        &locations,
        &metadata,
        Utc::now().timestamp_millis(),
        limit,
    ))
}

pub async fn fetch_digitraffic_vessel_tracks(
    clients: &SharedClients,
    timeout_ms: u64,
) -> anyhow::Result<Vec<LiveTrack>> {
    let vessels = fetch_digitraffic_vessels(clients, timeout_ms, 250).await?;
    Ok(vessels
        .into_iter()
        .map(|v| LiveTrack {
            id: format!("vessel-{}", v.mmsi),
            track_type: "vessel".to_string(),
            callsign: v.name,
            lat: v.lat,
            lon: v.lon,
            heading: v.heading,
            speed: v.sog.round(),
            altitude: None,
            origin: v.destination,
            on_ground: None,
            timestamp: v.timestamp_ms,
            mmsi: Some(v.mmsi),
        })
        .collect())
}

pub async fn digitraffic_ais(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    if !ctx.cfg.features.digitraffic_ais_enabled {
        bail!("DIGITRAFFIC_AIS_ENABLED is false");
    }
    let vessels = fetch_digitraffic_vessels(&ctx.clients, 12_000, 120).await?;
    let events = vessels
        .into_iter()
        .map(|v| {
            let timestamp = DateTime::<Utc>::from_timestamp_millis(v.timestamp_ms)
                .map(iso)
                .unwrap_or_else(|| iso(ctx.now));
            let title = match v.destination.as_deref() {
                Some(dest) => format!("Vessel {} -> {dest}", v.name),
                None => format!("Vessel {} (MMSI {})", v.name, v.mmsi),
            };
            OmniEvent::new(
                format!("digitraffic-ais-{}", v.mmsi),
                "digitraffic-ais",
                title,
                Severity::Minor,
                "maritime",
            )
            .coords(Some(Coordinates {
                longitude: v.lon,
                latitude: v.lat,
            }))
            .source_time(Some(timestamp))
            .meta(json!({
                "mmsi": v.mmsi,
                "sog": v.sog,
                "cog": v.cog,
                "trueHeading": v.heading,
                "navStatus": v.nav_stat,
                "destination": v.destination,
                "region": "Baltic Sea",
                "source": "Fintraffic DigiTraffic Marine AIS (CC BY 4.0)",
            }))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adsb_parses_lon_lat_without_swapping() {
        let payload = json!({
            "ac": [
                {
                    "hex": "ae117c",
                    "flight": "RCH230  ",
                    "t": "C17",
                    "desc": "Boeing C-17A Globemaster III",
                    "lat": 61.128349,
                    "lon": -158.851624,
                    "alt_baro": 28975,
                    "gs": 459.1,
                    "track": 84.5
                }
            ]
        });
        let events = parse_adsb_mil(&payload, Utc::now(), 50);
        assert_eq!(events.len(), 1);
        let coords = events[0].coordinates.expect("coordinates");
        assert!((coords.latitude - 61.128349).abs() < 1e-6);
        assert!((coords.longitude - (-158.851624)).abs() < 1e-6);
        assert!(events[0].title.contains("RCH230"));
    }

    #[test]
    fn digitraffic_ais_parses_metadata_filters_stale_and_ranks_moving() {
        let now_ms = 1_798_800_000_000i64;
        let meta = parse_digitraffic_vessels(&json!([
            {"mmsi": 230642000, "name": "FINNMILL", "destination": "TRAVEMUNDE"},
            {"mmsi": 265348000, "name": "ALE", "destination": ""}
        ]));
        let locations = json!({
            "type": "FeatureCollection",
            "features": [
                {
                    "mmsi": 265348000,
                    "geometry": {"type": "Point", "coordinates": [21.5, 63.1]},
                    "properties": {"mmsi": 265348000, "sog": 0.0, "cog": 90.0, "heading": 511, "timestampExternal": now_ms - 10_000}
                },
                {
                    "mmsi": 230642000,
                    "geometry": {"type": "Point", "coordinates": [24.9, 60.1]},
                    "properties": {"mmsi": 230642000, "sog": 18.2, "cog": 215.0, "heading": 511, "timestampExternal": now_ms - 60_000}
                },
                {
                    "mmsi": 999999999,
                    "geometry": {"type": "Point", "coordinates": [25.0, 60.0]},
                    "properties": {"mmsi": 999999999, "sog": 10.0, "cog": 0.0, "heading": 0, "timestampExternal": now_ms - 7 * 3600 * 1000}
                }
            ]
        });
        let vessels = parse_digitraffic_ais(&locations, &meta, now_ms, 50);
        assert_eq!(vessels.len(), 2);
        // Moving vessel ranked first; unavailable heading (511) falls back to cog.
        assert_eq!(vessels[0].name, "FINNMILL");
        assert_eq!(vessels[0].destination.as_deref(), Some("TRAVEMUNDE"));
        assert!((vessels[0].heading - 215.0).abs() < 1e-6);
        assert!((vessels[0].lon - 24.9).abs() < 1e-6);
        assert!((vessels[0].lat - 60.1).abs() < 1e-6);
        assert_eq!(vessels[1].name, "ALE");
        assert!(vessels[1].destination.is_none());
    }
}
