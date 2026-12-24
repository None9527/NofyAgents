use nofy_agent_runtime::{governance::*, *};
use nofy_tool::runtime::{Tool, ToolCallContext};
use nofy_tool::types::ToolDescription;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::Notify;

struct Script {
    calls: Arc<AtomicUsize>,
    tool: Option<&'static str>,
    retry_once: bool,
    bound: bool,
    overrun: bool,
}
#[async_trait::async_trait]
impl Model for Script {
    async fn request_bound(
        &self,
        _: &ModelRequest,
        _: &RunContext,
    ) -> Result<model::ModelRequestBound, Error> {
        Ok(model::ModelRequestBound {
            max_calls: 1,
            max_input_tokens: self.bound.then_some(10),
            max_output_tokens: self.bound.then_some(10),
        })
    }
    async fn complete(
        &self,
        request: ModelRequest,
        _: &RunContext,
    ) -> Result<ModelResponse, Error> {
        let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
        if self.retry_once && attempt == 0 {
            return Err(model::ModelFailure {
                category: "transport".into(),
                message: "temporary".into(),
                status: Some(503),
                retryable: true,
                retry_after_ms: None,
                code: None,
                details: Value::Null,
            }
            .into());
        }
        let tool_calls = if request
            .messages
            .iter()
            .any(|message| matches!(message, Message::Tool { .. }))
        {
            vec![]
        } else {
            self.tool
                .map(|name| ToolCall {
                    id: "provider-id".into(),
                    name: name.into(),
                    arguments: if name == "child" {
                        json!({"prompt":"child query"})
                    } else {
                        json!({})
                    },
                })
                .into_iter()
                .collect()
        };
        Ok(ModelResponse {
            output: "answer".into(),
            tool_calls,
            input_tokens: if self.overrun { 11 } else { 3 },
            output_tokens: 2,
            ..Default::default()
        })
    }
}
fn script(calls: Arc<AtomicUsize>, tool: Option<&'static str>) -> Arc<dyn Model> {
    Arc::new(Script {
        calls,
        tool,
        retry_once: false,
        bound: false,
        overrun: false,
    })
}
struct Effect(Arc<AtomicUsize>);
impl Tool for Effect {
    type Args = Value;
    type Output = Value;
    fn id(&self) -> nofy_tool::protocol::ToolId {
        nofy_tool::protocol::ToolId::new("effect").unwrap()
    }
    fn description(&self, _: &nofy_tool::runtime::ListToolsContext) -> ToolDescription {
        let mut description = ToolDescription::new("effect", "Record one effect");
        description.arguments_schema = Some(json!({"type":"object","additionalProperties":false}));
        description
    }
    async fn run(
        &self,
        _: ToolCallContext,
        _: Value,
    ) -> Result<Value, nofy_tool::runtime::ToolError> {
        Ok(json!({"count":self.0.fetch_add(1, Ordering::SeqCst)+1}))
    }
}
fn build(model: Arc<dyn Model>, tools: Vec<ToolEntry>) -> Agent {
    build_with_settings(model, tools, Settings::default())
}
fn build_with_settings(model: Arc<dyn Model>, tools: Vec<ToolEntry>, settings: Settings) -> Agent {
    let mut components = Components::default();
    components.models.insert("model".into(), model);
    components
        .prompts
        .insert("prompt".into(), Arc::new(StaticPrompt("test".into())));
    let mut catalog = ToolCatalog::new();
    for entry in tools {
        catalog.insert(entry).unwrap();
    }
    components.tool_packs.insert("tools".into(), catalog);
    AgentBuilder::new("governed")
        .settings(settings)
        .model("model")
        .prompt("prompt")
        .tools("tools")
        .compile(&components)
        .unwrap()
}
fn profile(
    store: Arc<dyn BudgetStore>,
    limits: BudgetLimits,
    attempts: u32,
    delay: u64,
) -> Arc<GovernanceProfile> {
    Arc::new(
        GovernanceProfile::new(
            Arc::new(InstalledBudget::install(store, limits, "host-1", attempts).unwrap()),
            BudgetLimits::default(),
            ModelRetryPolicy {
                max_attempts: attempts,
                base_delay_ms: delay,
                max_delay_ms: delay,
            },
        )
        .unwrap(),
    )
}
fn scope(profile: &GovernanceProfile) -> BudgetScope {
    BudgetScope {
        root_run_id: "run".into(),
        identity: profile.identity().into(),
    }
}
fn context() -> RunContext {
    RunContext::new("thread", "run")
}

#[tokio::test]
async fn budget_stop_evidence_distinguishes_agent_steps_from_ledger_denial() {
    for local in [true, false] {
        let ledger = Arc::new(InMemoryBudgetStore::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let effects = Arc::new(AtomicUsize::new(0));
        let p = profile(
            ledger.clone(),
            BudgetLimits {
                max_model_calls: Some(if local { 4 } else { 1 }),
                ..Default::default()
            },
            1,
            0,
        );
        let agent = build_with_settings(
            script(calls.clone(), Some("effect")),
            vec![ToolEntry::typed(Effect(effects.clone()))],
            Settings {
                max_steps: Some(if local { 1 } else { 4 }),
                ..Default::default()
            },
        )
        .with_governance(p.clone());
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let result = agent
            .stream(RunInput::new("go"), context(), tx)
            .await
            .unwrap();
        assert!(matches!(result, RunOutcome::BudgetExceeded { .. }));
        let mut terminations = vec![];
        while let Some(event) = rx.recv().await {
            if let events::RunEvent::Terminated {
                status: events::RunStatus::BudgetExceeded,
                reason: Some(reason),
            } = event
            {
                terminations.push(
                    serde_json::from_value::<BudgetStopReason>(reason["budget_stop"].clone())
                        .unwrap(),
                );
            }
        }
        let expected = if local {
            BudgetStopReason::AgentStepLimit {
                steps: 1,
                max_steps: 1,
            }
        } else {
            BudgetStopReason::LedgerDenied {
                phase: BudgetDenialPhase::Reserve,
                scope_digest: nofy_agent_runtime::system::content_digest(&scope(&p)).unwrap(),
                dimension: "model_calls".into(),
                denial: "limit_exceeded".into(),
            }
        };
        assert_eq!(terminations, vec![expected]);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(effects.load(Ordering::SeqCst), 1);
        let summary = ledger.inspect(&scope(&p)).await.unwrap().unwrap();
        assert_eq!(summary.used.model_calls, 1);
        assert!(summary.blocked.is_none());
    }
}

struct WaitingBound {
    entered: Arc<Notify>,
    release: Arc<Notify>,
    active: Arc<AtomicUsize>,
    calls: Arc<AtomicUsize>,
}
struct BoundGuard(Arc<AtomicUsize>);
impl Drop for BoundGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
#[async_trait::async_trait]
impl Model for WaitingBound {
    async fn request_bound(
        &self,
        _: &ModelRequest,
        _: &RunContext,
    ) -> Result<model::ModelRequestBound, Error> {
        self.active.fetch_add(1, Ordering::SeqCst);
        let _guard = BoundGuard(self.active.clone());
        self.entered.notify_one();
        self.release.notified().await;
        Ok(model::ModelRequestBound {
            max_calls: 1,
            max_input_tokens: Some(10),
            max_output_tokens: Some(10),
        })
    }
    async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ModelResponse {
            output: "admitted".into(),
            input_tokens: 3,
            output_tokens: 2,
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn async_bound_wait_precedes_reservation_and_obeys_cancel_and_total_deadline() {
    for mode in ["complete", "cancel", "deadline"] {
        let ledger = Arc::new(InMemoryBudgetStore::default());
        let p = profile(
            ledger.clone(),
            BudgetLimits {
                max_model_calls: Some(1),
                max_duration_ms: (mode == "deadline").then_some(100),
                ..Default::default()
            },
            1,
            0,
        );
        let model = Arc::new(WaitingBound {
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
            active: Arc::new(AtomicUsize::new(0)),
            calls: Arc::new(AtomicUsize::new(0)),
        });
        let agent = build(model.clone(), vec![]).with_governance(p.clone());
        let ctx = context();
        let cancel = ctx.cancel.clone();
        let running = tokio::spawn(async move { agent.invoke(RunInput::new("query"), ctx).await });
        tokio::time::timeout(std::time::Duration::from_secs(2), model.entered.notified())
            .await
            .unwrap();
        let before = ledger.inspect(&scope(&p)).await.unwrap().unwrap();
        assert_eq!(before.used, BudgetCost::default());
        assert_eq!(before.reserved, BudgetCost::default());
        assert_eq!(before.active_operations, 0);
        assert_eq!(before.operation_count, 0);
        assert_eq!(model.calls.load(Ordering::SeqCst), 0);
        if mode == "cancel" {
            cancel.cancel();
        } else if mode == "complete" {
            model.release.notify_one();
        }
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), running)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(match mode {
            "complete" => matches!(outcome, RunOutcome::Completed { .. }),
            "cancel" => matches!(outcome, RunOutcome::Cancelled { .. }),
            "deadline" => matches!(outcome, RunOutcome::BudgetExceeded { .. }),
            _ => unreachable!(),
        });
        assert_eq!(model.active.load(Ordering::SeqCst), 0);
        assert_eq!(
            model.calls.load(Ordering::SeqCst),
            usize::from(mode == "complete")
        );
        assert_eq!(
            ledger
                .inspect(&scope(&p))
                .await
                .unwrap()
                .unwrap()
                .used
                .model_calls,
            u64::from(mode == "complete")
        );
    }
}

#[tokio::test]
async fn model_and_tool_limits_stop_real_dispatch_and_preserve_usage() {
    for (model_limit, tool_limit, expected_effects) in [(1, 1, 1), (2, 0, 0)] {
        let ledger = Arc::new(InMemoryBudgetStore::default());
        let profile = profile(
            ledger.clone(),
            BudgetLimits {
                max_model_calls: Some(model_limit),
                max_tool_calls: Some(tool_limit),
                ..Default::default()
            },
            1,
            0,
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let effects = Arc::new(AtomicUsize::new(0));
        let agent = build(
            script(calls.clone(), Some("effect")),
            vec![ToolEntry::typed(Effect(effects.clone()))],
        )
        .with_governance(profile.clone());
        assert!(matches!(
            agent
                .invoke(RunInput::new("query"), context())
                .await
                .unwrap(),
            RunOutcome::BudgetExceeded { .. }
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(effects.load(Ordering::SeqCst), expected_effects);
        let summary = ledger.inspect(&scope(&profile)).await.unwrap().unwrap();
        assert_eq!(summary.used.model_calls, 1);
        assert_eq!(summary.used.input_tokens, 3);
        assert_eq!(summary.used.tool_calls, expected_effects as u64);
    }
}
#[tokio::test]
async fn child_inherits_total_model_budget_and_depth_before_invocation() {
    for limits in [
        BudgetLimits {
            max_model_calls: Some(1),
            ..Default::default()
        },
        BudgetLimits {
            max_depth: Some(0),
            ..Default::default()
        },
    ] {
        let ledger = Arc::new(InMemoryBudgetStore::default());
        let profile = profile(ledger.clone(), limits, 1, 0);
        let parent_calls = Arc::new(AtomicUsize::new(0));
        let child_calls = Arc::new(AtomicUsize::new(0));
        let child = build(script(child_calls.clone(), None), vec![]);
        let agent = build(
            script(parent_calls.clone(), Some("child")),
            vec![child.as_tool("child", "child")],
        )
        .with_governance(profile.clone());
        assert!(matches!(
            agent
                .invoke(RunInput::new("query"), context())
                .await
                .unwrap(),
            RunOutcome::BudgetExceeded { .. }
        ));
        assert_eq!(parent_calls.load(Ordering::SeqCst), 1);
        assert_eq!(child_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            ledger
                .inspect(&scope(&profile))
                .await
                .unwrap()
                .unwrap()
                .used
                .model_calls,
            1
        );
    }
}
#[tokio::test]
async fn unsupported_token_bounds_fail_before_call_and_overrun_blocks_tools() {
    let calls = Arc::new(AtomicUsize::new(0));
    let p = profile(
        Arc::new(InMemoryBudgetStore::default()),
        BudgetLimits {
            max_total_tokens: Some(100),
            ..Default::default()
        },
        1,
        0,
    );
    assert!(matches!(
        build(script(calls.clone(), None), vec![])
            .with_governance(p)
            .invoke(RunInput::new("query"), context())
            .await,
        Err(Error::Composition(_))
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let ledger = Arc::new(InMemoryBudgetStore::default());
    let p = profile(
        ledger.clone(),
        BudgetLimits {
            max_total_tokens: Some(100),
            ..Default::default()
        },
        1,
        0,
    );
    let effects = Arc::new(AtomicUsize::new(0));
    let model = Arc::new(Script {
        calls: calls.clone(),
        tool: Some("effect"),
        retry_once: false,
        bound: true,
        overrun: true,
    });
    let agent =
        build(model, vec![ToolEntry::typed(Effect(effects.clone()))]).with_governance(p.clone());
    assert!(matches!(
        agent
            .invoke(RunInput::new("query"), context())
            .await
            .unwrap(),
        RunOutcome::BudgetExceeded { .. }
    ));
    assert_eq!(effects.load(Ordering::SeqCst), 0);
    let summary = ledger.inspect(&scope(&p)).await.unwrap().unwrap();
    assert_eq!(summary.used.input_tokens, 11);
    assert!(summary.blocked.is_some());
}
#[tokio::test]
async fn retries_charge_every_attempt_and_cancel_during_backoff_is_bounded() {
    for cancel in [false, true] {
        let ledger = Arc::new(InMemoryBudgetStore::default());
        let p = profile(
            ledger.clone(),
            BudgetLimits {
                max_model_calls: Some(2),
                ..Default::default()
            },
            2,
            if cancel { 1000 } else { 0 },
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let model = Arc::new(Script {
            calls: calls.clone(),
            tool: None,
            retry_once: true,
            bound: false,
            overrun: false,
        });
        let agent = build(model, vec![]).with_governance(p.clone());
        let ctx = context();
        let cancellation = ctx.cancel.clone();
        let running = tokio::spawn(async move { agent.invoke(RunInput::new("query"), ctx).await });
        if cancel {
            while calls.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
            cancellation.cancel();
        }
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(1), running)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(if cancel {
            matches!(outcome, RunOutcome::Cancelled { .. })
        } else {
            matches!(outcome, RunOutcome::Completed { .. })
        });
        let expected = if cancel { 1 } else { 2 };
        assert_eq!(calls.load(Ordering::SeqCst), expected);
        assert_eq!(
            ledger
                .inspect(&scope(&p))
                .await
                .unwrap()
                .unwrap()
                .used
                .model_calls,
            expected as u64
        );
    }
}
struct WaitingSource;
#[async_trait::async_trait]
impl memory::ContextSource for WaitingSource {
    async fn contribute(&self, _: &RunState, _: &RunContext) -> Result<Vec<Message>, Error> {
        std::future::pending().await
    }
}
#[tokio::test]
async fn deadline_includes_waiting_for_context_resources() {
    // Use the public builder to install a source; no private timer access.
    let mut components = Components::default();
    components
        .models
        .insert("m".into(), script(Arc::new(AtomicUsize::new(0)), None));
    components
        .prompts
        .insert("p".into(), Arc::new(StaticPrompt("test".into())));
    components
        .context_sources
        .insert("wait".into(), Arc::new(WaitingSource));
    let p = profile(
        Arc::new(InMemoryBudgetStore::default()),
        BudgetLimits {
            max_duration_ms: Some(30),
            ..Default::default()
        },
        1,
        0,
    );
    let agent = AgentBuilder::new("waiting")
        .model("m")
        .prompt("p")
        .context_source("wait")
        .compile(&components)
        .unwrap()
        .with_governance(p);
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        agent.invoke(RunInput::new("query"), context()),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(outcome, RunOutcome::BudgetExceeded {state} if state.messages.len()==2));
}

#[path = "governance_runtime/recovery.rs"]
mod recovery;

struct StreamingTransportModel {
    calls: Arc<AtomicUsize>,
    fail_attempts: usize,
    retryable: bool,
    retry_after_ms: Option<u64>,
    tool: Option<&'static str>,
}
#[async_trait::async_trait]
impl Model for StreamingTransportModel {
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities {
            streaming: true,
            ..Default::default()
        }
    }
    async fn request_bound(
        &self,
        _: &ModelRequest,
        _: &RunContext,
    ) -> Result<model::ModelRequestBound, Error> {
        Ok(model::ModelRequestBound {
            max_calls: 1,
            max_input_tokens: None,
            max_output_tokens: None,
        })
    }
    async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
        unreachable!("streaming transport model must use stream")
    }
    async fn stream(&self, request: ModelRequest, _: &RunContext) -> Result<ModelStream, Error> {
        let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
        if attempt < self.fail_attempts {
            let failure = model::ModelFailure {
                category: "transport".into(),
                message: "model transport failed: response_transport".into(),
                status: None,
                retryable: self.retryable,
                retry_after_ms: self.retry_after_ms,
                code: Some("response_transport".into()),
                details: Value::Null,
            };
            return Ok(Box::pin(futures::stream::iter([
                Ok(ModelChunk::Delta(ModelDelta::Text {
                    text: format!("partial-{attempt}"),
                })),
                Err(Error::ModelFailure(failure)),
            ])));
        }
        let has_tool_result = request
            .messages
            .iter()
            .any(|message| matches!(message, Message::Tool { .. }));
        let tool_calls = if has_tool_result {
            vec![]
        } else {
            self.tool
                .map(|name| ToolCall {
                    id: "call-after-retry".into(),
                    name: name.into(),
                    arguments: json!({}),
                })
                .into_iter()
                .collect()
        };
        let output = if has_tool_result {
            "final"
        } else {
            "recovered"
        };
        Ok(Box::pin(futures::stream::iter([
            Ok(ModelChunk::Delta(ModelDelta::Text {
                text: output.into(),
            })),
            Ok(ModelChunk::Completed(ModelResponse {
                output: output.into(),
                tool_calls,
                input_tokens: 4,
                output_tokens: 3,
                ..Default::default()
            })),
        ])))
    }
}

#[tokio::test]
async fn response_transport_retries_with_declarative_backoff_respects_budget_and_no_double_charge()
{
    use governance::declarative::{BudgetResourceFactory, ConnectedBudgetFactory};
    use registry::*;
    use std::collections::BTreeMap;

    let ledger = Arc::new(InMemoryBudgetStore::default());
    let mut reg = ModuleRegistry::default();
    reg.register_factory(Arc::new(
        BudgetResourceFactory::new(ledger.clone(), "retry-host", BudgetLimits::default(), 5)
            .unwrap(),
    ))
    .unwrap();
    reg.register_factory(Arc::new(ConnectedBudgetFactory))
        .unwrap();
    reg.define(ModuleDefinition {
        reference: ModuleRef::new("ledger", "1"),
        factory: "resource.budget".into(),
        config: json!({}),
        dependencies: BTreeMap::new(),
    })
    .unwrap();
    reg.define(ModuleDefinition {
        reference: ModuleRef::new("quota", "1"),
        factory: "governance.budget".into(),
        config: json!({
            "limits": { "max_model_calls": 6, "max_tool_calls": 2 },
            "retry": { "max_attempts": 3, "base_delay_ms": 15, "max_delay_ms": 60 }
        }),
        dependencies: BTreeMap::from([("budget".into(), ModuleRef::new("ledger", "1"))]),
    })
    .unwrap();
    let resolved = reg.resolve(&[ModuleRef::new("quota", "1")]).unwrap();
    let ModuleInstance::Governance(gov_profile) =
        &resolved.instances[&ModuleRef::new("quota", "1")]
    else {
        panic!("expected governance profile");
    };

    let calls = Arc::new(AtomicUsize::new(0));
    let effects = Arc::new(AtomicUsize::new(0));
    let model = Arc::new(StreamingTransportModel {
        calls: calls.clone(),
        fail_attempts: 2,
        retryable: true,
        retry_after_ms: None,
        tool: Some("effect"),
    });
    let agent = build(model, vec![ToolEntry::typed(Effect(effects.clone()))])
        .with_governance(gov_profile.clone());
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let started = std::time::Instant::now();
    let task = tokio::spawn(async move { agent.stream(RunInput::new("go"), context(), tx).await });
    let mut retry_statuses = Vec::new();
    while let Some(event) = rx.recv().await {
        if let events::RunEvent::ModelDelta {
            delta: ModelDelta::Status { name, data },
        } = event
            && name == "governance_retry"
        {
            retry_statuses.push(data);
        }
    }
    let outcome = task.await.unwrap().unwrap();
    let elapsed = started.elapsed();
    let RunOutcome::Completed { output, state } = outcome else {
        panic!("expected completed outcome, got {outcome:?}");
    };
    assert_eq!(output, "final");
    // Step 1 took 3 model attempts (2 response_transport failures + 1 success); step 2 took 1.
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(retry_statuses.len(), 2);
    assert_eq!(retry_statuses[0]["attempt"], 2);
    assert_eq!(retry_statuses[0]["maximum"], 3);
    assert!(
        retry_statuses[0]["delay_ms"].as_u64().unwrap() <= 15,
        "base_delay_ms=15 must not be silently clamped up to 100: {:?}",
        retry_statuses[0]
    );
    assert_eq!(retry_statuses[1]["attempt"], 3);
    assert_eq!(retry_statuses[1]["maximum"], 3);
    assert!(
        retry_statuses[1]["delay_ms"].as_u64().unwrap() <= 30,
        "attempt 2 exponential backoff must be <= 30ms: {:?}",
        retry_statuses[1]
    );
    assert!(
        elapsed < std::time::Duration::from_millis(250),
        "exponential backoff 15ms+30ms should finish quickly, elapsed={elapsed:?}"
    );
    assert_eq!(state.steps, 2);

    let summary = ledger.inspect(&scope(gov_profile)).await.unwrap().unwrap();
    // Retries share a single logical step (never double-charge steps) while charging each call.
    assert_eq!(summary.used.steps, 2);
    assert_eq!(summary.used.model_calls, 4);
    assert_eq!(summary.used.tool_calls, 1);
    assert_eq!(summary.used.input_tokens, 8);
    assert_eq!(summary.used.output_tokens, 6);
    assert_eq!(summary.reserved, BudgetCost::default());
    assert_eq!(summary.active_operations, 0);
}

#[tokio::test]
async fn response_transport_retry_respects_budget_cap_non_retryable_and_high_max_delay() {
    // 1. Hard max_model_calls ceiling stops retries with BudgetExceeded.
    let ledger = Arc::new(InMemoryBudgetStore::default());
    let p = profile(
        ledger.clone(),
        BudgetLimits {
            max_model_calls: Some(1),
            ..Default::default()
        },
        3,
        0,
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let model = Arc::new(StreamingTransportModel {
        calls: calls.clone(),
        fail_attempts: 2,
        retryable: true,
        retry_after_ms: None,
        tool: None,
    });
    let outcome = build(model, vec![])
        .with_governance(p.clone())
        .invoke(RunInput::new("go"), context())
        .await
        .unwrap();
    assert!(matches!(outcome, RunOutcome::BudgetExceeded { .. }));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let summary = ledger.inspect(&scope(&p)).await.unwrap().unwrap();
    assert_eq!(summary.used.model_calls, 1);
    assert_eq!(summary.used.steps, 1);
    assert_eq!(summary.reserved, BudgetCost::default());

    // 2. Non-retryable failure stops immediately even when max_attempts = 3.
    let ledger = Arc::new(InMemoryBudgetStore::default());
    let p = profile(
        ledger.clone(),
        BudgetLimits {
            max_model_calls: Some(5),
            ..Default::default()
        },
        3,
        0,
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let model = Arc::new(StreamingTransportModel {
        calls: calls.clone(),
        fail_attempts: 3,
        retryable: false,
        retry_after_ms: None,
        tool: None,
    });
    let err = build(model, vec![])
        .with_governance(p.clone())
        .invoke(RunInput::new("go"), context())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::ModelFailure(ref f) if !f.retryable));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        ledger
            .inspect(&scope(&p))
            .await
            .unwrap()
            .unwrap()
            .used
            .model_calls,
        1
    );

    // 3. Configured max_delay_ms > 30_000 (up to 60_000) is honored without silent clamping,
    //    and cancellation during backoff stops cleanly without issuing another attempt.
    let ledger = Arc::new(InMemoryBudgetStore::default());
    let high_delay_profile = Arc::new(
        GovernanceProfile::new(
            Arc::new(
                InstalledBudget::install(ledger.clone(), BudgetLimits::default(), "host-delay", 3)
                    .unwrap(),
            ),
            BudgetLimits {
                max_model_calls: Some(5),
                ..Default::default()
            },
            ModelRetryPolicy {
                max_attempts: 3,
                base_delay_ms: 10,
                max_delay_ms: 45_000,
            },
        )
        .unwrap(),
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let model = Arc::new(StreamingTransportModel {
        calls: calls.clone(),
        fail_attempts: 1,
        retryable: true,
        retry_after_ms: Some(35_000),
        tool: None,
    });
    let agent = build(model, vec![]).with_governance(high_delay_profile.clone());
    let ctx = context();
    let cancel = ctx.cancel.clone();
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let task = tokio::spawn(async move { agent.stream(RunInput::new("go"), ctx, tx).await });
    let mut observed_delay = None;
    while let Some(event) = rx.recv().await {
        if let events::RunEvent::ModelDelta {
            delta: ModelDelta::Status { name, data },
        } = event
            && name == "governance_retry"
        {
            observed_delay = data["delay_ms"].as_u64();
            cancel.cancel();
            break;
        }
    }
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(outcome, RunOutcome::Cancelled { .. }));
    let delay_ms = observed_delay.expect("expected governance_retry status delta");
    assert!(
        delay_ms > 30_000 && delay_ms <= 35_000,
        "max_delay_ms=45000 must allow retry_after_ms=35000 without clamping to 30000, got {delay_ms}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let summary = ledger
        .inspect(&scope(&high_delay_profile))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(summary.used.model_calls, 1);
    assert_eq!(summary.reserved, BudgetCost::default());
    assert_eq!(summary.active_operations, 0);
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn response_transport_retry_replay_after_reopen_does_not_redispatch_or_double_charge() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("retry_replay.sqlite");
    let store = Arc::new(durable::SqliteStore::open(&path).unwrap());
    let make_profile = |ledger: Arc<durable::SqliteStore>| {
        Arc::new(
            GovernanceProfile::new(
                Arc::new(
                    InstalledBudget::install(ledger, BudgetLimits::default(), "retry-replay", 3)
                        .unwrap(),
                ),
                BudgetLimits {
                    max_model_calls: Some(5),
                    ..Default::default()
                },
                ModelRetryPolicy {
                    max_attempts: 3,
                    base_delay_ms: 5,
                    max_delay_ms: 20,
                },
            )
            .unwrap(),
        )
    };

    // Wrap checkpoint store to drop the post-model checkpoint save once, forcing durable replay.
    struct FailOnceAfterModel {
        inner: Arc<dyn Checkpointer>,
        failed: std::sync::atomic::AtomicBool,
    }
    #[async_trait::async_trait]
    impl Checkpointer for FailOnceAfterModel {
        fn is_durable(&self) -> bool {
            self.inner.is_durable()
        }
        async fn load(&self, key: &str) -> Result<Option<Checkpoint>, Error> {
            self.inner.load(key).await
        }
        async fn save(
            &self,
            key: &str,
            expected: Option<u64>,
            row: Checkpoint,
        ) -> Result<(), Error> {
            if let Some(old) = self.inner.load(key).await?
                && old.state.pending_model.is_some()
                && row.state.pending_model.is_none()
                && !self.failed.swap(true, Ordering::SeqCst)
            {
                return Err(Error::Checkpoint(
                    "simulated crash after retry completion".into(),
                ));
            }
            self.inner.save(key, expected, row).await
        }
    }

    let p1 = make_profile(store.clone());
    let calls = Arc::new(AtomicUsize::new(0));
    let model = Arc::new(StreamingTransportModel {
        calls: calls.clone(),
        fail_attempts: 2,
        retryable: true,
        retry_after_ms: None,
        tool: None,
    });
    let bare = build(model, vec![]);
    let first = bare
        .clone()
        .with_checkpointer(Arc::new(FailOnceAfterModel {
            inner: store.clone(),
            failed: std::sync::atomic::AtomicBool::new(false),
        }))
        .with_governance(p1.clone());
    assert!(matches!(
        first.invoke(RunInput::new("query"), context()).await,
        Err(Error::Checkpoint(_))
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    drop(first);
    drop(p1);
    drop(store);

    let reopened = Arc::new(durable::SqliteStore::open(&path).unwrap());
    let p2 = make_profile(reopened.clone());
    let resumed = bare
        .with_checkpointer(reopened.clone())
        .with_governance(p2.clone());
    let outcome = resumed.invoke(RunInput::resume(), context()).await.unwrap();
    assert!(matches!(outcome, RunOutcome::Completed { output, .. } if output == "recovered"));
    // Zero extra model calls and zero double-charging after durable replay.
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    let summary = reopened.inspect(&scope(&p2)).await.unwrap().unwrap();
    assert_eq!(summary.used.steps, 1);
    assert_eq!(summary.used.model_calls, 3);
    assert_eq!(summary.used.input_tokens, 4);
    assert_eq!(summary.used.output_tokens, 3);
    assert_eq!(summary.reserved, BudgetCost::default());
    assert_eq!(summary.active_operations, 0);
}

// A productive tool loop must cross the old default boundary; an explicitly
// selected local limit still has exactly the previous stopping semantics.
struct ProductiveLoop(Arc<AtomicUsize>);
#[async_trait::async_trait]
impl Model for ProductiveLoop {
    async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
        let n = self.0.fetch_add(1, Ordering::SeqCst);
        Ok(if n < 40 {
            ModelResponse {
                tool_calls: vec![ToolCall {
                    id: format!("productive-{n}"),
                    name: "effect".into(),
                    arguments: json!({}),
                }],
                input_tokens: 3,
                output_tokens: 2,
                ..Default::default()
            }
        } else {
            ModelResponse {
                output: "finished".into(),
                ..Default::default()
            }
        })
    }
}

#[tokio::test]
async fn productive_default_loop_has_no_fixed_step_limit_but_explicit_limit_still_applies() {
    for max_steps in [None, Some(32)] {
        let calls = Arc::new(AtomicUsize::new(0));
        let effects = Arc::new(AtomicUsize::new(0));
        let agent = build_with_settings(
            Arc::new(ProductiveLoop(calls.clone())),
            vec![ToolEntry::typed(Effect(effects.clone()))],
            Settings {
                max_steps,
                ..Default::default()
            },
        );
        let result = agent
            .invoke(RunInput::new("complete 40 operations"), context())
            .await
            .unwrap();
        match max_steps {
            None => {
                assert!(
                    matches!(result, RunOutcome::Completed { output, .. } if output == "finished")
                );
                assert_eq!(calls.load(Ordering::SeqCst), 41);
                assert_eq!(effects.load(Ordering::SeqCst), 40);
            }
            Some(_) => {
                assert!(matches!(result, RunOutcome::BudgetExceeded { .. }));
                assert_eq!(calls.load(Ordering::SeqCst), 32);
                assert_eq!(effects.load(Ordering::SeqCst), 32);
            }
        }
    }
}
