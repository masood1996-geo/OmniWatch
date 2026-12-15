//! Cyber, health, humanitarian, social, news, SIGINT and outage adapters.

use super::helpers::*;
use super::AdapterCtx;
use crate::config::Config;
use crate::live::SharedClients;
use crate::model::{Coordinates, OmniEvent, Severity};
use anyhow::{anyhow, bail};
use base64::Engine;
use chrono::Utc;
use futures_util::future::join_all;
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;

fn truncate_chars(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

// ---------------------------------------------------------------------------
// OAuth tokens (Reddit, ACLED) cached on SharedClients
// ---------------------------------------------------------------------------

impl SharedClients {
    async fn reddit_token(&self, cfg: &Config, timeout_ms: u64) -> anyhow::Result<String> {
        let now_ms = Utc::now().timestamp_millis();
        {
            let cache = self.reddit_token.lock().expect("reddit token lock");
            if let Some((token, expires_at)) = cache.as_ref() {
                if now_ms < *expires_at - 30_000 {
                    return Ok(token.clone());
                }
            }
        }
        let basic = base64::engine::general_purpose::STANDARD.encode(format!(
            "{}:{}",
            cfg.keys.reddit_client_id, cfg.keys.reddit_client_secret
        ));
        let auth = format!("Basic {basic}");
        let body = post_form_with(
            &self.http,
            "https://www.reddit.com/api/v1/access_token",
            &[("grant_type", "client_credentials")],
            &[
                ("Authorization", auth.as_str()),
                ("Content-Type", "application/x-www-form-urlencoded"),
            ],
            timeout_ms,
        )
        .await?;
        let data: Value = serde_json::from_str(&body)
            .map_err(|e| anyhow!("invalid Reddit token response: {e}"))?;
        let token = vstr(&data, "access_token")
            .ok_or_else(|| anyhow!("Reddit token response missing access_token"))?
            .to_string();
        let expires_in = vnum(&data, "expires_in").unwrap_or(3600.0);
        let mut cache = self.reddit_token.lock().expect("reddit token lock");
        *cache = Some((token.clone(), now_ms + (expires_in * 1000.0) as i64));
        Ok(token)
    }

    async fn acled_token(&self, cfg: &Config, timeout_ms: u64) -> anyhow::Result<String> {
        let now_ms = Utc::now().timestamp_millis();
        {
            let cache = self.acled_token.lock().expect("acled token lock");
            if let Some((token, expires_at)) = cache.as_ref() {
                if now_ms < *expires_at - 30_000 {
                    return Ok(token.clone());
                }
            }
        }
        let body = post_form_with(
            &self.http,
            "https://acleddata.com/oauth/token",
            &[
                ("client_id", "acled"),
                ("grant_type", "password"),
                ("username", cfg.keys.acled_email.as_str()),
                ("password", cfg.keys.acled.as_str()),
            ],
            &[("Content-Type", "application/x-www-form-urlencoded")],
            timeout_ms,
        )
        .await?;
        let data: Value = serde_json::from_str(&body)
            .map_err(|e| anyhow!("invalid ACLED token response: {e}"))?;
        let token = vstr(&data, "access_token")
            .ok_or_else(|| anyhow!("ACLED token response missing access_token"))?
            .to_string();
        let expires_in = vnum(&data, "expires_in").unwrap_or(86_400.0);
        let mut cache = self.acled_token.lock().expect("acled token lock");
        *cache = Some((token.clone(), now_ms + (expires_in * 1000.0) as i64));
        Ok(token)
    }
}

// ---------------------------------------------------------------------------
// ACLED
// ---------------------------------------------------------------------------

pub async fn acled(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    if ctx.cfg.keys.acled.is_empty() || ctx.cfg.keys.acled_email.is_empty() {
        bail!("ACLED_API_KEY / ACLED_EMAIL not set");
    }
    let token = ctx.clients.acled_token(&ctx.cfg, 15_000).await?;
    let bearer = format!("Bearer {token}");
    let url = "https://acleddata.com/api/acled/read?limit=20&fields=event_id|event_date|event_type|sub_event_type|country|latitude|longitude|fatalities|notes";
    let data = get_json(&ctx, url, &[("Authorization", bearer.as_str())], 20_000).await?;
    let mut events = Vec::new();
    for row in varr(&data, "data") {
        let date = to_iso(row.get("event_date"));
        let fatalities = vnum(row, "fatalities");
        let severity = match fatalities {
            Some(f) if f >= 10.0 => Severity::Critical,
            Some(f) if f > 0.0 => Severity::Major,
            _ => Severity::Moderate,
        };
        let country = vstr(row, "country").unwrap_or("Unknown");
        let event_type = vstr(row, "event_type").unwrap_or("Event");
        let sub = vstr(row, "sub_event_type")
            .map(|s| format!(" / {s}"))
            .unwrap_or_default();
        let fatalities_label = fatalities
            .map(|f| format!("{f}"))
            .unwrap_or_else(|| "n/a".to_string());
        let id = vstr(row, "event_id")
            .map(|s| s.to_string())
            .or_else(|| {
                row.get("event_id")
                    .filter(|v| !v.is_null())
                    .map(value_to_string)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| {
                hash_id(&[
                    vstr(row, "event_date").unwrap_or(""),
                    country,
                    vstr(row, "notes").unwrap_or(""),
                ])
            });
        let coordinates = coord_from_values(vnum(row, "longitude"), vnum(row, "latitude"));
        events.push(
            OmniEvent::new(
                format!("acled-{id}"),
                "acled",
                format!("⚔️ {country}: {event_type}{sub} (fatalities: {fatalities_label})"),
                severity,
                "conflict",
            )
            .coords(coordinates)
            .source_time_or_now(date, ctx.now)
            .meta(json!({
                "eventType": row.get("event_type"),
                "subEventType": row.get("sub_event_type"),
                "fatalities": row.get("fatalities"),
                "country": row.get("country"),
                "source": "ACLED API",
            })),
        );
    }
    Ok(events)
}

// ---------------------------------------------------------------------------
// Polymarket
// ---------------------------------------------------------------------------

pub async fn polymarket(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let data = get_json(
        &ctx,
        "https://gamma-api.polymarket.com/markets?active=true&closed=false&limit=20&order=volume24hr&ascending=false",
        &[("Accept", "application/json")],
        15_000,
    )
    .await?;
    let markets = if data.is_array() {
        as_array(&data)
    } else {
        varr(&data, "data")
    };
    let mut events = Vec::new();
    for market in markets.iter().take(20) {
        let question = vstr(market, "question").unwrap_or("").trim();
        let id = market
            .get("conditionId")
            .or_else(|| market.get("id"))
            .map(value_to_string)
            .filter(|s| !s.is_empty());
        let (Some(id), false) = (id, question.is_empty()) else {
            continue;
        };
        let probability = market
            .get("outcomePrices")
            .and_then(|prices| {
                if let Some(text) = prices.as_str() {
                    serde_json::from_str::<Value>(text).ok()
                } else {
                    Some(prices.clone())
                }
            })
            .and_then(|prices| prices.as_array().and_then(|a| a.first()).and_then(as_f64));
        let prob_pct = probability
            .filter(|p| p.is_finite())
            .map(|p| format!("{:.0}%", p * 100.0))
            .unwrap_or_else(|| "n/a".to_string());
        let end_date = to_iso(market.get("endDate").or_else(|| market.get("end_date_iso")));
        events.push(
            OmniEvent::new(
                format!("poly-{id}"),
                "polymarket",
                format!("📊 {question} ({prob_pct})"),
                if probability.map(|p| p > 0.7).unwrap_or(false) {
                    Severity::Major
                } else {
                    Severity::Minor
                },
                "economics",
            )
            .fetch_time(ctx.now)
            .meta(json!({
                "probability": prob_pct,
                "volume24hr": market.get("volume24hr"),
                "liquidity": market.get("liquidity"),
                "endDate": end_date,
                "url": vstr(market, "slug").map(|s| format!("https://polymarket.com/event/{s}")),
                "note": "No map marker: prediction markets are not geolocated",
            })),
        );
    }
    Ok(events)
}

// ---------------------------------------------------------------------------
// CISA KEV
// ---------------------------------------------------------------------------

pub async fn cisa_kev(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let data = get_json(
        &ctx,
        "https://www.cisa.gov/sites/default/files/feeds/known_exploited_vulnerabilities.json",
        &[],
        15_000,
    )
    .await?;
    let mut events = Vec::new();
    for v in varr(&data, "vulnerabilities").iter().take(15) {
        let added = to_iso(v.get("dateAdded"));
        let cve = vstr(v, "cveID").unwrap_or("CVE-unknown");
        events.push(
            OmniEvent::new(
                format!("cisa-{cve}"),
                "cisa-kev",
                format!(
                    "🛡️ {cve}: {}",
                    vstr(v, "vulnerabilityName").unwrap_or("Vulnerability")
                ),
                Severity::Major,
                "cyber",
            )
            .coords(Some(Coordinates {
                longitude: -77.04,
                latitude: 38.90,
            }))
            .source_time_or_now(added, ctx.now)
            .meta(json!({
                "vendor": v.get("vendorProject"),
                "product": v.get("product"),
                "action": v.get("requiredAction"),
                "dueDate": v.get("dueDate"),
                "notes": v.get("notes"),
                "catalogVersion": data.get("catalogVersion"),
                "released": data.get("dateReleased"),
                "venueNote": "Marker at Washington DC (issuing agency)",
            })),
        );
    }
    Ok(events)
}

// ---------------------------------------------------------------------------
// Cloudflare Radar
// ---------------------------------------------------------------------------

pub async fn cloudflare_radar(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let key = ctx.cfg.keys.cloudflare.clone();
    if key.is_empty() {
        bail!("CLOUDFLARE_API_TOKEN not set");
    }
    let bearer = format!("Bearer {key}");
    let data = get_json(
        &ctx,
        "https://api.cloudflare.com/client/v4/radar/annotations/outages?limit=10&dateRange=7d",
        &[("Authorization", bearer.as_str())],
        20_000,
    )
    .await?;
    let annotations = data
        .get("result")
        .and_then(|r| r.get("annotations"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let severity_re = Regex::new(r"(?i)major|nationwide|total").expect("regex");
    let mut events = Vec::new();
    for annotation in annotations {
        let date = to_iso(annotation.get("startDate"));
        let id = annotation
            .get("id")
            .map(value_to_string)
            .unwrap_or_default();
        let description = vstr(annotation, "description").unwrap_or("");
        let locations = annotation
            .get("locations")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(|v| v.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let label = if !description.is_empty() {
            description.to_string()
        } else if !locations.is_empty() {
            locations.clone()
        } else {
            "outage".to_string()
        };
        events.push(
            OmniEvent::new(
                format!("cf-radar-{id}"),
                "cloudflare-radar",
                format!("🌐 Internet outage annotation: {label}"),
                if severity_re.is_match(description) {
                    Severity::Major
                } else {
                    Severity::Moderate
                },
                "infrastructure",
            )
            .source_time_or_now(date, ctx.now)
            .meta(json!({
                "locations": annotation.get("locations"),
                "asns": annotation.get("asns"),
                "outageType": annotation.get("outageType"),
                "source": "Cloudflare Radar API",
            })),
        );
    }
    Ok(events)
}

// ---------------------------------------------------------------------------
// IODA
// ---------------------------------------------------------------------------

fn country_centroid(code: &str) -> Option<(f64, f64)> {
    Some(match code {
        "US" => (-98.58, 39.83),
        "CN" => (104.19, 35.86),
        "RU" => (105.32, 61.52),
        "IN" => (78.96, 20.59),
        "BR" => (-51.93, -14.24),
        "IR" => (53.69, 32.43),
        "PK" => (69.35, 30.38),
        "NG" => (8.68, 9.08),
        "BD" => (90.36, 23.68),
        "MX" => (-102.55, 23.63),
        "EG" => (30.80, 26.82),
        "TR" => (35.24, 38.96),
        "UA" => (31.17, 48.38),
        "SY" => (38.99, 34.80),
        "IQ" => (43.68, 33.22),
        "SD" => (30.22, 12.86),
        "MM" => (95.96, 21.91),
        "AF" => (67.71, 33.94),
        "VE" => (-66.59, 6.42),
        "CU" => (-77.78, 21.52),
        _ => return None,
    })
}

pub fn outage_score_to_severity(score: f64, duration_seconds: f64) -> Severity {
    if score > 100_000.0 || duration_seconds > 21_600.0 {
        Severity::Critical
    } else if score > 10_000.0 || duration_seconds > 3_600.0 {
        Severity::Major
    } else if score > 1_000.0 {
        Severity::Moderate
    } else {
        Severity::Minor
    }
}

pub async fn ioda(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let end = ctx.now.timestamp();
    let start = end - 21_600;
    let url = format!(
        "https://api.ioda.inetintel.cc.gatech.edu/v2/outages/events?from={start}&until={end}&limit=50"
    );
    let data = get_json(&ctx, &url, &[("Accept", "application/json")], 20_000).await?;
    let mut events = Vec::new();
    for item in varr(&data, "data") {
        let location = vstr(item, "location").unwrap_or("");
        let Some((_, code)) = location.split_once('/') else {
            continue;
        };
        if code.is_empty() {
            continue;
        }
        let upper = code.to_ascii_uppercase();
        let centroid = country_centroid(&upper);
        let start_ts = to_iso(item.get("start"));
        let duration = vnum(item, "duration").unwrap_or(0.0);
        let score = vnum(item, "score").unwrap_or(0.0);
        events.push(
            OmniEvent::new(
                format!("ioda-{code}-{}", value_to_string(item.get("start").unwrap_or(&Value::Null))),
                "ioda",
                format!(
                    "Internet outage: {} ({}, {} min)",
                    vstr(item, "location_name").unwrap_or(&upper),
                    vstr(item, "datasource").unwrap_or("bgp"),
                    (duration / 60.0).round() as i64
                ),
                outage_score_to_severity(score, duration),
                "infrastructure",
            )
            .coords(centroid.and_then(|(lon, lat)| valid_coord(lon, lat)))
            .source_time_or_now(start_ts, ctx.now)
            .meta(json!({
                "entity": location,
                "entityName": item.get("location_name"),
                "datasource": item.get("datasource"),
                "score": score,
                "durationSeconds": duration,
                "note": if centroid.is_some() { "Marker at country centroid (approximate)" } else { "No map marker: IODA entity has no coordinates" },
            })),
        );
    }
    Ok(events)
}

// ---------------------------------------------------------------------------
// WHO + ReliefWeb
// ---------------------------------------------------------------------------

pub async fn who(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let data = get_json(
        &ctx,
        "https://www.who.int/api/hubs/diseaseoutbreaknews",
        &[],
        15_000,
    )
    .await?;
    let items: &[Value] = if let Some(value) = data.get("value").and_then(Value::as_array) {
        value
    } else if let Some(value) = data.as_array() {
        value
    } else {
        bail!("WHO returned unexpected payload");
    };
    let mut events = Vec::new();
    for item in items.iter().take(10) {
        let published =
            to_iso(item.get("PublicationDate")).or_else(|| to_iso(item.get("DateModified")));
        let id = item
            .get("Id")
            .or_else(|| item.get("id"))
            .map(value_to_string)
            .unwrap_or_default();
        let title = vstr(item, "Title")
            .or_else(|| vstr(item, "title"))
            .unwrap_or("Health alert");
        events.push(
            OmniEvent::new(
                format!("who-{id}"),
                "who",
                format!("🏥 {title}"),
                Severity::Major,
                "health",
            )
            .coords(Some(Coordinates {
                longitude: 6.14,
                latitude: 46.23,
            }))
            .source_time_or_now(published, ctx.now)
            .meta(json!({
                "disease": item.get("DiseaseNames"),
                "country": item.get("CountryNames"),
                "summary": truncate_chars(vstr(item, "Summary").unwrap_or(""), 200),
                "venueNote": "Marker at WHO HQ, Geneva (issuing agency)",
            })),
        );
    }
    Ok(events)
}

pub async fn reliefweb(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let data = get_json(
        &ctx,
        "https://api.reliefweb.int/v1/reports?appname=omniwatch&limit=10&sort[]=date:desc",
        &[("Accept", "application/json")],
        15_000,
    )
    .await?;
    let mut events = Vec::new();
    for item in varr(&data, "data") {
        let fields = item.get("fields").unwrap_or(&Value::Null);
        let country = fields.get("primary_country");
        let created = fields.get("date").and_then(|d| to_iso(d.get("created")));
        let coordinates = country
            .and_then(|c| c.get("location"))
            .and_then(|l| coord_from_values(vnum(l, "lon"), vnum(l, "lat")));
        let id = item.get("id").map(value_to_string).unwrap_or_default();
        let title = truncate_chars(vstr(fields, "title").unwrap_or(""), 100);
        events.push(
            OmniEvent::new(
                format!("reliefweb-{id}"),
                "reliefweb",
                format!("🆘 {title}"),
                Severity::Moderate,
                "humanitarian",
            )
            .coords(coordinates)
            .source_time_or_now(created, ctx.now)
            .meta(json!({
                "country": country.and_then(|c| c.get("name")),
                "source": fields.get("source").and_then(Value::as_array).and_then(|s| s.first()).and_then(|s| s.get("name")),
                "disaster": fields.get("disaster_type").and_then(Value::as_array).and_then(|s| s.first()).and_then(|s| s.get("name")),
            })),
        );
    }
    Ok(events)
}

// ---------------------------------------------------------------------------
// Reddit + Bluesky
// ---------------------------------------------------------------------------

pub async fn reddit(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    if ctx.cfg.keys.reddit_client_id.is_empty() || ctx.cfg.keys.reddit_client_secret.is_empty() {
        bail!("REDDIT_CLIENT_ID / REDDIT_CLIENT_SECRET not set");
    }
    let token = ctx.clients.reddit_token(&ctx.cfg, 15_000).await?;
    let bearer = format!("Bearer {token}");
    let mut events = Vec::new();
    for sub in ["worldnews", "geopolitics"] {
        let url = format!("https://oauth.reddit.com/r/{sub}/hot?limit=5");
        let data = get_json(&ctx, &url, &[("Authorization", bearer.as_str())], 12_000).await?;
        let children = data
            .get("data")
            .and_then(|d| d.get("children"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for post in children.iter().take(5) {
            let Some(d) = post.get("data") else { continue };
            let (Some(title), Some(id)) = (vstr(d, "title"), vstr(d, "id")) else {
                continue;
            };
            let created = to_iso(d.get("created_utc"));
            let score = vnum(d, "score").unwrap_or(0.0);
            let permalink = vstr(d, "permalink").unwrap_or("");
            events.push(
                OmniEvent::new(
                    format!("reddit-{id}"),
                    format!("reddit(r/{sub})"),
                    format!("💬 {}", truncate_chars(title, 120)),
                    if score > 1000.0 {
                        Severity::Moderate
                    } else {
                        Severity::Minor
                    },
                    "social",
                )
                .source_time_or_now(created, ctx.now)
                .meta(json!({
                    "score": d.get("score"),
                    "comments": d.get("num_comments"),
                    "subreddit": sub,
                    "url": format!("https://reddit.com{permalink}"),
                })),
            );
        }
    }
    Ok(events)
}

pub async fn bluesky(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let data = get_json(
        &ctx,
        "https://api.bsky.app/xrpc/app.bsky.feed.searchPosts?q=breaking+news+conflict&limit=10&sort=top",
        &[("Accept", "application/json")],
        12_000,
    )
    .await?;
    let mut events = Vec::new();
    for post in varr(&data, "posts") {
        let record = post.get("record").unwrap_or(&Value::Null);
        let text = vstr(record, "text").unwrap_or("");
        let uri = vstr(post, "uri").unwrap_or("");
        if text.is_empty() || uri.is_empty() {
            continue;
        }
        let created = to_iso(record.get("createdAt"));
        events.push(
            OmniEvent::new(
                format!("bsky-{}", hash_id(&[uri])),
                "bluesky",
                format!("🦋 {}", truncate_chars(text, 120)),
                Severity::Minor,
                "social",
            )
            .source_time_or_now(created, ctx.now)
            .meta(json!({
                "author": post.get("author").and_then(|a| a.get("handle")),
                "likes": post.get("likeCount"),
                "reposts": post.get("repostCount"),
            })),
        );
    }
    Ok(events)
}

// ---------------------------------------------------------------------------
// RSS
// ---------------------------------------------------------------------------

const RSS_FEEDS: [(&str, &str, &str); 3] = [
    (
        "bbc",
        "BBC World",
        "https://feeds.bbci.co.uk/news/world/rss.xml",
    ),
    (
        "guardian",
        "The Guardian World",
        "https://www.theguardian.com/world/rss",
    ),
    (
        "aljazeera",
        "Al Jazeera",
        "https://www.aljazeera.com/xml/rss/all.xml",
    ),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RssItem {
    pub title: String,
    pub link: String,
    pub pub_date: Option<String>,
}

fn decode_xml_entities(input: &str) -> String {
    static NUMERIC: OnceLock<Regex> = OnceLock::new();
    let numeric = NUMERIC.get_or_init(|| Regex::new(r"&#(x[0-9a-fA-F]+|\d+);").expect("regex"));
    let expanded = numeric.replace_all(input, |caps: &regex::Captures| {
        let raw = &caps[1];
        let parsed = if let Some(hex) = raw.strip_prefix('x') {
            u32::from_str_radix(hex, 16).ok()
        } else {
            raw.parse::<u32>().ok()
        };
        parsed
            .and_then(char::from_u32)
            .map(|c| c.to_string())
            .unwrap_or_else(|| caps[0].to_string())
    });
    expanded
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn regex_group(caps: &regex::Captures, first: usize, second: usize) -> String {
    caps.get(first)
        .or_else(|| caps.get(second))
        .map(|m| m.as_str().to_string())
        .unwrap_or_default()
}

pub fn parse_rss_items(xml: &str, limit: usize) -> Vec<RssItem> {
    let item_re = Regex::new(r"(?is)<item[\s>][\s\S]*?</item>").expect("regex");
    let title_re =
        Regex::new(r"(?is)<title[^>]*>(?:<!\[CDATA\[(.*?)\]\]>|(.*?))</title>").expect("regex");
    let link_re =
        Regex::new(r"(?is)<link[^>]*>(?:<!\[CDATA\[(.*?)\]\]>|(.*?))</link>").expect("regex");
    let date_re = Regex::new(r"(?is)<pubDate[^>]*>(.*?)</pubDate>").expect("regex");
    let mut out = Vec::new();
    for item in item_re.find_iter(xml).take(limit) {
        let text = item.as_str();
        let title = title_re
            .captures(text)
            .map(|c| {
                decode_xml_entities(&regex_group(&c, 1, 2))
                    .trim()
                    .to_string()
            })
            .unwrap_or_default();
        if title.is_empty() {
            continue;
        }
        let link = link_re
            .captures(text)
            .map(|c| {
                decode_xml_entities(&regex_group(&c, 1, 2))
                    .trim()
                    .to_string()
            })
            .unwrap_or_default();
        let pub_date = date_re
            .captures(text)
            .and_then(|c| c.get(1))
            .and_then(|m| parse_time_str(m.as_str()));
        out.push(RssItem {
            title,
            link,
            pub_date,
        });
    }
    out
}

pub fn is_conflict_headline(title: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?i)war|attack|military|bomb|strike|troops|conflict|weapon|missile|terror|kill|dead|invasion|offensive|ceasefire")
            .expect("regex")
    });
    re.is_match(title)
}

pub async fn rss(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let futures = RSS_FEEDS
        .iter()
        .enumerate()
        .map(|(index, (id, name, url))| {
            let ctx = ctx.clone();
            let id = id.to_string();
            let name = name.to_string();
            let url = url.to_string();
            async move {
                let result: anyhow::Result<Vec<OmniEvent>> = async {
                    let xml = get_text(
                        &ctx,
                        &url,
                        &[("Accept", "application/rss+xml, application/xml")],
                        10_000,
                    )
                    .await?;
                    let mut events = Vec::new();
                    for item in parse_rss_items(&xml, 5) {
                        if !is_conflict_headline(&item.title) {
                            continue;
                        }
                        events.push(
                            OmniEvent::new(
                                format!("rss-{}", hash_id(&[&id, &item.title, &item.link])),
                                format!("rss({id})"),
                                format!("📰 {}", item.title),
                                Severity::Moderate,
                                "news",
                            )
                            .source_time_or_now(item.pub_date.clone(), ctx.now)
                            .meta(json!({
                                "feed": name,
                                "url": item.link,
                                "note": "Headline only; no geolocation available from RSS",
                            })),
                        );
                    }
                    Ok(events)
                }
                .await;
                (index, result)
            }
        });
    let results = join_all(futures).await;
    let mut events = Vec::new();
    let mut failures = Vec::new();
    for (index, result) in results {
        match result {
            Ok(mut list) => events.append(&mut list),
            Err(err) => failures.push(format!("{}: {err}", RSS_FEEDS[index].1)),
        }
    }
    if events.is_empty() && failures.len() == RSS_FEEDS.len() {
        bail!("All RSS feeds failed: {}", failures.join("; "));
    }
    Ok(events)
}

// ---------------------------------------------------------------------------
// SatNOGS + KiwiSDR
// ---------------------------------------------------------------------------

pub async fn satnogs(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let data = get_json(
        &ctx,
        "https://network.satnogs.org/api/stations/?format=json",
        &[],
        12_000,
    )
    .await?;
    let stations = data
        .as_array()
        .ok_or_else(|| anyhow!("SatNOGS returned unexpected payload"))?;
    let mut events = Vec::new();
    for station in stations {
        if !vstr(station, "status")
            .map(|s| s.eq_ignore_ascii_case("online"))
            .unwrap_or(false)
        {
            continue;
        }
        let Some(coordinates) = coord_from_values(vnum(station, "lng"), vnum(station, "lat"))
        else {
            continue;
        };
        if events.len() >= 50 {
            break;
        }
        let id = station.get("id").map(value_to_string).unwrap_or_default();
        let last_seen = to_iso(station.get("last_seen"));
        let antennas = station
            .get("antenna")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(|a| vstr(a, "antenna_type"))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Unknown".to_string());
        events.push(
            OmniEvent::new(
                format!("satnogs-{id}"),
                "satnogs",
                format!(
                    "📡 {} (SatNOGS #{id})",
                    vstr(station, "name").unwrap_or("Station")
                ),
                Severity::Minor,
                "infrastructure",
            )
            .coords(Some(coordinates))
            .source_time_or_now(last_seen, ctx.now)
            .meta(json!({
                "stationId": station.get("id"),
                "altitude": station.get("altitude"),
                "observations": station.get("observations"),
                "antennas": antennas,
            })),
        );
    }
    Ok(events)
}

pub fn parse_kiwisdr_payload(text: &str) -> anyhow::Result<Vec<Value>> {
    let mut stripped = text.trim();
    let assignment =
        Regex::new(r#"^(?:var|let|const|window\.[\w.$]+)\s+[\w.$]+\s*=\s*"#).expect("regex");
    if let Some(m) = assignment.find(stripped) {
        stripped = &stripped[m.end()..];
    }
    stripped = stripped.trim().trim_end_matches(';').trim();
    let json_start = stripped
        .find('[')
        .ok_or_else(|| anyhow!("KiwiSDR list payload did not contain a JSON array"))?;
    let json_end = stripped
        .rfind(']')
        .ok_or_else(|| anyhow!("KiwiSDR list payload did not contain a JSON array"))?;
    if json_end <= json_start {
        bail!("KiwiSDR list payload did not contain a JSON array");
    }
    let tolerant = Regex::new(r",\s*([\]}])")
        .expect("regex")
        .replace_all(&stripped[json_start..=json_end], "$1");
    let parsed: Value = serde_json::from_str(&tolerant)
        .map_err(|e| anyhow!("KiwiSDR list payload was not valid JSON: {e}"))?;
    parsed
        .as_array()
        .cloned()
        .ok_or_else(|| anyhow!("KiwiSDR list payload was not an array"))
}

pub fn parse_gps_field(gps: Option<&Value>) -> Option<(f64, f64)> {
    let gps = gps?.as_str()?;
    let re = Regex::new(r"\(?\s*(-?\d+(?:\.\d+)?)\s*,\s*(-?\d+(?:\.\d+)?)\s*\)?").expect("regex");
    let caps = re.captures(gps)?;
    let latitude = caps[1].parse::<f64>().ok()?;
    let longitude = caps[2].parse::<f64>().ok()?;
    (latitude.is_finite() && longitude.is_finite()).then_some((latitude, longitude))
}

pub async fn kiwisdr(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let url = ctx.cfg.features.kiwisdr_url.clone();
    let text = get_text(&ctx, &url, &[], 12_000).await?;
    let receivers = parse_kiwisdr_payload(&text)?;
    let mut events = Vec::new();
    for rx in receivers.iter().take(60) {
        let Some((latitude, longitude)) = parse_gps_field(rx.get("gps")) else {
            continue;
        };
        let Some(coordinates) = valid_coord(longitude, latitude) else {
            continue;
        };
        let url = vstr(rx, "url").unwrap_or("");
        let name = vstr(rx, "name").unwrap_or("Receiver");
        let gps = vstr(rx, "gps").unwrap_or("");
        let id = hash_id(&[url, name, gps]);
        let updated = to_iso(rx.get("updated"));
        events.push(
            OmniEvent::new(
                format!("kiwisdr-{id}"),
                "kiwisdr",
                format!("🔊 KiwiSDR: {name}"),
                Severity::Minor,
                "infrastructure",
            )
            .coords(Some(coordinates))
            .source_time_or_now(updated, ctx.now)
            .meta(json!({
                "bands": rx.get("bands"),
                "antenna": rx.get("antenna"),
                "location": rx.get("loc"),
                "users": rx.get("users"),
                "url": rx.get("url"),
            })),
        );
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rss_parses_cdata_and_entities() {
        let xml = r#"<rss><channel><item><title><![CDATA[War &amp; peace]]></title><link>https://example.test/a</link><pubDate>Sun, 27 Sep 2026 10:57:07 GMT</pubDate></item><item><title>Ceasefire &amp; talks</title><link>https://example.test/b</link></item></channel></rss>"#;
        let items = parse_rss_items(xml, 5);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "War & peace");
        assert_eq!(
            items[0].pub_date.as_deref(),
            Some("2026-09-27T10:57:07.000Z")
        );
        assert_eq!(items[1].title, "Ceasefire & talks");
        assert!(items[1].pub_date.is_none());
        assert!(is_conflict_headline("Ceasefire & talks"));
        assert!(!is_conflict_headline("Weather forecast"));
    }

    #[test]
    fn kiwisdr_payload_parsing() {
        let text = "var kiwisdr_com = [{\"name\":\"A\",\"gps\":\"(1.5, -2.5)\",},];";
        let receivers = parse_kiwisdr_payload(text).unwrap();
        assert_eq!(receivers.len(), 1);
        assert_eq!(parse_gps_field(receivers[0].get("gps")), Some((1.5, -2.5)));
        assert!(parse_kiwisdr_payload("nothing here").is_err());
        assert_eq!(parse_gps_field(Some(&json!("bad"))), None);
    }

    #[test]
    fn ioda_severity_thresholds() {
        assert_eq!(outage_score_to_severity(200_000.0, 0.0), Severity::Critical);
        assert_eq!(outage_score_to_severity(0.0, 40_000.0), Severity::Critical);
        assert_eq!(outage_score_to_severity(20_000.0, 0.0), Severity::Major);
        assert_eq!(outage_score_to_severity(2_000.0, 0.0), Severity::Moderate);
        assert_eq!(outage_score_to_severity(10.0, 10.0), Severity::Minor);
    }

    #[test]
    fn xml_entities_are_decoded() {
        assert_eq!(
            decode_xml_entities("&lt;a&gt; &#65; &#x41; &amp;"),
            "<a> A A &"
        );
    }
}
