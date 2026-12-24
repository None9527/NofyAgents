//! Storage-independent measurement of real committed model-call overlap.
//! No wall-clock duration claim is derived from cursor order. Incomplete,
//! ambiguous or oversized traces do not produce a concurrency witness.
use nofy_agent_runtime::events::{EventEnvelope, RunEvent};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const MAX_SPANS: usize = 4096;
const MAX_WITNESSES: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSpanEvidence {
    pub run_id: String,
    pub start_cursor: u64,
    pub end_cursor: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOverlapEvidence {
    pub root_evidence_digest: String,
    pub peak_completed_overlap: usize,
    pub completed_spans: usize,
    /// Distinct completed run spans whose intervals have a common cursor cut.
    pub witnesses: Vec<ModelSpanEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_fan_in: Option<crate::workflow_handoff::WorkflowFanInEvidence>,
}

#[derive(Default)]
pub(crate) struct ModelOverlapTracker {
    pending: BTreeMap<String, u64>,
    spans: Vec<ModelSpanEvidence>,
    invalid: bool,
}
impl ModelOverlapTracker {
    pub(crate) fn observe(&mut self, event: &EventEnvelope) {
        if self.invalid {
            return;
        }
        match event.event {
            RunEvent::ModelStarted { .. } => {
                if self.pending.len() >= MAX_WITNESSES
                    || self
                        .pending
                        .insert(event.scope.run_id.clone(), event.cursor)
                        .is_some()
                {
                    self.invalid = true;
                }
            }
            RunEvent::ModelCompleted { .. } => {
                if let Some(start) = self.pending.remove(&event.scope.run_id)
                    && start < event.cursor
                    && self.spans.len() < MAX_SPANS
                {
                    self.spans.push(ModelSpanEvidence {
                        run_id: event.scope.run_id.clone(),
                        start_cursor: start,
                        end_cursor: event.cursor,
                    });
                } else {
                    self.invalid = true;
                }
            }
            _ => {}
        }
    }
    pub(crate) fn finish(mut self, root_digest: &str) -> Option<ModelOverlapEvidence> {
        if self.invalid || !self.pending.is_empty() || self.spans.is_empty() {
            return None;
        }
        self.spans.sort_by_key(|s| s.start_cursor);
        let mut active: BTreeMap<u64, &ModelSpanEvidence> = BTreeMap::new();
        let mut peak = Vec::new();
        for span in &self.spans {
            while active
                .first_key_value()
                .is_some_and(|(end, _)| *end <= span.start_cursor)
            {
                active.pop_first();
            }
            if active.insert(span.end_cursor, span).is_some() || active.len() > MAX_WITNESSES {
                return None;
            }
            if active.len() > peak.len() {
                peak = active.values().map(|s| (*s).clone()).collect();
            }
        }
        Some(ModelOverlapEvidence {
            root_evidence_digest: root_digest.into(),
            peak_completed_overlap: peak.len(),
            completed_spans: self.spans.len(),
            witnesses: peak,
            workflow_fan_in: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nofy_agent_runtime::events::EventScope;
    fn event(id: &str, cursor: u64, start: bool) -> EventEnvelope {
        EventEnvelope {
            version: 1,
            cursor,
            timestamp_ms: 0,
            scope: EventScope {
                root_run_id: "root".into(),
                run_id: id.into(),
                thread_id: id.into(),
                parent_run_id: None,
                node_id: None,
                agent: id.into(),
            },
            event: if start {
                RunEvent::ModelStarted { step: 0 }
            } else {
                RunEvent::ModelCompleted {
                    output: String::new(),
                }
            },
        }
    }
    #[test]
    fn old_overlap_projection_does_not_gain_fan_in_evidence() {
        let old = serde_json::json!({
            "root_evidence_digest":"digest",
            "peak_completed_overlap":1, "completed_spans":1,
            "witnesses":[{"run_id":"a","start_cursor":1,"end_cursor":2}]
        });
        let decoded: ModelOverlapEvidence = serde_json::from_value(old.clone()).unwrap();
        assert!(decoded.workflow_fan_in.is_none());
        assert_eq!(serde_json::to_value(decoded).unwrap(), old);
    }

    #[test]
    fn completed_overlap_not_inferred_from_run_count_or_unsettled_start() {
        for (sequence, peak) in [
            (
                vec![("a", true), ("a", false), ("b", true), ("b", false)],
                Some(1),
            ),
            (
                vec![("a", true), ("b", true), ("a", false), ("b", false)],
                Some(2),
            ),
            (vec![("a", true), ("b", true), ("a", false)], None),
            (vec![("a", true), ("a", true), ("a", false)], None),
            (vec![("a", false)], None),
        ] {
            let mut tracker = ModelOverlapTracker::default();
            for (i, (id, start)) in sequence.into_iter().enumerate() {
                tracker.observe(&event(id, i as u64 + 1, start));
            }
            let proof = tracker.finish("digest");
            assert_eq!(proof.as_ref().map(|p| p.peak_completed_overlap), peak);
            if let Some(proof) = proof {
                let max_start = proof
                    .witnesses
                    .iter()
                    .map(|w| w.start_cursor)
                    .max()
                    .unwrap();
                let min_end = proof.witnesses.iter().map(|w| w.end_cursor).min().unwrap();
                assert!(max_start < min_end);
            }
        }
    }
}
