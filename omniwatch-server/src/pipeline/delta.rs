//! Delta between the current and previous sweep.

use crate::model::OmniEvent;
use serde::Serialize;
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeltaCounts {
    pub new: usize,
    pub removed: usize,
    pub escalated: usize,
    pub total: usize,
}

#[derive(Debug, Clone)]
pub struct DeltaResult {
    pub new_events: Vec<OmniEvent>,
    pub removed_events: Vec<OmniEvent>,
    pub escalated_events: Vec<OmniEvent>,
    pub counts: DeltaCounts,
}

pub fn compute_delta(current: &[OmniEvent], previous: &[OmniEvent]) -> DeltaResult {
    let prev_by_id: HashMap<&str, &OmniEvent> =
        previous.iter().map(|e| (e.id.as_str(), e)).collect();
    let curr_ids: std::collections::HashSet<&str> = current.iter().map(|e| e.id.as_str()).collect();

    let new_events: Vec<OmniEvent> = current
        .iter()
        .filter(|e| !prev_by_id.contains_key(e.id.as_str()))
        .cloned()
        .collect();
    let removed_events: Vec<OmniEvent> = previous
        .iter()
        .filter(|e| !curr_ids.contains(e.id.as_str()))
        .cloned()
        .collect();
    let escalated_events: Vec<OmniEvent> = current
        .iter()
        .filter(|e| {
            prev_by_id
                .get(e.id.as_str())
                .map(|prev| e.severity.rank() > prev.severity.rank())
                .unwrap_or(false)
        })
        .cloned()
        .collect();

    DeltaResult {
        counts: DeltaCounts {
            new: new_events.len(),
            removed: removed_events.len(),
            escalated: escalated_events.len(),
            total: current.len(),
        },
        new_events,
        removed_events,
        escalated_events,
    }
}

pub fn is_new_event(event: &OmniEvent, previous: &[OmniEvent]) -> bool {
    !previous.iter().any(|p| p.id == event.id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Severity;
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
            kind: crate::model::DataKind::Signal,
            metadata: json!({}),
            provenance: None,
        }
    }

    #[test]
    fn computes_new_removed_and_escalated() {
        let prev = vec![event("a", Severity::Minor), event("b", Severity::Major)];
        let curr = vec![event("a", Severity::Critical), event("c", Severity::Minor)];
        let delta = compute_delta(&curr, &prev);
        assert_eq!(delta.counts.new, 1);
        assert_eq!(delta.counts.removed, 1);
        assert_eq!(delta.counts.escalated, 1);
        assert_eq!(delta.counts.total, 2);
        assert_eq!(delta.new_events[0].id, "c");
        assert_eq!(delta.removed_events[0].id, "b");
        assert_eq!(delta.escalated_events[0].id, "a");
    }

    #[test]
    fn empty_previous_marks_everything_new() {
        let delta = compute_delta(&[event("a", Severity::Minor)], &[]);
        assert_eq!(delta.counts.new, 1);
        assert_eq!(delta.counts.escalated, 0);
        assert!(!is_new_event(
            &event("a", Severity::Minor),
            &[event("a", Severity::Minor)]
        ));
    }
}
