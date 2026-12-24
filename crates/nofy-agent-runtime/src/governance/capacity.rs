//! Process-local liveness signals for actual admitted/attempted operations.
//! These are not accounting permits: dropping one NEVER frees durable usage.
//! A reservation without a positively live operation needs reconciliation.
use super::*;
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use tokio::sync::watch;

type Key = (String, BudgetScope);
type Signals = Mutex<BTreeMap<Key, Weak<Signal>>>;
static SIGNALS: OnceLock<Signals> = OnceLock::new();

pub(super) struct Signal {
    live: AtomicUsize,
    changes: watch::Sender<u64>,
}
impl Signal {
    pub(super) fn count(&self) -> usize {
        self.live.load(Ordering::Acquire)
    }
    pub(super) fn subscribe(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }
    fn publish(&self) {
        self.changes
            .send_modify(|epoch| *epoch = epoch.wrapping_add(1));
    }
}
pub(super) struct Attempt {
    signal: Arc<Signal>,
    active: AtomicBool,
}
impl Attempt {
    pub(super) fn signal(&self) -> Arc<Signal> {
        self.signal.clone()
    }
    pub(super) fn activate(&self) {
        // A speculative attempt is not live capacity: two denied contenders
        // must never keep each other waiting on phantom work.
        if !self.active.swap(true, Ordering::AcqRel) {
            self.signal.live.fetch_add(1, Ordering::AcqRel);
            self.signal.publish();
        }
    }
    pub(super) fn release(&self) {
        if self.active.swap(false, Ordering::AcqRel) {
            self.signal.live.fetch_sub(1, Ordering::AcqRel);
            self.signal.publish();
        }
    }
}
impl Drop for Attempt {
    fn drop(&mut self) {
        self.release();
    }
}
/// Omit this bookkeeping on unbounded ordinary execution and do not count
/// a parent's logical child claim as an independently completable operation.
pub(super) fn track(
    store: &Arc<dyn BudgetStore>,
    spec: &BudgetSpec,
    activity: BudgetActivity,
) -> Result<Option<Arc<Attempt>>, Error> {
    if activity != BudgetActivity::Operation || !may_contend(&spec.limits) {
        return Ok(None);
    }
    let key = (
        store
            .storage_identity()
            .unwrap_or_else(|| format!("process:{:p}", Arc::as_ptr(store))),
        spec.scope.clone(),
    );
    let mut map = SIGNALS
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .map_err(|_| Error::Checkpoint("resource capacity signal poisoned".into()))?;
    if map.len() > 4096 {
        map.retain(|_, weak| weak.strong_count() > 0);
    }
    let signal = map.get(&key).and_then(Weak::upgrade).unwrap_or_else(|| {
        let signal = Arc::new(Signal {
            live: AtomicUsize::new(0),
            changes: watch::channel(0).0,
        });
        map.insert(key, Arc::downgrade(&signal));
        signal
    });
    drop(map);
    Ok(Some(Arc::new(Attempt {
        signal,
        active: AtomicBool::new(false),
    })))
}
pub(super) fn may_contend(limits: &BudgetLimits) -> bool {
    limits.max_concurrent_operations.is_some()
        || limits.max_steps.is_some()
        || limits.max_model_calls.is_some()
        || limits.max_tool_calls.is_some()
        || limits.max_input_tokens.is_some()
        || limits.max_output_tokens.is_some()
        || limits.max_total_tokens.is_some()
}
pub(super) fn temporary(denial: &BudgetDenial) -> bool {
    matches!(
        denial.reason.as_str(),
        "capacity_contended" | "reserved_capacity"
    )
}

// Only explicitly bounded native operations send worker-heartbeats.
// Expiry never frees capacity or usage.
pub(super) const REMOTE_TTL_MS: u64 = 15_000;
pub(super) struct RemoteHeartbeat(tokio::task::JoinHandle<()>);
impl RemoteHeartbeat {
    pub(super) fn stop(&self) {
        self.0.abort();
    }
}
impl Drop for RemoteHeartbeat {
    fn drop(&mut self) {
        self.stop();
    }
}
pub(super) fn heartbeat(
    store: Arc<dyn BudgetStore>,
    reservations: Vec<BudgetReservation>,
) -> Option<Arc<RemoteHeartbeat>> {
    if reservations.is_empty() || !store.tracks_capacity_liveness() {
        return None;
    }
    let task = tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(REMOTE_TTL_MS / 3)).await;
            match store.refresh_capacity_liveness(&reservations).await {
                Ok(true) => {}
                _ => break,
            }
        }
    });
    Some(Arc::new(RemoteHeartbeat(task)))
}
