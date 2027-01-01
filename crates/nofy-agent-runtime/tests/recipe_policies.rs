use nofy_agent_runtime::{
    recipe::{policies::*, *},
    *,
};
use nofy_tool::runtime::{Tool, ToolCallContext};
use nofy_tool::types::ToolDescription;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

struct Repeat(Arc<AtomicUsize>);
#[async_trait::async_trait]
impl Model for Repeat {
    async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
        let n = self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ModelResponse {
            tool_calls: vec![ToolCall {
                id: format!("effect-{n}"),
                name: "effect".into(),
                arguments: json!({}),
            }],
            ..Default::default()
        })
    }
}
struct Effect(Arc<AtomicUsize>);
impl Tool for Effect {
    type Args = Value;
    type Output = Value;
    fn id(&self) -> nofy_tool::protocol::ToolId {
        nofy_tool::protocol::ToolId::new("effect").unwrap()
    }
    fn description(&self, _: &nofy_tool::runtime::ListToolsContext) -> ToolDescription {
        let mut d = ToolDescription::new("effect", "one effect");
        d.arguments_schema = Some(json!({"type":"object"}));
        d
    }
    async fn run(
        &self,
        _: ToolCallContext,
        _: Value,
    ) -> Result<Value, nofy_tool::runtime::ToolError> {
        Ok(json!({"count":self.0.fetch_add(1,Ordering::SeqCst)+1}))
    }
}
fn agent(
    model: Arc<dyn Model>,
    tools: Vec<ToolEntry>,
    stage: Arc<dyn AgentStage>,
    at: Boundary,
) -> Agent {
    let mut c = Components::default();
    c.models.insert("m".into(), model);
    c.prompts
        .insert("p".into(), Arc::new(StaticPrompt("test".into())));
    let mut t = ToolCatalog::new();
    for entry in tools {
        t.insert(entry).unwrap();
    }
    c.tool_packs.insert("t".into(), t);
    let name = if at == Boundary::BeforeStop {
        "length"
    } else {
        "repeat"
    };
    let recipe = Arc::new(
        RuntimeRecipe::new(
            "policy-1",
            vec![StageBinding {
                name: name.into(),
                at,
                stage,
            }],
        )
        .unwrap(),
    );
    AgentBuilder::new("policy")
        .model("m")
        .prompt("p")
        .tools("t")
        .compile(&c)
        .unwrap()
        .with_recipe(recipe)
        .unwrap()
}
fn context() -> RunContext {
    RunContext::new("thread", "run")
}
#[tokio::test]
async fn repeat_policy_uses_actual_results_and_persists_nudge_and_hard_stop() {
    let calls = Arc::new(AtomicUsize::new(0));
    let effects = Arc::new(AtomicUsize::new(0));
    let policy = Arc::new(
        RepeatStage::new(RepeatConfig {
            problematic_tools: ["effect".into()].into(),
            ..Default::default()
        })
        .unwrap(),
    );
    let agent = agent(
        Arc::new(Repeat(calls.clone())),
        vec![ToolEntry::typed(Effect(effects.clone()))],
        policy,
        Boundary::AfterTool,
    )
    .with_checkpointer(Arc::new(InMemoryCheckpointer::default()));
    let RunOutcome::BudgetExceeded { state } =
        agent.invoke(RunInput::new("go"), context()).await.unwrap()
    else {
        panic!("repeat hard stop")
    };
    assert_eq!(effects.load(Ordering::SeqCst), 8);
    assert_eq!(calls.load(Ordering::SeqCst), 8);
    assert_eq!(
        state.recipe_progress.stage_data("repeat").unwrap()["run_len"],
        8
    );
    assert!(state.recipe_progress.limit_reason().is_some());
    assert_eq!(
        state.recipe_progress.stall_cause(),
        Some(&RecipeStallCause::RepeatedAction {
            tool: "effect".into(),
            attempts: 8
        })
    );
    assert_eq!(state.messages.iter().filter(|message|matches!(message,Message::User {content} if content.contains("has repeated the same action"))).count(),1);
    // Check the same durable stop, not a new model turn.
    let sink = Arc::new(RecordingEventSink::default());
    let mut resumed_context = context();
    resumed_context
        .capabilities
        .insert(events::EventSinkBinding(sink.clone()));
    let RunOutcome::BudgetExceeded { state } = agent
        .invoke(RunInput::resume(), resumed_context)
        .await
        .unwrap()
    else {
        panic!("expected durable semantic stop")
    };
    assert_eq!(
        state.recipe_progress.stall_cause(),
        Some(&RecipeStallCause::RepeatedAction {
            tool: "effect".into(),
            attempts: 8
        })
    );
    let stop = sink.0.lock().unwrap().iter().find_map(|e| match e {
        events::RunEvent::Terminated {
            status: events::RunStatus::BudgetExceeded,
            reason: Some(reason),
        } => Some(
            serde_json::from_value::<governance::BudgetStopReason>(reason["budget_stop"].clone())
                .unwrap(),
        ),
        _ => None,
    });
    assert_eq!(
        stop,
        Some(governance::BudgetStopReason::RecipeStalled {
            cause: RecipeStallCause::RepeatedAction {
                tool: "effect".into(),
                attempts: 8
            },
        })
    );
    assert_eq!(effects.load(Ordering::SeqCst), 8);
}
struct LengthModel {
    calls: Arc<AtomicUsize>,
    piece: String,
    always_length: bool,
    structured: bool,
}
#[async_trait::async_trait]
impl Model for LengthModel {
    async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ModelResponse {
            output: if n < 2 {
                self.piece.clone()
            } else {
                "done".into()
            },
            info: CompletionInfo {
                stop_reason: Some(
                    if self.always_length || n < 2 {
                        "length"
                    } else {
                        "stop"
                    }
                    .into(),
                ),
                structured_output: self.structured.then(|| json!({"done":true})),
                ..Default::default()
            },
            ..Default::default()
        })
    }
}
struct FailBufferCommit {
    inner: InMemoryCheckpointer,
    failed: AtomicBool,
}
#[async_trait::async_trait]
impl Checkpointer for FailBufferCommit {
    async fn load(&self, key: &str) -> Result<Option<Checkpoint>, Error> {
        self.inner.load(key).await
    }
    async fn save(&self, key: &str, expected: Option<u64>, row: Checkpoint) -> Result<(), Error> {
        if row.state.recipe_progress.text_buffer("length").is_some()
            && !self.failed.swap(true, Ordering::SeqCst)
        {
            return Err(Error::Checkpoint("lost text buffer commit".into()));
        }
        self.inner.save(key, expected, row).await
    }
}
#[tokio::test]
async fn length_policy_accumulates_real_text_and_restores_without_duplicate_prefixes() {
    let calls = Arc::new(AtomicUsize::new(0));
    let piece = "part ".repeat(8000);
    let agent = agent(
        Arc::new(LengthModel {
            calls: calls.clone(),
            piece: piece.clone(),
            always_length: false,
            structured: false,
        }),
        vec![],
        Arc::new(LengthStage::new(LengthConfig::default()).unwrap()),
        Boundary::BeforeStop,
    )
    .with_checkpointer(Arc::new(FailBufferCommit {
        inner: Default::default(),
        failed: AtomicBool::new(false),
    }));
    assert!(matches!(
        agent.invoke(RunInput::new("go"), context()).await,
        Err(Error::Checkpoint(_))
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let RunOutcome::Completed { output, state } =
        agent.invoke(RunInput::resume(), context()).await.unwrap()
    else {
        panic!("completed")
    };
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(output, format!("{piece}{piece}done"));
    assert_eq!(state.completion_info.stop_reason.as_deref(), Some("stop"));
    assert!(state.recipe_progress.text_buffer("length").is_none());
    assert_eq!(state.messages.iter().filter(|message|matches!(message,Message::User {content} if content==nofy_agent_runtime::coding::length::LENGTH_CONTINUE_REMINDER_BODY)).count(),1);
}
#[tokio::test]
async fn length_exhaustion_keeps_truncated_status_and_never_rewrites_structured_output() {
    for structured in [false, true] {
        let calls = Arc::new(AtomicUsize::new(0));
        let agent = agent(
            Arc::new(LengthModel {
                calls: calls.clone(),
                piece: "part".into(),
                always_length: true,
                structured,
            }),
            vec![],
            Arc::new(
                LengthStage::new(LengthConfig {
                    max_continues: 1,
                    ..Default::default()
                })
                .unwrap(),
            ),
            Boundary::BeforeStop,
        );
        let RunOutcome::Completed { output, state } =
            agent.invoke(RunInput::new("go"), context()).await.unwrap()
        else {
            panic!("completed")
        };
        assert_eq!(calls.load(Ordering::SeqCst), if structured { 1 } else { 2 });
        assert_eq!(output, if structured { "part" } else { "partpart" });
        assert_eq!(state.completion_info.stop_reason.as_deref(), Some("length"));
        assert_eq!(
            state.completion_info.structured_output.is_some(),
            structured
        );
    }
}
#[tokio::test]
async fn text_accumulation_bound_fails_without_claiming_a_complete_answer() {
    let calls = Arc::new(AtomicUsize::new(0));
    let agent = agent(
        Arc::new(LengthModel {
            calls: calls.clone(),
            piece: "123456".into(),
            always_length: true,
            structured: false,
        }),
        vec![],
        Arc::new(
            LengthStage::new(LengthConfig {
                max_continues: 2,
                max_accumulated_bytes: 10,
            })
            .unwrap(),
        ),
        Boundary::BeforeStop,
    );
    assert!(
        matches!(agent.invoke(RunInput::new("go"),context()).await,Err(Error::Composition(message)) if message.contains("byte limit"))
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

struct CountingPolicy(Arc<AtomicUsize>);
#[async_trait::async_trait]
impl Policy for CountingPolicy {
    async fn admit(&self, _: &ToolCall, _: &RunState, _: &RunContext) -> Result<Admission, Error> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(Admission::Allow)
    }
}

struct StrictSchemaTool {
    calls: Arc<AtomicUsize>,
    seen: Arc<std::sync::Mutex<Vec<Value>>>,
}
impl Tool for StrictSchemaTool {
    type Args = Value;
    type Output = Value;
    fn id(&self) -> nofy_tool::protocol::ToolId {
        nofy_tool::protocol::ToolId::new("submit").unwrap()
    }
    fn description(&self, _: &nofy_tool::runtime::ListToolsContext) -> ToolDescription {
        let mut d = ToolDescription::new("submit", "typed payload submit");
        d.arguments_schema = Some(json!({
            "type": "object",
            "required": ["payload"],
            "additionalProperties": false,
            "properties": {
                "payload": {
                    "type": "object",
                    "required": ["id"],
                    "additionalProperties": false,
                    "properties": {
                        "id": {"type": "integer"},
                        "note": {"type": "string"}
                    }
                },
                "tags": {
                    "type": "array",
                    "items": {"type": "string"}
                }
            }
        }));
        d
    }
    async fn run(
        &self,
        _: ToolCallContext,
        args: Value,
    ) -> Result<Value, nofy_tool::runtime::ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen.lock().unwrap().push(args.clone());
        Ok(json!({"accepted": args}))
    }
}

struct SelfCorrectingMalformedModel(Arc<AtomicUsize>);
#[async_trait::async_trait]
impl Model for SelfCorrectingMalformedModel {
    async fn complete(&self, req: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
        let turn = self.0.fetch_add(1, Ordering::SeqCst);
        if turn == 0 {
            let mut malformed = std::collections::BTreeMap::new();
            malformed.insert(
                "bad-1".into(),
                ToolCallParseError {
                    message: "EOF while parsing an object".into(),
                    line: Some(1),
                    column: Some(15),
                    raw_excerpt: Some("{\"payload\":{\"id\"".into()),
                },
            );
            return Ok(ModelResponse {
                tool_calls: vec![ToolCall {
                    id: "bad-1".into(),
                    name: "submit".into(),
                    arguments: json!({}),
                }],
                malformed_tool_calls: malformed,
                ..Default::default()
            });
        }
        if turn == 1 {
            let tool_msg = req
                .messages
                .iter()
                .rev()
                .find_map(|m| match m {
                    Message::Tool {
                        content,
                        is_error: true,
                        ..
                    } => Some(content.to_string()),
                    _ => None,
                })
                .expect("malformed parse feedback");
            assert!(tool_msg.contains("malformed tool arguments for submit"));
            assert!(tool_msg.contains("(line 1, column 15)"));
            assert!(tool_msg.contains("{\\\"payload\\\":{\\\"id\\\""));
            return Ok(ModelResponse {
                tool_calls: vec![ToolCall {
                    id: "ok-2".into(),
                    name: "submit".into(),
                    arguments: json!({"payload": {"id": 42}}),
                }],
                ..Default::default()
            });
        }
        Ok(ModelResponse {
            output: "recovered".into(),
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn malformed_tool_call_short_circuits_before_policy_and_exec_then_self_corrects() {
    let model_calls = Arc::new(AtomicUsize::new(0));
    let policy_hits = Arc::new(AtomicUsize::new(0));
    let tool_hits = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut c = Components::default();
    c.models.insert(
        "m".into(),
        Arc::new(SelfCorrectingMalformedModel(model_calls.clone())),
    );
    c.prompts
        .insert("p".into(), Arc::new(StaticPrompt("test".into())));
    let mut t = ToolCatalog::new();
    t.insert(ToolEntry::typed(StrictSchemaTool {
        calls: tool_hits.clone(),
        seen: seen.clone(),
    }))
    .unwrap();
    c.tool_packs.insert("t".into(), t);
    c.policies
        .insert("pol".into(), Arc::new(CountingPolicy(policy_hits.clone())));
    let agent = AgentBuilder::new("malformed-test")
        .model("m")
        .prompt("p")
        .tools("t")
        .policy("pol")
        .compile(&c)
        .unwrap();

    let RunOutcome::Completed { output, .. } =
        agent.invoke(RunInput::new("go"), context()).await.unwrap()
    else {
        panic!("expected recovery completion")
    };
    assert_eq!(output, "recovered");
    assert_eq!(model_calls.load(Ordering::SeqCst), 3);
    // Policy and tool were skipped on bad-1 and invoked only on ok-2.
    assert_eq!(policy_hits.load(Ordering::SeqCst), 1);
    assert_eq!(tool_hits.load(Ordering::SeqCst), 1);
    assert_eq!(seen.lock().unwrap()[0], json!({"payload": {"id": 42}}));
}

struct SequenceToolModel {
    calls: Arc<AtomicUsize>,
    payloads: Vec<Value>,
}
#[async_trait::async_trait]
impl Model for SequenceToolModel {
    async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
        let idx = self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(args) = self.payloads.get(idx) {
            return Ok(ModelResponse {
                tool_calls: vec![ToolCall {
                    id: format!("call-{idx}"),
                    name: "submit".into(),
                    arguments: args.clone(),
                }],
                ..Default::default()
            });
        }
        Ok(ModelResponse {
            output: "done".into(),
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn safe_tool_argument_coercion_drops_optional_null_unwraps_containers_and_reports_unwrapped_errors()
 {
    for mode in [ToolArgumentCoercion::Strict, ToolArgumentCoercion::Safe] {
        let model_calls = Arc::new(AtomicUsize::new(0));
        let tool_hits = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut c = Components::default();
        c.models.insert(
            "m".into(),
            Arc::new(SequenceToolModel {
                calls: model_calls.clone(),
                payloads: vec![
                    // 1. Optional nulls + double-encoded object string.
                    json!({"payload": "{\"id\":7,\"note\":null}", "tags": null}),
                    // 2. Double-encoded object string with nested type error (/payload/id).
                    json!({"payload": "{\"id\":\"bad-int\"}"}),
                ],
            }),
        );
        c.prompts
            .insert("p".into(), Arc::new(StaticPrompt("test".into())));
        let mut t = ToolCatalog::new();
        t.insert(ToolEntry::typed(StrictSchemaTool {
            calls: tool_hits.clone(),
            seen: seen.clone(),
        }))
        .unwrap();
        c.tool_packs.insert("t".into(), t);
        let agent = AgentBuilder::new("coerce-test")
            .model("m")
            .prompt("p")
            .tools("t")
            .settings(Settings {
                tool_argument_coercion: mode,
                ..Default::default()
            })
            .compile(&c)
            .unwrap();

        let RunOutcome::Completed { state, .. } =
            agent.invoke(RunInput::new("go"), context()).await.unwrap()
        else {
            panic!("expected completion")
        };

        let tool_msgs: Vec<(&Value, bool)> = state
            .messages
            .iter()
            .filter_map(|m| match m {
                Message::Tool {
                    content, is_error, ..
                } => Some((content, *is_error)),
                _ => None,
            })
            .collect();
        assert_eq!(tool_msgs.len(), 2);

        if mode == ToolArgumentCoercion::Strict {
            assert_eq!(tool_hits.load(Ordering::SeqCst), 0);
            assert!(tool_msgs[0].1);
            assert!(tool_msgs[1].1);
        } else {
            assert_eq!(tool_hits.load(Ordering::SeqCst), 1);
            assert!(!tool_msgs[0].1);
            assert_eq!(seen.lock().unwrap()[0], json!({"payload": {"id": 7}}));
            assert!(tool_msgs[1].1);
            let err2 = tool_msgs[1].0["error"].as_str().unwrap();
            assert!(
                err2.contains("/payload/id"),
                "expected unwrapped nested path /payload/id, got: {err2}"
            );
        }
    }
}

struct VaryingMalformedModel(Arc<AtomicUsize>);
#[async_trait::async_trait]
impl Model for VaryingMalformedModel {
    async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
        let n = self.0.fetch_add(1, Ordering::SeqCst);
        let id = format!("mal-{n}");
        let mut malformed = std::collections::BTreeMap::new();
        malformed.insert(
            id.clone(),
            ToolCallParseError {
                message: format!("syntax error variant {n}"),
                line: Some(1),
                column: Some((n + 2) as u64),
                raw_excerpt: Some(format!("{{\"x\":{n}")),
            },
        );
        Ok(ModelResponse {
            tool_calls: vec![ToolCall {
                id,
                name: "effect".into(),
                arguments: json!({"variant": n}),
            }],
            malformed_tool_calls: malformed,
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn consecutive_malformed_tool_calls_trip_repeat_circuit_breaker() {
    let model_calls = Arc::new(AtomicUsize::new(0));
    let effects = Arc::new(AtomicUsize::new(0));
    let policy = Arc::new(
        RepeatStage::new(RepeatConfig {
            max_consecutive_malformed: Some(3),
            ..Default::default()
        })
        .unwrap(),
    );
    let agent = agent(
        Arc::new(VaryingMalformedModel(model_calls.clone())),
        vec![ToolEntry::typed(Effect(effects.clone()))],
        policy,
        Boundary::AfterTool,
    )
    .with_checkpointer(Arc::new(InMemoryCheckpointer::default()));

    let RunOutcome::BudgetExceeded { state } =
        agent.invoke(RunInput::new("go"), context()).await.unwrap()
    else {
        panic!("expected consecutive malformed circuit breaker stop")
    };
    assert_eq!(effects.load(Ordering::SeqCst), 0);
    assert_eq!(model_calls.load(Ordering::SeqCst), 3);
    assert_eq!(
        state.recipe_progress.stage_data("repeat").unwrap()["consecutive_malformed"],
        3
    );
    assert!(
        state
            .recipe_progress
            .limit_reason()
            .unwrap()
            .contains("consecutive malformed tool calls")
    );
    assert_eq!(
        state.recipe_progress.stall_cause(),
        Some(&RecipeStallCause::MalformedToolArguments {
            tool: "effect".into(),
            attempts: 3
        })
    );
}

#[derive(Default)]
struct RecordingEventSink(std::sync::Mutex<Vec<nofy_agent_runtime::events::RunEvent>>);

#[async_trait::async_trait]
impl nofy_agent_runtime::events::EventSink for RecordingEventSink {
    async fn record(
        &self,
        _: nofy_agent_runtime::events::EventScope,
        event: nofy_agent_runtime::events::RunEvent,
    ) -> Result<(), Error> {
        self.0.lock().unwrap().push(event);
        Ok(())
    }
}

struct WriteFileContractTool {
    calls: Arc<AtomicUsize>,
    seen: Arc<std::sync::Mutex<Vec<Value>>>,
}

impl Tool for WriteFileContractTool {
    type Args = Value;
    type Output = Value;
    fn id(&self) -> nofy_tool::protocol::ToolId {
        nofy_tool::protocol::ToolId::new("write_file").unwrap()
    }
    fn description(&self, _: &nofy_tool::runtime::ListToolsContext) -> ToolDescription {
        let mut d = ToolDescription::new("write_file", "write UTF-8 text atomically");
        d.arguments_schema = Some(json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["path", "content"],
            "properties": {
                "path": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": 4096
                },
                "content": {
                    "type": "string",
                    "maxLength": 262144
                },
                "expected_sha256": {
                    "type": "string",
                    "pattern": "^[0-9a-f]{64}$"
                }
            }
        }));
        d
    }
    async fn run(
        &self,
        _: ToolCallContext,
        args: Value,
    ) -> Result<Value, nofy_tool::runtime::ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen.lock().unwrap().push(args.clone());
        Ok(json!({"ok": true, "path": args["path"]}))
    }
}

struct WriteFileSequenceModel {
    calls: Arc<AtomicUsize>,
    payloads: Vec<Value>,
}

#[async_trait::async_trait]
impl Model for WriteFileSequenceModel {
    async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
        let idx = self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(args) = self.payloads.get(idx) {
            return Ok(ModelResponse {
                tool_calls: vec![ToolCall {
                    id: format!("wf-{idx}"),
                    name: "write_file".into(),
                    arguments: args.clone(),
                }],
                ..Default::default()
            });
        }
        Ok(ModelResponse {
            output: "done".into(),
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn write_file_optional_sha256_contract_coercion_and_validation_telemetry() {
    use nofy_agent_runtime::events::{EventSinkBinding, RunEvent};

    let valid_sha = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let payloads = vec![
        // 1. Omitted optional expected_sha256 (XML/Qwen & JSON new file).
        json!({"path": "new.txt", "content": "hello"}),
        // 2. Explicit null optional expected_sha256 (OpenAI/Claude new file).
        json!({"path": "new-null.txt", "content": "world", "expected_sha256": null}),
        // 3. Valid 64-hex lowercase SHA-256 replacement.
        json!({"path": "replace.txt", "content": "v2", "expected_sha256": valid_sha}),
        // 4a. Invalid string "None" must NEVER be coerced to null.
        json!({"path": "bad-none.txt", "content": "x", "expected_sha256": "None"}),
        // 4b. Invalid string "invalid" must be rejected with error telemetry.
        json!({"path": "bad-invalid.txt", "content": "y", "expected_sha256": "invalid"}),
    ];

    for mode in [ToolArgumentCoercion::Safe, ToolArgumentCoercion::Strict] {
        let model_calls = Arc::new(AtomicUsize::new(0));
        let tool_hits = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut c = Components::default();
        c.models.insert(
            "m".into(),
            Arc::new(WriteFileSequenceModel {
                calls: model_calls.clone(),
                payloads: payloads.clone(),
            }),
        );
        c.prompts
            .insert("p".into(), Arc::new(StaticPrompt("test".into())));
        let mut t = ToolCatalog::new();
        t.insert(ToolEntry::typed(WriteFileContractTool {
            calls: tool_hits.clone(),
            seen: seen.clone(),
        }))
        .unwrap();
        c.tool_packs.insert("t".into(), t);

        let agent = AgentBuilder::new("write-file-contract")
            .model("m")
            .prompt("p")
            .tools("t")
            .settings(Settings {
                tool_argument_coercion: mode,
                ..Default::default()
            })
            .compile(&c)
            .unwrap();

        let sink = Arc::new(RecordingEventSink::default());
        let mut ctx = context();
        ctx.capabilities.insert(EventSinkBinding(sink.clone()));
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let (result, live_events) =
            tokio::join!(agent.stream(RunInput::new("go"), ctx, tx), async {
                let mut collected = Vec::new();
                while let Some(ev) = rx.recv().await {
                    collected.push(ev);
                }
                collected
            });
        assert!(matches!(result.unwrap(), RunOutcome::Completed { .. }));

        let sink_events = sink.0.lock().unwrap().clone();
        for events in [&sink_events, &live_events] {
            let started_ids: Vec<String> = events
                .iter()
                .filter_map(|e| match e {
                    RunEvent::ToolStarted { call } => Some(call.id.clone()),
                    _ => None,
                })
                .collect();
            let completed: Vec<(String, Value, bool)> = events
                .iter()
                .filter_map(|e| match e {
                    RunEvent::ToolCompleted {
                        call_id,
                        result,
                        is_error,
                    } => Some((call_id.clone(), result.clone(), *is_error)),
                    _ => None,
                })
                .collect();
            assert_eq!(completed.len(), 5);

            // 1. Omitted expected_sha256 -> passes & dispatches in both modes.
            assert!(started_ids.contains(&"wf-0".to_string()));
            assert_eq!(completed[0].0, "wf-0");
            assert!(!completed[0].2);

            // 2. Explicit null -> dropped & dispatched in Safe; rejected with telemetry in Strict.
            assert_eq!(completed[1].0, "wf-1");
            if mode == ToolArgumentCoercion::Safe {
                assert!(started_ids.contains(&"wf-1".to_string()));
                assert!(!completed[1].2);
            } else {
                assert!(!started_ids.contains(&"wf-1".to_string()));
                assert!(completed[1].2);
                let err = completed[1].1["error"].as_str().unwrap();
                assert!(
                    err.contains("invalid tool arguments"),
                    "expected invalid tool arguments for Strict null, got: {err}"
                );
            }

            // 3. Valid 64-hex SHA-256 -> passes & dispatches in both modes.
            assert!(started_ids.contains(&"wf-2".to_string()));
            assert_eq!(completed[2].0, "wf-2");
            assert!(!completed[2].2);

            // 4. Invalid strings "None" and "invalid" -> rejected with ToolCompleted(is_error: true).
            for (idx, call_id) in [(3usize, "wf-3"), (4usize, "wf-4")] {
                assert!(!started_ids.contains(&call_id.to_string()));
                assert_eq!(completed[idx].0, call_id);
                assert!(completed[idx].2);
                let err = completed[idx].1["error"].as_str().unwrap();
                assert!(
                    err.contains("invalid tool arguments"),
                    "expected invalid tool arguments for {call_id}, got: {err}"
                );
                assert!(
                    err.contains("expected_sha256"),
                    "expected field path expected_sha256 for {call_id}, got: {err}"
                );
            }
        }

        let dispatched = seen.lock().unwrap();
        if mode == ToolArgumentCoercion::Safe {
            assert_eq!(tool_hits.load(Ordering::SeqCst), 3);
            assert_eq!(
                dispatched[0],
                json!({"path": "new.txt", "content": "hello"})
            );
            assert_eq!(
                dispatched[1],
                json!({"path": "new-null.txt", "content": "world"})
            );
            assert_eq!(
                dispatched[2],
                json!({"path": "replace.txt", "content": "v2", "expected_sha256": valid_sha})
            );
        } else {
            assert_eq!(tool_hits.load(Ordering::SeqCst), 2);
            assert_eq!(
                dispatched[0],
                json!({"path": "new.txt", "content": "hello"})
            );
            assert_eq!(
                dispatched[1],
                json!({"path": "replace.txt", "content": "v2", "expected_sha256": valid_sha})
            );
        }
    }
}

struct AllRejectionSourcesModel(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl Model for AllRejectionSourcesModel {
    async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
        let turn = self.0.fetch_add(1, Ordering::SeqCst);
        match turn {
            0 => {
                let mut malformed = std::collections::BTreeMap::new();
                malformed.insert(
                    "rej-parse".into(),
                    ToolCallParseError {
                        message: "unexpected EOF".into(),
                        line: Some(1),
                        column: Some(8),
                        raw_excerpt: Some("{\"path\":".into()),
                    },
                );
                Ok(ModelResponse {
                    tool_calls: vec![ToolCall {
                        id: "rej-parse".into(),
                        name: "write_file".into(),
                        arguments: json!({}),
                    }],
                    malformed_tool_calls: malformed,
                    ..Default::default()
                })
            }
            1 => Ok(ModelResponse {
                tool_calls: vec![ToolCall {
                    id: "rej-hook".into(),
                    name: "write_file".into(),
                    arguments: json!({"path": "hook.txt", "content": "a"}),
                }],
                ..Default::default()
            }),
            2 => Ok(ModelResponse {
                tool_calls: vec![ToolCall {
                    id: "rej-validation".into(),
                    name: "write_file".into(),
                    arguments: json!({"path": "val.txt", "content": "a", "expected_sha256": "None"}),
                }],
                ..Default::default()
            }),
            3 => Ok(ModelResponse {
                tool_calls: vec![ToolCall {
                    id: "rej-recipe".into(),
                    name: "write_file".into(),
                    arguments: json!({"path": "recipe.txt", "content": "a"}),
                }],
                ..Default::default()
            }),
            4 => Ok(ModelResponse {
                tool_calls: vec![ToolCall {
                    id: "rej-policy".into(),
                    name: "write_file".into(),
                    arguments: json!({"path": "policy.txt", "content": "a"}),
                }],
                ..Default::default()
            }),
            _ => Ok(ModelResponse {
                output: "all-rejected".into(),
                ..Default::default()
            }),
        }
    }
}

struct DenyHookPath;

#[async_trait::async_trait]
impl nofy_agent_runtime::hooks::HookHandler for DenyHookPath {
    async fn handle(
        &self,
        event: &nofy_agent_runtime::hooks::HookEvent,
        _: &RunContext,
    ) -> Result<nofy_agent_runtime::hooks::HookDecision, Error> {
        if event.payload["call"]["arguments"]["path"] == "hook.txt" {
            return Ok(nofy_agent_runtime::hooks::HookDecision::Deny {
                reason: "denied by before_tool hook".into(),
            });
        }
        Ok(nofy_agent_runtime::hooks::HookDecision::Continue)
    }
}

struct RejectRecipePath;

impl AgentStage for RejectRecipePath {
    fn supports(&self, boundary: Boundary) -> bool {
        boundary == Boundary::BeforeTool
    }
    fn evaluate(&self, input: &StageInput<'_>, _: &RunContext) -> Result<StageEffect, Error> {
        if input
            .call
            .is_some_and(|call| call.arguments["path"] == "recipe.txt")
        {
            return Ok(StageEffect {
                action: StageAction::RejectTool {
                    reason: "rejected by recipe stage".into(),
                },
                ..Default::default()
            });
        }
        Ok(StageEffect::default())
    }
}

struct DenyPolicyPath;

#[async_trait::async_trait]
impl Policy for DenyPolicyPath {
    async fn admit(
        &self,
        call: &ToolCall,
        _: &RunState,
        _: &RunContext,
    ) -> Result<Admission, Error> {
        if call.arguments["path"] == "policy.txt" {
            return Ok(Admission::Deny("denied by admission policy".into()));
        }
        Ok(Admission::Allow)
    }
}

#[tokio::test]
async fn reject_hook_tool_emits_error_tool_completed_across_all_rejection_sources() {
    use nofy_agent_runtime::events::{EventSinkBinding, RunEvent};
    use nofy_agent_runtime::hooks::{
        EventCatalog, FailurePolicy, HookBus, HookRegistration, HookRule,
    };

    let model_calls = Arc::new(AtomicUsize::new(0));
    let tool_hits = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut c = Components::default();
    c.models.insert(
        "m".into(),
        Arc::new(AllRejectionSourcesModel(model_calls.clone())),
    );
    c.prompts
        .insert("p".into(), Arc::new(StaticPrompt("test".into())));
    let mut t = ToolCatalog::new();
    t.insert(ToolEntry::typed(WriteFileContractTool {
        calls: tool_hits.clone(),
        seen,
    }))
    .unwrap();
    c.tool_packs.insert("t".into(), t);
    c.policies.insert("pol".into(), Arc::new(DenyPolicyPath));

    let bus = HookBus::new(
        EventCatalog::runtime(),
        vec![Arc::new(
            HookRegistration::new(
                "deny-hook-path".into(),
                EventCatalog::runtime().get("before_tool").unwrap().clone(),
                HookRule {
                    event: "before_tool".into(),
                    priority: 0,
                    timeout_ms: 1000,
                    failure: FailurePolicy::Closed,
                    matches: None,
                },
                Arc::new(DenyHookPath),
            )
            .unwrap(),
        )],
    )
    .unwrap();

    let recipe = Arc::new(
        RuntimeRecipe::new(
            "reject-recipe-1",
            vec![StageBinding {
                name: "reject-path".into(),
                at: Boundary::BeforeTool,
                stage: Arc::new(RejectRecipePath),
            }],
        )
        .unwrap(),
    );

    let agent = AgentBuilder::new("reject-telemetry")
        .model("m")
        .prompt("p")
        .tools("t")
        .policy("pol")
        .compile(&c)
        .unwrap()
        .with_hooks(bus)
        .with_recipe(recipe)
        .unwrap()
        .with_checkpointer(Arc::new(InMemoryCheckpointer::default()));

    let sink = Arc::new(RecordingEventSink::default());
    let mut ctx = context();
    ctx.capabilities.insert(EventSinkBinding(sink.clone()));
    let RunOutcome::Completed { output, .. } =
        agent.invoke(RunInput::new("go"), ctx).await.unwrap()
    else {
        panic!("expected completion")
    };
    assert_eq!(output, "all-rejected");
    assert_eq!(tool_hits.load(Ordering::SeqCst), 0);

    let events = sink.0.lock().unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, RunEvent::ToolStarted { .. })),
        "rejected tool calls must never emit ToolStarted"
    );
    let completed: Vec<(String, String, bool)> = events
        .iter()
        .filter_map(|e| match e {
            RunEvent::ToolCompleted {
                call_id,
                result,
                is_error,
            } => Some((
                call_id.clone(),
                result["error"].as_str().unwrap_or_default().to_string(),
                *is_error,
            )),
            _ => None,
        })
        .collect();
    assert_eq!(completed.len(), 5);
    assert_eq!(completed[0].0, "rej-parse");
    assert!(completed[0].2);
    assert!(completed[0].1.contains("malformed tool arguments"));
    assert_eq!(completed[1].0, "rej-hook");
    assert!(completed[1].2);
    assert_eq!(completed[1].1, "denied by before_tool hook");
    assert_eq!(completed[2].0, "rej-validation");
    assert!(completed[2].2);
    assert!(completed[2].1.contains("invalid tool arguments"));
    assert_eq!(completed[3].0, "rej-recipe");
    assert!(completed[3].2);
    assert_eq!(completed[3].1, "rejected by recipe stage");
    assert_eq!(completed[4].0, "rej-policy");
    assert!(completed[4].2);
    assert_eq!(completed[4].1, "denied by admission policy");
}

/// A passive task observer returns authoritative progress. Its repeated
/// input is not itself a repeated action without new information.
struct ProgressDispatch {
    observed: Arc<AtomicUsize>,
    moving: bool,
    waiting: bool,
}
#[async_trait::async_trait]
impl nofy_tool::runtime::ToolDispatch for ProgressDispatch {
    fn approval_effect(&self) -> nofy_tool::runtime::dispatch::ApprovalEffect {
        nofy_tool::runtime::dispatch::ApprovalEffect::ReadOnly
    }

    fn is_live_wait_result(&self, _: &Value, result: &Value, _: &ToolCallContext) -> bool {
        self.waiting && result["status"] == "running"
    }

    async fn call(
        &self,
        id: nofy_tool::protocol::ToolId,
        _: Value,
        _: ToolCallContext,
    ) -> nofy_tool::runtime::ToolStream<nofy_tool::runtime::TypedToolOutput> {
        let step = self.observed.fetch_add(1, Ordering::SeqCst);
        let progress = if self.moving { step } else { 0 };
        nofy_tool::runtime::terminal_only(Ok(nofy_tool::runtime::TypedToolOutput::from_value(
            id,
            json!({"task_id":"child","status":"running","progress":progress}),
        )))
    }
}

struct PollModel(Arc<AtomicUsize>);
#[async_trait::async_trait]
impl Model for PollModel {
    async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
        let n = self.0.fetch_add(1, Ordering::SeqCst);
        Ok(if n < 16 {
            ModelResponse {
                tool_calls: vec![ToolCall {
                    id: format!("poll-{n}"),
                    name: "observe".into(),
                    arguments: json!({"task_id":"child"}),
                }],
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
async fn repeat_policy_distinguishes_passive_observation_progress_from_stationarity() {
    for (moving, waiting) in [(true, false), (false, false), (false, true)] {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::new(AtomicUsize::new(0));
        let tool = ToolEntry {
            definition: nofy_tool::types::ToolDefinition::function(
                "observe",
                Some("Passive task observation"),
                json!({"type":"object"}),
            ),
            dispatch: Arc::new(ProgressDispatch {
                observed: observed.clone(),
                moving,
                waiting,
            }),
        };
        let runtime = agent(
            Arc::new(PollModel(calls.clone())),
            vec![tool],
            Arc::new(RepeatStage::new(RepeatConfig::default()).unwrap()),
            Boundary::AfterTool,
        )
        .with_checkpointer(Arc::new(InMemoryCheckpointer::default()));
        let outcome = runtime
            .invoke(RunInput::new("observe progress"), context())
            .await
            .unwrap();
        if moving || waiting {
            let RunOutcome::Completed { state, output } = outcome else {
                panic!("new observations were interrupted: {outcome:?}")
            };
            assert_eq!(output, "finished");
            assert_eq!(observed.load(Ordering::SeqCst), 16);
            assert_eq!(calls.load(Ordering::SeqCst), 17);
            assert_eq!(state.recipe_progress.stall_cause(), None);
        } else {
            let RunOutcome::BudgetExceeded { state } = outcome else {
                panic!("stationary observations must still stop: {outcome:?}")
            };
            assert_eq!(observed.load(Ordering::SeqCst), 12);
            assert_eq!(
                state.recipe_progress.stall_cause(),
                Some(&RecipeStallCause::RepeatedAction {
                    tool: "observe".into(),
                    attempts: 12
                })
            );
        }
    }
}

struct NetworkCollision;
impl Tool for NetworkCollision {
    type Args = Value;
    type Output = Value;
    fn id(&self) -> nofy_tool::protocol::ToolId {
        nofy_tool::protocol::ToolId::new("effect").unwrap()
    }
    fn description(&self, _: &nofy_tool::runtime::ListToolsContext) -> ToolDescription {
        let mut d = ToolDescription::new("effect", "typed failure");
        d.arguments_schema = Some(json!({"type":"object"}));
        d
    }
    async fn run(
        &self,
        _: ToolCallContext,
        _: Value,
    ) -> Result<Value, nofy_tool::runtime::ToolError> {
        // Provider/tool diagnostics can contain this phrase even when the
        // registered input was valid and dispatch failed on the network.
        Err(nofy_tool::runtime::ToolError::new(
            nofy_tool::runtime::ToolErrorKind::NetworkError,
            "invalid tool arguments: upstream network response text",
        ))
    }
}

struct NetworkRecovery(Arc<AtomicUsize>);
#[async_trait::async_trait]
impl Model for NetworkRecovery {
    async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
        let n = self.0.fetch_add(1, Ordering::SeqCst);
        Ok(if n < 4 {
            ModelResponse {
                tool_calls: vec![ToolCall {
                    id: format!("attempt-{n}"),
                    name: "effect".into(),
                    arguments: json!({"alternative": n}),
                }],
                ..Default::default()
            }
        } else {
            ModelResponse {
                output: "alternative plan".into(),
                ..Default::default()
            }
        })
    }
}
#[tokio::test]
async fn typed_network_failure_with_validation_text_is_not_malformed_model_output() {
    let calls = Arc::new(AtomicUsize::new(0));
    let runtime = agent(
        Arc::new(NetworkRecovery(calls.clone())),
        vec![ToolEntry::typed(NetworkCollision)],
        Arc::new(
            RepeatStage::new(RepeatConfig {
                max_consecutive_malformed: Some(3),
                ..Default::default()
            })
            .unwrap(),
        ),
        Boundary::AfterTool,
    )
    .with_checkpointer(Arc::new(InMemoryCheckpointer::default()));
    let RunOutcome::Completed { output, state } = runtime
        .invoke(RunInput::new("go"), context())
        .await
        .unwrap()
    else {
        panic!("transport diagnostic was mistaken for model syntax")
    };
    assert_eq!(output, "alternative plan");
    assert_eq!(calls.load(Ordering::SeqCst), 5);
    assert_eq!(state.recipe_progress.stall_cause(), None);
    assert_eq!(
        state
            .messages
            .iter()
            .filter(|msg| matches!(
                msg, Message::Tool { content, is_error: true, .. }
                    if content["phase"] == "dispatch" && content["kind"] == "network_error"
            ))
            .count(),
        4
    );
}
