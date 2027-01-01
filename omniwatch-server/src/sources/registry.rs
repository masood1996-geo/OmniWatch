//! The 50-adapter registry. Metadata mirrors the TypeScript implementation; the final
//! pass derives missing keys and disabled reasons from *this* config (never `process.env`).

use super::health::HealthTracker;
use super::*;
use crate::config::Config;
use crate::model::{DataKind, FetchClass};
use std::sync::Arc;

macro_rules! adapter {
    ($meta:expr, $func:path) => {
        Adapter::new($meta, Arc::new(|ctx| Box::pin($func(ctx))))
    };
}

fn has_opensky_creds(cfg: &Config) -> bool {
    !cfg.opensky.client_id.is_empty() && !cfg.opensky.client_secret.is_empty()
}

fn key_present(cfg: &Config, name: &str) -> bool {
    match name {
        "FIRMS_MAP_KEY" => !cfg.keys.firms.is_empty(),
        "OPENAQ_API_KEY" => !cfg.keys.openaq.is_empty(),
        "AISSTREAM_API_KEY" => !cfg.aisstream.api_key.is_empty(),
        "CARRIER_MMSIS" => !cfg.features.carrier_mmsis.is_empty(),
        "ACLED_API_KEY" => !cfg.keys.acled.is_empty(),
        "ACLED_EMAIL" => !cfg.keys.acled_email.is_empty(),
        "OPENSKY_CLIENT_ID" | "OPENSKY_CLIENT_SECRET" => {
            cfg.opensky.allow_anonymous || has_opensky_creds(cfg)
        }
        "GFW_API_KEY" => !cfg.keys.gfw.is_empty(),
        "FINNHUB_API_KEY" => !cfg.keys.finnhub.is_empty(),
        "FRED_API_KEY" => !cfg.keys.fred.is_empty(),
        "EIA_API_KEY" => !cfg.keys.eia.is_empty(),
        "CLOUDFLARE_API_TOKEN" => !cfg.keys.cloudflare.is_empty(),
        "REDDIT_CLIENT_ID" => !cfg.keys.reddit_client_id.is_empty(),
        "REDDIT_CLIENT_SECRET" => !cfg.keys.reddit_client_secret.is_empty(),
        "PATENTSVIEW_API_KEY" => !cfg.keys.patentsview.is_empty(),
        "RELIEFWEB_APPNAME" => !cfg.keys.reliefweb_appname.is_empty(),
        _ => false,
    }
}

/// Data policy per adapter: what its rows are and how old a provider timestamp may be before
/// the row is dropped. One table so the classification is auditable in one place.
pub fn data_policy(id: &str) -> (DataKind, Option<u64>) {
    use DataKind::*;
    match id {
        // Moving positions: a position older than a few hours is not a position.
        "adsb" | "carrier-ais" | "opensky" | "aisstream" | "digitraffic-ais" | "amtrak" | "digitraffic" => {
            (Track, Some(6 * HOUR_MS))
        }
        "celestrak" => (Track, None),
        // Static context layers: never counted as signals, never carry severity.
        "mil-bases" | "satnogs" | "tinygs" | "kiwisdr" | "powerplants" | "datacenters"
        | "cctv-mesh" | "overpass" => (Reference, None),
        // Periodic values: their latest print can legitimately be weeks old (monthly data).
        "finnhub" | "yahoo-finance" | "fred" | "us-treasury" | "bls" | "ny-fed-gscpi"
        | "un-comtrade" | "usaspending" | "eia" | "polymarket" | "ofac" | "opensanctions" => {
            (Series, None)
        }
        // Signals with provider-specific freshness windows.
        "usgs" => (Signal, Some(7 * DAY_MS)),
        "nasa-eonet" => (Signal, Some(30 * DAY_MS)),
        "nasa-firms" | "openaq" | "safecast" | "noaa-swpc" => (Signal, Some(2 * DAY_MS)),
        // GDACS: currency is decided by the provider's own `iscurrent` flag in the adapter.
        "volcanoes" => (Signal, None),
        "noaa-weather" | "gdelt" | "reddit" | "rss" | "ioda" => (Signal, Some(3 * DAY_MS)),
        "bluesky" | "cloudflare-radar" => (Signal, Some(7 * DAY_MS)),
        "reliefweb" | "gfw-fishing" => (Signal, Some(14 * DAY_MS)),
        "who" => (Signal, Some(60 * DAY_MS)),
        // Safety net for any signal adapter without an explicit window.
        _ => (Signal, Some(30 * DAY_MS)),
    }
}

fn finalize(adapters: &mut [Adapter], cfg: &Config) {
    for adapter in adapters.iter_mut() {
        let (kind, max_age_ms) = data_policy(&adapter.meta.id);
        adapter.meta.kind = kind;
        adapter.meta.max_age_ms = max_age_ms;
        let missing: Vec<String> = adapter
            .meta
            .requires_keys
            .iter()
            .filter(|name| !key_present(cfg, name))
            .cloned()
            .collect();
        if adapter.meta.fetch_class != FetchClass::Disabled && !missing.is_empty() {
            adapter.meta.fetch_class = FetchClass::Disabled;
            if adapter.meta.disabled_reason.is_none() {
                adapter.meta.disabled_reason =
                    Some(format!("Missing keys: {}", missing.join(", ")));
            }
        }
        if adapter.meta.fetch_class == FetchClass::Disabled {
            if !missing.is_empty() {
                adapter.meta.missing_keys = missing;
            }
        } else {
            // An enabled adapter must not advertise a stale "disabled" explanation.
            adapter.meta.disabled_reason = None;
            adapter.meta.missing_keys.clear();
        }
    }
}

pub fn build_registry(cfg: &Arc<Config>) -> Vec<Adapter> {
    let k = &cfg.keys;
    let opensky_live =
        (has_opensky_creds(cfg) || cfg.opensky.allow_anonymous) && !cfg.opensky.bbox.is_empty();
    let opensky_reason = if has_opensky_creds(cfg) && cfg.opensky.bbox.is_empty() {
        "OpenSky live tracking disabled until OPENSKY_BBOX is set (credit-bounded)"
    } else {
        "OpenSky requires OAuth2 client credentials (or OPENSKY_ALLOW_ANONYMOUS=true) plus OPENSKY_BBOX; set OPENSKY_CLIENT_ID/SECRET"
    };

    let mut adapters = vec![
        adapter!(
            AdapterMeta::new("usgs", "USGS Earthquakes", 1, FetchClass::Live)
                .provider("USGS Earthquake Hazards Program")
                .license("Public domain (USGS)")
                .attribution("USGS Earthquake Hazards Program")
                .confidence(0.98)
                .refresh_ms(15 * MINUTE_MS),
            natural::usgs
        ),
        adapter!(
            AdapterMeta::new("nasa-eonet", "NASA EONET Hazards", 1, FetchClass::Live)
                .provider("NASA EONET")
                .license("Public domain (NASA)")
                .attribution("NASA Earth Observatory Natural Event Tracker")
                .confidence(0.9)
                .refresh_ms(15 * MINUTE_MS),
            natural::eonet
        ),
        adapter!(
            AdapterMeta::new(
                "nasa-firms",
                "NASA FIRMS Fires",
                1,
                if k.firms.is_empty() {
                    FetchClass::Disabled
                } else {
                    FetchClass::Live
                }
            )
            .provider("NASA FIRMS")
            .license("Public domain (NASA)")
            .attribution("NASA Fire Information for Resource Management System")
            .confidence(0.95)
            .refresh_ms(15 * MINUTE_MS)
            .requires(&["FIRMS_MAP_KEY"])
            .disabled_reason("FIRMS_MAP_KEY not set; satellite fire detections disabled"),
            natural::firms
        ),
        adapter!(
            AdapterMeta::new("volcanoes", "Global Disasters (GDACS)", 1, FetchClass::Live)
                .provider("GDACS (EC JRC) / Smithsonian GVP")
                .license("GDACS open data (EC JRC)")
                .attribution("GDACS Global Disaster Alert and Coordination System")
                .confidence(0.85)
                .refresh_ms(30 * MINUTE_MS),
            natural::volcanoes
        ),
        adapter!(
            AdapterMeta::new("noaa-weather", "NOAA Weather Alerts", 1, FetchClass::Live)
                .provider("NOAA National Weather Service")
                .license("Public domain (US Government)")
                .attribution("NOAA / National Weather Service")
                .confidence(0.95)
                .refresh_ms(15 * MINUTE_MS),
            natural::noaa_weather
        ),
        adapter!(
            AdapterMeta::new(
                "openaq",
                "OpenAQ Air Quality",
                1,
                if k.openaq.is_empty() {
                    FetchClass::Disabled
                } else {
                    FetchClass::Live
                }
            )
            .provider("OpenAQ")
            .license("CC BY 4.0 (OpenAQ)")
            .attribution("OpenAQ community")
            .confidence(0.85)
            .refresh_ms(30 * MINUTE_MS)
            .requires(&["OPENAQ_API_KEY"])
            .disabled_reason("OpenAQ v2 API retired (HTTP 410); set OPENAQ_API_KEY for the v3 API"),
            natural::openaq
        ),
        adapter!(
            AdapterMeta::new("noaa-swpc", "NOAA Space Weather", 1, FetchClass::Live)
                .provider("NOAA Space Weather Prediction Center")
                .license("Public domain (US Government)")
                .attribution("NOAA SWPC")
                .confidence(0.95)
                .refresh_ms(15 * MINUTE_MS)
                .notes("Marker plotted at the north pole as a global indicator"),
            natural::spaceweather
        ),
        adapter!(
            AdapterMeta::new("safecast", "Safecast Radiation", 1, FetchClass::Live)
                .provider("Safecast")
                .license("CC0 1.0 (Safecast)")
                .attribution("Safecast community radiation monitoring")
                .confidence(0.85)
                .refresh_ms(15 * MINUTE_MS),
            natural::safecast
        ),
        adapter!(
            AdapterMeta::new("adsb", "Military Aircraft (adsb.lol)", 2, FetchClass::Live)
                .provider("adsb.lol")
                .license("ODbL 1.0 (adsb.lol)")
                .attribution("adsb.lol community network (ODbL 1.0)")
                .confidence(0.85)
                .refresh_ms(15 * MINUTE_MS),
            transport::adsb
        ),
        adapter!(
            AdapterMeta::new("gdelt", "GDELT Conflict Events", 2, FetchClass::Live)
                .provider("GDELT Project")
                .license("GDELT terms of use (attribution)")
                .attribution("The GDELT Project")
                .confidence(0.7)
                .refresh_ms(15 * MINUTE_MS)
                .notes("GDELT 2.0 Events 15-min export (CAMEO conflict root codes 18-20); DOC 2.0 API rate-limits VPS requests"),
            strategic::gdelt
        ),
        adapter!(
            AdapterMeta::new("deepstate", "Ukraine Frontline", 2, FetchClass::Live)
                .provider("DeepState UA")
                .license("DeepState public map data")
                .attribution("DeepState UA")
                .confidence(0.8)
                .refresh_ms(15 * MINUTE_MS),
            strategic::deepstate
        ),
        adapter!(
            AdapterMeta::new("mil-bases", "Military Bases (OSM/Wikidata)", 2, FetchClass::Live)
                .provider("OpenStreetMap / Wikidata (CC0)")
                .license("ODbL 1.0 (OSM) / CC0 (Wikidata)")
                .attribution("OpenStreetMap contributors / Wikidata")
                .confidence(0.75)
                .refresh_ms(6 * HOUR_MS)
                .notes("Live OSM query with Wikidata SPARQL fallback when Overpass is saturated"),
            strategic::military_bases
        ),
        adapter!(
            AdapterMeta::new("carrier-ais", "Carrier Strike Groups (AIS)", 2, FetchClass::Disabled)
                .provider("AISStream.io (discontinued)")
                .license("AISStream terms (attribution)")
                .attribution("AISStream.io")
                .confidence(0.0)
                .refresh_ms(15 * MINUTE_MS)
                .disabled_reason("AISStream.io permanently shut down on 2026-12-31; live vessel WebSocket feed is unavailable"),
            transport::carriers
        ),
        adapter!(
            AdapterMeta::new(
                "acled",
                "ACLED Conflicts",
                2,
                if !k.acled.is_empty() && !k.acled_email.is_empty() {
                    FetchClass::Live
                } else {
                    FetchClass::Disabled
                }
            )
            .provider("ACLED")
            .license("ACLED terms of use (attribution, non-commercial)")
            .attribution("Armed Conflict Location & Event Data Project")
            .confidence(0.9)
            .refresh_ms(60 * MINUTE_MS)
            .requires(&["ACLED_API_KEY", "ACLED_EMAIL"])
            .disabled_reason("ACLED_API_KEY / ACLED_EMAIL not set; ACLED requires registration"),
            society::acled
        ),
        adapter!(
            AdapterMeta::new("celestrak", "Military Satellites (TLE)", 2, FetchClass::Delayed)
                .provider("CelesTrak")
                .license("CelesTrak public data (attribution)")
                .attribution("CelesTrak / Dr. T.S. Kelso")
                .confidence(0.9)
                .refresh_ms(60 * MINUTE_MS)
                .notes("Positions propagated from TLE elements; accuracy degrades with element age"),
            transport::celestrak
        ),
        adapter!(
            AdapterMeta::new(
                "opensky",
                "OpenSky Flights",
                3,
                if opensky_live {
                    FetchClass::Live
                } else {
                    FetchClass::Disabled
                }
            )
            .provider("OpenSky Network")
            .license("OpenSky Network terms (non-commercial, attribution)")
            .attribution("OpenSky Network")
            .confidence(0.9)
            .refresh_ms(15 * MINUTE_MS)
            .requires(&["OPENSKY_CLIENT_ID", "OPENSKY_CLIENT_SECRET"])
            .disabled_reason(opensky_reason),
            transport::opensky
        ),
        adapter!(
            AdapterMeta::new("aisstream", "Maritime Vessels (AISStream)", 3, FetchClass::Disabled)
                .provider("AISStream.io (discontinued)")
                .license("AISStream terms (attribution)")
                .attribution("AISStream.io")
                .confidence(0.0)
                .refresh_ms(15 * MINUTE_MS)
                .disabled_reason("AISStream.io permanently shut down on 2026-12-31; live vessel WebSocket feed is unavailable"),
            transport::maritime
        ),
        adapter!(
            AdapterMeta::new(
                "digitraffic-ais",
                "Maritime Vessels (Baltic AIS)",
                3,
                if cfg.features.digitraffic_ais_enabled {
                    FetchClass::Live
                } else {
                    FetchClass::Disabled
                }
            )
            .provider("Fintraffic DigiTraffic (Baltic Sea AIS)")
            .license("CC BY 4.0 (Fintraffic)")
            .attribution("Fintraffic / DigiTraffic Marine AIS")
            .confidence(0.9)
            .refresh_ms(15 * MINUTE_MS)
            .notes("Keyless live vessel positions covering the Baltic Sea (Finland and adjacent waters)")
            .disabled_reason("DIGITRAFFIC_AIS_ENABLED is false"),
            transport::digitraffic_ais
        ),
        adapter!(
            AdapterMeta::new(
                "gfw-fishing",
                "Fishing Activity (GFW)",
                3,
                if k.gfw.is_empty() {
                    FetchClass::Disabled
                } else {
                    FetchClass::Live
                }
            )
            .provider("Global Fishing Watch")
            .license("GFW API terms (attribution, non-commercial)")
            .attribution("Global Fishing Watch")
            .confidence(0.8)
            .refresh_ms(60 * MINUTE_MS)
            .requires(&["GFW_API_KEY"])
            .disabled_reason("GFW_API_KEY not set; Global Fishing Watch requires a registered token"),
            transport::gfw
        ),
        adapter!(
            AdapterMeta::new("amtrak", "Amtrak Trains", 3, FetchClass::Disabled)
                .provider("Amtrak public map feed")
                .license("Amtrak public feed (no explicit license)")
                .attribution("Amtrak")
                .confidence(0.0)
                .refresh_ms(15 * MINUTE_MS)
                .disabled_reason("Amtrak getTrainsData now returns an encrypted/obfuscated payload (verified 2026-09-27); no public parseable feed"),
            disabled_source
        ),
        adapter!(
            AdapterMeta::new("digitraffic", "Finnish Rail (DigiTraffic)", 3, FetchClass::Live)
                .provider("Fintraffic DigiTraffic")
                .license("CC BY 4.0 (Fintraffic)")
                .attribution("Fintraffic / DigiTraffic")
                .confidence(0.9)
                .refresh_ms(15 * MINUTE_MS),
            transport::digitraffic
        ),
        adapter!(
            AdapterMeta::new(
                "finnhub",
                "Markets & Defense ETFs (Finnhub)",
                4,
                if k.finnhub.is_empty() {
                    FetchClass::Disabled
                } else {
                    FetchClass::Live
                }
            )
            .provider("Finnhub")
            .license("Finnhub terms of service (free tier)")
            .attribution("Finnhub")
            .confidence(0.85)
            .refresh_ms(15 * MINUTE_MS)
            .requires(&["FINNHUB_API_KEY"])
            .disabled_reason("FINNHUB_API_KEY not set; ETF/defense quotes disabled"),
            economics::finnhub_vix
        ),
        adapter!(
            AdapterMeta::new("yahoo-finance", "Markets (Yahoo Finance)", 4, FetchClass::Delayed)
                .provider("Yahoo Finance (unofficial chart endpoint)")
                .license("Unofficial endpoint; Yahoo ToS applies")
                .attribution("Yahoo Finance")
                .confidence(0.6)
                .refresh_ms(15 * MINUTE_MS)
                .notes("Unofficial endpoint; no SLA. Markers at exchange cities are reference locations"),
            economics::yahoo_finance
        ),
        adapter!(
            AdapterMeta::new(
                "fred",
                "FRED Economic Series",
                4,
                if k.fred.is_empty() {
                    FetchClass::Disabled
                } else {
                    FetchClass::Live
                }
            )
            .provider("Federal Reserve Bank of St. Louis (FRED)")
            .license("FRED terms (attribution)")
            .attribution("FRED, Federal Reserve Bank of St. Louis")
            .confidence(0.95)
            .refresh_ms(6 * HOUR_MS)
            .requires(&["FRED_API_KEY"])
            .disabled_reason("FRED_API_KEY not set; macro series disabled"),
            economics::fred
        ),
        adapter!(
            AdapterMeta::new("us-treasury", "US Treasury Yield Curve", 4, FetchClass::Live)
                .provider("US Department of the Treasury")
                .license("Public domain (US Government)")
                .attribution("US Treasury")
                .confidence(0.95)
                .refresh_ms(6 * HOUR_MS),
            economics::us_treasury
        ),
        adapter!(
            AdapterMeta::new("bls", "BLS Employment", 4, FetchClass::Live)
                .provider("US Bureau of Labor Statistics")
                .license("Public domain (US Government)")
                .attribution("Bureau of Labor Statistics")
                .confidence(0.95)
                .refresh_ms(12 * HOUR_MS),
            economics::bls
        ),
        adapter!(
            AdapterMeta::new("ny-fed-gscpi", "Supply Chain Pressure (GSCPI)", 4, FetchClass::Disabled)
                .provider("Federal Reserve Bank of New York")
                .license("NY Fed public data (attribution)")
                .attribution("Federal Reserve Bank of New York")
                .confidence(0.0)
                .refresh_ms(24 * HOUR_MS)
                .disabled_reason("NY Fed publishes GSCPI only as XLSX; the documented file URL returns 404 as of 2026-09-27"),
            disabled_source
        ),
        adapter!(
            AdapterMeta::new("un-comtrade", "UN Comtrade", 4, FetchClass::Live)
                .provider("UN Comtrade")
                .license("UN Comtrade terms (attribution)")
                .attribution("United Nations Comtrade Database")
                .confidence(0.8)
                .refresh_ms(6 * HOUR_MS),
            economics::comtrade
        ),
        adapter!(
            AdapterMeta::new("usaspending", "USAspending", 4, FetchClass::Live)
                .provider("USAspending.gov")
                .license("Public domain (US Government)")
                .attribution("USAspending.gov")
                .confidence(0.9)
                .refresh_ms(12 * HOUR_MS),
            economics::usaspending
        ),
        adapter!(
            AdapterMeta::new(
                "eia",
                "EIA Energy",
                4,
                if k.eia.is_empty() {
                    FetchClass::Disabled
                } else {
                    FetchClass::Live
                }
            )
            .provider("US Energy Information Administration")
            .license("Public domain (US Government)")
            .attribution("US EIA")
            .confidence(0.9)
            .refresh_ms(12 * HOUR_MS)
            .requires(&["EIA_API_KEY"])
            .disabled_reason("EIA_API_KEY not set; EIA v2 API requires a free key"),
            economics::eia
        ),
        adapter!(
            AdapterMeta::new("polymarket", "Polymarket Prediction Markets", 4, FetchClass::Live)
                .provider("Polymarket Gamma API")
                .license("Polymarket API terms")
                .attribution("Polymarket")
                .confidence(0.75)
                .refresh_ms(15 * MINUTE_MS)
                .notes("No map marker: prediction markets are not geolocated"),
            society::polymarket
        ),
        adapter!(
            AdapterMeta::new("ofac", "OFAC Sanctions (SDN)", 4, FetchClass::Live)
                .provider("US Treasury OFAC")
                .license("Public domain (US Government)")
                .attribution("US Treasury Office of Foreign Assets Control")
                .confidence(0.9)
                .refresh_ms(24 * HOUR_MS),
            economics::ofac
        ),
        adapter!(
            AdapterMeta::new("cisa-kev", "CISA Known Exploited Vulnerabilities", 5, FetchClass::Live)
                .provider("CISA")
                .license("Public domain (US Government)")
                .attribution("CISA Known Exploited Vulnerabilities catalog")
                .confidence(0.95)
                .refresh_ms(6 * HOUR_MS),
            society::cisa_kev
        ),
        adapter!(
            AdapterMeta::new("opensanctions", "OpenSanctions", 5, FetchClass::Live)
                .provider("OpenSanctions")
                .license("CC BY 4.0 (OpenSanctions)")
                .attribution("OpenSanctions")
                .confidence(0.85)
                .refresh_ms(24 * HOUR_MS),
            economics::opensanctions
        ),
        adapter!(
            AdapterMeta::new(
                "cloudflare-radar",
                "Cloudflare Radar Outages",
                5,
                if k.cloudflare.is_empty() {
                    FetchClass::Disabled
                } else {
                    FetchClass::Live
                }
            )
            .provider("Cloudflare Radar")
            .license("Cloudflare Radar terms")
            .attribution("Cloudflare Radar")
            .confidence(0.8)
            .refresh_ms(60 * MINUTE_MS)
            .requires(&["CLOUDFLARE_API_TOKEN"])
            .disabled_reason("CLOUDFLARE_API_TOKEN not set; Radar outage annotations disabled"),
            society::cloudflare_radar
        ),
        adapter!(
            AdapterMeta::new("ioda", "Internet Outages (IODA)", 5, FetchClass::Live)
                .provider("Georgia Tech IODA")
                .license("IODA terms (attribution)")
                .attribution("Internet Outage Detection and Analysis (IODA), Georgia Tech")
                .confidence(0.8)
                .refresh_ms(15 * MINUTE_MS),
            society::ioda
        ),
        adapter!(
            AdapterMeta::new("who", "WHO Disease Outbreak News", 6, FetchClass::Live)
                .provider("World Health Organization")
                .license("WHO terms (attribution)")
                .attribution("World Health Organization")
                .confidence(0.85)
                .refresh_ms(60 * MINUTE_MS),
            society::who
        ),
        adapter!(
            AdapterMeta::new(
                "reliefweb",
                "ReliefWeb Humanitarian",
                6,
                if !k.reliefweb_appname.is_empty() {
                    FetchClass::Live
                } else {
                    FetchClass::Disabled
                }
            )
            .provider("ReliefWeb (UN OCHA)")
            .license("CC BY 4.0 (ReliefWeb)")
            .attribution("ReliefWeb / UN OCHA and report providers")
            .confidence(0.85)
            .refresh_ms(30 * MINUTE_MS)
            .requires(&["RELIEFWEB_APPNAME"])
            .disabled_reason("ReliefWeb v1 retired (410) and RSS is gated by AWS WAF; register a free RELIEFWEB_APPNAME for the official v2 API"),
            society::reliefweb
        ),
        adapter!(
            AdapterMeta::new("epa-radnet", "EPA RadNet", 6, FetchClass::Disabled)
                .provider("US EPA RadNet")
                .license("Public domain (US Government)")
                .attribution("US EPA RadNet")
                .confidence(0.0)
                .refresh_ms(60 * MINUTE_MS)
                .disabled_reason("EPA RadNet has no public live API (Envirofacts probes return 404 as of 2026-09-27); Safecast is the live radiation source"),
            disabled_source
        ),
        adapter!(
            AdapterMeta::new(
                "reddit",
                "Reddit OSINT",
                7,
                if !k.reddit_client_id.is_empty() && !k.reddit_client_secret.is_empty() {
                    FetchClass::Live
                } else {
                    FetchClass::Disabled
                }
            )
            .provider("Reddit (OAuth2 client credentials)")
            .license("Reddit API terms")
            .attribution("Reddit")
            .confidence(0.6)
            .refresh_ms(30 * MINUTE_MS)
            .requires(&["REDDIT_CLIENT_ID", "REDDIT_CLIENT_SECRET"])
            .disabled_reason("Unauthenticated reddit .json endpoints return 403 since 2026-05-28; set REDDIT_CLIENT_ID/SECRET for OAuth2 access"),
            society::reddit
        ),
        adapter!(
            AdapterMeta::new("bluesky", "Bluesky OSINT", 7, FetchClass::Live)
                .provider("Bluesky public API")
                .license("Public API; post content owned by authors")
                .attribution("Bluesky and post authors")
                .confidence(0.55)
                .refresh_ms(30 * MINUTE_MS)
                .notes("No map marker: posts are not geolocated"),
            society::bluesky
        ),
        adapter!(
            AdapterMeta::new("rss", "Global News Headlines (RSS)", 7, FetchClass::Live)
                .provider("BBC / Guardian / Al Jazeera / DW / France 24")
                .license("Per-feed terms (headlines and links only)")
                .attribution("BBC, The Guardian, Al Jazeera, DW, France 24")
                .confidence(0.6)
                .refresh_ms(15 * MINUTE_MS)
                .notes("No map marker: headlines are not geolocated"),
            society::rss
        ),
        adapter!(
            AdapterMeta::new("satnogs", "SatNOGS Ground Stations", 8, FetchClass::Live)
                .provider("SatNOGS Network")
                .license("SatNOGS open data (attribution)")
                .attribution("SatNOGS Network contributors")
                .confidence(0.8)
                .refresh_ms(6 * HOUR_MS),
            society::satnogs
        ),
        adapter!(
            AdapterMeta::new("tinygs", "TinyGS LoRa Stations", 8, FetchClass::Disabled)
                .provider("TinyGS")
                .license("TinyGS terms (attribution)")
                .attribution("TinyGS community")
                .confidence(0.0)
                .refresh_ms(6 * HOUR_MS)
                .disabled_reason("TinyGS public API endpoints return 404 as of 2026-09-27"),
            disabled_source
        ),
        adapter!(
            AdapterMeta::new("kiwisdr", "KiwiSDR Receivers", 8, FetchClass::Live)
                .provider("KiwiSDR receiver list (linkfanel)")
                .license("Public receiver list (linkfanel)")
                .attribution("KiwiSDR community / linkfanel.net")
                .confidence(0.7)
                .refresh_ms(6 * HOUR_MS),
            society::kiwisdr
        ),
        adapter!(
            AdapterMeta::new(
                "powerplants",
                "Power Plants (OSM)",
                8,
                if cfg.features.overpass_power_plants {
                    FetchClass::Live
                } else {
                    FetchClass::Disabled
                }
            )
            .provider("OpenStreetMap via Overpass API")
            .license("ODbL 1.0 (OpenStreetMap)")
            .attribution("OpenStreetMap contributors")
            .confidence(0.7)
            .refresh_ms(24 * HOUR_MS)
            .disabled_reason("OSM Overpass global power-plant queries time out on public instances (verified 2026-09-27); set ENABLE_OVERPASS_POWERPLANTS=true to opt in"),
            strategic::power_plants
        ),
        adapter!(
            AdapterMeta::new("datacenters", "Data Centers (PeeringDB)", 8, FetchClass::Live)
                .provider("PeeringDB")
                .license("PeeringDB terms (attribution)")
                .attribution("PeeringDB")
                .confidence(0.85)
                .refresh_ms(24 * HOUR_MS),
            strategic::datacenters
        ),
        adapter!(
            AdapterMeta::new("cctv-mesh", "Traffic Cameras", 8, FetchClass::Live)
                .provider("TfL / NYC DOT / Singapore LTA")
                .license("Public agency feeds (per-provider terms)")
                .attribution("Transport for London, NYC DOT, Singapore LTA")
                .confidence(0.7)
                .refresh_ms(30 * MINUTE_MS),
            strategic::cctv
        ),
        adapter!(
            AdapterMeta::new("overpass", "OSM Infrastructure (Taiwan sample)", 8, FetchClass::Live)
                .provider("OpenStreetMap via Overpass API")
                .license("ODbL 1.0 (OpenStreetMap)")
                .attribution("OpenStreetMap contributors")
                .confidence(0.7)
                .refresh_ms(6 * HOUR_MS)
                .notes("Single-region sample query inherited from TerraMind; not a global inventory"),
            strategic::overpass
        ),
        adapter!(
            AdapterMeta::new(
                "uspto",
                "Patent Intelligence",
                8,
                if k.patentsview.is_empty() {
                    FetchClass::Disabled
                } else {
                    FetchClass::Live
                }
            )
            .provider("PatentsView (USPTO)")
            .license("USPTO public data via PatentsView")
            .attribution("PatentsView / USPTO")
            .confidence(0.8)
            .refresh_ms(24 * HOUR_MS)
            .requires(&["PATENTSVIEW_API_KEY"])
            .disabled_reason("USPTO legacy endpoint returns HTML; PatentsView now requires PATENTSVIEW_API_KEY"),
            economics::uspto
        ),
    ];

    finalize(&mut adapters, cfg);
    adapters
}

pub fn build_engine_parts(cfg: &Arc<Config>) -> (Vec<Adapter>, HealthTracker) {
    let adapters = build_registry(cfg);
    let health = HealthTracker::new(&adapters.iter().map(|a| a.meta.clone()).collect::<Vec<_>>());
    (adapters, health)
}

#[cfg(test)]
mod policy_tests {
    use super::*;

    #[test]
    fn data_policy_classifies_layers() {
        assert_eq!(data_policy("datacenters").0, DataKind::Reference);
        assert_eq!(data_policy("mil-bases").0, DataKind::Reference);
        assert_eq!(data_policy("adsb").0, DataKind::Track);
        assert_eq!(data_policy("fred"), (DataKind::Series, None));
        assert_eq!(
            data_policy("safecast"),
            (DataKind::Signal, Some(2 * DAY_MS))
        );
        assert_eq!(
            data_policy("brand-new-source"),
            (DataKind::Signal, Some(30 * DAY_MS))
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn base_cfg() -> Arc<Config> {
        let mut cfg = Config::for_tests();
        cfg.keys = Default::default();
        cfg.aisstream.api_key.clear();
        cfg.features.carrier_mmsis.clear();
        cfg.features.overpass_power_plants = false;
        cfg.opensky.allow_anonymous = false;
        Arc::new(cfg)
    }

    #[test]
    fn registry_has_50_adapters_with_unique_ids() {
        let adapters = build_registry(&base_cfg());
        assert_eq!(adapters.len(), 50);
        let mut ids: Vec<_> = adapters.iter().map(|a| a.meta.id.clone()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 50);
    }

    #[test]
    fn missing_keys_disable_adapters_and_enabled_ones_have_no_disabled_reason() {
        let adapters = build_registry(&base_cfg());
        let firms = adapters.iter().find(|a| a.meta.id == "nasa-firms").unwrap();
        assert_eq!(firms.meta.fetch_class, FetchClass::Disabled);
        assert!(!firms.meta.missing_keys.is_empty());
        let usgs = adapters.iter().find(|a| a.meta.id == "usgs").unwrap();
        assert_eq!(usgs.meta.fetch_class, FetchClass::Live);
        assert!(usgs.meta.disabled_reason.is_none());
    }

    #[test]
    fn opensky_requires_bbox_even_with_credentials() {
        let mut cfg = (*base_cfg()).clone();
        cfg.opensky.client_id = "id".into();
        cfg.opensky.client_secret = "secret".into();
        let adapters = build_registry(&Arc::new(cfg.clone()));
        let opensky = adapters.iter().find(|a| a.meta.id == "opensky").unwrap();
        assert_eq!(opensky.meta.fetch_class, FetchClass::Disabled);
        assert!(opensky
            .meta
            .disabled_reason
            .as_deref()
            .unwrap()
            .contains("OPENSKY_BBOX"));
        cfg.opensky.bbox = "lamin=50&lomin=0&lamax=52&lomax=2".into();
        let adapters = build_registry(&Arc::new(cfg.clone()));
        let opensky = adapters.iter().find(|a| a.meta.id == "opensky").unwrap();
        assert_eq!(opensky.meta.fetch_class, FetchClass::Live);
        assert!(opensky.meta.missing_keys.is_empty());
        assert!(opensky.meta.disabled_reason.is_none());
    }

    #[test]
    fn anonymous_opensky_does_not_require_keys() {
        let mut cfg = (*base_cfg()).clone();
        cfg.opensky.allow_anonymous = true;
        cfg.opensky.bbox = "lamin=50&lomin=0&lamax=52&lomax=2".into();
        let adapters = build_registry(&Arc::new(cfg));
        let opensky = adapters.iter().find(|a| a.meta.id == "opensky").unwrap();
        assert_eq!(opensky.meta.fetch_class, FetchClass::Live);
        assert!(opensky.meta.missing_keys.is_empty());
    }

    #[test]
    fn key_present_uses_config_not_process_env() {
        let cfg = Config::from_env(|key| match key {
            "FIRMS_MAP_KEY" => Some("abc".into()),
            "HISTORY_DB_PATH" => Some(":memory:".into()),
            _ => None,
        });
        assert!(key_present(&cfg, "FIRMS_MAP_KEY"));
        assert!(!key_present(&base_cfg(), "FIRMS_MAP_KEY"));
        let _ = HashMap::<String, String>::new();
    }
}
