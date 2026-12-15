//! Environment configuration. All values are validated/clamped here so a typo
//! (e.g. `REFRESH_INTERVAL_MINUTES=0`) cannot spin the sweep loop or crash the server.

use std::collections::HashMap;

#[derive(Debug, Clone, Default)]
pub struct SmtpConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub pass: String,
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, Default)]
pub struct OpenSkyConfig {
    pub client_id: String,
    pub client_secret: String,
    pub bbox: String,
    pub allow_anonymous: bool,
}

#[derive(Debug, Clone)]
pub struct AisStreamConfig {
    pub api_key: String,
    pub bbox_json: String,
    pub snapshot_ttl_ms: u64,
}

impl Default for AisStreamConfig {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            bbox_json: String::new(),
            snapshot_ttl_ms: 10 * 60 * 1000,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct KeysConfig {
    pub firms: String,
    pub fred: String,
    pub finnhub: String,
    pub eia: String,
    pub acled: String,
    pub acled_email: String,
    pub cloudflare: String,
    pub gfw: String,
    pub openaq: String,
    pub patentsview: String,
    pub reddit_client_id: String,
    pub reddit_client_secret: String,
}

#[derive(Debug, Clone)]
pub struct FeaturesConfig {
    pub overpass_power_plants: bool,
    pub carrier_mmsis: Vec<String>,
    pub kiwisdr_url: String,
}

impl Default for FeaturesConfig {
    fn default() -> Self {
        Self {
            overpass_power_plants: false,
            carrier_mmsis: Vec::new(),
            kiwisdr_url: "http://rx.linkfanel.net/kiwisdr_com.js".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub env_name: String,
    pub port: u16,
    pub refresh_interval_ms: u64,
    pub cors_origin: Option<String>,
    pub trust_proxy: bool,
    pub admin_api_key: String,
    pub require_api_key: bool,
    pub rate_limit_per_min: u32,
    pub chat_rate_limit_per_min: u32,
    pub max_sse_clients: usize,
    pub history_db_path: String,
    pub history_retention_days: u32,
    pub ollama_host: String,
    pub ollama_model: String,
    pub ollama_api_key: String,
    pub llm_correlation_enabled: bool,
    pub chat_enabled: bool,
    pub alert_webhook_url: String,
    pub telegram_bot_token: String,
    pub telegram_chat_id: String,
    pub smtp: SmtpConfig,
    pub opensky: OpenSkyConfig,
    pub aisstream: AisStreamConfig,
    pub keys: KeysConfig,
    pub features: FeaturesConfig,
    pub adapter_timeout_ms: u64,
    pub hsts: bool,
}

fn truthy(value: Option<String>, fallback: bool) -> bool {
    match value {
        None => fallback,
        Some(v) if v.trim().is_empty() => fallback,
        Some(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
    }
}

fn number(value: Option<String>, fallback: u64, min: u64, max: u64) -> u64 {
    value
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|n| n.is_finite())
        .map(|n| n.round() as i64)
        .unwrap_or(fallback as i64)
        .clamp(min as i64, max as i64) as u64
}

fn opt_text(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Default DB location: the `data/` directory beside the crate, matching the v2 server
/// layout, so an existing database is picked up even when `npm start` runs from the repo root.
fn default_history_db_path() -> String {
    if let Some(dir) = option_env!("CARGO_MANIFEST_DIR") {
        let base = std::path::Path::new(dir);
        if base.exists() {
            return base
                .join("data")
                .join("omniwatch.db")
                .to_string_lossy()
                .into_owned();
        }
    }
    "data/omniwatch.db".to_string()
}

impl Config {
    pub fn production(&self) -> bool {
        self.env_name == "production"
    }

    /// Load dotenv files (cwd `.env`, then the server directory's `.env`) and read the environment.
    pub fn load() -> Self {
        let _ = dotenvy::dotenv();
        if let Some(dir) = option_env!("CARGO_MANIFEST_DIR") {
            let candidate = std::path::Path::new(dir).join(".env");
            if candidate.exists() {
                let _ = dotenvy::from_path(candidate);
            }
        }
        Self::from_env(|k| std::env::var(k).ok())
    }

    pub fn from_env<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let get = |k: &str| lookup(k);
        let env_name = opt_text(get("OMNIWATCH_ENV"))
            .or_else(|| opt_text(get("NODE_ENV")))
            .unwrap_or_else(|| "development".to_string());
        let production = env_name == "production";

        let cors_origin = match get("CORS_ORIGIN") {
            None => {
                if production {
                    None
                } else {
                    Some("*".to_string())
                }
            }
            Some(v) => opt_text(Some(v)),
        };

        let webhook = opt_text(get("ALERT_WEBHOOK_URL"))
            .or_else(|| opt_text(get("DISCORD_WEBHOOK_URL")))
            .unwrap_or_default();

        let carrier_mmsis = get("CARRIER_MMSIS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        Self {
            env_name,
            port: number(get("PORT"), 4100, 1, 65535) as u16,
            refresh_interval_ms: number(get("REFRESH_INTERVAL_MINUTES"), 15, 1, 24 * 60)
                * 60
                * 1000,
            cors_origin,
            trust_proxy: truthy(get("TRUST_PROXY"), false),
            admin_api_key: opt_text(get("ADMIN_API_KEY")).unwrap_or_default(),
            require_api_key: truthy(get("REQUIRE_API_KEY"), false),
            rate_limit_per_min: number(get("RATE_LIMIT_PER_MIN"), 120, 1, 1_000_000) as u32,
            chat_rate_limit_per_min: number(get("CHAT_RATE_LIMIT_PER_MIN"), 10, 1, 1_000_000)
                as u32,
            max_sse_clients: number(get("MAX_SSE_CLIENTS"), 50, 1, 100_000) as usize,
            history_db_path: opt_text(get("HISTORY_DB_PATH"))
                .unwrap_or_else(default_history_db_path),
            history_retention_days: number(get("HISTORY_RETENTION_DAYS"), 30, 1, 3650) as u32,
            ollama_host: opt_text(get("OLLAMA_HOST"))
                .unwrap_or_else(|| "http://127.0.0.1:11434".to_string()),
            ollama_model: opt_text(get("OLLAMA_MODEL")).unwrap_or_else(|| "gemma3:27b".to_string()),
            ollama_api_key: opt_text(get("OLLAMA_API_KEY")).unwrap_or_default(),
            llm_correlation_enabled: truthy(get("LLM_CORRELATION_ENABLED"), true),
            chat_enabled: truthy(get("CHAT_ENABLED"), true),
            alert_webhook_url: webhook,
            telegram_bot_token: opt_text(get("TELEGRAM_BOT_TOKEN")).unwrap_or_default(),
            telegram_chat_id: opt_text(get("TELEGRAM_CHAT_ID")).unwrap_or_default(),
            smtp: SmtpConfig {
                host: opt_text(get("SMTP_HOST")).unwrap_or_default(),
                port: number(get("SMTP_PORT"), 587, 1, 65535) as u16,
                user: opt_text(get("SMTP_USER")).unwrap_or_default(),
                pass: get("SMTP_PASS").unwrap_or_default(),
                from: opt_text(get("SMTP_FROM")).unwrap_or_default(),
                to: opt_text(get("ALERT_EMAIL_TO")).unwrap_or_default(),
            },
            opensky: OpenSkyConfig {
                client_id: opt_text(get("OPENSKY_CLIENT_ID")).unwrap_or_default(),
                client_secret: opt_text(get("OPENSKY_CLIENT_SECRET")).unwrap_or_default(),
                bbox: opt_text(get("OPENSKY_BBOX")).unwrap_or_default(),
                allow_anonymous: truthy(get("OPENSKY_ALLOW_ANONYMOUS"), false),
            },
            aisstream: AisStreamConfig {
                api_key: opt_text(get("AISSTREAM_API_KEY")).unwrap_or_default(),
                bbox_json: get("AISSTREAM_BBOXES").unwrap_or_default(),
                snapshot_ttl_ms: number(
                    get("AIS_SNAPSHOT_TTL_MS"),
                    10 * 60 * 1000,
                    5_000,
                    24 * 60 * 60 * 1000,
                ),
            },
            keys: KeysConfig {
                firms: opt_text(get("FIRMS_MAP_KEY")).unwrap_or_default(),
                fred: opt_text(get("FRED_API_KEY")).unwrap_or_default(),
                finnhub: opt_text(get("FINNHUB_API_KEY")).unwrap_or_default(),
                eia: opt_text(get("EIA_API_KEY")).unwrap_or_default(),
                acled: opt_text(get("ACLED_API_KEY")).unwrap_or_default(),
                acled_email: opt_text(get("ACLED_EMAIL")).unwrap_or_default(),
                cloudflare: opt_text(get("CLOUDFLARE_API_TOKEN")).unwrap_or_default(),
                gfw: opt_text(get("GFW_API_KEY")).unwrap_or_default(),
                openaq: opt_text(get("OPENAQ_API_KEY")).unwrap_or_default(),
                patentsview: opt_text(get("PATENTSVIEW_API_KEY")).unwrap_or_default(),
                reddit_client_id: opt_text(get("REDDIT_CLIENT_ID")).unwrap_or_default(),
                reddit_client_secret: opt_text(get("REDDIT_CLIENT_SECRET")).unwrap_or_default(),
            },
            features: FeaturesConfig {
                overpass_power_plants: truthy(get("ENABLE_OVERPASS_POWERPLANTS"), false),
                carrier_mmsis,
                kiwisdr_url: opt_text(get("KIWISDR_URL"))
                    .unwrap_or_else(|| "http://rx.linkfanel.net/kiwisdr_com.js".to_string()),
            },
            adapter_timeout_ms: number(get("ADAPTER_TIMEOUT_MS"), 60_000, 1_000, 300_000),
            hsts: truthy(get("HSTS"), false),
        }
    }

    /// Deterministic defaults for tests; every field is public and can be overridden.
    pub fn for_tests() -> Self {
        let mut map: HashMap<&str, &str> = HashMap::new();
        map.insert("NODE_ENV", "test");
        map.insert("CORS_ORIGIN", "*");
        map.insert("RATE_LIMIT_PER_MIN", "1000");
        map.insert("CHAT_RATE_LIMIT_PER_MIN", "1000");
        map.insert("HISTORY_DB_PATH", ":memory:");
        map.insert("LLM_CORRELATION_ENABLED", "false");
        Self::from_env(|k| map.get(k).map(|v| (*v).to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(pairs: &[(&str, &str)]) -> Config {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Config::from_env(|k| map.get(k).cloned())
    }

    #[test]
    fn clamps_bad_numbers() {
        let c = cfg(&[
            ("REFRESH_INTERVAL_MINUTES", "0"),
            ("HISTORY_RETENTION_DAYS", "-5"),
        ]);
        assert_eq!(c.refresh_interval_ms, 60_000);
        assert_eq!(c.history_retention_days, 1);
        assert_eq!(c.rate_limit_per_min, 120);
    }

    #[test]
    fn cors_defaults_differ_by_env() {
        assert_eq!(cfg(&[]).cors_origin.as_deref(), Some("*"));
        assert_eq!(cfg(&[("NODE_ENV", "production")]).cors_origin, None);
        assert_eq!(
            cfg(&[
                ("NODE_ENV", "production"),
                ("CORS_ORIGIN", "https://a.example")
            ])
            .cors_origin
            .as_deref(),
            Some("https://a.example")
        );
    }

    #[test]
    fn env_name_uses_node_env_as_fallback() {
        let c = cfg(&[("NODE_ENV", "production")]);
        assert!(c.production());
    }

    #[test]
    fn default_history_db_resolves_next_to_the_crate() {
        let c = cfg(&[]);
        assert!(
            std::path::Path::new(&c.history_db_path).ends_with("data/omniwatch.db"),
            "unexpected default: {}",
            c.history_db_path
        );
    }
}
