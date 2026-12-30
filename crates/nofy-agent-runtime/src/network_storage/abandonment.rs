//! Administrative termination seals the original namespace without settling
//! or inventing a result for any unresolved business effect.
use super::*;
use crate::runtime_contract::{
    Abandonment, JobStatus, ManagedAction, ManagedActionRecord, RunCommand, SavedActionResult,
    cached_job_outcome, validate_job_run,
};

impl NetworkRuntimeCore {
    pub async fn validate_open_thread(&self, proof: &Lease) -> Result<(), Error> {
        let mut tx = self.begin().await?;
        self.check_lease(&mut tx, proof).await?;
        if self
            .lock_thread(&mut tx, proof.key(), false)
            .await?
            .is_some_and(|t| t.abandoned.is_some())
        {
            return Err(invalid(
                "thread was abandoned and sealed; choose a new thread",
            ));
        }
        self.check_lease(&mut tx, proof).await?;
        tx.commit().await
    }
    async fn read_abandonment(
        &self,
        tx: &mut NativeTransaction<'_>,
        run: &str,
    ) -> Result<Option<Abandonment>, Error> {
        let Some(job) = self.read_job(tx, run, false).await? else {
            return Ok(None);
        };
        let stmt = self.query(
            concat!(
                "SELECT original_key,abandoned_run,abandoned_payload ",
                "FROM nofy_runtime_threads_v1 WHERE key_hash=$1",
            ),
            concat!(
                "SELECT original_key,abandoned_run,abandoned_payload ",
                "FROM nofy_runtime_threads_v1 WHERE key_hash=?",
            ),
        );
        let row = sqlx::query(stmt)
            .bind(digest_key(&job.submission.thread_key()))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
            .ok_or_else(|| invalid("abandonment thread missing"))?;
        if row.try_get::<String, _>("original_key").map_err(db_error)?
            != job.submission.thread_key()
        {
            return Err(invalid("abandonment thread identity changed"));
        }
        let id: Option<String> = row.try_get("abandoned_run").map_err(db_error)?;
        let payload: Option<String> = row.try_get("abandoned_payload").map_err(db_error)?;
        match (id, payload) {
            (None, None) => Ok(None),
            (Some(id), Some(payload)) => {
                let receipt: Abandonment = decode(&payload)?;
                if receipt.schema_version != 1 || receipt.run_id != id {
                    return Err(invalid("abandonment receipt identity changed"));
                }
                if id != run {
                    return Ok(None);
                }
                if receipt.thread_id != job.submission.thread_id
                    || receipt.submission_digest != job.digest
                    || receipt.composition_digest != job.submission.composition_digest
                {
                    return Err(invalid("abandonment original job proof changed"));
                }
                Ok(Some(receipt))
            }
            _ => Err(invalid("abandonment metadata incomplete")),
        }
    }
    pub async fn abandonment(&self, run: &str) -> Result<Option<Abandonment>, Error> {
        let mut tx = self.begin().await?;
        let receipt = self.read_abandonment(&mut tx, run).await?;
        tx.commit().await?;
        Ok(receipt)
    }
    async fn apply_abandonment_in_tx(
        &self,
        tx: &mut NativeTransaction<'_>,
        proof: &Lease,
        action: &ManagedAction,
        now: u64,
    ) -> Result<SavedActionResult, Error> {
        let RunCommand::Abandon { reason, .. } = &action.command else {
            return Err(invalid(
                "run was abandoned; this management command cannot continue it",
            ));
        };
        let run = &action.run_id;
        if let Some(receipt) = self.read_abandonment(tx, run).await? {
            if receipt.reason != *reason {
                return Err(invalid("abandonment receipt cannot be changed"));
            }
            return Ok(SavedActionResult {
                outcome: None,
                error: None,
                abandonment: Some(receipt),
            });
        }
        let job = self
            .read_job(tx, run, true)
            .await?
            .ok_or_else(|| invalid("management job disappeared"))?;
        if job.submission.thread_key() != proof.key() {
            return Err(invalid("abandonment lease identity changed"));
        }
        let mut root = self
            .read_run(tx, run, true)
            .await?
            .ok_or_else(|| invalid("abandonment root missing"))?
            .record;
        if job.status == JobStatus::Closed {
            return Ok(SavedActionResult {
                outcome: Some(cached_job_outcome(root, &job.submission, &job.digest)?),
                error: None,
                abandonment: None,
            });
        }
        let thread = self
            .lock_thread(tx, proof.key(), false)
            .await?
            .ok_or_else(|| invalid("abandonment thread missing"))?;
        if thread.abandoned.is_some() || thread.active != *run {
            return Err(invalid("abandonment root no longer owns frozen thread"));
        }
        validate_job_run(&root, &job.submission, &job.digest)?;
        let stmt = self.query(
            concat!(
                "SELECT original_key,revision,payload FROM ",
                "nofy_runtime_checkpoints_v1 WHERE key_hash=$1 FOR UPDATE",
            ),
            concat!(
                "SELECT original_key,revision,payload FROM ",
                "nofy_runtime_checkpoints_v1 WHERE key_hash=? FOR UPDATE",
            ),
        );
        let row = sqlx::query(stmt)
            .bind(digest_key(proof.key()))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        let checkpoint = if let Some(row) = row {
            let payload: String = row.try_get("payload").map_err(db_error)?;
            let cp = self
                .load_checkpoint(tx, proof.key(), true)
                .await?
                .ok_or_else(|| invalid("abandonment checkpoint disappeared"))?;
            let rev: i64 = row.try_get("revision").map_err(db_error)?;
            if row.try_get::<String, _>("original_key").map_err(db_error)? != proof.key()
                || cp.version != 1
                || i64::try_from(cp.revision).ok() != Some(rev)
                || cp.composition != root.composition
            {
                return Err(invalid("abandonment checkpoint metadata changed"));
            }
            Some((cp, payload))
        } else {
            None
        };
        let stmt = self.query(
            concat!(
                "SELECT run_id FROM nofy_runtime_jobs_v1 WHERE ",
                "thread_hash=$1 AND run_hash<>$2 AND status NOT ",
                "IN('closed','cancelled','abandoned') ORDER BY job_seq ",
                "LIMIT 1025",
            ),
            concat!(
                "SELECT run_id FROM nofy_runtime_jobs_v1 WHERE ",
                "thread_hash=? AND run_hash<>? AND status NOT ",
                "IN('closed','cancelled','abandoned') ORDER BY job_seq ",
                "LIMIT 1025",
            ),
        );
        let queued = sqlx::query_scalar::<_, String>(stmt)
            .bind(digest_key(proof.key()))
            .bind(digest_key(run))
            .fetch_all(&mut **tx)
            .await
            .map_err(db_error)?;
        if queued.len() > 1024 {
            return Err(invalid("abandonment queued job capacity changed"));
        }
        let rejected = self
            .reject_root_inputs_in_tx(
                tx,
                run,
                "thread sealed by administrative abandonment; original inputs and effects retained",
                now,
            )
            .await?;
        for id in &queued {
            let next = self
                .read_job(tx, id, true)
                .await?
                .ok_or_else(|| invalid("queued abandonment job disappeared"))?;
            if next.status != JobStatus::Queued || next.submission.thread_key() != proof.key() {
                return Err(invalid("another started job still owns this thread"));
            }
            self.update_job_status(tx, &next, JobStatus::Cancelled)
                .await?;
        }
        let stmt = self.query(
            concat!(
                "SELECT command_id FROM nofy_runtime_commands_v1 WHERE ",
                "scope_hash=$1 AND root_hash=$2 AND kind!='cancel' AND ",
                "command_hash<>$3 AND result IS NULL ORDER BY ",
                "command_seq LIMIT 32769",
            ),
            concat!(
                "SELECT command_id FROM nofy_runtime_commands_v1 WHERE ",
                "scope_hash=? AND root_hash=? AND kind!='cancel' AND ",
                "command_hash<>? AND result IS NULL ORDER BY command_seq ",
                "LIMIT 32769",
            ),
        );
        let commands = sqlx::query_scalar::<_, String>(stmt)
            .bind(digest_key(""))
            .bind(digest_key(run))
            .bind(digest_key(&action.command_id))
            .fetch_all(&mut **tx)
            .await
            .map_err(db_error)?;
        if commands.len() > 32768 {
            return Err(invalid("abandonment command capacity changed"));
        }
        let superseded = SavedActionResult {
            outcome: None,
            error: Some(
                concat!(
                    "superseded by administrative abandonment; ",
                    "inspect native evidence for effects already performed"
                )
                .into(),
            ),
            abandonment: None,
        };
        for id in &commands {
            let other = self
                .read_action(tx, id, true)
                .await?
                .ok_or_else(|| invalid("superseded command disappeared"))?;
            if other.action.run_id != *run || other.finished {
                return Err(invalid("superseded command identity changed"));
            }
            self.write_action_result_in_tx(tx, &other, &superseded)
                .await?;
        }
        let stmt = self.query(
            concat!(
                "SELECT COUNT(*) FROM nofy_runtime_children_v1 WHERE ",
                "root_hash=$1 AND mode='attached'",
            ),
            concat!(
                "SELECT COUNT(*) FROM nofy_runtime_children_v1 WHERE ",
                "root_hash=? AND mode='attached'",
            ),
        );
        let child_count: i64 = sqlx::query_scalar(stmt)
            .bind(digest_key(run))
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
        let receipt = Abandonment {
            schema_version: 1,
            command_id: action.command_id.clone(),
            run_id: run.clone(),
            thread_id: root.thread_id.clone(),
            reason: reason.clone(),
            submission_digest: job.digest.clone(),
            composition_digest: job.submission.composition_digest.clone(),
            checkpoint_revision: checkpoint.as_ref().map(|(cp, _)| cp.revision),
            checkpoint_digest: checkpoint.as_ref().map(|(_, payload)| digest_key(payload)),
            checkpoint_run_id: checkpoint
                .as_ref()
                .and_then(|(cp, _)| cp.state.execution_run_id.clone()),
            root_pending_work: checkpoint
                .as_ref()
                .is_some_and(|(cp, _)| cp.state.has_pending_work()),
            child_count: u64::try_from(child_count)
                .map_err(|_| invalid("negative abandonment child count"))?,
            cancelled_jobs: queued.len() as u64,
            rejected_inputs: rejected,
            superseded_commands: commands.len() as u64,
            abandoned_at_ms: now,
        };
        let stmt = self.query(
            concat!(
                "UPDATE nofy_runtime_threads_v1 SET ",
                "abandoned_run=$1,abandoned_payload=$2 WHERE key_hash=$3 ",
                "AND abandoned_run IS NULL",
            ),
            concat!(
                "UPDATE nofy_runtime_threads_v1 SET ",
                "abandoned_run=?,abandoned_payload=? WHERE key_hash=? ",
                "AND abandoned_run IS NULL",
            ),
        );
        if sqlx::query(stmt)
            .bind(run)
            .bind(encode(&receipt)?)
            .bind(digest_key(proof.key()))
            .execute(&mut **tx)
            .await
            .map_err(db_error)?
            .rows_affected()
            != 1
        {
            return Err(invalid("abandonment thread seal changed"));
        }
        root.status = "abandoned".into();
        let stmt = self.query(
            "UPDATE nofy_runtime_runs_v1 SET payload=$1 WHERE run_hash=$2",
            "UPDATE nofy_runtime_runs_v1 SET payload=? WHERE run_hash=?",
        );
        sqlx::query(stmt)
            .bind(encode(&root)?)
            .bind(digest_key(run))
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        tx.work_change(run, run, "run", Some("abandoned"))?;
        self.update_job_status(tx, &job, JobStatus::Abandoned)
            .await?;
        Ok(SavedActionResult {
            outcome: None,
            error: None,
            abandonment: Some(receipt),
        })
    }
    pub async fn apply_administrative_action(
        &self,
        proof: &Lease,
        id: &str,
    ) -> Result<ManagedActionRecord, Error> {
        let mut tx = self.begin().await?;
        self.check_lease(&mut tx, proof).await?;
        self.lock_thread(&mut tx, proof.key(), false)
            .await?
            .ok_or_else(|| invalid("administrative thread missing"))?;
        let current = self
            .read_action(&mut tx, id, true)
            .await?
            .ok_or_else(|| invalid("management command disappeared"))?;
        let job = self
            .read_job(&mut tx, &current.action.run_id, true)
            .await?
            .ok_or_else(|| invalid("administrative job missing"))?;
        if job.submission.thread_key() != proof.key() {
            return Err(invalid("administrative command belongs to another thread"));
        }
        if current.finished {
            tx.commit().await?;
            return Ok(current);
        }
        let stmt = self.query(
            concat!(
                "SELECT COUNT(*) FROM nofy_runtime_commands_v1 WHERE ",
                "scope_hash=$1 AND root_hash=$2 AND kind='abandon' AND ",
                "command_seq<$3 AND result IS NULL",
            ),
            concat!(
                "SELECT COUNT(*) FROM nofy_runtime_commands_v1 WHERE ",
                "scope_hash=? AND root_hash=? AND kind='abandon' AND ",
                "command_seq<? AND result IS NULL",
            ),
        );
        let earlier: i64 = sqlx::query_scalar(stmt)
            .bind(digest_key(""))
            .bind(digest_key(&current.action.run_id))
            .bind(
                i64::try_from(current.sequence)
                    .map_err(|_| invalid("command sequence out of range"))?,
            )
            .fetch_one(&mut *tx)
            .await
            .map_err(db_error)?;
        if earlier != 0 {
            return Err(invalid("earlier administrative command is pending"));
        }
        let marker = tx.administrative_savepoint().await?;
        let now = u64::try_from(self.now(&mut tx).await?)
            .map_err(|_| invalid("negative database time"))?;
        let result = self
            .apply_abandonment_in_tx(&mut tx, proof, &current.action, now)
            .await;
        tx.administrative_finish(marker, result.is_ok()).await?;
        let result = result
            .unwrap_or_else(|error| SavedActionResult::from_execution(Err(error.to_string())));
        self.check_lease(&mut tx, proof).await?;
        let record = self
            .write_action_result_in_tx(&mut tx, &current, &result)
            .await?;
        tx.commit().await?;
        Ok(record)
    }
}

use crate::runtime_contract::{
    ActionClaim, ActionReceiptIdentity, ApprovalMode, EventBatch, RunLifecycle,
};
use crate::{
    RunOutcome,
    events::{EventScope, RunEvent},
    history::{ChildRunRecord, ExecutionRecord},
};

#[async_trait::async_trait]
impl RunLifecycle for NetworkRuntimeCore {
    async fn validate_open_thread(&self, proof: &Lease) -> Result<(), Error> {
        NetworkRuntimeCore::validate_open_thread(self, proof).await
    }
    async fn apply_administrative_action(
        &self,
        proof: &Lease,
        command_id: &str,
    ) -> Result<ManagedActionRecord, Error> {
        NetworkRuntimeCore::apply_administrative_action(self, proof, command_id).await
    }
    async fn begin_execution(
        &self,
        proof: &Lease,
        record: ExecutionRecord,
        resume: bool,
    ) -> Result<String, Error> {
        NetworkRuntimeCore::begin_execution(self, proof, record, resume).await
    }
    async fn begin_controlled_execution(
        &self,
        proof: &Lease,
        record: ExecutionRecord,
        control: crate::runtime_contract::PreparedControl,
        action: Option<crate::runtime_contract::ActionReceiptIdentity>,
    ) -> Result<String, Error> {
        self.begin_controlled_execution_native(proof, record, control, action)
            .await
    }
    async fn finish_execution(&self, proof: &Lease, record: ExecutionRecord) -> Result<(), Error> {
        NetworkRuntimeCore::finish_execution(self, proof, record).await
    }
    async fn finish_execution_with_action(
        &self,
        proof: &Lease,
        record: ExecutionRecord,
        action: ActionReceiptIdentity,
        outcome: Result<RunOutcome, String>,
    ) -> Result<ManagedActionRecord, Error> {
        NetworkRuntimeCore::finish_execution_with_action(self, proof, record, action, outcome).await
    }
    async fn claim_managed_action(
        &self,
        proof: &Lease,
        command_id: &str,
    ) -> Result<ActionClaim, Error> {
        NetworkRuntimeCore::claim_managed_action(self, proof, command_id).await
    }
    async fn settle_managed_action(
        &self,
        proof: &Lease,
        action: ActionReceiptIdentity,
        outcome: Result<RunOutcome, String>,
    ) -> Result<ManagedActionRecord, Error> {
        NetworkRuntimeCore::settle_managed_action(self, proof, action, outcome).await
    }
    async fn execution_approval_mode(
        &self,
        proof: &Lease,
        root: &str,
    ) -> Result<Option<ApprovalMode>, Error> {
        NetworkRuntimeCore::execution_approval_mode(self, proof, root).await
    }
    async fn begin_attached_child(
        &self,
        proof: &Lease,
        record: ChildRunRecord,
    ) -> Result<(), Error> {
        NetworkRuntimeCore::begin_attached_child(self, proof, record).await
    }
    async fn end_attached_child(
        &self,
        proof: &Lease,
        root: &str,
        child: &str,
        status: String,
        error: Option<String>,
    ) -> Result<(), Error> {
        NetworkRuntimeCore::end_attached_child(self, proof, root, child, status, error).await
    }
    async fn record_control_node(
        &self,
        proof: &Lease,
        record: ChildRunRecord,
    ) -> Result<(), Error> {
        NetworkRuntimeCore::record_control_node(self, proof, record).await
    }
    async fn append_stable_event(
        &self,
        proof: &Lease,
        root: &str,
        scope: EventScope,
        event: RunEvent,
        key: String,
        timestamp_ms: u64,
    ) -> Result<(), Error> {
        NetworkRuntimeCore::append_stable_event(self, proof, root, scope, event, key, timestamp_ms)
            .await
    }
    async fn append_event_batch(
        &self,
        proof: &Lease,
        root: &str,
        events: EventBatch,
    ) -> Result<Vec<u64>, Error> {
        NetworkRuntimeCore::append_event_batch(self, proof, root, events).await
    }
}
