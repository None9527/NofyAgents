//! Shared reservation/settlement ledger. Adapters admit actual operations;
//! an individual Agent's step counter is not a substitute for this ledger.
use crate::Error;
use serde::{Deserialize, Serialize};
use serde_json::Value;

mod budget_stop;
mod capacity;
pub(crate) use budget_stop::BudgetStopRecorder;
pub use budget_stop::{BudgetDenialPhase, BudgetStopReason};
mod engine;
mod fingerprint;
pub(crate) use fingerprint::child_fingerprint;
mod memory;
mod model;
pub use model::settle_retired_model_accounting;
pub(crate) use model::{ContextDiscardObservation, sample_model_with_discard};
pub use model::{
    ContextSampleOutcome, RetiredModelAccounting, operation_context, operation_scope,
    sample_context_model, sample_model,
};
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
mod operation_view;
#[cfg(feature = "sqlite")]
mod view;
pub use crate::runtime_contract::BudgetPage;
pub mod declarative;
mod profile;
mod recovery;
pub(crate) use recovery::ModelRecovery;
pub use recovery::{
    ModelReconciliation, ModelReconciliationResult, ModelReconciliationTarget,
    ModelReconciliationTicket, ModelRetryCommand, ModelRetryTicket,
};
mod runtime;
mod tool;
pub use profile::{GovernanceProfile, InstalledBudget, ModelRecoveryWindow, ModelRetryPolicy};
pub(crate) use runtime::{BudgetControl, SupervisedBudgetBackend};
pub(crate) use runtime::{GroupAdmission, reserve, settle};
pub(crate) use runtime::{cancellation as cancellation_error, prepare as runtime_prepare};
pub(crate) fn background_lifecycle_request(
    run: &str,
    root: &str,
    depth: u32,
) -> Result<BudgetRequest, Error> {
    if depth == 0 || run == root {
        return Err(Error::Checkpoint(
            "invalid background resource lineage".into(),
        ));
    }
    let operation_id = format!("background-lifecycle/v1:{run}");
    let fingerprint =
        crate::system::content_digest(&("background-lifecycle/v1", run, root, depth))?;
    Ok(BudgetRequest {
        operation_id,
        fingerprint,
        reserve: BudgetCost {
            child_calls: 1,
            ..Default::default()
        },
        depth,
        activity: BudgetActivity::Child,
        unbounded_tokens: false,
    })
}
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) fn background_terminal_request(
    submission: &crate::runtime_contract::ProgramSubmission,
    status: crate::runtime_contract::JobStatus,
) -> Result<Option<(BudgetRequest, BudgetReceipt)>, Error> {
    if submission.resource_depth() == 0 || !status.is_terminal() {
        return Ok(None);
    }
    let root = submission
        .resource_root_run_id()
        .ok_or_else(|| Error::Checkpoint("background resource authority missing".into()))?;
    let request =
        background_lifecycle_request(&submission.run_id, root, submission.resource_depth())?;
    let receipt = BudgetReceipt {
        used: request.reserve,
        value: serde_json::json!({"kind":"background_lifecycle_terminal","job_status":status.storage_name()}),
    };
    Ok(Some((request, receipt)))
}

pub(crate) use tool::fingerprint as primitive_fingerprint;
pub(crate) use tool::reconcile_tool;
pub use tool::{dispatch_tool, tool_operation};
/// Advisory, read-only observation of each applicable authority on this run.
/// Different floors can meter the same dispatch. Never add their usage together.
/// These observations are not admission decisions or a cross-floor transaction.
pub async fn resource_observations(
    context: &crate::RunContext,
) -> Result<Vec<BudgetSummary>, Error> {
    let Some(control) = context.capabilities.get::<BudgetControl>() else {
        return Ok(vec![]);
    };
    let mut observations = Vec::with_capacity(control.entries.len());
    for entry in &control.entries {
        let summary = await_resource(context, entry.store.inspect(&entry.spec.scope))
            .await?
            .ok_or_else(|| Error::Checkpoint("enrolled resource authority missing".into()))?;
        if summary.spec.scope != entry.spec.scope {
            return Err(Error::Checkpoint(
                "resource authority observation changed scope".into(),
            ));
        }
        observations.push(summary);
    }
    Ok(observations)
}

pub fn is_governed(context: &crate::RunContext) -> bool {
    context.capabilities.get::<BudgetControl>().is_some()
}
/// Every effect must consult a nonempty durable ledger before dispatch.
/// This permits replaying its receipts, never bypassing an uncertain claim.
pub fn has_durable_receipts(context: &crate::RunContext) -> bool {
    context
        .capabilities
        .get::<BudgetControl>()
        .is_some_and(|control| {
            !control.entries.is_empty()
                && control.entries.iter().all(|entry| entry.store.is_durable())
        })
}
/// Stable dispatch authority, independent of mutable limits and lease epochs.
pub fn receipt_identity(context: &crate::RunContext) -> Option<String> {
    if !has_durable_receipts(context) {
        return None;
    }
    let control = context.capabilities.get::<BudgetControl>()?;
    let mut ledgers = control
        .entries
        .iter()
        .map(|entry| {
            entry
                .store
                .storage_identity()
                .filter(|identity| !identity.is_empty())
                .map(|identity| (entry.spec.scope.clone(), identity))
        })
        .collect::<Option<Vec<_>>>()?;
    ledgers.sort();
    let mut parts = Vec::with_capacity(ledgers.len().saturating_mul(3));
    for (scope, identity) in &ledgers {
        parts.push(scope.root_run_id.as_str());
        parts.push(scope.identity.as_str());
        parts.push(identity.as_str());
    }
    Some(crate::identity::key_hash("budget.receipts/v1", &parts))
}
/// Await an adapter's resource work with the original cancellation rail.
/// Budget-triggered cancellation retains its typed budget outcome. This does
/// not admit business effects; use the model/tool boundary for those calls.
pub async fn await_resource<T>(
    context: &crate::RunContext,
    future: impl std::future::Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    tokio::select! { biased;
        _ = context.cancel.cancelled() => Err(cancellation_error(context)),
        result = future => result,
    }
}
#[cfg(feature = "network-storage")]
pub(crate) mod network;
#[cfg(feature = "network-storage")]
pub(crate) use engine::PrimitiveState;
#[cfg(feature = "sqlite")]
pub(crate) mod sqlite;
pub use memory::InMemoryBudgetStore;
#[cfg(feature = "sqlite")]
pub(crate) use sqlite::amend_in_transaction;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct BudgetScope {
    pub root_run_id: String,
    pub identity: String,
}
impl BudgetScope {
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn key(&self) -> String {
        format!(
            "{{\"root_run_id\":{},\"identity\":{}}}",
            serde_json::Value::String(self.root_run_id.clone()),
            serde_json::Value::String(self.identity.clone()),
        )
    }
}
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetCost {
    pub steps: u64,
    pub model_calls: u64,
    pub tool_calls: u64,
    pub child_calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetLimits {
    pub max_steps: Option<u64>,
    pub max_model_calls: Option<u64>,
    pub max_tool_calls: Option<u64>,
    pub max_child_calls: Option<u64>,
    pub max_input_tokens: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub max_total_tokens: Option<u64>,
    pub max_concurrent_operations: Option<u32>,
    pub max_active_children: Option<u32>,
    pub max_depth: Option<u32>,
    /// Relative only at first enrollment. The stored absolute deadline survives
    /// subsequent workers and process restarts.
    pub max_duration_ms: Option<u64>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BudgetSpec {
    pub scope: BudgetScope,
    pub limits: BudgetLimits,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BudgetActivity {
    Operation,
    Child,
    None,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BudgetRequest {
    pub operation_id: String,
    /// Canonical request digest plus purpose/version, not a credential or raw
    /// user payload. Reusing an ID with another fingerprint is an error.
    pub fingerprint: String,
    pub reserve: BudgetCost,
    pub depth: u32,
    pub activity: BudgetActivity,
    /// Allowed only when this scope has no token limit. Usage is still recorded
    /// without pretending an estimate was a guaranteed reservation.
    #[serde(default)]
    pub unbounded_tokens: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BudgetDenial {
    pub reason: String,
    pub dimension: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BudgetSummary {
    pub version: u32,
    pub spec: BudgetSpec,
    pub used: BudgetCost,
    pub reserved: BudgetCost,
    pub active_operations: u32,
    pub active_children: u32,
    pub operation_count: u64,
    pub created_at_ms: u64,
    pub deadline_ms: Option<u64>,
    pub last_seen_ms: u64,
    pub blocked: Option<BudgetDenial>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub amended: bool,
    /// Unresolved native claim observation index, never authorization count.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub tracked_claims: std::collections::BTreeSet<String>,
}
pub(crate) fn effective_limits(
    requested: &BudgetLimits,
    ceilings: &BudgetLimits,
) -> Result<BudgetLimits, Error> {
    let mut effective = ceilings.clone();
    macro_rules! apply {
        ($field:ident) => {
            if let Some(value) = requested.$field {
                if let Some(ceiling) = ceilings.$field
                    && value > ceiling
                {
                    return Err(Error::Composition(format!(
                        "budget limit {} exceeds host ceiling",
                        stringify!($field)
                    )));
                }
                effective.$field = Some(value);
            }
        };
    }
    apply!(max_steps);
    apply!(max_model_calls);
    apply!(max_tool_calls);
    apply!(max_child_calls);
    apply!(max_input_tokens);
    apply!(max_output_tokens);
    apply!(max_total_tokens);
    apply!(max_concurrent_operations);
    apply!(max_active_children);
    apply!(max_depth);
    apply!(max_duration_ms);
    Ok(effective)
}
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) fn merge_amended_limits(
    current: &BudgetLimits,
    requested: &BudgetLimits,
    ceilings: &BudgetLimits,
) -> Result<BudgetLimits, Error> {
    let mut merged = current.clone();
    macro_rules! patch {
        ($field:ident) => {
            if let Some(value) = requested.$field {
                if let Some(ceiling) = ceilings.$field
                    && value > ceiling
                {
                    return Err(Error::Composition(format!(
                        "budget limit {} exceeds host ceiling",
                        stringify!($field)
                    )));
                }
                merged.$field = Some(value);
            }
        };
    }
    patch!(max_steps);
    patch!(max_model_calls);
    patch!(max_tool_calls);
    patch!(max_child_calls);
    patch!(max_input_tokens);
    patch!(max_output_tokens);
    patch!(max_total_tokens);
    patch!(max_concurrent_operations);
    patch!(max_active_children);
    patch!(max_depth);
    patch!(max_duration_ms);
    Ok(merged)
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct BudgetReceipt {
    pub used: BudgetCost,
    pub value: Value,
}
/// Internal model recovery proof. Only trusted Runtime code can construct it;
/// never deserialize a model response, module config, or operator assertion into it.
/// A store implementation may inspect the exact original evidence digest.
#[derive(Clone, Debug)]
pub struct ModelDeferral {
    pub(crate) operation_id: String,
    pub(crate) fingerprint: String,
    pub(crate) scopes: Vec<BudgetScope>,
    pub(crate) evidence_digest: String,
}
impl ModelDeferral {
    pub fn evidence_digest(&self) -> &str {
        &self.evidence_digest
    }
}
/// Only stores issue reservation handles. They cannot be deserialized from a
/// model response or uploaded configuration.
#[derive(Clone, Debug)]
pub struct BudgetReservation {
    scope: BudgetScope,
    request: BudgetRequest,
}
impl BudgetReservation {
    pub fn scope(&self) -> &BudgetScope {
        &self.scope
    }
    pub fn request(&self) -> &BudgetRequest {
        &self.request
    }
}
#[derive(Clone, Debug)]
pub enum BudgetDecision {
    Granted(BudgetReservation),
    Replay(BudgetReceipt),
    /// An existing reservation without a receipt. Only an atomic claim proving
    /// that no dispatch started may authorize work; a claimed intent requires
    /// reconciliation. This value itself never authorizes IO.
    Uncertain(BudgetReservation),
    Denied(BudgetDenial),
}
#[derive(Clone, Debug)]
pub enum BudgetClaim {
    /// The only transition authorizing a fresh dispatch. A reservation alone
    /// does not authorize IO, including after recovery.
    Dispatch,
    Replay(BudgetReceipt),
    Uncertain,
    Denied(BudgetDenial),
}
/// Atomic decision across every applicable floor of one physical operation.
#[derive(Clone, Debug)]
pub enum BudgetGroupDecision {
    Ready(Vec<BudgetReservation>),
    Replay(BudgetReceipt),
    Denied {
        scope: BudgetScope,
        phase: BudgetDenialPhase,
        denial: BudgetDenial,
    },
    Uncertain {
        scope: BudgetScope,
        original_request: Option<BudgetRequest>,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BudgetEvent {
    pub cursor: u64,
    pub time_ms: u64,
    pub operation_id: String,
    pub kind: String,
    pub cost: BudgetCost,
    pub denial: Option<BudgetDenial>,
}
#[async_trait::async_trait]
pub trait BudgetStore: Send + Sync {
    fn is_durable(&self) -> bool {
        false
    }
    /// Host-only comparison for attaching the supervisor's lease fence.
    fn storage_identity(&self) -> Option<String> {
        None
    }
    /// Enroll at accepted-run time, before waiting for resources. Re-enrollment
    /// preserves the original deadline and never changes limits or usage.
    async fn enroll(&self, spec: &BudgetSpec) -> Result<BudgetSummary, Error>;
    async fn inspect(&self, scope: &BudgetScope) -> Result<Option<BudgetSummary>, Error>;
    async fn reserve(
        &self,
        spec: &BudgetSpec,
        request: &BudgetRequest,
    ) -> Result<BudgetDecision, Error>;
    async fn claim(&self, reservation: &BudgetReservation) -> Result<BudgetClaim, Error>;
    /// Admit and claim one physical operation atomically across all floors
    /// in this authority. Custom stores may support a single floor through
    /// their original contract; multiple floors require native atomicity.
    async fn admit_group(
        &self,
        specs: &[BudgetSpec],
        request: &BudgetRequest,
        controlled_resume: bool,
    ) -> Result<BudgetGroupDecision, Error> {
        let [spec] = specs else {
            return Err(Error::Composition(
                "budget store must implement atomic multi-floor admission".into(),
            ));
        };
        // Custom single-floor stores do not claim native replay-bound
        // compatibility. Fresh hard authority still needs a proven maximum.
        if request.unbounded_tokens
            && (spec.limits.max_input_tokens.is_some()
                || spec.limits.max_output_tokens.is_some()
                || spec.limits.max_total_tokens.is_some())
        {
            return Err(Error::Composition(
                "hard token budgets require an installed model request bound".into(),
            ));
        }
        let reservation = match self.reserve(spec, request).await? {
            BudgetDecision::Granted(r) | BudgetDecision::Uncertain(r) => r,
            BudgetDecision::Replay(r) => return Ok(BudgetGroupDecision::Replay(r)),
            BudgetDecision::Denied(denial) => {
                return Ok(BudgetGroupDecision::Denied {
                    scope: spec.scope.clone(),
                    phase: BudgetDenialPhase::Reserve,
                    denial,
                });
            }
        };
        Ok(match self.claim(&reservation).await? {
            BudgetClaim::Dispatch => BudgetGroupDecision::Ready(vec![reservation]),
            BudgetClaim::Replay(r) => BudgetGroupDecision::Replay(r),
            BudgetClaim::Denied(denial) => BudgetGroupDecision::Denied {
                scope: spec.scope.clone(),
                phase: BudgetDenialPhase::Claim,
                denial,
            },
            BudgetClaim::Uncertain if controlled_resume => {
                let summary = self.enroll(spec).await?;
                let denial = summary.blocked.or_else(|| {
                    summary
                        .deadline_ms
                        .filter(|deadline| summary.last_seen_ms >= *deadline)
                        .map(|_| BudgetDenial {
                            reason: "deadline_exceeded".into(),
                            dimension: "duration".into(),
                        })
                });
                if let Some(denial) = denial {
                    BudgetGroupDecision::Denied {
                        scope: spec.scope.clone(),
                        phase: BudgetDenialPhase::Resume,
                        denial,
                    }
                } else {
                    BudgetGroupDecision::Ready(vec![reservation])
                }
            }
            BudgetClaim::Uncertain => BudgetGroupDecision::Uncertain {
                scope: spec.scope.clone(),
                original_request: Some(reservation.request.clone()),
            },
        })
    }
    /// Native fenced worker liveness is advisory; expiry does not settle a claim.
    fn tracks_capacity_liveness(&self) -> bool {
        false
    }
    async fn has_live_capacity(&self, _scope: &BudgetScope) -> Result<bool, Error> {
        Ok(false)
    }
    async fn refresh_capacity_liveness(
        &self,
        _reservations: &[BudgetReservation],
    ) -> Result<bool, Error> {
        Ok(false)
    }
    /// Release the original local operation occupancy atomically across all
    /// floors, without releasing any usage reservation or authorizing replay.
    /// An unsupported/custom store fails closed, not via a sequence of writes.
    #[doc(hidden)]
    fn supports_model_deferral(&self) -> bool {
        false
    }
    #[doc(hidden)]
    async fn defer_model_group(
        &self,
        _reservations: &[BudgetReservation],
        _proof: &ModelDeferral,
    ) -> Result<Vec<BudgetSummary>, Error> {
        Err(Error::Composition(
            "budget store does not support model deferral".into(),
        ))
    }
    /// Actual usage and original effect receipt must settle all native floors
    /// together. A custom store cannot pretend separate ledgers are atomic.
    async fn settle_group(
        &self,
        reservations: &[BudgetReservation],
        receipt: BudgetReceipt,
    ) -> Result<Vec<BudgetSummary>, Error> {
        let [reservation] = reservations else {
            return Err(Error::Composition(
                "budget store must implement atomic multi-floor settlement".into(),
            ));
        };
        Ok(vec![self.settle(reservation, receipt).await?])
    }
    /// Records actual usage even when a model violates its declared bound. In
    /// that case the root is blocked; accounting is never silently discarded.
    async fn settle(
        &self,
        reservation: &BudgetReservation,
        receipt: BudgetReceipt,
    ) -> Result<BudgetSummary, Error>;
    async fn events(
        &self,
        scope: &BudgetScope,
        after: u64,
        limit: usize,
    ) -> Result<Vec<BudgetEvent>, Error>;
}

#[cfg(test)]
mod deferral_tests;
