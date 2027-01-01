//! Native observed budget-stop cause; diagnostic only, never grants recovery.
use super::{BudgetDenial, BudgetScope};
use crate::RunContext;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BudgetStopReason {
    AgentStepLimit {
        steps: usize,
        max_steps: usize,
    },
    RecipeLimit,
    /// Compatibility status is still budget_exceeded; this is a semantic
    /// protection and explicitly does not assert resource consumption.
    RecipeStalled {
        cause: crate::recipe::RecipeStallCause,
    },
    LedgerDenied {
        phase: BudgetDenialPhase,
        scope_digest: String,
        dimension: String,
        denial: String,
    },
    InheritedDeadline,
    /// No direct cause observed in this invocation (e.g. a propagated child stop).
    Unclassified,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BudgetDenialPhase {
    Enroll,
    Reserve,
    Claim,
    Resume,
    Settle,
}

fn bounded_dimension(value: &str) -> &'static str {
    match value {
        "steps" => "steps",
        "model_calls" => "model_calls",
        "tool_calls" => "tool_calls",
        "child_calls" => "child_calls",
        "input_tokens" => "input_tokens",
        "output_tokens" => "output_tokens",
        "total_tokens" => "total_tokens",
        "duration" => "duration",
        "depth" => "depth",
        "operations" => "operations",
        "concurrent_operations" => "concurrent_operations",
        "active_children" => "active_children",
        "usage_bound" => "usage_bound",
        _ => "other",
    }
}
fn bounded_denial(value: &str) -> &'static str {
    match value {
        "limit_exceeded" => "limit_exceeded",
        "deadline_exceeded" => "deadline_exceeded",
        "ledger_capacity" => "ledger_capacity",
        "actual_usage_exceeded_reservation" => "actual_usage_exceeded_reservation",
        _ => "other",
    }
}
impl BudgetStopReason {
    pub fn is_valid_evidence(&self) -> bool {
        match self {
            Self::AgentStepLimit { steps, max_steps } => steps >= max_steps,
            Self::RecipeStalled { cause } => cause.is_valid_evidence(),
            Self::LedgerDenied {
                scope_digest,
                dimension,
                denial,
                ..
            } => {
                scope_digest.len() == 64
                    && scope_digest.bytes().all(|b| b.is_ascii_hexdigit())
                    && dimension == bounded_dimension(dimension)
                    && denial == bounded_denial(denial)
            }
            _ => true,
        }
    }
    fn ledger(
        phase: BudgetDenialPhase,
        scope: &BudgetScope,
        denial: &BudgetDenial,
    ) -> Option<Self> {
        Some(Self::LedgerDenied {
            phase,
            scope_digest: crate::system::content_digest(scope).ok()?,
            dimension: bounded_dimension(&denial.dimension).into(),
            denial: bounded_denial(&denial.reason).into(),
        })
    }
}

/// An isolated per-invocation first cause. Inherited capability copies cannot
/// attribute a child's admission failure to a different run.
pub(crate) struct BudgetStopRecorder {
    run_id: String,
    reason: Mutex<Option<BudgetStopReason>>,
}
impl BudgetStopRecorder {
    pub(crate) fn new(run_id: String) -> Self {
        Self {
            run_id,
            reason: Mutex::new(None),
        }
    }
    pub(crate) fn current(context: &RunContext) -> Option<Arc<Self>> {
        context
            .capabilities
            .get::<Self>()
            .filter(|r| r.run_id == context.run_id)
    }
    pub(crate) fn record(context: &RunContext, reason: BudgetStopReason) {
        if let Some(recorder) = Self::current(context) {
            recorder.observe(reason);
        }
    }
    pub(crate) fn ledger_denied(
        context: &RunContext,
        phase: BudgetDenialPhase,
        scope: &BudgetScope,
        denial: &BudgetDenial,
    ) {
        if let Some(recorder) = Self::current(context) {
            recorder.observe_ledger(phase, scope, denial);
        }
    }
    pub(crate) fn observe_ledger(
        &self,
        phase: BudgetDenialPhase,
        scope: &BudgetScope,
        denial: &BudgetDenial,
    ) {
        if let Some(reason) = BudgetStopReason::ledger(phase, scope, denial) {
            self.observe(reason);
        }
    }
    fn observe(&self, reason: BudgetStopReason) {
        if let Ok(mut slot) = self.reason.lock()
            && slot.is_none()
        {
            *slot = Some(reason);
        }
    }
    pub(crate) fn reason(&self) -> BudgetStopReason {
        self.reason
            .lock()
            .ok()
            .and_then(|r| r.clone())
            .unwrap_or(BudgetStopReason::Unclassified)
    }
}
