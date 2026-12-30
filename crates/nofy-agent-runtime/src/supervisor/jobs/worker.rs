use super::*;

impl<A: RuntimeAuthority> RunSupervisor<A> {
    pub(super) async fn restore_job_plan(
        &self,
        registry: &crate::registry::ModuleRegistry,
        job: &ExecutionJobRecord,
    ) -> Result<ExecutionPlan, Error> {
        let managed = self
            .store
            .managed_run(&job.submission.run_id)
            .await?
            .is_some();
        let scoped = if managed {
            managed::restore_scope(&job.submission.snapshot, registry)?
        } else {
            registry.clone()
        };
        let submission = job.submission.clone();
        tokio::task::spawn_blocking(move || submission.restore(&scoped))
            .await
            .map_err(|error| Error::Checkpoint(format!("job restore task failed: {error}")))?
    }

    pub async fn run_next(
        &self,
        registry: &crate::registry::ModuleRegistry,
        agent: &str,
        thread_id: &str,
    ) -> Result<Option<RunOutcome>, Error> {
        let thread = crate::state::checkpoint_key(agent, thread_id);
        let next = self.store.next_queued_job(&thread).await?;
        match next {
            Some(run) => self.execute_submitted(registry, &run).await,
            None => Ok(None),
        }
    }

    /// Runs only the queue head. Suspended preceding work keeps this job queued;
    /// an already closed submission returns its recorded outcome.
    pub async fn execute_submitted(
        &self,
        registry: &crate::registry::ModuleRegistry,
        run_id: &str,
    ) -> Result<Option<RunOutcome>, Error> {
        self.execute_job(registry, run_id, false).await
    }

    /// Recheck queue eligibility under the run lease before consuming a wait.
    pub async fn execute_queue_head(
        &self,
        registry: &crate::registry::ModuleRegistry,
        run_id: &str,
    ) -> Result<Option<RunOutcome>, Error> {
        self.execute_job(registry, run_id, true).await
    }

    async fn execute_job(
        &self,
        registry: &crate::registry::ModuleRegistry,
        run_id: &str,
        require_runnable: bool,
    ) -> Result<Option<RunOutcome>, Error> {
        let job = self
            .store
            .execution_job(run_id)
            .await?
            .ok_or_else(|| Error::Checkpoint("job does not exist".into()))?;
        if matches!(job.status, JobStatus::Abandoned) {
            return Err(Error::Checkpoint(
                "run was abandoned; its thread is sealed".into(),
            ));
        }
        if matches!(job.status, JobStatus::Cancelled) {
            return Ok(None);
        }
        if matches!(job.status, JobStatus::Closed) {
            let record =
                self.store.execution_record(run_id).await?.ok_or_else(|| {
                    Error::Checkpoint("closed job is missing its run receipt".into())
                })?;
            return replay::cached_outcome(record, &job.submission, &job.digest).map(Some);
        }
        self.prepare_session_policy(run_id, Some(registry)).await?;
        let compiled = self.restore_job_plan(registry, &job).await?;
        if digest(compiled.agent.composition_identity().as_bytes())
            != job.submission.composition_digest
        {
            return Err(Error::Checkpoint(
                "job factory/resource composition changed".into(),
            ));
        }
        if let Some(existing) = self.store.load(&job.submission.thread_key()).await?
            && existing.state.execution_run_id.as_deref() != Some(run_id)
            && existing.composition != compiled.agent.composition_identity()
        {
            managed::sessions::check_agent_history_compatibility(
                &existing.state.messages,
                &compiled.agent,
            )
            .await?;
        }
        let lease = self
            .store
            .acquire_lease(
                job.submission.thread_key(),
                nofy_tool::protocol::ToolCallId::new_v7().to_string(),
                self.ttl,
            )
            .await?;
        let result = self
            .execute_submitted_leased(&compiled, job, &lease, require_runnable)
            .await;
        let released = self.store.release_lease(&lease).await;
        match result {
            Ok(result) => {
                released?;
                Ok(result)
            }
            Err(error) => Err(error),
        }
    }

    async fn execute_submitted_leased(
        &self,
        compiled: &ExecutionPlan,
        job: ExecutionJobRecord,
        lease: &Lease,
        require_runnable: bool,
    ) -> Result<Option<RunOutcome>, Error> {
        let claimed = self
            .store
            .claim_queued_job(lease, &job.submission.run_id, &job.digest, require_runnable)
            .await?;
        let Some(ClaimedJob { saved, initialized }) = claimed else {
            return Ok(None);
        };
        let mut context = RunContext::new(&saved.submission.thread_id, &saved.submission.run_id);
        let input = if initialized {
            RunInput::resume()
        } else {
            context.capabilities.insert(Admission(saved.proof()?));
            saved.submission.initial_input()
        };
        self.invoke_plan_leased(compiled, input, context, lease)
            .await
            .map(Some)
    }

    /// Cancels a submission that has not acquired a worker or created a run.
    pub async fn cancel_submitted(&self, run_id: &str) -> Result<(), Error> {
        self.store.cancel_queued_job(run_id).await
    }
}

#[cfg(feature = "sqlite")]
pub(in crate::supervisor) fn cancel_queued(
    tx: &rusqlite::Transaction<'_>,
    run: &str,
    _now: u64,
) -> Result<(), Error> {
    let (_, _, _, state) =
        load(tx, run)?.ok_or_else(|| Error::Checkpoint("job does not exist".into()))?;
    if state == "cancelled" {
        return Ok(());
    }
    let exists: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_runtime_runs WHERE id = ?1)",
            [run],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    if state != "queued" || exists {
        return Err(Error::Checkpoint(
            "job already has a worker; cancel its run instead".into(),
        ));
    }
    tx.execute(
        "UPDATE agent_runtime_jobs SET status = 'cancelled' WHERE run_id = ?1",
        [run],
    )
    .map_err(db_error)?;
    Ok(())
}

#[cfg(feature = "sqlite")]
impl SqliteStore {
    pub(super) async fn next_queued_job_native(
        &self,
        thread_key: &str,
    ) -> Result<Option<String>, Error> {
        let thread = thread_key.to_owned();
        self.read_transaction(move |tx| {
            tx.query_row(
                "SELECT run_id FROM agent_runtime_jobs
                     WHERE thread_key = ?1 AND status NOT IN ('closed', 'cancelled', 'abandoned')
                     ORDER BY sequence LIMIT 1",
                [thread],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(db_error)
        })
        .await
    }
    pub(super) async fn claim_queued_job_native(
        &self,
        proof: &Lease,
        run_id: &str,
        expected_digest: &str,
        require_runnable: bool,
    ) -> Result<Option<ClaimedJob>, Error> {
        let root = run_id.to_owned();
        let expected_digest = expected_digest.to_owned();
        let lease_check = proof.clone();
        let clock = self.clock.clone();
        self
            .transaction(move |tx| {
                check_lease(tx, &lease_check, clock.now_ms())?;
                let (sequence, digest, saved, state) =
                    load(tx, &root)?.ok_or_else(|| Error::Checkpoint("job disappeared".into()))?;
                if digest != expected_digest || saved.submission.thread_key() != lease_check.key {
                    return Err(Error::Checkpoint("claimed job digest or lease thread changed".into()));
                }
                if state == "cancelled" || state == "closed" || state == "abandoned" {
                    return Ok(None);
                }
                if require_runnable && matches!(state.as_str(), "waiting" | "failed") {
                    let sql = format!(
                        "SELECT EXISTS(SELECT 1 FROM agent_runtime_jobs j WHERE j.run_id = ?1 AND {})",
                        managed::RUNNABLE_JOB
                    );
                    if !tx
                        .query_row(&sql, [&root], |row| row.get::<_, bool>(0))
                        .map_err(db_error)?
                    {
                        return Ok(None);
                    }
                }
                let head: Option<u64> = tx
                    .query_row(
                        "SELECT sequence FROM agent_runtime_jobs
                         WHERE thread_key = ?1 AND status NOT IN ('closed', 'cancelled', 'abandoned')
                         ORDER BY sequence LIMIT 1",
                        [&lease_check.key],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(db_error)?;
                if head != Some(sequence) {
                    return Ok(None);
                }
                let active: Option<String> = tx
                    .query_row(
                        "SELECT active_run FROM agent_runtime_threads
                         WHERE key = ?1 AND active_run != ''",
                        [&lease_check.key],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(db_error)?;
                let checkpoint: Option<String> = tx
                    .query_row(
                        "SELECT payload FROM agent_runtime_checkpoints WHERE key = ?1",
                        [&lease_check.key],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(db_error)?;
                let checkpoint = checkpoint
                    .map(|payload| {
                        crate::durable::decode_checkpoint_payload(tx,&lease_check.key,&payload)
                    })
                    .transpose()?;
                if let Some(active_run) = active.as_ref().filter(|active| **active != root) {
                    let payload: String = tx
                        .query_row(
                            "SELECT payload FROM agent_runtime_runs WHERE id = ?1",
                            [active_run],
                            |row| row.get(0),
                        )
                        .map_err(db_error)?;
                    let previous: ExecutionRecord =
                        serde_json::from_str(&payload).map_err(db_error)?;
                    if matches!(previous.status.as_str(), "running" | "paused")
                        || checkpoint
                            .as_ref()
                            .is_some_and(|checkpoint| checkpoint.state.has_pending_work())
                    {
                        return Ok(None);
                    }
                }
                let proof = saved.proof()?;
                let initialized = checkpoint.as_ref().is_some_and(|checkpoint| {
                    checkpoint.state.input_progress.initial.as_ref() == Some(&proof)
                });
                if initialized {
                    tx.execute(
                        "UPDATE agent_runtime_jobs SET status = 'running' WHERE run_id = ?1",
                        [&root],
                    )
                    .map_err(db_error)?;
                }
                Ok(Some(ClaimedJob { saved, initialized }))
            })
            .await
    }
}
