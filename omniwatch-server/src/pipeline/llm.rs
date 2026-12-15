//! Local/remote Ollama chat + correlation. Untrusted provider content is never
//! interpreted as instructions; LLM correlation can only escalate known candidate ids.

use crate::config::Config;
use crate::live::SharedClients;
use crate::model::{FetchClass, OmniEvent, Severity};
use anyhow::anyhow;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::atomic::Ordering;

/// After a failed correlation call, skip further calls for this long (the TypeScript
/// version retried on every sweep and could add 20s latency to each one).
pub const CORRELATION_COOLDOWN_MS: i64 = 5 * 60 * 1000;
const CORRELATION_SYSTEM_PROMPT: &str = "You are OmniWatch AI. You detect tactical anomalies by observing geographical JSON data. If a fire overlaps with a conflict zone, or a shallow earthquake happens near a military event, flag it. Respond ONLY with a JSON array of objects of the form {\"id\": \"<event id>\", \"reason\": \"<short reason>\"} for events that are critical anomalies. If nothing is anomalous, respond with [].";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorrelationFlag {
    pub id: String,
    pub reason: String,
}

pub fn parse_correlation_response(content: &str) -> Vec<CorrelationFlag> {
    let Ok(parsed) = serde_json::from_str::<Value>(content) else {
        return Vec::new();
    };
    let raw: &[Value] = if let Some(arr) = parsed.as_array() {
        arr.as_slice()
    } else if let Some(arr) = parsed.get("flags").and_then(Value::as_array) {
        arr.as_slice()
    } else {
        return Vec::new();
    };
    let mut flags = Vec::new();
    for item in raw {
        if let Some(id) = item.as_str() {
            flags.push(CorrelationFlag {
                id: id.to_string(),
                reason: "Flagged by correlation model".to_string(),
            });
        } else if let Some(id) = item.get("id").and_then(Value::as_str) {
            let reason = item
                .get("reason")
                .map(push_value_string)
                .unwrap_or_else(|| "Flagged by correlation model".to_string());
            flags.push(CorrelationFlag {
                id: id.to_string(),
                reason: reason.chars().take(300).collect(),
            });
        }
        if flags.len() >= 25 {
            break;
        }
    }
    flags
}

fn push_value_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Escalate only events that were sent to the model, and only once. The original
/// severity is preserved in metadata so the change remains auditable.
pub fn apply_correlation(
    events: &mut [OmniEvent],
    flags: &[CorrelationFlag],
    allowed: &HashSet<String>,
) -> usize {
    let mut applied = 0usize;
    for flag in flags {
        if !allowed.contains(&flag.id) {
            continue;
        }
        let Some(event) = events.iter_mut().find(|e| e.id == flag.id) else {
            continue;
        };
        let original = event.severity;
        if original != Severity::Critical {
            if let Some(meta) = event.metadata.as_object_mut() {
                meta.insert(
                    "correlationOriginalSeverity".to_string(),
                    json!(original.as_str()),
                );
            }
        }
        event.severity = Severity::Critical;
        if let Some(meta) = event.metadata.as_object_mut() {
            meta.insert("correlation".to_string(), json!(flag.reason.as_str()));
        }
        applied += 1;
    }
    applied
}

async fn ollama_chat(
    clients: &SharedClients,
    cfg: &Config,
    messages: Value,
    format_json: bool,
    timeout_ms: u64,
) -> anyhow::Result<String> {
    let host = cfg.ollama_host.trim_end_matches('/');
    let url = format!("{host}/api/chat");
    let mut body = json!({
        "model": cfg.ollama_model,
        "messages": messages,
        "stream": false,
    });
    if format_json {
        body["format"] = json!("json");
    }
    let mut headers: Vec<(&str, &str)> = vec![("Content-Type", "application/json")];
    let bearer;
    if !cfg.ollama_api_key.is_empty() {
        bearer = format!("Bearer {}", cfg.ollama_api_key);
        headers.push(("Authorization", bearer.as_str()));
    }
    let text =
        crate::sources::helpers::post_json_text(&clients.http, &url, &body, &headers, timeout_ms)
            .await?;
    let data: Value =
        serde_json::from_str(&text).map_err(|e| anyhow!("invalid Ollama response: {e}"))?;
    Ok(data
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string())
}

/// Ask the configured Ollama model a single chat question (used by POST /api/chat).
pub async fn complete_chat(
    clients: &SharedClients,
    cfg: &Config,
    system: &str,
    user: &str,
    timeout_ms: u64,
) -> anyhow::Result<String> {
    let content = ollama_chat(
        clients,
        cfg,
        json!([
            {"role": "system", "content": system},
            {"role": "user", "content": user}
        ]),
        false,
        timeout_ms,
    )
    .await?;
    if content.is_empty() {
        Ok("[No response]".to_string())
    } else {
        Ok(content)
    }
}

pub async fn evaluate_intelligence(
    clients: &SharedClients,
    cfg: &Config,
    events: Vec<OmniEvent>,
) -> Vec<OmniEvent> {
    if !cfg.llm_correlation_enabled {
        return events;
    }
    let candidate_indices: Vec<usize> = events
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            matches!(
                e.event_type.as_str(),
                "fire" | "firmsfire" | "conflict" | "earthquake"
            ) && matches!(
                e.provenance.as_ref().map(|p| p.fetch_class),
                Some(FetchClass::Live) | Some(FetchClass::Delayed)
            )
        })
        .map(|(i, _)| i)
        .collect();
    if candidate_indices.len() < 5 {
        return events;
    }
    let now_ms = chrono::Utc::now().timestamp_millis();
    if now_ms < clients.llm_correlation_backoff_until.load(Ordering::SeqCst) {
        return events;
    }

    let candidates: Vec<Value> = candidate_indices
        .iter()
        .take(25)
        .map(|i| {
            let e = &events[*i];
            json!({
                "id": e.id,
                "title": e.title.chars().take(200).collect::<String>(),
                "severity": e.severity,
                "eventType": e.event_type,
                "source": e.source,
                "sourceTimestamp": e.source_timestamp,
                "lat": e.coordinates.map(|c| c.latitude),
                "lon": e.coordinates.map(|c| c.longitude),
            })
        })
        .collect();
    let messages = json!([
        {"role": "system", "content": CORRELATION_SYSTEM_PROMPT},
        {"role": "user", "content": serde_json::to_string(&candidates).unwrap_or_else(|_| "[]".to_string())}
    ]);
    match ollama_chat(clients, cfg, messages, true, 20_000).await {
        Ok(content) => {
            clients
                .llm_correlation_backoff_until
                .store(0, Ordering::SeqCst);
            let flags = parse_correlation_response(&content);
            if flags.is_empty() {
                return events;
            }
            let allowed: HashSet<String> = candidate_indices
                .iter()
                .take(25)
                .map(|i| events[*i].id.clone())
                .collect();
            let mut events = events;
            let applied = apply_correlation(&mut events, &flags, &allowed);
            if applied > 0 {
                tracing::info!("[LLM] Correlation flags applied: {applied}");
            }
            events
        }
        Err(err) => {
            clients
                .llm_correlation_backoff_until
                .store(now_ms + CORRELATION_COOLDOWN_MS, Ordering::SeqCst);
            tracing::warn!("[LLM] Correlation skipped ({err}); continuing without AI flags");
            events
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(id: &str, severity: Severity) -> OmniEvent {
        OmniEvent {
            id: id.into(),
            source: "test".into(),
            title: id.into(),
            severity,
            coordinates: None,
            timestamp: "2026-09-27T10:00:00.000Z".into(),
            source_timestamp: None,
            fetched_at: None,
            event_type: "conflict".into(),
            metadata: json!({}),
            provenance: None,
        }
    }

    #[test]
    fn parses_both_response_shapes() {
        let flags = parse_correlation_response(r#"[{"id":"a","reason":"overlap"},"b"]"#);
        assert_eq!(flags.len(), 2);
        assert_eq!(flags[0].reason, "overlap");
        let flags = parse_correlation_response(r#"{"flags":[{"id":"c","reason":"x"}]}"#);
        assert_eq!(flags[0].id, "c");
        assert!(parse_correlation_response("not json").is_empty());
    }

    #[test]
    fn only_allowed_ids_are_escalated_and_original_is_preserved() {
        let mut events = vec![event("a", Severity::Minor), event("b", Severity::Major)];
        let allowed: HashSet<String> = ["a".to_string()].into_iter().collect();
        let flags = vec![
            CorrelationFlag {
                id: "a".into(),
                reason: "overlap".into(),
            },
            CorrelationFlag {
                id: "b".into(),
                reason: "not sent to model".into(),
            },
        ];
        let applied = apply_correlation(&mut events, &flags, &allowed);
        assert_eq!(applied, 1);
        assert_eq!(events[0].severity, Severity::Critical);
        assert_eq!(events[0].metadata["correlation"], "overlap");
        assert_eq!(events[0].metadata["correlationOriginalSeverity"], "minor");
        assert_eq!(events[1].severity, Severity::Major);
    }
}
