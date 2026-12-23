use super::*;
impl NetworkRuntimeCore {
    async fn require_idle_session(
        &self,
        tx: &mut Transaction<'_, Any>,
        b: &SessionBinding,
    ) -> Result<(), Error> {
        let state = self.session_state_in_tx(tx, b).await?;
        if state.busy || state.has_queued_input {
            return Err(invalid("session busy: unfinished or queued work"));
        }
        if self
            .load_checkpoint(tx, &b.thread_key, true)
            .await?
            .is_some_and(|cp| cp.state.has_pending_work())
        {
            return Err(invalid("session busy: pending effects"));
        }
        Ok(())
    }
    async fn closed_session_source(
        &self,
        tx: &mut Transaction<'_, Any>,
        b: &SessionBinding,
        run: &str,
        expected: u64,
    ) -> Result<
        (
            ProgramJobRecord,
            Checkpoint,
            crate::history::ExecutionRecord,
        ),
        Error,
    > {
        let thread = self
            .lock_thread(tx, &b.thread_key, false)
            .await?
            .ok_or_else(|| invalid("session thread missing"))?;
        let job = self
            .read_job(tx, run, true)
            .await?
            .ok_or_else(|| invalid("session source missing"))?;
        if job.status != JobStatus::Closed
            || thread.active != run
            || job.submission.thread_key() != b.thread_key
        {
            return Err(invalid("session source must be closed and own thread"));
        }
        self.verify_session_member(tx, b, &job).await?;
        let cp = self
            .load_checkpoint(tx, &b.thread_key, true)
            .await?
            .ok_or_else(|| invalid("session source checkpoint missing"))?;
        let root = self
            .read_run(tx, run, true)
            .await?
            .ok_or_else(|| invalid("session source run missing"))?;
        let record = root.record;
        let proof = SavedJobSubmission {
            submission: job.submission.clone(),
        }
        .proof()?;
        if cp.version != 1
            || cp.state.has_pending_work()
            || cp.state.execution_run_id.as_deref() != Some(run)
            || cp.state.input_progress.initial.as_ref() != Some(&proof)
            || digest_key(&cp.composition) != job.submission.composition_digest
            || root.thread != b.thread_key
            || record.thread_id != b.session.thread_id
            || record.submission.as_ref() != Some(&job.digest)
            || content_digest(&record.snapshot)? != content_digest(&job.submission.snapshot)?
            || record.composition != cp.composition
            || record.error.is_some()
            || record
                .outcome
                .as_ref()
                .is_none_or(|o| run_outcome_status(o) != record.status)
            || expected != 0
        {
            return Err(invalid("session source checkpoint/version proof changed"));
        }
        Ok((job, cp, record))
    }
    async fn check_session_change(
        &self,
        tx: &mut Transaction<'_, Any>,
        b: &SessionBinding,
        change: &SessionChange,
        frozen: Option<&policy::Frozen>,
    ) -> Result<(), Error> {
        match change {
            SessionChange::Metadata {
                display_name,
                labels,
            } => {
                if display_name.is_none() && labels.is_none() {
                    return Err(Error::Composition("metadata change is empty".into()));
                }
                if display_name
                    .as_ref()
                    .and_then(|n| n.as_ref())
                    .is_some_and(|s| s.len() > 4096 || s.chars().any(char::is_control))
                {
                    return Err(Error::Composition("invalid session display name".into()));
                }
                if let Some(labels) = labels {
                    validate_session_labels(labels)?;
                }
            }
            SessionChange::SetPinMode { pin_mode } => pin_mode.validate()?,
            SessionChange::Reconfigure {
                source_run_id,
                expected_source_revision,
                policy: selected,
            } => {
                self.require_idle_session(tx, b).await?;
                self.closed_session_source(
                    tx,
                    b,
                    source_run_id,
                    exact_session_revision(expected_source_revision)?,
                )
                .await?;
                let f =
                    frozen.ok_or_else(|| policy::invalid("selected policy closure required"))?;
                if f.identity.release != selected.release || f.identity.module != selected.module {
                    return Err(policy::invalid("selected policy identity mismatch"));
                }
            }
            _ => self.require_idle_session(tx, b).await?,
        }
        Ok(())
    }
    pub async fn session_plan_basis(
        &self,
        request: &SessionPlan,
        target: Option<policy::Frozen>,
    ) -> Result<SessionPlanBasis, Error> {
        bounded_name(&request.session_id)?;
        let expected = exact_session_revision(&request.expected_session_revision)?;
        let mut tx = self.begin().await?;
        let b = self
            .lock_session(&mut tx, &request.session_id)
            .await?
            .ok_or_else(|| invalid("session not found"))?;
        let result = if b.profile.revision != expected {
            Err(invalid("session revision changed"))
        } else {
            self.check_session_change(&mut tx, &b, &request.change, target.as_ref())
                .await
        };
        let basis = SessionPlanBasis {
            state: self.session_state_in_tx(&mut tx, &b).await?,
            active_policy: b.profile.policy,
            idle_since_ms: b.profile.idle_since_ms,
            blocking_reasons: result.err().map(|e| e.to_string()).into_iter().collect(),
        };
        tx.commit().await.map_err(db_error)?;
        Ok(basis)
    }
    pub async fn apply_session_change(
        &self,
        request: SessionCommand,
        frozen: Option<policy::Frozen>,
    ) -> Result<SessionReceipt, Error> {
        bounded_name(&request.session_id)?;
        bounded_name(&request.command_id)?;
        let expected = exact_session_revision(&request.expected_session_revision)?;
        let operation = request.change.operation().to_owned();
        let body = serde_json::to_value(&request).map_err(|_| invalid("encode session command"))?;
        let hash = content_digest(&(&operation, &body))?;
        let mut tx = self.begin().await?;
        if let Some(old) = self
            .matching_session_operation(&mut tx, &request.command_id, &hash, false)
            .await?
        {
            tx.commit().await.map_err(db_error)?;
            return Ok(old.receipt);
        }
        let mut b = self
            .lock_session(&mut tx, &request.session_id)
            .await?
            .ok_or_else(|| invalid("session not found"))?;
        if let Some(old) = self
            .matching_session_operation(&mut tx, &request.command_id, &hash, true)
            .await?
        {
            tx.commit().await.map_err(db_error)?;
            return Ok(old.receipt);
        }
        if b.profile.revision != expected {
            return Err(invalid("session revision changed"));
        }
        self.check_session_change(&mut tx, &b, &request.change, frozen.as_ref())
            .await?;
        match request.change {
            SessionChange::Metadata {
                display_name,
                labels,
            } => {
                if let Some(n) = display_name {
                    b.profile.display_name = n;
                }
                if let Some(v) = labels {
                    b.profile.labels = v;
                }
            }
            SessionChange::Close => b.profile.lifecycle = "closed".into(),
            SessionChange::Reopen => b.profile.lifecycle = "open".into(),
            SessionChange::Archive => b.profile.archived = true,
            SessionChange::Unarchive => b.profile.archived = false,
            SessionChange::SetPinMode { pin_mode } => b.session.pin_mode = pin_mode,
            SessionChange::Reconfigure { .. } => {
                b.profile.policy = frozen;
                b.profile.last_policy_command = Some(request.command_id.clone());
                b.profile.policy_revision = b
                    .profile
                    .policy_revision
                    .checked_add(1)
                    .ok_or_else(|| invalid("session policy revision exhausted"))?;
            }
        }
        b.profile.revision = b
            .profile
            .revision
            .checked_add(1)
            .ok_or_else(|| invalid("session revision exhausted"))?;
        self.update_session(&mut tx, &b).await?;
        let receipt = SessionReceipt {
            session_id: request.session_id,
            command_id: request.command_id,
            operation,
            request_digest: hash,
            phase: "applied".into(),
            session_revision: Some(b.profile.revision.to_string()),
            policy_revision: Some(b.profile.policy_revision.to_string()),
            session: Some(self.session_state_in_tx(&mut tx, &b).await?),
            run_id: None,
            error: None,
        };
        self.commit_session_operation(
            &mut tx,
            SessionOperation {
                receipt: receipt.clone(),
                request: body,
                prepared: None,
                turn_submission_digest: None,
            },
        )
        .await?;
        tx.commit().await.map_err(db_error)?;
        Ok(receipt)
    }
    pub(super) async fn commit_session_operation(
        &self,
        tx: &mut Transaction<'_, Any>,
        op: SessionOperation,
    ) -> Result<(), Error> {
        let r = &op.receipt;
        self.insert_session_operation(tx, &op).await?;
        let stored = self
            .matching_session_operation(tx, &r.command_id, &r.request_digest, true)
            .await?
            .ok_or_else(|| invalid("committed session operation disappeared"))?;
        if content_digest(&stored)? != content_digest(&op)? {
            return Err(invalid("session command receipt changed"));
        }
        Ok(())
    }
}
