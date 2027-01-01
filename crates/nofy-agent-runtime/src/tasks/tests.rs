use super::*;
use crate::{
    AgentBuilder, Components, InMemoryCheckpointer, Message, Model, ModelRequest, ModelResponse,
    StaticPrompt, ToolCall, ToolEntry,
};
use nofy_tool::runtime::{ListToolsContext, Tool};
use nofy_tool::types::ToolDescription;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicUsize, Ordering};

mod admission;
mod attached_primitive;
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) use admission::{freeze_media_task, recover_frozen_media_task};
#[cfg(feature = "sqlite")]
mod scale_baseline;

#[cfg(feature = "sqlite")]
mod cancellation;

struct Effect {
    count: Arc<AtomicUsize>,
    barrier: Arc<tokio::sync::Barrier>,
}
// Deterministic protocol fixture; actual provider acceptance is tested separately.
struct EffectDriver;
struct SpawnDriver;
#[async_trait::async_trait]
impl Model for SpawnDriver {
    async fn complete(
        &self,
        request: ModelRequest,
        _: &RunContext,
    ) -> Result<ModelResponse, Error> {
        Ok(
            if matches!(request.messages.last(), Some(Message::Tool { .. })) {
                ModelResponse {
                    output: "parent complete".into(),
                    ..Default::default()
                }
            } else {
                ModelResponse {
                    tool_calls: vec![ToolCall {
                        id: "spawn".into(),
                        name: "agent_tasks".into(),
                        arguments: json!({"action":"spawn","task_id":"one","tool":"child","arguments":{"prompt":"effect"}}),
                    }],
                    ..Default::default()
                }
            },
        )
    }
}
struct Approval(Arc<AtomicBool>);
#[async_trait::async_trait]
impl crate::Policy for Approval {
    async fn admit(
        &self,
        _: &ToolCall,
        _: &RunState,
        _: &RunContext,
    ) -> Result<crate::Admission, Error> {
        Ok(if self.0.load(Ordering::SeqCst) {
            crate::Admission::Allow
        } else {
            crate::Admission::Pause(json!({"kind":"approval-required"}))
        })
    }
}
struct DriverBinding(Drivers);
impl crate::context::ContextBinding for DriverBinding {
    fn bind(&self, context: &mut RunContext) -> Result<(), Error> {
        context.capabilities.insert(self.0.clone());
        Ok(())
    }
}
struct TestScopeTool;
#[async_trait::async_trait]
impl nofy_tool::runtime::ToolDispatch for TestScopeTool {
    fn is_resumable(&self) -> bool {
        true
    }
    fn recovery_identity(&self) -> Option<String> {
        Some("test-scope-tool/v1".into())
    }
    async fn call(
        &self,
        id: nofy_tool::protocol::ToolId,
        args: Value,
        ctx: ToolCallContext,
    ) -> nofy_tool::runtime::ToolStream<nofy_tool::runtime::TypedToolOutput> {
        let res = async {
            let scope = ctx
                .get::<Scope>()
                .ok_or_else(|| Error::Composition("task scope unavailable".into()))?;
            match args.get("action").and_then(Value::as_str).unwrap_or("") {
                "spawn" => {
                    scope
                        .spawn(
                            args["task_id"].as_str().unwrap(),
                            args["tool"].as_str().unwrap(),
                            args["arguments"].clone(),
                            &ctx,
                        )
                        .await
                }
                "poll" => scope.read(args["task_id"].as_str(), 0).await,
                "wait" => {
                    scope
                        .read(
                            args["task_id"].as_str(),
                            args.get("timeout_ms")
                                .and_then(Value::as_u64)
                                .unwrap_or(60000),
                        )
                        .await
                }
                "cancel" => scope.cancel(args["task_id"].as_str().unwrap()).await,
                "list" => scope.read(None, 0).await,
                _ => Err(Error::Tool("unknown task action".into())),
            }
        }
        .await;
        nofy_tool::runtime::terminal_only(
            res.map(|v| nofy_tool::runtime::TypedToolOutput::from_value(id, v))
                .map_err(|e| nofy_tool::runtime::ToolError::custom("test_tasks", e.to_string())),
        )
    }
}
#[tokio::test]
async fn parent_join_pauses_and_explicit_resume_finishes_child_once() {
    let count = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let allowed = Arc::new(AtomicBool::new(false));
    let mut components = Components::default();
    components
        .models
        .insert("effect".into(), Arc::new(EffectDriver));
    components
        .models
        .insert("spawn".into(), Arc::new(SpawnDriver));
    components
        .prompts
        .insert("prompt".into(), Arc::new(StaticPrompt("execute".into())));
    components
        .policies
        .insert("approval".into(), Arc::new(Approval(allowed.clone())));
    let mut effects = ToolCatalog::new();
    effects
        .insert(ToolEntry::typed(Effect {
            count: count.clone(),
            barrier: barrier.clone(),
        }))
        .unwrap();
    components.tool_packs.insert("effects".into(), effects);
    let child = AgentBuilder::new("child")
        .model("effect")
        .prompt("prompt")
        .tools("effects")
        .policy("approval")
        .compile(&components)
        .unwrap();
    let mut children = ToolCatalog::new();
    children.insert(child.as_tool("child", "child")).unwrap();
    let mut tasks = ToolCatalog::new();
    tasks
        .insert(ToolEntry {
            definition: nofy_tool::types::ToolDefinition::function(
                "agent_tasks",
                Some("test scope tool"),
                json!({"type": "object"}),
            ),
            dispatch: Arc::new(TestScopeTool),
        })
        .unwrap();
    components.tool_packs.insert("tasks".into(), tasks);
    let parent = AgentBuilder::new("parent")
        .model("spawn")
        .prompt("prompt")
        .tools("tasks")
        .compile(&components)
        .unwrap()
        .with_binding("tasks", Arc::new(DriverBinding(Drivers(children))))
        .with_checkpointer(Arc::new(InMemoryCheckpointer::default()));
    let context = RunContext::new("parent", "root");
    let outcome = parent
        .invoke(crate::RunInput::new("run"), context.clone())
        .await
        .unwrap();
    assert!(
        matches!(outcome, crate::RunOutcome::Paused { .. }),
        "{outcome:?}"
    );
    assert_eq!(count.load(Ordering::SeqCst), 0);
    allowed.store(true, Ordering::SeqCst);
    let resumed =
        tokio::spawn(async move { parent.invoke(crate::RunInput::resume(), context).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), barrier.wait())
        .await
        .unwrap();
    assert!(matches!(
        resumed.await.unwrap().unwrap(),
        crate::RunOutcome::Completed { .. }
    ));
    assert_eq!(count.load(Ordering::SeqCst), 1);
}
#[async_trait::async_trait]
impl Model for EffectDriver {
    async fn complete(
        &self,
        request: ModelRequest,
        _: &RunContext,
    ) -> Result<ModelResponse, Error> {
        Ok(
            if matches!(request.messages.last(), Some(Message::Tool { .. })) {
                ModelResponse {
                    output: "done".into(),
                    ..Default::default()
                }
            } else {
                ModelResponse {
                    tool_calls: vec![ToolCall {
                        id: "effect".into(),
                        name: "effect".into(),
                        arguments: json!({}),
                    }],
                    ..Default::default()
                }
            },
        )
    }
}
impl Tool for Effect {
    type Args = Value;
    type Output = Value;
    fn id(&self) -> nofy_tool::protocol::ToolId {
        nofy_tool::protocol::ToolId::new("effect").unwrap()
    }
    fn description(&self, _: &ListToolsContext) -> ToolDescription {
        ToolDescription::new("effect", "Count a real effect after concurrent admission")
    }
    async fn run(
        &self,
        _: ToolCallContext,
        _: Value,
    ) -> Result<Value, nofy_tool::runtime::ToolError> {
        self.barrier.wait().await;
        Ok(json!({"count":self.count.fetch_add(1, Ordering::SeqCst) + 1}))
    }
}
#[tokio::test]
async fn asynchronous_children_run_concurrently_and_recovery_keeps_receipts() {
    let count = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(tokio::sync::Barrier::new(3));
    let mut components = Components::default();
    components
        .models
        .insert("driver".into(), Arc::new(EffectDriver));
    components.prompts.insert(
        "prompt".into(),
        Arc::new(StaticPrompt("execute effect".into())),
    );
    let mut effects = ToolCatalog::new();
    effects
        .insert(ToolEntry::typed(Effect {
            count: count.clone(),
            barrier: barrier.clone(),
        }))
        .unwrap();
    components.tool_packs.insert("effects".into(), effects);
    let program = AgentBuilder::new("child")
        .model("driver")
        .prompt("prompt")
        .tools("effects")
        .compile(&components)
        .unwrap();
    let mut children = ToolCatalog::new();
    children
        .insert(program.as_tool("child", "Run child"))
        .unwrap();
    let store: Arc<dyn Checkpointer> = Arc::new(InMemoryCheckpointer::default());
    let mut context = RunContext::new("parent-thread", "parent-run");
    context.capabilities.insert(Drivers(children));
    let (scope, owner) = Scope::open(&context, Some(store.clone()), "parent", None)
        .await
        .unwrap();
    let one = crate::tools::call_context("spawn-one", &context).unwrap();
    let two = crate::tools::call_context("spawn-two", &context).unwrap();
    scope
        .spawn("one", "child", json!({"prompt":"a"}), &one)
        .await
        .unwrap();
    scope
        .spawn("two", "child", json!({"prompt":"b"}), &two)
        .await
        .unwrap();
    if tokio::time::timeout(std::time::Duration::from_secs(5), barrier.wait())
        .await
        .is_err()
    {
        panic!(
            "children failed before the concurrency barrier: {}",
            scope.peek(None).await.unwrap()
        );
    }
    tokio::time::timeout(std::time::Duration::from_secs(5), scope.finish())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 2);
    assert_eq!(
        scope.read(Some("one"), 0).await.unwrap()["status"],
        "completed"
    );
    assert!(
        scope
            .spawn("one", "child", json!({"prompt":"changed"}), &one)
            .await
            .is_err()
    );
    owner.shutdown().await;
    let (restored, restored_owner) = Scope::open(&context, Some(store), "parent", None)
        .await
        .unwrap();
    restored.recover().await.unwrap();
    restored.finish().await.unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 2);
    restored_owner.shutdown().await;
}
#[tokio::test]
async fn message_board_persists_idempotence_and_filters_recipients() {
    let store: Arc<dyn Checkpointer> = Arc::new(InMemoryCheckpointer::default());
    let parent = RunContext::new("thread", "root");
    let board = Board::open(&parent, Some(store.clone()), "root-composition")
        .await
        .unwrap();
    let child = RunContext::new("child-thread", "child");
    board
        .send(&parent, "direct", "child", json!({"task":"inspect"}))
        .await
        .unwrap();
    board
        .send(&parent, "direct", "child", json!({"task":"inspect"}))
        .await
        .unwrap();
    assert!(
        board
            .send(&parent, "direct", "other", json!({}))
            .await
            .is_err()
    );
    assert_eq!(
        board.read(&child, 0, 0).await.unwrap()["messages"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        board
            .read(&RunContext::new("t", "other"), 0, 0)
            .await
            .unwrap()["messages"],
        json!([])
    );
    let restored = Board::open(&parent, Some(store), "root-composition")
        .await
        .unwrap();
    assert_eq!(restored.read(&child, 0, 0).await.unwrap()["next_cursor"], 1);
    let unrelated = Board::open(
        &RunContext::new("other-thread", "other-root"),
        None,
        "root-composition",
    )
    .await
    .unwrap();
    assert_eq!(
        unrelated.read(&child, 0, 0).await.unwrap()["messages"],
        json!([])
    );
}

#[tokio::test]
async fn recover_preflights_all_tasks_before_clearing_outcomes_or_launching_any() {
    let count = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(tokio::sync::Barrier::new(1));
    let mut components = Components::default();
    components
        .models
        .insert("driver".into(), Arc::new(EffectDriver));
    components.prompts.insert(
        "prompt".into(),
        Arc::new(StaticPrompt("execute effect".into())),
    );
    let mut effects = ToolCatalog::new();
    effects
        .insert(ToolEntry::typed(Effect {
            count: count.clone(),
            barrier,
        }))
        .unwrap();
    components.tool_packs.insert("effects".into(), effects);
    let valid_child = AgentBuilder::new("valid-child")
        .model("driver")
        .prompt("prompt")
        .tools("effects")
        .compile(&components)
        .unwrap();
    let valid_entry = valid_child.as_tool("valid_child", "Valid child");
    let valid_identity = valid_entry.dispatch.recovery_identity().unwrap();

    let mut drivers = ToolCatalog::new();
    drivers.insert(valid_entry).unwrap();

    let store: Arc<dyn Checkpointer> = Arc::new(InMemoryCheckpointer::default());
    let mut context = RunContext::new("parent-thread", "parent-run");
    context.capabilities.insert(Drivers(drivers));

    let key =
        serde_json::to_string(&("agent-tasks/v1", &context.thread_id, &context.run_id)).unwrap();
    let mut ledger = Ledger::default();
    ledger.tasks.insert(
        "a-valid".into(),
        Task {
            tool: "valid_child".into(),
            arguments: json!({"prompt": "run"}),
            call_id: "call-a".into(),
            state: RunState::default(),
            identity: valid_identity,
            outcome: Some(TaskOutcome::Paused(json!({"kind": "approval"}))),
        },
    );
    ledger.tasks.insert(
        "b-missing-driver".into(),
        Task {
            tool: "removed_child".into(),
            arguments: json!({"prompt": "run"}),
            call_id: "call-b".into(),
            state: RunState::default(),
            identity: "stale-identity".into(),
            outcome: Some(TaskOutcome::Paused(json!({"kind": "approval"}))),
        },
    );
    store
        .save(
            &key,
            None,
            crate::Checkpoint {
                version: 1,
                revision: 1,
                composition: "parent".into(),
                state: RunState {
                    data: serde_json::to_value(&ledger).unwrap(),
                    complete: true,
                    ..Default::default()
                },
            },
        )
        .await
        .unwrap();

    let (scope, owner) = Scope::open(&context, Some(store.clone()), "parent", None)
        .await
        .unwrap();
    // Opening the original v1 ledger is an explicit atomic migration, not
    // a partial recovery admission. Take the before image after migration.
    let baseline = store.load(&key).await.unwrap().unwrap();
    assert_eq!(baseline.revision, 2);
    assert_eq!(baseline.state.data["format"], "tasks-v2");
    let before_a = scope.read(Some("a-valid"), 0).await.unwrap();
    let before_b = scope.read(Some("b-missing-driver"), 0).await.unwrap();
    assert_eq!(before_a["status"], "paused");
    assert_eq!(before_b["status"], "paused");
    assert!(matches!(scope.recover().await, Err(Error::Checkpoint(_))));
    tokio::task::yield_now().await;
    assert_eq!(count.load(Ordering::SeqCst), 0);
    let checkpoint = store.load(&key).await.unwrap().unwrap();
    assert_eq!(checkpoint.revision, baseline.revision);
    assert_eq!(checkpoint.state.data, baseline.state.data);
    assert_eq!(scope.read(Some("a-valid"), 0).await.unwrap(), before_a);
    assert_eq!(
        scope.read(Some("b-missing-driver"), 0).await.unwrap(),
        before_b
    );
    owner.shutdown().await;
}

#[tokio::test]
async fn attached_dispatch_panic_preserves_recoverable_task_and_wakes_waiters() {
    struct PanicDispatch;
    #[async_trait::async_trait]
    impl nofy_tool::runtime::ToolDispatch for PanicDispatch {
        fn is_resumable(&self) -> bool {
            true
        }
        fn recovery_identity(&self) -> Option<String> {
            Some("panic/v1".into())
        }
        async fn call(
            &self,
            id: nofy_tool::protocol::ToolId,
            _: Value,
            ctx: ToolCallContext,
        ) -> nofy_tool::runtime::ToolStream<nofy_tool::runtime::TypedToolOutput> {
            if ctx
                .get::<nofy_tool::runtime::ResumeInvocation>()
                .is_some_and(|v| v.0)
            {
                return nofy_tool::runtime::terminal_only(Ok(
                    nofy_tool::runtime::TypedToolOutput::from_value(id, json!({"recovered":true})),
                ));
            }
            panic!("simulated outer dispatch panic");
        }
    }
    let mut children = ToolCatalog::new();
    children
        .insert(ToolEntry {
            definition: nofy_tool::types::ToolDefinition::function(
                "panic_child",
                None::<String>,
                json!({"type":"object"}),
            ),
            dispatch: Arc::new(PanicDispatch),
        })
        .unwrap();
    let store: Arc<dyn Checkpointer> = Arc::new(InMemoryCheckpointer::default());
    let mut context = RunContext::new("panic-parent", "panic-root");
    context.capabilities.insert(Drivers(children));
    let (scope, owner) = Scope::open(&context, Some(store.clone()), "parent", None)
        .await
        .unwrap();
    let ctx = crate::tools::call_context("spawn-panic", &context).unwrap();
    scope
        .spawn("one", "panic_child", json!({}), &ctx)
        .await
        .unwrap();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        scope.read(Some("one"), 60000),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result["status"], "checkpoint", "{result}");
    assert!(matches!(scope.finish().await, Err(Error::Checkpoint(_))));
    owner.shutdown().await;
    let (restored, restored_owner) = Scope::open(&context, Some(store), "parent", None)
        .await
        .unwrap();
    restored.recover().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), restored.finish())
        .await
        .unwrap()
        .unwrap();
    let result = restored.read(Some("one"), 0).await.unwrap();
    assert_eq!(result["status"], "completed");
    assert_eq!(result["result"]["recovered"], true);
    restored_owner.shutdown().await;
}

#[tokio::test]
async fn attached_task_retains_typed_model_failure_and_legacy_result_string() {
    struct RateLimitedModel;
    #[async_trait::async_trait]
    impl Model for RateLimitedModel {
        async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
            Err(crate::model::ModelFailure {
                category: "rate_limit".into(),
                message: "provider temporarily rejected".into(),
                status: Some(429),
                retryable: true,
                retry_after_ms: Some(2500),
                code: Some("rate_limited".into()),
                details: json!({}),
            }
            .into())
        }
    }
    let mut components = Components::default();
    components
        .models
        .insert("limited".into(), Arc::new(RateLimitedModel));
    components
        .prompts
        .insert("prompt".into(), Arc::new(StaticPrompt("execute".into())));
    let child = AgentBuilder::new("limited")
        .model("limited")
        .prompt("prompt")
        .compile(&components)
        .unwrap();
    let mut children = ToolCatalog::new();
    children
        .insert(child.as_tool("child", "test child"))
        .unwrap();
    let store: Arc<dyn Checkpointer> = Arc::new(InMemoryCheckpointer::default());
    let mut context = RunContext::new("typed-parent", "typed-root");
    context.capabilities.insert(Drivers(children));
    let (scope, owner) = Scope::open(&context, Some(store.clone()), "parent", None)
        .await
        .unwrap();
    let ctx = crate::tools::call_context("spawn", &context).unwrap();
    scope
        .spawn("one", "child", json!({"prompt":"test"}), &ctx)
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), scope.finish())
        .await
        .unwrap()
        .unwrap();
    let result = scope.read(Some("one"), 0).await.unwrap();
    assert_eq!(result["status"], "failed", "{result}");
    assert!(result["result"].as_str().is_some());
    assert_eq!(result["failure"]["kind"], "model_failure");
    assert_eq!(result["failure"]["model_failure"]["status"], 429);
    assert_eq!(result["failure"]["model_failure"]["retry_after_ms"], 2500);
    assert!(
        result["failure"]["model_failure"]["details"]["_nofy_child_scope"]["run_id"].is_string()
    );
    owner.shutdown().await;
    let (restored, restored_owner) = Scope::open(&context, Some(store), "parent", None)
        .await
        .unwrap();
    assert_eq!(restored.read(Some("one"), 0).await.unwrap(), result);
    restored_owner.shutdown().await;
}
