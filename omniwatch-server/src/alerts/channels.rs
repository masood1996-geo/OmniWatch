//! Alert delivery channels: generic/Discord webhook, Telegram and SMTP email.
//! Error messages never include URLs (webhook and Telegram URLs contain secrets).

use crate::config::SmtpConfig;
use crate::model::{iso, OmniEvent};
use chrono::Utc;
use futures_util::future::BoxFuture;
use lettre::message::header::ContentType;
use lettre::message::Mailbox;
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

use crate::sources::helpers::host_of;

pub type ChannelSendFn =
    Arc<dyn Fn(AlertPayload) -> BoxFuture<'static, Result<(), String>> + Send + Sync>;

#[derive(Clone)]
pub struct AlertChannel {
    pub id: String,
    pub label: String,
    pub send: ChannelSendFn,
}

#[derive(Debug, Clone)]
pub struct AlertPayload {
    pub rule_id: i64,
    pub rule_name: String,
    pub event: OmniEvent,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChannelInfo {
    pub id: String,
    pub label: String,
}

pub fn format_alert_text(rule_name: &str, event: &OmniEvent) -> String {
    let location = match &event.coordinates {
        Some(c) => format!("{:.3}, {:.3}", c.latitude, c.longitude),
        None => "no geolocation".to_string(),
    };
    let provider = event
        .provenance
        .as_ref()
        .map(|p| p.provider.clone())
        .unwrap_or_else(|| event.source.clone());
    let license = event
        .provenance
        .as_ref()
        .map(|p| p.license.clone())
        .unwrap_or_else(|| "n/a".to_string());
    format!(
        "[OmniWatch] {rule_name}\n{} — {}\nSource: {provider}\nLocation: {location}\nTime: {}\nLicense: {license}",
        event.severity.as_str().to_uppercase(),
        event.title,
        event
            .source_timestamp
            .as_deref()
            .unwrap_or(event.timestamp.as_str()),
    )
}

fn is_discord_webhook(url: &str) -> bool {
    Regex::new(r"discord(app)?\.com/api/webhooks")
        .map(|re| re.is_match(url))
        .unwrap_or(false)
}

async fn post_json(http: &reqwest::Client, url: &str, body: &Value) -> Result<(), String> {
    let res = http
        .post(url)
        .json(body)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| format!("request to {} failed: {}", host_of(url), e.without_url()))?;
    if !res.status().is_success() {
        return Err(format!("provider responded HTTP {}", res.status().as_u16()));
    }
    Ok(())
}

async fn send_smtp(
    smtp: &SmtpConfig,
    event: &OmniEvent,
    text: &str,
    rule_name: &str,
) -> Result<(), String> {
    let from = if smtp.from.is_empty() {
        smtp.user.clone()
    } else {
        smtp.from.clone()
    };
    let from: Mailbox = from
        .parse()
        .map_err(|e| format!("invalid SMTP_FROM/SMTP_USER mailbox: {e}"))?;
    let to: Mailbox = smtp
        .to
        .parse()
        .map_err(|e| format!("invalid ALERT_EMAIL_TO mailbox: {e}"))?;
    let email = Message::builder()
        .from(from)
        .to(to)
        .subject(format!(
            "[OmniWatch] {}: {}",
            event.severity.as_str().to_uppercase(),
            event.title.chars().take(120).collect::<String>()
        ))
        .header(ContentType::TEXT_PLAIN)
        .body(format!("{text}\n\nRule: {rule_name}"))
        .map_err(|e| format!("building email failed: {e}"))?;
    let mut builder = if smtp.port == 465 {
        AsyncSmtpTransport::<Tokio1Executor>::relay(&smtp.host)
            .map_err(|e| format!("SMTP relay config failed: {e}"))?
    } else {
        AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&smtp.host)
            .map_err(|e| format!("SMTP STARTTLS config failed: {e}"))?
    };
    builder = builder.port(smtp.port);
    if !smtp.user.is_empty() {
        builder = builder.credentials(Credentials::new(smtp.user.clone(), smtp.pass.clone()));
    }
    let transport = builder.build();
    transport
        .send(email)
        .await
        .map_err(|e| format!("SMTP send failed: {e}"))?;
    Ok(())
}

pub fn build_channels(cfg: &crate::config::Config, http: &reqwest::Client) -> Vec<AlertChannel> {
    let mut channels = Vec::new();
    if !cfg.alert_webhook_url.is_empty() {
        let url = cfg.alert_webhook_url.clone();
        let is_discord = is_discord_webhook(&url);
        let client = http.clone();
        channels.push(AlertChannel {
            id: "webhook".to_string(),
            label: if is_discord {
                "Discord webhook".to_string()
            } else {
                "Generic webhook".to_string()
            },
            send: Arc::new(move |payload| {
                let url = url.clone();
                let client = client.clone();
                Box::pin(async move {
                    let event = &payload.event;
                    let provider = event
                        .provenance
                        .as_ref()
                        .map(|p| p.provider.clone())
                        .unwrap_or_else(|| event.source.clone());
                    let license = event
                        .provenance
                        .as_ref()
                        .map(|p| p.license.clone())
                        .unwrap_or_else(|| "n/a".to_string());
                    let body = if is_discord {
                        let description = event
                            .metadata
                            .get("correlation")
                            .and_then(Value::as_str)
                            .unwrap_or(payload.text.as_str())
                            .to_string();
                        json!({
                            "content": payload.text,
                            "embeds": [{
                                "title": event.title.chars().take(250).collect::<String>(),
                                "description": description,
                                "color": 0xff0000,
                                "fields": [
                                    {"name": "Severity", "value": event.severity.as_str(), "inline": true},
                                    {"name": "Source", "value": provider, "inline": true},
                                    {"name": "License", "value": license, "inline": false},
                                ],
                                "timestamp": iso(Utc::now()),
                            }],
                        })
                    } else {
                        json!({
                            "text": payload.text,
                            "event": event,
                            "severity": event.severity,
                            "source": provider,
                        })
                    };
                    post_json(&client, &url, &body).await
                })
            }),
        });
    }
    if !cfg.telegram_bot_token.is_empty() && !cfg.telegram_chat_id.is_empty() {
        let token = cfg.telegram_bot_token.clone();
        let chat_id = cfg.telegram_chat_id.clone();
        let client = http.clone();
        channels.push(AlertChannel {
            id: "telegram".to_string(),
            label: "Telegram".to_string(),
            send: Arc::new(move |payload| {
                let url = format!("https://api.telegram.org/bot{token}/sendMessage");
                let chat_id = chat_id.clone();
                let client = client.clone();
                Box::pin(async move {
                    post_json(
                        &client,
                        &url,
                        &json!({"chat_id": chat_id, "text": payload.text}),
                    )
                    .await
                })
            }),
        });
    }
    if !cfg.smtp.host.is_empty() && !cfg.smtp.to.is_empty() {
        let smtp = cfg.smtp.clone();
        channels.push(AlertChannel {
            id: "email".to_string(),
            label: "Email (SMTP)".to_string(),
            send: Arc::new(move |payload| {
                let smtp = smtp.clone();
                Box::pin(async move {
                    send_smtp(&smtp, &payload.event, &payload.text, &payload.rule_name).await
                })
            }),
        });
    }
    channels
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Severity;

    #[test]
    fn formats_alert_with_provenance() {
        let event = OmniEvent::new("x", "usgs", "M 5.0", Severity::Major, "earthquake")
            .coords(Some(crate::model::Coordinates {
                longitude: 1.2356,
                latitude: 2.3456,
            }))
            .source_time(Some("2026-09-27T10:00:00.000Z".into()));
        let text = format_alert_text("Watch", &event);
        assert!(text.contains("[OmniWatch] Watch"));
        assert!(text.contains("MAJOR — M 5.0"));
        assert!(text.contains("2.346, 1.236"));
        assert!(text.contains("Source: usgs"));
        assert!(text.contains("License: n/a"));
    }

    #[test]
    fn detects_discord_webhooks() {
        assert!(is_discord_webhook("https://discord.com/api/webhooks/1/x"));
        assert!(is_discord_webhook(
            "https://discordapp.com/api/webhooks/1/x"
        ));
        assert!(!is_discord_webhook("https://example.test/hook"));
    }
}
