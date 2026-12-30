//! Fenced execution/settlement commands. Each method is one native authority
//! transaction; no SQL connection or transaction closure crosses this boundary.
use super::{ApprovalMode, ManagedActionRecord};
use crate::{
    Error, RunOutcome,
    agent::RunEvent,
    events::EventScope,
    history::{ChildRunRecord, ExecutionRecord},
    lease::LeaseAuthority,
};

#[derive(Clone, Debug)]
pub struct ActionReceiptIdentity {
    pub root_run_id: String,
    pub command_id: String,
    pub request_digest: String,
}
#[derive(Clone, Debug)]
pub struct ActionClaim {
    pub record: ManagedActionRecord,
    pub job_closed: bool,
}
/// Prepared by the trusted descendant-control preflight. The backend still
/// checks the original root, journal CAS and management receipt in one native
/// transaction; no external caller can construct an arbitrary checkpoint.
#[derive(Clone, Debug)]
pub struct PreparedControl {
    pub(crate) command: super::RunControlCommand,
    pub(crate) key: String,
    pub(crate) expected_revision: Option<u64>,
    pub(crate) next: Option<crate::Checkpoint>,
}
impl PreparedControl {
    pub fn command(&self) -> &super::RunControlCommand {
        &self.command
    }
    pub fn journal_key(&self) -> &str {
        &self.key
    }
    pub fn expected_revision(&self) -> Option<u64> {
        self.expected_revision
    }
    pub fn next_checkpoint(&self) -> Option<&crate::Checkpoint> {
        self.next.as_ref()
    }

    /// Validates the prepared journal against the original execution identity
    /// and current checkpoint. A backend must still authorize the live lease,
    /// active root, initialized input and optional managed action, then commit
    /// the CAS and admission in its one native transaction.
    pub fn validate(
        &self,
        record: &ExecutionRecord,
        current: Option<&crate::Checkpoint>,
    ) -> Result<(), Error> {
        let invalid = || Error::Checkpoint("controller journal changed during admission".into());
        if self.key
            != crate::identity::key_hash(
                "child-controls-v1",
                &[&record.composition, &record.thread_id, &record.run_id],
            )
            || current.map(|cp| cp.revision) != self.expected_revision
        {
            return Err(invalid());
        }
        let (id, own, other, exact) = match &self.command {
            super::RunControlCommand::RetryModel(cmd) => (
                &cmd.command_id,
                "commands",
                "cancel_commands",
                serde_json::to_value(cmd).map_err(|_| invalid())?,
            ),
            super::RunControlCommand::ResumeChildCancel(cmd) => (
                &cmd.command_id,
                "cancel_commands",
                "commands",
                serde_json::to_value(cmd).map_err(|_| invalid())?,
            ),
        };
        if id.trim().is_empty() || id.len() > 256 {
            return Err(invalid());
        }
        let validate_checkpoint = |cp: &crate::Checkpoint| {
            if cp.version != 1 || cp.composition != record.composition || !cp.state.data.is_object()
            {
                return Err(invalid());
            }
            Ok(())
        };
        if let Some(cp) = current {
            validate_checkpoint(cp)?;
        }
        let existing = current.and_then(|cp| cp.state.data.get(own)?.get(id));
        let conflict = current.and_then(|cp| cp.state.data.get(other)?.get(id));
        match &self.next {
            None if existing == Some(&exact) && conflict.is_none() => Ok(()),
            None => Err(invalid()),
            Some(next) => {
                validate_checkpoint(next)?;
                if existing.is_some()
                    || conflict.is_some()
                    || self.expected_revision.unwrap_or(0).checked_add(1) != Some(next.revision)
                    || next.state.data.get(own).and_then(|m| m.get(id)) != Some(&exact)
                    || next.state.data.get(other).and_then(|m| m.get(id)).is_some()
                {
                    return Err(invalid());
                }
                let empty = serde_json::Map::new();
                for (field, insertion) in [(own, true), (other, false)] {
                    let before = current
                        .and_then(|cp| cp.state.data.get(field))
                        .map(|m| m.as_object().ok_or_else(invalid))
                        .transpose()?
                        .unwrap_or(&empty);
                    let after = next
                        .state
                        .data
                        .get(field)
                        .map(|m| m.as_object().ok_or_else(invalid))
                        .transpose()?
                        .unwrap_or(&empty);
                    if after.len() != before.len() + usize::from(insertion)
                        || before.iter().any(|(k, v)| after.get(k) != Some(v))
                    {
                        return Err(invalid());
                    }
                }
                let before = current
                    .map(|cp| {
                        cp.state
                            .data
                            .get("sequence")
                            .and_then(serde_json::Value::as_u64)
                            .ok_or_else(invalid)
                    })
                    .transpose()?
                    .unwrap_or(0);
                if before.checked_add(1)
                    != next
                        .state
                        .data
                        .get("sequence")
                        .and_then(serde_json::Value::as_u64)
                {
                    return Err(invalid());
                }
                Ok(())
            }
        }
    }
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn validate_action(
        &self,
        record: &ExecutionRecord,
        identity: &ActionReceiptIdentity,
        current: &ManagedActionRecord,
    ) -> Result<(), Error> {
        validate_action_receipt(record, identity, current)?;
        match &current.action.command {
            super::RunCommand::Control { control }
                if serde_json::to_value(control)
                    .map_err(|e| Error::Checkpoint(e.to_string()))?
                    == serde_json::to_value(&self.command)
                        .map_err(|e| Error::Checkpoint(e.to_string()))? =>
            {
                Ok(())
            }
            _ => Err(Error::Checkpoint(
                "management control command changed".into(),
            )),
        }
    }
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) fn validate_action_receipt(
    record: &ExecutionRecord,
    identity: &ActionReceiptIdentity,
    current: &ManagedActionRecord,
) -> Result<(), Error> {
    if current.finished
        || current.action.run_id != identity.root_run_id
        || record.run_id != identity.root_run_id
        || current.action.command_id != identity.command_id
        || super::managed_action_digest(&current.action)? != identity.request_digest
    {
        return Err(Error::Checkpoint(
            "management command receipt changed".into(),
        ));
    }
    Ok(())
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) fn validate_action_outcome(
    record: &ExecutionRecord,
    outcome: &Result<RunOutcome, String>,
) -> Result<(), Error> {
    match (outcome, &record.outcome, &record.error) {
        (Ok(result), Some(saved), None)
            if serde_json::to_value(result).map_err(|e| Error::Checkpoint(e.to_string()))?
                == serde_json::to_value(saved).map_err(|e| Error::Checkpoint(e.to_string()))? =>
        {
            Ok(())
        }
        (Err(error), None, Some(saved)) if error == saved => Ok(()),
        _ => Err(Error::Checkpoint(
            "management outcome differs from terminal root receipt".into(),
        )),
    }
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) fn validate_controlled_checkpoint(
    record: &ExecutionRecord,
    cp: Option<&crate::Checkpoint>,
    job: Option<(&super::ProgramSubmission, &str, super::JobStatus)>,
) -> Result<(), Error> {
    let cp = cp.ok_or_else(|| Error::Checkpoint("controlled root checkpoint missing".into()))?;
    if cp.version != 1
        || cp.composition != record.composition
        || cp
            .state
            .execution_run_id
            .as_ref()
            .is_some_and(|id| id != &record.run_id)
    {
        return Err(Error::Checkpoint(
            "controlled root checkpoint identity changed".into(),
        ));
    }
    if let Some((submission, digest, status)) = job {
        super::validate_job_run(record, submission, digest)?;
        if status.is_terminal()
            || cp.state.execution_run_id.as_ref() != Some(&record.run_id)
            || cp.state.input_progress.initial.as_ref()
                != Some(&crate::mailbox::InitialInputProof {
                    run_id: record.run_id.clone(),
                    thread_id: record.thread_id.clone(),
                    digest: digest.into(),
                })
        {
            return Err(Error::Checkpoint(
                "controlled job initial input proof missing or changed".into(),
            ));
        }
    } else if record.submission.is_some() {
        return Err(Error::Checkpoint("controlled job disappeared".into()));
    }
    Ok(())
}

pub type EventBatch = Vec<(EventScope, RunEvent, u64)>;

/// Execution lifecycle and the dependent job/session/action receipts share
/// the lease authority. This is one transaction per method, not permission to
/// independently implement checkpoint, job, command or mailbox on other DBs.
#[async_trait::async_trait]
pub trait RunLifecycle: LeaseAuthority {
    async fn validate_open_thread(&self, proof: &Self::Proof) -> Result<(), Error>;
    async fn apply_administrative_action(
        &self,
        proof: &Self::Proof,
        command_id: &str,
    ) -> Result<ManagedActionRecord, Error>;
    async fn begin_execution(
        &self,
        proof: &Self::Proof,
        record: ExecutionRecord,
        resume: bool,
    ) -> Result<String, Error>;
    async fn begin_controlled_execution(
        &self,
        _proof: &Self::Proof,
        _record: ExecutionRecord,
        _control: PreparedControl,
        _action: Option<ActionReceiptIdentity>,
    ) -> Result<String, Error> {
        Err(Error::Checkpoint(
            "authority does not implement atomic controlled admission".into(),
        ))
    }
    async fn finish_execution(
        &self,
        proof: &Self::Proof,
        record: ExecutionRecord,
    ) -> Result<(), Error>;
    async fn finish_execution_with_action(
        &self,
        proof: &Self::Proof,
        record: ExecutionRecord,
        action: ActionReceiptIdentity,
        outcome: Result<RunOutcome, String>,
    ) -> Result<ManagedActionRecord, Error>;
    async fn claim_managed_action(
        &self,
        proof: &Self::Proof,
        command_id: &str,
    ) -> Result<ActionClaim, Error>;
    async fn settle_managed_action(
        &self,
        proof: &Self::Proof,
        action: ActionReceiptIdentity,
        outcome: Result<RunOutcome, String>,
    ) -> Result<ManagedActionRecord, Error>;
    async fn execution_approval_mode(
        &self,
        proof: &Self::Proof,
        root: &str,
    ) -> Result<Option<ApprovalMode>, Error>;
    async fn begin_attached_child(
        &self,
        proof: &Self::Proof,
        record: ChildRunRecord,
    ) -> Result<(), Error>;
    async fn end_attached_child(
        &self,
        proof: &Self::Proof,
        root: &str,
        child: &str,
        status: String,
        error: Option<String>,
    ) -> Result<(), Error>;
    async fn record_control_node(
        &self,
        proof: &Self::Proof,
        record: ChildRunRecord,
    ) -> Result<(), Error>;
    async fn append_stable_event(
        &self,
        proof: &Self::Proof,
        root: &str,
        scope: EventScope,
        event: RunEvent,
        key: String,
        timestamp_ms: u64,
    ) -> Result<(), Error>;
    async fn append_event_batch(
        &self,
        proof: &Self::Proof,
        root: &str,
        events: EventBatch,
    ) -> Result<Vec<u64>, Error>;
}
