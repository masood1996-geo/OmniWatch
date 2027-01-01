//! Markets, macro, sanctions and patent adapters.

use super::helpers::*;
use super::AdapterCtx;
use crate::model::{iso, Coordinates, OmniEvent, Severity};
use anyhow::{anyhow, bail};
use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Utc};
use futures_util::future::join_all;
use serde_json::{json, Value};
use std::time::Duration;

struct FinnhubSymbol {
    symbol: &'static str,
    name: &'static str,
    lon: f64,
    lat: f64,
}

const FINNHUB_SYMBOLS: [FinnhubSymbol; 6] = [
    FinnhubSymbol {
        symbol: "SPY",
        name: "S&P 500 ETF (SPY)",
        lon: -74.01,
        lat: 40.71,
    },
    FinnhubSymbol {
        symbol: "GLD",
        name: "Gold ETF (GLD)",
        lon: -74.01,
        lat: 40.71,
    },
    FinnhubSymbol {
        symbol: "USO",
        name: "Crude Oil ETF (USO)",
        lon: -95.37,
        lat: 29.76,
    },
    FinnhubSymbol {
        symbol: "TLT",
        name: "20Y+ Treasury ETF (TLT)",
        lon: -77.04,
        lat: 38.90,
    },
    FinnhubSymbol {
        symbol: "LMT",
        name: "Lockheed Martin (LMT)",
        lon: -77.10,
        lat: 38.98,
    },
    FinnhubSymbol {
        symbol: "RTX",
        name: "RTX Defense (RTX)",
        lon: -77.09,
        lat: 38.88,
    },
];

pub async fn finnhub_vix(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let key = ctx.cfg.keys.finnhub.clone();
    if key.is_empty() {
        bail!("FINNHUB_API_KEY not set");
    }
    let futures = FINNHUB_SYMBOLS.iter().map(|sym| {
        let ctx = ctx.clone();
        let key = key.clone();
        async move {
            let url = format!(
                "https://finnhub.io/api/v1/quote?symbol={}&token={}",
                urlencoding::encode(sym.symbol),
                urlencoding::encode(&key)
            );
            let data = get_json(&ctx, &url, &[], 10_000).await?;
            let price = vnum(&data, "c")
                .filter(|v| v.is_finite() && *v > 0.0)
                .ok_or_else(|| anyhow!("Finnhub returned no quote for {}", sym.symbol))?;
            let pct = vnum(&data, "dp").filter(|v| v.is_finite()).unwrap_or(0.0);
            let abs = pct.abs();
            let severity = if abs > 5.0 {
                Severity::Critical
            } else if abs > 3.0 {
                Severity::Major
            } else if abs > 1.5 {
                Severity::Moderate
            } else {
                Severity::Minor
            };
            let sign = if pct >= 0.0 { "+" } else { "" };
            let quote_ts = to_iso(data.get("t"));
            Ok::<_, anyhow::Error>(
                OmniEvent::new(
                    format!("finnhub-{}", sym.symbol.to_ascii_lowercase()),
                    "finnhub",
                    format!("{}: ${price:.2} ({sign}{pct:.2}%)", sym.name),
                    severity,
                    "economics",
                )
                .coords(valid_coord(sym.lon, sym.lat))
                .source_time_or_now(quote_ts, ctx.now)
                .meta(json!({
                    "symbol": sym.symbol,
                    "price": format!("{price:.2}"),
                    "changePct": format!("{sign}{pct:.2}%"),
                    "high": data.get("h"),
                    "low": data.get("l"),
                    "provider": "Finnhub real-time ETF/equity quote",
                })),
            )
        }
    });
    let results = join_all(futures).await;
    let mut events = Vec::new();
    let mut last_err = None;
    for res in results {
        match res {
            Ok(ev) => events.push(ev),
            Err(err) => last_err = Some(err),
        }
    }
    if events.is_empty() {
        if let Some(err) = last_err {
            return Err(err);
        }
        bail!("Finnhub returned no market quotes");
    }
    Ok(events)
}

struct YahooSymbol {
    symbol: &'static str,
    name: &'static str,
    lon: Option<f64>,
    lat: Option<f64>,
}

const YAHOO_SYMBOLS: [YahooSymbol; 9] = [
    YahooSymbol {
        symbol: "^VIX",
        name: "CBOE Volatility Index (VIX)",
        lon: Some(-87.63),
        lat: Some(41.88),
    },
    YahooSymbol {
        symbol: "^GSPC",
        name: "S&P 500",
        lon: Some(-74.0),
        lat: Some(40.7),
    },
    YahooSymbol {
        symbol: "^DJI",
        name: "Dow Jones",
        lon: Some(-74.0),
        lat: Some(40.7),
    },
    YahooSymbol {
        symbol: "^IXIC",
        name: "NASDAQ",
        lon: Some(-74.0),
        lat: Some(40.7),
    },
    YahooSymbol {
        symbol: "^FTSE",
        name: "FTSE 100",
        lon: Some(-0.08),
        lat: Some(51.51),
    },
    YahooSymbol {
        symbol: "^N225",
        name: "Nikkei 225",
        lon: Some(139.76),
        lat: Some(35.68),
    },
    YahooSymbol {
        symbol: "CL=F",
        name: "Crude Oil WTI",
        lon: Some(-95.36),
        lat: Some(29.76),
    },
    YahooSymbol {
        symbol: "GC=F",
        name: "Gold Futures",
        lon: Some(-74.0),
        lat: Some(40.7),
    },
    YahooSymbol {
        symbol: "BTC-USD",
        name: "Bitcoin",
        lon: None,
        lat: None,
    },
];

pub async fn yahoo_finance(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let futures = YAHOO_SYMBOLS.iter().map(|sym| {
        let ctx = ctx.clone();
        async move {
            let url = format!(
                "https://query1.finance.yahoo.com/v8/finance/chart/{}?range=1d&interval=1d",
                path_encode(sym.symbol)
            );
            match get_json(&ctx, &url, &[("Accept", "application/json")], 8_000).await {
                Ok(data) => {
                    let Some(result) = data
                        .get("chart")
                        .and_then(|c| c.get("result"))
                        .and_then(Value::as_array)
                        .and_then(|r| r.first())
                    else {
                        return Err(format!("{} returned no result", sym.symbol));
                    };
                    let meta = result.get("meta").unwrap_or(&Value::Null);
                    let Some(price) = vnum(meta, "regularMarketPrice").filter(|v| v.is_finite())
                    else {
                        return Err(format!("{} returned no price", sym.symbol));
                    };
                    let prev_close = vnum(meta, "chartPreviousClose")
                        .or_else(|| vnum(meta, "previousClose"));
                    let change = match prev_close {
                        Some(prev) if prev.is_finite() && prev != 0.0 => {
                            (price - prev) / prev * 100.0
                        }
                        _ => 0.0,
                    };
                    let abs = change.abs();
                    let severity = if abs > 5.0 {
                        Severity::Critical
                    } else if abs > 3.0 {
                        Severity::Major
                    } else if abs > 1.0 {
                        Severity::Moderate
                    } else {
                        Severity::Minor
                    };
                    let market_time = to_iso(meta.get("regularMarketTime"));
                    let sign = if change >= 0.0 { "+" } else { "" };
                    let coordinates = match (sym.lon, sym.lat) {
                        (Some(lon), Some(lat)) => valid_coord(lon, lat),
                        _ => None,
                    };
                    Ok(OmniEvent::new(
                        format!("yf-{}", sym.symbol),
                        "yahoo-finance",
                        format!("{}: {price:.2} ({sign}{change:.2}%)", sym.name),
                        severity,
                        "economics",
                    )
                    .coords(coordinates)
                    .source_time_or_now(market_time, ctx.now)
                    .meta(json!({
                        "symbol": sym.symbol,
                        "price": format!("{price:.2}"),
                        "change": format!("{sign}{change:.2}%"),
                        "currency": vstr(meta, "currency").unwrap_or("USD"),
                        "venueNote": if sym.lon.is_some() { "Marker at exchange city (reference location)" } else { "No geographic location" },
                    })))
                }
                Err(err) => Err(err.to_string()),
            }
        }
    });
    let results = join_all(futures).await;
    let mut events = Vec::new();
    let mut errors = 0usize;
    for result in &results {
        match result {
            Ok(event) => events.push(event.clone()),
            Err(_) => errors += 1,
        }
    }
    if events.is_empty() && errors > 0 {
        bail!(
            "Yahoo Finance failed for all {} symbols",
            YAHOO_SYMBOLS.len()
        );
    }
    Ok(events)
}

struct FredSeries {
    id: &'static str,
    name: &'static str,
    unit: &'static str,
    lon: f64,
    lat: f64,
}

const FRED_SERIES: [FredSeries; 6] = [
    FredSeries {
        id: "DFF",
        name: "Fed Funds Rate",
        unit: "%",
        lon: -77.03,
        lat: 38.89,
    },
    FredSeries {
        id: "UNRATE",
        name: "Unemployment Rate",
        unit: "%",
        lon: -77.03,
        lat: 38.89,
    },
    FredSeries {
        id: "CPIAUCSL",
        name: "CPI (Inflation)",
        unit: "index",
        lon: -77.03,
        lat: 38.89,
    },
    FredSeries {
        id: "T10Y2Y",
        name: "10Y-2Y Yield Spread",
        unit: "%",
        lon: -74.0,
        lat: 40.71,
    },
    FredSeries {
        id: "DTWEXBGS",
        name: "USD Trade-Weighted Index",
        unit: "index",
        lon: -74.0,
        lat: 40.71,
    },
    FredSeries {
        id: "BAMLH0A0HYM2",
        name: "High-Yield Bond Spread",
        unit: "%",
        lon: -74.0,
        lat: 40.71,
    },
];

/// Severity heuristics for FRED series. The TypeScript version checked the lower
/// threshold first, making the critical branch unreachable; critical is checked first here.
pub fn fred_severity(series_id: &str, value: f64) -> Severity {
    match series_id {
        "T10Y2Y" if value < 0.0 => Severity::Critical,
        "T10Y2Y" if value < 0.5 => Severity::Major,
        "UNRATE" if value > 7.0 => Severity::Critical,
        "UNRATE" if value > 5.0 => Severity::Major,
        "DFF" if value > 5.0 => Severity::Major,
        "BAMLH0A0HYM2" if value > 8.0 => Severity::Critical,
        "BAMLH0A0HYM2" if value > 5.0 => Severity::Major,
        _ => Severity::Minor,
    }
}

pub async fn fred(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let key = ctx.cfg.keys.fred.clone();
    if key.is_empty() {
        bail!("FRED_API_KEY not set");
    }
    let futures = FRED_SERIES.iter().map(|series| {
        let ctx = ctx.clone();
        let key = key.clone();
        async move {
            let url = format!(
                "https://api.stlouisfed.org/fred/series/observations?series_id={}&api_key={}&file_type=json&sort_order=desc&limit=1",
                series.id,
                urlencoding::encode(&key)
            );
            let data = get_json(&ctx, &url, &[], 8_000).await?;
            let obs = varr(&data, "observations").first().cloned();
            let Some(obs) = obs else {
                return Ok::<Option<OmniEvent>, anyhow::Error>(None);
            };
            let raw_value = vstr(&obs, "value").unwrap_or(".");
            if raw_value == "." {
                return Ok(None);
            }
            let Some(value) = raw_value.trim().parse::<f64>().ok().filter(|v| v.is_finite()) else {
                return Ok(None);
            };
            let date_raw = vstr(&obs, "date").unwrap_or("");
            let date = parse_time_str(date_raw);
            let severity = fred_severity(series.id, value);
            let unit_ok = series.unit == "%";
            Ok(Some(
                OmniEvent::new(
                    format!("fred-{}", series.id),
                    "fred",
                    format!(
                        "{}: {value:.2}{}",
                        series.name,
                        if unit_ok { "%".to_string() } else { format!(" {}", series.unit) }
                    ),
                    severity,
                    "economics",
                )
                .coords(valid_coord(series.lon, series.lat))
                .source_time(date.or_else(|| Some(date_raw.to_string())))
                .meta(json!({
                    "seriesId": series.id,
                    "value": format!("{value:.2}"),
                    "unit": series.unit,
                    "date": obs.get("date"),
                    "provider": "Federal Reserve Bank of St. Louis",
                })),
            ))
        }
    });
    let results = join_all(futures).await;
    let mut events = Vec::new();
    let mut errors = 0usize;
    for result in results {
        match result {
            Ok(Some(event)) => events.push(event),
            Ok(None) => {}
            Err(_) => errors += 1,
        }
    }
    if events.is_empty() && errors == FRED_SERIES.len() {
        bail!("FRED failed for all series");
    }
    Ok(events)
}

pub struct TreasuryRow {
    pub date: String,
    pub y2: f64,
    pub y10: f64,
    pub y30: f64,
}

pub fn parse_treasury_csv(csv: &str) -> Option<TreasuryRow> {
    let lines: Vec<&str> = csv
        .trim()
        .split(['\n', '\r'])
        .filter(|l| !l.trim().is_empty())
        .collect();
    if lines.len() < 2 {
        return None;
    }
    let header: Vec<String> = lines[0]
        .split(',')
        .map(|h| h.replace('"', "").trim().to_string())
        .collect();
    let idx = |name: &str| header.iter().position(|h| h == name);
    let (idx2, idx10, idx30) = (idx("2 Yr")?, idx("10 Yr")?, idx("30 Yr")?);
    let cols: Vec<&str> = lines[1]
        .split(',')
        .map(|c| c.trim().trim_matches('"'))
        .collect();
    let y2 = cols.get(idx2)?.trim().parse::<f64>().ok()?;
    let y10 = cols.get(idx10)?.trim().parse::<f64>().ok()?;
    let y30 = cols.get(idx30)?.trim().parse::<f64>().ok()?;
    if ![y2, y10, y30].iter().all(|v| v.is_finite()) {
        return None;
    }
    let date_col = cols.first().copied().unwrap_or("").trim();
    let parts: Vec<&str> = date_col.split('/').collect();
    if parts.len() != 3 {
        return None;
    }
    let mm: u32 = parts[0].parse().ok()?;
    let dd: u32 = parts[1].parse().ok()?;
    let yyyy: i32 = parts[2].parse().ok()?;
    let date = NaiveDate::from_ymd_opt(yyyy, mm, dd)?;
    let dt = Utc.from_utc_datetime(&date.and_hms_opt(0, 0, 0)?);
    Some(TreasuryRow {
        date: iso(dt),
        y2,
        y10,
        y30,
    })
}

fn treasury_month_candidates(now: DateTime<Utc>) -> [String; 2] {
    let cur = now.format("%Y%m").to_string();
    let (py, pm) = if now.month() == 1 {
        (now.year() - 1, 12)
    } else {
        (now.year(), now.month() - 1)
    };
    [cur, format!("{py:04}{pm:02}")]
}

pub async fn us_treasury(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    // On the 1st of a month (or holidays/weekends), Treasury has not published the new
    // month's CSV yet and returns HTTP 404; fall back to the previous month.
    let mut last_error: Option<String> = None;
    let mut parsed: Option<TreasuryRow> = None;
    for month in treasury_month_candidates(ctx.now) {
        let url = format!(
            "https://home.treasury.gov/resource-center/data-chart-center/interest-rates/daily-treasury-rates.csv/all/{month}?type=daily_treasury_yield_curve&field_tdr_date_value_month={month}"
        );
        match get_text(&ctx, &url, &[("Accept", "text/csv")], 30_000).await {
            Ok(text) => match parse_treasury_csv(&text) {
                Some(row) => {
                    parsed = Some(row);
                    break;
                }
                None => last_error = Some(format!("US Treasury CSV for {month} could not be parsed")),
            },
            Err(err) => {
                last_error = Some(err.to_string());
            }
        }
    }
    let Some(parsed) = parsed else {
        bail!(
            "US Treasury CSV request failed: {}",
            last_error.unwrap_or_else(|| "unknown error".to_string())
        );
    };
    let spread = parsed.y10 - parsed.y2;
    let inverted = spread < 0.0;
    Ok(vec![OmniEvent::new(
        "treasury-yield-curve",
        "us-treasury",
        format!(
            "📈 Yield curve {}: 2Y={}% 10Y={}% 30Y={}% | 10Y-2Y={spread:.2}pp{}",
            &parsed.date[..parsed.date.len().min(10)],
            parsed.y2,
            parsed.y10,
            parsed.y30,
            if inverted { " INVERTED" } else { "" }
        ),
        if inverted {
            Severity::Critical
        } else {
            Severity::Minor
        },
        "economics",
    )
    .coords(Some(Coordinates {
        longitude: -77.04,
        latitude: 38.9,
    }))
    .source_time(Some(parsed.date.clone()))
    .meta(json!({
        "2Y": parsed.y2,
        "10Y": parsed.y10,
        "30Y": parsed.y30,
        "spread": format!("{spread:.3}"),
        "inverted": inverted.to_string(),
        "source": "US Treasury daily yield curve CSV",
        "venueNote": "Marker at Washington DC (issuing agency)",
    }))])
}

pub async fn bls(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let data = post_json(
        &ctx,
        "https://api.bls.gov/publicAPI/v2/timeseries/data/LNS14000000?latest=true",
        &json!({"seriesid": ["LNS14000000"], "latest": true}),
        &[("Content-Type", "application/json")],
        15_000,
    )
    .await?;
    let latest = data
        .get("Results")
        .and_then(|r| r.get("series"))
        .and_then(Value::as_array)
        .and_then(|s| s.first())
        .and_then(|s| s.get("data"))
        .and_then(Value::as_array)
        .and_then(|d| d.first());
    let Some(latest) = latest else {
        bail!(
            "BLS returned no data (status: {})",
            vstr(&data, "status").unwrap_or("unknown")
        );
    };
    let rate = vnum(latest, "value").ok_or_else(|| anyhow!("BLS returned a non-numeric value"))?;
    let period_label = format!(
        "{} {}",
        vstr(latest, "periodName").unwrap_or("period"),
        vstr(latest, "year").unwrap_or("")
    );
    Ok(vec![OmniEvent::new(
        "bls-unemployment",
        "bls",
        format!("📊 US unemployment: {rate}% ({period_label})"),
        if rate > 5.0 {
            Severity::Major
        } else if rate > 4.0 {
            Severity::Moderate
        } else {
            Severity::Minor
        },
        "economics",
    )
    .coords(Some(Coordinates {
        longitude: -77.04,
        latitude: 38.9,
    }))
    .fetch_time(ctx.now)
    .meta(json!({
        "rate": rate,
        "period": period_label,
        "seriesId": "LNS14000000",
        "source": "Bureau of Labor Statistics API v2",
    }))])
}

pub async fn comtrade(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    // Annual trade data for year-1 is typically not published until later in the year;
    // fall back to year-2 with a short delay to respect Comtrade's preview rate limit.
    let mut last_err: Option<String> = None;
    let mut found: Option<(Value, Value)> = None;
    for (idx, period) in [ctx.now.year() - 1, ctx.now.year() - 2].into_iter().enumerate() {
        if idx > 0 {
            tokio::time::sleep(Duration::from_millis(2500)).await;
        }
        let url = format!(
            "https://comtradeapi.un.org/public/v1/preview/C/A/HS?reporterCode=842&period={period}&cmdCode=TOTAL&flowCode=X"
        );
        let mut attempt_data = None;
        for attempt in 0..2u64 {
            match get_json(&ctx, &url, &[("Accept", "application/json")], 20_000).await {
                Ok(data) => {
                    attempt_data = Some(data);
                    break;
                }
                Err(err) => {
                    let msg = err.to_string();
                    let rate_limited = msg.contains("HTTP 429");
                    last_err = Some(msg);
                    if rate_limited && attempt == 0 {
                        tokio::time::sleep(Duration::from_millis(2500)).await;
                        continue;
                    }
                    break;
                }
            }
        }
        if let Some(data) = attempt_data {
            if let Some(row) = varr(&data, "data").first().cloned() {
                found = Some((data, row));
                break;
            }
            last_err = Some(format!("UN Comtrade preview returned no rows for {period}"));
        }
    }
    let Some((data, row)) = found else {
        bail!(
            "{}",
            last_err.unwrap_or_else(|| "UN Comtrade preview returned no rows".to_string())
        );
    };
    let reporter = row
        .get("reporterCode")
        .map(value_to_string)
        .unwrap_or_default();
    let row_period = row.get("period").map(value_to_string).unwrap_or_default();
    let flow = row.get("flowCode").map(value_to_string).unwrap_or_default();
    Ok(vec![OmniEvent::new(
        format!("comtrade-{reporter}-{row_period}-{flow}"),
        "un-comtrade",
        format!(
            "🌐 UN Comtrade: US total exports {row_period} reported ({} records)",
            data.get("count").and_then(as_f64).unwrap_or(0.0) as u64
        ),
        Severity::Minor,
        "economics",
    )
    .coords(Some(Coordinates {
        longitude: -73.97,
        latitude: 40.75,
    }))
    .fetch_time(ctx.now)
    .meta(json!({
        "reporterCode": row.get("reporterCode"),
        "period": row.get("period"),
        "flowCode": row.get("flowCode"),
        "classification": row.get("classificationCode"),
        "source": "UN Comtrade public preview API",
        "venueNote": "Marker at UN HQ NYC (dataset issuer)",
    }))])
}

pub async fn usaspending(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let data = get_json(
        &ctx,
        "https://api.usaspending.gov/api/v2/references/toptier_agencies/?limit=20",
        &[],
        30_000,
    )
    .await?;
    let mut agencies: Vec<(&Value, f64)> = varr(&data, "results")
        .iter()
        .filter_map(|a| {
            let budget = vnum(a, "budget_authority_amount")?;
            (budget > 0.0).then_some((a, budget))
        })
        .collect();
    agencies.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    agencies.truncate(5);
    let events = agencies
        .into_iter()
        .enumerate()
        .map(|(i, (agency, budget))| {
            let id = agency
                .get("agency_id")
                .map(value_to_string)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| i.to_string());
            OmniEvent::new(
                format!("usaspending-{id}"),
                "usaspending",
                format!(
                    "💰 {}: ${:.1}B budget authority",
                    vstr(agency, "agency_name").unwrap_or("Agency"),
                    budget / 1e9
                ),
                Severity::Minor,
                "economics",
            )
            .coords(Some(Coordinates {
                longitude: -77.04,
                latitude: 38.9,
            }))
            .fetch_time(ctx.now)
            .meta(json!({
                "agency": agency.get("agency_name"),
                "budget": agency.get("budget_authority_amount"),
                "obligated": agency.get("obligated_amount"),
                "venueNote": "Marker at Washington DC (dataset issuer)",
            }))
        })
        .collect();
    Ok(events)
}

pub async fn eia(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let key = ctx.cfg.keys.eia.clone();
    if key.is_empty() {
        bail!("EIA_API_KEY not set");
    }
    let url = format!(
        "https://api.eia.gov/v2/petroleum/stoc/wstk/data/?frequency=weekly&data[0]=value&facets[series][]=WCRSTUS1&sort[0][column]=period&sort[0][direction]=desc&length=1&api_key={}",
        urlencoding::encode(&key)
    );
    let data = get_json(&ctx, &url, &[], 20_000).await?;
    let Some(row) = data
        .get("response")
        .and_then(|r| r.get("data"))
        .and_then(Value::as_array)
        .and_then(|d| d.first())
    else {
        bail!("EIA returned no data rows");
    };
    let value = vnum(row, "value").filter(|v| v.is_finite());
    let display = match value {
        Some(v) if v.fract() == 0.0 => comma(v.max(0.0) as u64),
        Some(v) => v.to_string(),
        None => value_to_string(row.get("value").unwrap_or(&Value::Null)),
    };
    let period = vstr(row, "period").map(|s| s.to_string());
    let source_ts = to_iso(row.get("period")).or_else(|| period.clone());
    Ok(vec![OmniEvent::new(
        "eia-crude-stocks",
        "eia",
        format!("⛽ US crude oil stocks (weekly): {display}"),
        Severity::Minor,
        "economics",
    )
    .coords(Some(Coordinates {
        longitude: -95.99,
        latitude: 36.15,
    }))
    .source_time_or_now(source_ts, ctx.now)
    .meta(json!({
        "series": row.get("series"),
        "period": row.get("period"),
        "units": row.get("units"),
        "source": "EIA API v2",
    }))])
}

pub async fn ofac(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let mut text: Option<String> = None;
    let mut last_error: Option<String> = None;
    for attempt in 0..2u64 {
        match get_text(
            &ctx,
            "https://sanctionslistservice.ofac.treas.gov/api/PublicationPreview/exports/SDN.CSV",
            &[("Accept", "text/csv")],
            60_000,
        )
        .await
        {
            Ok(value) => {
                text = Some(value);
                break;
            }
            Err(err) => {
                last_error = Some(err.to_string());
                if attempt == 0 {
                    tokio::time::sleep(Duration::from_millis(4000)).await;
                }
            }
        }
    }
    let Some(text) = text else {
        bail!(
            "OFAC SDN export failed: {}",
            last_error.unwrap_or_else(|| "unknown error".to_string())
        );
    };
    // Count CSV records (handles quoted newlines) rather than raw lines, which overcounts.
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(true)
        .flexible(true)
        .from_reader(text.as_bytes());
    let entity_count = reader.records().filter_map(Result::ok).count();
    if entity_count == 0 {
        bail!("OFAC SDN export was empty");
    }
    Ok(vec![OmniEvent::new(
        "ofac-sdn",
        "ofac",
        format!(
            "🚫 OFAC SDN list: {} designated entities",
            comma(entity_count as u64)
        ),
        Severity::Minor,
        "sanctions",
    )
    .coords(Some(Coordinates {
        longitude: -77.04,
        latitude: 38.9,
    }))
    .fetch_time(ctx.now)
    .meta(json!({
        "entityCount": entity_count,
        "list": "Specially Designated Nationals (SDN)",
        "source": "US Treasury OFAC export",
        "venueNote": "Marker at Washington DC (issuing agency)",
    }))])
}

pub async fn opensanctions(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let data = get_json(
        &ctx,
        "https://data.opensanctions.org/datasets/latest/default/statistics.json",
        &[],
        15_000,
    )
    .await?;
    let updated = to_iso(data.get("updated_at"));
    let entities = vnum(&data, "entity_count").unwrap_or(0.0) as u64;
    Ok(vec![OmniEvent::new(
        "opensanctions-stats",
        "opensanctions",
        format!(
            "🚫 OpenSanctions: {} sanctioned entities tracked",
            comma(entities)
        ),
        Severity::Minor,
        "sanctions",
    )
    .coords(Some(Coordinates {
        longitude: 13.41,
        latitude: 52.52,
    }))
    .source_time_or_now(updated, ctx.now)
    .meta(json!({
        "entities": data.get("entity_count"),
        "datasets": data.get("dataset_count"),
        "lastUpdated": data.get("updated_at"),
        "venueNote": "Marker at publisher location, Berlin",
    }))])
}

pub async fn uspto(ctx: AdapterCtx) -> anyhow::Result<Vec<OmniEvent>> {
    let key = ctx.cfg.keys.patentsview.clone();
    if key.is_empty() {
        bail!("PATENTSVIEW_API_KEY not set");
    }
    let query = urlencoding::encode(
        &json!({"_text_any": {"patent_title": "artificial intelligence"}}).to_string(),
    )
    .into_owned();
    let fields =
        urlencoding::encode(&json!(["patent_id", "patent_title", "patent_date"]).to_string())
            .into_owned();
    let options = urlencoding::encode(&json!({"per_page": 5}).to_string()).into_owned();
    let url =
        format!("https://search.patentsview.org/api/v1/patent/?q={query}&f={fields}&o={options}");
    let data = get_json(&ctx, &url, &[("X-Api-Key", key.as_str())], 20_000).await?;
    let mut events = Vec::new();
    for patent in varr(&data, "patents") {
        let id = patent
            .get("patent_id")
            .map(value_to_string)
            .unwrap_or_default();
        let date = to_iso(patent.get("patent_date"));
        let title: String = vstr(patent, "patent_title")
            .unwrap_or("")
            .chars()
            .take(100)
            .collect();
        events.push(
            OmniEvent::new(
                format!("patent-{id}"),
                "uspto",
                format!("📋 Patent: {title}"),
                Severity::Minor,
                "technology",
            )
            .coords(Some(Coordinates {
                longitude: -77.04,
                latitude: 38.9,
            }))
            .source_time_or_now(date, ctx.now)
            .meta(json!({
                "patentId": patent.get("patent_id"),
                "source": "PatentsView API (USPTO)",
                "venueNote": "Marker at Washington DC (issuing agency)",
            })),
        );
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fred_critical_thresholds_are_reachable() {
        assert_eq!(fred_severity("UNRATE", 8.0), Severity::Critical);
        assert_eq!(fred_severity("UNRATE", 6.0), Severity::Major);
        assert_eq!(fred_severity("BAMLH0A0HYM2", 9.0), Severity::Critical);
        assert_eq!(fred_severity("BAMLH0A0HYM2", 6.0), Severity::Major);
        assert_eq!(fred_severity("T10Y2Y", -0.2), Severity::Critical);
        assert_eq!(fred_severity("T10Y2Y", 0.3), Severity::Major);
        assert_eq!(fred_severity("DFF", 6.0), Severity::Major);
    }

    #[test]
    fn treasury_csv_parses_month_format() {
        let csv = "\"Date\",\"1 Mo\",\"2 Yr\",\"10 Yr\",\"30 Yr\"\n\"09/26/2026\",\"5.10\",\"3.80\",\"4.20\",\"4.40\"\n";
        let row = parse_treasury_csv(csv).unwrap();
        assert_eq!(row.date, "2026-09-26T00:00:00.000Z");
        assert_eq!(row.y2, 3.80);
        assert_eq!(row.y10, 4.20);
        assert_eq!(row.y30, 4.40);
        assert!(parse_treasury_csv("nope").is_none());
        assert!(parse_treasury_csv("\"Date\",\"2 Yr\"\n09/26/2026,1").is_none());
    }

    #[test]
    fn treasury_month_candidates_wrap_january() {
        let jan = DateTime::parse_from_rfc3339("2027-01-01T19:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(treasury_month_candidates(jan), ["202701", "202612"]);
        let mar = DateTime::parse_from_rfc3339("2027-03-01T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(treasury_month_candidates(mar), ["202703", "202702"]);
    }

    #[test]
    fn quote_title_truncation_is_char_safe() {
        let s = "é".repeat(200);
        let truncated: String = s.chars().take(100).collect();
        assert_eq!(truncated.chars().count(), 100);
    }
}
