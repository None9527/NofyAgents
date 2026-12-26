use nofy_agent_runtime::events::RunEvent;
use nofy_agent_runtime::*;
use nofy_tool::{
    protocol::ToolId,
    runtime::dispatch::{ApprovalEffect, DirectResultContract},
    runtime::{ToolCallContext, ToolDispatch, ToolStream, TypedToolOutput},
    types::ToolDefinition,
};
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

struct FinalTool {
    calls: Arc<AtomicUsize>,
    verified: bool,
    value: Value,
    fail: bool,
}
#[async_trait::async_trait]
impl ToolDispatch for FinalTool {
    fn approval_effect(&self) -> ApprovalEffect {
        ApprovalEffect::ReadOnly
    }
    fn recovery_identity(&self) -> Option<String> {
        self.verified.then(|| "verified-final-v1".into())
    }
    fn direct_result_contract(&self) -> Option<DirectResultContract> {
        self.verified.then(||DirectResultContract{identity:"verified-final-v1".into(),output_schema:json!({"type":"object","required":["answer"],"properties":{"answer":{"type":"integer"}},"additionalProperties":false})})
    }
    fn deterministic_input_failure(&self, error: &nofy_tool::runtime::ToolError) -> bool {
        self.verified
            && error
                .details
                .as_ref()
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str)
                == Some("verification_failed")
    }
    async fn call(
        &self,
        id: ToolId,
        args: Value,
        ctx: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        nofy_tool::runtime::terminal_only(if self.fail {
            Err(nofy_tool::runtime::ToolError::custom(
                "verification_failed",
                "invalid result",
            ))
        } else {
            let mut output = TypedToolOutput::from_value(id, self.value.clone());
            if self.verified && ctx.call_id.as_str() != "missing-proof" {
                let op = ctx.get::<nofy_tool::runtime::ToolOperation>().unwrap();
                output = output.with_verified_direct_result("verified-final-v1", &op, &args);
            }
            Ok(output)
        })
    }
}
struct Script {
    responses: Mutex<Vec<ModelResponse>>,
    calls: Arc<AtomicUsize>,
}
#[async_trait::async_trait]
impl Model for Script {
    async fn complete(
        &self,
        request: ModelRequest,
        _: &RunContext,
    ) -> Result<ModelResponse, Error> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(request.tools[0].function.name, "calculate");
        let mut rs = self.responses.lock().unwrap();
        assert!(!rs.is_empty(), "unexpected extra model round");
        Ok(rs.remove(0))
    }
}
fn call(id: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: "calculate".into(),
        arguments: json!({"x":7}),
    }
}
fn selected(calls: Vec<ToolCall>) -> ModelResponse {
    ModelResponse {
        tool_calls: calls,
        input_tokens: 4,
        output_tokens: 3,
        ..Default::default()
    }
}
fn normal() -> ModelResponse {
    ModelResponse {
        output: "ordinary answer".into(),
        input_tokens: 4,
        output_tokens: 3,
        ..Default::default()
    }
}
fn build(
    model_calls: Arc<AtomicUsize>,
    tool_calls: Arc<AtomicUsize>,
    responses: Vec<ModelResponse>,
    verified: bool,
    value: Value,
    fail: bool,
) -> Agent {
    let mut c = Components::default();
    c.models.insert(
        "model".into(),
        Arc::new(Script {
            responses: Mutex::new(responses),
            calls: model_calls,
        }),
    );
    c.prompts
        .insert("prompt".into(), Arc::new(StaticPrompt("act".into())));
    let mut catalog = ToolCatalog::new();
    catalog
        .insert(ToolEntry {
            definition: ToolDefinition::function(
                "calculate",
                Some("compute"),
                json!({"type":"object"}),
            ),
            dispatch: Arc::new(FinalTool {
                calls: tool_calls,
                verified,
                value,
                fail,
            }),
        })
        .unwrap();
    c.tool_packs.insert("tools".into(), catalog);
    AgentBuilder::new("direct")
        .model("model")
        .prompt("prompt")
        .tools("tools")
        .compile(&c)
        .unwrap()
}
#[tokio::test]
async fn selected_verified_result_finishes_without_second_model_or_fake_usage() {
    let m = Arc::new(AtomicUsize::new(0));
    let t = Arc::new(AtomicUsize::new(0));
    let agent = build(
        m.clone(),
        t.clone(),
        vec![selected(vec![call("one")]), normal()],
        true,
        json!({"answer":14}),
        false,
    )
    .with_checkpointer(Arc::new(InMemoryCheckpointer::default()));
    let (tx, mut rx) = tokio::sync::mpsc::channel(128);
    let out = agent
        .stream(
            RunInput::new("calculate"),
            RunContext::new("thread", "first"),
            tx,
        )
        .await
        .unwrap();
    let RunOutcome::Completed { output, state } = out else {
        panic!("expected completion")
    };
    assert_eq!(output, "{\"answer\":14}");
    assert_eq!(
        state.completion_info.structured_output,
        Some(json!({"answer":14}))
    );
    assert_eq!(
        state.completion_info.stop_reason.as_deref(),
        Some("direct_tool_result")
    );
    let proof = state.direct_result.unwrap();
    assert_eq!(proof.call_id, "one");
    assert_eq!(proof.contract_identity, "verified-final-v1");
    assert!(state.direct_result_intent.is_none());
    assert_eq!(state.input_tokens, 4);
    assert_eq!(state.output_tokens, 3);
    assert_eq!(m.load(Ordering::SeqCst), 1);
    assert_eq!(t.load(Ordering::SeqCst), 1);
    let mut events = vec![];
    while let Some(e) = rx.recv().await {
        events.push(e)
    }
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, RunEvent::ModelStarted { .. }))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, RunEvent::ModelCompleted { .. }))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(
                e,
                RunEvent::ToolCompleted {
                    is_error: false,
                    ..
                }
            ))
            .count(),
        1
    );
    assert!(events.iter().any(|e|matches!(e,RunEvent::Terminated{reason:Some(r),..} if r["direct_result"]["call_id"]=="one")));
    let RunOutcome::Completed { output, state } = agent
        .invoke(
            RunInput::new("next task"),
            RunContext::new("thread", "next"),
        )
        .await
        .unwrap()
    else {
        panic!("next")
    };
    assert_eq!(output, "ordinary answer");
    assert!(state.direct_result.is_none());
    assert_eq!(m.load(Ordering::SeqCst), 2);
    assert_eq!(t.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn normal_tools_parallel_batches_bad_schema_and_failed_verifier_keep_model_loop() {
    for (verified, value, fail, calls) in [
        (
            false,
            json!({"answer":14,"final":true}),
            false,
            vec![call("one")],
        ),
        (
            true,
            json!({"answer":14}),
            false,
            vec![call("one"), call("two")],
        ),
        (
            true,
            json!({"answer":"not integer"}),
            false,
            vec![call("one")],
        ),
        (true, json!({"answer":14}), true, vec![call("one")]),
    ] {
        let m = Arc::new(AtomicUsize::new(0));
        let t = Arc::new(AtomicUsize::new(0));
        let n = calls.len();
        let a = build(
            m.clone(),
            t.clone(),
            vec![selected(calls), normal()],
            verified,
            value,
            fail,
        );
        let RunOutcome::Completed { output, state } = a
            .invoke(RunInput::new("test"), RunContext::new("thread", "run"))
            .await
            .unwrap()
        else {
            panic!("not completed")
        };
        assert_eq!(output, "ordinary answer");
        assert_eq!(m.load(Ordering::SeqCst), 2);
        assert_eq!(t.load(Ordering::SeqCst), n);
        assert!(state.direct_result.is_none());
        assert!(state.direct_result_intent.is_none());
    }
}
struct LostAck {
    inner: InMemoryCheckpointer,
    lost: AtomicBool,
}
#[async_trait::async_trait]
impl Checkpointer for LostAck {
    async fn load(&self, key: &str) -> Result<Option<Checkpoint>, Error> {
        self.inner.load(key).await
    }
    async fn save(
        &self,
        key: &str,
        expected: Option<u64>,
        checkpoint: Checkpoint,
    ) -> Result<(), Error> {
        let lose =
            checkpoint.state.direct_result.is_some() && !self.lost.swap(true, Ordering::SeqCst);
        self.inner.save(key, expected, checkpoint).await?;
        if lose {
            Err(Error::Checkpoint(
                "committed result acknowledgement lost".into(),
            ))
        } else {
            Ok(())
        }
    }
}
#[tokio::test]
async fn committed_final_result_recovers_after_lost_ack_without_repeating_tool_or_model() {
    let m = Arc::new(AtomicUsize::new(0));
    let t = Arc::new(AtomicUsize::new(0));
    let a = build(
        m.clone(),
        t.clone(),
        vec![selected(vec![call("one")])],
        true,
        json!({"answer":14}),
        false,
    )
    .with_checkpointer(Arc::new(LostAck {
        inner: Default::default(),
        lost: AtomicBool::new(false),
    }));
    assert!(matches!(
        a.invoke(RunInput::new("test"), RunContext::new("thread", "run"))
            .await,
        Err(Error::Checkpoint(_))
    ));
    let RunOutcome::Completed { output, state } = a
        .invoke(RunInput::resume(), RunContext::new("thread", "run"))
        .await
        .unwrap()
    else {
        panic!("not recovered")
    };
    assert_eq!(output, "{\"answer\":14}");
    assert!(state.direct_result.is_some());
    assert_eq!(m.load(Ordering::SeqCst), 1);
    assert_eq!(t.load(Ordering::SeqCst), 1);
}

struct LoseBeforeCommit {
    inner: InMemoryCheckpointer,
    lost: AtomicBool,
}
#[async_trait::async_trait]
impl Checkpointer for LoseBeforeCommit {
    async fn load(&self, key: &str) -> Result<Option<Checkpoint>, Error> {
        self.inner.load(key).await
    }
    async fn save(
        &self,
        key: &str,
        expected: Option<u64>,
        checkpoint: Checkpoint,
    ) -> Result<(), Error> {
        if checkpoint.state.direct_result.is_some() && !self.lost.swap(true, Ordering::SeqCst) {
            return Err(Error::Checkpoint(
                "tool returned but result not committed".into(),
            ));
        }
        self.inner.save(key, expected, checkpoint).await
    }
}
#[tokio::test]
async fn unproven_result_after_checkpoint_loss_stays_uncertain_without_repeating() {
    let m = Arc::new(AtomicUsize::new(0));
    let t = Arc::new(AtomicUsize::new(0));
    let a = build(
        m.clone(),
        t.clone(),
        vec![selected(vec![call("one")])],
        true,
        json!({"answer":14}),
        false,
    )
    .with_checkpointer(Arc::new(LoseBeforeCommit {
        inner: Default::default(),
        lost: AtomicBool::new(false),
    }));
    assert!(matches!(
        a.invoke(RunInput::new("test"), RunContext::new("thread", "run"))
            .await,
        Err(Error::Checkpoint(_))
    ));
    let RunOutcome::Paused { reason, state } = a
        .invoke(RunInput::resume(), RunContext::new("thread", "run"))
        .await
        .unwrap()
    else {
        panic!("missing uncertain boundary")
    };
    assert_eq!(reason["kind"], "uncertain_tool");
    assert!(state.direct_result.is_none());
    assert!(state.in_flight.is_some());
    assert_eq!(m.load(Ordering::SeqCst), 1);
    assert_eq!(t.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn valid_looking_value_without_bound_verification_receipt_never_finishes_directly() {
    let m = Arc::new(AtomicUsize::new(0));
    let t = Arc::new(AtomicUsize::new(0));
    let a = build(
        m.clone(),
        t.clone(),
        vec![selected(vec![call("missing-proof")]), normal()],
        true,
        json!({"answer":14}),
        false,
    );
    let RunOutcome::Completed { output, state } = a
        .invoke(RunInput::new("test"), RunContext::new("thread", "run"))
        .await
        .unwrap()
    else {
        panic!("not completed")
    };
    assert_eq!(output, "ordinary answer");
    assert!(state.direct_result.is_none());
    assert_eq!(m.load(Ordering::SeqCst), 2);
    assert_eq!(t.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn operator_reconciliation_is_not_a_verifier_certificate() {
    let m = Arc::new(AtomicUsize::new(0));
    let t = Arc::new(AtomicUsize::new(0));
    let a = build(
        m.clone(),
        t.clone(),
        vec![selected(vec![call("one")]), normal()],
        true,
        json!({"answer":14}),
        false,
    )
    .with_checkpointer(Arc::new(LoseBeforeCommit {
        inner: Default::default(),
        lost: AtomicBool::new(false),
    }));
    assert!(matches!(
        a.invoke(RunInput::new("test"), RunContext::new("thread", "run"))
            .await,
        Err(Error::Checkpoint(_))
    ));
    let RunOutcome::Completed { output, state } = a
        .invoke(
            RunInput {
                resume: true,
                reconciled: Some(("one".into(), json!({"answer":14}), false)),
                ..Default::default()
            },
            RunContext::new("thread", "run"),
        )
        .await
        .unwrap()
    else {
        panic!("not completed")
    };
    assert_eq!(output, "ordinary answer");
    assert!(state.direct_result.is_none());
    assert_eq!(m.load(Ordering::SeqCst), 2);
    assert_eq!(t.load(Ordering::SeqCst), 1);
}

struct ChangingSource {
    revision: Arc<AtomicUsize>,
    catalog: ToolCatalog,
}
#[async_trait::async_trait]
impl ToolSource for ChangingSource {
    async fn snapshot(&self, _: &RunContext) -> Result<ToolSnapshot, Error> {
        Ok(ToolSnapshot {
            revision: format!("source-v{}", self.revision.load(Ordering::SeqCst)),
            catalog: self.catalog.clone(),
        })
    }
}
#[tokio::test]
async fn source_revision_change_after_selection_blocks_stale_resume() {
    let m = Arc::new(AtomicUsize::new(0));
    let t = Arc::new(AtomicUsize::new(0));
    let revision = Arc::new(AtomicUsize::new(1));
    let mut c = Components::default();
    c.models.insert(
        "model".into(),
        Arc::new(Script {
            responses: Mutex::new(vec![selected(vec![call("one")])]),
            calls: m.clone(),
        }),
    );
    c.prompts
        .insert("prompt".into(), Arc::new(StaticPrompt("act".into())));
    let mut catalog = ToolCatalog::new();
    catalog
        .insert(ToolEntry {
            definition: ToolDefinition::function(
                "calculate",
                Some("compute"),
                json!({"type":"object"}),
            ),
            dispatch: Arc::new(FinalTool {
                calls: t.clone(),
                verified: true,
                value: json!({"answer":14}),
                fail: false,
            }),
        })
        .unwrap();
    c.tool_sources.insert(
        "source".into(),
        Arc::new(ChangingSource {
            revision: revision.clone(),
            catalog,
        }),
    );
    let a = AgentBuilder::new("direct")
        .model("model")
        .prompt("prompt")
        .tool_source("source")
        .compile(&c)
        .unwrap()
        .with_checkpointer(Arc::new(LoseBeforeCommit {
            inner: Default::default(),
            lost: AtomicBool::new(false),
        }));
    assert!(matches!(
        a.invoke(RunInput::new("test"), RunContext::new("thread", "run"))
            .await,
        Err(Error::Checkpoint(_))
    ));
    revision.store(2, Ordering::SeqCst);
    let error = a
        .invoke(RunInput::resume(), RunContext::new("thread", "run"))
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("tool source revision changed"),
        "{error}"
    );
    assert_eq!(m.load(Ordering::SeqCst), 1);
    assert_eq!(t.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn repeated_pure_input_failure_avoids_reexecution_but_allows_new_input_and_turn() {
    let m = Arc::new(AtomicUsize::new(0));
    let t = Arc::new(AtomicUsize::new(0));
    let mut changed = call("changed");
    changed.arguments = json!({"x":8});
    let agent = build(
        m.clone(),
        t.clone(),
        vec![
            selected(vec![call("first")]),
            selected(vec![call("repeat")]),
            selected(vec![changed]),
            normal(),
            selected(vec![call("next-turn")]),
            normal(),
        ],
        true,
        json!({"answer":14}),
        true,
    )
    .with_checkpointer(Arc::new(InMemoryCheckpointer::default()));
    let (tx, mut rx) = tokio::sync::mpsc::channel(128);
    let outcome = agent
        .stream(
            RunInput::new("calculate"),
            RunContext::new("thread", "first"),
            tx,
        )
        .await
        .unwrap();
    let RunOutcome::Completed { output, state } = outcome else {
        panic!("expected fallback completion")
    };
    assert_eq!(output, "ordinary answer");
    assert_eq!(t.load(Ordering::SeqCst), 2);
    assert_eq!(m.load(Ordering::SeqCst), 4);
    assert_eq!(state.deterministic_tool_failures.len(), 2);
    let mut started = 0;
    let mut suppressed = 0;
    while let Some(event) = rx.recv().await {
        match event {
            RunEvent::ToolStarted { .. } => started += 1,
            RunEvent::ToolCompleted {
                result,
                is_error: true,
                ..
            } if result
                .to_string()
                .contains("identical deterministic tool input already failed") =>
            {
                suppressed += 1
            }
            _ => {}
        }
    }
    assert_eq!((started, suppressed), (2, 1));
    let next = agent
        .invoke(
            RunInput::new("new request"),
            RunContext::new("thread", "second"),
        )
        .await
        .unwrap();
    assert!(matches!(next, RunOutcome::Completed { .. }));
    assert_eq!(t.load(Ordering::SeqCst), 3);
}
