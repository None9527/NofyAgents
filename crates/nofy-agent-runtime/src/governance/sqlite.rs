use super::{engine::*, *};
use crate::durable::{GuardedCheckpointer, Lease, SqliteStore, check_lease, db_error};
use rusqlite::{OptionalExtension, Transaction, params};

fn summary(tx: &Transaction<'_>, key: &str) -> Result<Option<BudgetSummary>, Error> {
    let payload: Option<String> = tx
        .query_row(
            "SELECT payload FROM agent_runtime_budget_roots WHERE key=?1",
            [key],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_error)?;
    payload
        .map(|payload| serde_json::from_str(&payload).map_err(db_error))
        .transpose()
}
fn operation(tx: &Transaction<'_>, root: &str, id: &str) -> Result<Option<Operation>, Error> {
    let payload: Option<String> = tx.query_row("SELECT payload FROM agent_runtime_budget_operations WHERE root_key=?1 AND operation_key=?2", params![root,id], |row| row.get(0)).optional().map_err(db_error)?;
    payload
        .map(|payload| serde_json::from_str(&payload).map_err(db_error))
        .transpose()
}

pub(crate) use super::engine::PrimitiveState;

/// Observes existing native reservations only; never enrolls or claims work.
pub(crate) fn inspect_primitive(
    tx: &Transaction<'_>,
    scopes: &[BudgetScope],
    id: &str,
    fingerprint: &str,
) -> Result<PrimitiveState, Error> {
    let mut operations = Vec::with_capacity(scopes.len());
    for scope in scopes {
        let key = scope.key();
        let root = summary(tx, &key)?.ok_or_else(|| invalid("Hook original budget missing"))?;
        if !matches!(root.version, 1 | 2) || root.spec.scope != *scope {
            return Err(invalid("Hook budget identity changed"));
        }
        operations.push(operation(tx, &key, id)?);
    }
    engine::inspect_primitive_operations(&operations, id, fingerprint)
}

/// Settles a reported fact under the caller's original root transaction.
pub(crate) fn settle_primitive(
    tx: &Transaction<'_>,
    scopes: &[BudgetScope],
    id: &str,
    fingerprint: &str,
    receipt: &BudgetReceipt,
    operator: bool,
    now: u64,
) -> Result<(), Error> {
    engine::authorize_primitive_settlement(
        inspect_primitive(tx, scopes, id, fingerprint)?,
        scopes.is_empty(),
        receipt,
        operator,
    )?;
    for scope in scopes {
        let key = scope.key();
        let op = operation(tx, &key, id)?.ok_or_else(|| invalid("Hook reservation missing"))?;
        let root = summary(tx, &key)?.ok_or_else(|| invalid("Hook budget missing"))?;
        let transition =
            engine::settle_primitive_transition(root, op, scope, receipt, operator, now)?;
        write(tx, &key, id, &transition)?;
    }
    Ok(())
}
async fn enroll(
    store: &SqliteStore,
    lease: Option<Lease>,
    spec: &BudgetSpec,
) -> Result<BudgetSummary, Error> {
    let spec = spec.clone();
    let clock = store.clock.clone();
    store.transaction(move |tx| {
        let now = clock.now_ms(); if let Some(lease) = lease { check_lease(tx, &lease, now)?; }
        let key = spec.scope.key();
        let summary = engine::enroll(&spec, summary(tx, &key)?, now)?;
        tx.execute("INSERT INTO agent_runtime_budget_roots(key,payload) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET payload=excluded.payload",
            params![key,serde_json::to_string(&summary).map_err(db_error)?]).map_err(db_error)?;
        Ok(summary)
    }).await
}
fn write(tx: &Transaction<'_>, root: &str, id: &str, transition: &Transition) -> Result<(), Error> {
    let payload = serde_json::to_string(&transition.summary).map_err(db_error)?;
    tx.execute("INSERT INTO agent_runtime_budget_roots(key,payload) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET payload=excluded.payload", params![root,payload]).map_err(db_error)?;
    if let Some(operation) = &transition.operation {
        let payload = serde_json::to_string(operation).map_err(db_error)?;
        tx.execute("INSERT INTO agent_runtime_budget_operations(root_key,operation_key,payload) VALUES(?1,?2,?3) ON CONFLICT(root_key,operation_key) DO UPDATE SET payload=excluded.payload",params![root,id,payload]).map_err(db_error)?;
    }
    if let Some(event) = &transition.event {
        tx.execute(
            "INSERT INTO agent_runtime_budget_events(root_key,payload) VALUES(?1,?2)",
            params![root, serde_json::to_string(event).map_err(db_error)?],
        )
        .map_err(db_error)?;
    }
    Ok(())
}
pub(crate) fn amend_in_transaction(
    tx: &Transaction<'_>,
    scope: &BudgetScope,
    ceilings: &BudgetLimits,
    requested_limits: &BudgetLimits,
    command_id: &str,
    now: u64,
) -> Result<BudgetSummary, Error> {
    let key = scope.key();
    let saved = summary(tx, &key)?.ok_or_else(|| invalid("budget ledger is missing"))?;
    if saved.spec.scope != *scope {
        return Err(invalid("budget scope identity mismatch"));
    }
    let limits = super::merge_amended_limits(&saved.spec.limits, requested_limits, ceilings)?;
    let already_amended: bool = tx
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM agent_runtime_budget_events
                WHERE root_key = ?1
                  AND json_extract(payload, '$.kind') = 'limits_amended'
                  AND json_extract(payload, '$.operation_id') = ?2
            )",
            params![key, command_id],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    if already_amended {
        if saved.spec.limits != limits {
            return Err(invalid(
                "budget amendment command ID reused with different limits",
            ));
        }
        return Ok(saved);
    }
    let before = saved.spec.clone();
    let transition = engine::amend(saved, &before, &limits, command_id, now)?;
    write(tx, &key, command_id, &transition)?;
    Ok(transition.summary)
}
async fn inspect(
    store: &SqliteStore,
    lease: Option<Lease>,
    scope: &BudgetScope,
) -> Result<Option<BudgetSummary>, Error> {
    let key = scope.key();
    let clock = store.clock.clone();
    store
        .transaction(move |tx| {
            if let Some(lease) = lease {
                check_lease(tx, &lease, clock.now_ms())?;
            }
            summary(tx, &key)
        })
        .await
}
async fn reserve(
    store: &SqliteStore,
    lease: Option<Lease>,
    spec: &BudgetSpec,
    request: &BudgetRequest,
) -> Result<BudgetDecision, Error> {
    let spec = spec.clone();
    let request = request.clone();
    let clock = store.clock.clone();
    store
        .transaction(move |tx| {
            let now = clock.now_ms();
            if let Some(lease) = lease {
                check_lease(tx, &lease, now)?;
            }
            let key = spec.scope.key();
            let transition = engine::reserve(
                &spec,
                summary(tx, &key)?,
                operation(tx, &key, &request.operation_id)?,
                &request,
                now,
            )?;
            write(tx, &key, &request.operation_id, &transition)?;
            transition
                .decision
                .ok_or_else(|| invalid("missing budget admission"))
        })
        .await
}
async fn admit_group(
    store: &SqliteStore,
    lease: Option<Lease>,
    specs: &[BudgetSpec],
    request: &BudgetRequest,
    controlled_resume: bool,
) -> Result<BudgetGroupDecision, Error> {
    validate_group_specs(specs)?;
    let specs = specs.to_vec();
    let request = request.clone();
    let clock = store.clock.clone();
    store
        .transaction(move |tx| {
            let now = clock.now_ms();
            if let Some(lease) = &lease {
                check_lease(tx, lease, now)?;
            }
            let mut inputs = Vec::with_capacity(specs.len());
            for spec in specs {
                let key = spec.scope.key();
                inputs.push(GroupInput {
                    summary: summary(tx, &key)?,
                    operation: operation(tx, &key, &request.operation_id)?,
                    spec,
                });
            }
            let (decision, transitions) = plan_group(inputs, &request, controlled_resume, now)?;
            for (scope, steps) in transitions {
                for mut transition in steps {
                    if let Some(lease) = &lease {
                        track_claim(&mut transition, lease, now)?;
                    }
                    write(tx, &scope.key(), &request.operation_id, &transition)?;
                }
            }
            if let Some(lease) = &lease {
                check_lease(tx, lease, clock.now_ms())?;
            }
            Ok(decision)
        })
        .await
}
async fn has_live_capacity(
    store: &SqliteStore,
    lease: &Lease,
    scope: &BudgetScope,
) -> Result<bool, Error> {
    let lease = lease.clone();
    let clock = store.clock.clone();
    let key = scope.key();
    store
        .read_transaction(move |tx| {
            let now = clock.now_ms();
            check_lease(tx, &lease, now)?;
            let Some(root) = summary(tx, &key)? else {
                return Ok(false);
            };
            for id in root.tracked_claims {
                let op = operation(tx, &key, &id)?
                    .ok_or_else(|| invalid("tracked operation missing"))?;
                let Some(live) = op.liveness else {
                    continue;
                };
                if op.receipt.is_some() || !op.dispatched || live.until_ms <= now {
                    continue;
                }
                let active: bool = tx
                    .query_row(
                        concat!(
                            "SELECT EXISTS(SELECT 1 FROM agent_runtime_leases ",
                            "WHERE key=?1 AND owner=?2 AND fence=?3 AND expires_ms>?4)"
                        ),
                        params![
                            live.lease_key,
                            live.lease_owner,
                            live.lease_fence,
                            i64::try_from(now).map_err(db_error)?
                        ],
                        |r| r.get(0),
                    )
                    .map_err(db_error)?;
                if active {
                    return Ok(true);
                }
            }
            Ok(false)
        })
        .await
}
async fn refresh_capacity_liveness(
    store: &SqliteStore,
    lease: &Lease,
    reservations: &[BudgetReservation],
) -> Result<bool, Error> {
    validate_group_reservations(reservations)?;
    let reservations = reservations.to_vec();
    let lease = lease.clone();
    let clock = store.clock.clone();
    store
        .transaction(move |tx| {
            let now = clock.now_ms();
            check_lease(tx, &lease, now)?;
            let mut refreshed = false;
            for r in reservations {
                let key = r.scope.key();
                let root = summary(tx, &key)?.ok_or_else(|| invalid("budget root missing"))?;
                let op = operation(tx, &key, &r.request.operation_id)?
                    .ok_or_else(|| invalid("budget operation missing"))?;
                if let Some(t) = refresh_claim(root, op, &r, &lease, now)? {
                    write(tx, &key, &r.request.operation_id, &t)?;
                    refreshed = true;
                }
            }
            check_lease(tx, &lease, clock.now_ms())?;
            Ok(refreshed)
        })
        .await
}
async fn defer_model_group(
    store: &SqliteStore,
    lease: Option<Lease>,
    reservations: &[BudgetReservation],
    proof: &ModelDeferral,
) -> Result<Vec<BudgetSummary>, Error> {
    validate_deferral(reservations, proof)?;
    let reservations = reservations.to_vec();
    let proof = proof.clone();
    let clock = store.clock.clone();
    store
        .transaction(move |tx| {
            let now = clock.now_ms();
            if let Some(lease) = &lease {
                check_lease(tx, lease, now)?;
            }
            let mut result = Vec::with_capacity(reservations.len());
            for r in reservations {
                let key = r.scope.key();
                let transition = engine::defer_model(
                    summary(tx, &key)?.ok_or_else(|| invalid("budget root missing"))?,
                    operation(tx, &key, &r.request.operation_id)?
                        .ok_or_else(|| invalid("budget operation missing"))?,
                    &r,
                    &proof,
                    now,
                )?;
                write(tx, &key, &r.request.operation_id, &transition)?;
                result.push(transition.summary);
            }
            if let Some(lease) = &lease {
                check_lease(tx, lease, clock.now_ms())?;
            }
            Ok(result)
        })
        .await
}
async fn settle_group(
    store: &SqliteStore,
    lease: Option<Lease>,
    reservations: &[BudgetReservation],
    receipt: BudgetReceipt,
) -> Result<Vec<BudgetSummary>, Error> {
    validate_group_reservations(reservations)?;
    let reservations = reservations.to_vec();
    let clock = store.clock.clone();
    store
        .transaction(move |tx| {
            let now = clock.now_ms();
            if let Some(lease) = &lease {
                check_lease(tx, lease, now)?;
            }
            let mut result = Vec::with_capacity(reservations.len());
            for r in reservations {
                let key = r.scope.key();
                let transition = engine::settle(
                    summary(tx, &key)?.ok_or_else(|| invalid("budget root missing"))?,
                    operation(tx, &key, &r.request.operation_id)?
                        .ok_or_else(|| invalid("budget operation missing"))?,
                    &r,
                    receipt.clone(),
                    now,
                )?;
                write(tx, &key, &r.request.operation_id, &transition)?;
                result.push(transition.summary);
            }
            if let Some(lease) = &lease {
                check_lease(tx, lease, clock.now_ms())?;
            }
            Ok(result)
        })
        .await
}
async fn settle(
    store: &SqliteStore,
    lease: Option<Lease>,
    reservation: &BudgetReservation,
    receipt: BudgetReceipt,
) -> Result<BudgetSummary, Error> {
    let reservation = reservation.clone();
    let clock = store.clock.clone();
    store
        .transaction(move |tx| {
            let now = clock.now_ms();
            if let Some(lease) = lease {
                check_lease(tx, &lease, now)?;
            }
            let key = reservation.scope.key();
            let transition = engine::settle(
                summary(tx, &key)?.ok_or_else(|| invalid("budget root is missing"))?,
                operation(tx, &key, &reservation.request.operation_id)?
                    .ok_or_else(|| invalid("budget operation is missing"))?,
                &reservation,
                receipt,
                now,
            )?;
            write(tx, &key, &reservation.request.operation_id, &transition)?;
            Ok(transition.summary)
        })
        .await
}
async fn claim(
    store: &SqliteStore,
    lease: Option<Lease>,
    reservation: &BudgetReservation,
) -> Result<BudgetClaim, Error> {
    let reservation = reservation.clone();
    let clock = store.clock.clone();
    store
        .transaction(move |tx| {
            let now = clock.now_ms();
            if let Some(lease) = lease {
                check_lease(tx, &lease, now)?;
            }
            let key = reservation.scope.key();
            let (transition, claim) = engine::claim(
                summary(tx, &key)?.ok_or_else(|| invalid("budget root is missing"))?,
                operation(tx, &key, &reservation.request.operation_id)?
                    .ok_or_else(|| invalid("budget operation is missing"))?,
                &reservation,
                now,
            )?;
            write(tx, &key, &reservation.request.operation_id, &transition)?;
            Ok(claim)
        })
        .await
}
async fn events(
    store: &SqliteStore,
    lease: Option<Lease>,
    scope: &BudgetScope,
    after: u64,
    limit: usize,
) -> Result<Vec<BudgetEvent>, Error> {
    page_limit(limit)?;
    let key = scope.key();
    let clock = store.clock.clone();
    let after = i64::try_from(after).map_err(db_error)?;
    store.transaction(move |tx| {
        if let Some(lease) = lease { check_lease(tx, &lease, clock.now_ms())?; }
        let mut query = tx.prepare("SELECT id,payload FROM agent_runtime_budget_events WHERE root_key=?1 AND id>?2 ORDER BY id LIMIT ?3").map_err(db_error)?;
        query.query_map(params![key,after,limit], |row| Ok((row.get::<_,i64>(0)?, row.get::<_,String>(1)?))).map_err(db_error)?
            .map(|row| { let (id,payload) = row.map_err(db_error)?; let mut event: BudgetEvent = serde_json::from_str(&payload).map_err(db_error)?;
                event.cursor = u64::try_from(id).map_err(db_error)?; Ok(event) }).collect()
    }).await
}

#[async_trait::async_trait]
impl BudgetStore for SqliteStore {
    fn storage_identity(&self) -> Option<String> {
        Some(self.logical_identity().to_owned())
    }
    fn is_durable(&self) -> bool {
        true
    }
    async fn enroll(&self, spec: &BudgetSpec) -> Result<BudgetSummary, Error> {
        enroll(self, None, spec).await
    }
    async fn admit_group(
        &self,
        specs: &[BudgetSpec],
        request: &BudgetRequest,
        controlled_resume: bool,
    ) -> Result<BudgetGroupDecision, Error> {
        admit_group(self, None, specs, request, controlled_resume).await
    }
    fn supports_model_deferral(&self) -> bool {
        true
    }
    async fn defer_model_group(
        &self,
        reservations: &[BudgetReservation],
        proof: &ModelDeferral,
    ) -> Result<Vec<BudgetSummary>, Error> {
        defer_model_group(self, None, reservations, proof).await
    }
    async fn settle_group(
        &self,
        reservations: &[BudgetReservation],
        receipt: BudgetReceipt,
    ) -> Result<Vec<BudgetSummary>, Error> {
        settle_group(self, None, reservations, receipt).await
    }
    async fn claim(&self, reservation: &BudgetReservation) -> Result<BudgetClaim, Error> {
        claim(self, None, reservation).await
    }
    async fn inspect(&self, scope: &BudgetScope) -> Result<Option<BudgetSummary>, Error> {
        inspect(self, None, scope).await
    }
    async fn reserve(
        &self,
        spec: &BudgetSpec,
        request: &BudgetRequest,
    ) -> Result<BudgetDecision, Error> {
        reserve(self, None, spec, request).await
    }
    async fn settle(
        &self,
        reservation: &BudgetReservation,
        receipt: BudgetReceipt,
    ) -> Result<BudgetSummary, Error> {
        settle(self, None, reservation, receipt).await
    }
    async fn events(
        &self,
        scope: &BudgetScope,
        after: u64,
        limit: usize,
    ) -> Result<Vec<BudgetEvent>, Error> {
        events(self, None, scope, after, limit).await
    }
}
#[async_trait::async_trait]
impl BudgetStore for GuardedCheckpointer {
    fn tracks_capacity_liveness(&self) -> bool {
        true
    }
    async fn has_live_capacity(&self, scope: &BudgetScope) -> Result<bool, Error> {
        has_live_capacity(&self.store, &self.lease, scope).await
    }
    async fn refresh_capacity_liveness(
        &self,
        reservations: &[BudgetReservation],
    ) -> Result<bool, Error> {
        refresh_capacity_liveness(&self.store, &self.lease, reservations).await
    }
    fn storage_identity(&self) -> Option<String> {
        Some(self.store.logical_identity().to_owned())
    }
    fn is_durable(&self) -> bool {
        true
    }
    async fn enroll(&self, spec: &BudgetSpec) -> Result<BudgetSummary, Error> {
        enroll(&self.store, Some(self.lease.clone()), spec).await
    }
    async fn admit_group(
        &self,
        specs: &[BudgetSpec],
        request: &BudgetRequest,
        controlled_resume: bool,
    ) -> Result<BudgetGroupDecision, Error> {
        admit_group(
            &self.store,
            Some(self.lease.clone()),
            specs,
            request,
            controlled_resume,
        )
        .await
    }
    fn supports_model_deferral(&self) -> bool {
        true
    }
    async fn defer_model_group(
        &self,
        reservations: &[BudgetReservation],
        proof: &ModelDeferral,
    ) -> Result<Vec<BudgetSummary>, Error> {
        defer_model_group(&self.store, Some(self.lease.clone()), reservations, proof).await
    }
    async fn settle_group(
        &self,
        reservations: &[BudgetReservation],
        receipt: BudgetReceipt,
    ) -> Result<Vec<BudgetSummary>, Error> {
        settle_group(&self.store, Some(self.lease.clone()), reservations, receipt).await
    }
    async fn claim(&self, reservation: &BudgetReservation) -> Result<BudgetClaim, Error> {
        claim(&self.store, Some(self.lease.clone()), reservation).await
    }
    async fn inspect(&self, scope: &BudgetScope) -> Result<Option<BudgetSummary>, Error> {
        inspect(&self.store, Some(self.lease.clone()), scope).await
    }
    async fn reserve(
        &self,
        spec: &BudgetSpec,
        request: &BudgetRequest,
    ) -> Result<BudgetDecision, Error> {
        reserve(&self.store, Some(self.lease.clone()), spec, request).await
    }
    async fn settle(
        &self,
        reservation: &BudgetReservation,
        receipt: BudgetReceipt,
    ) -> Result<BudgetSummary, Error> {
        settle(&self.store, Some(self.lease.clone()), reservation, receipt).await
    }
    async fn events(
        &self,
        scope: &BudgetScope,
        after: u64,
        limit: usize,
    ) -> Result<Vec<BudgetEvent>, Error> {
        events(&self.store, Some(self.lease.clone()), scope, after, limit).await
    }
}

/// Native job termination proves only the logical background child ended.
/// Retain any separately unresolved provider or tool operation unchanged.
pub(crate) fn settle_background_job(
    tx: &Transaction<'_>,
    submission: &crate::runtime_contract::ProgramSubmission,
    status: crate::runtime_contract::JobStatus,
    now: u64,
) -> Result<(), Error> {
    let Some((request, receipt)) = super::background_terminal_request(submission, status)? else {
        return Ok(());
    };
    let root = submission
        .resource_root_run_id()
        .ok_or_else(|| invalid("background resource root missing"))?;
    let mut query = tx
        .prepare(concat!(
            "SELECT r.key FROM agent_runtime_budget_roots r ",
            "WHERE json_extract(r.key,'$.root_run_id')=?1 AND EXISTS(",
            "SELECT 1 FROM agent_runtime_budget_operations o ",
            "WHERE o.root_key=r.key AND o.operation_key=?2) LIMIT 257"
        ))
        .map_err(db_error)?;
    let rows = query
        .query_map(params![root, request.operation_id], |r| {
            r.get::<_, String>(0)
        })
        .map_err(db_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_error)?;
    if rows.len() > 256 {
        return Err(invalid("background claim authority capacity exceeded"));
    }
    for key in rows {
        let scope: BudgetScope = serde_json::from_str(&key).map_err(db_error)?;
        if scope.root_run_id != root || scope.key() != key {
            return Err(invalid("background claim root identity changed"));
        }
        let summary =
            summary(tx, &key)?.ok_or_else(|| invalid("background budget root missing"))?;
        if summary.spec.scope != scope {
            return Err(invalid("background budget root changed"));
        }
        let op = operation(tx, &key, &request.operation_id)?
            .ok_or_else(|| invalid("background claim missing"))?;
        let transition = settle_background_transition(summary, op, &request, &receipt, now)?;
        write(tx, &key, &request.operation_id, &transition)?;
    }
    Ok(())
}

pub(crate) fn settle_cancelled_task(
    tx: &Transaction<'_>,
    root_id: &str,
    proof: &ModelReconciliation,
    group: &str,
    group_receipt: crate::composition::ChildGroupReceipt,
    now: u64,
) -> Result<(), Error> {
    let ticket = &proof.ticket;
    let id = &ticket.request.operation_id;
    let model = if ticket.request.generation == 0 {
        serde_json::to_string(&(id, ticket.attempt))
    } else {
        serde_json::to_string(&(id, ticket.attempt, ticket.request.generation))
    }
    .map_err(db_error)?;
    for (id, is_model) in [(model.as_str(), true), (group, false)] {
        let mut query = tx
            .prepare(
                "SELECT o.root_key FROM agent_runtime_budget_operations o
            JOIN agent_runtime_budget_roots b ON b.key=o.root_key
            WHERE json_extract(b.key,'$.root_run_id')=?1 AND o.operation_key=?2",
            )
            .map_err(db_error)?;
        let keys = query
            .query_map(params![root_id, id], |row| row.get::<_, String>(0))
            .map_err(db_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_error)?;
        if keys.is_empty() && is_model {
            return Err(invalid("cancelled attached task lost its budget claim"));
        }
        for key in keys {
            let op = operation(tx, &key, id)?.ok_or_else(|| invalid("missing budget operation"))?;
            let root = summary(tx, &key)?.ok_or_else(|| invalid("missing budget root"))?;
            if let Some(transition) =
                engine::cancelled_task_transition(root, op, proof, &group_receipt, is_model, now)?
            {
                write(tx, &key, id, &transition)?;
            }
        }
    }
    Ok(())
}
