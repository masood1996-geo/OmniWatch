//! Natural-hazard and environmental adapters.

use super::helpers::*;
use super::AdapterCtx;
use crate::model::{Coordinates, OmniEvent, Severity};
use anyhow::bail;
use serde_json::{json, Value};
use std::collections::HashSet;

pub fn magnitude_to_severity(mag: f64) -> Severity {
    if mag >= 7.0 {
        Severity::Critical
    } else if mag >= 5.5 {
        Severity::Major
    } else if mag >= 4.0 {
        Severity::Moderate
    } else {
        Severity::Minor
    }
}

pub async fn usgs(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let data = get_json(
        &ctx,
        "https://earthquake.usgs.gov/earthquakes/feed/v1.0/summary/2.5_day.geojson",
        &[],
        10_000,
    )
    .await?;
    let events = varr(&data, "features")
        .iter()
        .filter_map(|feature| {
            let id = vstr(feature, "id")?;
            let props = feature.get("properties").unwrap_or(&Value::Null);
            let mag = vnum(props, "mag");
            let time = props.get("time").and_then(as_f64).and_then(parse_time_num);
            let coords_arr = feature
                .get("geometry")
                .and_then(|g| g.get("coordinates"))
                .and_then(Value::as_array);
            let coordinates = coord_from_values(
                coords_arr.and_then(|c| c.first()).and_then(as_f64),
                coords_arr.and_then(|c| c.get(1)).and_then(as_f64),
            );
            let depth = coords_arr.and_then(|c| c.get(2)).and_then(as_f64);
            Some(
                OmniEvent::new(
                    format!("usgs-{id}"),
                    "usgs",
                    vstr(props, "title").unwrap_or("Earthquake"),
                    magnitude_to_severity(mag.unwrap_or(f64::NAN)),
                    "earthquake",
                )
                .coords(coordinates)
                .source_time_or_now(time, ctx.now)
                .meta(json!({
                    "magnitude": mag.filter(|v| v.is_finite()),
                    "depth": depth,
                    "url": vstr(props, "url"),
                })),
            )
        })
        .collect();
    Ok(events)
}

pub async fn eonet(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let data = get_json(
        &ctx,
        "https://eonet.gsfc.nasa.gov/api/v3/events?status=open&days=14&limit=40",
        &[],
        12_000,
    )
    .await?;
    let mut events = Vec::new();
    for api_event in varr(&data, "events") {
        let Some(geometry) = api_event.get("geometry").and_then(Value::as_array) else {
            continue;
        };
        let Some(last) = geometry.last() else {
            continue;
        };
        let coords = last.get("coordinates").and_then(Value::as_array);
        let Some(coordinates) = coord_from_values(
            coords.and_then(|c| c.first()).and_then(as_f64),
            coords.and_then(|c| c.get(1)).and_then(as_f64),
        ) else {
            continue;
        };
        let Some(id) = api_event.get("id") else {
            continue;
        };
        let id = id
            .as_str()
            .map(|s| s.to_string())
            .or_else(|| id.as_i64().map(|n| n.to_string()));
        let Some(id) = id else { continue };
        let date = to_iso(last.get("date"));
        let cat_id = api_event
            .get("categories")
            .and_then(Value::as_array)
            .and_then(|cats| cats.first())
            .and_then(|c| vstr(c, "id"))
            .unwrap_or("wildfires");
        let (event_type, severity) = match cat_id {
            "wildfires" => ("fire", Severity::Major),
            "volcanoes" => ("volcano", Severity::Major),
            "severeStorms" | "floods" => ("weather", Severity::Major),
            _ => ("weather", Severity::Moderate),
        };
        events.push(
            OmniEvent::new(
                format!("nasa-eonet-{id}"),
                "nasa-eonet",
                vstr(api_event, "title").unwrap_or("Natural Hazard"),
                severity,
                event_type,
            )
            .coords(Some(coordinates))
            .source_time_or_now(date, ctx.now)
            .meta(json!({
                "category": cat_id,
                "categories": api_event.get("categories"),
                "sources": api_event.get("sources"),
            })),
        );
    }
    Ok(events)
}

pub fn frp_to_severity(frp: f64) -> Severity {
    if frp > 200.0 {
        Severity::Critical
    } else if frp > 50.0 {
        Severity::Major
    } else if frp > 10.0 {
        Severity::Moderate
    } else {
        Severity::Minor
    }
}

pub async fn firms(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let key = ctx.cfg.keys.firms.clone();
    if key.is_empty() {
        bail!("FIRMS_MAP_KEY not set");
    }
    let url =
        format!("https://firms.modaps.eosdis.nasa.gov/api/area/csv/{key}/VIIRS_NOAA20_NRT/world/1");
    let text = get_text(&ctx, &url, &[], 15_000).await?;
    let mut events = Vec::new();
    for (i, line) in text.split('\n').skip(1).take(200).enumerate() {
        let cols: Vec<&str> = line.split(',').collect();
        if cols.len() < 13 {
            continue;
        }
        let (Some(lat), Some(lon)) = (
            cols[0].trim().parse::<f64>().ok(),
            cols[1].trim().parse::<f64>().ok(),
        ) else {
            continue;
        };
        let Some(coordinates) = valid_coord(lon, lat) else {
            continue;
        };
        let brightness = cols[2].trim().parse::<f64>().ok();
        let frp = cols[12].trim().parse::<f64>().ok().unwrap_or(0.0);
        let acq_date = cols[5].trim();
        let acq_time = cols[6].trim();
        let padded = format!("{acq_time:0>4}");
        let hhmm = format!("{}:{}", &padded[0..2], &padded[2..4]);
        let raw_ts = format!("{acq_date}T{hhmm}:00Z");
        let ts = parse_time_str(&raw_ts).unwrap_or(raw_ts);
        events.push(
            OmniEvent::new(
                format!("firms-{lat:.3}-{lon:.3}-{i}"),
                "nasa-firms",
                format!("VIIRS Fire Detection (FRP: {frp:.1} MW)"),
                frp_to_severity(frp),
                "firmsfire",
            )
            .coords(Some(coordinates))
            .source_time(Some(ts))
            .meta(json!({
                "brightness": brightness.map(|v| format!("{v:.1}")),
                "frp": format!("{frp:.1}"),
                "confidence": cols[8].trim(),
                "satellite": "NOAA-20 VIIRS",
            })),
        );
    }
    Ok(events)
}

pub fn gdacs_alert_to_severity(level: Option<&str>) -> Severity {
    match level.unwrap_or("").to_ascii_lowercase().as_str() {
        "red" => Severity::Critical,
        "orange" => Severity::Major,
        "green" => Severity::Minor,
        _ => Severity::Moderate,
    }
}

/// GDACS reports `iscurrent` as "true"/"false" (string) or a boolean. Missing means current.
pub fn gdacs_is_current(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.eq_ignore_ascii_case("false"),
        _ => true,
    }
}

pub async fn volcanoes(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let payload = get_json(
        &ctx,
        // EVENTS4APP is GDACS's own list of *current* events; SEARCH without a date range
        // returned Red alerts from months or years ago.
        "https://www.gdacs.org/gdacsapi/api/events/geteventlist/EVENTS4APP",
        &[("Accept", "application/json")],
        15_000,
    )
    .await?;
    let features = payload
        .get("features")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("GDACS payload missing features"))?;
    let mut events = Vec::new();
    for feature in features {
        let props = feature.get("properties").unwrap_or(&Value::Null);
        if !gdacs_is_current(props.get("iscurrent")) {
            continue;
        }
        let coords = feature
            .get("geometry")
            .and_then(|g| g.get("coordinates"))
            .and_then(Value::as_array);
        let Some(coordinates) = coord_from_values(
            coords.and_then(|c| c.first()).and_then(as_f64),
            coords.and_then(|c| c.get(1)).and_then(as_f64),
        ) else {
            continue;
        };
        let date = to_iso(props.get("fromdate")).or_else(|| to_iso(props.get("todate")));
        let event_id = vstr(props, "eventid")
            .map(|s| s.to_string())
            .or_else(|| vstr(feature, "id").map(|s| s.to_string()))
            .or_else(|| {
                feature
                    .get("id")
                    .and_then(Value::as_i64)
                    .map(|n| n.to_string())
            })
            .unwrap_or_default();
        let title = vstr(props, "htmldescription")
            .or_else(|| vstr(props, "description"))
            .or_else(|| vstr(props, "eventname"))
            .unwrap_or("Hazard event");
        let url = props
            .get("url")
            .and_then(|u| vstr(u, "report").or_else(|| vstr(u, "geometry")));
        let gdacs_type = vstr(props, "eventtype").unwrap_or("VO");
        let event_type = match gdacs_type {
            "VO" => "volcano",
            "EQ" => "earthquake",
            "WF" => "fire",
            _ => "weather",
        };
        events.push(
            OmniEvent::new(
                format!("gdacs-{gdacs_type}-{event_id}"),
                "gdacs",
                title,
                gdacs_alert_to_severity(vstr(props, "alertlevel")),
                event_type,
            )
            .coords(Some(coordinates))
            .source_time_or_now(date, ctx.now)
            .meta(json!({
                "alertLevel": props.get("alertlevel"),
                "gdacsType": gdacs_type,
                "eventName": props.get("eventname"),
                "country": props.get("country"),
                "glide": props.get("glide"),
                "fromDate": to_iso(props.get("fromdate")),
                "toDate": to_iso(props.get("todate")),
                "url": url,
                "source": "GDACS Global Disaster Alert and Coordination System (EC JRC)",
            })),
        );
    }
    Ok(events)
}

pub fn noaa_severity(severity: Option<&str>) -> Severity {
    match severity {
        Some("Extreme") => Severity::Critical,
        Some("Severe") => Severity::Major,
        Some("Moderate") => Severity::Moderate,
        _ => Severity::Minor,
    }
}

pub async fn noaa_weather(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let payload = get_json(
        &ctx,
        "https://api.weather.gov/alerts/active",
        &[("Accept", "application/geo+json")],
        12_000,
    )
    .await?;
    let mut events = Vec::new();
    for feature in varr(&payload, "features") {
        let Some(props) = feature.get("properties") else {
            continue;
        };
        let geometry = feature.get("geometry");
        let coordinates = geometry
            .filter(|g| matches!(vstr(g, "type"), Some("Polygon") | Some("MultiPolygon")))
            .and_then(|g| g.get("coordinates"))
            .and_then(polygon_centroid);
        let effective = to_iso(props.get("effective")).or_else(|| to_iso(props.get("sent")));
        let id = vstr(props, "id").map(|s| s.to_string()).unwrap_or_else(|| {
            hash_id(&[
                vstr(props, "event").unwrap_or(""),
                vstr(props, "areaDesc").unwrap_or(""),
                effective.as_deref().unwrap_or(""),
            ])
        });
        events.push(
            OmniEvent::new(
                format!("noaa-{id}"),
                "noaa-weather",
                vstr(props, "event").unwrap_or("Severe Weather Alert"),
                noaa_severity(vstr(props, "severity")),
                "weather",
            )
            .coords(coordinates)
            .source_time_or_now(effective, ctx.now)
            .meta(json!({
                "headline": props.get("headline"),
                "certainty": props.get("certainty"),
                "urgency": props.get("urgency"),
                "area": props.get("areaDesc"),
                "expires": to_iso(props.get("expires")),
            })),
        );
    }
    events.sort_by(|a, b| {
        b.severity
            .rank()
            .cmp(&a.severity.rank())
            .then_with(|| b.timestamp.cmp(&a.timestamp))
    });
    events.truncate(50);
    Ok(events)
}

pub fn pm25_to_severity(value: f64) -> Severity {
    if value > 150.0 {
        Severity::Critical
    } else if value > 75.0 {
        Severity::Major
    } else if value > 35.0 {
        Severity::Moderate
    } else {
        Severity::Minor
    }
}

pub async fn openaq(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let key = ctx.cfg.keys.openaq.clone();
    if key.is_empty() {
        bail!("OPENAQ_API_KEY not set");
    }
    let url = "https://api.openaq.org/v3/locations?limit=100&parameters_id=2&order_by=lastUpdated&sort=desc";
    let data = get_json(
        &ctx,
        url,
        &[("X-API-Key", key.as_str()), ("Accept", "application/json")],
        12_000,
    )
    .await?;
    let mut events = Vec::new();
    for result in varr(&data, "results") {
        let Some(coordinates) = result
            .get("coordinates")
            .and_then(|c| coord_from_values(vnum(c, "longitude"), vnum(c, "latitude")))
        else {
            continue;
        };
        let pm25 = result
            .get("sensors")
            .and_then(Value::as_array)
            .and_then(|sensors| {
                sensors.iter().find(|s| {
                    s.get("parameter")
                        .map(|p| vstr(p, "name") == Some("pm25") || p.as_str() == Some("pm25"))
                        .unwrap_or(false)
                })
            });
        let Some(pm25) = pm25 else { continue };
        let value = pm25
            .get("latest")
            .and_then(|l| vnum(l, "value"))
            .or_else(|| vnum(pm25, "value"));
        let Some(value) = value.filter(|v| v.is_finite()) else {
            continue;
        };
        let updated = pm25.get("latest").and_then(|l| to_iso(l.get("datetime")));
        let id = result
            .get("id")
            .and_then(|v| {
                v.as_str()
                    .map(|s| s.to_string())
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .or_else(|| vstr(result, "name").map(|s| s.to_string()))
            .unwrap_or_default();
        let id = id.split_whitespace().collect::<Vec<_>>().join("-");
        let name = vstr(result, "name").unwrap_or("station");
        events.push(
            OmniEvent::new(
                format!("aq-{id}"),
                "openaq",
                format!("Air Quality: PM2.5 {value:.1} µg/m³ — {name}"),
                pm25_to_severity(value),
                "airquality",
            )
            .coords(Some(coordinates))
            .source_time_or_now(updated, ctx.now)
            .meta(json!({
                "pm25": format!("{value:.1}"),
                "unit": "µg/m³",
                "city": result.get("locality"),
                "country": result
                    .get("country")
                    .and_then(|c| vstr(c, "code").or_else(|| c.as_str())),
            })),
        );
    }
    Ok(events)
}

pub fn kp_to_severity(kp: f64) -> Severity {
    if kp >= 7.0 {
        Severity::Critical
    } else if kp >= 5.0 {
        Severity::Major
    } else if kp >= 4.0 {
        Severity::Moderate
    } else {
        Severity::Minor
    }
}

pub fn kp_storm_level(kp: f64) -> &'static str {
    if kp >= 8.0 {
        "G4-G5 severe storm"
    } else if kp >= 7.0 {
        "G3 strong storm"
    } else if kp >= 6.0 {
        "G2 storm"
    } else if kp >= 5.0 {
        "G1 storm"
    } else if kp >= 4.0 {
        "Active"
    } else {
        "Quiet"
    }
}

pub async fn spaceweather(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let data = get_json(
        &ctx,
        "https://services.swpc.noaa.gov/products/noaa-planetary-k-index.json",
        &[],
        10_000,
    )
    .await?;
    let rows = data
        .as_array()
        .filter(|rows| !rows.is_empty())
        .ok_or_else(|| anyhow::anyhow!("NOAA SWPC returned unexpected payload"))?;
    let mut kp: Option<f64> = None;
    let mut time_tag: Option<String> = None;
    for row in rows.iter().rev() {
        if let Some(value) = vnum(row, "Kp") {
            kp = Some(value);
            time_tag = to_iso(row.get("time_tag"));
            break;
        }
        if let Some(columns) = row.as_array() {
            if columns.len() >= 2 {
                if let Some(value) = as_f64(&columns[1]) {
                    kp = Some(value);
                    time_tag = to_iso(columns.first());
                    break;
                }
            }
        }
    }
    let Some(kp) = kp.filter(|v| v.is_finite()) else {
        bail!("NOAA SWPC payload contained no Kp reading");
    };
    let level = kp_storm_level(kp);
    let event = OmniEvent::new(
        "spacewx-kp",
        "noaa-swpc",
        format!("Space weather: Kp {kp:.1} — {level}"),
        kp_to_severity(kp),
        "spaceweather",
    )
    .coords(Some(Coordinates {
        longitude: 0.0,
        latitude: 90.0,
    }))
    .source_time_or_now(time_tag, ctx.now)
    .meta(json!({
        "kpIndex": format!("{kp:.1}"),
        "stormLevel": level,
        "source": "NOAA Space Weather Prediction Center",
        "venueNote": "Marker at the north pole as a global indicator",
    }));
    Ok(vec![event])
}

pub fn cpm_to_severity(cpm: f64) -> Severity {
    if cpm > 350.0 {
        Severity::Critical
    } else if cpm > 100.0 {
        Severity::Major
    } else if cpm > 50.0 {
        Severity::Moderate
    } else {
        Severity::Minor
    }
}

pub async fn safecast(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    // `order=created_at` sorts by *upload* time, so bulk uploads of years-old logs used to
    // surface as "live" readings. Bound by capture time instead.
    let since = (ctx.now - chrono::Duration::hours(24))
        .format("%Y-%m-%dT%H:%M:%S")
        .to_string();
    let url = format!(
        "https://api.safecast.org/en-US/measurements.json?captured_after={since}&order=captured_at+desc&per_page=200"
    );
    let data = get_json(&ctx, &url, &[("Accept", "application/json")], 12_000).await?;
    let mut measurements: Vec<&Value> = data
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("Safecast returned unexpected payload"))?
        .iter()
        .filter(|m| {
            vstr(m, "unit")
                .map(|u| u.eq_ignore_ascii_case("cpm"))
                .unwrap_or(true)
        })
        .collect();
    // Newest first, so de-duplication below keeps each location's latest reading.
    measurements.sort_by(|a, b| {
        let ta = to_iso(a.get("captured_at")).unwrap_or_default();
        let tb = to_iso(b.get("captured_at")).unwrap_or_default();
        tb.cmp(&ta)
    });
    let mut events = Vec::new();
    let mut seen = HashSet::new();
    for m in measurements {
        let Some(coordinates) = coord_from_values(vnum(m, "longitude"), vnum(m, "latitude")) else {
            continue;
        };
        let key = format!("{:.2}-{:.2}", coordinates.latitude, coordinates.longitude);
        if !seen.insert(key) {
            continue;
        }
        let Some(cpm) = vnum(m, "value").filter(|v| v.is_finite()) else {
            continue;
        };
        let Some(captured) = to_iso(m.get("captured_at")) else {
            continue;
        };
        let captured = Some(captured);
        let id = match m.get("id") {
            Some(id) => id
                .as_str()
                .map(|s| s.to_string())
                .or_else(|| id.as_i64().map(|n| n.to_string()))
                .unwrap_or_else(|| {
                    hash_id(&[
                        &format!("{:.2}", coordinates.latitude),
                        &format!("{:.2}", coordinates.longitude),
                        captured.as_deref().unwrap_or(""),
                    ])
                }),
            None => hash_id(&[
                &format!("{:.2}", coordinates.latitude),
                &format!("{:.2}", coordinates.longitude),
                captured.as_deref().unwrap_or(""),
            ]),
        };
        events.push(
            OmniEvent::new(
                format!("safecast-{id}"),
                "safecast",
                format!("Radiation: {cpm:.1} CPM"),
                cpm_to_severity(cpm),
                "radiation",
            )
            .coords(Some(coordinates))
            .source_time_or_now(captured, ctx.now)
            .meta(json!({
                "cpm": format!("{cpm:.1}"),
                "unit": vstr(m, "unit").unwrap_or("cpm"),
                "deviceId": m.get("device_id"),
            })),
        );
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn severity_maps_match_docs() {
        assert_eq!(magnitude_to_severity(7.0), Severity::Critical);
        assert_eq!(magnitude_to_severity(5.5), Severity::Major);
        assert_eq!(magnitude_to_severity(4.0), Severity::Moderate);
        assert_eq!(magnitude_to_severity(3.9), Severity::Minor);
        assert_eq!(frp_to_severity(200.0), Severity::Major);
        assert_eq!(frp_to_severity(201.0), Severity::Critical);
        assert_eq!(pm25_to_severity(151.0), Severity::Critical);
        assert_eq!(kp_to_severity(7.0), Severity::Critical);
        assert_eq!(cpm_to_severity(51.0), Severity::Moderate);
        assert_eq!(gdacs_alert_to_severity(Some("Red")), Severity::Critical);
        assert_eq!(gdacs_alert_to_severity(None), Severity::Moderate);
        assert_eq!(noaa_severity(Some("Extreme")), Severity::Critical);
        assert_eq!(noaa_severity(None), Severity::Minor);
    }

    #[test]
    fn gdacs_currency_flag() {
        assert!(gdacs_is_current(Some(&json!("true"))));
        assert!(!gdacs_is_current(Some(&json!("false"))));
        assert!(!gdacs_is_current(Some(&json!(false))));
        assert!(gdacs_is_current(None));
    }

    #[test]
    fn kp_labels() {
        assert_eq!(kp_storm_level(8.0), "G4-G5 severe storm");
        assert_eq!(kp_storm_level(3.0), "Quiet");
    }
}
