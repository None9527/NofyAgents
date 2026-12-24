//! Bounded native budget-stop evidence, independent of score or continuation.
use nofy_agent_runtime::{
    events::{EventEnvelope, RunEvent, RunStatus},
    governance::BudgetStopReason,
};
use serde::{Deserialize, Serialize};

const MAX_RECEIPTS: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetStopReceipt {
    pub run_id: String,
    pub parent_run_id: Option<String>,
    pub node_id: Option<String>,
    pub cursor: u64,
    pub reason: BudgetStopReason,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetStopEvidence {
    pub root_evidence_digest: String,
    pub receipts: Vec<BudgetStopReceipt>,
    pub omitted: usize,
}

#[derive(Default)]
pub(crate) struct Tracker {
    receipts: Vec<BudgetStopReceipt>,
    omitted: usize,
}
impl Tracker {
    pub(crate) fn observe(&mut self, env: &EventEnvelope) {
        let RunEvent::Terminated {
            status: RunStatus::BudgetExceeded,
            reason,
        } = &env.event
        else {
            return;
        };
        if self.receipts.len() >= MAX_RECEIPTS {
            self.omitted = self.omitted.saturating_add(1);
            return;
        }
        // Legacy, propagated and malformed reasons cannot establish a cause.
        // Never copy unbounded reason strings or arbitrary module payloads.
        let reason = reason
            .as_ref()
            .and_then(|r| r.get("budget_stop"))
            .and_then(|r| serde_json::from_value::<BudgetStopReason>(r.clone()).ok())
            .filter(BudgetStopReason::is_valid_evidence)
            .unwrap_or(BudgetStopReason::Unclassified);
        self.receipts.push(BudgetStopReceipt {
            run_id: env.scope.run_id.clone(),
            parent_run_id: env.scope.parent_run_id.clone(),
            node_id: env.scope.node_id.clone(),
            cursor: env.cursor,
            reason,
        });
    }
    pub(crate) fn finish(self, digest: &str) -> Option<BudgetStopEvidence> {
        (!self.receipts.is_empty()).then(|| BudgetStopEvidence {
            root_evidence_digest: digest.into(),
            receipts: self.receipts,
            omitted: self.omitted,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nofy_agent_runtime::events::EventScope;
    use serde_json::json;

    fn event(cursor: u64, child: bool, reason: Option<serde_json::Value>) -> EventEnvelope {
        EventEnvelope {
            version: 1,
            cursor,
            timestamp_ms: cursor,
            scope: EventScope {
                root_run_id: "root".into(),
                run_id: if child { "child" } else { "root" }.into(),
                thread_id: "thread".into(),
                parent_run_id: child.then(|| "root".into()),
                node_id: child.then(|| "analyst".into()),
                agent: "agent".into(),
            },
            event: RunEvent::Terminated {
                status: RunStatus::BudgetExceeded,
                reason,
            },
        }
    }

    #[test]
    fn distinguishes_observed_leaf_limit_from_propagated_root_and_legacy() {
        let mut tracker = Tracker::default();
        tracker.observe(&event(
            1,
            true,
            Some(json!({"budget_stop":{"kind":"agent_step_limit","steps":4,"max_steps":4}})),
        ));
        tracker.observe(&event(
            2,
            false,
            Some(json!({"budget_stop":{"kind":"unclassified"}})),
        ));
        tracker.observe(&event(3, false, None));
        tracker.observe(&event(
            4,
            true,
            Some(json!({"budget_stop":{"kind":"agent_step_limit","steps":2,"max_steps":4}})),
        ));
        let evidence = tracker.finish("digest").unwrap();
        assert_eq!(evidence.root_evidence_digest, "digest");
        assert_eq!(
            evidence.receipts[0].reason,
            BudgetStopReason::AgentStepLimit {
                steps: 4,
                max_steps: 4
            }
        );
        assert_eq!(evidence.receipts[0].parent_run_id.as_deref(), Some("root"));
        assert_eq!(evidence.receipts[0].node_id.as_deref(), Some("analyst"));
        assert_eq!(evidence.receipts[0].cursor, 1);
        assert!(
            evidence.receipts[1..]
                .iter()
                .all(|r| r.reason == BudgetStopReason::Unclassified)
        );
    }

    #[test]
    fn bounded_and_no_arbitrary_denial_payloads() {
        let mut tracker = Tracker::default();
        assert!(Tracker::default().finish("digest").is_none());
        for i in 1..=40 {
            tracker.observe(&event(
                i,
                true,
                Some(json!({"budget_stop":{"kind":"ledger_denied",
                "phase":"reserve","scope_digest":"a".repeat(64),"dimension":"secret-shaped-value",
                "denial":"arbitrary-payload"}})),
            ));
        }
        let evidence = tracker.finish("digest").unwrap();
        assert_eq!(evidence.receipts.len(), 32);
        assert_eq!(evidence.omitted, 8);
        assert!(
            evidence
                .receipts
                .iter()
                .all(|r| r.reason == BudgetStopReason::Unclassified)
        );
        assert!(
            !serde_json::to_string(&evidence)
                .unwrap()
                .contains("secret-shaped-value")
        );
    }
}
