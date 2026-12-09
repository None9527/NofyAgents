//! Unified idempotent `RunCommand` execution over `agent_runtime_commands`.
use super::*;

const MANAGED_ACTION_CAPACITY: u64 = 32_768;
const MANAGED_ACTION_PRUNE_BATCH: i64 = 512;

const PRUNE_SETTLED_MANAGED_ACTIONS_SQL: &str = "DELETE FROM agent_runtime_commands
WHERE sequence IN (
    SELECT a.sequence
    FROM agent_runtime_commands a
    WHERE a.scope = ''
      AND a.kind != 'cancel'
      AND a.result IS NOT NULL
    ORDER BY a.sequence ASC
    LIMIT ?1
)";

const READY_ACTION: &str = "a.scope = ''
    AND a.kind != 'cancel'
    AND a.result IS NULL
    AND NOT EXISTS(
        SELECT 1 FROM agent_runtime_commands p
        WHERE p.scope = '' AND p.kind != 'cancel'
          AND p.run_id = a.run_id
          AND p.result IS NULL
          AND p.command_id != a.command_id
          AND ((a.kind = 'abandon' AND p.kind = 'abandon' AND p.sequence < a.sequence)
               OR (a.kind != 'abandon' AND (p.sequence < a.sequence OR p.kind = 'abandon')))
    )";

pub(super) fn action_digest(action: &ManagedAction) -> Result<String, Error> {
    bounded_name(&action.command_id)?;
    bounded_name(&action.run_id)?;
    match &action.command {
        RunCommand::AmendBudget {
            profile_identity, ..
        } => {
            if let Some(id) = profile_identity {
                bounded_name(id)?;
            }
        }
        RunCommand::Approve { request, .. } => {
            bounded_name(&request.run_id)?;
            bounded_name(&request.thread_id)?;
            crate::tool_program::validate_call(&request.call)?;
        }
        RunCommand::Abandon {
            reason,
            acknowledge_unresolved,
        } => {
            if !acknowledge_unresolved || reason.trim().is_empty() || reason.len() > 4096 {
                return Err(Error::Composition(
                    "abandon requires a reason of 1..=4096 bytes and acknowledgement of unresolved effects".into(),
                ));
            }
        }
        RunCommand::ReconcileModel { receipt } => receipt.validate()?,
        RunCommand::ReconcileHook { receipt } => receipt.validate()?,
        RunCommand::ReconcileRootTool { receipt } => {
            crate::tool_program::validate_call(&receipt.call)?;
        }
        RunCommand::ReconcileChild { receipt } => {
            bounded_name(&receipt.child_run_id)?;
            crate::tool_program::validate_call(&receipt.call)?;
        }
        #[cfg(feature = "workflow")]
        RunCommand::Human {
            target_run_id,
            workflow_path,
            ..
        } => {
            bounded_name(target_run_id)?;
            if workflow_path.len() > 16 {
                return Err(Error::Composition(
                    "human workflow path exceeds 16 modules".into(),
                ));
            }
        }
        RunCommand::ResumeAfterCancel { through }
            if *through == 0 || *through > i64::MAX as u64 =>
        {
            return Err(Error::Composition("invalid cancel resume cursor".into()));
        }
        RunCommand::Control { control } => {
            let id = match control {
                crate::supervisor::RunControlCommand::RetryModel(c) => &c.command_id,
                crate::supervisor::RunControlCommand::ResumeChildCancel(c) => &c.command_id,
            };
            if id != &action.command_id {
                return Err(Error::Composition("control command IDs disagree".into()));
            }
        }
        RunCommand::Resume | RunCommand::ResumeAfterCancel { .. } => {}
    }
    if serde_json::to_vec(action).map_err(db_error)?.len() > 1024 * 1024 {
        return Err(Error::Composition("management action exceeds 1 MiB".into()));
    }
    content_digest(action)
}

pub(super) fn read(
    tx: &rusqlite::Transaction<'_>,
    id: &str,
) -> Result<Option<ManagedActionRecord>, Error> {
    let row: Option<(u64, String, String, Option<String>)> = tx
        .query_row(
            "SELECT sequence, digest, payload, result
             FROM agent_runtime_commands
             WHERE scope = '' AND command_id = ?1 AND kind != 'cancel'",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .map_err(db_error)?;
    row.map(|(sequence, hash, payload, result)| {
        let action: ManagedAction = serde_json::from_str(&payload).map_err(db_error)?;
        if action.command_id != id || action_digest(&action)? != hash {
            return Err(Error::Checkpoint(
                "management action identity changed".into(),
            ));
        }
        let finished = result.is_some();
        let result = result
            .map(|v| serde_json::from_str::<ActionResult>(&v).map_err(db_error))
            .transpose()?;
        Ok(ManagedActionRecord {
            sequence,
            action,
            finished,
            outcome: result.as_ref().and_then(|r| r.outcome.clone()),
            error: result.as_ref().and_then(|r| r.error.clone()),
            abandonment: result.and_then(|r| r.abandonment),
        })
    })
    .transpose()
}

impl SqliteStore {
    pub async fn managed_action_heads(
        &self,
        after: u64,
        limit: usize,
    ) -> Result<Vec<(u64, String, String)>, Error> {
        if !(1..=256).contains(&limit) {
            return Err(Error::Composition(
                "action page limit must be 1..=256".into(),
            ));
        }
        let after = i64::try_from(after).map_err(db_error)?;
        self.transaction(move |tx| {
            let sql = format!(
                "SELECT a.sequence, a.run_id, a.command_id
                 FROM agent_runtime_commands a
                 WHERE a.sequence > ?1 AND {READY_ACTION}
                 ORDER BY a.sequence LIMIT ?2"
            );
            let mut s = tx.prepare(&sql).map_err(db_error)?;
            s.query_map(params![after, limit], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .map_err(db_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_error)
        })
        .await
    }

    pub async fn enqueue_managed_action(
        &self,
        action: ManagedAction,
    ) -> Result<ManagedActionRecord, Error> {
        self.transaction(move |tx| enqueue(tx, &action)).await
    }

    pub async fn managed_action(&self, id: &str) -> Result<Option<ManagedActionRecord>, Error> {
        let id = id.to_owned();
        self.transaction(move |tx| read(tx, &id)).await
    }

    pub async fn pending_managed_actions(
        &self,
        limit: usize,
    ) -> Result<Vec<ManagedActionRecord>, Error> {
        if !(1..=256).contains(&limit) {
            return Err(Error::Composition(
                "action page limit must be 1..=256".into(),
            ));
        }
        self.transaction(move |tx| {
            let sql = format!(
                "SELECT a.command_id FROM agent_runtime_commands a
                 WHERE {READY_ACTION}
                 ORDER BY a.sequence LIMIT ?1"
            );
            let mut s = tx.prepare(&sql).map_err(db_error)?;
            let ids = s
                .query_map([limit], |r| r.get::<_, String>(0))
                .map_err(db_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_error)?;
            ids.into_iter()
                .map(|id| {
                    read(tx, &id)?
                        .ok_or_else(|| Error::Checkpoint("management command disappeared".into()))
                })
                .collect()
        })
        .await
    }
}

pub(in crate::supervisor) fn enqueue(
    tx: &rusqlite::Transaction<'_>,
    action: &ManagedAction,
) -> Result<ManagedActionRecord, Error> {
    let hash = action_digest(action)?;
    if let Some(old) = read(tx, &action.command_id)? {
        if action_digest(&old.action)? != hash {
            return Err(Error::Checkpoint("management command ID reused".into()));
        }
        return Ok(old);
    }
    let Some(job_state): Option<String> = tx
        .query_row(
            "SELECT status FROM agent_runtime_jobs WHERE run_id = ?1",
            [&action.run_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_error)?
    else {
        return Err(Error::Checkpoint("managed run not found".into()));
    };
    if job_state == "abandoned" && !matches!(action.command, RunCommand::Abandon { .. }) {
        return Err(Error::Checkpoint(
            "run was abandoned; its thread is sealed".into(),
        ));
    }
    let exists: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_runtime_runs WHERE id = ?1)",
            [&action.run_id],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    if !exists {
        return Err(Error::Checkpoint("managed run has not initialized".into()));
    }
    let count: u64 = tx
        .query_row(
            "SELECT COUNT(*) FROM agent_runtime_commands WHERE scope = '' AND kind != 'cancel'",
            [],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    if count >= MANAGED_ACTION_CAPACITY {
        let needed = i64::try_from(
            count
                .saturating_sub(MANAGED_ACTION_CAPACITY)
                .saturating_add(1),
        )
        .unwrap_or(i64::MAX);
        let limit = needed.max(MANAGED_ACTION_PRUNE_BATCH);
        let pruned = tx
            .execute(PRUNE_SETTLED_MANAGED_ACTIONS_SQL, [limit])
            .map_err(db_error)?;
        if count.saturating_sub(pruned as u64) >= MANAGED_ACTION_CAPACITY {
            return Err(Error::Checkpoint(
                "management command capacity exceeded".into(),
            ));
        }
    }
    tx.execute(
        "INSERT INTO agent_runtime_commands(scope, command_id, run_id, kind, digest, payload)
         VALUES('', ?1, ?2, ?3, ?4, ?5)",
        params![
            action.command_id,
            action.run_id,
            action.command.kind_str(),
            hash,
            serde_json::to_string(&action).map_err(db_error)?
        ],
    )
    .map_err(db_error)?;
    read(tx, &action.command_id)?
        .ok_or_else(|| Error::Checkpoint("management command disappeared".into()))
}

const EARLIER_PENDING_ACTION_SQL: &str = "SELECT EXISTS(
    SELECT 1 FROM agent_runtime_commands
    WHERE scope = '' AND kind != 'cancel'
      AND run_id = ?1
      AND (sequence < ?2 OR kind = 'abandon')
      AND result IS NULL
)";

const SETTLE_ACTION_SQL: &str = "UPDATE agent_runtime_commands
SET result = ?1
WHERE scope = '' AND command_id = ?2 AND digest = ?3 AND result IS NULL";

fn settle_in_tx(
    tx: &rusqlite::Transaction<'_>,
    id: &str,
    hash: &str,
    outcome: Result<RunOutcome, String>,
) -> Result<ManagedActionRecord, Error> {
    let result = ActionResult::from_execution(outcome);
    let changed = tx
        .execute(
            SETTLE_ACTION_SQL,
            params![serde_json::to_string(&result).map_err(db_error)?, id, hash],
        )
        .map_err(db_error)?;
    if changed != 1 {
        return Err(Error::Checkpoint(
            "management command receipt changed".into(),
        ));
    }
    read(tx, id)?.ok_or_else(|| Error::Checkpoint("management command disappeared".into()))
}

impl RunSupervisor {
    /// Claim the original root lease before dispatch and persist the command
    /// receipt under that same fence. A crash leaves an unacknowledged command
    /// for explicit replay through the original controller/checkpoint proofs.
    pub async fn execute_managed_action(
        &self,
        registry: &crate::registry::ModuleRegistry,
        id: &str,
    ) -> Result<ManagedActionRecord, Error> {
        let record = self
            .store
            .managed_action(id)
            .await?
            .ok_or_else(|| Error::Checkpoint("management command missing".into()))?;
        if record.finished {
            return Ok(record);
        }
        let job = self
            .store
            .execution_job(&record.action.run_id)
            .await?
            .ok_or_else(|| Error::Checkpoint("management job missing".into()))?;
        if matches!(record.action.command, RunCommand::Abandon { .. })
            || matches!(job.status, JobStatus::Abandoned)
        {
            return self.administrative_action(&job, &record).await;
        }
        let registry = restore_scope(&job.submission.snapshot, registry)?;
        let compiled = self.restore_job_plan(&registry, &job).await?;
        let prepared = PreparedAction {
            #[cfg(feature = "workflow")]
            human: human::prepare(
                compiled.effective_snapshot(),
                &record.action.command,
                &registry,
            )
            .await,
        };
        let lease = self
            .store
            .acquire(
                job.submission.thread_key(),
                nofy_tool::protocol::ToolCallId::new_v7().to_string(),
                self.ttl,
            )
            .await?;
        let cancel = tokio_util::sync::CancellationToken::new();
        let lease_lost = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let result = self
            .run_leased(
                &lease,
                cancel.clone(),
                lease_lost.clone(),
                self.managed_action_leased(
                    &compiled, &job, &record, &lease, prepared, cancel, lease_lost,
                ),
            )
            .await;
        let released = self.store.release(&lease).await;
        match result {
            Ok(record) => {
                released?;
                Ok(record)
            }
            Err(error) => Err(error),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn managed_action_leased(
        &self,
        compiled: &ExecutionPlan,
        job: &ExecutionJobRecord,
        record: &ManagedActionRecord,
        lease: &Lease,
        _prepared: PreparedAction,
        cancel: tokio_util::sync::CancellationToken,
        lease_lost: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<ManagedActionRecord, Error> {
        let id = record.action.command_id.clone();
        let check = lease.clone();
        let clock = self.store.clock.clone();
        let (current, job_closed) = self
            .store
            .transaction(move |tx| {
                check_lease(tx, &check, clock.now_ms())?;
                let current = read(tx, &id)?
                    .ok_or_else(|| Error::Checkpoint("management command disappeared".into()))?;
                if current.finished {
                    return Ok((current, false));
                }
                let earlier: bool = tx
                    .query_row(
                        EARLIER_PENDING_ACTION_SQL,
                        params![current.action.run_id, current.sequence],
                        |r| r.get(0),
                    )
                    .map_err(db_error)?;
                if earlier {
                    return Err(Error::Checkpoint(
                        "earlier management command is pending".into(),
                    ));
                }
                let job_state: String = tx
                    .query_row(
                        "SELECT status FROM agent_runtime_jobs WHERE run_id = ?1",
                        [&current.action.run_id],
                        |r| r.get(0),
                    )
                    .map_err(db_error)?;
                Ok((current, job_state == "closed"))
            })
            .await?;
        if current.finished {
            return Ok(current);
        }
        let hash = action_digest(&current.action)?;
        let settle_id = current.action.command_id.clone();
        let settle_hash = hash.clone();
        let mut context = RunContext::new(&job.submission.thread_id, &job.submission.run_id);
        context.cancel = cancel.child_token();
        let prepared_execution = async {
            if job_closed
                && (self.model_command_accepted(&current.action).await?
                    || self.hook_command_accepted(&current.action).await?)
            {
                let root = self
                    .store
                    .execution_record(&current.action.run_id)
                    .await?
                    .ok_or_else(|| Error::Checkpoint("closed management run missing".into()))?;
                let outcome =
                    super::super::replay::cached_outcome(root, &job.submission, &job.digest)?;
                return Ok(Err(outcome));
            }
            let check = lease.clone();
            let clock = self.store.clock.clone();
            self.store
                .transaction(move |tx| {
                    check_lease(tx, &check, clock.now_ms())?;
                    ensure_thread_open(tx, &check.key)
                })
                .await?;
            let input = match &current.action.command {
                RunCommand::Abandon { .. } => {
                    return Err(Error::Checkpoint(
                        "abandon must use the administrative path".into(),
                    ));
                }
                RunCommand::AmendBudget {
                    limits,
                    profile_identity,
                } => {
                    let profiles = compiled.agent.governance_profiles();
                    let targets: Vec<_> = match profile_identity {
                        Some(target_id) => profiles
                            .iter()
                            .filter(|p| p.identity() == target_id)
                            .cloned()
                            .collect(),
                        None => profiles.to_vec(),
                    };
                    if targets.is_empty() {
                        return Err(Error::Composition(
                            "amend_budget target governance profile not found on run".into(),
                        ));
                    }
                    let storage_id = self.store.logical_identity().to_owned();
                    for profile in &targets {
                        if profile.storage_identity().as_deref() != Some(storage_id.as_str()) {
                            return Err(Error::Composition(
                                "amend_budget requires governance ledger in the same runtime store"
                                    .into(),
                            ));
                        }
                    }
                    let run_id = current.action.run_id.clone();
                    let command_id = current.action.command_id.clone();
                    let requested_limits = limits.clone();
                    let check = lease.clone();
                    let clock = self.store.clock.clone();
                    self.store
                        .transaction(move |tx| {
                            let now = clock.now_ms();
                            check_lease(tx, &check, now)?;
                            ensure_thread_open(tx, &check.key)?;
                            let ledger_root = sessions::budget_root(tx, &run_id, &check.key)?;
                            for profile in &targets {
                                let scope = crate::governance::BudgetScope {
                                    root_run_id: ledger_root.clone(),
                                    identity: profile.ledger_identity().to_owned(),
                                };
                                crate::governance::amend_in_transaction(
                                    tx,
                                    &scope,
                                    profile.ceilings(),
                                    &requested_limits,
                                    &command_id,
                                    now,
                                )?;
                            }
                            Ok(())
                        })
                        .await?;
                    RunInput::resume()
                }
                RunCommand::Approve {
                    request,
                    allow,
                    scope,
                } => {
                    let belongs = request.run_id == current.action.run_id
                        || self
                            .store
                            .children(&current.action.run_id)
                            .await?
                            .iter()
                            .any(|child| child.run_id == request.run_id);
                    if !belongs {
                        return Err(Error::Checkpoint(
                            "approval target does not belong to this root run".into(),
                        ));
                    }
                    self.store.decide_scoped(request, *allow, *scope).await?;
                    RunInput::resume()
                }
                RunCommand::ReconcileModel { receipt } => {
                    self.accept_model_reconciliation_leased(
                        compiled,
                        &context,
                        receipt.as_ref().clone(),
                        &current.action.command_id,
                        lease,
                    )
                    .await?;
                    RunInput::resume()
                }
                RunCommand::ReconcileRootTool { receipt } => {
                    self.accept_root_tool_reconciliation_leased(
                        compiled,
                        &context,
                        receipt.clone(),
                        lease,
                    )
                    .await?;
                    RunInput::resume()
                }
                RunCommand::ReconcileHook { receipt } => {
                    self.accept_hook_reconciliation_leased(
                        compiled,
                        &context,
                        receipt.clone(),
                        &current.action.command_id,
                        lease,
                    )
                    .await?;
                    RunInput::resume()
                }
                RunCommand::ReconcileChild { receipt } => {
                    self.accept_child_reconciliation_leased(
                        compiled,
                        &context,
                        receipt.clone(),
                        lease,
                    )
                    .await?;
                    RunInput::resume()
                }
                RunCommand::Resume => RunInput::resume(),
                RunCommand::ResumeAfterCancel { through } => {
                    RunInput::resume_after_cancel(*through)
                }
                #[cfg(feature = "workflow")]
                RunCommand::Human { .. } => {
                    let workflow = _prepared.human.ok_or_else(|| {
                        Error::Checkpoint("human response binding missing".into())
                    })??;
                    human::respond(self, compiled, job, lease, &current.action, workflow).await?;
                    RunInput::resume()
                }
                RunCommand::Control {
                    control: crate::supervisor::RunControlCommand::RetryModel(c),
                } => RunInput::retry_model(c.clone()),
                RunCommand::Control {
                    control: crate::supervisor::RunControlCommand::ResumeChildCancel(c),
                } => {
                    context.capabilities.insert(
                        crate::supervisor::child_retry::PendingChildCancel(c.clone()),
                    );
                    RunInput::resume()
                }
            };
            Ok(Ok(input))
        }
        .await;
        let execution = match prepared_execution {
            Ok(Ok(input)) => {
                let settler: crate::supervisor::execution::ActionSettler =
                    Box::new(move |tx, outcome| {
                        settle_in_tx(tx, &settle_id, &settle_hash, outcome)
                    });
                self.execute_leased_for_action(
                    compiled,
                    input,
                    context,
                    lease,
                    settler,
                    lease_lost.clone(),
                )
                .await?
            }
            Ok(Err(cached_outcome)) => {
                crate::supervisor::execution::ManagedActionExecution::Unsettled(Box::new(Ok(
                    cached_outcome,
                )))
            }
            Err(error) => crate::supervisor::execution::ManagedActionExecution::Unsettled(
                Box::new(Err(error)),
            ),
        };
        let unsettled = match execution {
            crate::supervisor::execution::ManagedActionExecution::Settled(settled) => {
                return Ok(*settled);
            }
            crate::supervisor::execution::ManagedActionExecution::Unsettled(result) => {
                (*result).map_err(|error| error.to_string())
            }
        };
        if lease_lost.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(Error::Checkpoint("lease fence lost or expired".into()));
        }
        let id = current.action.command_id.clone();
        let check = lease.clone();
        let clock = self.store.clock.clone();
        self.store
            .transaction(move |tx| {
                check_lease(tx, &check, clock.now_ms())?;
                settle_in_tx(tx, &id, &hash, unsettled)
            })
            .await
    }
}
