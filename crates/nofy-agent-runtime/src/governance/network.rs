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
        "SELECT original_key,payload,event_cursor FROM nofy_runtime_budget_roots_v1 WHERE key_hash=$1 FOR UPDATE",
        "SELECT original_key,payload,event_cursor FROM nofy_runtime_budget_roots_v1 WHERE key_hash=? FOR UPDATE",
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
        if original != key || &summary.spec.scope != scope || summary.version != 1 || cursor < 0 {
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
        "INSERT INTO nofy_runtime_budget_roots_v1(key_hash,original_key,payload,event_cursor) VALUES($1,$2,$3,0) ON CONFLICT(key_hash) DO NOTHING",
        "INSERT INTO nofy_runtime_budget_roots_v1(key_hash,original_key,payload,event_cursor) VALUES(?,?,?,0) ON DUPLICATE KEY UPDATE key_hash=key_hash",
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
        "SELECT original_id,payload FROM nofy_runtime_budget_operations_v1 WHERE root_hash=$1 AND operation_hash=$2",
        "SELECT original_id,payload FROM nofy_runtime_budget_operations_v1 WHERE root_hash=? AND operation_hash=?",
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
        "UPDATE nofy_runtime_budget_roots_v1 SET payload=$1,event_cursor=$2 WHERE key_hash=$3",
        "UPDATE nofy_runtime_budget_roots_v1 SET payload=?,event_cursor=? WHERE key_hash=?",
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
            "INSERT INTO nofy_runtime_budget_operations_v1(root_hash,operation_hash,original_id,payload) VALUES($1,$2,$3,$4) ON CONFLICT(root_hash,operation_hash) DO UPDATE SET payload=excluded.payload",
            "INSERT INTO nofy_runtime_budget_operations_v1(root_hash,operation_hash,original_id,payload) VALUES(?,?,?,?) AS incoming ON DUPLICATE KEY UPDATE payload=incoming.payload",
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
            "INSERT INTO nofy_runtime_budget_events_v1(root_hash,event_seq,payload) VALUES($1,$2,$3)",
            "INSERT INTO nofy_runtime_budget_events_v1(root_hash,event_seq,payload) VALUES(?,?,?)",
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
        "SELECT event_seq,payload FROM nofy_runtime_budget_events_v1 WHERE root_hash=$1 AND event_seq>$2 ORDER BY event_seq LIMIT $3",
        "SELECT event_seq,payload FROM nofy_runtime_budget_events_v1 WHERE root_hash=? AND event_seq>? ORDER BY event_seq LIMIT ?",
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
    let stmt=core.query("SELECT COUNT(*) FROM nofy_runtime_budget_events_v1 WHERE root_hash=$1 AND (payload::jsonb->>'kind')='limits_amended' AND (payload::jsonb->>'operation_id')=$2","SELECT COUNT(*) FROM nofy_runtime_budget_events_v1 WHERE root_hash=? AND JSON_UNQUOTE(JSON_EXTRACT(payload,'$.kind'))='limits_amended' AND BINARY JSON_UNQUOTE(JSON_EXTRACT(payload,'$.operation_id'))=BINARY ?");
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
