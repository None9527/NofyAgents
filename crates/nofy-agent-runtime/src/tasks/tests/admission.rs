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

pub(super) struct CountingChild(Arc<AtomicUsize>);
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

pub(super) fn context(count: Arc<AtomicUsize>) -> RunContext {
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

#[cfg(feature = "sqlite")]
struct InterruptedBatch {
    store: Arc<dyn Checkpointer>,
    entered: Arc<Notify>,
    commit_first: bool,
    interrupt_at: usize,
    writes: Arc<AtomicUsize>,
}
#[cfg(feature = "sqlite")]
#[async_trait::async_trait]
impl Checkpointer for InterruptedBatch {
    fn is_durable(&self) -> bool {
        self.store.is_durable()
    }
    fn supports_atomic_batch(&self) -> bool {
        true
    }
    async fn load(&self, key: &str) -> Result<Option<Checkpoint>, Error> {
        self.store.load(key).await
    }
    async fn load_batch(&self, keys: &[String]) -> Result<Vec<Option<Checkpoint>>, Error> {
        self.store.load_batch(keys).await
    }
    async fn save(&self, key: &str, expected: Option<u64>, value: Checkpoint) -> Result<(), Error> {
        self.store.save(key, expected, value).await
    }
    async fn save_batch(&self, writes: Vec<crate::state::CheckpointWrite>) -> Result<(), Error> {
        let ordinal = self.writes.fetch_add(1, Ordering::SeqCst) + 1;
        if ordinal != self.interrupt_at {
            return self.store.save_batch(writes).await;
        }
        if self.commit_first {
            self.store.save_batch(writes).await?;
        }
        self.entered.notify_one();
        std::future::pending().await
    }
}
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn native_atomic_admission_cut_recovers_original_snapshot_and_no_duplicate_launch() {
    for commit_first in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("native.sqlite");
        let store = crate::durable::SqliteStore::open(&path).unwrap();
        // Use the actual deterministic child counter from a shared context.
        let count = Arc::new(AtomicUsize::new(0));
        let root = context(count.clone());
        let entered = Arc::new(Notify::new());
        let (scope, owner) = Scope::open(
            &root,
            Some(Arc::new(InterruptedBatch {
                store: Arc::new(store),
                entered: entered.clone(),
                commit_first,
                interrupt_at: 1,
                writes: Arc::new(AtomicUsize::new(0)),
            })),
            "fixture",
            None,
        )
        .await
        .unwrap();
        let mut call = crate::tools::call_context("spawn", &root).unwrap();
        let mut original = RunState {
            model_sequence: 37,
            ..Default::default()
        };
        original.messages.push(Message::User {
            content: "original snapshot".into(),
        });
        call.insert(crate::context::ToolInvocationState(Arc::new(original)));
        let sender_scope = scope.clone();
        let sender_call = call.clone();
        let sender = tokio::spawn(async move {
            sender_scope
                .spawn("cut", "child", json!({}), &sender_call)
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        sender.abort();
        assert!(sender.await.unwrap_err().is_cancelled());
        assert!(scope.contains("cut").await.is_err());
        assert!(scope.read(Some("cut"), 0).await.is_err());
        assert!(scope.spawn("cut", "child", json!({}), &call).await.is_err());
        assert!(scope.finish().await.is_err());
        assert_eq!(count.load(Ordering::SeqCst), 0);
        owner.shutdown().await;
        drop(scope);
        drop(owner);
        let reopened_store = crate::durable::SqliteStore::open(&path).unwrap();
        let (reopened, owner) = Scope::open(&root, Some(Arc::new(reopened_store)), "fixture", None)
            .await
            .unwrap();
        assert_eq!(reopened.contains("cut").await.unwrap(), commit_first);
        reopened.recover().await.unwrap();
        if !commit_first {
            reopened
                .spawn("cut", "child", json!({}), &call)
                .await
                .unwrap();
        }
        // Multiple recovery calls while owner remains alive must not launch again.
        reopened.recover().await.unwrap();
        assert_eq!(
            reopened.read(Some("cut"), 60000).await.unwrap()["status"],
            "completed"
        );
        reopened.finish().await.unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 1);
        owner.shutdown().await;
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn migrated_task_snapshot_retains_exact_original_media_and_result_separately() {
    use crate::media::MediaStageCatalog;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("media.sqlite");
    let store = crate::durable::SqliteStore::open(&path).unwrap();
    let source = crate::media::checkpoint_evidence_contract(&store, store.logical_identity()).await;
    let source_cp = store.load(&source).await.unwrap().unwrap();
    let original = source_cp.state;
    let evidence = store
        .checkpoint_media_evidence(&source)
        .await
        .unwrap()
        .unwrap();
    let reference = evidence
        .references
        .first()
        .expect("fixture media reference")
        .reference
        .clone();
    let context = RunContext::new("snapshot-parent", "snapshot-root");
    let key =
        serde_json::to_string(&("agent-tasks/v1", &context.thread_id, &context.run_id)).unwrap();
    let mut ledger = Ledger::default();
    ledger.tasks.insert(
        "frozen".into(),
        Task {
            tool: "child".into(),
            call_id: "call".into(),
            arguments: json!({}),
            identity: "fixture".into(),
            state: original.clone(),
            outcome: Some(TaskOutcome::Paused(json!({"kind":"test"}))),
        },
    );
    store
        .save(
            &key,
            None,
            Checkpoint {
                version: 1,
                revision: 1,
                composition: "fixture".into(),
                state: RunState {
                    data: serde_json::to_value(ledger).unwrap(),
                    complete: true,
                    ..Default::default()
                },
            },
        )
        .await
        .unwrap();
    let mut migrated =
        TaskStorage::open(Some(Arc::new(store.clone())), key.clone(), "fixture".into())
            .await
            .unwrap();
    let pending = migrated.recoverable().await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(
        serde_json::to_value(&*pending[0].1.state).unwrap(),
        serde_json::to_value(&original).unwrap()
    );
    let audit = store.audit_media_history(reference.id()).await.unwrap();
    let snapshot_key = audit
        .matching_checkpoints
        .iter()
        .find(|candidate| *candidate != &source)
        .expect("snapshot independent pin")
        .clone();
    assert_eq!(
        store
            .checkpoint_media_evidence(&snapshot_key)
            .await
            .unwrap()
            .unwrap()
            .references
            .first()
            .unwrap()
            .reference,
        reference
    );
    migrated
        .reset(&["frozen".into()], &Notify::new())
        .await
        .unwrap();
    migrated
        .settle(
            "frozen",
            TaskOutcome::Completed(json!({"artifact":"exact"})),
            &Notify::new(),
        )
        .await
        .unwrap();
    drop(migrated);
    drop(store);
    let reopened = crate::durable::SqliteStore::open(&path).unwrap();
    let tasks = TaskStorage::open(Some(Arc::new(reopened.clone())), key, "fixture".into())
        .await
        .unwrap();
    assert_eq!(
        tasks.view(Some("frozen")).await.unwrap()["result"],
        json!({"artifact":"exact"})
    );
    assert!(
        reopened
            .audit_media_history(reference.id())
            .await
            .unwrap()
            .matching_checkpoints
            .contains(&snapshot_key)
    );
}

#[cfg(feature = "network-storage")]
async fn native_network_collaboration_contract(variable: &str) {
    use crate::network_storage::NetworkRuntimeCore;
    let url = std::env::var(variable).expect("dedicated native runtime test database");
    let core = NetworkRuntimeCore::connect(&url).await.unwrap();
    let suffix = uuid::Uuid::new_v4();
    let count = Arc::new(AtomicUsize::new(0));
    let mut root = context(count.clone());
    root.thread_id = format!("collaboration-thread-{suffix}");
    root.run_id = format!("collaboration-root-{suffix}");
    let lease = core
        .acquire_lease(
            root.thread_id.clone(),
            "worker".into(),
            std::time::Duration::from_secs(180),
        )
        .await
        .unwrap();
    let fenced: Arc<dyn Checkpointer> = Arc::new(core.fenced_state(&lease).unwrap());
    let (scope, owner) = Scope::open(&root, Some(fenced.clone()), "fixture", None)
        .await
        .unwrap();
    for i in 0..65 {
        let id = format!("task-{i}");
        let call = crate::tools::call_context(&format!("call-{i}"), &root).unwrap();
        scope.spawn(&id, "child", json!({}), &call).await.unwrap();
        assert_eq!(
            scope.read(Some(&id), 60000).await.unwrap()["result"]["count"],
            i + 1
        );
    }
    scope.finish().await.unwrap();
    assert_eq!(
        scope.list_page(64, 2).await.unwrap()["tasks"][0]["task_id"],
        "task-64"
    );
    let board = Board::open(&root, Some(fenced.clone()), "fixture")
        .await
        .unwrap();
    let sender = RunContext::new("sender-thread", "sender");
    for i in 0..1025 {
        let to = if i % 2 == 0 {
            root.run_id.as_str()
        } else {
            "*"
        };
        assert_eq!(
            board
                .send(&sender, &format!("message-{i}"), to, json!(i))
                .await
                .unwrap()["cursor"],
            i + 1
        );
    }
    let first = board.incoming_batch(&root, 1022, 0, 32).await.unwrap();
    assert_eq!(
        first.iter().map(|(c, _)| *c).collect::<Vec<_>>(),
        vec![1023, 1024, 1025]
    );
    owner.shutdown().await;
    core.release_lease(&lease).await.unwrap();
    assert!(scope.contains("task-64").await.is_err());
    assert!(board.send(&sender, "fenced", "*", json!(0)).await.is_err());
    drop(board);
    drop(scope);
    drop(owner);
    drop(fenced);
    let reopened = NetworkRuntimeCore::connect(&url).await.unwrap();
    let lease = reopened
        .acquire_lease(
            root.thread_id.clone(),
            "new-worker".into(),
            std::time::Duration::from_secs(180),
        )
        .await
        .unwrap();
    let fenced = Arc::new(reopened.fenced_state(&lease).unwrap());
    let (scope, owner) = Scope::open(&root, Some(fenced.clone()), "fixture", None)
        .await
        .unwrap();
    scope.recover().await.unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 65);
    assert_eq!(
        scope.read(Some("task-64"), 0).await.unwrap()["result"]["count"],
        65
    );
    let board = Board::open(&root, Some(fenced), "fixture").await.unwrap();
    assert_eq!(
        board.incoming_batch(&root, 1022, 0, 32).await.unwrap(),
        first
    );
    assert_eq!(
        board
            .send(&sender, "message-1024", &root.run_id, json!(1024))
            .await
            .unwrap()["cursor"],
        1025
    );
    assert!(
        board
            .send(&sender, "message-1024", "*", json!(0))
            .await
            .is_err()
    );
    owner.shutdown().await;
    reopened.release_lease(&lease).await.unwrap();
}
#[cfg(feature = "network-storage")]
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL runtime test database"]
async fn postgres_native_task_and_message_scale() {
    native_network_collaboration_contract("NOFY_TEST_RUNTIME_POSTGRES_URL").await;
}
#[cfg(feature = "network-storage")]
#[tokio::test]
#[ignore = "requires dedicated MySQL runtime test database"]
async fn mysql_native_task_and_message_scale() {
    native_network_collaboration_contract("NOFY_TEST_RUNTIME_MYSQL_URL").await;
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
struct SnapshotChild {
    observed: Arc<Mutex<Vec<Arc<RunState>>>>,
    count: Arc<AtomicUsize>,
}
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
#[async_trait::async_trait]
impl ToolDispatch for SnapshotChild {
    fn is_resumable(&self) -> bool {
        true
    }
    fn recovery_identity(&self) -> Option<String> {
        Some("snapshot-child/v1".into())
    }
    async fn call(
        &self,
        id: nofy_tool::protocol::ToolId,
        _args: Value,
        ctx: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        let frozen = ctx
            .get::<crate::context::ToolInvocationState>()
            .expect("attached snapshot")
            .0
            .clone();
        self.observed.lock().unwrap().push(frozen);
        let count = self.count.fetch_add(1, Ordering::SeqCst) + 1;
        terminal_only(Ok(TypedToolOutput::from_value(id, json!({"count":count}))))
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn native_same_snapshot_recovery_cut_reuses_exact_arc_across_distinct_tasks() {
    for commit_first in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("tasks.sqlite");
        let raw = crate::durable::SqliteStore::open(&path).unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let observed = Arc::new(Mutex::new(Vec::new()));
        let mut root = RunContext::new("snapshot-thread", "snapshot-run");
        let mut drivers = ToolCatalog::new();
        drivers
            .insert(ToolEntry {
                definition: nofy_tool::types::ToolDefinition::function(
                    "child",
                    Some("snapshot fixture"),
                    json!({"type":"object"}),
                ),
                dispatch: Arc::new(SnapshotChild {
                    observed: observed.clone(),
                    count: count.clone(),
                }),
            })
            .unwrap();
        root.capabilities.insert(Drivers(drivers));
        let key =
            serde_json::to_string(&("agent-tasks/v1", &root.thread_id, &root.run_id)).unwrap();
        let snapshot = Arc::new(RunState {
            model_sequence: 123,
            messages: vec![Message::User {
                content: "snapshot".repeat(128 * 1024),
            }],
            ..Default::default()
        });
        // Real durable pending admissions, without any launch/physical dispatch.
        let mut data = TaskStorage::open(Some(Arc::new(raw.clone())), key, "fixture".into())
            .await
            .unwrap();
        for task in ["a", "b"] {
            data.admit(
                task,
                &LaunchTask {
                    tool: "child".into(),
                    arguments: json!({}),
                    call_id: format!("call-{task}"),
                    state: snapshot.clone(),
                    identity: "snapshot-child/v1".into(),
                },
                &Notify::new(),
                None,
            )
            .await
            .unwrap();
            data.settle(
                task,
                TaskOutcome::Paused(json!({"kind":"fixture"})),
                &Notify::new(),
            )
            .await
            .unwrap();
        }
        drop(data);
        let entered = Arc::new(Notify::new());
        let (scope, owner) = Scope::open(
            &root,
            Some(Arc::new(InterruptedBatch {
                store: Arc::new(raw),
                entered: entered.clone(),
                commit_first,
                interrupt_at: 1,
                writes: Arc::new(AtomicUsize::new(0)),
            })),
            "fixture",
            None,
        )
        .await
        .unwrap();
        let recovering = scope.clone();
        let attempt = tokio::spawn(async move { recovering.recover().await });
        tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        attempt.abort();
        assert!(attempt.await.unwrap_err().is_cancelled());
        assert!(scope.read(Some("a"), 0).await.is_err());
        assert_eq!(count.load(Ordering::SeqCst), 0);
        owner.shutdown().await;
        drop(scope);
        drop(owner);
        let reopened = crate::durable::SqliteStore::open(&path).unwrap();
        let (scope, owner) = Scope::open(&root, Some(Arc::new(reopened)), "fixture", None)
            .await
            .unwrap();
        let status = if commit_first { "running" } else { "paused" };
        assert_eq!(scope.read(Some("a"), 0).await.unwrap()["status"], status);
        assert_eq!(scope.read(Some("b"), 0).await.unwrap()["status"], status);
        scope.recover().await.unwrap();
        scope.finish().await.unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 2);
        {
            let observed = observed.lock().unwrap();
            let [a, b] = observed.as_slice() else {
                panic!("two distinct dispatches")
            };
            assert!(
                Arc::ptr_eq(a, b),
                "one recovery pass must share exact decoded immutable snapshot"
            );
            assert_eq!(
                serde_json::to_value(a.as_ref()).unwrap(),
                serde_json::to_value(snapshot.as_ref()).unwrap()
            );
        }
        assert_eq!(
            scope.read(Some("a"), 0).await.unwrap()["status"],
            "completed"
        );
        assert_eq!(
            scope.read(Some("b"), 0).await.unwrap()["status"],
            "completed"
        );
        owner.shutdown().await;
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn native_sqlite_sequential_attached_tasks_are_not_cumulative_capacity() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("tasks.sqlite");
    let store: Arc<dyn Checkpointer> = Arc::new(crate::durable::SqliteStore::open(&path).unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let root = context(count.clone());
    let (scope, owner) = Scope::open(&root, Some(store), "fixture", None)
        .await
        .unwrap();
    for i in 0..70 {
        let id = format!("task-{i}");
        let call = crate::tools::call_context(&format!("call-{i}"), &root).unwrap();
        scope.spawn(&id, "child", json!({}), &call).await.unwrap();
        assert_eq!(
            scope.read(Some(&id), 60000).await.unwrap()["result"]["count"],
            i + 1
        );
    }
    let page = scope.list_page(64, 3).await.unwrap();
    assert_eq!(page["next_cursor"], 67);
    assert_eq!(page["tasks"][0]["task_id"], "task-64");
    assert!(page["tasks"][0].get("result").is_none());
    let page = scope.list_page(67, 3).await.unwrap();
    assert!(page["next_cursor"].is_null());
    assert_eq!(page["tasks"][2]["task_id"], "task-69");
    scope.finish().await.unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 70);
    owner.shutdown().await;
}

#[tokio::test]
async fn native_settled_outcome_is_immutable_and_exact_replay_is_noop() {
    let store = Arc::new(InMemoryCheckpointer::default());
    let key = serde_json::to_string(&("agent-tasks/v1", "thread", "root")).unwrap();
    let mut tasks = TaskStorage::open(Some(store.clone()), key.clone(), "fixture".into())
        .await
        .unwrap();
    let task = LaunchTask {
        tool: "child".into(),
        arguments: json!({}),
        call_id: "call".into(),
        state: Arc::new(RunState::default()),
        identity: "identity".into(),
    };
    let notify = Notify::new();
    tasks.admit("one", &task, &notify, None).await.unwrap();
    let outcome = TaskOutcome::Completed(json!({"value":7}));
    tasks.settle("one", outcome.clone(), &notify).await.unwrap();
    let before = store.load(&key).await.unwrap().unwrap();
    tasks.settle("one", outcome, &notify).await.unwrap();
    assert!(
        tasks
            .settle("one", TaskOutcome::Completed(json!({"value":9})), &notify)
            .await
            .is_err()
    );
    assert!(tasks.reset(&["one".into()], &notify).await.is_err());
    let after = store.load(&key).await.unwrap().unwrap();
    assert_eq!(before.revision, after.revision);
    assert_eq!(tasks.view(Some("one")).await.unwrap()["result"]["value"], 7);
    let other = LaunchTask {
        call_id: "other".into(),
        ..task
    };
    tasks.admit("two", &other, &notify, None).await.unwrap();
    tasks
        .settle(
            "two",
            TaskOutcome::Paused(json!({"kind":"fixture"})),
            &notify,
        )
        .await
        .unwrap();
    assert!(
        tasks
            .settle("two", TaskOutcome::Completed(json!({})), &notify)
            .await
            .is_err()
    );
    tasks.reset(&["two".into()], &notify).await.unwrap();
    tasks
        .settle(
            "two",
            TaskOutcome::Completed(json!({"after":true})),
            &notify,
        )
        .await
        .unwrap();
    assert_eq!(
        tasks.view(Some("two")).await.unwrap()["result"]["after"],
        true
    );
}

// The shared fixture must compile with SQLite alone as well as network storage.
// Test identity uses the existing tempfile dependency; no production UUID feature.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
fn frozen_fixture_suffix() -> String {
    let dir = tempfile::Builder::new()
        .prefix("frozen-")
        .rand_bytes(24)
        .tempdir()
        .unwrap();
    dir.path().file_name().unwrap().to_str().unwrap().to_owned()
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
async fn exercise_frozen_task_snapshot_native(
    handle: &crate::runtime_contract::RuntimeHandle,
    path: Option<&std::path::Path>,
    mib: usize,
    fork_enabled: bool,
) {
    use crate::{
        lease::LeaseAuthority,
        state::{CheckpointWrite, FrozenSnapshotWrite, NativeHistoryWrite},
    };
    use std::time::{Duration, Instant};

    let suffix = frozen_fixture_suffix();
    let source_key = format!("frozen-source-{suffix}");
    let context = RunContext::new(format!("thread-{suffix}"), format!("root-{suffix}"));
    let journal_key =
        serde_json::to_string(&("agent-tasks/v1", &context.thread_id, &context.run_id)).unwrap();
    let lease = handle
        .acquire_lease(
            source_key.clone(),
            "frozen-test".into(),
            Duration::from_secs(120),
        )
        .await
        .unwrap();
    let store = Arc::new(handle.fenced_state(&lease).unwrap());
    assert!(store.supports_frozen_snapshot_batch());

    let mut state = RunState {
        complete: true,
        messages: vec![
            Message::User {
                content: "seed".into(),
            },
            Message::Assistant {
                content: "h".repeat(mib * 1024 * 1024),
                tool_calls: vec![],
            },
        ],
        ..Default::default()
    };
    let checkpoint = |revision, state| Checkpoint {
        version: 1,
        revision,
        composition: "fixture".into(),
        state,
    };
    let mut seal = store
        .save_native(
            &source_key,
            None,
            NativeHistoryWrite::full(checkpoint(1, state.clone())),
        )
        .await
        .unwrap()
        .unwrap();
    let mut ledger = TaskStorage::open(Some(store.clone()), journal_key.clone(), "fixture".into())
        .await
        .unwrap();
    let mut originals = Vec::new();
    let mut measurements = Vec::new();
    for step in 2..=3u64 {
        state.complete = false;
        state.model_sequence = step;
        let call = ToolCall {
            id: format!("call-{step}"),
            name: "agent_tasks".into(),
            arguments: json!({"step":step}),
        };
        state.in_flight = Some(call.clone());
        state.messages.push(Message::User {
            content: format!("new input {step}"),
        });
        let mut tail = RunState {
            complete: false,
            model_sequence: step,
            in_flight: Some(call.clone()),
            ..Default::default()
        };
        tail.messages = state.messages[2..].to_vec();
        let write = NativeHistoryWrite::delta(seal, &state, checkpoint(step, tail)).unwrap();
        seal = store
            .save_native(&source_key, Some(step - 1), write)
            .await
            .unwrap()
            .unwrap();
        // Confirm the logical source is exactly the one supplied at the
        // admitted tool boundary before exercising native fork admission.
        let snapshot = Arc::new(state.clone());
        let mut ctx = crate::tools::call_context(&call.id, &context).unwrap();
        ctx.insert(crate::context::ToolInvocationState(snapshot.clone()));
        ctx.insert(crate::context::FrozenToolHistorySource {
            seal: seal.clone(),
            state: Arc::downgrade(&snapshot),
        });
        let task = LaunchTask {
            tool: "child".into(),
            arguments: json!({"step":step}),
            call_id: call.id,
            state: snapshot.clone(),
            identity: "fixture-child/v1".into(),
        };
        let id = format!("task-{step}");
        let start = Instant::now();
        ledger
            .admit(&id, &task, &Notify::new(), fork_enabled.then_some(&ctx))
            .await
            .unwrap();
        measurements.push(start.elapsed().as_micros());
        originals.push((id, snapshot));
    }
    // An invalid sibling CAS rolls back the published head and destination
    // checkpoint, not merely the task marker.
    let rejected = format!("rejected-{suffix}");
    assert!(
        store
            .save_frozen_snapshot_batch(
                FrozenSnapshotWrite {
                    source: seal.clone(),
                    key: rejected.clone(),
                    composition: "fixture".into()
                },
                vec![CheckpointWrite {
                    key: journal_key.clone(),
                    expected: None,
                    checkpoint: checkpoint(1, RunState::default())
                }],
            )
            .await
            .is_err()
    );
    assert!(store.load(&rejected).await.unwrap().is_none());

    #[cfg(feature = "sqlite")]
    if let Some(path) = path {
        let conn = rusqlite::Connection::open(path).unwrap();
        let original: String = conn
            .query_row(
                "SELECT payload FROM agent_runtime_checkpoints WHERE key=?1",
                [&source_key],
                |r| r.get(0),
            )
            .unwrap();
        let mut corrupted: Value = serde_json::from_str(&original).unwrap();
        corrupted["state"]["data"] = json!({"different":"same revision and head"});
        conn.execute(
            "UPDATE agent_runtime_checkpoints SET payload=?1 WHERE key=?2",
            rusqlite::params![serde_json::to_string(&corrupted).unwrap(), source_key],
        )
        .unwrap();
        let corrupted_dest = format!("corrupted-snapshot-{suffix}");
        let corrupted_marker = format!("corrupted-marker-{suffix}");
        assert!(
            store
                .save_frozen_snapshot_batch(
                    FrozenSnapshotWrite {
                        source: seal.clone(),
                        key: corrupted_dest.clone(),
                        composition: "fixture".into()
                    },
                    vec![CheckpointWrite {
                        key: corrupted_marker.clone(),
                        expected: None,
                        checkpoint: checkpoint(1, RunState::default())
                    }],
                )
                .await
                .is_err()
        );
        assert!(store.load(&corrupted_dest).await.unwrap().is_none());
        assert!(store.load(&corrupted_marker).await.unwrap().is_none());
        conn.execute(
            "UPDATE agent_runtime_checkpoints SET payload=?1 WHERE key=?2",
            rusqlite::params![original, source_key],
        )
        .unwrap();
    }

    // Replace the parent entirely, then recover each immutable admission.
    store
        .save(&source_key, Some(3), checkpoint(4, RunState::default()))
        .await
        .unwrap();
    let stale_snapshot = format!("stale-snapshot-{suffix}");
    let stale_marker = format!("stale-marker-{suffix}");
    assert!(
        store
            .save_frozen_snapshot_batch(
                FrozenSnapshotWrite {
                    source: seal,
                    key: stale_snapshot.clone(),
                    composition: "fixture".into()
                },
                vec![CheckpointWrite {
                    key: stale_marker.clone(),
                    expected: None,
                    checkpoint: checkpoint(1, RunState::default())
                }],
            )
            .await
            .is_err()
    );
    assert!(store.load(&stale_snapshot).await.unwrap().is_none());
    assert!(store.load(&stale_marker).await.unwrap().is_none());
    drop(ledger);
    let ledger = TaskStorage::open(Some(store.clone()), journal_key, "fixture".into())
        .await
        .unwrap();
    let restored = ledger.recoverable().await.unwrap();
    assert_eq!(restored.len(), 2);
    for ((id, actual), (expected_id, expected)) in restored.into_iter().zip(originals.iter()) {
        assert_eq!(&id, expected_id);
        assert_eq!(actual.state.model_sequence, expected.model_sequence);
        assert_eq!(actual.state.messages, expected.messages);
        assert_eq!(
            serde_json::to_value(&*actual.state).unwrap(),
            serde_json::to_value(&**expected).unwrap()
        );
    }
    #[cfg(feature = "sqlite")]
    if let Some(path) = path {
        let conn = rusqlite::Connection::open(path).unwrap();
        let (roots, blob_count, bytes, checkpoint_bytes): (u64,u64,u64,u64) = conn.query_row(
            "SELECT (SELECT count(*) FROM agent_runtime_history_roots_v1), (SELECT count(*) FROM agent_runtime_history_blobs_v1), (SELECT COALESCE(sum(byte_len),0) FROM agent_runtime_history_blobs_v1), (SELECT COALESCE(sum(length(CAST(payload AS BLOB))),0) FROM agent_runtime_checkpoints)",
            [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
        // Source replacement retires its root, not the two task snapshot
        // roots. The original two messages were one oversized whole chunk
        // or two chunks; no new copy of the large original bytes.
        assert_eq!(roots, if fork_enabled { 2 } else { 0 });
        if fork_enabled {
            assert!(checkpoint_bytes < 64 * 1024);
        } else {
            assert!(checkpoint_bytes >= (2 * mib * 1024 * 1024) as u64);
        }
        assert!(blob_count <= 2);
        assert!(bytes < (mib * 1024 * 1024 + 4096) as u64);
        eprintln!(
            "native_frozen_snapshot mib={mib} fork={fork_enabled} roots={roots} chunks={blob_count} stored_blob_bytes={bytes} checkpoint_bytes={checkpoint_bytes} admission_us={measurements:?}"
        );
    }
    #[cfg(not(feature = "sqlite"))]
    let _ = (path, measurements);
    handle.release_lease(&lease).await.unwrap();
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_frozen_task_snapshot_native() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("frozen.sqlite");
    let native = crate::durable::SqliteStore::open(&path).unwrap();
    exercise_frozen_task_snapshot_native(
        &crate::runtime_contract::RuntimeHandle::erase(native),
        Some(&path),
        1,
        true,
    )
    .await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
#[ignore = "explicit distinct-state native snapshot storage profile"]
async fn sqlite_frozen_task_snapshot_native_profile() {
    for mib in [1, 10, 100] {
        for fork_enabled in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("frozen.sqlite");
            let native = crate::durable::SqliteStore::open(&path).unwrap();
            exercise_frozen_task_snapshot_native(
                &crate::runtime_contract::RuntimeHandle::erase(native),
                Some(&path),
                mib,
                fork_enabled,
            )
            .await;
        }
    }
}

#[cfg(feature = "network-storage")]
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL database"]
async fn postgres_frozen_task_snapshot_native() {
    let native = crate::network_storage::NetworkRuntimeCore::connect(
        &std::env::var("NOFY_TEST_RUNTIME_POSTGRES_URL").unwrap(),
    )
    .await
    .unwrap();
    exercise_frozen_task_snapshot_native(
        &crate::runtime_contract::RuntimeHandle::erase(native),
        None,
        1,
        true,
    )
    .await;
}

#[cfg(feature = "network-storage")]
#[tokio::test]
#[ignore = "requires dedicated MySQL database"]
async fn mysql_frozen_task_snapshot_native() {
    let native = crate::network_storage::NetworkRuntimeCore::connect(
        &std::env::var("NOFY_TEST_RUNTIME_MYSQL_URL").unwrap(),
    )
    .await
    .unwrap();
    exercise_frozen_task_snapshot_native(
        &crate::runtime_contract::RuntimeHandle::erase(native),
        None,
        1,
        true,
    )
    .await;
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) struct FrozenMediaTask {
    pub(crate) source_key: String,
    context: RunContext,
    expected: Arc<RunState>,
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) async fn freeze_media_task(
    handle: &crate::runtime_contract::RuntimeHandle,
    reference: crate::media::MediaReference,
) -> FrozenMediaTask {
    use crate::{lease::LeaseAuthority, state::NativeHistoryWrite};
    let suffix = frozen_fixture_suffix();
    let source_key = format!("frozen-media-parent-{suffix}");
    let context = RunContext::new(
        format!("media-thread-{suffix}"),
        format!("media-root-{suffix}"),
    );
    let key =
        serde_json::to_string(&("agent-tasks/v1", &context.thread_id, &context.run_id)).unwrap();
    let lease = handle
        .acquire_lease(
            source_key.clone(),
            "media-seed".into(),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();
    let store = Arc::new(handle.fenced_state(&lease).unwrap());
    let mut initial = RunState {
        messages: vec![
            Message::System {
                content: "system authority".into(),
            },
            Message::UserParts {
                content: vec![crate::InputPart::Media { reference }],
            },
            Message::Assistant {
                content: "A".repeat(300_000),
                tool_calls: vec![],
            },
            Message::User {
                content: "ordered follow-up".into(),
            },
            Message::Assistant {
                content: "B".repeat(300_000),
                tool_calls: vec![],
            },
        ],
        complete: true,
        ..Default::default()
    };
    let seal = store
        .save_native(
            &source_key,
            None,
            NativeHistoryWrite::full(Checkpoint {
                version: 1,
                revision: 1,
                composition: "fixture".into(),
                state: initial.clone(),
            }),
        )
        .await
        .unwrap()
        .unwrap();
    let call = ToolCall {
        id: "spawn-media-child".into(),
        name: "agent_tasks".into(),
        arguments: json!({}),
    };
    initial.complete = false;
    initial.in_flight = Some(call.clone());
    initial.model_sequence = 7;
    let tail = RunState {
        complete: false,
        in_flight: Some(call.clone()),
        model_sequence: 7,
        ..Default::default()
    };
    let write = NativeHistoryWrite::delta(
        seal,
        &initial,
        Checkpoint {
            version: 1,
            revision: 2,
            composition: "fixture".into(),
            state: tail,
        },
    )
    .unwrap();
    let seal = store
        .save_native(&source_key, Some(1), write)
        .await
        .unwrap()
        .unwrap();
    let expected = Arc::new(initial);
    let mut ctx = crate::tools::call_context(&call.id, &context).unwrap();
    ctx.insert(crate::context::ToolInvocationState(expected.clone()));
    ctx.insert(crate::context::FrozenToolHistorySource {
        seal,
        state: Arc::downgrade(&expected),
    });
    let mut ledger = TaskStorage::open(Some(store.clone()), key, "fixture".into())
        .await
        .unwrap();
    ledger
        .admit(
            "media-child",
            &LaunchTask {
                tool: "child".into(),
                arguments: json!({}),
                call_id: call.id,
                state: expected.clone(),
                identity: "snapshot-child/v1".into(),
            },
            &Notify::new(),
            Some(&ctx),
        )
        .await
        .unwrap();
    // Simulate a committed parent replacement. Its logical checkpoint
    // contains no remaining history or media reference.
    store
        .save(
            &source_key,
            Some(2),
            Checkpoint {
                version: 1,
                revision: 3,
                composition: "fixture".into(),
                state: RunState::default(),
            },
        )
        .await
        .unwrap();
    drop(ledger);
    handle.release_lease(&lease).await.unwrap();
    FrozenMediaTask {
        source_key,
        context,
        expected,
    }
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) async fn recover_frozen_media_task(
    handle: &crate::runtime_contract::RuntimeHandle,
    mut fixture: FrozenMediaTask,
) {
    use crate::lease::LeaseAuthority;
    let lease = handle
        .acquire_lease(
            fixture.source_key.clone(),
            "media-recover".into(),
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap();
    let fenced = Arc::new(handle.fenced_state(&lease).unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let observed = Arc::new(Mutex::new(Vec::new()));
    let mut drivers = ToolCatalog::new();
    drivers
        .insert(ToolEntry {
            definition: nofy_tool::types::ToolDefinition::function(
                "child",
                Some("media snapshot fixture"),
                json!({"type":"object"}),
            ),
            dispatch: Arc::new(SnapshotChild {
                observed: observed.clone(),
                count: count.clone(),
            }),
        })
        .unwrap();
    fixture.context.capabilities.insert(Drivers(drivers));
    let (scope, owner) = Scope::open(&fixture.context, Some(fenced.clone()), "fixture", None)
        .await
        .unwrap();
    scope.recover().await.unwrap();
    scope.finish().await.unwrap();
    assert_eq!(
        scope.read(Some("media-child"), 0).await.unwrap()["result"]["count"],
        1
    );
    owner.shutdown().await;
    drop(scope);
    // Reopen the attached-task journal again under the same live authority.
    let (scope, owner) = Scope::open(&fixture.context, Some(fenced), "fixture", None)
        .await
        .unwrap();
    scope.recover().await.unwrap();
    scope.finish().await.unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);
    {
        let observed = observed.lock().unwrap();
        let [actual] = observed.as_slice() else {
            panic!("one recovered execution")
        };
        assert_eq!(
            serde_json::to_value(actual.as_ref()).unwrap(),
            serde_json::to_value(fixture.expected.as_ref()).unwrap()
        );
    }
    owner.shutdown().await;
    handle.release_lease(&lease).await.unwrap();
}
