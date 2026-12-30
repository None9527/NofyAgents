use super::*;

const NEXT_EVENT_ID_SQL: &str = "SELECT MAX(seq) FROM (
    SELECT COALESCE(MAX(id), 0) AS seq FROM agent_runtime_events
    UNION ALL
    SELECT COALESCE(
        (SELECT seq FROM sqlite_sequence WHERE name = 'agent_runtime_events'),
        0
    ) AS seq
)";

pub(in crate::supervisor) fn append_event(
    tx: &rusqlite::Transaction<'_>,
    root_id: &str,
    mut envelope: crate::events::EventEnvelope,
) -> Result<u64, Error> {
    let max_id: i64 = tx
        .query_row(NEXT_EVENT_ID_SQL, [], |row| row.get(0))
        .map_err(db_error)?;
    let next_id = max_id
        .checked_add(1)
        .ok_or_else(|| Error::Checkpoint("event cursor exhausted".into()))?;
    let cursor = u64::try_from(next_id).map_err(db_error)?;
    envelope.cursor = cursor;
    crate::durable::media_stage::guard_reclaimed_event(tx, &envelope.event)?;
    let payload = serde_json::to_string(&envelope).map_err(db_error)?;
    let mut statement = tx
        .prepare_cached("INSERT INTO agent_runtime_events(id, root_id, payload) VALUES(?1, ?2, ?3)")
        .map_err(db_error)?;
    statement
        .execute(params![next_id, root_id, payload])
        .map_err(db_error)?;
    Ok(cursor)
}

pub(in crate::supervisor) fn append_events_batch(
    tx: &rusqlite::Transaction<'_>,
    root_id: &str,
    envelopes: Vec<crate::events::EventEnvelope>,
) -> Result<Vec<u64>, Error> {
    if envelopes.is_empty() {
        return Ok(Vec::new());
    }
    let mut next_id: i64 = tx
        .query_row(NEXT_EVENT_ID_SQL, [], |row| row.get(0))
        .map_err(db_error)?;
    let mut cursors = Vec::with_capacity(envelopes.len());
    let mut statement = tx
        .prepare_cached("INSERT INTO agent_runtime_events(id, root_id, payload) VALUES(?1, ?2, ?3)")
        .map_err(db_error)?;
    for mut envelope in envelopes {
        next_id = next_id
            .checked_add(1)
            .ok_or_else(|| Error::Checkpoint("event cursor exhausted".into()))?;
        let cursor = u64::try_from(next_id).map_err(db_error)?;
        envelope.cursor = cursor;
        crate::durable::media_stage::guard_reclaimed_event(tx, &envelope.event)?;
        let payload = serde_json::to_string(&envelope).map_err(db_error)?;
        statement
            .execute(params![next_id, root_id, payload])
            .map_err(db_error)?;
        cursors.push(cursor);
    }
    Ok(cursors)
}

pub(in crate::supervisor) fn append_unique_event(
    tx: &rusqlite::Transaction<'_>,
    root_id: &str,
    event_key: &str,
    digest: &str,
    mut envelope: crate::events::EventEnvelope,
) -> Result<u64, Error> {
    let max_id: i64 = tx
        .query_row(NEXT_EVENT_ID_SQL, [], |row| row.get(0))
        .map_err(db_error)?;
    let next_id = max_id
        .checked_add(1)
        .ok_or_else(|| Error::Checkpoint("event cursor exhausted".into()))?;
    let cursor = u64::try_from(next_id).map_err(db_error)?;
    envelope.cursor = cursor;
    crate::durable::media_stage::guard_reclaimed_event(tx, &envelope.event)?;
    let payload = serde_json::to_string(&envelope).map_err(db_error)?;
    tx.execute(
        "INSERT INTO agent_runtime_events(id, root_id, event_key, digest, payload)
         VALUES(?1, ?2, ?3, ?4, ?5)",
        params![next_id, root_id, event_key, digest, payload],
    )
    .map_err(db_error)?;
    Ok(cursor)
}

pub(super) fn approval_is_open(tx: &rusqlite::Transaction<'_>, run: &str) -> Result<bool, Error> {
    tx.query_row(
        "SELECT NOT EXISTS(
            SELECT 1 FROM agent_runtime_runs r
            WHERE json_extract(r.payload, '$.status') NOT IN ('running', 'paused')
              AND (r.id = ?1 OR EXISTS(
                  SELECT 1 FROM agent_runtime_children c
                  WHERE c.root_id = r.id AND c.mode = 'attached' AND c.run_id = ?1
              ))
        ) AND NOT EXISTS(
            SELECT 1 FROM agent_runtime_children c
            WHERE c.mode = 'attached' AND c.run_id = ?1
              AND json_extract(c.payload, '$.status') NOT IN ('running', 'paused')
        ) AND NOT EXISTS(
            SELECT 1 FROM agent_runtime_commands k
            WHERE k.kind = 'cancel' AND k.acknowledged = 0
              AND (json_extract(k.address, '$.run_id') = ?1 OR (
                  json_extract(k.address, '$.run_id') = json_extract(k.address, '$.root_run_id')
                  AND EXISTS(
                      SELECT 1 FROM agent_runtime_children c
                      WHERE c.root_id = json_extract(k.address, '$.root_run_id')
                        AND c.mode = 'attached'
                        AND c.run_id = ?1
                  )
              ))
        )",
        [run],
        |row| row.get(0),
    )
    .map_err(db_error)
}

/// Verify that this fenced worker owns the original current root, not just
/// another currently valid thread lease.
pub(crate) fn check_supervised_root(
    tx: &rusqlite::Transaction<'_>,
    proof: &Lease,
    root: &str,
    now: u64,
) -> Result<(), Error> {
    check_lease(tx, proof, now)?;
    let owns: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_runtime_runs r JOIN agent_runtime_threads t
                         ON t.key = r.thread_key AND t.active_run = r.id
                       WHERE r.id = ?1 AND r.thread_key = ?2)",
            params![root, proof.key],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    if !owns {
        return Err(Error::Checkpoint(
            "lease does not own its original root".into(),
        ));
    }
    Ok(())
}

pub(super) fn begin_run_in_tx(
    tx: &rusqlite::Transaction<'_>,
    lease: &Lease,
    record: ExecutionRecord,
    resume: bool,
    clock: &dyn crate::durable::Clock,
) -> Result<String, Error> {
    check_lease(tx, lease, clock.now_ms())?;
    crate::runtime_contract::validate_run_identity(&record, &lease.key)?;
    jobs::ensure_thread_open(tx, &lease.key)?;
    let previous: Option<(String, String)> = tx
        .query_row(
            "SELECT thread_key, payload FROM agent_runtime_runs WHERE id = ?1",
            [&record.run_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(db_error)?;
    let previous: Option<ExecutionRecord> = previous
        .map(|(key, payload)| {
            if key != lease.key {
                return Err(Error::Checkpoint("run thread identity changed".into()));
            }
            serde_json::from_str(&payload).map_err(db_error)
        })
        .transpose()?;
    let active: Option<String> = tx
        .query_row(
            "SELECT active_run FROM agent_runtime_threads
             WHERE key = ?1 AND active_run != ''",
            [&lease.key],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_error)?;
    if let Some(old) = &previous {
        crate::runtime_contract::validate_same_execution_identity(old, &record)?;
        // Child evidence recovery reactivates the original durable root/job
        // inside this transaction, without replacing its prior outcome.
        // Only public begin may supply a new running receipt.
        if record.status != "running"
            || record.outcome.is_some()
            || record.error.is_some()
            || record.model_failure.is_some()
        {
            if !resume {
                return Err(Error::Checkpoint(
                    "recovery requires an existing run".into(),
                ));
            }
            crate::runtime_contract::validate_exact_execution_receipt(old, &record)?;
        }
        if active.as_deref() != Some(record.run_id.as_str()) {
            return Err(Error::Checkpoint("a newer run owns this thread".into()));
        }
    } else {
        if resume {
            return Err(Error::Checkpoint("no run to resume".into()));
        }
        crate::runtime_contract::validate_run_admission(&record, &lease.key)?;
    }
    let (retrying_init, initial_proof) =
        jobs::validate_begin(tx, lease, &record, previous.is_some(), resume)?;
    if !resume {
        if previous.is_some() && !retrying_init {
            return Err(Error::Checkpoint(
                "run ID already exists; use explicit resume".into(),
            ));
        }
        let checkpoint: Option<(u64, String)> = tx
            .query_row(
                "SELECT revision, payload FROM agent_runtime_checkpoints WHERE key = ?1",
                [&lease.key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(db_error)?;
        if let Some((revision, payload)) = checkpoint {
            let mut checkpoint =
                crate::durable::decode_checkpoint_payload(tx, &lease.key, &payload)?;
            if checkpoint.revision != revision {
                return Err(Error::Checkpoint(
                    "checkpoint revision metadata mismatch".into(),
                ));
            }
            if initial_proof.as_ref().is_some_and(|proof| {
                checkpoint.state.input_progress.initial.as_ref() == Some(proof)
            }) {
                return Err(Error::Checkpoint(
                    "job input already committed; use resume".into(),
                ));
            }
            if checkpoint.state.has_pending_work() {
                return Err(Error::Checkpoint(
                    "thread has unfinished work; resume its existing run".into(),
                ));
            }
            if checkpoint.composition != record.composition {
                if jobs::can_adopt_turn_composition(tx, &lease.key, &record, &checkpoint)? {
                    // Turn-Boundary Immutable Pinning + Next-Turn Adoption:
                    // Previous turn is terminal with zero pending work; cleanly
                    // re-pin the thread checkpoint to the new turn's release composition.
                    checkpoint.state.native_epoch_handoff =
                        crate::context_policy::NativeEpochHandoff::prepare(
                            &checkpoint.state,
                            &record.run_id,
                            &record.composition,
                        )?;
                    checkpoint.composition = record.composition.clone();
                    checkpoint.revision = revision.saturating_add(1);
                    crate::durable::save_full_checkpoint(
                        tx,
                        &lease.key,
                        Some(revision),
                        checkpoint,
                        None,
                    )?;
                } else {
                    return Err(Error::Checkpoint(
                        "thread composition changed; start a new thread".into(),
                    ));
                }
            }
        }
    }
    if !resume && let Some(active) = active.as_ref().filter(|id| **id != record.run_id) {
        let (key, payload): (String, String) = tx
            .query_row(
                "SELECT thread_key, payload FROM agent_runtime_runs WHERE id = ?1",
                [active],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(db_error)?;
        let old: ExecutionRecord = serde_json::from_str(&payload).map_err(db_error)?;
        if old.run_id != *active
            || key != lease.key
            || crate::state::checkpoint_key(old.snapshot.name(), &old.thread_id) != lease.key
            || matches!(old.status.as_str(), "running" | "paused")
        {
            return Err(Error::Checkpoint(
                "a previous run still owns this thread".into(),
            ));
        }
    }
    let ledger_root = jobs::bind_session(tx, lease, &record, clock.now_ms())?;
    crate::durable::media_stage::guard_reclaimed_outcome(tx, record.outcome.as_ref())?;
    let payload = serde_json::to_string(&record).map_err(db_error)?;
    tx.execute(
        "INSERT INTO agent_runtime_runs(id, thread_key, payload)
                 VALUES(?1, ?2, ?3)
                 ON CONFLICT(id) DO UPDATE SET payload = excluded.payload",
        params![record.run_id, lease.key, payload],
    )
    .map_err(db_error)?;
    tx.execute(
        "INSERT INTO agent_runtime_threads(key, active_run)
                 VALUES(?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET active_run = excluded.active_run",
        params![lease.key, record.run_id],
    )
    .map_err(db_error)?;
    check_lease(tx, lease, clock.now_ms())?;
    Ok(ledger_root)
}

mod status;

impl SqliteStore {
    /// Atomically persist an ordered batch of runtime events under the active lease
    /// fence in a single SQLite write transaction.
    pub(in crate::supervisor) async fn record_events_batch(
        &self,
        identity: &SupervisedIdentity,
        events: Vec<(crate::events::EventScope, crate::agent::RunEvent, u64)>,
    ) -> Result<Vec<u64>, Error> {
        if events.is_empty() {
            return Ok(Vec::new());
        }
        let identity = identity.clone();
        let clock = self.clock.clone();
        self.transaction(move |tx| {
            check_supervised_root(tx, &identity.lease, &identity.run_id, clock.now_ms())?;
            let mut envelopes = Vec::with_capacity(events.len());
            for (mut scope, event, timestamp_ms) in events {
                scope.root_run_id = identity.run_id.clone();
                envelopes.push(crate::events::EventEnvelope {
                    version: 1,
                    cursor: 0,
                    timestamp_ms,
                    scope,
                    event,
                });
            }
            append_events_batch(tx, &identity.run_id, envelopes)
        })
        .await
    }

    /// Ordered, durable replay for an authorized root run. Tokens and controls
    /// use the same cursor; a disconnected live receiver cannot lose them.
    pub async fn events(
        &self,
        run_id: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<crate::events::EventEnvelope>, Error> {
        if !(1..=1000).contains(&limit) {
            return Err(Error::Composition(
                "event page limit must be 1..=1000".into(),
            ));
        }
        let id = run_id.to_string();
        let after = i64::try_from(after).map_err(db_error)?;
        self.read_transaction(move |tx| {
            let mut statement = tx
                .prepare(
                    "SELECT id, payload FROM agent_runtime_events
                     WHERE root_id = ?1 AND id > ?2
                     ORDER BY id LIMIT ?3",
                )
                .map_err(db_error)?;
            statement
                .query_map(params![id, after, limit], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(db_error)?
                .map(|row| {
                    let (cursor, payload) = row.map_err(db_error)?;
                    let envelope: crate::events::EventEnvelope =
                        serde_json::from_str(&payload).map_err(db_error)?;
                    if envelope.version != 1 || i64::try_from(envelope.cursor).ok() != Some(cursor)
                    {
                        return Err(Error::Checkpoint(
                            "event version/cursor metadata mismatch".into(),
                        ));
                    }
                    Ok(envelope)
                })
                .collect()
        })
        .await
    }

    pub async fn children(&self, root_run_id: &str) -> Result<Vec<ChildRunRecord>, Error> {
        let id = root_run_id.to_string();
        self.read_transaction(move |tx| {
            let mut statement = tx
                .prepare(
                    "SELECT payload FROM agent_runtime_children
                     WHERE root_id = ?1 AND mode = 'attached'
                     ORDER BY key",
                )
                .map_err(db_error)?;
            statement
                .query_map([id], |row| row.get::<_, String>(0))
                .map_err(db_error)?
                .map(|row| serde_json::from_str(&row.map_err(db_error)?).map_err(db_error))
                .collect()
        })
        .await
    }

    pub async fn record(&self, run_id: &str) -> Result<Option<ExecutionRecord>, Error> {
        self.execution_record(run_id).await
    }

    pub async fn execution_record(&self, run_id: &str) -> Result<Option<ExecutionRecord>, Error> {
        let id = run_id.to_string();
        self.read_transaction(move |tx| {
            let row: Option<String> = tx
                .query_row(
                    "SELECT payload FROM agent_runtime_runs WHERE id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_error)?;
            row.map(|payload| serde_json::from_str(&payload).map_err(db_error))
                .transpose()
        })
        .await
    }

    pub(super) async fn begin_run(
        &self,
        lease: &Lease,
        record: ExecutionRecord,
        resume: bool,
    ) -> Result<String, Error> {
        crate::runtime_contract::validate_run_admission(&record, &lease.key)?;
        let lease = lease.clone();
        let clock = self.clock.clone();
        self.transaction(move |tx| begin_run_in_tx(tx, &lease, record, resume, clock.as_ref()))
            .await
    }

    pub(super) async fn finish_run(
        &self,
        lease: &Lease,
        record: ExecutionRecord,
    ) -> Result<(), Error> {
        self.finish_run_native(lease, record, None)
            .await
            .map(|_| ())
    }

    async fn finish_run_native(
        &self,
        lease: &Lease,
        record: ExecutionRecord,
        action: Option<(
            crate::runtime_contract::ActionReceiptIdentity,
            Result<RunOutcome, String>,
        )>,
    ) -> Result<Option<jobs::ManagedActionRecord>, Error> {
        let lease = lease.clone();
        let clock = self.clock.clone();
        self.transaction(move |tx| {
            let now = clock.now_ms();
            check_supervised_root(tx, &lease, &record.run_id, now)?;
            jobs::ensure_thread_open(tx, &lease.key)?;
            let old: String = tx
                .query_row(
                    "SELECT payload FROM agent_runtime_runs WHERE id = ?1 AND thread_key = ?2",
                    params![record.run_id, lease.key],
                    |row| row.get(0),
                )
                .map_err(db_error)?;
            let old: ExecutionRecord = serde_json::from_str(&old).map_err(db_error)?;
            crate::runtime_contract::validate_same_execution_identity(&old, &record)?;
            if let Some((identity, outcome)) = action.as_ref() {
                let claim = Self::claim_action_in_tx(tx, &lease, &identity.command_id)?;
                crate::runtime_contract::validate_action_receipt(&record, identity, &claim.record)?;
                crate::runtime_contract::validate_action_outcome(&record, outcome)?;
            }
            if jobs::finish(tx, &lease, &old, &record, now)? {
                // Exact terminal replay is a read of frozen history, not a new receipt.
                crate::runtime_contract::validate_finished_run_status(&record)?;
                crate::durable::media_stage::guard_reclaimed_outcome(tx, record.outcome.as_ref())?;
                let payload = serde_json::to_string(&record).map_err(db_error)?;
                let changed = tx
                    .execute(
                        "UPDATE agent_runtime_runs SET payload = ?1 WHERE id = ?2 AND thread_key = ?3",
                        params![payload, record.run_id, lease.key],
                    )
                    .map_err(db_error)?;
                if changed != 1 {
                    return Err(Error::Checkpoint("missing run receipt".into()));
                }
                jobs::session_finished(tx, &lease.key, now)?;
            }
            let settlement = action
                .map(|(identity, outcome)| {
                    if identity.root_run_id != record.run_id {
                        return Err(Error::Checkpoint(
                            "management command belongs to another run".into(),
                        ));
                    }
                    jobs::settle_action_in_tx(tx, &identity, &lease, outcome)
                })
                .transpose()?;
            check_lease(tx, &lease, clock.now_ms())?;
            Ok(settlement)
        })
        .await
    }

    pub(super) async fn approval(
        &self,
        request: ApprovalRequest,
        lease: Lease,
    ) -> Result<Option<bool>, Error> {
        let clock = self.clock.clone();
        let key = request.key()?;
        self.transaction(move |tx| {
            check_supervised_root(tx, &lease, &request.run_id, clock.now_ms())?;
            let call_json = serde_json::to_string(&request.call).map_err(db_error)?;
            let payload = serde_json::to_string(&request).map_err(db_error)?;
            tx.execute(
                "INSERT INTO agent_runtime_approvals(key, run_id, call_json, payload, decision)
                 VALUES(?1, ?2, ?3, ?4, NULL)
                 ON CONFLICT(key) DO NOTHING",
                params![key, request.run_id, call_json, payload],
            )
            .map_err(db_error)?;
            let (original, decision): (String, Option<bool>) = tx
                .query_row(
                    "SELECT call_json, decision FROM agent_runtime_approvals WHERE key = ?1",
                    [key],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(db_error)?;
            if original != call_json {
                return Err(Error::Checkpoint(
                    "approval call identity/arguments changed".into(),
                ));
            }
            Ok(decision)
        })
        .await
    }

    pub async fn pending_approvals(&self, run_id: &str) -> Result<Vec<ApprovalRequest>, Error> {
        Ok(self
            .pending_approval_options(run_id)
            .await?
            .into_iter()
            .map(|item| item.request)
            .collect())
    }

    pub async fn pending_approval_options(
        &self,
        run_id: &str,
    ) -> Result<Vec<PendingApproval>, Error> {
        let id = run_id.to_string();
        self.read_transaction(move |tx| {
            if !approval_is_open(tx, &id)? {
                return Ok(vec![]);
            }
            let mut statement = tx
                .prepare(
                    "SELECT payload, json_type(payload, '$._rule_offer.anchors.session') = 'text'
                     FROM agent_runtime_approvals
                     WHERE run_id = ?1 AND decision IS NULL
                     ORDER BY key",
                )
                .map_err(db_error)?;
            statement
                .query_map([id], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Option<bool>>(1)?))
                })
                .map_err(db_error)?
                .map(|row| {
                    let (payload, can_allow_for_session) = row.map_err(db_error)?;
                    let request = serde_json::from_str(&payload).map_err(db_error)?;
                    let scope_offer = crate::runtime_contract::public_approval_scope_offer(
                        &serde_json::from_str(&payload).map_err(db_error)?,
                        &request,
                    )?;
                    Ok(PendingApproval {
                        request,
                        can_allow_for_session: can_allow_for_session.unwrap_or(false),
                        scope_offer,
                    })
                })
                .collect()
        })
        .await
    }

    /// List all recorded approval requests for `run_id` (pending or decided) along with
    /// their persisted decision, scope name, and continuation root, for idempotent replay
    /// and conflict detection.
    pub async fn recorded_approvals(
        &self,
        run_id: &str,
    ) -> Result<Vec<(ApprovalRequest, Option<bool>, String, Option<String>)>, Error> {
        let id = run_id.to_string();
        self.read_transaction(move |tx| {
            let mut statement = tx
                .prepare(
                    "SELECT payload, decision
                     FROM agent_runtime_approvals
                     WHERE run_id = ?1
                     ORDER BY key",
                )
                .map_err(db_error)?;
            statement
                .query_map([id], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Option<bool>>(1)?))
                })
                .map_err(db_error)?
                .map(|row| {
                    let (raw, decision) = row.map_err(db_error)?;
                    let value: serde_json::Value = serde_json::from_str(&raw).map_err(db_error)?;
                    let scope = value
                        .get("_decision_scope")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("once")
                        .to_owned();
                    let continue_root = value
                        .get("_continue_root")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned);
                    let request: ApprovalRequest =
                        serde_json::from_value(value).map_err(db_error)?;
                    Ok((request, decision, scope, continue_root))
                })
                .collect()
        })
        .await
    }

    /// Decisions are idempotent but cannot be changed or applied to a different
    /// tool name/argument/step. Access control belongs to the management host.
    pub async fn decide(&self, request: &ApprovalRequest, allow: bool) -> Result<(), Error> {
        self.decide_scoped(request, allow, ApprovalScope::Once)
            .await
    }
}

#[async_trait::async_trait]
impl crate::events::EventHistoryReader for SqliteStore {
    async fn read_page(
        &self,
        root_run_id: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<crate::events::EventEnvelope>, Error> {
        self.events(root_run_id, after, limit).await
    }
}

#[async_trait::async_trait]
impl crate::history::ExecutionHistoryReader for SqliteStore {
    async fn execution_record(&self, run_id: &str) -> Result<Option<ExecutionRecord>, Error> {
        SqliteStore::execution_record(self, run_id).await
    }
    async fn children(&self, root_run_id: &str) -> Result<Vec<ChildRunRecord>, Error> {
        SqliteStore::children(self, root_run_id).await
    }
}

impl SqliteStore {
    async fn begin_attached_child_native(
        &self,
        lease: &Lease,
        record: ChildRunRecord,
    ) -> Result<(), Error> {
        let lease = lease.clone();
        let clock = self.clock.clone();
        self.transaction_owned(lease.clone(), move |tx| {
            check_supervised_root(tx,&lease,&record.root_run_id,clock.now_ms())?;
            let key = child_key(&record.root_run_id, &record.run_id);
            let old: Option<String> = tx
                .query_row(
                    "SELECT payload FROM agent_runtime_children WHERE key = ?1 AND mode = 'attached'",
                    [&key],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_error)?;
            if let Some(old) = old {
                let previous: ChildRunRecord = serde_json::from_str(&old).map_err(db_error)?;
                if previous.composition != record.composition
                    || previous.thread_id != record.thread_id
                    || previous.agent_name != record.agent_name
                    || previous.parent_run_id != record.parent_run_id
                    || (previous.kind.is_some() && previous.kind != record.kind)
                    || (previous.checkpoint_key.is_some()
                        && previous.checkpoint_key != record.checkpoint_key)
                    || (previous.node_id.is_some() && previous.node_id != record.node_id)
                {
                    return Err(Error::Checkpoint(
                        "child identity/composition changed".into(),
                    ));
                }
            }
            let payload = serde_json::to_string(&record).map_err(db_error)?;
            tx.execute(
                "INSERT INTO agent_runtime_children(key, root_id, mode, run_id, payload)
                 VALUES(?1, ?2, 'attached', ?3, ?4)
                 ON CONFLICT(key) DO UPDATE SET payload = excluded.payload",
                params![key, record.root_run_id, record.run_id, payload],
            )
            .map_err(db_error)?;
            Ok(())
        }).await
    }

    async fn end_attached_child_native(
        &self,
        lease: &Lease,
        root: &str,
        child: &str,
        status: String,
        error: Option<String>,
    ) -> Result<(), Error> {
        let key = child_key(root, child);
        let root = root.to_owned();
        let lease = lease.clone();
        let clock = self.clock.clone();
        self.transaction(move |tx| {
            check_supervised_root(tx, &lease, &root, clock.now_ms())?;
            let payload: String = tx
                .query_row(
                    "SELECT payload FROM agent_runtime_children WHERE key=?1",
                    [&key],
                    |row| row.get(0),
                )
                .map_err(db_error)?;
            let mut record: ChildRunRecord = serde_json::from_str(&payload).map_err(db_error)?;
            record.status = status;
            record.error = error;
            tx.execute(
                "UPDATE agent_runtime_children SET payload=?1 WHERE key=?2",
                params![serde_json::to_string(&record).map_err(db_error)?, key],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await
    }
}

use crate::runtime_contract::{ActionClaim, ActionReceiptIdentity, EventBatch, RunLifecycle};

#[async_trait::async_trait]
impl RunLifecycle for SqliteStore {
    async fn validate_open_thread(&self, proof: &Lease) -> Result<(), Error> {
        let lease = proof.clone();
        let clock = self.clock.clone();
        self.transaction(move |tx| {
            check_lease(tx, &lease, clock.now_ms())?;
            jobs::ensure_thread_open(tx, &lease.key)
        })
        .await
    }
    async fn apply_administrative_action(
        &self,
        proof: &Lease,
        command_id: &str,
    ) -> Result<jobs::ManagedActionRecord, Error> {
        self.apply_administrative_action_native(proof, command_id)
            .await
    }
    async fn begin_execution(
        &self,
        proof: &Lease,
        record: ExecutionRecord,
        resume: bool,
    ) -> Result<String, Error> {
        self.begin_run(proof, record, resume).await
    }
    async fn begin_controlled_execution(
        &self,
        proof: &Lease,
        record: ExecutionRecord,
        control: crate::runtime_contract::PreparedControl,
        action: Option<ActionReceiptIdentity>,
    ) -> Result<String, Error> {
        crate::runtime_contract::validate_run_admission(&record, &proof.key)?;
        let lease = proof.clone();
        let clock = self.clock.clone();
        self.transaction(move |tx| {
            check_supervised_root(tx, &lease, &record.run_id, clock.now_ms())?;
            jobs::ensure_thread_open(tx, &lease.key)?;
            let old: String = tx
                .query_row(
                    "SELECT payload FROM agent_runtime_runs WHERE id=?1 AND thread_key=?2",
                    params![record.run_id, lease.key],
                    |r| r.get(0),
                )
                .map_err(db_error)?;
            let old = serde_json::from_str(&old).map_err(db_error)?;
            crate::runtime_contract::validate_same_execution_identity(&old, &record)?;
            if let Some(identity) = action.as_ref() {
                let claim = Self::claim_action_in_tx(tx, &lease, &identity.command_id)?;
                control.validate_action(&record, identity, &claim.record)?;
            }
            Self::acknowledge_controlled_job_in_tx(tx, &lease, &record)?;
            let journal: Option<(u64, String)> = tx
                .query_row(
                    "SELECT revision,payload FROM agent_runtime_checkpoints WHERE key=?1",
                    [&control.key],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(db_error)?;
            let journal = journal
                .map(|(revision, p)| {
                    let cp = crate::durable::decode_checkpoint_payload(tx, &control.key, &p)?;
                    if cp.revision != revision {
                        return Err(Error::Checkpoint(
                            "controller checkpoint revision mismatch".into(),
                        ));
                    }
                    Ok(cp)
                })
                .transpose()?;
            control.validate(&record, journal.as_ref())?;
            if let Some(next) = control.next {
                crate::durable::save_full_checkpoint(
                    tx,
                    &control.key,
                    control.expected_revision,
                    next,
                    Some(lease.checkpoint_epoch()),
                )?;
            }
            begin_run_in_tx(tx, &lease, record, true, clock.as_ref())
        })
        .await
    }
    async fn finish_execution(&self, proof: &Lease, record: ExecutionRecord) -> Result<(), Error> {
        self.finish_run(proof, record).await
    }
    async fn finish_execution_with_action(
        &self,
        proof: &Lease,
        record: ExecutionRecord,
        action: ActionReceiptIdentity,
        outcome: Result<RunOutcome, String>,
    ) -> Result<jobs::ManagedActionRecord, Error> {
        self.finish_run_native(proof, record, Some((action, outcome)))
            .await?
            .ok_or_else(|| Error::Checkpoint("missing managed action receipt".into()))
    }
    async fn claim_managed_action(
        &self,
        proof: &Lease,
        command_id: &str,
    ) -> Result<ActionClaim, Error> {
        self.claim_action_native(proof, command_id).await
    }
    async fn settle_managed_action(
        &self,
        proof: &Lease,
        action: ActionReceiptIdentity,
        outcome: Result<RunOutcome, String>,
    ) -> Result<jobs::ManagedActionRecord, Error> {
        self.settle_action_native(proof, action, outcome).await
    }
    async fn execution_approval_mode(
        &self,
        proof: &Lease,
        root: &str,
    ) -> Result<Option<ApprovalMode>, Error> {
        let check = proof.clone();
        let root = root.to_owned();
        let clock = self.clock.clone();
        self.transaction(move |tx| {
            check_lease(tx, &check, clock.now_ms())?;
            Ok(jobs::read_managed_request(tx, &root)?.and_then(|request| request.approval_mode))
        })
        .await
    }
    async fn begin_attached_child(
        &self,
        proof: &Lease,
        record: ChildRunRecord,
    ) -> Result<(), Error> {
        self.begin_attached_child_native(proof, record).await
    }
    async fn end_attached_child(
        &self,
        proof: &Lease,
        root: &str,
        child: &str,
        status: String,
        error: Option<String>,
    ) -> Result<(), Error> {
        self.end_attached_child_native(proof, root, child, status, error)
            .await
    }
    async fn record_control_node(&self, proof: &Lease, value: ChildRunRecord) -> Result<(), Error> {
        if value.run_id == value.parent_run_id {
            return Err(Error::Checkpoint(
                "control node cannot be its own parent".into(),
            ));
        }
        let lease = proof.clone();
        let clock = self.clock.clone();
        self
            .transaction_owned(lease.clone(), move |tx| {
                check_supervised_root(tx,&lease,&value.root_run_id,clock.now_ms())?;
                let key = child_key(&value.root_run_id, &value.run_id);
                let old: Option<String> = tx
                    .query_row(
                        "SELECT payload FROM agent_runtime_children WHERE key = ?1 AND mode = 'attached'",
                        [&key],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(db_error)?;
                if let Some(old) = old {
                    let old: ChildRunRecord = serde_json::from_str(&old).map_err(db_error)?;
                    if old.parent_run_id != value.parent_run_id
                        || old.thread_id != value.thread_id
                        || old.agent_name != value.agent_name
                        || old.composition != value.composition
                        || old.kind != value.kind
                        || old.checkpoint_key != value.checkpoint_key
                        || old.workflow_ref != value.workflow_ref
                        || old.node_id != value.node_id
                    {
                        return Err(Error::Checkpoint(
                            "workflow control node identity changed".into(),
                        ));
                    }
                }
                let payload = serde_json::to_string(&value).map_err(db_error)?;
                tx.execute(
                    "INSERT INTO agent_runtime_children(key, root_id, mode, run_id, payload)
                     VALUES(?1, ?2, 'attached', ?3, ?4)
                     ON CONFLICT(key) DO UPDATE SET payload = excluded.payload",
                    params![key, value.root_run_id, value.run_id, payload],
                )
                .map_err(db_error)?;
                Ok(())
            })
            .await
    }
    async fn append_stable_event(
        &self,
        proof: &Lease,
        root: &str,
        scope: crate::events::EventScope,
        event: crate::agent::RunEvent,
        key: String,
        timestamp_ms: u64,
    ) -> Result<(), Error> {
        self.append_stable_event_native(proof, root, scope, event, key, timestamp_ms)
            .await
    }
    async fn append_event_batch(
        &self,
        proof: &Lease,
        root: &str,
        events: EventBatch,
    ) -> Result<Vec<u64>, Error> {
        self.record_events_batch(
            &SupervisedIdentity {
                run_id: root.to_owned(),
                lease: proof.clone(),
            },
            events,
        )
        .await
    }
}

impl SqliteStore {
    pub(super) async fn append_stable_event_native(
        &self,
        proof: &Lease,
        root: &str,
        mut scope: crate::events::EventScope,
        event: crate::agent::RunEvent,
        key: String,
        timestamp_ms: u64,
    ) -> Result<(), Error> {
        let lease = proof.clone();
        let root = root.to_owned();
        if key.is_empty() || key.len() > 16384 {
            return Err(Error::Checkpoint("stable event key must fit 16 KiB".into()));
        }
        let clock = self.clock.clone();
        scope.root_run_id = root.clone();
        use sha2::{Digest, Sha256};
        let bytes = serde_json::to_vec(&(&scope, &event)).map_err(db_error)?;
        let digest = format!("{:x}", Sha256::digest(bytes));
        self.transaction(move |tx| {
            check_supervised_root(tx, &lease, &root, clock.now_ms())?;
            let previous: Option<String> = tx
                .query_row(
                    "SELECT digest FROM agent_runtime_events WHERE root_id = ?1 AND event_key = ?2",
                    params![root, key],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_error)?;
            if let Some(previous) = previous {
                return if previous == digest {
                    Ok(())
                } else {
                    Err(Error::Checkpoint(
                        "stable event key reused with changed scope/payload".into(),
                    ))
                };
            }
            let envelope = crate::events::EventEnvelope {
                version: 1,
                cursor: 0,
                timestamp_ms,
                scope,
                event,
            };
            append_unique_event(tx, &root, &key, &digest, envelope)?;
            Ok(())
        })
        .await
    }
}
