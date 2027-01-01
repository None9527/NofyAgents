use super::*;

impl NetworkRuntimeCore {
    pub(super) async fn read_admission_intent(
        &self,
        tx: &mut NativeTransaction<'_>,
        run: &str,
    ) -> Result<Option<SessionAdmissionIntent>, Error> {
        let stmt = self.query(
            concat!(
                "SELECT run_id,admission_digest,admission_payload FROM ",
                "nofy_runtime_jobs_v1 WHERE run_hash=$1",
            ),
            concat!(
                "SELECT run_id,admission_digest,admission_payload FROM ",
                "nofy_runtime_jobs_v1 WHERE run_hash=?",
            ),
        );
        let row = sqlx::query(stmt)
            .bind(digest_key(run))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        let Some(row) = row else { return Ok(None) };
        if row.try_get::<String, _>("run_id").map_err(db_error)? != run {
            return Err(invalid("session admission run identity changed"));
        }
        match (
            row.try_get::<Option<String>, _>("admission_digest")
                .map_err(db_error)?,
            row.try_get::<Option<String>, _>("admission_payload")
                .map_err(db_error)?,
        ) {
            (None, None) => Ok(None),
            (Some(hash), Some(payload)) => {
                let i: SessionAdmissionIntent = decode(&payload)?;
                if i.run_id != run || content_digest(&i)? != hash {
                    return Err(invalid("session admission identity changed"));
                }
                i.validate_evaluation()?;
                if let Some(p) = &i.proposal {
                    p.validate(&i.input)?;
                }
                Ok(Some(i))
            }
            _ => Err(invalid("session admission metadata incomplete")),
        }
    }
    pub(super) async fn save_admission_intent(
        &self,
        tx: &mut NativeTransaction<'_>,
        i: &SessionAdmissionIntent,
    ) -> Result<(), Error> {
        if tx.managed() {
            let old = self.read_admission_intent(tx, &i.run_id).await?;
            let previous = old
                .as_ref()
                .and_then(|v| v.policy.as_ref())
                .map(encode)
                .transpose()?;
            let new = i.policy.as_ref().map(encode).transpose()?;
            if old.is_none() || previous != new {
                tx.stage_declaration("session_admission", &i.run_id, &encode(i)?)?;
            }
        }
        let stmt = self.query(
            concat!(
                "UPDATE nofy_runtime_jobs_v1 SET ",
                "admission_digest=$1,admission_payload=$2 WHERE ",
                "run_hash=$3 AND digest=$4",
            ),
            concat!(
                "UPDATE nofy_runtime_jobs_v1 SET ",
                "admission_digest=?,admission_payload=? WHERE run_hash=? ",
                "AND digest=?",
            ),
        );
        sqlx::query(stmt)
            .bind(content_digest(i)?)
            .bind(encode(i)?)
            .bind(digest_key(&i.run_id))
            .bind(&i.job_digest)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        let stored = self
            .read_admission_intent(tx, &i.run_id)
            .await?
            .ok_or_else(|| invalid("session intent target missing"))?;
        if content_digest(&stored)? != content_digest(i)? {
            return Err(invalid("session admission save identity changed"));
        }
        Ok(())
    }
    pub(in crate::network_storage) async fn enqueue_session_intent(
        &self,
        tx: &mut NativeTransaction<'_>,
        job: &ProgramJobRecord,
        now: u64,
    ) -> Result<(), Error> {
        let key = job.submission.thread_key();
        let Some(mut b) = self.session_on_thread(tx, &key).await? else {
            return Ok(());
        };
        b.profile.ensure_open()?;
        if let Some(old) = self
            .read_admission_intent(tx, &job.submission.run_id)
            .await?
        {
            if old.job_digest != job.digest || old.session_id != b.session.id {
                return Err(invalid("session queued intent changed"));
            }
            return Ok(());
        }
        let stmt = self.query(
            concat!(
                "SELECT COUNT(*) FROM nofy_runtime_jobs_v1 WHERE ",
                "thread_hash=$1 AND job_seq<$2 AND status NOT ",
                "IN('closed','cancelled','abandoned')",
            ),
            concat!(
                "SELECT COUNT(*) FROM nofy_runtime_jobs_v1 WHERE ",
                "thread_hash=? AND job_seq<? AND status NOT ",
                "IN('closed','cancelled','abandoned')",
            ),
        );
        let prior: i64 = sqlx::query_scalar(stmt)
            .bind(digest_key(&key))
            .bind(db_integer(job.sequence)?)
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
        let mut summary = self.session_state_in_tx(tx, &b).await?.summary();
        summary.has_queued_input = prior > 0;
        summary.busy |= prior > 0;
        let input = session_policy_input(
            policy::Phase::AdmitTurn,
            Some(&b.profile),
            Some(summary),
            Some(b.session.id.clone()),
            job.digest.clone(),
            b.profile.labels.clone(),
            now,
        );
        let i = SessionAdmissionIntent {
            session_id: b.session.id.clone(),
            run_id: job.submission.run_id.clone(),
            job_digest: job.digest.clone(),
            policy_revision: b.profile.policy_revision,
            policy: b.profile.policy.clone(),
            input,
            proposal: None,
            evaluation_error: None,
        };
        self.save_admission_intent(tx, &i).await?;
        if b.profile.idle_since_ms.take().is_some() {
            self.update_session(tx, &b).await?;
        }
        Ok(())
    }
    pub(in crate::network_storage) async fn finish_session_idle(
        &self,
        tx: &mut NativeTransaction<'_>,
        key: &str,
        now: u64,
    ) -> Result<(), Error> {
        let Some(mut b) = self.session_on_thread(tx, key).await? else {
            return Ok(());
        };
        let s = self.session_state_in_tx(tx, &b).await?;
        if !s.busy && !s.has_queued_input && b.profile.idle_since_ms.is_none() {
            b.profile.idle_since_ms = Some(now);
            self.update_session(tx, &b).await?;
        }
        Ok(())
    }
    async fn lock_job_session(
        &self,
        tx: &mut NativeTransaction<'_>,
        run: &str,
    ) -> Result<Option<(ProgramJobRecord, SessionBinding)>, Error> {
        let Some(job) = self.read_job(tx, run, false).await? else {
            return Ok(None);
        };
        let key = job.submission.thread_key();
        self.lock_thread(tx, &key, false)
            .await?
            .ok_or_else(|| invalid("session job thread missing"))?;
        let current = self
            .read_job(tx, run, true)
            .await?
            .ok_or_else(|| invalid("session job disappeared"))?;
        if current.digest != job.digest {
            return Err(invalid("session job identity changed"));
        }
        Ok(self
            .session_on_thread(tx, &key)
            .await?
            .map(|b| (current, b)))
    }
    pub async fn prepare_session_admission(
        &self,
        run: &str,
    ) -> Result<Option<SessionAdmissionIntent>, Error> {
        let mut tx = self.begin().await?;
        let i = if let Some((job, b)) = self.lock_job_session(&mut tx, run).await? {
            let existing = self.read_admission_intent(&mut tx, run).await?;
            if existing
                .as_ref()
                .is_some_and(|i| i.session_id != b.session.id || i.job_digest != job.digest)
            {
                return Err(invalid("session admission version changed"));
            }
            existing
        } else {
            None
        };
        tx.commit().await?;
        Ok(i)
    }
    pub async fn persist_session_admission_proposal(
        &self,
        original: SessionAdmissionIntent,
        proposal: policy::Proposal,
    ) -> Result<(), Error> {
        let mut tx = self.begin().await?;
        self.lock_job_session(&mut tx, &original.run_id)
            .await?
            .ok_or_else(|| invalid("session admission job missing"))?;
        let mut old = self
            .read_admission_intent(&mut tx, &original.run_id)
            .await?
            .ok_or_else(|| invalid("session intent disappeared"))?;
        if old.preparation_digest()? != original.preparation_digest()? {
            return Err(invalid("session intent changed"));
        }
        if old.evaluation_error.is_some() {
            return Err(invalid("session admission evaluation already failed"));
        }
        if old.proposal.is_none() {
            proposal.validate(&old.input)?;
            old.proposal = Some(proposal);
            self.save_admission_intent(&mut tx, &old).await?;
        }
        tx.commit().await
    }
    pub async fn persist_session_admission_fault(
        &self,
        original: SessionAdmissionIntent,
        fault: SessionError,
    ) -> Result<(), Error> {
        let mut tx = self.begin().await?;
        let (job, binding) = self
            .lock_job_session(&mut tx, &original.run_id)
            .await?
            .ok_or_else(|| invalid("session admission job missing"))?;
        let mut old = self
            .read_admission_intent(&mut tx, &original.run_id)
            .await?
            .ok_or_else(|| invalid("session intent disappeared"))?;
        if old.preparation_digest()? != original.preparation_digest()?
            || old.job_digest != job.digest
            || old.proposal.is_some()
        {
            return Err(invalid("session intent changed"));
        }
        if old.evaluation_error.is_some() {
            tx.commit().await?;
            return Ok(());
        }
        if job.status != JobStatus::Queued
            || self.read_run(&mut tx, &old.run_id, false).await?.is_some()
        {
            return Err(invalid("policy evaluation fault cannot cancel started job"));
        }
        old.evaluation_error = Some(fault);
        old.validate_evaluation()?;
        self.save_admission_intent(&mut tx, &old).await?;
        self.update_job_status(&mut tx, &job, JobStatus::Cancelled)
            .await?;
        let now = u64::try_from(self.now(&mut tx).await?)
            .map_err(|_| invalid("negative database time"))?;
        self.finish_session_idle(&mut tx, &binding.thread_key, now)
            .await?;
        tx.commit().await
    }

    pub async fn finalize_session_admission(&self, run: &str) -> Result<Option<String>, Error> {
        let mut tx = self.begin().await?;
        let (job, b) = self
            .lock_job_session(&mut tx, run)
            .await?
            .ok_or_else(|| invalid("session job missing"))?;
        let i = self
            .read_admission_intent(&mut tx, run)
            .await?
            .ok_or_else(|| invalid("session admission missing"))?;
        if i.job_digest != job.digest || i.session_id != b.session.id {
            return Err(invalid("session admission changed"));
        }
        let p = i
            .proposal
            .ok_or_else(|| invalid("session decision missing"))?;
        let reason = if p.decision == policy::Decision::Allow {
            None
        } else {
            if job.status == JobStatus::Queued
                && self.read_run(&mut tx, run, false).await?.is_none()
            {
                self.update_job_status(&mut tx, &job, JobStatus::Cancelled)
                    .await?;
                let now = u64::try_from(self.now(&mut tx).await?)
                    .map_err(|_| invalid("negative database time"))?;
                self.finish_session_idle(&mut tx, &b.thread_key, now)
                    .await?;
            }
            Some(p.reason)
        };
        tx.commit().await?;
        Ok(reason)
    }
    pub(in crate::network_storage) async fn session_turn_authorized(
        &self,
        tx: &mut NativeTransaction<'_>,
        b: &SessionBinding,
        job: &ProgramJobRecord,
    ) -> Result<(), Error> {
        if !job.submission.snapshot.is_agent() || job.submission.thread_key() != b.thread_key {
            return Err(invalid("session turn not Agent on session thread"));
        }
        if job.submission.composition_digest == b.composition_digest
            && content_digest(&job.submission.snapshot)? == b.snapshot_digest
        {
            return Ok(());
        }
        let stmt = self.query(
            concat!(
                "SELECT command_id FROM nofy_runtime_session_ops_v1 ",
                "WHERE session_hash=$1 AND run_hash=$2 AND ",
                "operation='session.turn' AND phase='applied' LIMIT 1",
            ),
            concat!(
                "SELECT command_id FROM nofy_runtime_session_ops_v1 ",
                "WHERE session_hash=? AND run_hash=? AND ",
                "operation='session.turn' AND phase='applied' LIMIT 1",
            ),
        );
        let id = sqlx::query_scalar::<_, String>(stmt)
            .bind(digest_key(&b.session.id))
            .bind(digest_key(&job.submission.run_id))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        if let Some(id) = id
            && let Some(op) = self.read_session_operation(tx, &id, false).await?
            && op.receipt.session_id == b.session.id
            && op.receipt.run_id.as_deref() == Some(&job.submission.run_id)
            && op.turn_submission_digest.as_deref() == Some(&job.digest)
        {
            return Ok(());
        }
        Err(Error::Composition(
            "session configuration changed; submit a session turn to adopt the new release".into(),
        ))
    }
    pub(super) async fn record_session_member(
        &self,
        tx: &mut NativeTransaction<'_>,
        b: &SessionBinding,
        job: &ProgramJobRecord,
        now: u64,
    ) -> Result<(), Error> {
        self.session_turn_authorized(tx, b, job).await?;
        let stmt = self.query(
            concat!(
                "INSERT INTO nofy_runtime_session_turns_v1(run_hash,run_i",
                "d,session_hash,session_id,job_seq,submission_digest,admi",
                "tted_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7) ON ",
                "CONFLICT(run_hash) DO NOTHING",
            ),
            concat!(
                "INSERT INTO nofy_runtime_session_turns_v1(run_hash,run_i",
                "d,session_hash,session_id,job_seq,submission_digest,admi",
                "tted_at_ms) VALUES(?,?,?,?,?,?,?) ON DUPLICATE KEY ",
                "UPDATE run_hash=run_hash",
            ),
        );
        sqlx::query(stmt)
            .bind(digest_key(&job.submission.run_id))
            .bind(&job.submission.run_id)
            .bind(digest_key(&b.session.id))
            .bind(&b.session.id)
            .bind(db_integer(job.sequence)?)
            .bind(&job.digest)
            .bind(db_integer(now)?)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        self.verify_session_member(tx, b, job).await?;
        self.register_session_title(tx, b, job, true).await?;
        Ok(())
    }
    pub(in crate::network_storage) async fn verify_session_member(
        &self,
        tx: &mut NativeTransaction<'_>,
        b: &SessionBinding,
        job: &ProgramJobRecord,
    ) -> Result<(), Error> {
        let stmt = self.query(
            concat!(
                "SELECT run_id,session_hash,session_id,job_seq,submission",
                "_digest FROM nofy_runtime_session_turns_v1 WHERE ",
                "run_hash=$1",
            ),
            concat!(
                "SELECT run_id,session_hash,session_id,job_seq,submission",
                "_digest FROM nofy_runtime_session_turns_v1 WHERE ",
                "run_hash=?",
            ),
        );
        let r = sqlx::query(stmt)
            .bind(digest_key(&job.submission.run_id))
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
        if r.try_get::<String, _>("run_id").map_err(db_error)? != job.submission.run_id
            || r.try_get::<String, _>("session_hash").map_err(db_error)?
                != digest_key(&b.session.id)
            || r.try_get::<String, _>("session_id").map_err(db_error)? != b.session.id
            || r.try_get::<i64, _>("job_seq").map_err(db_error)? != db_integer(job.sequence)?
            || r.try_get::<String, _>("submission_digest")
                .map_err(db_error)?
                != job.digest
        {
            return Err(invalid("session membership changed"));
        }
        Ok(())
    }
    pub(in crate::network_storage) async fn resource_root_for_run(
        &self,
        tx: &mut NativeTransaction<'_>,
        run: &str,
    ) -> Result<String, Error> {
        let Some(job) = self.read_job(tx, run, false).await? else {
            return Ok(run.into());
        };
        if let Some(root) = job.submission.resource_root_run_id() {
            return Ok(root.into());
        }
        if let Some(b) = self
            .session_on_thread(tx, &job.submission.thread_key())
            .await?
        {
            return Ok(b.session.budget_root_run_id);
        }
        Ok(run.into())
    }
    pub(in crate::network_storage) fn admitted_resource_root(
        &self,
        b: &SessionBinding,
        job: &ProgramJobRecord,
    ) -> String {
        job.submission
            .resource_root_run_id()
            .unwrap_or(&b.session.budget_root_run_id)
            .to_owned()
    }
    pub(in crate::network_storage) async fn bind_session_execution(
        &self,
        tx: &mut NativeTransaction<'_>,
        key: &str,
        record: &crate::history::ExecutionRecord,
        job: Option<&ProgramJobRecord>,
        started: bool,
        now: u64,
    ) -> Result<String, Error> {
        let Some(mut b) = self.session_on_thread(tx, key).await? else {
            return self.resource_root_for_run(tx, &record.run_id).await;
        };
        let job = job.ok_or_else(|| invalid("session requires frozen submitted job"))?;
        self.session_turn_authorized(tx, &b, job).await?;
        if !started {
            b.profile.ensure_open()?;
        }
        let i = self
            .read_admission_intent(tx, &record.run_id)
            .await?
            .ok_or_else(|| invalid("missing frozen session admission"))?;
        if i.session_id != b.session.id
            || i.job_digest != job.digest
            || (!started && i.policy_revision != b.profile.policy_revision)
        {
            return Err(invalid("session admission version changed"));
        }
        let p = i
            .proposal
            .ok_or_else(|| invalid("session policy evaluation required"))?;
        if p.decision != policy::Decision::Allow {
            return Err(Error::Composition(format!("policy_rejected: {}", p.reason)));
        }
        self.record_session_member(tx, &b, job, now).await?;
        if let Some(managed) = self
            .managed_request_in_tx(tx, &record.run_id, false)
            .await?
            && managed.release != b.session.release
        {
            b.session.release = managed.release;
            self.update_session(tx, &b).await?;
        }
        Ok(self.admitted_resource_root(&b, job))
    }
    pub async fn session_budget_root(&self, lease: &Lease, run: &str) -> Result<String, Error> {
        let mut tx = self.begin().await?;
        let root = self.budget_root_in_tx(&mut tx, lease, run).await?;
        self.check_lease(&mut tx, lease).await?;
        tx.commit().await?;
        Ok(root)
    }
    pub(in crate::network_storage) async fn budget_root_in_tx(
        &self,
        tx: &mut NativeTransaction<'_>,
        lease: &Lease,
        run: &str,
    ) -> Result<String, Error> {
        self.check_root(tx, lease, run).await?;
        if let Some(b) = self.session_on_thread(tx, lease.key()).await? {
            let job = self
                .read_job(tx, run, false)
                .await?
                .ok_or_else(|| invalid("budget session job missing"))?;
            self.session_turn_authorized(tx, &b, &job).await?;
            self.verify_session_member(tx, &b, &job).await?;
            Ok(self.admitted_resource_root(&b, &job))
        } else {
            self.resource_root_for_run(tx, run).await
        }
    }
}
