//! Managed run, command, abandonment and control records.
use super::{ApprovalMode, JobStatus};
use crate::{
    Error,
    system::{bounded_name, content_digest},
};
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

impl RunCommand {
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::AmendBudget { .. } => "amend_budget",
            Self::Approve { .. } => "approve",
            Self::Abandon { .. } => "abandon",
            Self::ReconcileModel { .. } => "reconcile_model",
            Self::ReconcileHook { .. } => "reconcile_hook",
            Self::ReconcileRootTool { .. } => "reconcile_root_tool",
            Self::ReconcileChild { .. } => "reconcile_child",
            Self::Resume => "resume",
            Self::ResumeAfterCancel { .. } => "resume_after_cancel",
            Self::Control { .. } => "control",
            #[cfg(feature = "workflow")]
            Self::Human { .. } => "human",
        }
    }
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SavedActionResult {
    pub(crate) outcome: Option<RunOutcome>,
    pub(crate) error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) abandonment: Option<Abandonment>,
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
impl SavedActionResult {
    pub(crate) fn from_execution(result: Result<RunOutcome, String>) -> Self {
        match result {
            Ok(outcome) => Self {
                outcome: Some(outcome),
                error: None,
                abandonment: None,
            },
            Err(error) => Self {
                outcome: None,
                error: Some(error.chars().take(8192).collect()),
                abandonment: None,
            },
        }
    }
}

pub fn managed_request_digest(request: &ManagedRunRequest) -> Result<String, Error> {
    for value in [
        &request.run_id,
        &request.thread_id,
        &request.system,
        &request.program,
    ] {
        bounded_name(value)?;
    }
    if request.release.len() != 64 || !request.release.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::Composition(
            "managed run requires an exact release digest".into(),
        ));
    }
    if let Some(input) = &request.input {
        crate::mailbox::validate_job_message(input)?;
    }
    if let Some(parameters) = &request.parameters {
        crate::system::invocation::validate_parameters(parameters)?;
    }
    content_digest(request)
}

pub fn managed_action_digest(action: &ManagedAction) -> Result<String, Error> {
    bounded_name(&action.command_id)?;
    bounded_name(&action.run_id)?;
    match &action.command {
        RunCommand::AmendBudget {
            profile_identity, ..
        } => {
            if let Some(id) = profile_identity {
                bounded_name(id)?;
            }
        }
        RunCommand::Approve { request, .. } => {
            bounded_name(&request.run_id)?;
            bounded_name(&request.thread_id)?;
            crate::tool_program::validate_call(&request.call)?;
        }
        RunCommand::Abandon {
            reason,
            acknowledge_unresolved,
        } => {
            if !acknowledge_unresolved || reason.trim().is_empty() || reason.len() > 4096 {
                return Err(Error::Composition(
                    "abandon requires a reason of 1..=4096 bytes and acknowledgement of unresolved effects".into(),
                ));
            }
        }
        RunCommand::ReconcileModel { receipt } => receipt.validate()?,
        RunCommand::ReconcileHook { receipt } => receipt.validate()?,
        RunCommand::ReconcileRootTool { receipt } => {
            crate::tool_program::validate_call(&receipt.call)?;
        }
        RunCommand::ReconcileChild { receipt } => {
            bounded_name(&receipt.child_run_id)?;
            crate::tool_program::validate_call(&receipt.call)?;
        }
        #[cfg(feature = "workflow")]
        RunCommand::Human {
            target_run_id,
            workflow_path,
            ..
        } => {
            bounded_name(target_run_id)?;
            if workflow_path.len() > 16 {
                return Err(Error::Composition(
                    "human workflow path exceeds 16 modules".into(),
                ));
            }
        }
        RunCommand::ResumeAfterCancel { through }
            if *through == 0 || *through > i64::MAX as u64 =>
        {
            return Err(Error::Composition("invalid cancel resume cursor".into()));
        }
        RunCommand::Control { control } => {
            let id = match control {
                RunControlCommand::RetryModel(c) => &c.command_id,
                RunControlCommand::ResumeChildCancel(c) => &c.command_id,
            };
            if id != &action.command_id {
                return Err(Error::Composition("control command IDs disagree".into()));
            }
        }
        RunCommand::Resume | RunCommand::ResumeAfterCancel { .. } => {}
    }
    if serde_json::to_vec(action)
        .map_err(|e| Error::Checkpoint(format!("management action encoding: {e}")))?
        .len()
        > 1024 * 1024
    {
        return Err(Error::Composition("management action exceeds 1 MiB".into()));
    }
    content_digest(action)
}
