//! Bounded physical-owner concurrency slots, drain, and maintenance quiesce fence.

use crate::types::{Result, SandboxError};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

pub(super) const MAX_TREE_OWNERS: u32 = 2;

/// Exclusive maintenance hold over one-shot process-tree supervision.
pub struct QuiesceGuard {
    _permits: OwnedSemaphorePermit,
    state: Arc<WorkerState>,
}

impl Drop for QuiesceGuard {
    fn drop(&mut self) {
        self.state.quiescing.store(false, Ordering::Release);
    }
}

struct QuiesceFlagReset(Arc<WorkerState>);
impl Drop for QuiesceFlagReset {
    fn drop(&mut self) {
        self.0.quiescing.store(false, Ordering::Release);
    }
}

pub(super) struct WorkerState {
    pub(super) gate: Mutex<()>,
    pub(super) stop: CancellationToken,
    quiescing: AtomicBool,
    maintenance: Notify,
    pub(super) tasks: TaskTracker,
    pub(super) slots: Arc<Semaphore>,
}

#[derive(Clone)]
pub(super) struct Workers(pub(super) Arc<WorkerState>);

impl Default for Workers {
    fn default() -> Self {
        Self(Arc::new(WorkerState {
            gate: Mutex::new(()),
            stop: CancellationToken::new(),
            quiescing: AtomicBool::new(false),
            maintenance: Notify::new(),
            tasks: TaskTracker::new(),
            slots: Arc::new(Semaphore::new(MAX_TREE_OWNERS as usize)),
        }))
    }
}

pub(super) fn tree_unavailable(message: impl std::fmt::Display) -> SandboxError {
    SandboxError::Unavailable(format!("process-tree supervision: {message}"))
}

impl Workers {
    pub(super) fn stopped(&self) -> bool {
        self.0.stop.is_cancelled()
    }

    fn check_admission(&self, cancel: &CancellationToken) -> Result<()> {
        if self.stopped() {
            return Err(tree_unavailable("manager is shutting down"));
        }
        if self.0.quiescing.load(Ordering::Acquire) {
            return Err(tree_unavailable("manager is quiescing for maintenance"));
        }
        if cancel.is_cancelled() {
            return Err(tree_unavailable("cancelled before acquisition"));
        }
        Ok(())
    }

    /// Capacity is a recyclable physical owner slot, not a command failure.
    /// A queued caller holds no owner task and cannot cross a maintenance fence.
    pub(super) async fn spawn(
        &self,
        cancel: &CancellationToken,
        future: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> Result<()> {
        let maintenance = self.0.maintenance.notified();
        tokio::pin!(maintenance);
        maintenance.as_mut().enable();
        {
            let _gate = self.0.gate.lock().map_err(tree_unavailable)?;
            self.check_admission(cancel)?;
        }
        let slot = tokio::select! {
            biased;
            _ = self.0.stop.cancelled() => return Err(tree_unavailable("manager is shutting down")),
            _ = cancel.cancelled() => return Err(tree_unavailable("cancelled before acquisition")),
            _ = &mut maintenance => return Err(tree_unavailable("manager is quiescing for maintenance")),
            permit = self.0.slots.clone().acquire_owned() =>
                permit.map_err(|_| tree_unavailable("manager is shutting down"))?,
        };
        let _gate = self.0.gate.lock().map_err(tree_unavailable)?;
        self.check_admission(cancel)?;
        self.0.tasks.spawn(async move {
            let _slot = slot;
            future.await;
        });
        Ok(())
    }

    pub(super) fn stop(&self) -> Result<()> {
        let gate = self.0.gate.lock().map_err(tree_unavailable);
        self.0.stop.cancel();
        self.0.tasks.close();
        drop(gate?);
        Ok(())
    }

    pub(super) async fn drain(&self) -> Result<()> {
        self.stop()?;
        tokio::time::timeout(Duration::from_secs(15), self.0.tasks.wait())
            .await
            .map_err(|_| {
                tree_unavailable("physical owners have not drained; records and resources retained")
            })
    }

    pub(super) async fn quiesce(&self) -> Result<QuiesceGuard> {
        {
            let _gate = self.0.gate.lock().map_err(tree_unavailable)?;
            if self.stopped() {
                return Err(tree_unavailable("manager is shutting down"));
            }
            if self.0.quiescing.swap(true, Ordering::AcqRel) {
                return Err(tree_unavailable("manager is already quiescing"));
            }
            // Reject already-queued admissions before maintenance acquires
            // all permits: their held scratch/cache leases must be released.
            self.0.maintenance.notify_waiters();
        }
        let reset = QuiesceFlagReset(self.0.clone());
        let permits = tokio::time::timeout(
            Duration::from_secs(15),
            self.0.slots.clone().acquire_many_owned(MAX_TREE_OWNERS),
        )
        .await
        .map_err(|_| {
            tree_unavailable("physical owners have not quiesced; records and resources retained")
        })?
        .map_err(|_| tree_unavailable("manager is shutting down"))?;
        if self.stopped() {
            return Err(tree_unavailable("manager is shutting down"));
        }
        std::mem::forget(reset);
        Ok(QuiesceGuard {
            _permits: permits,
            state: self.0.clone(),
        })
    }
}
