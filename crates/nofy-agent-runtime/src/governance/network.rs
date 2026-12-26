//! Native PostgreSQL/MySQL budget transactions. The shared pure budget engine
//! computes transitions; the network adapter serializes each original floor
//! with a row lock and writes summary, reservation, and committed event together.
use super::{engine::*, *};
use crate::{
    lease::Lease,
    network_storage::{
        NativeTransaction, NetworkFencedState, NetworkRuntimeCore, db_error, decode, digest_key,
        encode,
    },
};
use sqlx::Row;

struct LockedRoot {
    summary: BudgetSummary,
    cursor: i64,
}
async fn locked_root(
    core: &NetworkRuntimeCore,
    tx: &mut NativeTransaction<'_>,
    scope: &BudgetScope,
) -> Result<Option<LockedRoot>, Error> {
    let stmt = core.query(
        concat!(
            "SELECT original_key,payload,event_cursor FROM ",
            "nofy_runtime_budget_roots_v1 WHERE key_hash=$1 FOR ",
            "UPDATE",
        ),
        concat!(
            "SELECT original_key,payload,event_cursor FROM ",
            "nofy_runtime_budget_roots_v1 WHERE key_hash=? FOR UPDATE",
        ),
    );
    let key = scope.key();
    let row = sqlx::query(stmt)
        .bind(digest_key(&key))
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_error)?;
    row.map(|row| {
        let original: String = row.try_get("original_key").map_err(db_error)?;
        let summary: BudgetSummary =
            decode(&row.try_get::<String, _>("payload").map_err(db_error)?)?;
        let cursor: i64 = row.try_get("event_cursor").map_err(db_error)?;
        if original != key
            || &summary.spec.scope != scope
            || !matches!(summary.version, 1 | 2)
            || cursor < 0
        {
            return Err(invalid("budget root identity or cursor changed"));
        }
        Ok(LockedRoot { summary, cursor })
    })
    .transpose()
}

async fn create_or_lock(
    core: &NetworkRuntimeCore,
    tx: &mut NativeTransaction<'_>,
    spec: &BudgetSpec,
) -> Result<LockedRoot, Error> {
    let now = core.now(tx).await? as u64;
    // The row is valid immediately, never a committed placeholder.
    let first = engine::enroll(spec, None, now)?;
    let key = spec.scope.key();
    let insert = core.query(
        concat!(
            "INSERT INTO nofy_runtime_budget_roots_v1(key_hash,origin",
            "al_key,payload,event_cursor) VALUES($1,$2,$3,0) ON ",
            "CONFLICT(key_hash) DO NOTHING",
        ),
        concat!(
            "INSERT INTO nofy_runtime_budget_roots_v1(key_hash,origin",
            "al_key,payload,event_cursor) VALUES(?,?,?,0) ON ",
            "DUPLICATE KEY UPDATE key_hash=key_hash",
        ),
    );
    sqlx::query(insert)
        .bind(digest_key(&key))
        .bind(key)
        .bind(encode(&first)?)
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
    locked_root(core, tx, &spec.scope)
        .await?
        .ok_or_else(|| invalid("budget root is missing"))
}

async fn operation(
    core: &NetworkRuntimeCore,
    tx: &mut NativeTransaction<'_>,
    scope: &BudgetScope,
    id: &str,
) -> Result<Option<Operation>, Error> {
    let stmt = core.query(
        concat!(
            "SELECT original_id,payload FROM ",
            "nofy_runtime_budget_operations_v1 WHERE root_hash=$1 ",
            "AND operation_hash=$2",
        ),
        concat!(
            "SELECT original_id,payload FROM ",
            "nofy_runtime_budget_operations_v1 WHERE root_hash=? AND ",
            "operation_hash=?",
        ),
    );
    let row = sqlx::query(stmt)
        .bind(digest_key(&scope.key()))
        .bind(digest_key(id))
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_error)?;
    row.map(|row| {
        let original: String = row.try_get("original_id").map_err(db_error)?;
        let op: Operation = decode(&row.try_get::<String, _>("payload").map_err(db_error)?)?;
        if original != id || op.request.operation_id != id {
            return Err(invalid("budget operation identity changed"));
        }
        Ok(op)
    })
    .transpose()
}

async fn write_transition(
    core: &NetworkRuntimeCore,
    tx: &mut NativeTransaction<'_>,
    scope: &BudgetScope,
    id: &str,
    cursor: i64,
    transition: &Transition,
) -> Result<(), Error> {
    if &transition.summary.spec.scope != scope {
        return Err(invalid("budget root transition changed scope"));
    }
    let hash = digest_key(&scope.key());
    let next = if transition.event.is_some() {
        cursor
            .checked_add(1)
            .ok_or_else(|| invalid("budget event cursor exhausted"))?
    } else {
        cursor
    };
    let update = core.query(
        concat!(
            "UPDATE nofy_runtime_budget_roots_v1 SET ",
            "payload=$1,event_cursor=$2 WHERE key_hash=$3",
        ),
        concat!(
            "UPDATE nofy_runtime_budget_roots_v1 SET ",
            "payload=?,event_cursor=? WHERE key_hash=?",
        ),
    );
    // Root was already locked and verified. A replay can legitimately be a
    // no-op (MySQL reports zero affected rows); no new event is manufactured.
    sqlx::query(update)
        .bind(encode(&transition.summary)?)
        .bind(next)
        .bind(&hash)
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
    if let Some(op) = &transition.operation {
        if op.request.operation_id != id {
            return Err(invalid("budget operation transition changed ID"));
        }
        let stmt = core.query(
            concat!(
                "INSERT INTO nofy_runtime_budget_operations_v1(root_hash,",
                "operation_hash,original_id,payload) VALUES($1,$2,$3,$4) ",
                "ON CONFLICT(root_hash,operation_hash) DO UPDATE SET ",
                "payload=excluded.payload",
            ),
            concat!(
                "INSERT INTO nofy_runtime_budget_operations_v1(root_hash,",
                "operation_hash,original_id,payload) VALUES(?,?,?,?) AS ",
                "incoming ON DUPLICATE KEY UPDATE ",
                "payload=incoming.payload",
            ),
        );
        sqlx::query(stmt)
            .bind(&hash)
            .bind(digest_key(id))
            .bind(id)
            .bind(encode(op)?)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
    }
    if let Some(event) = &transition.event {
        let mut event = event.clone();
        event.cursor =
            u64::try_from(next).map_err(|_| invalid("budget event cursor out of range"))?;
        let stmt = core.query(
            concat!(
                "INSERT INTO nofy_runtime_budget_events_v1(root_hash,even",
                "t_seq,payload) VALUES($1,$2,$3)",
            ),
            concat!(
                "INSERT INTO nofy_runtime_budget_events_v1(root_hash,even",
                "t_seq,payload) VALUES(?,?,?)",
            ),
        );
        sqlx::query(stmt)
            .bind(&hash)
            .bind(next)
            .bind(encode(&event)?)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
    }
    Ok(())
}

async fn begin<'a>(
    core: &'a NetworkRuntimeCore,
    proof: Option<&Lease>,
) -> Result<NativeTransaction<'a>, Error> {
    let mut tx = core.begin().await?;
    if let Some(proof) = proof {
        core.check_lease(&mut tx, proof).await?;
    }
    Ok(tx)
}
async fn finish(
    core: &NetworkRuntimeCore,
    mut tx: NativeTransaction<'_>,
    proof: Option<&Lease>,
) -> Result<(), Error> {
    if let Some(proof) = proof {
        core.check_lease(&mut tx, proof).await?;
    }
    tx.commit().await
}

async fn enroll(
    core: &NetworkRuntimeCore,
    proof: Option<&Lease>,
    spec: &BudgetSpec,
) -> Result<BudgetSummary, Error> {
    let mut tx = begin(core, proof).await?;
    let root = create_or_lock(core, &mut tx, spec).await?;
    let now = core.now(&mut tx).await? as u64;
    let summary = engine::enroll(spec, Some(root.summary), now)?;
    let stmt = core.query(
        "UPDATE nofy_runtime_budget_roots_v1 SET payload=$1 WHERE key_hash=$2",
        "UPDATE nofy_runtime_budget_roots_v1 SET payload=? WHERE key_hash=?",
    );
    sqlx::query(stmt)
        .bind(encode(&summary)?)
        .bind(digest_key(&spec.scope.key()))
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
    finish(core, tx, proof).await?;
    Ok(summary)
}
async fn inspect(
    core: &NetworkRuntimeCore,
    proof: Option<&Lease>,
    scope: &BudgetScope,
) -> Result<Option<BudgetSummary>, Error> {
    let mut tx = begin(core, proof).await?;
    let root = locked_root(core, &mut tx, scope).await?;
    finish(core, tx, proof).await?;
    Ok(root.map(|r| r.summary))
}
async fn reserve(
    core: &NetworkRuntimeCore,
    proof: Option<&Lease>,
    spec: &BudgetSpec,
    request: &BudgetRequest,
) -> Result<BudgetDecision, Error> {
    let mut tx = begin(core, proof).await?;
    let root = create_or_lock(core, &mut tx, spec).await?;
    let op = operation(core, &mut tx, &spec.scope, &request.operation_id).await?;
    let now = core.now(&mut tx).await? as u64;
    let transition = engine::reserve(spec, Some(root.summary), op, request, now)?;
    write_transition(
        core,
        &mut tx,
        &spec.scope,
        &request.operation_id,
        root.cursor,
        &transition,
    )
    .await?;
    let decision = transition
        .decision
        .ok_or_else(|| invalid("missing budget admission"))?;
    finish(core, tx, proof).await?;
    Ok(decision)
}
async fn claim(
    core: &NetworkRuntimeCore,
    proof: Option<&Lease>,
    reservation: &BudgetReservation,
) -> Result<BudgetClaim, Error> {
    let mut tx = begin(core, proof).await?;
    let root = locked_root(core, &mut tx, reservation.scope())
        .await?
        .ok_or_else(|| invalid("budget root is missing"))?;
    let op = operation(
        core,
        &mut tx,
        reservation.scope(),
        &reservation.request().operation_id,
    )
    .await?
    .ok_or_else(|| invalid("budget operation is missing"))?;
    let now = core.now(&mut tx).await? as u64;
    let (transition, claim) = engine::claim(root.summary, op, reservation, now)?;
    write_transition(
        core,
        &mut tx,
        reservation.scope(),
        &reservation.request().operation_id,
        root.cursor,
        &transition,
    )
    .await?;
    finish(core, tx, proof).await?;
    Ok(claim)
}
async fn admit_group(
    core: &NetworkRuntimeCore,
    proof: Option<&Lease>,
    specs: &[BudgetSpec],
    request: &BudgetRequest,
    controlled_resume: bool,
) -> Result<BudgetGroupDecision, Error> {
    validate_group_specs(specs)?;
    let mut tx = begin(core, proof).await?;
    let mut cursors = std::collections::BTreeMap::new();
    let mut inputs = Vec::with_capacity(specs.len());
    // Lock all floors in the same canonical order used by settlement/recovery.
    for spec in specs {
        let root = create_or_lock(core, &mut tx, spec).await?;
        let op = operation(core, &mut tx, &spec.scope, &request.operation_id).await?;
        cursors.insert(spec.scope.clone(), root.cursor);
        inputs.push(GroupInput {
            spec: spec.clone(),
            summary: Some(root.summary),
            operation: op,
        });
    }
    let now = core.now(&mut tx).await? as u64;
    let (decision, transitions) = plan_group(inputs, request, controlled_resume, now)?;
    for (scope, steps) in transitions {
        let mut cursor = *cursors
            .get(&scope)
            .ok_or_else(|| invalid("budget group cursor missing"))?;
        for mut transition in steps {
            if let Some(proof) = proof {
                track_claim(&mut transition, proof, now)?;
            }
            write_transition(
                core,
                &mut tx,
                &scope,
                &request.operation_id,
                cursor,
                &transition,
            )
            .await?;
            if transition.event.is_some() {
                cursor = cursor
                    .checked_add(1)
                    .ok_or_else(|| invalid("budget cursor exhausted"))?;
            }
        }
    }
    finish(core, tx, proof).await?;
    Ok(decision)
}
async fn has_live_capacity(
    core: &NetworkRuntimeCore,
    proof: &Lease,
    scope: &BudgetScope,
) -> Result<bool, Error> {
    let mut tx = begin(core, Some(proof)).await?;
    let root = locked_root(core, &mut tx, scope).await?;
    let now = core.now(&mut tx).await?;
    let mut active = false;
    if let Some(root) = root {
        for id in root.summary.tracked_claims {
            let op = operation(core, &mut tx, scope, &id)
                .await?
                .ok_or_else(|| invalid("tracked operation missing"))?;
            let Some(live) = op.liveness else {
                continue;
            };
            if op.receipt.is_some() || !op.dispatched || live.until_ms <= now as u64 {
                continue;
            }
            // Advisory read: never lock another worker's lease while the
            // shared budget root is locked.
            let stmt = core.query(
                concat!(
                    "SELECT original_key,owner,fence,expires_ms ",
                    "FROM nofy_runtime_leases_v1 WHERE key_hash=$1"
                ),
                concat!(
                    "SELECT original_key,owner,fence,expires_ms ",
                    "FROM nofy_runtime_leases_v1 WHERE key_hash=?"
                ),
            );
            if let Some(row) = sqlx::query(stmt)
                .bind(digest_key(&live.lease_key))
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_error)?
                && row.try_get::<String, _>("original_key").map_err(db_error)? == live.lease_key
                && row.try_get::<String, _>("owner").map_err(db_error)? == live.lease_owner
                && row.try_get::<i64, _>("fence").map_err(db_error)? == live.lease_fence
                && row.try_get::<i64, _>("expires_ms").map_err(db_error)? > now
            {
                active = true;
                break;
            }
        }
    }
    finish(core, tx, Some(proof)).await?;
    Ok(active)
}
async fn refresh_capacity_liveness(
    core: &NetworkRuntimeCore,
    proof: &Lease,
    reservations: &[BudgetReservation],
) -> Result<bool, Error> {
    validate_group_reservations(reservations)?;
    let mut tx = begin(core, Some(proof)).await?;
    let now = core.now(&mut tx).await? as u64;
    let mut refreshed = false;
    for r in reservations {
        let root = locked_root(core, &mut tx, r.scope())
            .await?
            .ok_or_else(|| invalid("budget root missing"))?;
        let op = operation(core, &mut tx, r.scope(), &r.request().operation_id)
            .await?
            .ok_or_else(|| invalid("budget operation missing"))?;
        if let Some(t) = refresh_claim(root.summary, op, r, proof, now)? {
            write_transition(
                core,
                &mut tx,
                r.scope(),
                &r.request().operation_id,
                root.cursor,
                &t,
            )
            .await?;
            refreshed = true;
        }
    }
    finish(core, tx, Some(proof)).await?;
    Ok(refreshed)
}
async fn defer_model_group(
    core: &NetworkRuntimeCore,
    lease: Option<&Lease>,
    reservations: &[BudgetReservation],
    proof: &ModelDeferral,
) -> Result<Vec<BudgetSummary>, Error> {
    validate_deferral(reservations, proof)?;
    let mut tx = begin(core, lease).await?;
    let now = core.now(&mut tx).await? as u64;
    let mut result = Vec::with_capacity(reservations.len());
    for r in reservations {
        let root = locked_root(core, &mut tx, r.scope())
            .await?
            .ok_or_else(|| invalid("budget root missing"))?;
        let op = operation(core, &mut tx, r.scope(), &r.request().operation_id)
            .await?
            .ok_or_else(|| invalid("budget operation missing"))?;
        let transition = engine::defer_model(root.summary, op, r, proof, now)?;
        write_transition(
            core,
            &mut tx,
            r.scope(),
            &r.request().operation_id,
            root.cursor,
            &transition,
        )
        .await?;
        result.push(transition.summary);
    }
    finish(core, tx, lease).await?;
    Ok(result)
}
async fn settle_group(
    core: &NetworkRuntimeCore,
    proof: Option<&Lease>,
    reservations: &[BudgetReservation],
    receipt: BudgetReceipt,
) -> Result<Vec<BudgetSummary>, Error> {
    validate_group_reservations(reservations)?;
    let mut tx = begin(core, proof).await?;
    let now = core.now(&mut tx).await? as u64;
    let mut result = Vec::with_capacity(reservations.len());
    for r in reservations {
        let root = locked_root(core, &mut tx, r.scope())
            .await?
            .ok_or_else(|| invalid("budget root missing"))?;
        let op = operation(core, &mut tx, r.scope(), &r.request().operation_id)
            .await?
            .ok_or_else(|| invalid("budget operation missing"))?;
        let t = engine::settle(root.summary, op, r, receipt.clone(), now)?;
        write_transition(
            core,
            &mut tx,
            r.scope(),
            &r.request().operation_id,
            root.cursor,
            &t,
        )
        .await?;
        result.push(t.summary);
    }
    finish(core, tx, proof).await?;
    Ok(result)
}
async fn settle(
    core: &NetworkRuntimeCore,
    proof: Option<&Lease>,
    reservation: &BudgetReservation,
    receipt: BudgetReceipt,
) -> Result<BudgetSummary, Error> {
    let mut tx = begin(core, proof).await?;
    let root = locked_root(core, &mut tx, reservation.scope())
        .await?
        .ok_or_else(|| invalid("budget root is missing"))?;
    let op = operation(
        core,
        &mut tx,
        reservation.scope(),
        &reservation.request().operation_id,
    )
    .await?
    .ok_or_else(|| invalid("budget operation is missing"))?;
    let now = core.now(&mut tx).await? as u64;
    let transition = engine::settle(root.summary, op, reservation, receipt, now)?;
    write_transition(
        core,
        &mut tx,
        reservation.scope(),
        &reservation.request().operation_id,
        root.cursor,
        &transition,
    )
    .await?;
    finish(core, tx, proof).await?;
    Ok(transition.summary)
}
async fn events(
    core: &NetworkRuntimeCore,
    proof: Option<&Lease>,
    scope: &BudgetScope,
    after: u64,
    limit: usize,
) -> Result<Vec<BudgetEvent>, Error> {
    page_limit(limit)?;
    let after = i64::try_from(after).map_err(|_| invalid("budget event cursor out of range"))?;
    let limit = i64::try_from(limit).map_err(|_| invalid("budget event limit out of range"))?;
    let mut tx = begin(core, proof).await?;
    let root = locked_root(core, &mut tx, scope).await?;
    let stmt = core.query(
        concat!(
            "SELECT event_seq,payload FROM ",
            "nofy_runtime_budget_events_v1 WHERE root_hash=$1 AND ",
            "event_seq>$2 ORDER BY event_seq LIMIT $3",
        ),
        concat!(
            "SELECT event_seq,payload FROM ",
            "nofy_runtime_budget_events_v1 WHERE root_hash=? AND ",
            "event_seq>? ORDER BY event_seq LIMIT ?",
        ),
    );
    let rows = sqlx::query(stmt)
        .bind(digest_key(&scope.key()))
        .bind(after)
        .bind(limit)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_error)?;
    let mut result = Vec::with_capacity(rows.len());
    let mut previous = after;
    for row in rows {
        let cursor: i64 = row.try_get("event_seq").map_err(db_error)?;
        let event: BudgetEvent = decode(&row.try_get::<String, _>("payload").map_err(db_error)?)?;
        if cursor <= previous
            || root.as_ref().is_none_or(|r| cursor > r.cursor)
            || i64::try_from(event.cursor).ok() != Some(cursor)
        {
            return Err(invalid("budget event cursor changed"));
        }
        previous = cursor;
        result.push(event);
    }
    finish(core, tx, proof).await?;
    Ok(result)
}

#[async_trait::async_trait]
impl BudgetStore for NetworkRuntimeCore {
    fn storage_identity(&self) -> Option<String> {
        Some(self.authority_identity().into())
    }
    fn is_durable(&self) -> bool {
        true
    }
    async fn enroll(&self, spec: &BudgetSpec) -> Result<BudgetSummary, Error> {
        enroll(self, None, spec).await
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
impl BudgetStore for NetworkFencedState {
    fn tracks_capacity_liveness(&self) -> bool {
        true
    }
    async fn has_live_capacity(&self, scope: &BudgetScope) -> Result<bool, Error> {
        has_live_capacity(&self.core, &self.proof, scope).await
    }
    async fn refresh_capacity_liveness(
        &self,
        reservations: &[BudgetReservation],
    ) -> Result<bool, Error> {
        refresh_capacity_liveness(&self.core, &self.proof, reservations).await
    }
    fn storage_identity(&self) -> Option<String> {
        Some(self.core.authority_identity().into())
    }
    fn is_durable(&self) -> bool {
        true
    }
    async fn enroll(&self, spec: &BudgetSpec) -> Result<BudgetSummary, Error> {
        enroll(&self.core, Some(&self.proof), spec).await
    }
    async fn inspect(&self, scope: &BudgetScope) -> Result<Option<BudgetSummary>, Error> {
        inspect(&self.core, Some(&self.proof), scope).await
    }
    async fn reserve(
        &self,
        spec: &BudgetSpec,
        request: &BudgetRequest,
    ) -> Result<BudgetDecision, Error> {
        reserve(&self.core, Some(&self.proof), spec, request).await
    }
    async fn admit_group(
        &self,
        specs: &[BudgetSpec],
        request: &BudgetRequest,
        controlled_resume: bool,
    ) -> Result<BudgetGroupDecision, Error> {
        admit_group(
            &self.core,
            Some(&self.proof),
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
        defer_model_group(&self.core, Some(&self.proof), reservations, proof).await
    }
    async fn settle_group(
        &self,
        reservations: &[BudgetReservation],
        receipt: BudgetReceipt,
    ) -> Result<Vec<BudgetSummary>, Error> {
        settle_group(&self.core, Some(&self.proof), reservations, receipt).await
    }
    async fn claim(&self, reservation: &BudgetReservation) -> Result<BudgetClaim, Error> {
        claim(&self.core, Some(&self.proof), reservation).await
    }
    async fn settle(
        &self,
        reservation: &BudgetReservation,
        receipt: BudgetReceipt,
    ) -> Result<BudgetSummary, Error> {
        settle(&self.core, Some(&self.proof), reservation, receipt).await
    }
    async fn events(
        &self,
        scope: &BudgetScope,
        after: u64,
        limit: usize,
    ) -> Result<Vec<BudgetEvent>, Error> {
        events(&self.core, Some(&self.proof), scope, after, limit).await
    }
}

/// The original root floor and amendment event share the enclosing managed
/// action transaction. A caller must provide the native transaction, not open
/// an independent ledger connection for each floor.
pub(crate) async fn amend_in_tx(
    core: &NetworkRuntimeCore,
    tx: &mut NativeTransaction<'_>,
    scope: &BudgetScope,
    ceilings: &BudgetLimits,
    requested: &BudgetLimits,
    command: &str,
    now: u64,
) -> Result<(), Error> {
    let root = locked_root(core, tx, scope)
        .await?
        .ok_or_else(|| invalid("budget ledger is missing"))?;
    let limits = super::merge_amended_limits(&root.summary.spec.limits, requested, ceilings)?;
    let stmt = core.query(
        concat!(
            "SELECT COUNT(*) FROM nofy_runtime_budget_events_v1 ",
            "WHERE root_hash=$1 AND ",
            "(payload::jsonb->>'kind')='limits_amended' AND ",
            "(payload::jsonb->>'operation_id')=$2",
        ),
        concat!(
            "SELECT COUNT(*) FROM nofy_runtime_budget_events_v1 ",
            "WHERE root_hash=? AND ",
            "JSON_UNQUOTE(JSON_EXTRACT(payload,'$.kind'))='limits_ame",
            "nded' AND BINARY JSON_UNQUOTE(JSON_EXTRACT(payload,'$.op",
            "eration_id'))=BINARY ?",
        ),
    );
    let already: i64 = sqlx::query_scalar(stmt)
        .bind(digest_key(&scope.key()))
        .bind(command)
        .fetch_one(&mut **tx)
        .await
        .map_err(db_error)?;
    if already > 0 {
        if root.summary.spec.limits != limits {
            return Err(invalid(
                "budget amendment command ID reused with different limits",
            ));
        }
        return Ok(());
    }
    let before = root.summary.spec.clone();
    let transition = engine::amend(root.summary, &before, &limits, command, now)?;
    write_transition(core, tx, scope, command, root.cursor, &transition).await
}

/// Locate both original model and group claims, then take floor locks in one
/// deterministic order. All floors plus the outer child-control state are
/// committed by the caller's native transaction.
/// Atomic logical child closure beside the native terminal job receipt.
pub(crate) async fn settle_background_job(
    core: &NetworkRuntimeCore,
    tx: &mut NativeTransaction<'_>,
    submission: &crate::runtime_contract::ProgramSubmission,
    status: crate::runtime_contract::JobStatus,
) -> Result<(), Error> {
    let Some((request, receipt)) = super::background_terminal_request(submission, status)? else {
        return Ok(());
    };
    let root = submission
        .resource_root_run_id()
        .ok_or_else(|| invalid("background resource root missing"))?;
    let stmt = core.query(
        concat!(
            "SELECT r.original_key FROM nofy_runtime_budget_roots_v1 r ",
            "WHERE (r.original_key::jsonb->>'root_run_id')=$1 ",
            "AND EXISTS(SELECT 1 FROM nofy_runtime_budget_operations_v1 o ",
            "WHERE o.root_hash=r.key_hash AND o.operation_hash=$2) LIMIT 257"
        ),
        concat!(
            "SELECT r.original_key FROM nofy_runtime_budget_roots_v1 r ",
            "WHERE JSON_UNQUOTE(JSON_EXTRACT(r.original_key,'$.root_run_id'))=? ",
            "AND EXISTS(SELECT 1 FROM nofy_runtime_budget_operations_v1 o ",
            "WHERE o.root_hash=r.key_hash AND o.operation_hash=?) LIMIT 257"
        ),
    );
    let rows = sqlx::query_scalar::<_, String>(stmt)
        .bind(root)
        .bind(digest_key(&request.operation_id))
        .fetch_all(&mut **tx)
        .await
        .map_err(db_error)?;
    if rows.len() > 256 {
        return Err(invalid("background claim authority capacity exceeded"));
    }
    let mut scopes = std::collections::BTreeSet::new();
    for key in rows {
        let scope: BudgetScope = decode(&key)?;
        if scope.root_run_id != root || scope.key() != key || !scopes.insert(scope) {
            return Err(invalid("background claim root identity changed"));
        }
    }
    let now = core.now(tx).await? as u64;
    for scope in scopes {
        let root = locked_root(core, tx, &scope)
            .await?
            .ok_or_else(|| invalid("background budget root missing"))?;
        let op = operation(core, tx, &scope, &request.operation_id)
            .await?
            .ok_or_else(|| invalid("background claim missing"))?;
        let t = settle_background_transition(root.summary, op, &request, &receipt, now)?;
        write_transition(core, tx, &scope, &request.operation_id, root.cursor, &t).await?;
    }
    Ok(())
}

pub(crate) async fn settle_cancelled_task_in_tx(
    core: &NetworkRuntimeCore,
    tx: &mut NativeTransaction<'_>,
    root_id: &str,
    proof: &ModelReconciliation,
    group: &str,
    group_receipt: &crate::composition::ChildGroupReceipt,
    now: u64,
) -> Result<(), Error> {
    let ticket = &proof.ticket;
    let model = if ticket.request.generation == 0 {
        serde_json::to_string(&(&ticket.request.operation_id, ticket.attempt))
    } else {
        serde_json::to_string(&(
            &ticket.request.operation_id,
            ticket.attempt,
            ticket.request.generation,
        ))
    }
    .map_err(|_| invalid("cancelled model operation encoding"))?;
    if model == group {
        return Err(invalid("cancelled model and child operation IDs collide"));
    }
    let stmt = core.query(
        concat!(
            "SELECT b.original_key,o.original_id,o.operation_hash ",
            "FROM nofy_runtime_budget_operations_v1 o JOIN ",
            "nofy_runtime_budget_roots_v1 b ON ",
            "b.key_hash=o.root_hash WHERE ",
            "(b.original_key::jsonb->>'root_run_id')=$1 AND ",
            "o.operation_hash IN($2,$3) LIMIT 8193",
        ),
        concat!(
            "SELECT b.original_key,o.original_id,o.operation_hash ",
            "FROM nofy_runtime_budget_operations_v1 o JOIN ",
            "nofy_runtime_budget_roots_v1 b ON ",
            "b.key_hash=o.root_hash WHERE BINARY ",
            "JSON_UNQUOTE(JSON_EXTRACT(b.original_key,'$.root_run_id'",
            "))=BINARY ? AND o.operation_hash IN(?,?) LIMIT 8193",
        ),
    );
    let rows = sqlx::query(stmt)
        .bind(root_id)
        .bind(digest_key(&model))
        .bind(digest_key(group))
        .fetch_all(&mut **tx)
        .await
        .map_err(db_error)?;
    if rows.len() > 8192 {
        return Err(invalid("cancelled task claim page exceeds capacity"));
    }
    let mut claimed = std::collections::BTreeMap::<BudgetScope, Vec<(String, bool)>>::new();
    let mut models = 0usize;
    for row in rows {
        let key: String = row.try_get("original_key").map_err(db_error)?;
        let scope: BudgetScope = decode(&key)?;
        let id: String = row.try_get("original_id").map_err(db_error)?;
        let h: String = row.try_get("operation_hash").map_err(db_error)?;
        if scope.root_run_id != root_id
            || scope.key() != key
            || digest_key(&id) != h
            || id != model && id != group
        {
            return Err(invalid("cancelled task budget identity changed"));
        }
        let is_model = id == model;
        models += usize::from(is_model);
        claimed.entry(scope).or_default().push((id, is_model));
    }
    if models == 0 {
        return Err(invalid("cancelled attached task lost its budget claim"));
    }
    for (scope, mut ops) in claimed {
        // Preserve model-before-group ordering inside each original floor.
        ops.sort_by_key(|x| !x.1);
        for (id, is_model) in ops {
            let floor = locked_root(core, tx, &scope)
                .await?
                .ok_or_else(|| invalid("missing budget root"))?;
            let op = operation(core, tx, &scope, &id)
                .await?
                .ok_or_else(|| invalid("missing budget operation"))?;
            if let Some(transition) = engine::cancelled_task_transition(
                floor.summary,
                op,
                proof,
                group_receipt,
                is_model,
                now,
            )? {
                write_transition(core, tx, &scope, &id, floor.cursor, &transition).await?;
            }
        }
    }
    Ok(())
}

/// Exact budget reservations for one Hook primitive. All original floor
/// locks are acquired in canonical scope order before observing or settling.
pub(crate) async fn inspect_primitive_in_tx(
    core: &NetworkRuntimeCore,
    tx: &mut NativeTransaction<'_>,
    scopes: &[BudgetScope],
    id: &str,
    fingerprint: &str,
) -> Result<PrimitiveState, Error> {
    if scopes.len() > 256 {
        return Err(invalid("Hook primitive floor capacity exceeded"));
    }
    let mut ordered = scopes.to_vec();
    ordered.sort();
    ordered.dedup();
    let mut operations = Vec::with_capacity(ordered.len());
    for scope in &ordered {
        locked_root(core, tx, scope)
            .await?
            .ok_or_else(|| invalid("Hook original budget missing"))?;
        operations.push(operation(core, tx, scope, id).await?);
    }
    engine::inspect_primitive_operations(&operations, id, fingerprint)
}
#[allow(clippy::too_many_arguments)]
pub(crate) async fn settle_primitive_in_tx(
    core: &NetworkRuntimeCore,
    tx: &mut NativeTransaction<'_>,
    scopes: &[BudgetScope],
    id: &str,
    fingerprint: &str,
    receipt: &BudgetReceipt,
    operator: bool,
    now: u64,
) -> Result<(), Error> {
    let observed = inspect_primitive_in_tx(core, tx, scopes, id, fingerprint).await?;
    engine::authorize_primitive_settlement(observed, scopes.is_empty(), receipt, operator)?;
    let mut ordered = scopes.to_vec();
    ordered.sort();
    ordered.dedup();
    for scope in &ordered {
        let floor = locked_root(core, tx, scope)
            .await?
            .ok_or_else(|| invalid("Hook budget missing"))?;
        let op = operation(core, tx, scope, id)
            .await?
            .ok_or_else(|| invalid("Hook reservation missing"))?;
        let transition =
            engine::settle_primitive_transition(floor.summary, op, scope, receipt, operator, now)?;
        write_transition(core, tx, scope, id, floor.cursor, &transition).await?;
    }
    Ok(())
}

impl NetworkRuntimeCore {
    pub async fn budget_page(
        &self,
        after: &str,
        limit: usize,
    ) -> Result<crate::runtime_contract::BudgetPage, Error> {
        if !(1..=64).contains(&limit) || after.len() > 512 * 1024 {
            return Err(Error::Composition("invalid budget page bounds".into()));
        }
        let mut tx = self.begin().await?;
        let stmt = self.query(
            concat!(
                "SELECT original_key,payload FROM ",
                "nofy_runtime_budget_roots_v1 WHERE original_key COLLATE ",
                "\"C\">$1 ORDER BY original_key COLLATE \"C\" LIMIT $2",
            ),
            concat!(
                "SELECT original_key,payload FROM ",
                "nofy_runtime_budget_roots_v1 WHERE BINARY ",
                "original_key>BINARY ? ORDER BY BINARY original_key ",
                "LIMIT ?",
            ),
        );
        let rows = sqlx::query(stmt)
            .bind(after)
            .bind((limit + 1) as i64)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_error)?;
        let more = rows.len() > limit;
        let mut ledgers = vec![];
        let mut next = None;
        for row in rows.into_iter().take(limit) {
            let key: String = row.try_get("original_key").map_err(db_error)?;
            let value: BudgetSummary =
                decode(&row.try_get::<String, _>("payload").map_err(db_error)?)?;
            if !matches!(value.version, 1 | 2) || value.spec.scope.key() != key {
                return Err(invalid("stored budget identity changed"));
            }
            next = Some(key);
            ledgers.push(value);
        }
        tx.commit().await?;
        Ok(crate::runtime_contract::BudgetPage {
            protocol: "nofy.budget-page/v1",
            ledgers,
            next: if more { next } else { None },
        })
    }
    pub async fn budget_operation_page(
        &self,
        scope: BudgetScope,
        after: String,
        limit: usize,
    ) -> Result<Value, Error> {
        if !(1..=64).contains(&limit) || after.len() > 512 * 1024 {
            return Err(Error::Composition(
                "invalid budget operation page bounds".into(),
            ));
        }
        let mut tx = self.begin().await?;
        let summary = locked_root(self, &mut tx, &scope).await?.map(|r| r.summary);
        let key = digest_key(&scope.key());
        let blocked = summary.as_ref().is_some_and(|s| s.blocked.is_some());
        // Project numeric facts in SQL; never transfer original model output,
        // tool arguments, or operator evidence payload into this view.
        let stmt = self.query(
            concat!(
                "SELECT original_id,operation_hash,jsonb_build_object('re",
                "serve',payload::jsonb #> ",
                "'{request,reserve}','activity',payload::jsonb #> ",
                "'{request,activity}','dispatched',COALESCE(payload::json",
                "b->'dispatched','false'::jsonb),'fingerprint',payload::j",
                "sonb #> '{request,fingerprint}','deferred_digest',payload::jsonb->'deferred_digest',",
                "'local_heartbeat_until_ms',payload::jsonb #> '{liveness,until_ms}',",
                "'used',payload::jsonb ",
                "#> '{receipt,used}','outcome',payload::jsonb #> ",
                "'{receipt,value,outcome}','accounting',payload::jsonb ",
                "#> '{receipt,value,accounting}','transport_timing',paylo",
                "ad::jsonb #> '{receipt,value,transport_timing}','transport_dispatches',payload::jsonb #> '{receipt,value,transport_dispatches}','physical_receipts',payload::jsonb #> '{receipt,value,physical_receipts}','respons",
                "e_input',payload::jsonb #> ",
                "'{receipt,value,response,input_tokens}','response_output",
                "',payload::jsonb #> '{receipt,value,response,output_toke",
                "ns}','failure_usage',payload::jsonb #> '{receipt,value,failure_usage}')::text AS projection FROM ",
                "nofy_runtime_budget_operations_v1 WHERE root_hash=$1 ",
                "AND original_id COLLATE \"C\">$2 ORDER BY original_id ",
                "COLLATE \"C\" LIMIT $3",
            ),
            concat!(
                "SELECT original_id,operation_hash,CAST(JSON_OBJECT('rese",
                "rve',JSON_EXTRACT(payload,'$.request.reserve'),'activity",
                "',JSON_EXTRACT(payload,'$.request.activity'),'dispatched",
                "',COALESCE(JSON_EXTRACT(payload,'$.dispatched'),CAST('fa",
                "lse' AS JSON)),'fingerprint',JSON_EXTRACT(payload,'$.req",
                "uest.fingerprint'),'deferred_digest',JSON_EXTRACT(payload,'$.deferred_digest'),",
                "'local_heartbeat_until_ms',JSON_EXTRACT(payload,'$.liveness.until_ms'),",
                "'used',JSON_EXTRACT(payload,'$.receip",
                "t.used'),'outcome',JSON_EXTRACT(payload,'$.receipt.value",
                ".outcome'),'accounting',JSON_EXTRACT(payload,'$.receipt.",
                "value.accounting'),'transport_timing',JSON_EXTRACT(paylo",
                "ad,'$.receipt.value.transport_timing'),'transport_dispatches',JSON_EXTRACT(payload,'$.receipt.value.transport_dispatches'),'physical_receipts',JSON_EXTRACT(payload,'$.receipt.value.physical_receipts'),'response_input',",
                "JSON_EXTRACT(payload,'$.receipt.value.response.input_tok",
                "ens'),'response_output',JSON_EXTRACT(payload,'$.receipt.",
                "value.response.output_tokens'),'failure_usage',JSON_EXTRACT(payload,'$.receipt.value.failure_usage')) AS CHAR CHARACTER SET ",
                "utf8mb4) AS projection FROM ",
                "nofy_runtime_budget_operations_v1 WHERE root_hash=? AND ",
                "BINARY original_id>BINARY ? ORDER BY BINARY original_id ",
                "LIMIT ?",
            ),
        );
        let rows = sqlx::query(stmt)
            .bind(&key)
            .bind(after)
            .bind((limit + 1) as i64)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_error)?;
        let mut operations = Vec::new();
        let mut next = None;
        let more = rows.len() > limit;
        let mut bytes = 0usize;
        let mut truncated = false;
        for row in rows.into_iter().take(limit) {
            let id: String = row.try_get("original_id").map_err(db_error)?;
            if row
                .try_get::<String, _>("operation_hash")
                .map_err(db_error)?
                != digest_key(&id)
                || summary.is_none()
            {
                return Err(invalid("budget operation identity changed"));
            }
            let projection: String = row.try_get("projection").map_err(db_error)?;
            let mut op: serde_json::Map<String, Value> = decode(&projection)?;
            super::operation_view::annotate_operation_view(&mut op)?;
            let fingerprint = op.remove("fingerprint");
            let denied = if blocked {
                let stmt = self.query(
                    concat!(
                        "SELECT 1::bigint FROM nofy_runtime_budget_events_v1 ",
                        "WHERE root_hash=$1 AND ",
                        "payload::jsonb->>'operation_id'=$2 AND ",
                        "(payload::jsonb->>'kind')='settled' AND ",
                        "(payload::jsonb->'denial') IS NOT NULL AND ",
                        "(payload::jsonb->'denial')<>'null'::jsonb LIMIT 1",
                    ),
                    concat!(
                        "SELECT CAST(1 AS SIGNED) FROM ",
                        "nofy_runtime_budget_events_v1 WHERE root_hash=? AND ",
                        "BINARY JSON_UNQUOTE(JSON_EXTRACT(payload,'$.operation_id",
                        "'))=BINARY ? AND JSON_UNQUOTE(JSON_EXTRACT(payload,'$.ki",
                        "nd'))='settled' AND JSON_EXTRACT(payload,'$.denial') IS ",
                        "NOT NULL AND JSON_TYPE(JSON_EXTRACT(payload,'$.denial'))",
                        "<>'NULL' LIMIT 1",
                    ),
                );
                sqlx::query_scalar::<_, i64>(stmt)
                    .bind(&key)
                    .bind(&id)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(db_error)?
                    .is_some()
            } else {
                false
            };
            op.insert("settlement_denied".into(), Value::Bool(denied));
            let calls = op
                .get("reserve")
                .and_then(|v| v.get("model_calls"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if calls > 0
                && (op.get("outcome").and_then(Value::as_str) == Some("completed")
                    || matches!(
                        op.get("accounting").and_then(Value::as_str),
                        Some("reconciled_after_cancel" | "reconciled_provider_usage")
                    ))
            {
                let usage = self
                    .recovered_model_usage_in_tx(
                        &mut tx,
                        &scope.root_run_id,
                        &id,
                        fingerprint.as_ref().and_then(Value::as_str),
                    )
                    .await?;
                op.insert("recovery_usage".into(), usage);
            }
            op.insert("id".into(), Value::String(id.clone()));
            let size = encode(&op)?.len();
            if size > 8 * 1024 * 1024 {
                return Err(invalid(
                    "budget operation projection exceeds response bound",
                ));
            }
            bytes = bytes.saturating_add(size);
            if bytes > 8 * 1024 * 1024 {
                truncated = true;
                break;
            }
            next = Some(id);
            operations.push(op);
        }
        tx.commit().await?;
        Ok(
            serde_json::json!({"protocol":"nofy.budget-operations/v1","summary":summary,"operations":operations,"next":if more||truncated{next}else{None}}),
        )
    }
}
