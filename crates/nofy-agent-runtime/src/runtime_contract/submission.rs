//! Single-model Program queue DTOs and unified Turn state machine.
use crate::{
    Error,
    interjection::PendingInterjection,
    program::{CompiledProgram, ExecutionSnapshot},
};
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
use crate::{RunInput, program::ExecutionPlan};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn encoding_error(error: impl std::fmt::Display) -> Error {
    Error::Checkpoint(format!("program submission encoding: {error}"))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProgramSubmission {
    pub schema_version: u32,
    pub run_id: String,
    pub thread_id: String,
    pub snapshot: ExecutionSnapshot,
    pub composition_digest: String,
    pub input: Option<PendingInterjection<crate::InputPart>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resource_root_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero_depth")]
    resource_depth: u32,
}
fn is_zero_depth(value: &u32) -> bool {
    *value == 0
}

pub type ExecutionSubmission = ProgramSubmission;

fn validate_identity(
    version: u32,
    run: &str,
    thread: &str,
    name: &str,
    hash: &str,
) -> Result<(), Error> {
    if version != 2
        || run.trim().is_empty()
        || run.len() > 4096
        || thread.trim().is_empty()
        || thread.len() > 4096
        || name.trim().is_empty()
        || hash.len() != 64
        || !hash.bytes().all(|c| c.is_ascii_hexdigit())
    {
        return Err(Error::Composition(
            "invalid queued job identity/version".into(),
        ));
    }
    Ok(())
}

impl ProgramSubmission {
    pub fn for_program(
        compiled: &CompiledProgram,
        thread_id: impl Into<String>,
        run_id: impl Into<String>,
        input: Option<PendingInterjection<crate::InputPart>>,
    ) -> Result<Self, Error> {
        let submission = Self {
            schema_version: 2,
            run_id: run_id.into(),
            thread_id: thread_id.into(),
            snapshot: compiled.snapshot.clone(),
            composition_digest: digest(compiled.composition_identity().as_bytes()),
            input,
            resource_root_run_id: None,
            resource_depth: 0,
        };
        submission.validate()?;
        Ok(submission)
    }

    /// The accepted, digest-bound task authority. None preserves the
    /// pre-existing job's scope; only native admission binds a new task.
    pub fn resource_root_run_id(&self) -> Option<&str> {
        self.resource_root_run_id.as_deref()
    }
    pub fn resource_depth(&self) -> u32 {
        self.resource_depth
    }
    pub(crate) fn bind_resource_root(&mut self, root: String, depth: u32) -> Result<(), Error> {
        crate::system::bounded_name(&root)?;
        if self
            .resource_root_run_id
            .as_ref()
            .is_some_and(|old| old != &root || self.resource_depth != depth)
        {
            return Err(Error::Checkpoint(
                "task resource binding cannot change".into(),
            ));
        }
        self.resource_root_run_id = Some(root);
        self.resource_depth = depth;
        Ok(())
    }
    pub(crate) fn without_resource_root(mut self) -> Self {
        self.resource_root_run_id = None;
        self.resource_depth = 0;
        self
    }
    pub(crate) fn require_unbound_resource_root(&self) -> Result<(), Error> {
        if self.resource_root_run_id.is_some() || self.resource_depth != 0 {
            return Err(Error::Composition(
                "task resource binding is native admission authority".into(),
            ));
        }
        Ok(())
    }
    pub fn validate(&self) -> Result<(), Error> {
        if let Some(root) = &self.resource_root_run_id {
            crate::system::bounded_name(root)?;
        } else if self.resource_depth != 0 {
            return Err(Error::Checkpoint(
                "resource depth requires a task binding".into(),
            ));
        }
        validate_identity(
            self.schema_version,
            &self.run_id,
            &self.thread_id,
            self.snapshot.name(),
            &self.composition_digest,
        )?;
        if let Some(input) = &self.input {
            crate::mailbox::validate_message(input)?;
        }
        if self.snapshot.version != 2
            || self.snapshot.is_agent() != self.input.is_some()
            || serde_json::to_vec(&self.snapshot)
                .map_err(encoding_error)?
                .len()
                > 16 * 1024 * 1024
            || serde_json::to_vec(self).map_err(encoding_error)?.len() > 18 * 1024 * 1024
        {
            return Err(Error::Composition(
                "Program job requires v2 snapshot, input only for Agent, and at most 18 MiB".into(),
            ));
        }
        Ok(())
    }

    pub fn thread_key(&self) -> String {
        crate::state::checkpoint_key(self.snapshot.name(), &self.thread_id)
    }

    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn restore(
        &self,
        registry: &crate::registry::ModuleRegistry,
    ) -> Result<ExecutionPlan, Error> {
        self.validate()?;
        Ok(ExecutionPlan::program(&self.snapshot.restore(registry)?))
    }

    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn initial_input(&self) -> RunInput {
        match &self.input {
            None => RunInput::default(),
            Some(input) if input.attachments.is_empty() => RunInput::new(&input.text),
            Some(input) => RunInput::multimodal(
                std::iter::once(crate::InputPart::Text {
                    text: input.text.clone(),
                })
                .chain(input.attachments.iter().cloned())
                .collect(),
            ),
        }
    }
}

/// Unified Turn waiting subclasses (`Waiting(Approval | HumanInput | BudgetExceeded | Reconciliation)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitReason {
    Approval,
    HumanInput,
    BudgetExceeded,
    Reconciliation,
}

/// Unified Turn state machine:
/// `Queued -> Running <-> Waiting(Approval | HumanInput | BudgetExceeded | Reconciliation) -> Closed | Cancelled | Failed`
/// (plus `Abandoned` for administratively sealed threads).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    Waiting,
    /// A recorded execution failure remains the queue head for explicit recovery.
    Failed,
    Closed,
    Cancelled,
    Abandoned,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProgramJobRecord {
    pub sequence: u64,
    pub digest: String,
    pub submission: ProgramSubmission,
    pub status: JobStatus,
}

pub type ExecutionJobRecord = ProgramJobRecord;

impl JobStatus {
    pub fn storage_name(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Failed => "failed",
            Self::Closed => "closed",
            Self::Cancelled => "cancelled",
            Self::Abandoned => "abandoned",
        }
    }
    pub fn from_storage(value: &str) -> Result<Self, Error> {
        match value {
            "queued" => Ok(Self::Queued),
            "running" => Ok(Self::Running),
            "waiting" => Ok(Self::Waiting),
            "failed" => Ok(Self::Failed),
            "closed" => Ok(Self::Closed),
            "cancelled" => Ok(Self::Cancelled),
            "abandoned" => Ok(Self::Abandoned),
            _ => Err(Error::Checkpoint("unknown job status".into())),
        }
    }
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Closed | Self::Cancelled | Self::Abandoned)
    }
}

/// Shared outcome classification, independent of backend and UI.
pub fn run_outcome_status(outcome: &crate::RunOutcome) -> &'static str {
    outcome.status().as_str()
}

/// Historical receipts are immutable. Releases before C12 classified the two
/// raw length aliases as "completed" (not canonical "length"). Permit only
/// this known old representation when reading a receipt, never when writing.
pub fn stored_run_outcome_status_matches(outcome: &crate::RunOutcome, recorded: &str) -> bool {
    recorded == run_outcome_status(outcome)
        || recorded == "completed"
            && matches!(
                outcome,
                crate::RunOutcome::Completed { state, .. }
                    if state.completion_info.refusal.is_none()
                        && matches!(state.completion_info.stop_reason.as_deref(),
                            Some("max_tokens" | "max_output_tokens"))
            )
}

/// Execution identity must bind the original native checkpoint key.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) fn validate_run_identity(
    record: &crate::history::ExecutionRecord,
    lease_key: &str,
) -> Result<(), Error> {
    if record.run_id.trim().is_empty()
        || record.run_id.len() > 4096
        || record.thread_id.trim().is_empty()
        || record.thread_id.len() > 4096
        || record.snapshot.version != 2
        || record.composition.is_empty()
        || crate::state::checkpoint_key(record.snapshot.name(), &record.thread_id) != lease_key
    {
        return Err(Error::Checkpoint("invalid run admission identity".into()));
    }
    Ok(())
}

/// Public begin accepts a new running record, not historical outcome evidence.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) fn validate_run_admission(
    record: &crate::history::ExecutionRecord,
    lease_key: &str,
) -> Result<(), Error> {
    validate_run_identity(record, lease_key)?;
    if record.status != "running"
        || record.outcome.is_some()
        || record.error.is_some()
        || record.model_failure.is_some()
    {
        return Err(Error::Checkpoint("invalid run admission identity".into()));
    }
    Ok(())
}

/// Run identity is immutable across admission, resume and settlement.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) fn validate_same_execution_identity(
    old: &crate::history::ExecutionRecord,
    record: &crate::history::ExecutionRecord,
) -> Result<(), Error> {
    if old.run_id != record.run_id
        || old.thread_id != record.thread_id
        || old.composition != record.composition
        || old.submission != record.submission
        || serde_json::to_value(&old.snapshot).map_err(encoding_error)?
            != serde_json::to_value(&record.snapshot).map_err(encoding_error)?
    {
        return Err(Error::Checkpoint("run receipt identity changed".into()));
    }
    Ok(())
}

/// Compare the original immutable receipt, including its historical status.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) fn validate_exact_execution_receipt(
    old: &crate::history::ExecutionRecord,
    record: &crate::history::ExecutionRecord,
) -> Result<(), Error> {
    if serde_json::to_value(old).map_err(encoding_error)?
        != serde_json::to_value(record).map_err(encoding_error)?
    {
        return Err(Error::Checkpoint(
            "terminal run receipt cannot change".into(),
        ));
    }
    Ok(())
}

/// A terminal job accepts only an identical receipt, without another write.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) fn terminal_job_replay(
    status: JobStatus,
    old: &crate::history::ExecutionRecord,
    record: &crate::history::ExecutionRecord,
) -> Result<bool, Error> {
    if !status.is_terminal() {
        return Ok(false);
    }
    validate_exact_execution_receipt(old, record)?;
    Ok(true)
}

/// A direct run must explicitly begin again before changing its receipt.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) fn direct_run_replay(
    old: &crate::history::ExecutionRecord,
    record: &crate::history::ExecutionRecord,
) -> Result<bool, Error> {
    if old.status == "running" {
        return Ok(false);
    }
    validate_exact_execution_receipt(old, record)?;
    Ok(true)
}

/// New terminal records must persist exactly the same status as the runtime.
pub(crate) fn validate_finished_run_status(
    record: &crate::history::ExecutionRecord,
) -> Result<(), Error> {
    let valid = match &record.outcome {
        Some(outcome) => record.status == run_outcome_status(outcome) && record.error.is_none(),
        None => record.status == "failed" && record.error.is_some(),
    };
    if valid {
        Ok(())
    } else {
        Err(Error::Checkpoint("run outcome/status mismatch".into()))
    }
}

/// The original submission, composition and immutable result must match before
/// any backend can return a closed-job receipt.
pub fn validate_job_run(
    record: &crate::history::ExecutionRecord,
    submission: &ProgramSubmission,
    hash: &str,
) -> Result<(), Error> {
    if record.submission.as_deref() != Some(hash)
        || record.run_id != submission.run_id
        || record.thread_id != submission.thread_id
        || digest(record.composition.as_bytes()) != submission.composition_digest
        || serde_json::to_value(&record.snapshot).map_err(encoding_error)?
            != serde_json::to_value(&submission.snapshot).map_err(encoding_error)?
    {
        return Err(Error::Checkpoint(
            "closed job receipt identity changed".into(),
        ));
    }
    Ok(())
}
pub fn cached_job_outcome(
    record: crate::history::ExecutionRecord,
    submission: &ProgramSubmission,
    hash: &str,
) -> Result<crate::RunOutcome, Error> {
    validate_job_run(&record, submission, hash)?;
    let outcome = record
        .outcome
        .ok_or_else(|| Error::Checkpoint("closed job has no outcome".into()))?;
    if !stored_run_outcome_status_matches(&outcome, &record.status) || record.error.is_some() {
        return Err(Error::Checkpoint("closed job result/status changed".into()));
    }
    Ok(outcome)
}

/// Completion cannot close a job until the original initial input is durably
/// acknowledged and the checkpoint contains no unfinished work.
pub fn finished_job_status(
    record_status: &str,
    current: JobStatus,
    checkpoint: Option<&crate::Checkpoint>,
    proof: &crate::mailbox::InitialInputProof,
) -> JobStatus {
    let initialized =
        checkpoint.is_some_and(|cp| cp.state.input_progress.initial.as_ref() == Some(proof));
    let safe = initialized
        && current == JobStatus::Running
        && checkpoint.is_some_and(|cp| !cp.state.has_pending_work());
    match record_status {
        "failed" => JobStatus::Failed,
        "paused" | "budget_exceeded" => JobStatus::Waiting,
        "cancelled" if !initialized => JobStatus::Cancelled,
        _ if safe => JobStatus::Closed,
        _ => JobStatus::Waiting,
    }
}
