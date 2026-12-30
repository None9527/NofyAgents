//! Persist accepted Program inputs before starting execution.
//! Turn-Boundary Immutable Pinning guarantees each queued Turn executes on its
//! frozen release; Session threads adopt newer releases cleanly between turns.
use super::*;
use crate::runtime_contract::{
    ClaimedJob, ClosedJobIdentity, JobLifecycle, ManagedAdmission, OwnedWorkAdmission,
    SavedJobSubmission as Saved,
};
mod initial;
mod lifecycle;
mod worker;
pub(super) use lifecycle::{finish, validate_begin};
pub(in crate::supervisor) use worker::cancel_queued;
mod managed;
pub(in crate::supervisor) use managed::actions::{
    enqueue as enqueue_work_action, settle_in_tx as settle_action_in_tx,
};
pub(super) use managed::read_request as read_managed_request;
#[cfg(feature = "workflow")]
pub use managed::{HumanRecoveryPage, HumanRecoveryTarget};
mod replay;
mod submission;

use crate::mailbox::{
    InitialInputBinding, InitialInputProof, InitialInputReceipt, InputAddress, MailEnvelope,
};
pub(in crate::supervisor) use managed::ensure_thread_open;
pub use managed::sessions::{
    ForkSource, SessionBranch, SessionChange, SessionCommand, SessionCommandError, SessionFork,
    SessionPinMode, SessionPlan, SessionPlanView, SessionPolicyEpoch, SessionPolicySelection,
    SessionReceipt, SessionRecord, SessionRequest, SessionRoute, SessionRouteView, SessionStart,
    SessionState, SessionTurn, SessionTurnInput, SessionTurnRequest, SessionView,
    check_history_compatibility, check_program_history_compatibility,
};
pub(in crate::supervisor) use managed::sessions::{
    bind_session, budget_root, can_adopt_turn_composition,
    profiles::admission::finish as session_finished,
};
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

fn status(value: &str) -> Result<JobStatus, Error> {
    JobStatus::from_storage(value)
}

fn insert(
    tx: &rusqlite::Transaction<'_>,
    saved: Saved,
    now: u64,
    allow_session_adoption: bool,
) -> Result<ProgramJobRecord, Error> {
    saved.submission.validate()?;
    let hash = saved.digest()?;
    let submission = &saved.submission;
    let thread = submission.thread_key();
    let previous: Option<(u64, String, String)> = tx
        .query_row(
            "SELECT sequence, digest, status FROM agent_runtime_jobs WHERE run_id = ?1",
            [&submission.run_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(db_error)?;
    if let Some((sequence, old, state)) = previous {
        if old != hash {
            return Err(Error::Checkpoint(
                "job run ID reused with different submission".into(),
            ));
        }
        crate::durable::media_stage::publish_job_media(tx, submission, false)?;
        return Ok(ProgramJobRecord {
            sequence,
            digest: hash,
            submission: saved.submission,
            status: status(&state)?,
        });
    }
    ensure_thread_open(tx, &thread)?;
    let exists: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_runtime_runs WHERE id = ?1)",
            [&submission.run_id],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    if exists {
        return Err(Error::Checkpoint(
            "job run ID already belongs to a run".into(),
        ));
    }
    if !allow_session_adoption {
        let checkpoint: Option<String> = tx
            .query_row(
                "SELECT payload FROM agent_runtime_checkpoints WHERE key = ?1",
                [&thread],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_error)?;
        if let Some(checkpoint) = checkpoint {
            let checkpoint = crate::durable::decode_checkpoint_payload(tx, &thread, &checkpoint)?;
            if digest(checkpoint.composition.as_bytes()) != submission.composition_digest {
                return Err(Error::Composition(
                    "runtime thread composition changed; start a new thread".into(),
                ));
            }
        }
        let queued: Option<String> = tx
            .query_row(
                "SELECT payload FROM agent_runtime_jobs
                 WHERE thread_key = ?1 AND status != 'cancelled'
                 ORDER BY sequence LIMIT 1",
                [&thread],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_error)?;
        if let Some(queued) = queued {
            let queued: Saved = serde_json::from_str(&queued).map_err(db_error)?;
            if queued.submission.composition_digest != submission.composition_digest {
                return Err(Error::Composition(
                    "thread already has a different submitted composition".into(),
                ));
            }
        }
    }
    let (pending, bytes): (u64, u64) = tx
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(length(CAST(payload AS BLOB))), 0)
             FROM agent_runtime_jobs
             WHERE thread_key = ?1 AND status NOT IN ('closed', 'cancelled', 'abandoned')",
            [&thread],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(db_error)?;
    let payload = serde_json::to_string(&saved).map_err(db_error)?;
    if pending >= 1024 || bytes.saturating_add(payload.len() as u64) > 32 * 1024 * 1024 {
        return Err(Error::Checkpoint(
            "thread job queue capacity exceeded".into(),
        ));
    }
    tx.execute(
        "INSERT INTO agent_runtime_jobs(run_id, thread_key, digest, payload, status)
         VALUES(?1, ?2, ?3, ?4, 'queued')",
        params![submission.run_id, thread, hash, payload],
    )
    .map_err(db_error)?;
    let sequence = u64::try_from(tx.last_insert_rowid()).map_err(db_error)?;
    crate::durable::media_stage::publish_job_media(tx, submission, true)?;
    managed::sessions::profiles::admission::enqueue(tx, &saved, sequence, now)?;
    Ok(ProgramJobRecord {
        sequence,
        digest: hash,
        submission: saved.submission,
        status: JobStatus::Queued,
    })
}

impl<A: RuntimeAuthority> RunSupervisor<A> {
    pub async fn submit_program(
        &self,
        submission: ProgramSubmission,
    ) -> Result<ProgramJobRecord, Error> {
        self.store.enqueue_program_job(submission).await
    }
}

impl SqliteStore {
    pub async fn program_job(&self, run_id: &str) -> Result<Option<ProgramJobRecord>, Error> {
        self.execution_job(run_id).await
    }

    pub async fn execution_job(&self, run_id: &str) -> Result<Option<ExecutionJobRecord>, Error> {
        let run_id = run_id.to_string();
        self.read_transaction(move |tx| {
            let row: Option<(u64, String, String, String)> = tx
                .query_row(
                    "SELECT sequence, digest, payload, status
                     FROM agent_runtime_jobs WHERE run_id = ?1",
                    [run_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()
                .map_err(db_error)?;
            row.map(|(sequence, hash, payload, state)| {
                let saved: Saved = serde_json::from_str(&payload).map_err(db_error)?;
                if saved.digest()? != hash {
                    return Err(Error::Checkpoint("job submission digest mismatch".into()));
                }
                saved.submission.validate()?;
                Ok(ProgramJobRecord {
                    sequence,
                    digest: hash,
                    submission: saved.submission,
                    status: status(&state)?,
                })
            })
            .transpose()
        })
        .await
    }
}

fn load(
    tx: &rusqlite::Transaction<'_>,
    run_id: &str,
) -> Result<Option<(u64, String, Saved, String)>, Error> {
    let row: Option<(u64, String, String, String)> = tx
        .query_row(
            "SELECT sequence, digest, payload, status FROM agent_runtime_jobs WHERE run_id = ?1",
            [run_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(db_error)?;
    row.map(|(sequence, hash, payload, state)| {
        let saved: Saved = serde_json::from_str(&payload).map_err(db_error)?;
        if saved.digest()? != hash {
            return Err(Error::Checkpoint("job submission digest mismatch".into()));
        }
        saved.submission.validate()?;
        Ok((sequence, hash, saved, state))
    })
    .transpose()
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
            || serde_json::to_value(&saved.submission.snapshot).map_err(db_error)?
                != serde_json::to_value(&compiled.snapshot).map_err(db_error)?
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

#[async_trait::async_trait]
impl JobLifecycle for SqliteStore {
    async fn enqueue_program_job(
        &self,
        submission: ProgramSubmission,
    ) -> Result<ProgramJobRecord, Error> {
        submission.validate()?;
        submission.require_unbound_resource_root()?;
        let now = self.clock.now_ms();
        self.transaction(move |tx| insert(tx, Saved { submission }, now, false))
            .await
    }
    async fn enqueue_managed_job(
        &self,
        request: ManagedRunRequest,
        submission: ProgramSubmission,
        ownership: Option<OwnedWorkAdmission<Lease>>,
    ) -> Result<ManagedAdmission, Error> {
        self.enqueue_managed_job_native(request, submission, ownership)
            .await
    }
    async fn next_queued_job(&self, thread_key: &str) -> Result<Option<String>, Error> {
        self.next_queued_job_native(thread_key).await
    }
    async fn claim_queued_job(
        &self,
        proof: &Lease,
        run_id: &str,
        expected_digest: &str,
        require_runnable: bool,
    ) -> Result<Option<ClaimedJob>, Error> {
        self.claim_queued_job_native(proof, run_id, expected_digest, require_runnable)
            .await
    }
    async fn load_fenced_job(
        &self,
        proof: &Lease,
        run_id: &str,
    ) -> Result<Option<ProgramJobRecord>, Error> {
        let lease = proof.clone();
        let root = run_id.to_owned();
        let clock = self.clock.clone();
        self.transaction(move |tx| {
            check_lease(tx, &lease, clock.now_ms())?;
            load(tx, &root)?
                .map(|(sequence, digest, saved, state)| {
                    if saved.submission.thread_key() != lease.key {
                        return Err(Error::Checkpoint(
                            "job lease belongs to another thread".into(),
                        ));
                    }
                    Ok(ProgramJobRecord {
                        sequence,
                        digest,
                        submission: saved.submission,
                        status: status(&state)?,
                    })
                })
                .transpose()
        })
        .await
    }
    async fn acknowledge_initial_job_input(
        &self,
        proof: &Lease,
        saved: &Saved,
    ) -> Result<(), Error> {
        self.acknowledge_initial_job_input_native(proof, saved)
            .await
    }
    async fn closed_job_outcome(
        &self,
        proof: &Lease,
        identity: ClosedJobIdentity,
    ) -> Result<Option<RunOutcome>, Error> {
        self.closed_job_outcome_native(proof, identity).await
    }
    async fn cancel_queued_job(&self, run_id: &str) -> Result<(), Error> {
        let run = run_id.to_owned();
        let clock = self.clock.clone();
        self.transaction(move |tx| cancel_queued(tx, &run, clock.now_ms()))
            .await
    }
}
