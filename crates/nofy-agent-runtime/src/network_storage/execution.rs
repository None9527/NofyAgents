//! Native run, thread, and plain Program-job transactions. These are the
//! shared building blocks for managed admission/session/command transactions.
use super::*;
use crate::{
    RunOutcome,
    history::{ChildRunRecord, ExecutionHistoryReader, ExecutionRecord},
    runtime_contract::{
        ClaimedJob, ClosedJobIdentity, JobStatus, ProgramJobRecord, ProgramSubmission,
        SavedJobSubmission, cached_job_outcome, finished_job_status, validate_job_run,
    },
};

pub(super) struct ThreadRow {
    pub active: String,
    pub abandoned: Option<String>,
}
pub(super) struct RunRow {
    pub thread: String,
    pub record: ExecutionRecord,
}

fn open_thread(row: &ThreadRow) -> Result<(), Error> {
    if row.abandoned.is_some() {
        return Err(invalid("thread was abandoned and sealed"));
    }
    Ok(())
}

impl NetworkRuntimeCore {
    /// Serialize producer admission and leased root mutation on the identical
    /// thread row. A producer never grabs a run/child lock before the thread.
    pub(super) async fn lock_thread(
        &self,
        tx: &mut NativeTransaction<'_>,
        key: &str,
        create: bool,
    ) -> Result<Option<ThreadRow>, Error> {
        if key.is_empty() {
            return Err(invalid("runtime thread key missing"));
        }
        if create {
            let stmt = self.query(
                concat!(
                    "INSERT INTO nofy_runtime_threads_v1(key_hash,original_ke",
                    "y,active_run) VALUES($1,$2,'') ON CONFLICT(key_hash) DO ",
                    "NOTHING",
                ),
                concat!(
                    "INSERT INTO nofy_runtime_threads_v1(key_hash,original_ke",
                    "y,active_run) VALUES(?,?,'') ON DUPLICATE KEY UPDATE ",
                    "key_hash=key_hash",
                ),
            );
            sqlx::query(stmt)
                .bind(digest_key(key))
                .bind(key)
                .execute(&mut **tx)
                .await
                .map_err(db_error)?;
        }
        let stmt = self.query(
            concat!(
                "SELECT original_key,active_run,abandoned_run FROM ",
                "nofy_runtime_threads_v1 WHERE key_hash=$1 FOR UPDATE",
            ),
            concat!(
                "SELECT original_key,active_run,abandoned_run FROM ",
                "nofy_runtime_threads_v1 WHERE key_hash=? FOR UPDATE",
            ),
        );
        let row = sqlx::query(stmt)
            .bind(digest_key(key))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        row.map(|r| {
            let original: String = r.try_get("original_key").map_err(db_error)?;
            if original != key {
                return Err(invalid("thread key identity changed"));
            }
            Ok(ThreadRow {
                active: r.try_get("active_run").map_err(db_error)?,
                abandoned: r.try_get("abandoned_run").map_err(db_error)?,
            })
        })
        .transpose()
    }

    pub(super) async fn read_run(
        &self,
        tx: &mut NativeTransaction<'_>,
        root: &str,
        locked: bool,
    ) -> Result<Option<RunRow>, Error> {
        let stmt = match (self.dialect, locked) {
            (NetworkDialect::Postgres, true) => {
                concat!(
                    "SELECT run_id,thread_hash,thread_key,payload FROM ",
                    "nofy_runtime_runs_v1 WHERE run_hash=$1 FOR UPDATE",
                )
            }
            (NetworkDialect::MySql, true) => {
                concat!(
                    "SELECT run_id,thread_hash,thread_key,payload FROM ",
                    "nofy_runtime_runs_v1 WHERE run_hash=? FOR UPDATE",
                )
            }
            (NetworkDialect::Postgres, false) => {
                concat!(
                    "SELECT run_id,thread_hash,thread_key,payload FROM ",
                    "nofy_runtime_runs_v1 WHERE run_hash=$1",
                )
            }
            (NetworkDialect::MySql, false) => {
                concat!(
                    "SELECT run_id,thread_hash,thread_key,payload FROM ",
                    "nofy_runtime_runs_v1 WHERE run_hash=?",
                )
            }
        };
        let row = sqlx::query(stmt)
            .bind(digest_key(root))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        row.map(|r| {
            let id: String = r.try_get("run_id").map_err(db_error)?;
            let thread: String = r.try_get("thread_key").map_err(db_error)?;
            let thread_hash: String = r.try_get("thread_hash").map_err(db_error)?;
            let record: ExecutionRecord =
                decode(&r.try_get::<String, _>("payload").map_err(db_error)?)?;
            if id != root
                || record.run_id != root
                || digest_key(&thread) != thread_hash
                || crate::state::checkpoint_key(record.snapshot.name(), &record.thread_id) != thread
            {
                return Err(invalid("run/thread identity changed"));
            }
            Ok(RunRow { thread, record })
        })
        .transpose()
    }

    /// For unleased callers, locate immutable thread identity without a lock,
    /// then take the thread lock and reread the original run as a current row.
    pub(super) async fn lock_run_thread(
        &self,
        tx: &mut NativeTransaction<'_>,
        root: &str,
    ) -> Result<(ThreadRow, RunRow), Error> {
        let before = self
            .read_run(tx, root, false)
            .await?
            .ok_or_else(|| invalid("runtime root is missing"))?;
        let thread = self
            .lock_thread(tx, &before.thread, false)
            .await?
            .ok_or_else(|| invalid("runtime thread is missing"))?;
        let run = self
            .read_run(tx, root, true)
            .await?
            .ok_or_else(|| invalid("runtime root is missing"))?;
        if run.thread != before.thread {
            return Err(invalid("run thread identity changed"));
        }
        Ok((thread, run))
    }

    pub(super) async fn check_root(
        &self,
        tx: &mut NativeTransaction<'_>,
        lease: &Lease,
        root: &str,
    ) -> Result<RunRow, Error> {
        self.check_lease(tx, lease).await?;
        let thread = self
            .lock_thread(tx, lease.key(), false)
            .await?
            .ok_or_else(|| invalid("runtime thread missing"))?;
        open_thread(&thread)?;
        if thread.active != root {
            return Err(invalid("lease does not own its original root"));
        }
        let run = self
            .read_run(tx, root, true)
            .await?
            .ok_or_else(|| invalid("runtime root missing"))?;
        if run.thread != lease.key() {
            return Err(invalid("lease does not own its original root"));
        }
        Ok(run)
    }

    /// A run ID is globally pinned across the job and run tables. Their
    /// independent primary keys alone cannot arbitrate two threads racing
    /// enqueue vs direct execution of the same ID.
    async fn lock_run_identity(
        &self,
        tx: &mut NativeTransaction<'_>,
        root: &str,
        thread: &str,
    ) -> Result<(), Error> {
        let hash = digest_key(root);
        let stmt = self.query(
            concat!(
                "INSERT INTO nofy_runtime_run_ids_v1(run_hash,run_id,thre",
                "ad_key) VALUES($1,$2,$3) ON CONFLICT(run_hash) DO ",
                "NOTHING",
            ),
            concat!(
                "INSERT INTO nofy_runtime_run_ids_v1(run_hash,run_id,thre",
                "ad_key) VALUES(?,?,?) ON DUPLICATE KEY UPDATE ",
                "run_hash=run_hash",
            ),
        );
        sqlx::query(stmt)
            .bind(&hash)
            .bind(root)
            .bind(thread)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        let stmt = self.query(
            concat!(
                "SELECT run_id,thread_key FROM nofy_runtime_run_ids_v1 ",
                "WHERE run_hash=$1 FOR UPDATE",
            ),
            concat!(
                "SELECT run_id,thread_key FROM nofy_runtime_run_ids_v1 ",
                "WHERE run_hash=? FOR UPDATE",
            ),
        );
        let row = sqlx::query(stmt)
            .bind(hash)
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
        let id: String = row.try_get("run_id").map_err(db_error)?;
        let key: String = row.try_get("thread_key").map_err(db_error)?;
        if id != root || key != thread {
            return Err(invalid("run ID already belongs to another thread"));
        }
        Ok(())
    }

    pub(super) async fn checked_sequence(
        &self,
        tx: &mut NativeTransaction<'_>,
        rail: &'static str,
    ) -> Result<i64, Error> {
        let insert = self.query(
            concat!(
                "INSERT INTO nofy_runtime_sequences_v1(rail,seq_value) ",
                "VALUES($1,0) ON CONFLICT(rail) DO NOTHING",
            ),
            concat!(
                "INSERT INTO nofy_runtime_sequences_v1(rail,seq_value) ",
                "VALUES(?,0) ON DUPLICATE KEY UPDATE rail=rail",
            ),
        );
        sqlx::query(insert)
            .bind(rail)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        let select = self.query(
            "SELECT seq_value FROM nofy_runtime_sequences_v1 WHERE rail=$1 FOR UPDATE",
            "SELECT seq_value FROM nofy_runtime_sequences_v1 WHERE rail=? FOR UPDATE",
        );
        let value: i64 = sqlx::query_scalar(select)
            .bind(rail)
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
        if value < 0 {
            return Err(invalid("runtime sequence changed"));
        }
        let next = value
            .checked_add(1)
            .ok_or_else(|| invalid("runtime sequence exhausted"))?;
        let update = self.query(
            "UPDATE nofy_runtime_sequences_v1 SET seq_value=$1 WHERE rail=$2",
            "UPDATE nofy_runtime_sequences_v1 SET seq_value=? WHERE rail=?",
        );
        let changed = sqlx::query(update)
            .bind(next)
            .bind(rail)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?
            .rows_affected();
        if changed != 1 {
            return Err(invalid("runtime sequence changed"));
        }
        Ok(next)
    }

    pub(super) async fn read_job(
        &self,
        tx: &mut NativeTransaction<'_>,
        run: &str,
        locked: bool,
    ) -> Result<Option<ProgramJobRecord>, Error> {
        let stmt = match (self.dialect, locked) {
            (NetworkDialect::Postgres, true) => {
                concat!(
                    "SELECT run_id,thread_hash,thread_key,job_seq,digest,payl",
                    "oad,status FROM nofy_runtime_jobs_v1 WHERE run_hash=$1 ",
                    "FOR UPDATE",
                )
            }
            (NetworkDialect::MySql, true) => {
                concat!(
                    "SELECT run_id,thread_hash,thread_key,job_seq,digest,payl",
                    "oad,status FROM nofy_runtime_jobs_v1 WHERE run_hash=? ",
                    "FOR UPDATE",
                )
            }
            (NetworkDialect::Postgres, false) => {
                concat!(
                    "SELECT run_id,thread_hash,thread_key,job_seq,digest,payl",
                    "oad,status FROM nofy_runtime_jobs_v1 WHERE run_hash=$1",
                )
            }
            (NetworkDialect::MySql, false) => {
                concat!(
                    "SELECT run_id,thread_hash,thread_key,job_seq,digest,payl",
                    "oad,status FROM nofy_runtime_jobs_v1 WHERE run_hash=?",
                )
            }
        };
        let row = sqlx::query(stmt)
            .bind(digest_key(run))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        row.map(|row| decode_job(&row, run)).transpose()
    }

    pub(super) async fn job_on_thread(
        &self,
        tx: &mut NativeTransaction<'_>,
        thread: &str,
        head: bool,
    ) -> Result<Option<ProgramJobRecord>, Error> {
        let stmt = match (self.dialect, head) {
            (NetworkDialect::Postgres, true) => {
                concat!(
                    "SELECT run_id,thread_hash,thread_key,job_seq,digest,payl",
                    "oad,status FROM nofy_runtime_jobs_v1 WHERE ",
                    "thread_hash=$1 AND status NOT ",
                    "IN('closed','cancelled','abandoned') ORDER BY job_seq ",
                    "LIMIT 1 FOR UPDATE",
                )
            }
            (NetworkDialect::MySql, true) => {
                concat!(
                    "SELECT run_id,thread_hash,thread_key,job_seq,digest,payl",
                    "oad,status FROM nofy_runtime_jobs_v1 WHERE ",
                    "thread_hash=? AND status NOT ",
                    "IN('closed','cancelled','abandoned') ORDER BY job_seq ",
                    "LIMIT 1 FOR UPDATE",
                )
            }
            (NetworkDialect::Postgres, false) => {
                concat!(
                    "SELECT run_id,thread_hash,thread_key,job_seq,digest,payl",
                    "oad,status FROM nofy_runtime_jobs_v1 WHERE ",
                    "thread_hash=$1 AND status!='cancelled' ORDER BY job_seq ",
                    "LIMIT 1 FOR UPDATE",
                )
            }
            (NetworkDialect::MySql, false) => {
                concat!(
                    "SELECT run_id,thread_hash,thread_key,job_seq,digest,payl",
                    "oad,status FROM nofy_runtime_jobs_v1 WHERE ",
                    "thread_hash=? AND status!='cancelled' ORDER BY job_seq ",
                    "LIMIT 1 FOR UPDATE",
                )
            }
        };
        let row = sqlx::query(stmt)
            .bind(digest_key(thread))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        row.map(|r| {
            let id: String = r.try_get("run_id").map_err(db_error)?;
            let job = decode_job(&r, &id)?;
            if job.submission.thread_key() != thread {
                return Err(invalid("job thread identity changed"));
            }
            Ok(job)
        })
        .transpose()
    }

    pub(super) async fn update_job_status(
        &self,
        tx: &mut NativeTransaction<'_>,
        job: &ProgramJobRecord,
        status: JobStatus,
    ) -> Result<(), Error> {
        if status.is_terminal() && !job.status.is_terminal() {
            crate::governance::network::settle_background_job(self, tx, &job.submission, status)
                .await?;
        }
        let stmt = self.query(
            "UPDATE nofy_runtime_jobs_v1 SET status=$1 WHERE run_hash=$2 AND digest=$3",
            "UPDATE nofy_runtime_jobs_v1 SET status=? WHERE run_hash=? AND digest=?",
        );
        let changed = sqlx::query(stmt)
            .bind(status.storage_name())
            .bind(digest_key(&job.submission.run_id))
            .bind(&job.digest)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?
            .rows_affected();
        if changed != 1 && job.status != status {
            return Err(invalid("job state changed"));
        }
        if job.status != status
            && (matches!(
                status,
                JobStatus::Cancelled | JobStatus::Abandoned | JobStatus::Running
            ) || self
                .read_run(tx, &job.submission.run_id, false)
                .await?
                .is_none())
        {
            tx.work_change(
                &job.submission.run_id,
                &job.submission.run_id,
                "job",
                Some(status.storage_name()),
            )?;
        }
        Ok(())
    }

    /// Plain Program admission is the same transaction as the authoritative
    /// FIFO slot. Managed/session wrappers will call this native command group.
    pub async fn enqueue_program_job(
        &self,
        submission: ProgramSubmission,
    ) -> Result<ProgramJobRecord, Error> {
        submission.require_unbound_resource_root()?;
        let mut tx = self.begin().await?;
        let result = self
            .enqueue_job_in_tx(&mut tx, submission, None, false)
            .await?;
        tx.commit().await?;
        Ok(result)
    }

    pub(super) async fn enqueue_job_in_tx(
        &self,
        tx: &mut NativeTransaction<'_>,
        submission: ProgramSubmission,
        managed: Option<(&crate::runtime_contract::ManagedRunRequest, &str)>,
        allow_session_adoption: bool,
    ) -> Result<ProgramJobRecord, Error> {
        submission.validate()?;
        let thread_key = submission.thread_key();
        let saved = SavedJobSubmission { submission };
        let hash = saved.digest()?;
        let thread = self
            .lock_thread(tx, &thread_key, true)
            .await?
            .ok_or_else(|| invalid("job thread missing"))?;
        self.lock_run_identity(tx, &saved.submission.run_id, &thread_key)
            .await?;
        if let Some(old) = self.read_job(tx, &saved.submission.run_id, true).await? {
            if old.digest != hash || old.submission.thread_key() != thread_key {
                return Err(invalid("job run ID reused with different submission"));
            }
            if let Some((request, hash)) = managed {
                let previous = self
                    .managed_request_in_tx(tx, &request.run_id, true)
                    .await?
                    .ok_or_else(|| invalid("run ID belongs to an unmanaged job"))?;
                if crate::runtime_contract::managed_request_digest(&previous)? != hash {
                    return Err(invalid("managed run ID reused with different request"));
                }
            }
            self.publish_job_media(tx, &saved.submission, false).await?;
            return Ok(old);
        }
        open_thread(&thread)?;
        if self
            .read_run(tx, &saved.submission.run_id, true)
            .await?
            .is_some()
        {
            return Err(invalid("job run ID already belongs to a run"));
        }
        if !allow_session_adoption
            && let Some(checkpoint) = self.load_checkpoint(tx, &thread_key, true).await?
            && digest_key(&checkpoint.composition) != saved.submission.composition_digest
        {
            return Err(Error::Composition(
                "runtime thread composition changed; start a new thread".into(),
            ));
        }
        if !allow_session_adoption
            && let Some(first) = self.job_on_thread(tx, &thread_key, false).await?
            && first.submission.composition_digest != saved.submission.composition_digest
        {
            return Err(Error::Composition(
                "thread already has a different submitted composition".into(),
            ));
        }
        let stmt = self.query(
            concat!(
                "SELECT COUNT(*) AS pending,CAST(COALESCE(SUM(OCTET_LENGT",
                "H(payload)),0) AS BIGINT) AS bytes FROM ",
                "nofy_runtime_jobs_v1 WHERE thread_hash=$1 AND status ",
                "NOT IN('closed','cancelled','abandoned')",
            ),
            concat!(
                "SELECT COUNT(*) AS pending,CAST(COALESCE(SUM(OCTET_LENGT",
                "H(payload)),0) AS SIGNED) AS bytes FROM ",
                "nofy_runtime_jobs_v1 WHERE thread_hash=? AND status NOT ",
                "IN('closed','cancelled','abandoned')",
            ),
        );
        let count = sqlx::query(stmt)
            .bind(digest_key(&thread_key))
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
        let pending: i64 = count.try_get("pending").map_err(db_error)?;
        let bytes: i64 = count.try_get("bytes").map_err(db_error)?;
        let payload = encode(&saved)?;
        if pending < 0
            || bytes < 0
            || pending >= 1024
            || (bytes as u64).saturating_add(payload.len() as u64) > 32 * 1024 * 1024
        {
            return Err(invalid("thread job queue capacity exceeded"));
        }
        tx.stage_declaration("job", &saved.submission.run_id, &payload)?;
        let sequence = self.checked_sequence(tx, "job").await?;
        if managed.is_some() {
            self.ensure_managed_capacity(tx, 10_000).await?;
        }
        let managed_hash = managed.map(|(_, hash)| hash);
        let managed_payload = managed.map(|(request, _)| encode(request)).transpose()?;
        let stmt = self.query(
            concat!(
                "INSERT INTO nofy_runtime_jobs_v1(run_hash,run_id,thread_",
                "hash,thread_key,job_seq,digest,payload,status,managed_di",
                "gest,managed_payload) ",
                "VALUES($1,$2,$3,$4,$5,$6,$7,'queued',$8,$9)",
            ),
            concat!(
                "INSERT INTO nofy_runtime_jobs_v1(run_hash,run_id,thread_",
                "hash,thread_key,job_seq,digest,payload,status,managed_di",
                "gest,managed_payload) VALUES(?,?,?,?,?,?,?,'queued',?,?)",
            ),
        );
        sqlx::query(stmt)
            .bind(digest_key(&saved.submission.run_id))
            .bind(&saved.submission.run_id)
            .bind(digest_key(&thread_key))
            .bind(thread_key)
            .bind(sequence)
            .bind(&hash)
            .bind(payload)
            .bind(managed_hash)
            .bind(managed_payload)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        self.publish_job_media(tx, &saved.submission, true).await?;
        let job = ProgramJobRecord {
            sequence: sequence as u64,
            digest: hash,
            submission: saved.submission,
            status: JobStatus::Queued,
        };
        let now =
            u64::try_from(self.now(tx).await?).map_err(|_| invalid("negative database time"))?;
        self.enqueue_session_intent(tx, &job, now).await?;
        tx.note_job();
        if managed.is_some() {
            tx.work_change(
                &job.submission.run_id,
                &job.submission.run_id,
                "run",
                Some("queued"),
            )?;
        }
        Ok(job)
    }

    pub async fn execution_job(&self, run: &str) -> Result<Option<ProgramJobRecord>, Error> {
        let mut tx = self.begin().await?;
        let job = self.read_job(&mut tx, run, false).await?;
        tx.commit().await?;
        Ok(job)
    }

    pub async fn next_queued_job(&self, thread: &str) -> Result<Option<String>, Error> {
        let mut tx = self.begin().await?;
        let result = if self.lock_thread(&mut tx, thread, false).await?.is_none() {
            None
        } else {
            self.job_on_thread(&mut tx, thread, true)
                .await?
                .map(|j| j.submission.run_id)
        };
        tx.commit().await?;
        Ok(result)
    }

    pub async fn load_fenced_job(
        &self,
        lease: &Lease,
        root: &str,
    ) -> Result<Option<ProgramJobRecord>, Error> {
        let mut tx = self.begin().await?;
        self.check_lease(&mut tx, lease).await?;
        let job = self.read_job(&mut tx, root, false).await?;
        if job
            .as_ref()
            .is_some_and(|j| j.submission.thread_key() != lease.key())
        {
            return Err(invalid("job lease belongs to another thread"));
        }
        self.check_lease(&mut tx, lease).await?;
        tx.commit().await?;
        Ok(job)
    }

    pub async fn claim_queued_job(
        &self,
        lease: &Lease,
        run: &str,
        expected_digest: &str,
        require_runnable: bool,
    ) -> Result<Option<ClaimedJob>, Error> {
        let mut tx = self.begin().await?;
        self.check_lease(&mut tx, lease).await?;
        let thread = self
            .lock_thread(&mut tx, lease.key(), false)
            .await?
            .ok_or_else(|| invalid("job thread missing"))?;
        let job = self
            .read_job(&mut tx, run, true)
            .await?
            .ok_or_else(|| invalid("job disappeared"))?;
        if job.digest != expected_digest || job.submission.thread_key() != lease.key() {
            return Err(invalid("claimed job digest or lease thread changed"));
        }
        if job.status.is_terminal() {
            return Ok(None);
        }
        open_thread(&thread)?;
        if require_runnable
            && matches!(job.status, JobStatus::Waiting | JobStatus::Failed)
            && (job.status == JobStatus::Failed
                || !self.paused_root_runnable(&mut tx, &thread, run).await?)
        {
            return Ok(None);
        }
        if self
            .job_on_thread(&mut tx, lease.key(), true)
            .await?
            .as_ref()
            .map(|j| j.sequence)
            != Some(job.sequence)
        {
            return Ok(None);
        }
        let checkpoint = self.load_checkpoint(&mut tx, lease.key(), true).await?;
        if !thread.active.is_empty() && thread.active != run {
            let previous = self
                .read_run(&mut tx, &thread.active, true)
                .await?
                .ok_or_else(|| invalid("active run missing"))?;
            if previous.thread != lease.key() {
                return Err(invalid("active run thread changed"));
            }
            if matches!(previous.record.status.as_str(), "running" | "paused")
                || checkpoint
                    .as_ref()
                    .is_some_and(|cp| cp.state.has_pending_work())
            {
                return Ok(None);
            }
        }
        let saved = SavedJobSubmission {
            submission: job.submission.clone(),
        };
        let proof = saved.proof()?;
        let initialized = checkpoint
            .as_ref()
            .is_some_and(|cp| cp.state.input_progress.initial.as_ref() == Some(&proof));
        if initialized {
            if thread.active != run
                || checkpoint.as_ref().is_none_or(|cp| {
                    cp.state.execution_run_id.as_deref() != Some(run)
                        || digest_key(&cp.composition) != job.submission.composition_digest
                })
            {
                return Err(invalid("initialized job lost its original thread"));
            }
            self.update_job_status(&mut tx, &job, JobStatus::Running)
                .await?;
        }
        self.check_lease(&mut tx, lease).await?;
        tx.commit().await?;
        Ok(Some(ClaimedJob { saved, initialized }))
    }

    pub(super) async fn paused_root_runnable(
        &self,
        tx: &mut NativeTransaction<'_>,
        thread: &ThreadRow,
        root: &str,
    ) -> Result<bool, Error> {
        if thread.active != root {
            return Ok(false);
        }
        let record = self
            .read_run(tx, root, true)
            .await?
            .ok_or_else(|| invalid("paused root missing"))?
            .record;
        let Some(RunOutcome::Paused { reason, .. }) = record.outcome else {
            return Ok(false);
        };
        if record.status != "paused" {
            return Ok(false);
        }
        let mut reason = &reason;
        let mut approval = false;
        for _ in 0..64 {
            match reason.get("kind").and_then(serde_json::Value::as_str) {
                Some("approval") => {
                    approval = true;
                    break;
                }
                Some("child_paused" | "hook_workflow_paused") => {
                    let Some(next) = reason.get("reason") else {
                        break;
                    };
                    reason = next;
                }
                _ => break,
            }
        }
        if !approval {
            return Ok(false);
        }
        if self.approval_continue_ready(tx, root, reason).await? {
            return Ok(true);
        }
        let address = crate::mailbox::InputAddress {
            root_run_id: root.into(),
            run_id: root.into(),
            thread_id: record.thread_id,
            agent: record.snapshot.name().into(),
        };
        let key = address.key()?;
        let stmt = self.query(
            concat!(
                "SELECT command_seq FROM nofy_runtime_commands_v1 WHERE ",
                "address_hash=$1 AND kind='cancel' AND acknowledged=0 ",
                "LIMIT 1",
            ),
            concat!(
                "SELECT command_seq FROM nofy_runtime_commands_v1 WHERE ",
                "address_hash=? AND kind='cancel' AND acknowledged=0 ",
                "LIMIT 1",
            ),
        );
        Ok(sqlx::query_scalar::<_, i64>(stmt)
            .bind(digest_key(&key))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
            .is_some())
    }

    pub async fn cancel_queued_job(&self, run: &str) -> Result<(), Error> {
        let mut tx = self.begin().await?;
        self.cancel_queued_job_in_tx(&mut tx, run).await?;
        tx.commit().await
    }
    pub(super) async fn cancel_queued_job_in_tx(
        &self,
        tx: &mut NativeTransaction<'_>,
        run: &str,
    ) -> Result<(), Error> {
        let before = self
            .read_job(tx, run, false)
            .await?
            .ok_or_else(|| invalid("job does not exist"))?;
        let thread = before.submission.thread_key();
        self.lock_thread(tx, &thread, false)
            .await?
            .ok_or_else(|| invalid("job thread missing"))?;
        let job = self
            .read_job(tx, run, true)
            .await?
            .ok_or_else(|| invalid("job does not exist"))?;
        if job.digest != before.digest || job.submission.thread_key() != thread {
            return Err(invalid("job identity changed"));
        }
        if job.status == JobStatus::Cancelled {
            return Ok(());
        }
        if job.status != JobStatus::Queued || self.read_run(tx, run, true).await?.is_some() {
            return Err(invalid("job already has a worker; cancel its run instead"));
        }
        self.update_job_status(tx, &job, JobStatus::Cancelled)
            .await?;
        let now =
            u64::try_from(self.now(tx).await?).map_err(|_| invalid("negative database time"))?;
        self.finish_session_idle(tx, &thread, now).await?;
        Ok(())
    }

    /// Plain Program root admission. All validation, identity pinning and the
    /// active thread assignment occur inside the original lease transaction.
    pub async fn begin_execution(
        &self,
        lease: &Lease,
        record: ExecutionRecord,
        resume: bool,
    ) -> Result<String, Error> {
        crate::runtime_contract::validate_run_admission(&record, lease.key())?;
        let mut tx = self.begin().await?;
        let budget_root = self
            .begin_execution_in_tx(&mut tx, lease, record, resume, None)
            .await?;
        tx.commit().await?;
        Ok(budget_root)
    }

    pub(super) async fn begin_controlled_execution_native(
        &self,
        lease: &Lease,
        record: ExecutionRecord,
        control: crate::runtime_contract::PreparedControl,
        action: Option<crate::runtime_contract::ActionReceiptIdentity>,
    ) -> Result<String, Error> {
        crate::runtime_contract::validate_run_admission(&record, lease.key())?;
        let mut tx = self.begin().await?;
        let budget_root = self
            .begin_execution_in_tx(&mut tx, lease, record, true, Some((control, action)))
            .await?;
        tx.commit().await?;
        Ok(budget_root)
    }

    async fn begin_execution_in_tx(
        &self,
        tx: &mut NativeTransaction<'_>,
        lease: &Lease,
        record: ExecutionRecord,
        resume: bool,
        controlled: Option<(
            crate::runtime_contract::PreparedControl,
            Option<crate::runtime_contract::ActionReceiptIdentity>,
        )>,
    ) -> Result<String, Error> {
        self.check_lease(tx, lease).await?;
        let thread = self
            .lock_thread(tx, lease.key(), true)
            .await?
            .ok_or_else(|| invalid("root thread missing"))?;
        open_thread(&thread)?;
        self.lock_run_identity(tx, &record.run_id, lease.key())
            .await?;
        let previous = self.read_run(tx, &record.run_id, true).await?;
        let job = self.read_job(tx, &record.run_id, true).await?;
        let cp = self.load_checkpoint(tx, lease.key(), true).await?;
        if let Some(job) = &job {
            validate_job_run(&record, &job.submission, &job.digest)?;
            if job.status.is_terminal() {
                return Err(invalid("submitted job start is not authorized"));
            }
            if self
                .job_on_thread(tx, lease.key(), true)
                .await?
                .as_ref()
                .map(|head| head.sequence)
                != Some(job.sequence)
            {
                return Err(invalid("submitted job is not the original FIFO head"));
            }
            if !resume
                && cp.as_ref().is_some_and(|cp| {
                    cp.state.input_progress.initial.as_ref()
                        == Some(&crate::mailbox::InitialInputProof {
                            run_id: record.run_id.clone(),
                            thread_id: record.thread_id.clone(),
                            digest: job.digest.clone(),
                        })
                })
            {
                return Err(invalid("job input already committed; use resume"));
            }
        } else if record.submission.is_some() {
            return Err(invalid("missing submitted job"));
        }
        if let Some(old) = &previous {
            crate::runtime_contract::validate_same_execution_identity(&old.record, &record)?;
            if old.thread != lease.key()
                || thread.active != record.run_id
                || !resume && job.is_none()
            {
                return Err(invalid("run/thread/composition changed during admission"));
            }
        } else if resume {
            return Err(invalid("no run to resume"));
        }
        let controlled_admission = controlled.is_some();
        if let Some((control, action)) = controlled {
            if !resume || previous.is_none() {
                return Err(invalid(
                    "controlled admission requires existing active root",
                ));
            }
            if let Some(identity) = action.as_ref() {
                let claim = self
                    .claim_action_in_tx(tx, lease, &identity.command_id)
                    .await?;
                control.validate_action(&record, identity, &claim.record)?;
            }
            let job_proof = job
                .as_ref()
                .map(|job| (&job.submission, job.digest.as_str(), job.status));
            crate::runtime_contract::validate_controlled_checkpoint(
                &record,
                cp.as_ref(),
                job_proof,
            )?;
            let journal = self.load_checkpoint(tx, &control.key, true).await?;
            control.validate(&record, journal.as_ref())?;
            if let Some(next) = control.next {
                self.save_checkpoint_full(
                    tx,
                    &control.key,
                    control.expected_revision,
                    next,
                    Some(lease.checkpoint_epoch()),
                )
                .await?;
            }
            if let Some(job) = &job
                && job.status != JobStatus::Running
            {
                self.update_job_status(tx, job, JobStatus::Running).await?;
            }
        }
        if !resume {
            if let Some(cp) = &cp {
                if cp.state.has_pending_work() {
                    return Err(invalid(
                        "thread has unfinished work; resume its existing run",
                    ));
                }
                if cp.composition != record.composition {
                    self.adopt_session_composition(tx, lease.key(), job.as_ref(), &record, cp)
                        .await?;
                }
            }
            if !thread.active.is_empty() && thread.active != record.run_id {
                let active = self
                    .read_run(tx, &thread.active, true)
                    .await?
                    .ok_or_else(|| invalid("active run missing"))?;
                if active.thread != lease.key()
                    || matches!(active.record.status.as_str(), "running" | "paused")
                {
                    return Err(invalid("a previous run still owns this thread"));
                }
            }
        } else if !controlled_admission
            && let Some(job) = &job
            && matches!(job.status, JobStatus::Waiting | JobStatus::Failed)
        {
            self.update_job_status(tx, job, JobStatus::Running).await?;
        }
        let now =
            u64::try_from(self.now(tx).await?).map_err(|_| invalid("negative database time"))?;
        let budget_root = self
            .bind_session_execution(
                tx,
                lease.key(),
                &record,
                job.as_ref(),
                previous.is_some(),
                now,
            )
            .await?;
        self.guard_reclaimed_outcome(tx, record.outcome.as_ref())
            .await?;
        let stmt = if previous.is_some() {
            self.query(
                "UPDATE nofy_runtime_runs_v1 SET payload=$1 WHERE run_hash=$2 AND thread_hash=$3",
                "UPDATE nofy_runtime_runs_v1 SET payload=? WHERE run_hash=? AND thread_hash=?",
            )
        } else {
            self.query(
                concat!(
                    "INSERT INTO nofy_runtime_runs_v1(payload,run_hash,thread",
                    "_hash,run_id,thread_key) VALUES($1,$2,$3,$4,$5)",
                ),
                concat!(
                    "INSERT INTO nofy_runtime_runs_v1(payload,run_hash,thread",
                    "_hash,run_id,thread_key) VALUES(?,?,?,?,?)",
                ),
            )
        };
        let payload = encode(&record)?;
        if previous.is_none() {
            tx.stage_declaration("execution", &record.run_id, &payload)?;
        }
        let mut query = sqlx::query(stmt)
            .bind(payload)
            .bind(digest_key(&record.run_id))
            .bind(digest_key(lease.key()));
        if previous.is_none() {
            query = query.bind(&record.run_id).bind(lease.key());
        }
        query.execute(&mut **tx).await.map_err(db_error)?;
        if previous
            .as_ref()
            .is_none_or(|old| old.record.status != record.status)
        {
            tx.work_change(&record.run_id, &record.run_id, "run", Some(&record.status))?;
        }
        let active = self.query(
            "UPDATE nofy_runtime_threads_v1 SET active_run=$1 WHERE key_hash=$2",
            "UPDATE nofy_runtime_threads_v1 SET active_run=? WHERE key_hash=?",
        );
        sqlx::query(active)
            .bind(&record.run_id)
            .bind(digest_key(lease.key()))
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        self.check_lease(tx, lease).await?;
        Ok(budget_root)
    }

    pub async fn acknowledge_initial_job_input(
        &self,
        lease: &Lease,
        saved: &SavedJobSubmission,
    ) -> Result<(), Error> {
        let mut tx = self.begin().await?;
        let root = self
            .check_root(&mut tx, lease, &saved.submission.run_id)
            .await?;
        let job = self
            .read_job(&mut tx, &saved.submission.run_id, true)
            .await?
            .ok_or_else(|| invalid("job disappeared"))?;
        let proof = saved.proof()?;
        validate_job_run(&root.record, &saved.submission, &proof.digest)?;
        if job.digest != proof.digest || saved.submission.thread_key() != lease.key() {
            return Err(invalid("job acknowledgment no longer owns the thread"));
        }
        let cp = self
            .load_checkpoint(&mut tx, lease.key(), true)
            .await?
            .ok_or_else(|| invalid("job input checkpoint missing"))?;
        if cp.state.input_progress.initial.as_ref() != Some(&proof)
            || cp.state.execution_run_id.as_ref() != Some(&proof.run_id)
            || digest_key(&cp.composition) != saved.submission.composition_digest
        {
            return Err(invalid("job input checkpoint proof is missing or changed"));
        }
        if !job.status.is_terminal() {
            self.update_job_status(&mut tx, &job, JobStatus::Running)
                .await?;
        }
        self.check_lease(&mut tx, lease).await?;
        tx.commit().await
    }

    pub async fn finish_execution(
        &self,
        lease: &Lease,
        record: ExecutionRecord,
    ) -> Result<(), Error> {
        let mut tx = self.begin().await?;
        self.finish_execution_in_tx(&mut tx, lease, record).await?;
        tx.commit().await
    }
    pub(super) async fn finish_execution_in_tx(
        &self,
        tx: &mut NativeTransaction<'_>,
        lease: &Lease,
        record: ExecutionRecord,
    ) -> Result<(), Error> {
        let old = self.check_root(tx, lease, &record.run_id).await?.record;
        crate::runtime_contract::validate_same_execution_identity(&old, &record)?;
        if let Some(job) = self.read_job(tx, &record.run_id, true).await? {
            validate_job_run(&record, &job.submission, &job.digest)?;
            if crate::runtime_contract::terminal_job_replay(job.status, &old, &record)? {
                return Ok(());
            }
            let saved = SavedJobSubmission {
                submission: job.submission.clone(),
            };
            let cp = self.load_checkpoint(tx, lease.key(), true).await?;
            let state =
                finished_job_status(&record.status, job.status, cp.as_ref(), &saved.proof()?);
            self.update_job_status(tx, &job, state).await?;
        } else {
            if record.submission.is_some() {
                return Err(invalid("job receipt disappeared"));
            }
            if crate::runtime_contract::direct_run_replay(&old, &record)? {
                return Ok(());
            }
        }
        // Exact terminal replay is a read of frozen history, not a new receipt.
        crate::runtime_contract::validate_finished_run_status(&record)?;
        self.guard_reclaimed_outcome(tx, record.outcome.as_ref())
            .await?;
        let stmt = self.query(
            "UPDATE nofy_runtime_runs_v1 SET payload=$1 WHERE run_hash=$2 AND thread_hash=$3",
            "UPDATE nofy_runtime_runs_v1 SET payload=? WHERE run_hash=? AND thread_hash=?",
        );
        sqlx::query(stmt)
            .bind(encode(&record)?)
            .bind(digest_key(&record.run_id))
            .bind(digest_key(lease.key()))
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        let now =
            u64::try_from(self.now(tx).await?).map_err(|_| invalid("negative database time"))?;
        self.finish_session_idle(tx, lease.key(), now).await?;
        if old.status != record.status {
            tx.work_change(&record.run_id, &record.run_id, "run", Some(&record.status))?;
        }
        self.check_lease(tx, lease).await?;
        Ok(())
    }

    pub async fn closed_job_outcome(
        &self,
        lease: &Lease,
        identity: ClosedJobIdentity,
    ) -> Result<Option<RunOutcome>, Error> {
        let mut tx = self.begin().await?;
        self.check_lease(&mut tx, lease).await?;
        let Some(job) = self.read_job(&mut tx, &identity.run_id, false).await? else {
            return Ok(None);
        };
        if job.status != JobStatus::Closed {
            return Ok(None);
        }
        let root = self
            .check_root(&mut tx, lease, &identity.run_id)
            .await?
            .record;
        if root.thread_id != identity.thread_id
            || root.composition != identity.composition
            || encode(&root.snapshot)? != encode(&identity.snapshot)?
        {
            return Err(invalid(
                "closed job no longer owns this runtime thread/composition",
            ));
        }
        let result = cached_job_outcome(root, &job.submission, &job.digest)?;
        self.check_lease(&mut tx, lease).await?;
        tx.commit().await?;
        Ok(Some(result))
    }

    pub(super) async fn read_child(
        &self,
        tx: &mut NativeTransaction<'_>,
        root: &str,
        child: &str,
    ) -> Result<Option<ChildRunRecord>, Error> {
        let stmt = self.query(
            concat!(
                "SELECT root_id,child_id,kind,payload FROM ",
                "nofy_runtime_children_v1 WHERE root_hash=$1 AND ",
                "child_hash=$2 AND mode='attached' FOR UPDATE",
            ),
            concat!(
                "SELECT root_id,child_id,kind,payload FROM ",
                "nofy_runtime_children_v1 WHERE root_hash=? AND ",
                "child_hash=? AND mode='attached' FOR UPDATE",
            ),
        );
        let row = sqlx::query(stmt)
            .bind(digest_key(root))
            .bind(digest_key(child))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        row.map(|r| decode_child(&r, root, Some(child))).transpose()
    }

    pub(super) async fn write_child(
        &self,
        tx: &mut NativeTransaction<'_>,
        value: &ChildRunRecord,
        strict: bool,
    ) -> Result<(), Error> {
        if value.run_id == value.parent_run_id || value.run_id == value.root_run_id {
            return Err(invalid("child cannot be its own parent or root"));
        }
        if value.parent_run_id != value.root_run_id
            && self
                .read_child(tx, &value.root_run_id, &value.parent_run_id)
                .await?
                .is_none()
        {
            return Err(invalid("child parent is not recorded"));
        }
        let old = self
            .read_child(tx, &value.root_run_id, &value.run_id)
            .await?;
        if let Some(old) = &old
            && (old.parent_run_id != value.parent_run_id
                || old.thread_id != value.thread_id
                || old.agent_name != value.agent_name
                || old.composition != value.composition
                || (strict || old.kind.is_some()) && old.kind != value.kind
                || (strict || old.checkpoint_key.is_some())
                    && old.checkpoint_key != value.checkpoint_key
                || (strict || old.node_id.is_some()) && old.node_id != value.node_id
                || strict && old.workflow_ref != value.workflow_ref)
        {
            return Err(invalid("child or control node identity changed"));
        }
        let stmt = if old.is_some() {
            self.query(
                concat!(
                    "UPDATE nofy_runtime_children_v1 SET payload=$1,kind=$2 ",
                    "WHERE root_hash=$3 AND child_hash=$4 AND mode='attached'",
                ),
                concat!(
                    "UPDATE nofy_runtime_children_v1 SET payload=?,kind=? ",
                    "WHERE root_hash=? AND child_hash=? AND mode='attached'",
                ),
            )
        } else {
            self.query(
                concat!(
                    "INSERT INTO nofy_runtime_children_v1(payload,root_hash,c",
                    "hild_hash,root_id,child_id,mode,kind) ",
                    "VALUES($1,$2,$3,$4,$5,'attached',$6)",
                ),
                concat!(
                    "INSERT INTO nofy_runtime_children_v1(payload,root_hash,c",
                    "hild_hash,root_id,child_id,mode,kind) ",
                    "VALUES(?,?,?,?,?,'attached',?)",
                ),
            )
        };
        if old.is_none() {
            let key = format!(
                "{}:{}",
                digest_key(&value.root_run_id),
                digest_key(&value.run_id)
            );
            tx.stage_identity("child", &key, &value.composition, Some(&value.root_run_id))?;
        }
        let mut q = sqlx::query(stmt).bind(encode(value)?);
        if old.is_some() {
            q = q.bind(&value.kind);
        }
        q = q
            .bind(digest_key(&value.root_run_id))
            .bind(digest_key(&value.run_id));
        if old.is_none() {
            q = q
                .bind(&value.root_run_id)
                .bind(&value.run_id)
                .bind(&value.kind);
        }
        q.execute(&mut **tx).await.map_err(db_error)?;
        if old
            .as_ref()
            .is_none_or(|x| x.status != value.status || x.kind != value.kind)
        {
            tx.work_change(
                &value.root_run_id,
                &value.run_id,
                "child",
                Some(&value.status),
            )?;
        }
        Ok(())
    }

    pub async fn begin_attached_child(
        &self,
        lease: &Lease,
        record: ChildRunRecord,
    ) -> Result<(), Error> {
        let mut tx = self.begin().await?;
        self.check_root(&mut tx, lease, &record.root_run_id).await?;
        self.write_child(&mut tx, &record, false).await?;
        self.check_lease(&mut tx, lease).await?;
        tx.commit().await
    }
    pub async fn record_control_node(
        &self,
        lease: &Lease,
        record: ChildRunRecord,
    ) -> Result<(), Error> {
        let mut tx = self.begin().await?;
        self.check_root(&mut tx, lease, &record.root_run_id).await?;
        self.write_child(&mut tx, &record, true).await?;
        self.check_lease(&mut tx, lease).await?;
        tx.commit().await
    }
    pub async fn end_attached_child(
        &self,
        lease: &Lease,
        root: &str,
        child: &str,
        status: String,
        error: Option<String>,
    ) -> Result<(), Error> {
        let mut tx = self.begin().await?;
        self.check_root(&mut tx, lease, root).await?;
        let mut record = self
            .read_child(&mut tx, root, child)
            .await?
            .ok_or_else(|| invalid("attached child missing"))?;
        record.status = status;
        record.error = error;
        self.write_child(&mut tx, &record, false).await?;
        self.check_lease(&mut tx, lease).await?;
        tx.commit().await
    }
}

fn decode_job(row: &sqlx::any::AnyRow, run: &str) -> Result<ProgramJobRecord, Error> {
    let id: String = row.try_get("run_id").map_err(db_error)?;
    let thread: String = row.try_get("thread_key").map_err(db_error)?;
    let thread_hash: String = row.try_get("thread_hash").map_err(db_error)?;
    let sequence: i64 = row.try_get("job_seq").map_err(db_error)?;
    let hash: String = row.try_get("digest").map_err(db_error)?;
    let status = JobStatus::from_storage(&row.try_get::<String, _>("status").map_err(db_error)?)?;
    let saved: SavedJobSubmission =
        decode(&row.try_get::<String, _>("payload").map_err(db_error)?)?;
    saved.submission.validate()?;
    if id != run
        || saved.submission.run_id != run
        || saved.digest()? != hash
        || saved.submission.thread_key() != thread
        || digest_key(&thread) != thread_hash
        || sequence <= 0
    {
        return Err(invalid("job submission identity changed"));
    }
    Ok(ProgramJobRecord {
        sequence: sequence as u64,
        digest: hash,
        submission: saved.submission,
        status,
    })
}
fn decode_child(
    row: &sqlx::any::AnyRow,
    root: &str,
    child: Option<&str>,
) -> Result<ChildRunRecord, Error> {
    let root_id: String = row.try_get("root_id").map_err(db_error)?;
    let child_id: String = row.try_get("child_id").map_err(db_error)?;
    let record: ChildRunRecord = decode(&row.try_get::<String, _>("payload").map_err(db_error)?)?;
    if root_id != root
        || record.root_run_id != root
        || record.run_id != child_id
        || row.try_get::<Option<String>, _>("kind").map_err(db_error)? != record.kind
        || child.is_some_and(|id| id != child_id)
    {
        return Err(invalid("child identity changed"));
    }
    Ok(record)
}

#[async_trait::async_trait]
impl ExecutionHistoryReader for NetworkRuntimeCore {
    async fn execution_record(&self, root: &str) -> Result<Option<ExecutionRecord>, Error> {
        let mut tx = self.begin().await?;
        let result = self
            .read_run(&mut tx, root, false)
            .await?
            .map(|row| row.record);
        tx.commit().await?;
        Ok(result)
    }
    async fn children(&self, root: &str) -> Result<Vec<ChildRunRecord>, Error> {
        let mut tx = self.begin().await?;
        let stmt = self.query(
            concat!(
                "SELECT root_id,child_id,kind,payload FROM ",
                "nofy_runtime_children_v1 WHERE root_hash=$1 AND ",
                "mode='attached' ORDER BY child_hash",
            ),
            concat!(
                "SELECT root_id,child_id,kind,payload FROM ",
                "nofy_runtime_children_v1 WHERE root_hash=? AND ",
                "mode='attached' ORDER BY child_hash",
            ),
        );
        let rows = sqlx::query(stmt)
            .bind(digest_key(root))
            .fetch_all(&mut *tx)
            .await
            .map_err(db_error)?;
        let mut values = rows
            .iter()
            .map(|row| decode_child(row, root, None))
            .collect::<Result<Vec<_>, _>>()?;
        values.sort_by(|a, b| a.run_id.cmp(&b.run_id));
        tx.commit().await?;
        Ok(values)
    }
}
