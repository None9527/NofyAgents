use super::*;
impl NetworkRuntimeCore {
    async fn latest_session_job(
        &self,
        tx: &mut NativeTransaction<'_>,
        b: &SessionBinding,
    ) -> Result<(ProgramJobRecord, String), Error> {
        let stmt = self.query(
            concat!(
                "SELECT run_id FROM nofy_runtime_jobs_v1 WHERE ",
                "thread_hash=$1 AND managed_payload IS NOT NULL AND ",
                "status NOT IN('cancelled','abandoned') ORDER BY job_seq ",
                "DESC LIMIT 1",
            ),
            concat!(
                "SELECT run_id FROM nofy_runtime_jobs_v1 WHERE ",
                "thread_hash=? AND managed_payload IS NOT NULL AND ",
                "status NOT IN('cancelled','abandoned') ORDER BY job_seq ",
                "DESC LIMIT 1",
            ),
        );
        let run = sqlx::query_scalar::<_, String>(stmt)
            .bind(digest_key(&b.thread_key))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
            .unwrap_or_else(|| b.session.root_run_id.clone());
        let job = self
            .read_job(tx, &run, false)
            .await?
            .ok_or_else(|| invalid("latest session job missing"))?;
        let managed = self
            .managed_request_in_tx(tx, &run, false)
            .await?
            .ok_or_else(|| invalid("latest session managed request missing"))?;
        if job.submission.thread_key() != b.thread_key {
            return Err(invalid("latest session job belongs to another thread"));
        }
        Ok((job, managed.release))
    }
    pub async fn session_latest_release(&self, id: &str) -> Result<Option<String>, Error> {
        let mut tx = self.begin().await?;
        let result = if let Some(b) = self.lock_session(&mut tx, id).await? {
            Some(self.latest_session_job(&mut tx, &b).await?.1)
        } else {
            None
        };
        tx.commit().await?;
        Ok(result)
    }
    pub async fn enroll_existing_session(
        &self,
        lease: &Lease,
        e: PreparedSessionEnrollment,
    ) -> Result<SessionView, Error> {
        let mut tx = self.begin().await?;
        self.check_lease(&mut tx, lease).await?;
        let thread = self
            .lock_thread(&mut tx, lease.key(), false)
            .await?
            .ok_or_else(|| invalid("session origin thread missing"))?;
        if let Some(b) = self.session_by_id(&mut tx, &e.request.id).await? {
            if b.session.root_run_id != e.request.root_run_id || b.thread_key != lease.key() {
                return Err(invalid("session ID reused with another root"));
            }
            tx.commit().await?;
            return Ok(b.view((!thread.active.is_empty()).then_some(thread.active)));
        }
        if thread.abandoned.is_some()
            || self
                .session_on_thread(&mut tx, lease.key())
                .await?
                .is_some()
        {
            return Err(invalid("session origin thread unavailable"));
        }
        let job = self
            .read_job(&mut tx, &e.request.root_run_id, true)
            .await?
            .ok_or_else(|| invalid("session origin missing"))?;
        let managed = self
            .managed_request_in_tx(&mut tx, &e.request.root_run_id, false)
            .await?
            .ok_or_else(|| invalid("session origin managed request missing"))?;
        if job.digest != e.job_digest
            || e.input.request.request_digest != content_digest(&e.request)?
            || e.input.request.session_id.as_deref() != Some(e.request.id.as_str())
            || e.input.phase != policy::Phase::Create
            || !e.input.request.labels.is_empty()
        {
            return Err(invalid("session origin preparation changed"));
        }
        let snapshot = policy::agent_snapshot(&job.submission.snapshot)
            .ok_or_else(|| invalid("session origin must be Agent"))?;
        if encode(&e.frozen)?
            != encode(&policy::Frozen::from_snapshot(snapshot, &managed.release)?)?
        {
            return Err(invalid("session origin frozen policy changed"));
        }
        let now = u64::try_from(self.now(&mut tx).await?)
            .map_err(|_| invalid("negative database time"))?;
        let b = self
            .enroll_session_binding(
                &mut tx,
                lease,
                &e.request.id,
                &job,
                &managed,
                e.frozen,
                e.input,
                e.proposal,
                None,
                now,
            )
            .await?;
        self.check_lease(&mut tx, lease).await?;
        tx.commit().await?;
        Ok(b.view((!thread.active.is_empty()).then_some(thread.active)))
    }
    pub async fn session_turn_basis(
        &self,
        id: &str,
        source_run: Option<&str>,
        expected: Option<u64>,
    ) -> Result<SessionTurnBasis, Error> {
        let mut tx = self.begin().await?;
        let b = self
            .lock_session(&mut tx, id)
            .await?
            .ok_or_else(|| invalid("session not found"))?;
        b.profile.ensure_open()?;
        if expected.is_some_and(|v| v != b.profile.revision) {
            return Err(invalid("session revision changed"));
        }
        if let Some(run) = source_run {
            let job = self
                .read_job(&mut tx, run, false)
                .await?
                .ok_or_else(|| invalid("session turn source missing"))?;
            self.verify_session_member(&mut tx, &b, &job).await?;
        }
        let messages = self
            .load_checkpoint(&mut tx, &b.thread_key, false)
            .await?
            .map(|cp| cp.state.messages)
            .unwrap_or_default();
        let origin = self
            .managed_request_in_tx(&mut tx, &b.session.root_run_id, false)
            .await?
            .ok_or_else(|| invalid("session origin request missing"))?;
        let (latest, release) = self.latest_session_job(&mut tx, &b).await?;
        let basis = SessionTurnBasis {
            session: b.session,
            thread_key: b.thread_key,
            messages,
            origin,
            latest_submission: latest.submission,
            latest_release: release,
        };
        tx.commit().await?;
        Ok(basis)
    }
    pub async fn commit_session_turn(
        &self,
        lease: &Lease,
        turn: PreparedSessionTurn,
    ) -> Result<SessionReceipt, Error> {
        let PreparedSessionTurn {
            session_id: id,
            request,
            expected_session_revision: expected,
            explicit_target,
            submission,
            managed_request: managed,
        } = turn;
        let SessionTurnInput::New { run_id, input } = &request.turn;
        bounded_name(&id)?;
        bounded_name(&request.command_id)?;
        bounded_name(run_id)?;
        crate::mailbox::validate_job_message(input)?;
        if submission.run_id != *run_id
            || managed.run_id != *run_id
            || submission.thread_key() != lease.key()
            || submission.input.as_ref() != Some(input)
            || managed.input.as_ref() != Some(input)
        {
            return Err(invalid("prepared session turn identity changed"));
        }
        let body = serde_json::to_value(&request).map_err(|_| invalid("encode session turn"))?;
        let hash = content_digest(&("session.turn", &id, &body))?;
        let mut tx = self.begin().await?;
        self.check_lease(&mut tx, lease).await?;
        let thread = self
            .lock_thread(&mut tx, lease.key(), false)
            .await?
            .ok_or_else(|| invalid("session thread missing"))?;
        if let Some(op) = self
            .matching_session_operation(&mut tx, &request.command_id, &hash, true)
            .await?
        {
            tx.commit().await?;
            return Ok(op.receipt);
        }
        let mut b = self
            .session_by_id(&mut tx, &id)
            .await?
            .ok_or_else(|| invalid("session not found"))?;
        b.profile.ensure_open()?;
        if thread.abandoned.is_some()
            || b.thread_key != lease.key()
            || b.session.thread_id != managed.thread_id
            || b.session.system != managed.system
            || b.session.program != managed.program
            || submission.snapshot.name() != b.session.agent_name
            || submission.thread_id != b.session.thread_id
            || !submission.snapshot.is_agent()
            || expected.is_some_and(|v| v != b.profile.revision)
        {
            return Err(invalid(
                "session turn authority, revision or managed identity changed",
            ));
        }
        if let Some(source) = &request.source_run_id {
            let source = self
                .read_job(&mut tx, source, false)
                .await?
                .ok_or_else(|| invalid("session source job missing"))?;
            self.verify_session_member(&mut tx, &b, &source).await?;
        }
        if let SessionPinMode::Pinned { release } = &b.session.pin_mode
            && release != &managed.release
        {
            return Err(Error::Composition(
                "session is pinned to another release".into(),
            ));
        }
        if !explicit_target {
            let (latest, release) = self.latest_session_job(&mut tx, &b).await?;
            if release != managed.release
                || content_digest(&latest.submission.snapshot)?
                    != content_digest(&submission.snapshot)?
                || latest.submission.composition_digest != submission.composition_digest
            {
                return Err(invalid(
                    "session latest turn release or Program changed; retry",
                ));
            }
        }
        let origin = self
            .managed_request_in_tx(&mut tx, &b.session.root_run_id, false)
            .await?
            .ok_or_else(|| invalid("session origin missing"))?;
        if encode(&origin.parameters)? != encode(&managed.parameters)?
            || origin.approval_mode != managed.approval_mode
        {
            return Err(invalid(
                "session origin parameters or approval mode changed",
            ));
        }
        if self.read_job(&mut tx, run_id, false).await?.is_some() {
            return Err(invalid("new session command reused an existing run ID"));
        }
        let stmt = self.query(
            "SELECT run_id FROM nofy_runtime_jobs_v1 WHERE thread_hash=$1 AND status NOT IN('closed','cancelled','abandoned') ORDER BY job_seq DESC LIMIT 1",
            "SELECT run_id FROM nofy_runtime_jobs_v1 WHERE thread_hash=? AND status NOT IN('closed','cancelled','abandoned') ORDER BY job_seq DESC LIMIT 1",
        );
        let prior_pending = sqlx::query_scalar::<_, String>(stmt)
            .bind(digest_key(&b.thread_key))
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?;
        let resource_root =
            if let Some(source) = request.source_run_id.as_ref().or(prior_pending.as_ref()) {
                let src = self
                    .read_job(&mut tx, source, false)
                    .await?
                    .ok_or_else(|| invalid("task continuation source missing"))?;
                self.session_turn_authorized(&mut tx, &b, &src).await?;
                submission
                    .snapshot
                    .verify_continuation_governance(&src.submission.snapshot)?;
                let root = self.admitted_resource_root(&b, &src);
                if root != *source
                    && let Some(origin) = self.read_job(&mut tx, &root, false).await?
                {
                    self.session_turn_authorized(&mut tx, &b, &origin).await?;
                    submission
                        .snapshot
                        .verify_continuation_governance(&origin.submission.snapshot)?;
                }
                root
            } else {
                run_id.clone()
            };
        let digest = managed_request_digest(&managed)?;
        let mut submission = submission;
        submission.require_unbound_resource_root()?;
        submission.bind_resource_root(resource_root, 0)?;
        let job = self
            .enqueue_job_in_tx(&mut tx, submission, Some((&managed, &digest)), true)
            .await?;
        b.profile.idle_since_ms = None;
        self.update_session(&mut tx, &b).await?;
        let receipt = SessionReceipt {
            session_id: id,
            command_id: request.command_id,
            operation: "session.turn".into(),
            request_digest: hash,
            phase: "applied".into(),
            session_revision: Some(b.profile.revision.to_string()),
            policy_revision: Some(b.profile.policy_revision.to_string()),
            session: Some(self.session_state_in_tx(&mut tx, &b).await?),
            run_id: Some(run_id.clone()),
            error: None,
        };
        self.commit_session_operation(
            &mut tx,
            SessionOperation {
                receipt: receipt.clone(),
                request: body,
                prepared: None,
                turn_submission_digest: Some(job.digest),
            },
        )
        .await?;
        self.check_lease(&mut tx, lease).await?;
        tx.commit().await?;
        Ok(receipt)
    }

    pub(in crate::network_storage) async fn adopt_session_composition(
        &self,
        tx: &mut NativeTransaction<'_>,
        key: &str,
        job: Option<&ProgramJobRecord>,
        record: &crate::history::ExecutionRecord,
        cp: &Checkpoint,
    ) -> Result<(), Error> {
        let b = self
            .session_on_thread(tx, key)
            .await?
            .ok_or_else(|| invalid("thread composition changed; start a new thread"))?;
        let job = job.ok_or_else(|| invalid("session turn submission missing"))?;
        if cp.state.has_pending_work()
            || cp.state.execution_run_id.as_deref() == Some(&record.run_id)
        {
            return Err(invalid(
                "session composition can only change at clean turn boundary",
            ));
        }
        self.session_turn_authorized(tx, &b, job).await?;
        let mut next = cp.clone();
        next.revision = cp
            .revision
            .checked_add(1)
            .ok_or_else(|| invalid("checkpoint revision exhausted"))?;
        next.state.native_epoch_handoff = crate::context_policy::NativeEpochHandoff::prepare(
            &cp.state,
            &record.run_id,
            &record.composition,
        )?;
        next.composition = record.composition.clone();
        self.save_checkpoint(tx, key, Some(cp.revision), next).await
    }
}
