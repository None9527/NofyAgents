use super::{engine::*, *};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Default)]
struct Data {
    roots: BTreeMap<BudgetScope, BudgetSummary>,
    operations: BTreeMap<(BudgetScope, String), Operation>,
    events: Vec<(BudgetScope, BudgetEvent)>,
}
pub struct InMemoryBudgetStore {
    data: Mutex<Data>,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
}
impl Default for InMemoryBudgetStore {
    fn default() -> Self {
        Self::with_clock(Arc::new(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .min(u128::from(u64::MAX)) as u64
        }))
    }
}
impl InMemoryBudgetStore {
    pub fn with_clock(clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        Self {
            data: Mutex::default(),
            clock,
        }
    }
}
fn commit(
    data: &mut Data,
    scope: &BudgetScope,
    id: &str,
    transition: Transition,
) -> Result<(BudgetSummary, Option<BudgetDecision>), Error> {
    data.roots.insert(scope.clone(), transition.summary.clone());
    if let Some(operation) = transition.operation {
        data.operations
            .insert((scope.clone(), id.into()), operation);
    }
    if let Some(mut event) = transition.event {
        event.cursor = u64::try_from(data.events.len())
            .map_err(|_| invalid("budget event cursor overflow"))?
            .checked_add(1)
            .ok_or_else(|| invalid("budget cursor exhausted"))?;
        data.events.push((scope.clone(), event));
    }
    Ok((transition.summary, transition.decision))
}
#[async_trait::async_trait]
impl BudgetStore for InMemoryBudgetStore {
    async fn enroll(&self, spec: &BudgetSpec) -> Result<BudgetSummary, Error> {
        let mut data = self
            .data
            .lock()
            .map_err(|_| invalid("budget store poisoned"))?;
        let summary = engine::enroll(spec, data.roots.get(&spec.scope).cloned(), (self.clock)())?;
        data.roots.insert(spec.scope.clone(), summary.clone());
        Ok(summary)
    }
    async fn inspect(&self, scope: &BudgetScope) -> Result<Option<BudgetSummary>, Error> {
        Ok(self
            .data
            .lock()
            .map_err(|_| invalid("budget store poisoned"))?
            .roots
            .get(scope)
            .cloned())
    }
    async fn reserve(
        &self,
        spec: &BudgetSpec,
        request: &BudgetRequest,
    ) -> Result<BudgetDecision, Error> {
        let mut data = self
            .data
            .lock()
            .map_err(|_| invalid("budget store poisoned"))?;
        let transition = engine::reserve(
            spec,
            data.roots.get(&spec.scope).cloned(),
            data.operations
                .get(&(spec.scope.clone(), request.operation_id.clone()))
                .cloned(),
            request,
            (self.clock)(),
        )?;
        commit(&mut data, &spec.scope, &request.operation_id, transition)?
            .1
            .ok_or_else(|| invalid("missing budget admission"))
    }
    async fn admit_group(
        &self,
        specs: &[BudgetSpec],
        request: &BudgetRequest,
        controlled_resume: bool,
    ) -> Result<BudgetGroupDecision, Error> {
        validate_group_specs(specs)?;
        let mut data = self
            .data
            .lock()
            .map_err(|_| invalid("budget store poisoned"))?;
        let inputs = specs
            .iter()
            .map(|spec| GroupInput {
                spec: spec.clone(),
                summary: data.roots.get(&spec.scope).cloned(),
                operation: data
                    .operations
                    .get(&(spec.scope.clone(), request.operation_id.clone()))
                    .cloned(),
            })
            .collect();
        let (decision, transitions) =
            plan_group(inputs, request, controlled_resume, (self.clock)())?;
        let events = transitions
            .iter()
            .flat_map(|(_, t)| t)
            .filter(|t| t.event.is_some())
            .count();
        u64::try_from(data.events.len())
            .map_err(|_| invalid("budget event cursor overflow"))?
            .checked_add(events as u64)
            .ok_or_else(|| invalid("budget cursor exhausted"))?;
        for (scope, steps) in transitions {
            for transition in steps {
                commit(&mut data, &scope, &request.operation_id, transition)?;
            }
        }
        Ok(decision)
    }
    fn supports_model_deferral(&self) -> bool {
        true
    }
    async fn defer_model_group(
        &self,
        reservations: &[BudgetReservation],
        proof: &ModelDeferral,
    ) -> Result<Vec<BudgetSummary>, Error> {
        validate_deferral(reservations, proof)?;
        let mut data = self
            .data
            .lock()
            .map_err(|_| invalid("budget store poisoned"))?;
        let mut steps = Vec::with_capacity(reservations.len());
        for r in reservations {
            let root = data
                .roots
                .get(&r.scope)
                .cloned()
                .ok_or_else(|| invalid("budget root missing"))?;
            let op = data
                .operations
                .get(&(r.scope.clone(), r.request.operation_id.clone()))
                .cloned()
                .ok_or_else(|| invalid("budget operation missing"))?;
            steps.push(engine::defer_model(root, op, r, proof, (self.clock)())?);
        }
        u64::try_from(data.events.len())
            .map_err(|_| invalid("budget event cursor overflow"))?
            .checked_add(steps.iter().filter(|t| t.event.is_some()).count() as u64)
            .ok_or_else(|| invalid("budget cursor exhausted"))?;
        let mut summaries = Vec::with_capacity(steps.len());
        for (r, t) in reservations.iter().zip(steps) {
            summaries.push(commit(&mut data, &r.scope, &r.request.operation_id, t)?.0);
        }
        Ok(summaries)
    }
    async fn settle_group(
        &self,
        reservations: &[BudgetReservation],
        receipt: BudgetReceipt,
    ) -> Result<Vec<BudgetSummary>, Error> {
        validate_group_reservations(reservations)?;
        let mut data = self
            .data
            .lock()
            .map_err(|_| invalid("budget store poisoned"))?;
        let mut steps = Vec::with_capacity(reservations.len());
        for r in reservations {
            let root = data
                .roots
                .get(&r.scope)
                .cloned()
                .ok_or_else(|| invalid("budget root missing"))?;
            let op = data
                .operations
                .get(&(r.scope.clone(), r.request.operation_id.clone()))
                .cloned()
                .ok_or_else(|| invalid("budget operation missing"))?;
            steps.push(engine::settle(
                root,
                op,
                r,
                receipt.clone(),
                (self.clock)(),
            )?);
        }
        u64::try_from(data.events.len())
            .map_err(|_| invalid("budget event cursor overflow"))?
            .checked_add(steps.iter().filter(|t| t.event.is_some()).count() as u64)
            .ok_or_else(|| invalid("budget cursor exhausted"))?;
        let mut summaries = Vec::with_capacity(steps.len());
        for (r, t) in reservations.iter().zip(steps) {
            summaries.push(commit(&mut data, &r.scope, &r.request.operation_id, t)?.0);
        }
        Ok(summaries)
    }
    async fn settle(
        &self,
        reservation: &BudgetReservation,
        receipt: BudgetReceipt,
    ) -> Result<BudgetSummary, Error> {
        let mut data = self
            .data
            .lock()
            .map_err(|_| invalid("budget store poisoned"))?;
        let summary = data
            .roots
            .get(&reservation.scope)
            .cloned()
            .ok_or_else(|| invalid("budget root is missing"))?;
        let operation = data
            .operations
            .get(&(
                reservation.scope.clone(),
                reservation.request.operation_id.clone(),
            ))
            .cloned()
            .ok_or_else(|| invalid("budget operation is missing"))?;
        let transition = engine::settle(summary, operation, reservation, receipt, (self.clock)())?;
        Ok(commit(
            &mut data,
            &reservation.scope,
            &reservation.request.operation_id,
            transition,
        )?
        .0)
    }
    async fn claim(&self, reservation: &BudgetReservation) -> Result<BudgetClaim, Error> {
        let mut data = self
            .data
            .lock()
            .map_err(|_| invalid("budget store poisoned"))?;
        let summary = data
            .roots
            .get(&reservation.scope)
            .cloned()
            .ok_or_else(|| invalid("budget root is missing"))?;
        let operation = data
            .operations
            .get(&(
                reservation.scope.clone(),
                reservation.request.operation_id.clone(),
            ))
            .cloned()
            .ok_or_else(|| invalid("budget operation is missing"))?;
        let (transition, claim) = engine::claim(summary, operation, reservation, (self.clock)())?;
        commit(
            &mut data,
            &reservation.scope,
            &reservation.request.operation_id,
            transition,
        )?;
        Ok(claim)
    }
    async fn events(
        &self,
        scope: &BudgetScope,
        after: u64,
        limit: usize,
    ) -> Result<Vec<BudgetEvent>, Error> {
        page_limit(limit)?;
        Ok(self
            .data
            .lock()
            .map_err(|_| invalid("budget store poisoned"))?
            .events
            .iter()
            .filter(|(key, event)| key == scope && event.cursor > after)
            .take(limit)
            .map(|(_, event)| event.clone())
            .collect())
    }
}
