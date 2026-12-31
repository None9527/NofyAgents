//! Single-host durable execution and approval. The supervisor owns leases and
//! binds them to checkpoint transactions; it does not implement another loop.
use crate::program::{CompiledProgram, ExecutionPlan};
mod child_retry;
mod execution;
mod media;
mod permission_mode;
#[cfg(feature = "sqlite")]
mod scoped_approvals;
#[cfg(feature = "sqlite")]
mod storage;
#[cfg(feature = "sqlite")]
pub(crate) use storage::check_supervised_root;
mod work;
pub use crate::runtime_contract::{ApprovalGrant, ApprovalScope};
pub use child_retry::{ChildCancelResumeCommand, RunControlCommand};
pub use work::*;
#[cfg(feature = "workflow")]
mod control_tree;
mod durable_events;
pub mod jobs;
mod reconciliation;
#[cfg(feature = "sqlite")]
use crate::durable::{SqliteStore, check_lease, db_error};
use crate::lease::Lease;
use crate::runtime_contract::RuntimeAuthority;
use crate::{
    Admission, Checkpointer, Error, Policy, RunContext, RunInput, RunOutcome, RunState, ToolCall,
};
pub use reconciliation::{
    ChildRecoveryPage, ChildRecoveryTarget, RootRecoveryTarget, RootToolReconciliation,
};
#[cfg(feature = "sqlite")]
use rusqlite::{OptionalExtension, params};
#[cfg(feature = "sqlite")]
use serde::Serialize;
use std::{sync::Arc, time::Duration};

pub use crate::history::{ChildRunRecord, ExecutionRecord, RunRecord};

#[cfg(feature = "sqlite")]
fn child_key(root: &str, child: &str) -> String {
    serde_json::json!([root, child]).to_string()
}
use crate::runtime_contract::run_outcome_status as outcome_status;

struct TreeObserver<A: RuntimeAuthority> {
    store: A,
    identity: SupervisedIdentity,
}
#[async_trait::async_trait]
impl<A: RuntimeAuthority> crate::composition::ChildObserver for TreeObserver<A> {
    #[cfg(feature = "workflow")]
    async fn control(
        &self,
        parent: &RunContext,
        record: crate::composition::ControlNodeRecord,
    ) -> Result<(), Error> {
        self.observe_control(parent, record).await
    }
    async fn reconciliation(
        &self,
        child: &RunContext,
        agent: &crate::Agent,
    ) -> Result<Option<crate::reconciliation::ReconciliationInput>, Error> {
        self.reconciliation_input(child, agent).await
    }

    async fn started(
        &self,
        parent: &RunContext,
        child: &RunContext,
        agent: &crate::Agent,
    ) -> Result<(), Error> {
        let record = ChildRunRecord {
            root_run_id: self.identity.run_id.clone(),
            parent_run_id: parent.run_id.clone(),
            run_id: child.run_id.clone(),
            thread_id: child.thread_id.clone(),
            agent_name: agent.name().to_owned(),
            composition: agent.composition_identity().to_string(),
            status: "running".into(),
            error: None,
            kind: Some(agent.execution_kind().into()),
            checkpoint_key: Some(agent.checkpoint_key(&child.thread_id)),
            workflow_ref: None,
            node_id: child
                .capabilities
                .get::<crate::events::RunLineage>()
                .and_then(|lineage| lineage.node_id.clone()),
        };
        crate::runtime_contract::RunLifecycle::begin_attached_child(
            &self.store,
            &self.identity.lease,
            record,
        )
        .await
    }
    async fn finished(
        &self,
        child: &RunContext,
        result: &Result<RunOutcome, Error>,
    ) -> Result<(), Error> {
        let (status, error) = match result {
            Ok(outcome) => (outcome_status(outcome).to_string(), None),
            Err(error) => ("failed".into(), Some(error.to_string())),
        };
        crate::runtime_contract::RunLifecycle::end_attached_child(
            &self.store,
            &self.identity.lease,
            &self.identity.run_id,
            &child.run_id,
            status,
            error,
        )
        .await
    }
}

pub use crate::runtime_contract::{ApprovalRequest, ChildReconciliation, PendingApproval};

#[derive(Clone)]
pub(crate) struct SupervisedIdentity {
    run_id: String,
    lease: Lease,
}

use durable_events::DurableEventSink;

/// The historical SQLite default remains when enabled; a network-only build
/// selects its native authority without introducing the SQLite dependency.
#[cfg(feature = "sqlite")]
pub type DefaultRuntimeAuthority = SqliteStore;
#[cfg(all(not(feature = "sqlite"), feature = "network-storage"))]
pub type DefaultRuntimeAuthority = crate::network_storage::NetworkRuntimeCore;

fn receipt_error(error: impl std::fmt::Display) -> Error {
    Error::Checkpoint(error.to_string())
}

pub struct DurableApprovalPolicy<A: RuntimeAuthority = DefaultRuntimeAuthority> {
    store: A,
}

pub use crate::runtime_contract::ApprovalMode;

pub(crate) struct TurnApprovalPolicy {
    pub policy: Arc<dyn Policy>,
    pub mode: ApprovalMode,
}

pub(crate) struct ToolApprovalState {
    pub composition: String,
    pub approved: std::sync::atomic::AtomicBool,
    pub session_control: bool,
    pub effect: nofy_tool::runtime::dispatch::ApprovalEffect,
}

#[async_trait::async_trait]
impl Policy for TurnApprovalPolicy {
    async fn admit(
        &self,
        call: &ToolCall,
        state: &RunState,
        context: &RunContext,
    ) -> Result<Admission, Error> {
        let approval = context
            .capabilities
            .get::<ToolApprovalState>()
            .ok_or_else(|| {
                Error::Composition("turn approval requires the current tool policy state".into())
            })?;
        if approval.session_control || approval.approved.load(std::sync::atomic::Ordering::Relaxed)
        {
            return Ok(Admission::Allow);
        }
        let policy = &self.policy;
        use nofy_tool::runtime::dispatch::ApprovalEffect;
        match self.mode {
            ApprovalMode::Yolo => Ok(Admission::Allow),
            ApprovalMode::Guarded => {
                if permission_mode::guarded_command(call)? {
                    policy.admit(call, state, context).await
                } else {
                    Ok(Admission::Allow)
                }
            }
            ApprovalMode::Build
                if matches!(
                    approval.effect,
                    ApprovalEffect::ReadOnly | ApprovalEffect::SessionControl
                ) =>
            {
                Ok(Admission::Allow)
            }
            ApprovalMode::Build => {
                let mut context = context.clone();
                context
                    .capabilities
                    .insert(crate::policy::rules::RuleApprovalHint {
                        policy_id: crate::system::digest_bytes(b"nofy.turn.ask.v1"),
                        rule_key: crate::system::digest(&(
                            &approval.composition,
                            &call.name,
                            &call.arguments,
                        ))?,
                        summary: serde_json::json!({"tool":call.name}),
                    });
                policy.admit(call, state, &context).await
            }
        }
    }
}
impl<A: RuntimeAuthority> DurableApprovalPolicy<A> {
    pub fn new(store: A) -> Self {
        Self { store }
    }

    // An owned async tool child can remain alive at its approval gate while
    // Main continues independent work. No physical operation is admitted yet.
    // Observe the original decision via the existing work-change stream and
    // recorded approvals; never infer permission from a model's claim or a
    // changed request. Recording a decision alone must not wake this live wait.
    async fn wait_attached_approval(
        &self,
        request: &ApprovalRequest,
        context: &RunContext,
    ) -> Result<bool, Error> {
        use crate::runtime_contract::{GovernanceQueries, WorkQueries};
        let key = request.key()?;
        let lineage = context
            .capabilities
            .get::<crate::events::RunLineage>()
            .ok_or_else(|| {
                Error::Checkpoint("live approval requires the authoritative root lineage".into())
            })?;
        let root_run_id = &lineage.root_run_id;
        let mut after = None;
        loop {
            let approvals =
                GovernanceQueries::recorded_approvals(&self.store, &request.run_id).await?;
            let mut exists = false;
            for (original, decision, _, continuation) in approvals {
                if original.key()? != key {
                    continue;
                }
                exists = true;
                if original.call != request.call {
                    return Err(Error::Checkpoint(
                        "live approval request identity changed".into(),
                    ));
                }
                if continuation.as_deref() == Some(root_run_id.as_str())
                    && let Some(decision) = decision
                {
                    return Ok(decision);
                }
            }
            if !exists {
                return Err(Error::Checkpoint(
                    "original live approval request disappeared".into(),
                ));
            }
            let changed = tokio::select! {
                biased;
                _ = context.cancel.cancelled() => return Err(crate::governance::cancellation_error(context)),
                changed = WorkQueries::wait_work(
                    &self.store, false, root_run_id, after,
                    vec![request.run_id.clone()], 64, Duration::from_secs(1)
                ) => changed?,
            };
            after = Some(changed.watermark);
        }
    }
}
#[async_trait::async_trait]
impl<A: RuntimeAuthority> Policy for DurableApprovalPolicy<A> {
    async fn admit(
        &self,
        call: &ToolCall,
        state: &RunState,
        context: &RunContext,
    ) -> Result<Admission, Error> {
        let root = context
            .capabilities
            .get::<SupervisedIdentity>()
            .ok_or_else(|| {
                Error::Composition("durable approval requires a supervised run".into())
            })?;
        let request = ApprovalRequest {
            run_id: root.run_id.clone(),
            thread_id: context.thread_id.clone(),
            step: state.steps,
            call: call.clone(),
            policy_id: context
                .capabilities
                .get::<crate::policy::rules::RuleApprovalHint>()
                .map(|hint| hint.policy_id.clone()),
        };
        let rule = context
            .capabilities
            .get::<crate::policy::rules::RuleApprovalHint>()
            .map(|hint| crate::runtime_contract::RuleApprovalEvidence {
                policy_id: hint.policy_id.clone(),
                rule_key: hint.rule_key.clone(),
                summary: hint.summary.clone(),
            });
        let (decision, offer) = crate::runtime_contract::ApprovalLifecycle::request_approval(
            &self.store,
            &root.lease,
            request.clone(),
            rule,
        )
        .await?;
        let decision = if decision.is_none()
            && let Some(wait) = context
                .capabilities
                .get::<crate::composition::LiveAttachedApproval>()
            && wait.may_wait(context)?
        {
            Some(self.wait_attached_approval(&request, context).await?)
        } else {
            decision
        };
        Ok(match decision {
            Some(true) => {
                if let Some(approval) = context.capabilities.get::<ToolApprovalState>() {
                    approval
                        .approved
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                }
                Admission::Allow
            }
            Some(false) => Admission::Deny("denied by recorded approval decision".into()),
            None => Admission::Pause(
                serde_json::json!({"kind":"approval","request":request,"scope_offer":offer}),
            ),
        })
    }
}

pub struct RunSupervisor<A: RuntimeAuthority = DefaultRuntimeAuthority> {
    store: A,
    ttl: Duration,
    session_registry: Option<Arc<crate::registry::ModuleRegistry>>,
    media_resolver: Option<crate::media::ResolverHandle>,
}
