//! Managed run, command, abandonment and control records.
use super::{ApprovalMode, JobStatus};
use crate::{RunOutcome, interjection::PendingInterjection, mailbox::InputAddress};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ChildCancelResumeCommand {
    pub command_id: String,
    pub address: InputAddress,
    pub through: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "command",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum RunControlCommand {
    RetryModel(crate::governance::ModelRetryCommand),
    ResumeChildCancel(ChildCancelResumeCommand),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Abandonment {
    pub schema_version: u32,
    pub command_id: String,
    pub run_id: String,
    pub thread_id: String,
    pub reason: String,
    pub submission_digest: String,
    pub composition_digest: String,
    pub checkpoint_revision: Option<u64>,
    pub checkpoint_digest: Option<String>,
    pub checkpoint_run_id: Option<String>,
    /// Observed root checkpoint only; not a claim about every descendant.
    pub root_pending_work: bool,
    pub child_count: u64,
    pub cancelled_jobs: u64,
    pub rejected_inputs: u64,
    pub superseded_commands: u64,
    pub abandoned_at_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedRunRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<ApprovalMode>,
    pub run_id: String,
    pub thread_id: String,
    pub system: String,
    pub release: String,
    pub program: String,
    #[serde(default)]
    pub input: Option<PendingInterjection<crate::InputPart>>,
    /// Data for Tool/workflow/Event roots; absence retains the release default.
    #[serde(
        default,
        deserialize_with = "crate::system::invocation::present_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub parameters: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ManagedRun {
    pub sequence: u64,
    pub request: ManagedRunRequest,
    pub status: JobStatus,
}

/// Unified idempotent control command rail (`agent_runtime_commands`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RunCommand {
    /// Atomically raise/amend budget limits in `agent_runtime_budget_roots` and resume.
    AmendBudget {
        limits: crate::governance::BudgetLimits,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile_identity: Option<String>,
    },
    /// Record an approval decision and resume the waiting root run.
    Approve {
        request: super::ApprovalRequest,
        allow: bool,
        #[serde(default)]
        scope: super::ApprovalScope,
    },
    /// Seal this thread without inventing a result for unresolved effects.
    Abandon {
        reason: String,
        acknowledge_unresolved: bool,
    },
    ReconcileModel {
        receipt: Box<crate::governance::ModelReconciliation>,
    },
    ReconcileHook {
        receipt: crate::hooks::primitive::HookReconciliation,
    },
    ReconcileRootTool {
        receipt: super::RootToolReconciliation,
    },
    ReconcileChild {
        receipt: super::ChildReconciliation,
    },
    Resume,
    ResumeAfterCancel {
        through: u64,
    },
    Control {
        control: RunControlCommand,
    },
    #[cfg(feature = "workflow")]
    Human {
        target_run_id: String,
        #[serde(default)]
        workflow_path: Vec<crate::registry::ModuleRef>,
        expected_request: serde_json::Value,
        value: serde_json::Value,
    },
}

pub type ManagedCommand = RunCommand;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedAction {
    pub command_id: String,
    pub run_id: String,
    pub command: RunCommand,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ManagedActionRecord {
    pub sequence: u64,
    pub action: ManagedAction,
    pub finished: bool,
    pub outcome: Option<RunOutcome>,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abandonment: Option<Abandonment>,
}
