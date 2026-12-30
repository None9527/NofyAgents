//! Persist accepted Program inputs before starting execution.
//! Turn-Boundary Immutable Pinning guarantees each queued Turn executes on its
//! frozen release; Session threads adopt newer releases cleanly between turns.
use super::*;
use crate::runtime_contract::{
    ClaimedJob, ClosedJobIdentity, ManagedAdmission, SavedJobSubmission as Saved,
};
#[cfg(feature = "sqlite")]
use crate::runtime_contract::{JobLifecycle, OwnedWorkAdmission};
#[cfg(feature = "sqlite")]
mod native;
#[cfg(feature = "sqlite")]
use native::{insert, load, status};
mod initial;
#[cfg(feature = "sqlite")]
mod lifecycle;
mod worker;
#[cfg(feature = "sqlite")]
pub(super) use lifecycle::{finish, validate_begin};
#[cfg(feature = "sqlite")]
pub(in crate::supervisor) use worker::cancel_queued;
mod managed;
#[cfg(feature = "sqlite")]
pub(in crate::supervisor) use managed::actions::{
    enqueue as enqueue_work_action, settle_in_tx as settle_action_in_tx,
};
#[cfg(feature = "sqlite")]
pub(super) use managed::read_request as read_managed_request;
#[cfg(feature = "workflow")]
pub use managed::{HumanRecoveryPage, HumanRecoveryTarget};
mod replay;
mod submission;

#[cfg(feature = "sqlite")]
use crate::mailbox::MailEnvelope;
use crate::mailbox::{InitialInputBinding, InitialInputProof, InitialInputReceipt, InputAddress};
#[cfg(feature = "sqlite")]
pub(in crate::supervisor) use managed::ensure_thread_open;
pub use managed::sessions::{
    ForkSource, SessionBranch, SessionChange, SessionCommand, SessionCommandError, SessionFork,
    SessionPinMode, SessionPlan, SessionPlanView, SessionPolicyEpoch, SessionPolicySelection,
    SessionReceipt, SessionRecord, SessionRequest, SessionRoute, SessionRouteView, SessionStart,
    SessionState, SessionTurn, SessionTurnInput, SessionTurnRequest, SessionView,
    check_history_compatibility, check_program_history_compatibility,
};
#[cfg(feature = "sqlite")]
pub(in crate::supervisor) use managed::sessions::{
    bind_session, budget_root, can_adopt_turn_composition,
    profiles::admission::finish as session_finished,
};
#[cfg(feature = "sqlite")]
pub(crate) use managed::sessions::{
    inherited_media_candidate, resource_root_for_run, verify_inherited_media,
};
pub use managed::{
    Abandonment, ManagedAction, ManagedActionRecord, ManagedCommand, ManagedRun, ManagedRunRequest,
    RunCommand,
};
use sha2::{Digest, Sha256};
pub use submission::{
    ExecutionJobRecord, ExecutionSubmission, JobStatus, ProgramJobRecord, ProgramSubmission,
    WaitReason,
};

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

impl<A: RuntimeAuthority> RunSupervisor<A> {
    pub async fn submit_program(
        &self,
        submission: ProgramSubmission,
    ) -> Result<ProgramJobRecord, Error> {
        self.store.enqueue_program_job(submission).await
    }
}

#[derive(Clone)]
struct Admission(InitialInputProof);

struct InitialReceipt<A: RuntimeAuthority> {
    store: A,
    lease: Lease,
    saved: Saved,
    proof: InitialInputProof,
}

impl<A: RuntimeAuthority> RunSupervisor<A> {
    pub(super) async fn attach_job(
        &self,
        compiled: &ExecutionPlan,
        input: &RunInput,
        context: &mut RunContext,
        lease: &Lease,
        defer_initial_ack: bool,
    ) -> Result<Option<String>, Error> {
        let Some(job) = self.store.load_fenced_job(lease, &context.run_id).await? else {
            return Ok(None);
        };
        if matches!(job.status, JobStatus::Cancelled | JobStatus::Abandoned) {
            return Err(Error::Checkpoint("job was cancelled or abandoned".into()));
        }
        let hash = job.digest;
        let saved = Saved {
            submission: job.submission,
        };
        if saved.submission.thread_id != context.thread_id
            || saved.submission.composition_digest
                != digest(compiled.agent.composition_identity().as_bytes())
            || serde_json::to_value(&saved.submission.snapshot).map_err(receipt_error)?
                != serde_json::to_value(&compiled.snapshot).map_err(receipt_error)?
        {
            return Err(Error::Checkpoint(
                "job configuration/identity changed".into(),
            ));
        }
        let proof = saved.proof()?;
        let checkpoint = self.store.fenced_state(lease)?.load(&lease.key).await?;
        let initialized = checkpoint.as_ref().is_some_and(|checkpoint| {
            checkpoint.state.input_progress.initial.as_ref() == Some(&proof)
        });
        if !input.resume
            && !context
                .capabilities
                .get::<Admission>()
                .is_some_and(|admission| admission.0 == proof)
        {
            return Err(Error::Checkpoint(
                "submitted job must start through the job worker".into(),
            ));
        }
        if input.resume && !initialized {
            return Err(Error::Checkpoint(
                "job initialization must continue through the job worker".into(),
            ));
        }
        self.bind_original_media(context, &saved.submission, lease, checkpoint.as_ref())?;
        let receipt = Arc::new(InitialReceipt {
            store: self.store.clone(),
            lease: lease.clone(),
            saved,
            proof,
        });
        // A prepared descendant control admits the initialized input and
        // controller checkpoint atomically inside the existing authority.
        if initialized && !defer_initial_ack {
            receipt.acknowledge().await?;
        }
        context.capabilities.insert(InitialInputBinding(receipt));
        Ok(Some(hash))
    }
}
