//! Conflict, OSM/Overpass, data-center and traffic-camera adapters.

use super::helpers::*;
use super::AdapterCtx;
use crate::model::{iso, OmniEvent, Severity};
use anyhow::{anyhow, bail};
use chrono::{DateTime, NaiveDate, Utc};
use flate2::read::DeflateDecoder;
use futures_util::future::join_all;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Read;
use std::time::Duration;

// ---------------------------------------------------------------------------
// GDELT 2.0 (Events 15-min export; DOC API helper retained for compatibility)
// ---------------------------------------------------------------------------

const GDELT_LASTUPDATE_URL: &str = "https://data.gdeltproject.org/gdeltv2/lastupdate.txt";
const GDELT_EXPORT_MAX_BYTES: usize = 16 * 1024 * 1024;

pub fn parse_gdelt_date(value: Option<&Value>) -> Option<String> {
    let s = value?.as_str()?;
    let trimmed = s.trim_end_matches('Z');
    if trimmed.len() == 15 {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(trimmed, "%Y%m%dT%H%M%S") {
            return Some(iso(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc)));
        }
    }
    parse_time_str(s)
}

pub fn normalize_gdelt_articles(payload: &Value, now: DateTime<Utc>) -> Vec<OmniEvent> {
    let mut events = Vec::new();
    for article in varr(payload, "articles") {
        let title = vstr(article, "title").unwrap_or("").trim();
        let url = vstr(article, "url").unwrap_or("").trim();
        if title.is_empty() || url.is_empty() {
            continue;
        }
        let seendate = parse_gdelt_date(article.get("seendate")).unwrap_or_else(|| iso(now));
        let id = hash_id(&[title, url, &seendate]);
        events.push(
            OmniEvent::new(
                format!("gdelt-{id}"),
                "gdelt",
                title,
                Severity::Moderate,
                "conflict",
            )
            .source_time(Some(seendate))
            .meta(json!({
                "url": url,
                "domain": article.get("domain"),
                "language": article.get("language"),
                "note": "GDELT DOC 2.0 article; no geocoding available from this endpoint",
            })),
        );
    }
    events
}

pub fn extract_first_zip_entry(bytes: &[u8], max_bytes: usize) -> anyhow::Result<Vec<u8>> {
    if bytes.len() < 30 || &bytes[..4] != b"PK\x03\x04" {
        bail!("invalid zip header");
    }
    let flags = u16::from_le_bytes([bytes[6], bytes[7]]);
    let method = u16::from_le_bytes([bytes[8], bytes[9]]);
    let comp_size = u32::from_le_bytes([bytes[18], bytes[19], bytes[20], bytes[21]]) as usize;
    let name_len = u16::from_le_bytes([bytes[26], bytes[27]]) as usize;
    let extra_len = u16::from_le_bytes([bytes[28], bytes[29]]) as usize;
    let data_start = 30usize
        .checked_add(name_len)
        .and_then(|n| n.checked_add(extra_len))
        .ok_or_else(|| anyhow!("zip header overflow"))?;
    if data_start > bytes.len() {
        bail!("truncated zip entry");
    }
    let has_descriptor = flags & 0x0008 != 0;
    let payload = if has_descriptor || comp_size == 0 {
        &bytes[data_start..]
    } else {
        let data_end = data_start
            .checked_add(comp_size)
            .ok_or_else(|| anyhow!("zip size overflow"))?;
        if data_end > bytes.len() {
            bail!("truncated zip payload");
        }
        &bytes[data_start..data_end]
    };
    let mut out = Vec::new();
    match method {
        0 => {
            if has_descriptor || payload.len() > max_bytes {
                bail!("unsupported or oversized stored zip entry");
            }
            out.extend_from_slice(payload);
        }
        8 => {
            let decoder = DeflateDecoder::new(payload);
            decoder
                .take(max_bytes as u64 + 1)
                .read_to_end(&mut out)
                .map_err(|e| anyhow!("deflate error: {e}"))?;
            if out.len() > max_bytes {
                bail!("zip entry exceeded max size");
            }
        }
        other => bail!("unsupported zip compression method {other}"),
    }
    Ok(out)
}

fn parse_gdelt_export_url(lastupdate: &str) -> anyhow::Result<String> {
    let raw = lastupdate
        .lines()
        .find_map(|line| {
            let url = line.split_whitespace().nth(2)?;
            url.ends_with(".export.CSV.zip").then_some(url)
        })
        .ok_or_else(|| anyhow!("GDELT lastupdate.txt missing export.CSV.zip entry"))?;
    let https = if let Some(rest) = raw.strip_prefix("http://") {
        format!("https://{rest}")
    } else {
        raw.to_string()
    };
    let host_ok = reqwest::Url::parse(&https)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.eq_ignore_ascii_case("data.gdeltproject.org")))
        .unwrap_or(false);
    if !host_ok {
        bail!("unexpected GDELT export host");
    }
    Ok(https)
}

fn parse_gdelt_sqldate(raw: &str) -> Option<NaiveDate> {
    if raw.len() == 8 {
        NaiveDate::parse_from_str(raw, "%Y%m%d").ok()
    } else {
        None
    }
}

fn parse_gdelt_dateadded(raw: &str) -> Option<String> {
    if raw.len() == 14 {
        chrono::NaiveDateTime::parse_from_str(raw, "%Y%m%d%H%M%S")
            .ok()
            .map(|naive| iso(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc)))
    } else {
        None
    }
}

pub fn parse_gdelt_export_csv(tsv: &str, now: DateTime<Utc>) -> Vec<OmniEvent> {
    let today = now.date_naive();
    let mut best_by_url: HashMap<String, (u64, OmniEvent)> = HashMap::new();
    for line in tsv.lines() {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 61 {
            continue;
        }
        let root_code = cols[28].trim();
        let (label, severity) = match root_code {
            "20" => ("Mass violence", Severity::Critical),
            "19" => ("Armed conflict", Severity::Major),
            "18" => ("Assault", Severity::Major),
            _ => continue,
        };
        let url = cols[60].trim();
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            continue;
        }
        let sqldate_raw = cols[1].trim();
        if let Some(sqldate) = parse_gdelt_sqldate(sqldate_raw) {
            let age_days = (today - sqldate).num_days();
            if age_days > 7 || age_days < -1 {
                continue;
            }
        }
        let event_id = cols[0].trim();
        let actor1 = cols[6].trim().replace('\u{fffd}', "");
        let actor2 = cols[16].trim().replace('\u{fffd}', "");
        let location = cols[52].trim().replace('\u{fffd}', "");
        let event_code = cols[26].trim();
        let mentions = cols[31].trim().parse::<u64>().unwrap_or(0);
        let lat = cols[56].trim().parse::<f64>().ok();
        let lon = cols[57].trim().parse::<f64>().ok();
        let coords = match (lon, lat) {
            (Some(x), Some(y)) => valid_coord(x, y),
            _ => None,
        };
        let date_added = parse_gdelt_dateadded(cols[59].trim()).unwrap_or_else(|| iso(now));
        let actors = match (actor1.is_empty(), actor2.is_empty()) {
            (false, false) => format!("{actor1} / {actor2}"),
            (false, true) => actor1,
            (true, false) => actor2,
            (true, true) => String::new(),
        };
        let title = match (actors.is_empty(), location.is_empty()) {
            (false, false) => format!("{label}: {actors} ({location})"),
            (false, true) => format!("{label}: {actors}"),
            (true, false) => format!("{label}: {location}"),
            (true, true) => label.to_string(),
        };
        let id = hash_id(&[event_id, url]);
        let ev = OmniEvent::new(format!("gdelt-{id}"), "gdelt", title, severity, "conflict")
            .coords(coords)
            .source_time(Some(date_added))
            .meta(json!({
                "url": url,
                "eventId": event_id,
                "cameoCode": event_code,
                "rootCode": root_code,
                "mentions": mentions,
                "location": location,
                "note": "GDELT 2.0 Events 15-min export (CAMEO conflict root codes 18-20)",
            }));
        match best_by_url.get(url) {
            Some((prev_mentions, _)) if *prev_mentions >= mentions => {}
            _ => {
                best_by_url.insert(url.to_string(), (mentions, ev));
            }
        }
    }
    let mut ranked: Vec<(u64, OmniEvent)> = best_by_url.into_values().collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0));
    ranked.into_iter().take(50).map(|(_, ev)| ev).collect()
}

pub async fn gdelt(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let lastupdate = get_text(&ctx, GDELT_LASTUPDATE_URL, &[], 15_000).await?;
    let export_url = parse_gdelt_export_url(&lastupdate)?;
    let zip_bytes = get_bytes(&ctx, &export_url, &[], 20_000).await?;
    let csv_bytes = extract_first_zip_entry(&zip_bytes, GDELT_EXPORT_MAX_BYTES)?;
    let tsv = String::from_utf8_lossy(&csv_bytes);
    Ok(parse_gdelt_export_csv(&tsv, ctx.now))
}

// ---------------------------------------------------------------------------
// DeepState Ukraine frontline
// ---------------------------------------------------------------------------

fn clean_deepstate_label(raw: &str) -> String {
    let parts: Vec<&str> = raw
        .split("///")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && !s.starts_with("geoJSON."))
        .collect();
    // Prefer an ASCII/English segment when DeepState includes bilingual "UA /// EN".
    let chosen = parts
        .iter()
        .find(|p| p.is_ascii() && !p.eq_ignore_ascii_case("unknown status"))
        .or_else(|| {
            parts
                .iter()
                .find(|p| !p.eq_ignore_ascii_case("unknown status"))
        })
        .copied()
        .unwrap_or("Contested sector");
    if chosen.eq_ignore_ascii_case("unknown status") || chosen.contains("Статус невідомий")
    {
        "Contested / unconfirmed sector".to_string()
    } else {
        chosen.chars().take(90).collect()
    }
}

pub async fn deepstate(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let payload = get_json(
        &ctx,
        "https://deepstatemap.live/api/history/last",
        &[],
        12_000,
    )
    .await?;
    let features = payload
        .get("map")
        .and_then(|m| m.get("features"))
        .or_else(|| payload.get("features"))
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("DeepState payload missing GeoJSON features"))?;
    let mut events = Vec::new();
    let mut seen_cells = std::collections::HashSet::new();
    for (index, feature) in features.iter().enumerate() {
        if events.len() >= 25 {
            break;
        }
        let Some(geometry) = feature.get("geometry") else {
            continue;
        };
        let coordinates = if vstr(geometry, "type") == Some("Point") {
            let c = geometry.get("coordinates").and_then(Value::as_array);
            coord_from_values(
                c.and_then(|v| v.first()).and_then(as_f64),
                c.and_then(|v| v.get(1)).and_then(as_f64),
            )
        } else {
            geometry.get("coordinates").and_then(polygon_centroid)
        };
        let Some(coordinates) = coordinates else {
            continue;
        };
        let cell = (
            (coordinates.latitude * 6.0).round() as i64,
            (coordinates.longitude * 6.0).round() as i64,
        );
        if !seen_cells.insert(cell) {
            continue;
        }
        let props = feature.get("properties").unwrap_or(&Value::Null);
        let date = to_iso(props.get("date")).or_else(|| to_iso(props.get("updated")));
        let id = props
            .get("id")
            .or_else(|| feature.get("id"))
            .map(value_to_string)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                format!(
                    "{index}-{:.2}-{:.2}",
                    coordinates.latitude, coordinates.longitude
                )
            });
        let raw_title = props
            .get("name")
            .or_else(|| props.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("Frontline sector");
        let label = clean_deepstate_label(raw_title);
        // Many DeepState polygons share the same generic label; append the sector
        // position so each feed row is distinguishable.
        let title = format!(
            "Ukraine Frontline: {label} ({:.2}°N, {:.2}°E)",
            coordinates.latitude, coordinates.longitude
        );
        events.push(
            OmniEvent::new(
                format!("deepstate-{id}"),
                "deepstate",
                title,
                Severity::Major,
                "conflict",
            )
            .coords(Some(coordinates))
            .source_time_or_now(date, ctx.now)
            .meta(json!({
                "sector": label,
                "type": props.get("type"),
                "description": props.get("description"),
                "controlledBy": props.get("controlled_by"),
            })),
        );
    }
    Ok(events)
}

// ---------------------------------------------------------------------------
// Overpass (OSM) + Wikidata SPARQL fallback
// ---------------------------------------------------------------------------

pub const OVERPASS_ENDPOINTS: [&str; 3] = [
    "https://overpass-api.de/api/interpreter",
    "https://overpass.kumi.systems/api/interpreter",
    "https://maps.mail.ru/osm/tools/overpass/api/interpreter",
];

pub fn parse_wkt_point(wkt: &str) -> Option<crate::model::Coordinates> {
    let inner = wkt
        .trim()
        .strip_prefix("Point(")
        .or_else(|| wkt.trim().strip_prefix("POINT("))?
        .strip_suffix(')')?;
    let mut parts = inner.split_whitespace();
    let lon: f64 = parts.next()?.parse().ok()?;
    let lat: f64 = parts.next()?.parse().ok()?;
    valid_coord(lon, lat)
}

async fn wikidata_sparql(ctx: &AdapterCtx, query: &str) -> anyhow::Result<Vec<Value>> {
    let url = format!(
        "https://query.wikidata.org/sparql?query={}",
        urlencoding::encode(query)
    );
    let payload = get_json(
        ctx,
        &url,
        &[("Accept", "application/sparql-results+json")],
        18_000,
    )
    .await?;
    Ok(payload
        .get("results")
        .and_then(|r| r.get("bindings"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

async fn military_bases_wikidata(ctx: &AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let query = r#"SELECT ?item ?itemLabel ?countryLabel ?coord WHERE {
  VALUES ?cls { wd:Q695850 wd:Q245016 }
  ?item wdt:P31 ?cls ; wdt:P625 ?coord .
  OPTIONAL { ?item wdt:P17 ?country . }
  SERVICE wikibase:label { bd:serviceParam wikibase:language "en". }
} LIMIT 120"#;
    let rows = wikidata_sparql(ctx, query).await?;
    let mut events = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for row in rows {
        let Some(wkt) = row.get("coord").and_then(|c| vstr(c, "value")) else {
            continue;
        };
        let Some(coords) = parse_wkt_point(wkt) else {
            continue;
        };
        let uri = row.get("item").and_then(|v| vstr(v, "value")).unwrap_or("");
        let qid = uri.rsplit('/').next().unwrap_or("");
        if qid.is_empty() || !seen.insert(qid.to_string()) {
            continue;
        }
        let label = row
            .get("itemLabel")
            .and_then(|v| vstr(v, "value"))
            .unwrap_or("Military installation");
        if label.starts_with('Q') && label[1..].chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let country = row.get("countryLabel").and_then(|v| vstr(v, "value"));
        events.push(
            OmniEvent::new(
                format!("military-wd-{qid}"),
                "osm-military",
                format!(
                    "{}{}",
                    label,
                    country.map(|c| format!(" ({c})")).unwrap_or_default()
                ),
                Severity::Moderate,
                "military",
            )
            .coords(Some(coords))
            .fetch_time(ctx.now)
            .meta(json!({
                "name": label,
                "country": country,
                "wikidataId": qid,
                "provider": "Wikidata SPARQL (CC0 fallback when Overpass is saturated)",
            })),
        );
    }
    Ok(events)
}

async fn overpass_taiwan_wikidata(ctx: &AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let query = r#"SELECT ?item ?itemLabel ?coord WHERE {
  ?item wdt:P31/wdt:P279* wd:Q159719 ; wdt:P17 wd:Q865 ; wdt:P625 ?coord .
  SERVICE wikibase:label { bd:serviceParam wikibase:language "en". }
} LIMIT 25"#;
    let rows = wikidata_sparql(ctx, query).await?;
    let mut events = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for row in rows {
        let Some(wkt) = row.get("coord").and_then(|c| vstr(c, "value")) else {
            continue;
        };
        let Some(coords) = parse_wkt_point(wkt) else {
            continue;
        };
        let qid = row
            .get("item")
            .and_then(|v| vstr(v, "value"))
            .and_then(|u| u.rsplit('/').next())
            .unwrap_or("");
        if qid.is_empty() || !seen.insert(qid.to_string()) {
            continue;
        }
        let label = row
            .get("itemLabel")
            .and_then(|v| vstr(v, "value"))
            .unwrap_or("Infrastructure facility");
        events.push(
            OmniEvent::new(
                format!("infra-wd-{qid}"),
                "overpass(terramind)",
                format!("[GBA EXPOSURE] {label}"),
                Severity::Moderate,
                "infrastructure",
            )
            .coords(Some(coords))
            .fetch_time(ctx.now)
            .meta(json!({
                "category": "Power Plant",
                "source": "Wikidata SPARQL (CC0 fallback)",
                "wikidataId": qid,
            })),
        );
    }
    Ok(events)
}

const REGIONS: [(&str, &str); 4] = [
    ("europe", "35,-12,60,45"),
    ("mena-africa", "-35,-18,42,65"),
    ("asia-pacific", "5,60,50,180"),
    ("americas", "-56,-170,72,-30"),
];

async fn overpass_query(ctx: &AdapterCtx, query: &str, timeout_ms: u64) -> anyhow::Result<Value> {
    let mut last_error: Option<String> = None;
    for endpoint in OVERPASS_ENDPOINTS {
        match post_form(
            ctx,
            endpoint,
            &[("data", query)],
            &[("Content-Type", "application/x-www-form-urlencoded")],
            timeout_ms,
        )
        .await
        {
            Ok(text) => {
                let payload: Value = match serde_json::from_str(&text) {
                    Ok(v) => v,
                    Err(err) => {
                        last_error = Some(format!("invalid JSON: {err}"));
                        continue;
                    }
                };
                if let Some(remark) = vstr(&payload, "remark") {
                    if remark.contains("timed out") {
                        last_error = Some(remark.to_string());
                        continue;
                    }
                }
                return Ok(payload);
            }
            Err(err) => last_error = Some(err.to_string()),
        }
    }
    Err(anyhow!(
        "Overpass query failed: {}",
        last_error.unwrap_or_else(|| "unknown error".to_string())
    ))
}

pub fn osm_element_coords(element: &Value) -> Option<crate::model::Coordinates> {
    let lat = vnum(element, "lat").or_else(|| element.get("center").and_then(|c| vnum(c, "lat")));
    let lon = vnum(element, "lon").or_else(|| element.get("center").and_then(|c| vnum(c, "lon")));
    coord_from_values(lon, lat)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RegionKind {
    Military,
    Power,
}

async fn fetch_regions(
    ctx: &AdapterCtx,
    tag: &str,
    kind: RegionKind,
    per_region: usize,
    cap: usize,
) -> anyhow::Result<Vec<OmniEvent>> {
    let futures = REGIONS.iter().map(|(name, bbox)| {
        let tag = tag.to_string();
        let name = name.to_string();
        let ctx = ctx.clone();
        async move {
            let query =
                format!("[out:json][timeout:20];nwr[{tag}]({bbox});out center {per_region};");
            let payload = overpass_query(&ctx, &query, 25_000).await?;
            let mut region_events = Vec::new();
            for element in varr(&payload, "elements") {
                let Some(coordinates) = osm_element_coords(element) else {
                    continue;
                };
                let tags = element.get("tags").unwrap_or(&Value::Null);
                let osm_type = vstr(element, "type").unwrap_or("node");
                let char_type = osm_type.chars().next().unwrap_or('n');
                let osm_id = element.get("id").map(value_to_string).unwrap_or_default();
                let (title, metadata, severity, source, event_type) = match kind {
                    RegionKind::Military => (
                        format!(
                            "🏗️ {} ({})",
                            vstr(tags, "name").unwrap_or("Military installation"),
                            vstr(tags, "military_service")
                                .or_else(|| vstr(tags, "military"))
                                .unwrap_or("base")
                        ),
                        json!({
                            "name": tags.get("name"),
                            "type": tags.get("military_service"),
                            "operator": tags.get("operator"),
                            "country": tags.get("addr:country"),
                        }),
                        Severity::Moderate,
                        "osm-military",
                        "military",
                    ),
                    RegionKind::Power => (
                        format!(
                            "⚡ {} ({})",
                            vstr(tags, "name").unwrap_or("Power plant"),
                            vstr(tags, "plant:source")
                                .or_else(|| vstr(tags, "plant:method"))
                                .unwrap_or("generation")
                        ),
                        json!({
                            "sourceType": tags.get("plant:source"),
                            "output": tags.get("plant:output:electricity"),
                            "operator": tags.get("operator"),
                        }),
                        Severity::Minor,
                        "osm-power",
                        "infrastructure",
                    ),
                };
                let mut metadata = metadata;
                if let Some(obj) = metadata.as_object_mut() {
                    obj.insert("osmRegion".to_string(), json!(name));
                    obj.insert("osmType".to_string(), json!(osm_type));
                    obj.insert(
                        "osmId".to_string(),
                        element.get("id").cloned().unwrap_or(Value::Null),
                    );
                }
                region_events.push(
                    OmniEvent::new(
                        format!("{event_type}-osm-{char_type}{osm_id}"),
                        source,
                        title,
                        severity,
                        event_type,
                    )
                    .coords(Some(coordinates))
                    .fetch_time(ctx.now)
                    .meta(metadata),
                );
            }
            region_events.truncate(per_region);
            Ok::<_, anyhow::Error>(region_events)
        }
    });
    let results = join_all(futures).await;
    let total_regions = REGIONS.len();
    let mut events = Vec::new();
    let mut failures = Vec::new();
    for result in results {
        match result {
            Ok(region_events) => events.extend(region_events),
            Err(err) => failures.push(err.to_string()),
        }
    }
    if events.is_empty() && failures.len() == total_regions {
        bail!(
            "Overpass unavailable for all regions: {}",
            failures
                .first()
                .cloned()
                .unwrap_or_else(|| "unknown error".to_string())
        );
    }
    events.truncate(cap);
    Ok(events)
}

pub async fn military_bases(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    match fetch_regions(&ctx, "\"military\"=\"base\"", RegionKind::Military, 40, 150).await {
        Ok(events) if !events.is_empty() => Ok(events),
        Ok(_) | Err(_) => military_bases_wikidata(&ctx).await,
    }
}

pub async fn power_plants(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    if !ctx.cfg.features.overpass_power_plants {
        bail!("Disabled: OSM Overpass global power-plant queries time out on public instances; enable with ENABLE_OVERPASS_POWERPLANTS=true or use a specialized dataset");
    }
    fetch_regions(&ctx, "\"power\"=\"plant\"", RegionKind::Power, 25, 100).await
}

pub async fn overpass(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let query = "[out:json][timeout:15];(nwr[\"power\"=\"plant\"](22.0, 119.0, 25.0, 122.0);nwr[\"military\"=\"base\"](22.0, 119.0, 25.0, 122.0););out center 20;";
    let data = match overpass_query(&ctx, query, 15_000).await {
        Ok(data) => data,
        Err(_) => return overpass_taiwan_wikidata(&ctx).await,
    };
    let mut events = Vec::new();
    for element in varr(&data, "elements") {
        let Some(coordinates) = osm_element_coords(element) else {
            continue;
        };
        let tags = element.get("tags").unwrap_or(&Value::Null);
        let name = vstr(tags, "name").unwrap_or("Unnamed infrastructure");
        let category = if tags.get("power").is_some() {
            "Power Plant"
        } else {
            "Military Installation"
        };
        let osm_type = vstr(element, "type").unwrap_or("node");
        let char_type = osm_type.chars().next().unwrap_or('n');
        let osm_id = element.get("id").map(value_to_string).unwrap_or_default();
        events.push(
            OmniEvent::new(
                format!("infra-{char_type}{osm_id}"),
                "overpass(terramind)",
                format!("[GBA EXPOSURE] {name}"),
                Severity::Moderate,
                "infrastructure",
            )
            .coords(Some(coordinates))
            .fetch_time(ctx.now)
            .meta(json!({
                "category": category,
                "source": vstr(tags, "source").unwrap_or("OpenStreetMap"),
                "operator": vstr(tags, "operator").unwrap_or("Unknown"),
            })),
        );
    }
    Ok(events)
}

// ---------------------------------------------------------------------------
// PeeringDB data centers
// ---------------------------------------------------------------------------

pub async fn datacenters(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let mut payload: Option<Value> = None;
    let mut last_error: Option<String> = None;
    for attempt in 0..3u64 {
        match get_json(
            &ctx,
            "https://www.peeringdb.com/api/fac?limit=250",
            &[("Accept", "application/json")],
            20_000,
        )
        .await
        {
            Ok(value) => {
                payload = Some(value);
                break;
            }
            Err(err) => {
                last_error = Some(err.to_string());
                if attempt < 2 {
                    tokio::time::sleep(Duration::from_millis(5000 * (attempt + 1))).await;
                }
            }
        }
    }
    let Some(payload) = payload else {
        bail!(
            "PeeringDB request failed: {}",
            last_error.unwrap_or_else(|| "unknown error".to_string())
        );
    };
    let mut events = Vec::new();
    for fac in varr(&payload, "data") {
        let Some(coordinates) = coord_from_values(vnum(fac, "longitude"), vnum(fac, "latitude"))
        else {
            continue;
        };
        if coordinates.longitude == 0.0 && coordinates.latitude == 0.0 {
            continue;
        }
        let id = fac.get("id").map(value_to_string).unwrap_or_default();
        events.push(
            OmniEvent::new(
                format!("dc-peeringdb-{id}"),
                "peeringdb",
                format!(
                    "🖥️ {} ({})",
                    vstr(fac, "name").unwrap_or("Data center"),
                    vstr(fac, "org_name").unwrap_or("Operator")
                ),
                Severity::Minor,
                "infrastructure",
            )
            .coords(Some(coordinates))
            .fetch_time(ctx.now)
            .meta(json!({
                "operator": fac.get("org_name"),
                "city": fac.get("city"),
                "country": fac.get("country"),
                "networks": fac.get("net_count"),
                "ixs": fac.get("ix_count"),
            })),
        );
        if events.len() >= 150 {
            break;
        }
    }
    Ok(events)
}

// ---------------------------------------------------------------------------
// Traffic cameras (TfL / NYC DOT / Singapore LTA)
// ---------------------------------------------------------------------------

async fn fetch_tfl_cameras(ctx: &AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let data = get_json(ctx, "https://api.tfl.gov.uk/Place/Type/JamCam", &[], 10_000).await?;
    let cams = data
        .as_array()
        .ok_or_else(|| anyhow!("TfL returned unexpected payload"))?;
    let mut events = Vec::new();
    for cam in cams.iter().take(30) {
        let Some(coordinates) = coord_from_values(vnum(cam, "lon"), vnum(cam, "lat")) else {
            continue;
        };
        let id = cam.get("id").map(value_to_string).unwrap_or_default();
        let image_url = cam
            .get("additionalProperties")
            .and_then(Value::as_array)
            .and_then(|props| props.iter().find(|p| vstr(p, "key") == Some("imageUrl")))
            .and_then(|p| vstr(p, "value"));
        events.push(
            OmniEvent::new(
                format!("cctv-tfl-{id}"),
                "tfl-jamcam",
                format!("📷 TfL: {}", vstr(cam, "commonName").unwrap_or("Camera")),
                Severity::Minor,
                "infrastructure",
            )
            .coords(Some(coordinates))
            .fetch_time(ctx.now)
            .meta(json!({
                "provider": "Transport for London",
                "type": "Traffic Camera",
                "url": image_url,
            })),
        );
    }
    Ok(events)
}

async fn fetch_nyc_cameras(ctx: &AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let data = get_json(ctx, "https://webcams.nyctmc.org/api/cameras/", &[], 10_000).await?;
    let cameras = if data.is_array() {
        as_array(&data)
    } else {
        varr(&data, "cameras")
    };
    let mut events = Vec::new();
    for cam in cameras.iter().take(25) {
        let Some(coordinates) = coord_from_values(vnum(cam, "longitude"), vnum(cam, "latitude"))
        else {
            continue;
        };
        let id = cam
            .get("id")
            .or_else(|| cam.get("cameraID"))
            .map(value_to_string)
            .unwrap_or_default();
        events.push(
            OmniEvent::new(
                format!("cctv-nyc-{id}"),
                "nyc-dot",
                format!(
                    "📷 NYC: {}",
                    vstr(cam, "name")
                        .or_else(|| vstr(cam, "cameraName"))
                        .unwrap_or("Camera")
                ),
                Severity::Minor,
                "infrastructure",
            )
            .coords(Some(coordinates))
            .fetch_time(ctx.now)
            .meta(json!({
                "provider": "NYC DOT",
                "type": "Traffic Camera",
                "url": cam.get("videoUrl").or_else(|| cam.get("imageUrl")),
            })),
        );
    }
    Ok(events)
}

async fn fetch_sg_cameras(ctx: &AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let data = get_json(
        ctx,
        "https://api.data.gov.sg/v1/transport/traffic-images",
        &[],
        10_000,
    )
    .await?;
    let cameras = data
        .get("items")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .and_then(|item| item.get("cameras"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut events = Vec::new();
    for cam in cameras.iter().take(20) {
        let Some(coordinates) = cam
            .get("location")
            .and_then(|l| coord_from_values(vnum(l, "longitude"), vnum(l, "latitude")))
        else {
            continue;
        };
        let id = vstr(cam, "camera_id").unwrap_or("unknown");
        let timestamp = to_iso(cam.get("timestamp"));
        events.push(
            OmniEvent::new(
                format!("cctv-sg-{id}"),
                "sg-lta",
                format!("📷 Singapore: Camera {id}"),
                Severity::Minor,
                "infrastructure",
            )
            .coords(Some(coordinates))
            .source_time_or_now(timestamp, ctx.now)
            .meta(json!({
                "provider": "Singapore LTA",
                "type": "Traffic Camera",
                "imageUrl": cam.get("image"),
            })),
        );
    }
    Ok(events)
}

pub async fn cctv(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let (tfl, nyc, sg) = tokio::join!(
        fetch_tfl_cameras(&ctx),
        fetch_nyc_cameras(&ctx),
        fetch_sg_cameras(&ctx)
    );
    let mut events = Vec::new();
    let mut failures = Vec::new();
    for result in [tfl, nyc, sg] {
        match result {
            Ok(mut list) => events.append(&mut list),
            Err(err) => failures.push(err.to_string()),
        }
    }
    if events.is_empty() && !failures.is_empty() {
        bail!("All camera providers failed: {}", failures.join("; "));
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn gdelt_dates() {
        assert_eq!(
            parse_gdelt_date(Some(&json!("20260927T101500Z"))).as_deref(),
            Some("2026-09-27T10:15:00.000Z")
        );
        assert_eq!(
            parse_gdelt_date(Some(&json!("2026-09-27T10:15:00Z"))).as_deref(),
            Some("2026-09-27T10:15:00.000Z")
        );
        assert_eq!(parse_gdelt_date(Some(&json!("nonsense"))), None);
        assert_eq!(parse_gdelt_date(None), None);
    }

    #[test]
    fn gdelt_articles_require_title_and_url() {
        let payload = json!({"articles":[
            {"title":"One","url":"https://example.test/1","seendate":"20260927T101500Z","domain":"example.test"},
            {"title":"","url":"https://example.test/2"},
            {"title":"Three","url":""}
        ]});
        let events = normalize_gdelt_articles(&payload, Utc::now());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].source, "gdelt");
        assert!(events[0].coordinates.is_none());
    }

    #[test]
    fn osm_coords_accept_center_objects() {
        let element = json!({"type":"way","id":42,"center":{"lat":10.0,"lon":20.0}});
        let coords = osm_element_coords(&element).unwrap();
        assert_eq!(coords.latitude, 10.0);
        assert_eq!(coords.longitude, 20.0);
        assert!(osm_element_coords(&json!({"lat":"x","lon":1})).is_none());
    }

    #[test]
    fn wikidata_wkt_point_parses_lon_lat() {
        let c = parse_wkt_point("Point(-79.9125 44.271666666)").unwrap();
        assert!((c.longitude - (-79.9125)).abs() < 1e-6);
        assert!((c.latitude - 44.271666666).abs() < 1e-6);
        assert!(parse_wkt_point("bad").is_none());
    }

    #[test]
    fn gdelt_export_filters_conflict_codes_dates_and_dedupes() {
        let now = DateTime::parse_from_rfc3339("2027-01-01T20:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let make_row = |id: &str, sqldate: &str, a1: &str, a2: &str, code: &str, root: &str, mentions: &str, loc: &str, lat: &str, lon: &str, added: &str, url: &str| {
            let mut cols = vec![""; 61];
            cols[0] = id;
            cols[1] = sqldate;
            cols[6] = a1;
            cols[16] = a2;
            cols[26] = code;
            cols[28] = root;
            cols[31] = mentions;
            cols[52] = loc;
            cols[56] = lat;
            cols[57] = lon;
            cols[59] = added;
            cols[60] = url;
            cols.join("\t")
        };
        let tsv = [
            // Root 19 valid, duplicated URL with higher mentions kept
            make_row("1", "20270101", "REBELS", "ARMY", "195", "19", "4", "Red Sea", "19.0", "39.5", "20270101200000", "https://example.test/a"),
            make_row("2", "20270101", "REBELS", "FORCES", "190", "19", "12", "Red Sea", "19.0", "39.5", "20270101200000", "https://example.test/a"),
            // Root 17 ignored (coerce/arrest noise)
            make_row("3", "20270101", "POLICE", "BANK", "173", "17", "20", "Dublin", "53.0", "-8.0", "20270101200000", "https://example.test/b"),
            // Stale SQLDATE ignored
            make_row("4", "20151112", "ARMY", "", "193", "19", "9", "Australia", "-25.0", "135.0", "20270101200000", "https://example.test/c"),
            // Root 20 kept as critical
            make_row("5", "20261231", "MILITIA", "", "200", "20", "3", "Khartoum", "15.5", "32.5", "20270101194500", "https://example.test/d"),
        ].join("\n");
        let events = parse_gdelt_export_csv(&tsv, now);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].severity, Severity::Major);
        assert!(events[0].title.contains("REBELS / FORCES"));
        assert_eq!(events[0].coordinates.as_ref().unwrap().latitude, 19.0);
        assert_eq!(events[1].severity, Severity::Critical);
        assert!(events[1].title.contains("Mass violence"));
    }

    #[test]
    fn gdelt_lastupdate_rewrites_to_https_and_checks_host() {
        let txt = "32224 hash http://data.gdeltproject.org/gdeltv2/20270101200000.export.CSV.zip\n";
        assert_eq!(
            parse_gdelt_export_url(txt).unwrap(),
            "https://data.gdeltproject.org/gdeltv2/20270101200000.export.CSV.zip"
        );
        let bad = "1 hash http://evil.example/a.export.CSV.zip\n";
        assert!(parse_gdelt_export_url(bad).is_err());
    }

    #[test]
    fn gdelt_zip_extractor_handles_deflate() {
        use flate2::write::DeflateEncoder;
        use flate2::Compression;
        use std::io::Write;
        let payload = b"hello gdelt tsv";
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
        enc.write_all(payload).unwrap();
        let compressed = enc.finish().unwrap();
        let name = b"test.CSV";
        let mut zip = Vec::new();
        zip.extend_from_slice(b"PK\x03\x04");
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&8u16.to_le_bytes());
        zip.extend_from_slice(&[0u8; 8]);
        zip.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(name);
        zip.extend_from_slice(&compressed);
        assert_eq!(extract_first_zip_entry(&zip, 1024).unwrap(), payload);
        assert!(extract_first_zip_entry(&zip, 4).is_err());
    }

    #[test]
    fn deepstate_label_cleans_bilingual_unknown() {
        assert_eq!(
            clean_deepstate_label("Статус невідомий /// Unknown status /// geoJSON.status.unknown"),
            "Contested / unconfirmed sector"
        );
        assert_eq!(
            clean_deepstate_label("Покровськ /// Pokrovsk sector"),
            "Pokrovsk sector"
        );
    }
}
