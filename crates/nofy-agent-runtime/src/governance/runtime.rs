use super::*;
use crate::{RunContext, events::RunLineage};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[derive(Clone)]
pub(crate) struct BudgetEntry {
    pub store: Arc<dyn BudgetStore>,
    pub spec: BudgetSpec,
}
#[derive(Clone, Default)]
pub(crate) struct BudgetControl {
    pub entries: Vec<BudgetEntry>,
    pub aliases: std::collections::BTreeMap<String, String>,
    pub retry: ModelRetryPolicy,
    pub recovery_window: Option<ModelRecoveryWindow>,
    pub expired: Arc<AtomicBool>,
    pub depth: u32,
}
#[derive(Clone)]
pub(crate) struct SupervisedBudgetBackend {
    pub root_run_id: String,
    /// Set only by the supervisor after fenced session membership admission.
    pub ledger_root_run_id: String,
    /// Frozen background depth; the execution thread is not a new task.
    pub resource_depth: u32,
    pub store: Arc<dyn BudgetStore>,
}
pub(crate) struct RunBudgetGuard(Option<tokio::task::JoinHandle<()>>);
impl Drop for RunBudgetGuard {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}

pub(crate) async fn prepare(
    profiles: &[Arc<GovernanceProfile>],
    context: &mut RunContext,
    durable_run: bool,
) -> Result<RunBudgetGuard, Error> {
    let inherited = context.capabilities.get::<BudgetControl>();
    if inherited.is_none() && profiles.is_empty() {
        return Ok(RunBudgetGuard(None));
    }
    let mut control = inherited
        .as_deref()
        .cloned()
        .unwrap_or_else(|| BudgetControl {
            retry: ModelRetryPolicy {
                max_attempts: u32::MAX,
                base_delay_ms: 0,
                max_delay_ms: 60_000,
            },
            depth: context
                .capabilities
                .get::<SupervisedBudgetBackend>()
                .map_or(0, |b| b.resource_depth),
            ..Default::default()
        });
    let root = context.capabilities.get::<RunLineage>().map_or_else(
        || context.run_id.clone(),
        |lineage| lineage.root_run_id.clone(),
    );
    for profile in profiles {
        let mut store = profile.resource.store.clone();
        let mut ledger_root = root.clone();
        if let Some(supervised) = context.capabilities.get::<SupervisedBudgetBackend>() {
            if supervised.root_run_id != root
                || store.storage_identity().is_none()
                || store.storage_identity() != supervised.store.storage_identity()
            {
                return Err(Error::Composition(
                    "supervised budgets must share the root checkpoint storage".into(),
                ));
            }
            store = supervised.store.clone();
            ledger_root = supervised.ledger_root_run_id.clone();
        }
        if durable_run && !store.is_durable() {
            return Err(Error::Composition(
                "durable run requires a durable budget ledger".into(),
            ));
        }
        let ledger_identity = control
            .aliases
            .get(&profile.identity)
            .cloned()
            .unwrap_or_else(|| profile.ledger_identity.clone());
        if profile.ledger_identity != profile.identity && profile.ledger_identity != ledger_identity
        {
            return Err(Error::Composition(
                "inherited live budget binding changed".into(),
            ));
        }
        for alias in &profile.profile_aliases {
            if control
                .aliases
                .get(alias)
                .is_some_and(|old| old != &ledger_identity)
            {
                return Err(Error::Composition(
                    "budget aliases would merge distinct ledgers".into(),
                ));
            }
            control
                .aliases
                .insert(alias.clone(), ledger_identity.clone());
        }
        let scope = BudgetScope {
            root_run_id: ledger_root,
            identity: ledger_identity,
        };
        let limits = match store.inspect(&scope).await? {
            Some(existing) if existing.amended => {
                super::effective_limits(&existing.spec.limits, &profile.resource.ceilings)?
            }
            _ => profile.limits.clone(),
        };
        let spec = BudgetSpec { scope, limits };
        // An inherited ledger's current specification is authoritative.
        if control
            .entries
            .iter()
            .any(|entry| entry.spec.scope == spec.scope)
        {
            continue;
        }
        control.entries.push(BudgetEntry { store, spec });
        if let Some(window) = &profile.recovery_window {
            control.recovery_window = Some(
                control
                    .recovery_window
                    .as_ref()
                    .map_or_else(|| window.clone(), |existing| existing.intersect(window)),
            );
        }
        control.retry.max_attempts = control.retry.max_attempts.min(profile.retry.max_attempts);
        control.retry.base_delay_ms = control.retry.base_delay_ms.max(profile.retry.base_delay_ms);
        control.retry.max_delay_ms = control.retry.max_delay_ms.min(profile.retry.max_delay_ms);
        control.retry.base_delay_ms = control.retry.base_delay_ms.min(control.retry.max_delay_ms);
    }
    control
        .entries
        .sort_by(|left, right| left.spec.scope.cmp(&right.spec.scope));
    let mut remaining = None::<u64>;
    for entry in &control.entries {
        if durable_run && !entry.store.is_durable() {
            return Err(Error::Composition(
                "inherited budget ledger is not durable".into(),
            ));
        }
        let summary = tokio::select! { biased;
            _ = context.cancel.cancelled() => return Err(Error::Cancelled),
            result = entry.store.enroll(&entry.spec) => result?,
        };
        if let Some(denial) = &summary.blocked {
            BudgetStopRecorder::ledger_denied(
                context,
                BudgetDenialPhase::Enroll,
                &entry.spec.scope,
                denial,
            );
            return Err(Error::BudgetExceeded);
        }
        if let Some(deadline) = summary.deadline_ms {
            let available = deadline.saturating_sub(summary.last_seen_ms);
            if available == 0 {
                BudgetStopRecorder::ledger_denied(
                    context,
                    BudgetDenialPhase::Enroll,
                    &entry.spec.scope,
                    &BudgetDenial {
                        reason: "deadline_exceeded".into(),
                        dimension: "duration".into(),
                    },
                );
                return Err(Error::BudgetExceeded);
            }
            remaining = Some(remaining.map_or(available, |current| current.min(available)));
        }
    }
    context.cancel = context.cancel.child_token();
    let timer = remaining.map(|remaining| {
        let cancel = context.cancel.clone();
        let expired = control.expired.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(remaining)).await;
            expired.store(true, Ordering::SeqCst);
            cancel.cancel();
        })
    });
    context.capabilities.insert(control);
    let guard = RunBudgetGuard(timer);
    if let Some(supervised) = context.capabilities.get::<SupervisedBudgetBackend>()
        && supervised.resource_depth > 0
        && supervised.root_run_id == context.run_id
    {
        // Background execution has a distinct native lifecycle. Hold its
        // logical child reservation until the authoritative job becomes
        // terminal (including a trusted abandonment), not until this worker
        // yields or relinquishes its lease. No ancestor-held operation slot.
        let request = super::background_lifecycle_request(
            &context.run_id,
            &supervised.ledger_root_run_id,
            supervised.resource_depth,
        )?;
        match reserve(
            context,
            &request.operation_id,
            &request.fingerprint,
            request.reserve,
            request.activity,
            false,
            true,
        )
        .await?
        {
            GroupAdmission::Ready(_held) => {
                // No business effect here. Native terminal job receipt
                // settles the same start, including after recovery.
            }
            GroupAdmission::Replay(_) => {
                return Err(Error::Checkpoint(
                    "background lifecycle already terminal".into(),
                ));
            }
        }
    }
    Ok(guard)
}
pub(crate) fn cancellation(context: &RunContext) -> Error {
    if context
        .capabilities
        .get::<BudgetControl>()
        .is_some_and(|control| control.expired.load(Ordering::SeqCst))
    {
        BudgetStopRecorder::record(context, BudgetStopReason::InheritedDeadline);
        Error::BudgetExceeded
    } else {
        Error::Cancelled
    }
}
#[derive(Clone)]
pub(crate) struct HeldBudget {
    pub entry: BudgetEntry,
    pub reservation: BudgetReservation,
    stop: Option<Arc<BudgetStopRecorder>>,
    activity: Option<Arc<super::capacity::Attempt>>,
    remote_heartbeat: Option<Arc<super::capacity::RemoteHeartbeat>>,
}
pub(crate) enum GroupAdmission {
    Ready(Vec<HeldBudget>),
    Replay(BudgetReceipt),
}

// A resumable controller's own tool charge cannot be released by waiting for
// its descendant to finish. Track only live synchronous ancestors, not all
// outstanding charges in the ledger; unrelated or lost claims may settle.
#[derive(Clone, Default)]
struct AncestorToolCharges(Vec<std::sync::Weak<ControllerCharge>>);
struct ControllerCharge {
    scopes: Vec<BudgetScope>,
    live: AtomicBool,
}
pub(super) struct ControllerChargeGuard(Arc<ControllerCharge>);
impl Drop for ControllerChargeGuard {
    fn drop(&mut self) {
        self.0.live.store(false, Ordering::Release);
    }
}

pub(super) fn bind_controller_charge(
    context: &mut RunContext,
    held: &[HeldBudget],
) -> ControllerChargeGuard {
    let charge = Arc::new(ControllerCharge {
        scopes: held
            .iter()
            .filter(|item| {
                item.reservation.request().activity == BudgetActivity::None
                    && item.reservation.request().reserve.tool_calls == 1
            })
            .map(|item| item.entry.spec.scope.clone())
            .collect(),
        live: AtomicBool::new(true),
    });
    let mut ancestors = context
        .capabilities
        .get::<AncestorToolCharges>()
        .as_deref()
        .cloned()
        .unwrap_or_default();
    ancestors.0.retain(|claim| claim.strong_count() > 0);
    if !charge.scopes.is_empty() {
        ancestors.0.push(Arc::downgrade(&charge));
        context.capabilities.insert(ancestors);
    }
    ControllerChargeGuard(charge)
}

async fn ancestor_tool_limit(
    context: &RunContext,
    store: &Arc<dyn BudgetStore>,
    scope: &BudgetScope,
    request: &BudgetRequest,
) -> Result<bool, Error> {
    let Some(ancestors) = context.capabilities.get::<AncestorToolCharges>() else {
        return Ok(false);
    };
    if request.reserve.tool_calls == 0 {
        return Ok(false);
    }
    let charges = ancestors
        .0
        .iter()
        .filter_map(std::sync::Weak::upgrade)
        .collect::<Vec<_>>();
    let count = || {
        charges
            .iter()
            .filter(|charge| charge.live.load(Ordering::Acquire) && charge.scopes.contains(scope))
            .count() as u64
    };
    if count() == 0 {
        return Ok(false);
    }
    let Some(summary) = super::await_resource(context, store.inspect(scope)).await? else {
        return Err(Error::Checkpoint("controller budget scope missing".into()));
    };
    // Recheck the live proof after the async read, including when a copy of
    // the context escaped a controller. This is a denial classification,
    // never an admission or a release of resources.
    let count = count();
    Ok(count != 0
        && summary.reserved.tool_calls >= count
        && summary.spec.limits.max_tool_calls.is_some_and(|limit| {
            summary
                .used
                .tool_calls
                .saturating_add(count)
                .saturating_add(request.reserve.tool_calls)
                > limit
        }))
}

pub(crate) async fn reserve(
    context: &RunContext,
    operation_id: &str,
    fingerprint: &str,
    cost: BudgetCost,
    activity: BudgetActivity,
    unbounded_tokens: bool,
    controlled_resume: bool,
) -> Result<GroupAdmission, Error> {
    let Some(control) = context.capabilities.get::<BudgetControl>() else {
        return Ok(GroupAdmission::Ready(vec![]));
    };
    if context.cancel.is_cancelled() {
        return Err(cancellation(context));
    }
    let mut entries = control.entries.clone();
    entries.sort_by(|a, b| a.spec.scope.cmp(&b.spec.scope));
    let Some(first) = entries.first() else {
        return Ok(GroupAdmission::Ready(vec![]));
    };
    if entries
        .iter()
        .any(|entry| !same_store(&first.store, &entry.store))
    {
        return Err(Error::Composition(
            "all applicable budget floors must share one atomic authority".into(),
        ));
    }
    let specs = entries.iter().map(|e| e.spec.clone()).collect::<Vec<_>>();
    let request = BudgetRequest {
        operation_id: operation_id.into(),
        fingerprint: fingerprint.into(),
        reserve: cost,
        depth: control.depth,
        activity,
        unbounded_tokens,
    };
    let mut rechecked_unobserved = false;
    let mut remote_backoff_ms = 50u64;
    loop {
        if context.cancel.is_cancelled() {
            return Err(cancellation(context));
        }
        let activity_guards = entries
            .iter()
            .map(|entry| super::capacity::track(&entry.store, &entry.spec, activity))
            .collect::<Result<Vec<_>, _>>()?;
        // Subscribe before admission so a concurrent settlement cannot be
        // lost between an observation and the asynchronous wait.
        let signals = activity_guards
            .iter()
            .map(|guard| guard.as_ref().map(|g| g.signal()))
            .collect::<Vec<_>>();
        let mut changes = signals
            .iter()
            .map(|signal| signal.as_ref().map(|s| s.subscribe()))
            .collect::<Vec<_>>();
        let decision = first
            .store
            .admit_group(&specs, &request, controlled_resume)
            .await?;
        match decision {
            BudgetGroupDecision::Ready(reservations) => {
                if reservations.len() != entries.len()
                    || reservations.iter().zip(&entries).any(|(r, e)| {
                        r.scope() != &e.spec.scope
                            || !(super::fingerprint::same_child_request(r.request(), &request)
                                || (controlled_resume
                                    && super::engine::same_dispatched_model_identity(
                                        r.request(),
                                        &request,
                                    )))
                    })
                {
                    return Err(Error::Checkpoint(
                        "budget group returned mismatched authority".into(),
                    ));
                }
                if !controlled_resume
                    && unbounded_tokens
                    && specs.iter().any(|s| {
                        s.limits.max_input_tokens.is_some()
                            || s.limits.max_output_tokens.is_some()
                            || s.limits.max_total_tokens.is_some()
                    })
                {
                    return Err(Error::Composition(
                        "hard token budgets require an installed model request bound".into(),
                    ));
                }
                for guard in activity_guards.iter().flatten() {
                    guard.activate();
                }
                let tracked = reservations
                    .iter()
                    .zip(&activity_guards)
                    .filter_map(|(r, g)| g.is_some().then_some(r.clone()))
                    .collect::<Vec<_>>();
                let remote_heartbeat = super::capacity::heartbeat(first.store.clone(), tracked);
                return Ok(GroupAdmission::Ready(
                    entries
                        .into_iter()
                        .zip(reservations)
                        .zip(activity_guards)
                        .map(|((entry, reservation), activity)| HeldBudget {
                            entry,
                            reservation,
                            stop: BudgetStopRecorder::current(context),
                            activity,
                            remote_heartbeat: remote_heartbeat.clone(),
                        })
                        .collect(),
                ));
            }
            BudgetGroupDecision::Replay(receipt) => return Ok(GroupAdmission::Replay(receipt)),
            BudgetGroupDecision::Denied {
                scope,
                phase,
                denial,
            } => {
                if super::capacity::temporary(&denial) {
                    if ancestor_tool_limit(context, &first.store, &scope, &request).await? {
                        BudgetStopRecorder::ledger_denied(
                            context,
                            phase,
                            &scope,
                            &BudgetDenial {
                                reason: "limit_exceeded".into(),
                                dimension: "tool_calls".into(),
                            },
                        );
                        return Err(Error::BudgetExceeded);
                    }
                    let position = entries.iter().position(|entry| entry.spec.scope == scope);
                    // A failed admission does not own any capacity. Release
                    // our own mark before deciding if other work can settle.
                    drop(activity_guards);
                    if let Some((signal, change)) = position
                        .and_then(|i| signals.get(i)?.as_ref().zip(changes.get_mut(i)?.as_mut()))
                    {
                        // Any committed operation change since admission
                        // began merits a fresh check before sleeping.
                        if change.has_changed().unwrap_or(false) {
                            rechecked_unobserved = false;
                            continue;
                        }
                        if signal.count() > 0 {
                            rechecked_unobserved = false;
                            tokio::select! {biased;
                                _=context.cancel.cancelled()=>return Err(cancellation(context)),
                                result=change.changed()=>{result.map_err(|_|Error::Checkpoint("capacity signal lost".into()))?;}
                            }
                            continue;
                        }
                    }
                    // Native proof allows waiting across processes. The
                    // proof only says a worker is current, not that an
                    // external provider stopped. Expiry cannot release it.
                    if first.store.tracks_capacity_liveness()
                        && crate::governance::await_resource(
                            context,
                            first.store.has_live_capacity(&scope),
                        )
                        .await?
                    {
                        rechecked_unobserved = false;
                        let observation =
                            crate::governance::await_resource(context, first.store.inspect(&scope))
                                .await?;
                        loop {
                            tokio::select! {biased;
                                _=context.cancel.cancelled()=>return Err(cancellation(context)),
                                _=tokio::time::sleep(std::time::Duration::from_millis(remote_backoff_ms))=>{}
                            }
                            remote_backoff_ms = (remote_backoff_ms * 2).min(500);
                            // Read while capacity is unchanged. Do not turn
                            // every remote heartbeat poll into another durable
                            // admission denial or a fresh logical operation.
                            let current = crate::governance::await_resource(
                                context,
                                first.store.inspect(&scope),
                            )
                            .await?;
                            if current != observation
                                || !crate::governance::await_resource(
                                    context,
                                    first.store.has_live_capacity(&scope),
                                )
                                .await?
                            {
                                break;
                            }
                        }
                        continue;
                    }
                    // Close the race where a settlement committed just before
                    // observation. Never spin on a durable unknown reservation.
                    if !rechecked_unobserved {
                        rechecked_unobserved = true;
                        tokio::task::yield_now().await;
                        continue;
                    }
                    return Err(Error::GovernancePaused(serde_json::json!({
                        "kind":"budget_reservation_unresolved","operation_id":operation_id,"scope":scope,"dimension":denial.dimension
                    })));
                }
                BudgetStopRecorder::ledger_denied(context, phase, &scope, &denial);
                return Err(Error::BudgetExceeded);
            }
            BudgetGroupDecision::Uncertain {
                scope,
                original_request,
            } => {
                return Err(Error::GovernancePaused(
                    serde_json::json!({"kind":"budget_uncertain","operation_id":operation_id,"scope":scope,
                        "original_reservation":original_request.as_ref().map(|r|r.reserve),
                        "original_unbounded_tokens":original_request.as_ref().map(|r|r.unbounded_tokens)
                    }),
                ));
            }
        }
    }
}
fn same_store(left: &Arc<dyn BudgetStore>, right: &Arc<dyn BudgetStore>) -> bool {
    Arc::ptr_eq(left, right)
        || left
            .storage_identity()
            .is_some_and(|id| right.storage_identity().as_ref() == Some(&id))
}

pub(crate) fn supports_deferral(held: &[HeldBudget]) -> bool {
    held.first().is_some_and(|first| {
        first.entry.store.supports_model_deferral()
            && held
                .iter()
                .all(|item| same_store(&first.entry.store, &item.entry.store))
    })
}
pub(crate) async fn defer_model_accounting(
    held: &[HeldBudget],
    proof: &ModelDeferral,
) -> Result<(), Error> {
    let first = held
        .first()
        .filter(|_| supports_deferral(held))
        .ok_or_else(|| {
            Error::Composition("model deferral requires a native atomic authority".into())
        })?;
    let reservations = held
        .iter()
        .map(|item| item.reservation.clone())
        .collect::<Vec<_>>();
    let summaries = first
        .entry
        .store
        .defer_model_group(&reservations, proof)
        .await?;
    if summaries.len() != held.len()
        || summaries
            .iter()
            .zip(held)
            .any(|(s, item)| s.spec.scope != item.entry.spec.scope)
    {
        return Err(Error::Checkpoint(
            "model deferral returned mismatched authority".into(),
        ));
    }
    for item in held {
        if let Some(activity) = &item.activity {
            activity.release();
        }
        if let Some(heartbeat) = &item.remote_heartbeat {
            heartbeat.stop();
        }
    }
    Ok(())
}

/// Recover an old closed journal without new admission or an active capacity
/// guard. The exact persisted original floors and native storage identity
/// are authoritative, not the current model bound or budget deadline.
pub(crate) async fn defer_orphaned_accounting(
    context: &RunContext,
    intent: &crate::model::physical::RetiredAccountingIntent,
) -> Result<(), Error> {
    let control = context
        .capabilities
        .get::<BudgetControl>()
        .ok_or_else(|| Error::Composition("orphaned budget authority missing".into()))?;
    let first = control
        .entries
        .first()
        .ok_or_else(|| Error::Composition("orphaned budget authority missing".into()))?;
    if !first.store.supports_model_deferral()
        || intent.unmetered
        || intent.store_identity.is_none()
        || first.store.storage_identity() != intent.store_identity
        || control
            .entries
            .iter()
            .any(|entry| !same_store(&first.store, &entry.store))
        || intent.floors.iter().any(|(scope, _)| {
            !control
                .entries
                .iter()
                .any(|entry| entry.spec.scope == *scope)
        })
    {
        return Err(Error::Checkpoint(
            "orphaned original budget authority changed".into(),
        ));
    }
    let reservations = intent
        .floors
        .iter()
        .map(|(scope, request)| BudgetReservation {
            scope: scope.clone(),
            request: request.clone(),
        })
        .collect::<Vec<_>>();
    let summaries = first
        .store
        .defer_model_group(&reservations, &intent.proof)
        .await?;
    if summaries.len() != reservations.len()
        || summaries
            .iter()
            .zip(&reservations)
            .any(|(summary, reservation)| &summary.spec.scope != reservation.scope())
    {
        return Err(Error::Checkpoint(
            "orphaned accounting returned mismatched authority".into(),
        ));
    }
    Ok(())
}

pub(crate) async fn settle(held: &[HeldBudget], receipt: BudgetReceipt) -> Result<(), Error> {
    let Some(first) = held.first() else {
        return Ok(());
    };
    if held
        .iter()
        .any(|item| !same_store(&first.entry.store, &item.entry.store))
    {
        return Err(Error::Composition(
            "all applicable budget floors must share one atomic authority".into(),
        ));
    }
    let reservations = held
        .iter()
        .map(|item| item.reservation.clone())
        .collect::<Vec<_>>();
    let summaries = first
        .entry
        .store
        .settle_group(&reservations, receipt)
        .await?;
    if summaries.len() != held.len()
        || summaries
            .iter()
            .zip(held)
            .any(|(s, item)| s.spec.scope != item.entry.spec.scope)
    {
        return Err(Error::Checkpoint(
            "budget settlement returned mismatched authority".into(),
        ));
    }
    let mut blocked = false;
    for (summary, item) in summaries.iter().zip(held) {
        if let Some(activity) = &item.activity {
            activity.release();
        }
        if let Some(heartbeat) = &item.remote_heartbeat {
            heartbeat.stop();
        }

        if let Some(denial) = &summary.blocked {
            blocked = true;
            if let Some(stop) = &item.stop {
                stop.observe_ledger(BudgetDenialPhase::Settle, &item.entry.spec.scope, denial);
            }
        }
    }
    if blocked {
        Err(Error::BudgetExceeded)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod capacity_tests {
    use super::*;
    fn fixture(max_calls: u64) -> (Arc<InMemoryBudgetStore>, BudgetSpec, RunContext) {
        let store = Arc::new(InMemoryBudgetStore::default());
        let spec = BudgetSpec {
            scope: BudgetScope {
                root_run_id: "capacity-test".into(),
                identity: "root".into(),
            },
            limits: BudgetLimits {
                max_model_calls: Some(max_calls),
                max_concurrent_operations: Some(1),
                ..Default::default()
            },
        };
        let mut ctx = RunContext::new("thread", "run");
        ctx.capabilities.insert(BudgetControl {
            entries: vec![BudgetEntry {
                store: store.clone(),
                spec: spec.clone(),
            }],
            ..Default::default()
        });
        (store, spec, ctx)
    }
    fn cost() -> BudgetCost {
        BudgetCost {
            model_calls: 1,
            ..Default::default()
        }
    }
    async fn start(ctx: &RunContext, id: &str) -> Result<GroupAdmission, Error> {
        reserve(ctx, id, id, cost(), BudgetActivity::Operation, false, false).await
    }
    fn ready(result: GroupAdmission) -> Vec<HeldBudget> {
        match result {
            GroupAdmission::Ready(held) => held,
            _ => panic!("fresh group expected"),
        }
    }
    async fn wait_until_denied(store: &InMemoryBudgetStore, spec: &BudgetSpec, id: &str) {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if store
                    .events(&spec.scope, 0, 64)
                    .await
                    .unwrap()
                    .iter()
                    .any(|e| e.operation_id == id && e.kind == "denied")
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn live_capacity_waits_wakes_then_true_exhaustion_stops() {
        let (store, spec, ctx) = fixture(2);
        let first = ready(start(&ctx, "first").await.unwrap());
        let other = ctx.clone();
        let task = tokio::spawn(async move { start(&other, "second").await });
        wait_until_denied(&store, &spec, "second").await;
        assert!(!task.is_finished());
        settle(
            &first,
            BudgetReceipt {
                used: cost(),
                value: serde_json::json!("first"),
            },
        )
        .await
        .unwrap();
        let second = ready(
            tokio::time::timeout(std::time::Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
        );
        settle(
            &second,
            BudgetReceipt {
                used: cost(),
                value: serde_json::json!("second"),
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            start(&ctx, "third").await,
            Err(Error::BudgetExceeded)
        ));
        let summary = store.inspect(&spec.scope).await.unwrap().unwrap();
        assert_eq!(summary.used.model_calls, 2);
        assert_eq!(summary.reserved, BudgetCost::default());
        assert_eq!(summary.operation_count, 2);
    }
    #[tokio::test]
    async fn live_controller_charge_is_hard_only_for_its_synchronous_descendant() {
        let (store, mut spec, mut ctx) = fixture(2);
        spec.limits.max_tool_calls = Some(2);
        ctx.capabilities.insert(BudgetControl {
            entries: vec![BudgetEntry {
                store: store.clone(),
                spec: spec.clone(),
            }],
            ..Default::default()
        });
        let cost = BudgetCost {
            tool_calls: 1,
            ..Default::default()
        };
        let controller = ready(
            reserve(
                &ctx,
                "controller",
                "controller",
                cost,
                BudgetActivity::None,
                false,
                true,
            )
            .await
            .unwrap(),
        );
        let mut descendant = ctx.clone();
        let guard = bind_controller_charge(&mut descendant, &controller);
        let first = ready(
            reserve(
                &descendant,
                "first",
                "first",
                cost,
                BudgetActivity::Operation,
                false,
                false,
            )
            .await
            .unwrap(),
        );
        settle(
            &first,
            BudgetReceipt {
                used: cost,
                value: Value::Null,
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            reserve(
                &descendant,
                "second",
                "second",
                cost,
                BudgetActivity::Operation,
                false,
                false
            )
            .await,
            Err(Error::BudgetExceeded)
        ));
        // Other branches cannot assert that this charge is their ancestor.
        assert!(matches!(reserve(&ctx, "peer", "peer", cost,
            BudgetActivity::Operation, false, false).await,
            Err(Error::GovernancePaused(reason)) if reason["kind"] == "budget_reservation_unresolved"));
        // A captured context cannot turn a lost controller into a live proof.
        drop(guard);
        assert!(matches!(reserve(&descendant, "escaped", "escaped", cost,
            BudgetActivity::Operation, false, false).await,
            Err(Error::GovernancePaused(reason)) if reason["kind"] == "budget_reservation_unresolved"));
        let summary = store.inspect(&spec.scope).await.unwrap().unwrap();
        assert_eq!(summary.used.tool_calls, 1);
        assert_eq!(summary.reserved.tool_calls, 1);
        assert_eq!(summary.operation_count, 2);
        settle(
            &controller,
            BudgetReceipt {
                used: cost,
                value: Value::Null,
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            reserve(
                &ctx,
                "after",
                "after",
                cost,
                BudgetActivity::Operation,
                false,
                false
            )
            .await,
            Err(Error::BudgetExceeded)
        ));
    }

    #[tokio::test]
    async fn unknown_capacity_pauses_without_fabricating_release_or_spinning() {
        let (store, spec, ctx) = fixture(4);
        // A durable claim from a lost worker is not a live signal.
        let unknown = BudgetRequest {
            operation_id: "unknown".into(),
            fingerprint: "unknown".into(),
            reserve: cost(),
            depth: 0,
            activity: BudgetActivity::Operation,
            unbounded_tokens: false,
        };
        assert!(matches!(
            store
                .admit_group(std::slice::from_ref(&spec), &unknown, false)
                .await
                .unwrap(),
            BudgetGroupDecision::Ready(_)
        ));
        let child = ctx.clone();
        let child2 = ctx.clone();
        let (a, b) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(start(&child, "one"), start(&child2, "two"))
        })
        .await
        .unwrap();
        for result in [a, b] {
            assert!(
                matches!(result,Err(Error::GovernancePaused(reason)) if reason["kind"]=="budget_reservation_unresolved")
            );
        }
        let summary = store.inspect(&spec.scope).await.unwrap().unwrap();
        assert_eq!(summary.operation_count, 1);
        assert_eq!(summary.reserved.model_calls, 1);
        assert_eq!(summary.used.model_calls, 0);
    }
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn remote_worker_claim_waits_without_local_signal_and_cancellation_is_prompt() {
        use crate::{durable::SqliteStore, lease::LeaseAuthority};
        use std::time::Duration;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("capacity.sqlite");
        let a = SqliteStore::open(&path).unwrap();
        let b = SqliteStore::open(&path).unwrap();
        let lease_a = a
            .acquire_lease("worker-a".into(), "owner-a".into(), Duration::from_secs(60))
            .await
            .unwrap();
        let lease_b = b
            .acquire_lease("worker-b".into(), "owner-b".into(), Duration::from_secs(60))
            .await
            .unwrap();
        let owner = a.fenced_state(&lease_a).unwrap();
        let reader = Arc::new(b.fenced_state(&lease_b).unwrap());
        let spec = BudgetSpec {
            scope: BudgetScope {
                root_run_id: "real-shared-task".into(),
                identity: "floor".into(),
            },
            limits: BudgetLimits {
                max_concurrent_operations: Some(1),
                ..Default::default()
            },
        };
        let req = BudgetRequest {
            operation_id: "a".into(),
            fingerprint: "a".into(),
            reserve: cost(),
            depth: 0,
            activity: BudgetActivity::Operation,
            unbounded_tokens: false,
        };
        let BudgetGroupDecision::Ready(held) = owner
            .admit_group(std::slice::from_ref(&spec), &req, false)
            .await
            .unwrap()
        else {
            panic!("native first claim")
        };
        assert!(reader.has_live_capacity(&spec.scope).await.unwrap());
        let mut ctx = RunContext::new("worker-b", "second");
        ctx.capabilities.insert(BudgetControl {
            entries: vec![BudgetEntry {
                store: reader.clone(),
                spec: spec.clone(),
            }],
            ..Default::default()
        });
        let child = ctx.clone();
        let waiter = tokio::spawn(async move { start(&child, "second").await });
        tokio::time::sleep(Duration::from_millis(180)).await;
        assert!(!waiter.is_finished(), "remote worker is positively live");
        let events = reader.events(&spec.scope, 0, 64).await.unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|e| e.kind == "denied" && e.operation_id == "second")
                .count(),
            1,
            "read-only polling"
        );
        owner
            .settle_group(
                &held,
                BudgetReceipt {
                    used: cost(),
                    value: serde_json::json!("a"),
                },
            )
            .await
            .unwrap();
        let second = ready(
            tokio::time::timeout(Duration::from_secs(3), waiter)
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
        );
        assert_eq!(
            reader
                .inspect(&spec.scope)
                .await
                .unwrap()
                .unwrap()
                .active_operations,
            1
        );
        // Cancel a separate waiter while B owns the slot. It cannot claim IO.
        let mut cancelled = ctx.clone();
        cancelled.cancel = ctx.cancel.child_token();
        let token = cancelled.cancel.clone();
        let waiter = tokio::spawn(async move { start(&cancelled, "cancelled-wait").await });
        tokio::time::sleep(Duration::from_millis(70)).await;
        token.cancel();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), waiter)
                .await
                .unwrap()
                .unwrap(),
            Err(Error::Cancelled)
        ));
        settle(
            &second,
            BudgetReceipt {
                used: cost(),
                value: serde_json::json!("b"),
            },
        )
        .await
        .unwrap();
        let summary = reader.inspect(&spec.scope).await.unwrap().unwrap();
        assert_eq!(summary.used.model_calls, 2);
        assert!(summary.tracked_claims.is_empty());
        assert_eq!(summary.operation_count, 2);
    }
    #[tokio::test]
    async fn cancellation_of_waiter_never_claims_an_operation() {
        let (store, spec, ctx) = fixture(4);
        let first = ready(start(&ctx, "first").await.unwrap());
        let mut other = ctx.clone();
        other.cancel = ctx.cancel.child_token();
        let cancel = other.cancel.clone();
        let task = tokio::spawn(async move { start(&other, "waiter").await });
        wait_until_denied(&store, &spec, "waiter").await;
        cancel.cancel();
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap(),
            Err(Error::Cancelled)
        ));
        settle(
            &first,
            BudgetReceipt {
                used: cost(),
                value: serde_json::json!("first"),
            },
        )
        .await
        .unwrap();
        let summary = store.inspect(&spec.scope).await.unwrap().unwrap();
        assert_eq!(summary.operation_count, 1);
        assert_eq!(summary.used.model_calls, 1);
    }
}
