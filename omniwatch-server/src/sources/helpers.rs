//! Shared adapter helpers: time normalization, hashing, geometry and HTTP.

use super::AdapterCtx;
use crate::model::{iso, Coordinates};
use anyhow::{anyhow, bail};
use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeZone, Utc};
use serde_json::Value;
use sha1::{Digest, Sha1};
use std::time::Duration;

pub const USER_AGENT: &str = "OmniWatch/3.0 (+https://github.com/masood1996-geo/OmniWatch)";

pub fn hash_id(parts: &[&str]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(parts.join("|").as_bytes());
    hex::encode(hasher.finalize())[..16].to_string()
}

pub fn clamp01(value: f64) -> f64 {
    value.clamp(0.0, 1.0)
}

pub fn comma(n: u64) -> String {
    let raw = n.to_string();
    let mut out = String::with_capacity(raw.len() + raw.len() / 3);
    for (i, ch) in raw.chars().enumerate() {
        if i > 0 && (raw.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Lenient numeric coercion: numbers and numeric strings only. `null`/booleans/objects stay None
/// (the TypeScript code accidentally coerced `null` to `0`).
pub fn as_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|v| v.is_finite()),
        _ => None,
    }
}

pub fn vstr<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

pub fn vnum(value: &Value, key: &str) -> Option<f64> {
    value.get(key).and_then(as_f64)
}

pub fn varr<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

pub fn as_array(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or(&[])
}

pub fn parse_time_str(input: &str) -> Option<String> {
    let s = input.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(iso(dt.with_timezone(&Utc)));
    }
    if let Ok(dt) = DateTime::parse_from_rfc2822(s) {
        return Some(iso(dt.with_timezone(&Utc)));
    }
    // Go's time.String() form used by AISStream: "2026-12-18 16:43:25.0825 +0000 UTC".
    let go_trimmed = s.strip_suffix(" UTC").unwrap_or(s);
    if let Ok(dt) = DateTime::parse_from_str(go_trimmed, "%Y-%m-%d %H:%M:%S%.f %z") {
        return Some(iso(dt.with_timezone(&Utc)));
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f%z", "%Y-%m-%d %H:%M:%S%z"] {
        if let Ok(dt) = DateTime::parse_from_str(s, fmt) {
            return Some(iso(dt.with_timezone(&Utc)));
        }
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(iso(Utc.from_utc_datetime(&naive)));
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Some(iso(Utc.from_utc_datetime(&date.and_hms_opt(0, 0, 0)?)));
    }
    // Compact form sometimes used in feeds: 20260927T101500Z
    if let Ok(naive) = NaiveDateTime::parse_from_str(s, "%Y%m%dT%H%M%S") {
        return Some(iso(Utc.from_utc_datetime(&naive)));
    }
    None
}

pub fn parse_time_num(value: f64) -> Option<String> {
    if !value.is_finite() {
        return None;
    }
    let ms = if value > 1e12 {
        value as i64
    } else {
        (value * 1000.0) as i64
    };
    DateTime::<Utc>::from_timestamp_millis(ms).map(iso)
}

/// Convert a provider timestamp (ISO string or epoch number) to UTC ISO.
pub fn to_iso(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::Number(n)) => n.as_f64().and_then(parse_time_num),
        Some(Value::String(s)) => parse_time_str(s),
        _ => None,
    }
}

pub fn valid_coord(longitude: f64, latitude: f64) -> Option<Coordinates> {
    if !longitude.is_finite() || !latitude.is_finite() {
        return None;
    }
    if !(-180.0..=180.0).contains(&longitude) || !(-90.0..=90.0).contains(&latitude) {
        return None;
    }
    Some(Coordinates {
        longitude,
        latitude,
    })
}

pub fn coord_from_values(longitude: Option<f64>, latitude: Option<f64>) -> Option<Coordinates> {
    valid_coord(longitude?, latitude?)
}

fn ring_centroid(ring: &[Value]) -> Option<Coordinates> {
    if ring.is_empty() {
        return None;
    }
    let mut points = ring;
    if ring.len() > 1 {
        let first = ring.first()?.as_array()?;
        let last = ring.last()?.as_array()?;
        if first.len() >= 2 && last.len() >= 2 && first[0] == last[0] && first[1] == last[1] {
            points = &ring[..ring.len() - 1];
        }
    }
    let mut sum_lon = 0.0;
    let mut sum_lat = 0.0;
    let mut n = 0u32;
    for point in points {
        let pair = match point.as_array() {
            Some(p) if p.len() >= 2 => p,
            _ => continue,
        };
        let (Some(lon), Some(lat)) = (as_f64(&pair[0]), as_f64(&pair[1])) else {
            continue;
        };
        if !lon.is_finite() || !lat.is_finite() {
            continue;
        }
        sum_lon += lon;
        sum_lat += lat;
        n += 1;
    }
    if n == 0 {
        return None;
    }
    valid_coord(sum_lon / n as f64, sum_lat / n as f64)
}

/// Centroid of the first ring of a GeoJSON Polygon/MultiPolygon coordinate structure.
pub fn polygon_centroid(value: &Value) -> Option<Coordinates> {
    let mut ring = value;
    loop {
        let arr = ring.as_array()?;
        let first = arr.first()?;
        if first.is_number() {
            return ring_centroid(arr);
        }
        let first_inner = first.as_array()?;
        if first_inner.first().map(|v| v.is_number()).unwrap_or(false) {
            return ring_centroid(arr);
        }
        ring = first;
    }
}

pub fn host_of(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_string()))
        .unwrap_or_else(|| "unknown-host".to_string())
}

async fn send(
    _http: &reqwest::Client,
    request: reqwest::RequestBuilder,
    url: &str,
    timeout_ms: u64,
) -> anyhow::Result<reqwest::Response> {
    let host = host_of(url);
    let res = request
        .timeout(Duration::from_millis(timeout_ms))
        .send()
        .await
        // Never surface the URL: several providers take API keys in the query string.
        .map_err(|e| anyhow!("request to {host} failed: {}", e.without_url()))?;
    if !res.status().is_success() {
        bail!("HTTP {} for {host}", res.status().as_u16());
    }
    Ok(res)
}

pub async fn get_text(
    ctx: &AdapterCtx,
    url: &str,
    headers: &[(&str, &str)],
    timeout_ms: u64,
) -> anyhow::Result<String> {
    get_text_with(&ctx.http, url, headers, timeout_ms).await
}

pub async fn get_text_with(
    http: &reqwest::Client,
    url: &str,
    headers: &[(&str, &str)],
    timeout_ms: u64,
) -> anyhow::Result<String> {
    let mut request = http.get(url);
    for (k, v) in headers {
        request = request.header(*k, *v);
    }
    let res = send(http, request, url, timeout_ms).await?;
    let host = host_of(url);
    res.text()
        .await
        .map_err(|e| anyhow!("reading {host} response failed: {}", e.without_url()))
}

pub async fn get_bytes(
    ctx: &AdapterCtx,
    url: &str,
    headers: &[(&str, &str)],
    timeout_ms: u64,
) -> anyhow::Result<Vec<u8>> {
    let mut request = ctx.http.get(url);
    for (k, v) in headers {
        request = request.header(*k, *v);
    }
    let res = send(&ctx.http, request, url, timeout_ms).await?;
    let host = host_of(url);
    res.bytes()
        .await
        .map(|b| b.to_vec())
        .map_err(|e| anyhow!("reading {host} response failed: {}", e.without_url()))
}

pub async fn get_json(
    ctx: &AdapterCtx,
    url: &str,
    headers: &[(&str, &str)],
    timeout_ms: u64,
) -> anyhow::Result<Value> {
    get_json_with(&ctx.http, url, headers, timeout_ms).await
}

pub async fn get_json_with(
    http: &reqwest::Client,
    url: &str,
    headers: &[(&str, &str)],
    timeout_ms: u64,
) -> anyhow::Result<Value> {
    let text = get_text_with(http, url, headers, timeout_ms).await?;
    serde_json::from_str(&text).map_err(|e| anyhow!("invalid JSON from {}: {e}", host_of(url)))
}

pub async fn post_json(
    ctx: &AdapterCtx,
    url: &str,
    body: &Value,
    headers: &[(&str, &str)],
    timeout_ms: u64,
) -> anyhow::Result<Value> {
    let text = post_json_text(&ctx.http, url, body, headers, timeout_ms).await?;
    serde_json::from_str(&text).map_err(|e| anyhow!("invalid JSON from {}: {e}", host_of(url)))
}

pub async fn post_json_text(
    http: &reqwest::Client,
    url: &str,
    body: &Value,
    headers: &[(&str, &str)],
    timeout_ms: u64,
) -> anyhow::Result<String> {
    let mut request = http.post(url).json(body);
    for (k, v) in headers {
        request = request.header(*k, *v);
    }
    let res = send(http, request, url, timeout_ms).await?;
    res.text().await.map_err(|e| {
        anyhow!(
            "reading {} response failed: {}",
            host_of(url),
            e.without_url()
        )
    })
}

pub async fn post_form(
    ctx: &AdapterCtx,
    url: &str,
    form: &[(&str, &str)],
    headers: &[(&str, &str)],
    timeout_ms: u64,
) -> anyhow::Result<String> {
    post_form_with(&ctx.http, url, form, headers, timeout_ms).await
}

pub async fn post_form_with(
    http: &reqwest::Client,
    url: &str,
    form: &[(&str, &str)],
    headers: &[(&str, &str)],
    timeout_ms: u64,
) -> anyhow::Result<String> {
    let mut request = http.post(url).form(form);
    for (k, v) in headers {
        request = request.header(*k, *v);
    }
    let res = send(http, request, url, timeout_ms).await?;
    let host = host_of(url);
    res.text()
        .await
        .map_err(|e| anyhow!("reading {host} response failed: {}", e.without_url()))
}

pub fn value_to_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Percent-encode a value for use in a URL path segment.
pub fn path_encode(value: &str) -> String {
    urlencoding::encode(value).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_go_time_string_from_aisstream() {
        assert_eq!(
            parse_time_str("2026-12-18 16:43:25.082582907 +0000 UTC").as_deref(),
            Some("2026-12-18T16:43:25.082Z")
        );
    }
    use serde_json::json;

    #[test]
    fn time_parsing_handles_common_feed_formats() {
        assert_eq!(
            parse_time_str("2026-09-27T10:57:07.641Z").as_deref(),
            Some("2026-09-27T10:57:07.641Z")
        );
        assert_eq!(
            parse_time_str("Sun, 27 Sep 2026 10:57:07 GMT").as_deref(),
            Some("2026-09-27T10:57:07.000Z")
        );
        assert_eq!(
            parse_time_str("2026-09-27T10:57:07+02:00").as_deref(),
            Some("2026-09-27T08:57:07.000Z")
        );
        assert_eq!(
            parse_time_str("2026-09-27").as_deref(),
            Some("2026-09-27T00:00:00.000Z")
        );
        assert_eq!(parse_time_str("not a date"), None);
        assert_eq!(
            parse_time_num(1_790_000_000.0).as_deref(),
            Some("2026-09-21T14:13:20.000Z")
        );
        assert_eq!(
            to_iso(Some(&json!(1_790_000_000_000i64))).as_deref(),
            Some("2026-09-21T14:13:20.000Z")
        );
        assert_eq!(
            to_iso(Some(&json!("2026-09-27T10:57:07Z"))).as_deref(),
            Some("2026-09-27T10:57:07.000Z")
        );
        assert_eq!(to_iso(None), None);
    }

    #[test]
    fn numeric_coercion_does_not_invent_zero() {
        assert_eq!(as_f64(&json!(null)), None);
        assert_eq!(as_f64(&json!("12.5")), Some(12.5));
        assert_eq!(as_f64(&json!(true)), None);
    }

    #[test]
    fn geometry_helpers() {
        assert_eq!(valid_coord(0.0, 0.0).unwrap().latitude, 0.0);
        assert!(valid_coord(181.0, 0.0).is_none());
        assert!(valid_coord(f64::NAN, 0.0).is_none());
        let polygon = json!([[[0.0, 0.0], [2.0, 0.0], [2.0, 2.0], [0.0, 2.0], [0.0, 0.0]]]);
        let c = polygon_centroid(&polygon).unwrap();
        assert!((c.longitude - 1.0).abs() < 1e-9);
        assert!((c.latitude - 1.0).abs() < 1e-9);
        let multi = json!([[[[10.0, 10.0], [12.0, 10.0], [12.0, 12.0]]]]);
        let c = polygon_centroid(&multi).unwrap();
        assert!((c.longitude - 11.333333).abs() < 1e-3);
    }

    #[test]
    fn hash_is_stable_and_short() {
        let h = hash_id(&["a", "b"]);
        assert_eq!(h.len(), 16);
        assert_eq!(h, hash_id(&["a", "b"]));
        assert_ne!(h, hash_id(&["a", "c"]));
    }

    #[test]
    fn comma_formats() {
        assert_eq!(comma(999), "999");
        assert_eq!(comma(1234567), "1,234,567");
    }
}
