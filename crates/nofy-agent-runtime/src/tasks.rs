//! Structured asynchronous children. The invocation owner outlives every child
//! and is dropped before the supervisor releases its root fence.
pub mod declarative;
#[cfg(test)]
mod duplex_tests;
mod journal;
mod native;
mod storage;
use storage::TaskStorage;
mod messages;
#[cfg(test)]
mod tests;
use crate::composition::{ChildControl, ChildOutcome, ParentCheckpointer};
use crate::{Checkpointer, Error, RunContext, RunState, ToolCatalog};
use futures::{FutureExt, StreamExt};
use journal::Journal;
pub(crate) use messages::Board;
use nofy_tool::runtime::{ToolCallContext, ToolStreamItem};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, Weak},
};
#[cfg(all(test, any(feature = "sqlite", feature = "network-storage")))]
pub(crate) use tests::{freeze_media_task, recover_frozen_media_task};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct Drivers(pub ToolCatalog);
/// Cancellation of this attached task ends its lifetime in the owner's journal.
#[derive(Clone)]
pub(crate) struct AttachedCancellation(pub CancellationToken);
/// A lost supervisor fence is not an ordinary user cancellation.
#[derive(Clone)]
pub(crate) struct LeaseLost(pub CancellationToken);
#[derive(Clone, Default, Serialize, Deserialize)]
struct Ledger {
    tasks: BTreeMap<String, Task>,
    // An unacknowledged save is not evidence of durable admission or
    // settlement. Close the live journal until it is reopened from storage.
    #[serde(skip)]
    failure: Option<String>,
}
impl Ledger {
    fn check(&self) -> Result<(), Error> {
        match &self.failure {
            Some(error) => Err(Error::Checkpoint(error.clone())),
            None => Ok(()),
        }
    }
}

impl Journal<Ledger> {
    async fn commit_live(&mut self, notify: &Notify) -> Result<(), Error> {
        // A cancelled future cannot run an error handler. Poison before the
        // await, under the same journal lock used by every live operation.
        self.value.failure = Some(
            "task journal persistence interrupted before acknowledgement; reopen required".into(),
        );
        // Wake an already waiting reader/join even when this save is dropped.
        struct WakeOnDrop<'a>(&'a Notify);
        impl Drop for WakeOnDrop<'_> {
            fn drop(&mut self) {
                self.0.notify_waiters();
            }
        }
        let _wake = WakeOnDrop(notify);
        match self.commit().await {
            Ok(()) => {
                self.value.failure = None;
                Ok(())
            }
            Err(error) => {
                self.value.failure = Some(error.to_string());
                Err(error)
            }
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
struct Task {
    tool: String,
    arguments: Value,
    call_id: String,
    state: RunState,
    identity: String,
    outcome: Option<TaskOutcome>,
}
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", content = "result", rename_all = "snake_case")]
enum TaskOutcome {
    Completed(Value),
    Failed(TaskFailure),
    Paused(Value),
    Cancelled,
    BudgetExceeded,
    Checkpoint(String),
}
// Old task rows remain readable and old poll consumers still receive a
// string in result. The additional failure field is a typed observation.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
enum TaskFailure {
    Legacy(String),
    Structured { message: String, failure: Value },
}
impl TaskOutcome {
    fn public_value(&self) -> Result<Value, serde_json::Error> {
        if let Self::Failed(TaskFailure::Structured { message, failure }) = self {
            Ok(json!({"status":"failed","result":message,"failure":failure}))
        } else {
            serde_json::to_value(self)
        }
    }
}
struct LaunchTask {
    tool: String,
    arguments: Value,
    call_id: String,
    state: Arc<RunState>,
    identity: String,
}
impl From<&Task> for LaunchTask {
    fn from(task: &Task) -> Self {
        Self {
            tool: task.tool.clone(),
            arguments: task.arguments.clone(),
            call_id: task.call_id.clone(),
            state: Arc::new(task.state.clone()),
            identity: task.identity.clone(),
        }
    }
}
struct Shared {
    journal: AsyncMutex<TaskStorage>,
    notify: Notify,
}
struct PreparedLaunch {
    task_id: String,
    tool_id: nofy_tool::protocol::ToolId,
    entry: crate::ToolEntry,
    arguments: Value,
    token: CancellationToken,
    ctx: ToolCallContext,
    control: ChildControl,
    primitive: bool,
}
struct ActiveTask {
    token: CancellationToken,
    primitive: bool,
}
/// Only the invocation owns this value. Task futures never hold it strongly.
pub(crate) struct Owner {
    tasks: Mutex<JoinSet<()>>,
    cancels: Mutex<BTreeMap<String, ActiveTask>>,
    parent_cancel: CancellationToken,
    lease_lost: Option<Arc<LeaseLost>>,
}
impl Owner {
    pub async fn shutdown(&self) {
        let mut tasks = match self.tasks.lock() {
            Ok(mut guard) => std::mem::take(&mut *guard),
            Err(_) => return,
        };
        if self.parent_cancel.is_cancelled() {
            // Children already received the cancellation. Let their terminal budget
            // receipts and journal writes finish before releasing the root lease.
            let lease_lost = async {
                if let Some(lease) = &self.lease_lost {
                    lease.0.cancelled().await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                biased;
                // Once fenced, a child cannot persist new receipts. Abort and
                // join owned children rather than spending the outer drain
                // deadline waiting for a cooperative receipt.
                _ = lease_lost => {}
                drained = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    while tasks.join_next().await.is_some() {}
                }) => {
                    if drained.is_ok() {
                        return;
                    }
                }
            }
        }
        tasks.shutdown().await;
    }
}
#[derive(Clone)]
pub struct Scope {
    shared: Arc<Shared>,
    owner: Weak<Owner>,
    drivers: ToolCatalog,
    context: RunContext,
    store: Option<Arc<dyn Checkpointer>>,
    passive_waits: bool,
    primitive_drivers: Vec<String>,
}
impl Scope {
    pub fn drivers(&self) -> &ToolCatalog {
        &self.drivers
    }

    /// New model-free attached execution opts into separately accounted
    /// passive waits. Historical scopes retain their release semantics.
    pub fn supports_passive_waits(&self) -> bool {
        self.passive_waits
    }

    // Presence in the owner (not a historical journal entry) is the native
    // proof that unwinding the current invocation may destroy another live
    // primitive task. Existing model tasks retain their pause/reconcile boundary.
    // No extra scheduler or cumulative task count.
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn has_owned_live_primitives(&self) -> Result<bool, Error> {
        let Some(owner) = self.owner.upgrade() else {
            return Ok(false);
        };
        let cancels = owner
            .cancels
            .lock()
            .map_err(|_| Error::Checkpoint("task cancellation lock poisoned".into()))?;
        Ok(cancels.values().any(|task| task.primitive))
    }

    pub(crate) async fn open(
        context: &RunContext,
        store: Option<Arc<dyn Checkpointer>>,
        composition: &str,
        fallback_tools: Option<&ToolCatalog>,
    ) -> Result<(Self, Arc<Owner>), Error> {
        Self::open_with_wait_policy(
            context,
            store,
            composition,
            fallback_tools,
            false,
            Vec::new(),
        )
        .await
    }

    pub(crate) async fn open_with_wait_policy(
        context: &RunContext,
        store: Option<Arc<dyn Checkpointer>>,
        composition: &str,
        fallback_tools: Option<&ToolCatalog>,
        passive_waits: bool,
        primitive_drivers: Vec<String>,
    ) -> Result<(Self, Arc<Owner>), Error> {
        let journal = TaskStorage::open(
            store.clone(),
            serde_json::to_string(&("agent-tasks/v1", &context.thread_id, &context.run_id))
                .map_err(|e| Error::Checkpoint(e.to_string()))?,
            composition.into(),
        )
        .await?;
        let owner = Arc::new(Owner {
            tasks: Mutex::new(JoinSet::new()),
            cancels: Mutex::new(BTreeMap::new()),
            parent_cancel: context.cancel.clone(),
            lease_lost: context.capabilities.get(),
        });
        let mut drivers = context
            .capabilities
            .get::<Drivers>()
            .map(|d| d.0.clone())
            .unwrap_or_default();
        if let Some(tools) = fallback_tools {
            for name in tools.names() {
                if name == "agent_messages" || name.starts_with("nofy_") {
                    continue;
                }
                if drivers.get(&name).is_none()
                    && let Some(entry) = tools.get(&name)
                    && entry.dispatch.is_resumable()
                    && entry
                        .dispatch
                        .recovery_identity()
                        .is_some_and(|id| !id.is_empty())
                {
                    let _ = drivers.insert(entry.clone());
                }
            }
        }
        Ok((
            Self {
                shared: Arc::new(Shared {
                    journal: AsyncMutex::new(journal),
                    notify: Notify::new(),
                }),
                owner: Arc::downgrade(&owner),
                drivers,
                context: context.clone(),
                store,
                passive_waits,
                primitive_drivers,
            },
            owner,
        ))
    }
    pub async fn recover(&self) -> Result<(), Error> {
        let owner = self.owner.upgrade().ok_or(Error::Cancelled)?;
        let mut journal = self.shared.journal.lock().await;
        journal.check()?;
        let mut pending_ids = Vec::new();
        let mut prepared = Vec::new();
        for (id, task) in journal.recoverable().await? {
            if owner
                .cancels
                .lock()
                .map_err(|_| Error::Checkpoint("task cancellation lock poisoned".into()))?
                .contains_key(&id)
            {
                continue;
            }
            prepared.push(self.prepare_launch(id.clone(), task, true)?);
            pending_ids.push(id);
        }
        if prepared.is_empty() {
            return Ok(());
        }
        journal.reset(&pending_ids, &self.shared.notify).await?;
        for launch in prepared {
            if let Err(error) = self.start_prepared(&owner, launch) {
                journal.poison(error.to_string());
                self.shared.notify.notify_waiters();
                return Err(error);
            }
        }
        Ok(())
    }
    pub async fn spawn(
        &self,
        task_id: &str,
        tool: &str,
        arguments: Value,
        ctx: &ToolCallContext,
    ) -> Result<Value, Error> {
        valid_id(task_id)?;
        let entry = self
            .drivers
            .get(tool)
            .ok_or_else(|| Error::Tool("task tool is not an authorized resumable driver".into()))?;
        crate::settings::validate_json_value(&entry.definition.function.parameters, &arguments)
            .map_err(|e| Error::Tool(e.to_string()))?;
        let identity = entry
            .dispatch
            .recovery_identity()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                Error::Composition("background tasks require a resumable child dispatch".into())
            })?;
        if !entry.dispatch.is_resumable() {
            return Err(Error::Composition("task child is not resumable".into()));
        }
        let owner = self.owner.upgrade().ok_or(Error::Cancelled)?;
        let mut journal = self.shared.journal.lock().await;
        journal.check()?;
        if let Some(result) = journal
            .existing(task_id, tool, &arguments, &identity)
            .await?
        {
            return Ok(result);
        }
        let task = LaunchTask {
            tool: tool.into(),
            arguments,
            call_id: ctx.call_id.as_str().into(),
            state: ctx
                .get::<crate::context::ToolInvocationState>()
                .map(|s| s.0.clone())
                .unwrap_or_default(),
            identity,
        };
        let prepared = self.prepare_launch(
            task_id.into(),
            LaunchTask {
                tool: task.tool.clone(),
                arguments: task.arguments.clone(),
                call_id: task.call_id.clone(),
                state: task.state.clone(),
                identity: task.identity.clone(),
            },
            false,
        )?;
        let result = journal
            .admit(task_id, &task, &self.shared.notify, Some(ctx))
            .await?;
        if let Err(error) = self.start_prepared(&owner, prepared) {
            journal.poison(error.to_string());
            self.shared.notify.notify_waiters();
            return Err(error);
        }
        Ok(result)
    }
    fn prepare_launch(
        &self,
        task_id: String,
        task: LaunchTask,
        resume: bool,
    ) -> Result<PreparedLaunch, Error> {
        let entry = self
            .drivers
            .get(&task.tool)
            .ok_or_else(|| Error::Checkpoint("task driver missing on recovery".into()))?
            .clone();
        if entry.dispatch.recovery_identity().as_deref() != Some(task.identity.as_str()) {
            return Err(Error::Checkpoint("task driver changed on recovery".into()));
        }
        let primitive = self.primitive_drivers.contains(&task.tool);
        let tool_id = nofy_tool::protocol::ToolId::new(task.tool)
            .map_err(|e| Error::Checkpoint(format!("invalid task tool name on recovery: {e}")))?;
        let token = self.context.cancel.child_token();
        let mut context = self.context.clone();
        context.cancel = token.clone();
        context
            .capabilities
            .insert(AttachedCancellation(token.clone()));
        let mut ctx = crate::tools::call_context(&task.call_id, &context)?;
        ctx.insert(crate::context::ToolInvocationState(task.state));
        ctx.insert(nofy_tool::runtime::ResumeInvocation(resume));
        if let Some(store) = &self.store {
            ctx.insert(ParentCheckpointer(store.clone()));
        }
        let control = ChildControl::default();
        ctx.insert(control.clone());
        Ok(PreparedLaunch {
            task_id,
            tool_id,
            entry,
            arguments: task.arguments,
            token,
            ctx,
            control,
            primitive,
        })
    }
    fn start_prepared(&self, owner: &Arc<Owner>, prepared: PreparedLaunch) -> Result<(), Error> {
        let PreparedLaunch {
            task_id,
            tool_id,
            entry,
            arguments,
            token,
            ctx,
            control,
            primitive,
        } = prepared;
        {
            let mut cancels = owner
                .cancels
                .lock()
                .map_err(|_| Error::Checkpoint("task cancellation lock poisoned".into()))?;
            if cancels.contains_key(&task_id) {
                return Err(Error::Checkpoint(
                    "attached task already owns a live launch".into(),
                ));
            }
            cancels.insert(task_id.clone(), ActiveTask { token, primitive });
        }
        let shared = self.shared.clone();
        let weak_owner = Arc::downgrade(owner);
        let mut tasks = owner
            .tasks
            .lock()
            .map_err(|_| Error::Checkpoint("task owner lock poisoned".into()))?;
        // Completed JoinSet handles are not historical resource capacity.
        while tasks.try_join_next().is_some() {}
        tasks.spawn(async move {
            let attempted = std::panic::AssertUnwindSafe(async {
            let mut stream = entry.dispatch.call(tool_id, arguments, ctx).await;
            let mut result = None;
            while let Some(item) = stream.next().await {
                if let ToolStreamItem::Terminal(terminal) = item {
                    if result.is_some() {
                        result = Some(TaskOutcome::Checkpoint(
                            "child returned multiple terminal results; recovery required".into(),
                        ));
                        break;
                    }
                    result = Some(match terminal {
                        Ok(output) => TaskOutcome::Completed(output.value),
                        Err(e) => TaskOutcome::Failed(TaskFailure::Structured {
                            message: e.to_string(),
                            failure: json!({"kind":e.kind.as_str(),"code":e.details.as_ref().and_then(|d| d.get("code")).and_then(Value::as_str).unwrap_or(e.kind.as_str()),
                                "phase":"dispatch","details":e.details}),
                        }),
                    });
                }
            }
            match control.0.lock() {
                Ok(mut guard) => match guard.take() {
                    Some(ChildOutcome::Paused(reason)) => TaskOutcome::Paused(reason),
                    Some(ChildOutcome::Cancelled) => TaskOutcome::Cancelled,
                    Some(ChildOutcome::BudgetExceeded) => TaskOutcome::BudgetExceeded,
                    Some(ChildOutcome::Failed(error)) => TaskOutcome::Failed(TaskFailure::Legacy(error)),
                    Some(ChildOutcome::ModelFailure(failure)) => TaskOutcome::Failed(TaskFailure::Structured {
                        message: failure.to_string(),
                        failure: json!({"kind":"model_failure","model_failure":failure}),
                    }),
                    Some(ChildOutcome::Storage(error)) => TaskOutcome::Checkpoint(error.to_string()),
                    Some(ChildOutcome::PolicyEvaluation { message, safe_to_retry }) =>
                        TaskOutcome::Paused(json!({"kind":"policy_evaluation_failed","message":message,
                            "safe_to_retry":safe_to_retry})),
                    Some(ChildOutcome::Checkpoint(error)) => TaskOutcome::Checkpoint(error),
                    None => result.unwrap_or_else(|| {
                        TaskOutcome::Checkpoint("child ended without a terminal result; recovery required".into())
                    }),
                },
                Err(_) => TaskOutcome::Checkpoint("task control lock poisoned".into()),
            }
            }).catch_unwind().await;
            // A panic is not proof of no effect. Retain the original task
            // identity and make it recoverable rather than waiting forever for
            // a worker that can no longer publish a terminal receipt.
            let outcome = attempted.unwrap_or_else(|_| TaskOutcome::Checkpoint(
                "attached task worker panicked; recovery required".into()
            ));
            let mut journal = shared.journal.lock().await;
            if journal.check().is_ok() {
                match std::panic::AssertUnwindSafe(
                    journal.settle(&task_id, outcome, &shared.notify)
                ).catch_unwind().await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => journal.poison(error.to_string()),
                    Err(_) => journal.poison("attached task settlement panicked; reopen required".into()),
                }
            }
            drop(journal);
            shared.notify.notify_waiters();
            if let Some(owner) = weak_owner.upgrade()
                && let Ok(mut cancels) = owner.cancels.lock()
            {
                cancels.remove(&task_id);
            }
        });
        Ok(())
    }
    pub async fn read(&self, task_id: Option<&str>, wait_ms: u64) -> Result<Value, Error> {
        let deadline =
            tokio::time::Instant::now() + std::time::Duration::from_millis(wait_ms.min(60000));
        loop {
            let notified = self.shared.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let result = self.peek(task_id).await?;
            if task_id.is_none()
                || result.get("status").and_then(Value::as_str) != Some("running")
                || tokio::time::Instant::now() >= deadline
            {
                return Ok(result);
            }
            tokio::select! { _ = notified => {}, _ = tokio::time::sleep_until(deadline) => return self.peek(task_id).await, _ = self.context.cancel.cancelled() => return Err(Error::Cancelled) }
        }
    }
    async fn peek(&self, task_id: Option<&str>) -> Result<Value, Error> {
        let _owner = self.owner.upgrade().ok_or(Error::Cancelled)?;
        let journal = self.shared.journal.lock().await;
        journal.view(task_id).await
    }
    pub async fn contains(&self, id: &str) -> Result<bool, Error> {
        let _owner = self.owner.upgrade().ok_or(Error::Cancelled)?;
        self.shared.journal.lock().await.contains(id).await
    }
    /// Bounded admission-order descriptors; use read(Some(id)) for exact result.
    pub async fn list_page(&self, after: u64, limit: usize) -> Result<Value, Error> {
        let _owner = self.owner.upgrade().ok_or(Error::Cancelled)?;
        self.shared
            .journal
            .lock()
            .await
            .list_page(after, limit)
            .await
    }
    pub async fn cancel(&self, id: &str) -> Result<Value, Error> {
        self.peek(Some(id)).await?;
        if let Some(owner) = self.owner.upgrade() {
            let cancels = owner
                .cancels
                .lock()
                .map_err(|_| Error::Checkpoint("task cancellation lock poisoned".into()))?;
            if let Some(task) = cancels.get(id) {
                task.token.cancel();
            }
        }
        self.peek(Some(id)).await
    }
    /// Nonblocking join preflight for the agent's idle safe point. Preserve
    /// the same fail-closed child outcomes as the ordinary invocation join.
    pub async fn has_running(&self) -> Result<bool, Error> {
        let _owner = self.owner.upgrade().ok_or(Error::Cancelled)?;
        let journal = self.shared.journal.lock().await;
        // Terminal outcomes and a failed commit are published under this same
        // lock. Check failure after acquiring it, never against an older view.
        let running = journal.running().await?;
        if self.context.cancel.is_cancelled() {
            return Err(crate::governance::cancellation_error(&self.context));
        }
        Ok(running)
    }
    pub async fn finish(&self) -> Result<(), Error> {
        loop {
            let notified = self.shared.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let running = self.has_running().await?;
            if self.context.cancel.is_cancelled() {
                return Err(crate::governance::cancellation_error(&self.context));
            }
            if !running {
                return Ok(());
            }
            tokio::select! { _ = notified => {}, _ = self.context.cancel.cancelled() => return Err(crate::governance::cancellation_error(&self.context)) }
        }
    }
}
fn view(id: &str, task: &Task) -> Result<Value, Error> {
    let mut value = match &task.outcome {
        Some(outcome) => outcome
            .public_value()
            .map_err(|e| Error::Checkpoint(format!("task outcome serialization failed: {e}")))?,
        None => json!({"status": "running"}),
    };
    let obj = value
        .as_object_mut()
        .ok_or_else(|| Error::Checkpoint("task outcome must serialize as object".into()))?;
    obj.insert("task_id".into(), json!(id));
    obj.insert("tool".into(), json!(task.tool));
    Ok(value)
}
fn valid_id(id: &str) -> Result<(), Error> {
    if id.is_empty() || id.len() > 128 || id.chars().any(char::is_control) {
        return Err(Error::Tool(
            "ID requires 1..128 bytes without control characters".into(),
        ));
    }
    Ok(())
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
mod cancelled_model;
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) use cancelled_model::settle_cancelled_attached_models;
