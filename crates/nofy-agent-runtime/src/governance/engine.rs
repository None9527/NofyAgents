use super::*;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Operation {
    pub request: BudgetRequest,
    pub receipt: Option<BudgetReceipt>,
    #[serde(default)]
    pub dispatched: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub liveness: Option<DispatchLiveness>,
    /// The original local attempt has ended; its accounting reserve has NOT.
    /// The immutable digest binds the durable physical deferral intent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred_digest: Option<String>,
}
/// Local worker evidence, not proof that a remote provider stopped.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct DispatchLiveness {
    pub lease_key: String,
    pub lease_owner: String,
    pub lease_fence: i64,
    pub until_ms: u64,
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(super) fn track_claim(
    transition: &mut Transition,
    lease: &crate::lease::Lease,
    now: u64,
) -> Result<(), Error> {
    if !super::capacity::may_contend(&transition.summary.spec.limits)
        || transition
            .event
            .as_ref()
            .is_none_or(|event| event.kind != "dispatch_claimed")
    {
        return Ok(());
    }
    let op = transition
        .operation
        .as_mut()
        .ok_or_else(|| invalid("claimed operation missing"))?;
    if op.request.activity != BudgetActivity::Operation {
        return Ok(());
    }
    op.liveness = Some(DispatchLiveness {
        lease_key: lease.key().into(),
        lease_owner: lease.owner().into(),
        lease_fence: lease.fence(),
        until_ms: now
            .checked_add(super::capacity::REMOTE_TTL_MS)
            .ok_or_else(|| invalid("capacity heartbeat overflow"))?,
    });
    transition
        .summary
        .tracked_claims
        .insert(op.request.operation_id.clone());
    Ok(())
}
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(super) fn refresh_claim(
    summary: BudgetSummary,
    mut operation: Operation,
    reservation: &BudgetReservation,
    lease: &crate::lease::Lease,
    now: u64,
) -> Result<Option<Transition>, Error> {
    if summary.spec.scope != reservation.scope || operation.request != reservation.request {
        return Err(invalid("capacity heartbeat changed original reservation"));
    }
    if operation.receipt.is_some() || !operation.dispatched {
        return Ok(None);
    }
    let Some(live) = operation.liveness.as_mut() else {
        return Ok(None);
    };
    if live.lease_key != lease.key()
        || live.lease_owner != lease.owner()
        || live.lease_fence != lease.fence()
    {
        return Ok(None);
    }
    if !summary
        .tracked_claims
        .contains(&operation.request.operation_id)
    {
        return Err(invalid("tracked operation index missing"));
    }
    live.until_ms = now
        .checked_add(super::capacity::REMOTE_TTL_MS)
        .ok_or_else(|| invalid("capacity heartbeat overflow"))?;
    Ok(Some(Transition {
        summary,
        operation: Some(operation),
        decision: None,
        event: None,
    }))
}

pub(super) struct Transition {
    pub summary: BudgetSummary,
    pub operation: Option<Operation>,
    pub decision: Option<BudgetDecision>,
    pub event: Option<BudgetEvent>,
}
impl BudgetCost {
    fn fields(self) -> [u64; 6] {
        [
            self.steps,
            self.model_calls,
            self.tool_calls,
            self.child_calls,
            self.input_tokens,
            self.output_tokens,
        ]
    }
    fn from_fields(fields: [u64; 6]) -> Self {
        Self {
            steps: fields[0],
            model_calls: fields[1],
            tool_calls: fields[2],
            child_calls: fields[3],
            input_tokens: fields[4],
            output_tokens: fields[5],
        }
    }
    fn add(self, other: Self) -> Result<Self, Error> {
        let mut values = [0; 6];
        for (slot, (left, right)) in values
            .iter_mut()
            .zip(self.fields().into_iter().zip(other.fields()))
        {
            *slot = left
                .checked_add(right)
                .ok_or_else(|| invalid("budget arithmetic overflow"))?;
        }
        Ok(Self::from_fields(values))
    }
    fn sub(self, other: Self) -> Result<Self, Error> {
        let mut values = [0; 6];
        for (slot, (left, right)) in values
            .iter_mut()
            .zip(self.fields().into_iter().zip(other.fields()))
        {
            *slot = left
                .checked_sub(right)
                .ok_or_else(|| invalid("budget reservation underflow"))?;
        }
        Ok(Self::from_fields(values))
    }
    fn within(self, other: Self) -> bool {
        self.fields()
            .into_iter()
            .zip(other.fields())
            .all(|(left, right)| left <= right)
    }
    fn saturating_add(self, other: Self) -> Self {
        let mut values = [0; 6];
        for (slot, (left, right)) in values
            .iter_mut()
            .zip(self.fields().into_iter().zip(other.fields()))
        {
            *slot = left.saturating_add(right);
        }
        Self::from_fields(values)
    }
}
fn denial(reason: &str, dimension: &str) -> BudgetDenial {
    BudgetDenial {
        reason: reason.into(),
        dimension: dimension.into(),
    }
}
fn exceeds(limits: &BudgetLimits, cost: BudgetCost) -> Result<Option<BudgetDenial>, Error> {
    for ((used, maximum), name) in cost
        .fields()
        .into_iter()
        .zip([
            limits.max_steps,
            limits.max_model_calls,
            limits.max_tool_calls,
            limits.max_child_calls,
            limits.max_input_tokens,
            limits.max_output_tokens,
        ])
        .zip([
            "steps",
            "model_calls",
            "tool_calls",
            "child_calls",
            "input_tokens",
            "output_tokens",
        ])
    {
        if maximum.is_some_and(|maximum| used > maximum) {
            return Ok(Some(denial("limit_exceeded", name)));
        }
    }
    if limits.max_total_tokens.is_none() {
        return Ok(None);
    }
    let total = cost
        .input_tokens
        .checked_add(cost.output_tokens)
        .ok_or_else(|| invalid("token total overflow"))?;
    Ok(limits
        .max_total_tokens
        .filter(|limit| total > *limit)
        .map(|_| denial("limit_exceeded", "total_tokens")))
}
pub(super) fn enroll(
    spec: &BudgetSpec,
    old: Option<BudgetSummary>,
    now: u64,
) -> Result<BudgetSummary, Error> {
    if spec.scope.root_run_id.trim().is_empty()
        || spec.scope.identity.trim().is_empty()
        || spec.scope.root_run_id.len() > 16384
        || spec.scope.identity.len() > 65536
    {
        return Err(invalid("budget scope is required and must be bounded"));
    }
    let mut summary = match old {
        Some(summary) if !matches!(summary.version, 1 | 2) || summary.spec != *spec => {
            return Err(invalid("budget identity/limits changed during recovery"));
        }
        Some(summary) => summary,
        None => BudgetSummary {
            version: 1,
            spec: spec.clone(),
            used: BudgetCost::default(),
            reserved: BudgetCost::default(),
            active_operations: 0,
            active_children: 0,
            operation_count: 0,
            created_at_ms: now,
            deadline_ms: spec
                .limits
                .max_duration_ms
                .map(|duration| {
                    now.checked_add(duration)
                        .ok_or_else(|| invalid("budget deadline overflow"))
                })
                .transpose()?,
            last_seen_ms: now,
            blocked: None,
            amended: false,
            tracked_claims: Default::default(),
        },
    };
    summary.last_seen_ms = now.max(summary.last_seen_ms);
    Ok(summary)
}
/// Bounds can change across an adapter correction. Only the exact already
/// dispatched model attempt may reuse the old token reservation; purpose,
/// request digest, physical dispatch count and operation scope cannot change.
pub(super) fn same_dispatched_model_identity(old: &BudgetRequest, next: &BudgetRequest) -> bool {
    if old.activity != BudgetActivity::Operation
        || old.reserve.model_calls == 0
        || old.reserve.tool_calls != 0
        || old.reserve.child_calls != 0
        || old.fingerprint.len() != 64
        || !old.fingerprint.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return false;
    }
    let mut expected = old.clone();
    expected.reserve.input_tokens = next.reserve.input_tokens;
    expected.reserve.output_tokens = next.reserve.output_tokens;
    expected.unbounded_tokens = next.unbounded_tokens;
    expected == *next
}
pub(super) fn reserve(
    spec: &BudgetSpec,
    old: Option<BudgetSummary>,
    operation: Option<Operation>,
    request: &BudgetRequest,
    now: u64,
) -> Result<Transition, Error> {
    // A previously dispatched exact attempt may replay or reconcile its
    // original reservation even if a new adapter cannot prove that bound.
    // This exception never authorizes a fresh or previously unclaimed call.
    if request.unbounded_tokens
        && (spec.limits.max_input_tokens.is_some()
            || spec.limits.max_output_tokens.is_some()
            || spec.limits.max_total_tokens.is_some())
        && operation.as_ref().is_none_or(|op| !op.dispatched)
    {
        return Err(Error::Composition(
            "hard token budgets require an installed model request bound".into(),
        ));
    }
    if spec.scope.root_run_id.trim().is_empty()
        || spec.scope.identity.trim().is_empty()
        || spec.scope.root_run_id.len() > 16384
        || spec.scope.identity.len() > 65536
        || request.operation_id.trim().is_empty()
        || request.operation_id.len() > 16384
        || request.fingerprint.trim().is_empty()
        || request.fingerprint.len() > 65536
        || request.reserve == BudgetCost::default()
    {
        return Err(invalid(
            "budget scopes, operation identity and a positive reservation are required",
        ));
    }
    let mut summary = enroll(spec, old, now)?;
    if let Some(operation) = operation {
        if !(super::fingerprint::same_child_request(&operation.request, request)
            || (operation.dispatched
                && same_dispatched_model_identity(&operation.request, request)))
        {
            return Err(invalid(
                "budget operation identity reused with changed request",
            ));
        }
        let decision = operation.receipt.clone().map_or_else(
            || {
                BudgetDecision::Uncertain(BudgetReservation {
                    scope: spec.scope.clone(),
                    request: operation.request.clone(),
                })
            },
            BudgetDecision::Replay,
        );
        return Ok(Transition {
            summary,
            operation: None,
            decision: Some(decision),
            event: None,
        });
    }
    let now = now.max(summary.last_seen_ms);
    summary.last_seen_ms = now;
    // Projection arithmetic runs only after every cheap denial, so an already
    // blocked scope reports its recorded denial instead of an overflow error.
    let denied = if let Some(blocked) = &summary.blocked {
        Some(blocked.clone())
    } else if summary.deadline_ms.is_some_and(|deadline| now >= deadline) {
        Some(denial("deadline_exceeded", "duration"))
    } else if spec
        .limits
        .max_depth
        .is_some_and(|maximum| request.depth > maximum)
    {
        Some(denial("limit_exceeded", "depth"))
    } else {
        // True cumulative exhaustion takes priority over temporary capacity.
        let actual = summary.used.add(request.reserve)?;
        if let Some(hard) = exceeds(&spec.limits, actual)? {
            Some(hard)
        } else if request.activity == BudgetActivity::Operation
            && spec
                .limits
                .max_concurrent_operations
                .is_some_and(|maximum| summary.active_operations >= maximum)
        {
            Some(denial(
                if spec.limits.max_concurrent_operations == Some(0) {
                    "limit_exceeded"
                } else {
                    "capacity_contended"
                },
                "concurrent_operations",
            ))
        } else if request.activity == BudgetActivity::Child
            && spec
                .limits
                .max_active_children
                .is_some_and(|maximum| summary.active_children >= maximum)
        {
            Some(denial("limit_exceeded", "active_children"))
        } else {
            // A logical child must not wait for its own ancestor's permit.
            let projected = actual.add(summary.reserved)?;
            exceeds(&spec.limits, projected)?.map(|mut d| {
                if d.dimension != "child_calls" {
                    d.reason = "reserved_capacity".into();
                }
                d
            })
        }
    };
    if let Some(denied) = denied {
        return Ok(Transition {
            summary,
            operation: None,
            decision: Some(BudgetDecision::Denied(denied.clone())),
            event: Some(BudgetEvent {
                cursor: 0,
                time_ms: now,
                operation_id: request.operation_id.clone(),
                kind: "denied".into(),
                cost: request.reserve,
                denial: Some(denied),
            }),
        });
    }
    summary.reserved = summary.reserved.add(request.reserve)?;
    // Operations are individually addressed receipts, not a logical task
    // quota. Keep the exact cumulative count and fail on actual arithmetic
    // exhaustion rather than a fixed history-length threshold.
    summary.operation_count = summary
        .operation_count
        .checked_add(1)
        .ok_or_else(|| invalid("budget operation count exhausted"))?;
    match request.activity {
        BudgetActivity::Operation => {
            summary.active_operations = summary
                .active_operations
                .checked_add(1)
                .ok_or_else(|| invalid("active operation overflow"))?
        }
        BudgetActivity::Child => {
            summary.active_children = summary
                .active_children
                .checked_add(1)
                .ok_or_else(|| invalid("active child overflow"))?
        }
        BudgetActivity::None => {}
    }
    Ok(Transition {
        summary,
        operation: Some(Operation {
            request: request.clone(),
            receipt: None,
            dispatched: false,
            liveness: None,
            deferred_digest: None,
        }),
        decision: Some(BudgetDecision::Granted(BudgetReservation {
            scope: spec.scope.clone(),
            request: request.clone(),
        })),
        event: Some(BudgetEvent {
            cursor: 0,
            time_ms: now,
            operation_id: request.operation_id.clone(),
            kind: "reserved".into(),
            cost: request.reserve,
            denial: None,
        }),
    })
}
pub(super) fn claim(
    mut summary: BudgetSummary,
    mut operation: Operation,
    reservation: &BudgetReservation,
    now: u64,
) -> Result<(Transition, BudgetClaim), Error> {
    if !matches!(summary.version, 1 | 2)
        || summary.spec.scope != reservation.scope
        || operation.request != reservation.request
    {
        return Err(invalid(
            "budget dispatch claim does not match its reservation",
        ));
    }
    let mut event = None;
    let decision = if let Some(receipt) = operation.receipt.clone() {
        BudgetClaim::Replay(receipt)
    } else if operation.dispatched {
        BudgetClaim::Uncertain
    } else {
        let now = now.max(summary.last_seen_ms);
        summary.last_seen_ms = now;
        if let Some(blocked) = &summary.blocked {
            BudgetClaim::Denied(blocked.clone())
        } else if summary.deadline_ms.is_some_and(|deadline| now >= deadline) {
            BudgetClaim::Denied(denial("deadline_exceeded", "duration"))
        } else if let Some(denied) =
            exceeds(&summary.spec.limits, summary.used.add(summary.reserved)?)?
        {
            BudgetClaim::Denied(denied)
        } else if summary
            .spec
            .limits
            .max_depth
            .is_some_and(|limit| operation.request.depth > limit)
        {
            BudgetClaim::Denied(denial("limit_exceeded", "depth"))
        } else if operation.request.activity == BudgetActivity::Operation
            && summary
                .spec
                .limits
                .max_concurrent_operations
                .is_some_and(|limit| summary.active_operations > limit)
        {
            BudgetClaim::Denied(denial("limit_exceeded", "concurrent_operations"))
        } else if operation.request.activity == BudgetActivity::Child
            && summary
                .spec
                .limits
                .max_active_children
                .is_some_and(|limit| summary.active_children > limit)
        {
            BudgetClaim::Denied(denial("limit_exceeded", "active_children"))
        } else {
            operation.dispatched = true;
            event = Some(BudgetEvent {
                cursor: 0,
                time_ms: now,
                operation_id: reservation.request.operation_id.clone(),
                kind: "dispatch_claimed".into(),
                cost: BudgetCost::default(),
                denial: None,
            });
            BudgetClaim::Dispatch
        }
    };
    Ok((
        Transition {
            summary,
            operation: Some(operation),
            decision: None,
            event,
        },
        decision,
    ))
}
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(super) fn amend(
    mut summary: BudgetSummary,
    before: &BudgetSpec,
    limits: &BudgetLimits,
    command_id: &str,
    now: u64,
) -> Result<Transition, Error> {
    if !matches!(summary.version, 1 | 2) || summary.spec != *before {
        return Err(invalid("live budget specification changed"));
    }
    if let Some(denied) = exceeds(limits, summary.used.add(summary.reserved)?)? {
        return Err(invalid(format!(
            "cannot amend budget {} below current usage/reserved ({})",
            denied.dimension, denied.reason
        )));
    }
    if limits
        .max_concurrent_operations
        .is_some_and(|limit| summary.active_operations > limit)
    {
        return Err(invalid(
            "cannot amend max_concurrent_operations below active operations",
        ));
    }
    if limits
        .max_active_children
        .is_some_and(|limit| summary.active_children > limit)
    {
        return Err(invalid(
            "cannot amend max_active_children below active children",
        ));
    }
    let effective_now = now.max(summary.last_seen_ms);
    let deadline_ms = limits
        .max_duration_ms
        .map(|duration| {
            summary
                .created_at_ms
                .checked_add(duration)
                .ok_or_else(|| invalid("budget deadline overflow"))
        })
        .transpose()?;
    if let Some(deadline) = deadline_ms
        && effective_now >= deadline
    {
        return Err(invalid(
            "cannot amend max_duration_ms to or below elapsed budget duration",
        ));
    }
    summary.deadline_ms = deadline_ms;
    summary.spec.limits = limits.clone();
    summary.amended = true;
    // A new cap may resolve a quota denial, while a violated usage bound is
    // an integrity fact that increasing the allowance must never clear.
    if summary.blocked.as_ref().is_some_and(|denied| {
        matches!(
            denied.reason.as_str(),
            "limit_exceeded" | "deadline_exceeded"
        )
    }) {
        summary.blocked = exceeds(limits, summary.used.add(summary.reserved)?)?;
        if summary.blocked.is_none()
            && summary
                .deadline_ms
                .is_some_and(|deadline| effective_now >= deadline)
        {
            summary.blocked = Some(BudgetDenial {
                reason: "deadline_exceeded".into(),
                dimension: "max_duration_ms".into(),
            });
        }
    }
    summary.last_seen_ms = effective_now;
    let time_ms = summary.last_seen_ms;
    Ok(Transition {
        summary,
        operation: None,
        decision: None,
        event: Some(BudgetEvent {
            cursor: 0,
            time_ms,
            operation_id: command_id.into(),
            kind: "limits_amended".into(),
            cost: BudgetCost::default(),
            denial: None,
        }),
    })
}
/// Validate the exact proof and every floor before any store writes.
pub(super) fn validate_deferral(
    reservations: &[BudgetReservation],
    proof: &ModelDeferral,
) -> Result<(), Error> {
    validate_group_reservations(reservations)?;
    if proof.evidence_digest.len() != 64
        || !proof.evidence_digest.bytes().all(|b| b.is_ascii_hexdigit())
        || !reservations
            .iter()
            .map(|r| &r.scope)
            .eq(proof.scopes.iter())
        || reservations.iter().any(|r| {
            let request = &r.request;
            request.operation_id != proof.operation_id
                || request.fingerprint != proof.fingerprint
                || request.activity != BudgetActivity::Operation
                || request.reserve.model_calls == 0
                || request.reserve.tool_calls != 0
                || request.reserve.child_calls != 0
        })
    {
        return Err(invalid(
            "model deferral does not match original reservations",
        ));
    }
    Ok(())
}

/// A distinct transition, not a receipt/settlement. Keep all worst-case usage
/// reserved and do NOT clear the durable dispatched fence. A late settlement
/// uses the old reservation and skips the already-released local occupancy.
pub(super) fn defer_model(
    mut summary: BudgetSummary,
    mut operation: Operation,
    reservation: &BudgetReservation,
    proof: &ModelDeferral,
    now: u64,
) -> Result<Transition, Error> {
    if !matches!(summary.version, 1 | 2)
        || summary.spec.scope != reservation.scope
        || operation.request != reservation.request
        || !operation.dispatched
        || operation.request.activity != BudgetActivity::Operation
        || operation.request.reserve.model_calls == 0
        || operation.request.operation_id != proof.operation_id
        || operation.request.fingerprint != proof.fingerprint
    {
        return Err(invalid("model deferral changed the original dispatch"));
    }
    if let Some(existing) = &operation.deferred_digest {
        if existing != &proof.evidence_digest || summary.version != 2 {
            return Err(invalid("model deferral evidence changed"));
        }
        // Exact repeat after lost ACK is safe even after late settlement.
        return Ok(Transition {
            summary,
            operation: None,
            decision: None,
            event: None,
        });
    }
    if operation.receipt.is_some() {
        return Err(invalid("cannot defer a settled model operation"));
    }
    summary.active_operations = summary
        .active_operations
        .checked_sub(1)
        .ok_or_else(|| invalid("active operation underflow"))?;
    summary.version = 2;
    summary.last_seen_ms = now.max(summary.last_seen_ms);
    summary
        .tracked_claims
        .remove(&operation.request.operation_id);
    operation.liveness = None;
    operation.deferred_digest = Some(proof.evidence_digest.clone());
    let time_ms = summary.last_seen_ms;
    Ok(Transition {
        summary,
        operation: Some(operation),
        decision: None,
        event: Some(BudgetEvent {
            cursor: 0,
            time_ms,
            operation_id: reservation.request.operation_id.clone(),
            kind: "model_accounting_deferred".into(),
            cost: reservation.request.reserve,
            denial: None,
        }),
    })
}

pub(super) fn settle(
    mut summary: BudgetSummary,
    mut operation: Operation,
    reservation: &BudgetReservation,
    receipt: BudgetReceipt,
    now: u64,
) -> Result<Transition, Error> {
    if !matches!(summary.version, 1 | 2)
        || summary.spec.scope != reservation.scope
        || operation.request != reservation.request
    {
        return Err(invalid("budget settlement does not match its reservation"));
    }
    if let Some(existing) = &operation.receipt {
        if existing != &receipt {
            return Err(invalid("budget receipt cannot be changed after settlement"));
        }
        return Ok(Transition {
            summary,
            operation: None,
            decision: None,
            event: None,
        });
    }
    if !operation.dispatched && receipt.used != BudgetCost::default() {
        return Err(invalid("nonzero usage requires a dispatch claim"));
    }
    if serde_json::to_vec(&receipt.value)
        .map_err(|e| invalid(e.to_string()))?
        .len()
        > 16 * 1024 * 1024
    {
        return Err(invalid("budget receipt exceeds 16 MiB"));
    }
    summary.reserved = summary.reserved.sub(reservation.request.reserve)?;
    summary.used = summary.used.saturating_add(receipt.used);
    let now = now.max(summary.last_seen_ms);
    summary.last_seen_ms = now;
    match reservation.request.activity {
        BudgetActivity::Operation if operation.deferred_digest.is_none() => {
            summary.active_operations = summary
                .active_operations
                .checked_sub(1)
                .ok_or_else(|| invalid("active operation underflow"))?
        }
        BudgetActivity::Child => {
            summary.active_children = summary
                .active_children
                .checked_sub(1)
                .ok_or_else(|| invalid("active child underflow"))?
        }
        BudgetActivity::Operation | BudgetActivity::None => {}
    }
    let mut bounded_usage = receipt.used;
    if reservation.request.unbounded_tokens {
        bounded_usage.input_tokens = 0;
        bounded_usage.output_tokens = 0;
    }
    if !bounded_usage.within(reservation.request.reserve) {
        summary.blocked = Some(denial("actual_usage_exceeded_reservation", "usage_bound"));
    } else if summary.blocked.is_none()
        && let Some(exceeded) = exceeds(&summary.spec.limits, summary.used.add(summary.reserved)?)?
    {
        summary.blocked = Some(exceeded);
    }
    let cost = receipt.used;
    summary
        .tracked_claims
        .remove(&operation.request.operation_id);
    operation.liveness = None;
    operation.receipt = Some(receipt);
    let denied = summary.blocked.clone();
    Ok(Transition {
        summary,
        operation: Some(operation),
        decision: None,
        event: Some(BudgetEvent {
            cursor: 0,
            time_ms: now,
            operation_id: reservation.request.operation_id.clone(),
            kind: "settled".into(),
            cost,
            denial: denied,
        }),
    })
}
/// Settle only the exact native child lifecycle, never an unknown model/tool
/// effect. A job terminal transition is the evidence for this logical slot.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(super) fn settle_background_transition(
    summary: BudgetSummary,
    op: Operation,
    request: &BudgetRequest,
    receipt: &BudgetReceipt,
    now: u64,
) -> Result<Transition, Error> {
    if op.request != *request || !op.dispatched {
        return Err(invalid("background lifecycle original claim changed"));
    }
    let reservation = BudgetReservation {
        scope: summary.spec.scope.clone(),
        request: request.clone(),
    };
    settle(summary, op, &reservation, receipt.clone(), now)
}

/// A plan is pure until a store commits it. Every floor is observed under
/// its native transaction/lock; failed admission has no new reservation or
/// dispatch claim on another floor. Legacy original requests are retained.
pub(super) type GroupTransitions = Vec<(BudgetScope, Vec<Transition>)>;
pub(super) struct GroupInput {
    pub spec: BudgetSpec,
    pub summary: Option<BudgetSummary>,
    pub operation: Option<Operation>,
}
pub(super) fn validate_group_specs(specs: &[BudgetSpec]) -> Result<(), Error> {
    if specs.is_empty()
        || specs.len() > 256
        || specs.windows(2).any(|pair| match pair {
            [first, second] => first.scope >= second.scope,
            _ => true,
        })
    {
        return Err(invalid(
            "budget group requires 1..256 unique canonically ordered scopes",
        ));
    }
    Ok(())
}
pub(super) fn validate_group_reservations(reservations: &[BudgetReservation]) -> Result<(), Error> {
    if reservations.is_empty()
        || reservations.len() > 256
        || reservations.windows(2).any(|pair| match pair {
            [first, second] => {
                first.scope >= second.scope
                    || first.request.operation_id != second.request.operation_id
            }
            _ => true,
        })
    {
        return Err(invalid(
            "budget settlement requires unique canonically ordered scopes of one operation",
        ));
    }
    Ok(())
}
pub(super) fn plan_group(
    inputs: Vec<GroupInput>,
    request: &BudgetRequest,
    controlled_resume: bool,
    now: u64,
) -> Result<(BudgetGroupDecision, GroupTransitions), Error> {
    let mut candidates = Vec::with_capacity(inputs.len());
    let mut denied = None;
    let mut replay: Option<BudgetReceipt> = None;
    for input in inputs {
        let transition = reserve(
            &input.spec,
            input.summary,
            input.operation.clone(),
            request,
            now,
        )?;
        let decision = transition
            .decision
            .clone()
            .ok_or_else(|| invalid("missing budget group reservation decision"))?;
        match &decision {
            BudgetDecision::Denied(denial) if denied.is_none() => {
                denied = Some((input.spec.scope.clone(), denial.clone()))
            }
            BudgetDecision::Replay(receipt) => {
                if replay.as_ref().is_some_and(|old| old != receipt) {
                    return Err(invalid("budget floors disagree on the operation receipt"));
                }
                replay = Some(receipt.clone());
            }
            _ => {}
        }
        candidates.push((input.spec.scope, input.operation, transition, decision));
    }
    if let Some(receipt) = replay {
        // A previously completed physical operation may have left an older
        // implementation's sibling floor unsettled. Settle only exact
        // already-dispatched original reservations from that trusted receipt.
        let mut transitions = Vec::new();
        for (scope, operation, transition, decision) in candidates {
            match decision {
                BudgetDecision::Replay(_) => {}
                BudgetDecision::Uncertain(reservation)
                    if operation.as_ref().is_some_and(|op| op.dispatched) =>
                {
                    let op = operation
                        .ok_or_else(|| invalid("missing original dispatched operation"))?;
                    transitions.push((
                        scope,
                        vec![settle(
                            transition.summary,
                            op,
                            &reservation,
                            receipt.clone(),
                            now,
                        )?],
                    ));
                }
                _ => {
                    return Ok((
                        BudgetGroupDecision::Uncertain {
                            scope,
                            original_request: operation
                                .filter(|op| op.dispatched)
                                .map(|op| op.request),
                        },
                        vec![],
                    ));
                }
            }
        }
        return Ok((BudgetGroupDecision::Replay(receipt), transitions));
    }
    if let Some((scope, denial)) = denied {
        // Keep the denial evidence, but do not persist successful provisional
        // reservations on the other floors.
        let transition = candidates
            .into_iter()
            .find(|(s, ..)| s == &scope)
            .ok_or_else(|| invalid("missing denied budget floor"))?
            .2;
        return Ok((
            BudgetGroupDecision::Denied {
                scope: scope.clone(),
                phase: BudgetDenialPhase::Reserve,
                denial,
            },
            vec![(scope, vec![transition])],
        ));
    }
    let has_fresh = candidates
        .iter()
        .any(|(_, _, _, d)| matches!(d, BudgetDecision::Granted(_)));
    let mut reservations = Vec::new();
    let mut transitions = Vec::new();
    for (scope, old, transition, decision) in candidates {
        let reservation = match decision {
            BudgetDecision::Granted(r) | BudgetDecision::Uncertain(r) => r,
            _ => return Err(invalid("unexpected budget group decision")),
        };
        let operation = transition
            .operation
            .clone()
            .or(old)
            .ok_or_else(|| invalid("missing budget group operation"))?;
        let (claimed, decision) = claim(transition.summary.clone(), operation, &reservation, now)?;
        match decision {
            BudgetClaim::Dispatch => {}
            BudgetClaim::Uncertain if controlled_resume && !has_fresh => {
                let summary = &claimed.summary;
                let denial = summary.blocked.clone().or_else(|| {
                    summary
                        .deadline_ms
                        .filter(|deadline| summary.last_seen_ms >= *deadline)
                        .map(|_| denial("deadline_exceeded", "duration"))
                });
                if let Some(denial) = denial {
                    return Ok((
                        BudgetGroupDecision::Denied {
                            scope,
                            phase: BudgetDenialPhase::Resume,
                            denial,
                        },
                        vec![],
                    ));
                }
            }
            BudgetClaim::Uncertain => {
                return Ok((
                    BudgetGroupDecision::Uncertain {
                        scope,
                        original_request: Some(reservation.request.clone()),
                    },
                    vec![],
                ));
            }
            BudgetClaim::Denied(denial) => {
                return Ok((
                    BudgetGroupDecision::Denied {
                        scope,
                        phase: BudgetDenialPhase::Claim,
                        denial,
                    },
                    vec![],
                ));
            }
            BudgetClaim::Replay(_) => {
                return Err(invalid("budget group claim unexpectedly replayed"));
            }
        }
        reservations.push(reservation);
        transitions.push((scope, vec![transition, claimed]));
    }
    Ok((BudgetGroupDecision::Ready(reservations), transitions))
}

pub(super) fn invalid(message: impl Into<String>) -> Error {
    Error::Checkpoint(message.into())
}
pub(super) fn page_limit(limit: usize) -> Result<(), Error> {
    if (1..=1000).contains(&limit) {
        Ok(())
    } else {
        Err(invalid("budget event limit must be 1..=1000"))
    }
}

// The same original provider and child-group receipts are constructed by
// every authority. Returning None is a verified replay, never redispatch.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(super) fn cancelled_task_transition(
    root: BudgetSummary,
    op: Operation,
    proof: &ModelReconciliation,
    group_receipt: &crate::composition::ChildGroupReceipt,
    is_model: bool,
    now: u64,
) -> Result<Option<Transition>, Error> {
    let ticket = &proof.ticket;
    let reservation = BudgetReservation {
        scope: root.spec.scope.clone(),
        request: op.request.clone(),
    };
    if !op.dispatched {
        return Err(invalid("cancelled task has no dispatch claim"));
    }
    let mut used = op.request.reserve;
    let value = if is_model {
        if op.request.activity != BudgetActivity::Operation
            || used.model_calls == 0
            || op.request.fingerprint != ticket.request.request_fingerprint
        {
            return Err(invalid("cancelled model claim changed"));
        }
        if let ModelReconciliationResult::Completed { response } = &proof.result {
            used.input_tokens = response.input_tokens;
            used.output_tokens = response.output_tokens;
        }
        serde_json::to_value(model::CachedModel::Stopped {
            reason: "cancelled".into(),
            accounting: match &proof.result {
                ModelReconciliationResult::Completed { .. } => "reconciled_provider_usage",
                ModelReconciliationResult::Failed { .. } => "reserved_upper_bound",
            }
            .into(),
            failure_usage: None,
            partial_usage: None,
        })
        .map_err(|_| invalid("cancelled task evidence encoding"))?
    } else {
        if op.request.activity != BudgetActivity::Child
            || used
                != (BudgetCost {
                    child_calls: 1,
                    ..Default::default()
                })
        {
            return Err(invalid("cancelled child control claim changed"));
        }
        serde_json::to_value(group_receipt)
            .map_err(|_| invalid("cancelled task evidence encoding"))?
    };
    let receipt = BudgetReceipt { used, value };
    if let Some(old) = &op.receipt {
        // A pre-upgrade transaction may have committed just before its final
        // acknowledgement. Verify its original receipt and finish the acknowledgement.
        let legacy = if is_model
            && old.value.get("accounting").and_then(Value::as_str)
                == Some("reconciled_after_cancel")
        {
            let mut original = receipt.clone();
            *original
                .value
                .get_mut("accounting")
                .ok_or_else(|| invalid("missing accounting for cancelled model"))? =
                "reconciled_after_cancel".into();
            original.used.input_tokens = used.input_tokens.max(op.request.reserve.input_tokens);
            original.used.output_tokens = used.output_tokens.max(op.request.reserve.output_tokens);
            old == &original
        } else {
            false
        };
        if old != &receipt && !legacy {
            return Err(invalid("cancelled task has a different settlement"));
        }
        Ok(None)
    } else {
        Ok(Some(settle(root, op, &reservation, receipt, now)?))
    }
}

// Primitive Hook accounting is shared across durable authorities. A report
// may promote an original reservation only while atomically settling it;
// this transition never grants external IO.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) enum PrimitiveState {
    Undispatched,
    Uncertain,
    Recorded(BudgetReceipt),
}
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(super) fn inspect_primitive_operations(
    operations: &[Option<Operation>],
    id: &str,
    fingerprint: &str,
) -> Result<PrimitiveState, Error> {
    let mut receipt: Option<BudgetReceipt> = None;
    let mut claimed = false;
    let mut missing = false;
    for op in operations {
        let Some(op) = op else {
            missing = true;
            continue;
        };
        if op.request.operation_id != id
            || op.request.fingerprint != fingerprint
            || op.request.reserve
                != (BudgetCost {
                    tool_calls: 1,
                    ..Default::default()
                })
            || op.request.activity != BudgetActivity::Operation
            || op.request.unbounded_tokens
        {
            return Err(invalid("Hook primitive budget request changed"));
        }
        claimed |= op.dispatched;
        if let Some(recorded) = &op.receipt {
            if recorded.used
                != (BudgetCost {
                    tool_calls: 1,
                    ..Default::default()
                })
                || receipt.as_ref().is_some_and(|old| old != recorded)
            {
                return Err(invalid("Hook primitive budget receipts disagree"));
            }
            receipt = Some(recorded.clone());
        }
    }
    if let Some(receipt) = receipt {
        if missing {
            return Err(invalid("Hook receipt lost a reservation floor"));
        }
        Ok(PrimitiveState::Recorded(receipt))
    } else if !missing && claimed {
        Ok(PrimitiveState::Uncertain)
    } else {
        Ok(PrimitiveState::Undispatched)
    }
}
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(super) fn authorize_primitive_settlement(
    state: PrimitiveState,
    empty: bool,
    receipt: &BudgetReceipt,
    operator: bool,
) -> Result<(), Error> {
    match state {
        PrimitiveState::Recorded(old) if old != *receipt => {
            Err(invalid("recorded Hook result cannot be replaced"))
        }
        PrimitiveState::Recorded(_) => Ok(()),
        PrimitiveState::Uncertain if operator => Ok(()),
        _ if empty => Ok(()),
        _ => Err(invalid("Hook effect has no original dispatch claim")),
    }
}
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(super) fn settle_primitive_transition(
    root: BudgetSummary,
    mut op: Operation,
    scope: &BudgetScope,
    receipt: &BudgetReceipt,
    operator: bool,
    now: u64,
) -> Result<Transition, Error> {
    if !op.dispatched {
        if !operator {
            return Err(invalid("Hook receipt lacks an original claim"));
        }
        op.dispatched = true;
    }
    let reservation = BudgetReservation {
        scope: scope.clone(),
        request: op.request.clone(),
    };
    let mut transition = settle(root, op, &reservation, receipt.clone(), now)?;
    if operator && let Some(event) = transition.event.as_mut() {
        event.kind = "reconciled".into();
    }
    Ok(transition)
}

#[cfg(test)]
mod reserve_order_tests {
    use super::*;

    fn spec() -> BudgetSpec {
        BudgetSpec {
            scope: BudgetScope {
                root_run_id: "root".into(),
                identity: "scope".into(),
            },
            limits: BudgetLimits {
                max_tool_calls: Some(10),
                ..Default::default()
            },
        }
    }
    fn request() -> BudgetRequest {
        BudgetRequest {
            operation_id: "op".into(),
            fingerprint: "fp".into(),
            reserve: BudgetCost {
                tool_calls: 1,
                ..Default::default()
            },
            depth: 0,
            activity: BudgetActivity::Operation,
            unbounded_tokens: false,
        }
    }

    #[test]
    fn blocked_scope_with_saturated_usage_denies_instead_of_overflowing() {
        let spec = spec();
        let mut summary = enroll(&spec, None, 0).unwrap();
        summary.used.tool_calls = u64::MAX;
        summary.reserved.tool_calls = 1;
        summary.blocked = Some(denial("actual_usage_exceeded_reservation", "usage_bound"));
        let transition = reserve(&spec, Some(summary), None, &request(), 1).unwrap();
        match transition.decision {
            Some(BudgetDecision::Denied(denied)) => {
                assert_eq!(denied.reason, "actual_usage_exceeded_reservation")
            }
            other => panic!("expected recorded denial, got {other:?}"),
        }
    }

    #[test]
    fn unblocked_projection_overflow_is_still_an_error() {
        let spec = spec();
        let mut summary = enroll(&spec, None, 0).unwrap();
        summary.used.tool_calls = u64::MAX;
        summary.reserved.tool_calls = 1;
        assert!(reserve(&spec, Some(summary), None, &request(), 1).is_err());
    }
}
