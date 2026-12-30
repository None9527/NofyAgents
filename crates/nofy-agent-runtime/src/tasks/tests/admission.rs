//! Cancel at both sides of the persistence boundary while the Scope owner lives.
use super::*;
use crate::Checkpoint;
use nofy_tool::runtime::{ToolDispatch, ToolStream, TypedToolOutput, terminal_only};

struct InterruptedSave {
    store: Arc<dyn Checkpointer>,
    entered: Arc<Notify>,
    commit_first: bool,
    interrupt_at: usize,
    saves: Arc<AtomicUsize>,
}
#[async_trait::async_trait]
impl Checkpointer for InterruptedSave {
    fn is_durable(&self) -> bool {
        self.store.is_durable()
    }
    async fn load(&self, key: &str) -> Result<Option<Checkpoint>, Error> {
        self.store.load(key).await
    }
    async fn save(&self, key: &str, expected: Option<u64>, value: Checkpoint) -> Result<(), Error> {
        let save = self.saves.fetch_add(1, Ordering::SeqCst) + 1;
        if save != self.interrupt_at {
            return self.store.save(key, expected, value).await;
        }
        if self.commit_first {
            self.store.save(key, expected, value).await?;
        }
        self.entered.notify_one();
        std::future::pending().await
    }
}

struct CountingChild(Arc<AtomicUsize>);
#[async_trait::async_trait]
impl ToolDispatch for CountingChild {
    fn is_resumable(&self) -> bool {
        true
    }
    fn recovery_identity(&self) -> Option<String> {
        Some("counting-child/v1".into())
    }
    async fn call(
        &self,
        id: nofy_tool::protocol::ToolId,
        _args: Value,
        _ctx: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        let count = self.0.fetch_add(1, Ordering::SeqCst) + 1;
        terminal_only(Ok(TypedToolOutput::from_value(id, json!({"count":count}))))
    }
}

fn context(count: Arc<AtomicUsize>) -> RunContext {
    let mut context = RunContext::new("parent-thread", "root");
    let mut drivers = ToolCatalog::new();
    drivers
        .insert(ToolEntry {
            definition: nofy_tool::types::ToolDefinition::function(
                "child",
                Some("deterministic counted child"),
                json!({"type":"object"}),
            ),
            dispatch: Arc::new(CountingChild(count)),
        })
        .unwrap();
    context.capabilities.insert(Drivers(drivers));
    context
}

async fn interrupted_admission(
    store: Arc<dyn Checkpointer>,
    commit_first: bool,
    reopen: impl FnOnce() -> Arc<dyn Checkpointer>,
) {
    let count = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(Notify::new());
    let context = context(count.clone());
    let (scope, owner) = Scope::open(
        &context,
        Some(Arc::new(InterruptedSave {
            store: store.clone(),
            entered: entered.clone(),
            commit_first,
            interrupt_at: 1,
            saves: Arc::new(AtomicUsize::new(0)),
        })),
        "fixture",
        None,
    )
    .await
    .unwrap();

    let sending_scope = scope.clone();
    let call = crate::tools::call_context("spawn", &context).unwrap();
    let sending_call = call.clone();
    let sender = tokio::spawn(async move {
        sending_scope
            .spawn("speculative", "child", json!({}), &sending_call)
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    sender.abort();
    assert!(sender.await.unwrap_err().is_cancelled());
    assert_eq!(count.load(Ordering::SeqCst), 0);

    // The live owner must not acknowledge an uncommitted/uncertain task or
    // allow a second mutation to persist that speculative task accidentally.
    assert!(matches!(
        scope.read(Some("speculative"), 0).await,
        Err(Error::Checkpoint(_))
    ));
    assert!(matches!(
        scope.read(None, 0).await,
        Err(Error::Checkpoint(_))
    ));
    assert!(matches!(
        scope.spawn("speculative", "child", json!({}), &call).await,
        Err(Error::Checkpoint(_))
    ));
    assert!(matches!(
        scope.has_running().await,
        Err(Error::Checkpoint(_))
    ));
    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_secs(1), scope.finish())
            .await
            .unwrap(),
        Err(Error::Checkpoint(_))
    ));
    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_secs(1), scope.recover())
            .await
            .unwrap(),
        Err(Error::Checkpoint(_))
    ));
    assert!(matches!(
        scope.cancel("speculative").await,
        Err(Error::Checkpoint(_))
    ));
    assert_eq!(count.load(Ordering::SeqCst), 0);

    owner.shutdown().await;
    drop(owner);
    drop(scope);

    // Recover from the same authority, not the speculative in-memory value.
    drop(store);
    let (reopened, reopened_owner) = Scope::open(&context, Some(reopen()), "fixture", None)
        .await
        .unwrap();
    let before = reopened.read(None, 0).await.unwrap();
    assert_eq!(
        before["tasks"].as_array().unwrap().len(),
        usize::from(commit_first)
    );
    reopened.recover().await.unwrap();
    if !commit_first {
        reopened
            .spawn("speculative", "child", json!({}), &call)
            .await
            .unwrap();
    }
    tokio::time::timeout(std::time::Duration::from_secs(5), reopened.finish())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        reopened.read(Some("speculative"), 0).await.unwrap()["status"],
        "completed"
    );
    assert_eq!(count.load(Ordering::SeqCst), 1);
    reopened_owner.shutdown().await;
}

#[tokio::test]
async fn cancelled_spawn_cannot_expose_speculative_task_on_live_scope() {
    for commit_first in [false, true] {
        let store = Arc::new(InMemoryCheckpointer::default());
        interrupted_admission(store.clone(), commit_first, move || store).await;
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_cancelled_spawn_reopens_only_durably_admitted_task() {
    for commit_first in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scope.sqlite");
        let store = crate::durable::SqliteStore::open(&path).unwrap();
        interrupted_admission(Arc::new(store), commit_first, move || {
            Arc::new(crate::durable::SqliteStore::open(&path).unwrap())
        })
        .await;
    }
}

struct BlockedChild {
    entered: Arc<Notify>,
    released: Arc<Notify>,
    count: Arc<AtomicUsize>,
}
#[async_trait::async_trait]
impl ToolDispatch for BlockedChild {
    fn is_resumable(&self) -> bool {
        true
    }
    fn recovery_identity(&self) -> Option<String> {
        Some("blocked-child/v1".into())
    }
    async fn call(
        &self,
        id: nofy_tool::protocol::ToolId,
        _args: Value,
        _ctx: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        self.entered.notify_one();
        self.released.notified().await;
        self.count.fetch_add(1, Ordering::SeqCst);
        terminal_only(Ok(TypedToolOutput::from_value(
            id,
            json!({"completed":true}),
        )))
    }
}

#[tokio::test]
async fn interrupted_admission_wakes_join_and_blocks_later_child_settlement() {
    let store = Arc::new(InMemoryCheckpointer::default());
    let entered = Arc::new(Notify::new());
    let child_entered = Arc::new(Notify::new());
    let child_released = Arc::new(Notify::new());
    let count = Arc::new(AtomicUsize::new(0));
    let saves = Arc::new(AtomicUsize::new(0));
    let mut context = RunContext::new("parent-thread", "root");
    let mut drivers = ToolCatalog::new();
    drivers
        .insert(ToolEntry {
            definition: nofy_tool::types::ToolDefinition::function(
                "child",
                Some("deterministic blocked child"),
                json!({"type":"object"}),
            ),
            dispatch: Arc::new(BlockedChild {
                entered: child_entered.clone(),
                released: child_released.clone(),
                count: count.clone(),
            }),
        })
        .unwrap();
    context.capabilities.insert(Drivers(drivers));
    let (scope, owner) = Scope::open(
        &context,
        Some(Arc::new(InterruptedSave {
            store: store.clone(),
            entered: entered.clone(),
            commit_first: false,
            interrupt_at: 2,
            saves: saves.clone(),
        })),
        "fixture",
        None,
    )
    .await
    .unwrap();
    let call = crate::tools::call_context("spawn-admitted", &context).unwrap();
    scope
        .spawn("admitted", "child", json!({}), &call)
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), child_entered.notified())
        .await
        .unwrap();

    let finish = scope.finish();
    tokio::pin!(finish);
    // Join is already waiting on the first, admitted child before the cut.
    assert!(futures::poll!(&mut finish).is_pending());

    let scope_clone = scope.clone();
    let call = crate::tools::call_context("spawn-speculative", &context).unwrap();
    let sender = tokio::spawn(async move {
        scope_clone
            .spawn("speculative", "child", json!({}), &call)
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    sender.abort();
    assert!(sender.await.unwrap_err().is_cancelled());
    // No child can complete yet. The interrupted save itself must wake join
    // so a poisoned scope cannot stay stuck waiting for the phantom task.
    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_secs(1), &mut finish)
            .await
            .unwrap(),
        Err(Error::Checkpoint(_))
    ));

    child_released.notify_one();
    // Observe the actual admitted child's terminal future, without aborting it.
    let mut children = std::mem::take(&mut *owner.tasks.lock().unwrap());
    tokio::time::timeout(std::time::Duration::from_secs(5), children.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert_eq!(saves.load(Ordering::SeqCst), 2);
    let key =
        serde_json::to_string(&("agent-tasks/v1", &context.thread_id, &context.run_id)).unwrap();
    let persisted = store.load(&key).await.unwrap().unwrap();
    let persisted: Ledger = serde_json::from_value(persisted.state.data).unwrap();
    assert_eq!(persisted.tasks.len(), 1);
    assert!(persisted.tasks.contains_key("admitted"));
    assert!(!persisted.tasks.contains_key("speculative"));
    owner.shutdown().await;
}
