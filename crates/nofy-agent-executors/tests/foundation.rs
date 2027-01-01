#![cfg(feature = "rhai")]
use nofy_agent_executors::code::{ContextPolicyFactory, Trusted};
use nofy_agent_runtime::{
    Error, Message, Model, ModelRequest, ModelResponse, RunContext, RunState, registry::*,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path, sync::Arc};
/// A negative capability: planning must not invoke any sampling at all.
struct NoSampling;
fn indexed_config(mut config: Value) -> Value {
    if std::env::var_os("NOFY_TEST_NATIVE_INDEXED").is_some() {
        config.as_object_mut().unwrap().remove("source");
        config["native_policy"] = json!("indexed_compaction_v1");
    }
    config
}

#[tokio::test]
async fn manual_compaction_prefix_plans_once_even_below_pressure_threshold() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../modules/agent-foundation/context-compaction");
    let source = std::fs::read_to_string(root.join("compact.rhai")).unwrap();
    let parameters = json!({"mode":"tail_keep","context_window":262144,"threshold_percent":75,"keep_turns":2,"manual_prefix":"/compact","summary_prompt":"Summarize facts","model_settings":{}});
    let ModuleInstance::ContextPolicy(policy) = ContextPolicyFactory::new(Arc::new(Trusted))
        .build(
            &json!({"source":source,"model":true,"parameters":parameters}),
            &BTreeMap::from([("model".into(), ModuleInstance::Model(Arc::new(NoSampling)))]),
        )
        .unwrap()
    else {
        panic!("policy")
    };
    let mut state = RunState {
        messages: vec![
            Message::System {
                content: "system".into(),
            },
            Message::User {
                content: "prior".into(),
            },
            Message::Assistant {
                content: "prior answer".into(),
                tool_calls: vec![],
            },
            Message::User {
                content: "/compact now".into(),
            },
        ],
        ..RunState::default()
    };
    state.hook_progress.input_start_index = Some(3);
    let context = RunContext::new("thread", "run");
    let plan = policy.plan(&state, &context).await.unwrap().unwrap();
    assert_eq!(plan["manual"], true);
    assert_eq!(plan["keep"], 3);
    state.messages.remove(2);
    state.hook_progress.input_start_index = Some(2);
    assert!(policy.plan(&state, &context).await.unwrap().is_none());
}
#[async_trait::async_trait]
impl Model for NoSampling {
    async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
        Err(Error::Composition("planning attempted to sample".into()))
    }
}
#[tokio::test]
async fn external_compaction_policy_plans_without_sampling_and_requires_persistent_receipts() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../modules/agent-foundation/context-compaction");
    let source = std::fs::read_to_string(root.join("compact.rhai")).unwrap();
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(root.join("module.json")).unwrap()).unwrap();
    let mut parameters = serde_json::Map::new();
    for (key, property) in manifest["parameters_schema"]["properties"]
        .as_object()
        .unwrap()
    {
        if let Some(value) = property.get("default") {
            parameters.insert(key.clone(), value.clone());
        }
    }
    parameters.insert("context_window".into(), json!(256));
    parameters.insert("keep_turns".into(), json!(1));
    let factory = ContextPolicyFactory::new(Arc::new(Trusted));
    let ModuleInstance::ContextPolicy(policy) = factory
        .build(
            &json!({"source":source,"model":true,"parameters":parameters}),
            &BTreeMap::from([("model".into(), ModuleInstance::Model(Arc::new(NoSampling)))]),
        )
        .unwrap()
    else {
        panic!("context policy")
    };
    let mut state = RunState::default();
    state.messages.push(Message::System {
        content: "protected system".into(),
    });
    for _ in 0..4 {
        state.messages.push(Message::User {
            content: "prior evidence ".repeat(100),
        });
        state.messages.push(Message::Assistant {
            content: "prior answer".into(),
            tool_calls: vec![],
        });
    }
    state.hook_progress.input_start_index = Some(state.messages.len());
    state.messages.push(Message::User {
        content: "current instruction".into(),
    });
    let context = nofy_agent_runtime::governance::operation_context(
        &RunContext::new("context-thread", "context-run"),
        "prepared-context-operation",
    );
    let proposal = policy.plan(&state, &context).await.unwrap().unwrap();
    assert!(proposal["keep"].as_u64().unwrap() > 1);
    assert!(
        proposal["keep"].as_u64().unwrap() < state.hook_progress.input_start_index.unwrap() as u64
    );
    let error = policy
        .apply(&state, &proposal, &context)
        .await
        .err()
        .expect("missing receipts");
    assert!(
        error.to_string().contains("persistent model receipts"),
        "{error}"
    );
    let mut small = RunState {
        messages: vec![
            Message::System {
                content: "system".into(),
            },
            Message::User {
                content: "current".into(),
            },
        ],
        ..RunState::default()
    };
    small.hook_progress.input_start_index = Some(1);
    assert!(policy.plan(&small, &context).await.unwrap().is_none());
}

#[test]
fn context_compaction_default_model_settings_provides_reasoning_headroom() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../modules/agent-foundation/context-compaction");
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(root.join("module.json")).unwrap()).unwrap();
    let default_settings =
        &manifest["parameters_schema"]["properties"]["model_settings"]["default"];
    assert_eq!(default_settings["max_output_tokens"], json!(4096));
    assert_eq!(default_settings["stream"], json!(true));
}

#[tokio::test]
async fn context_compaction_forwards_configured_model_settings_on_sample() {
    use nofy_agent_runtime::{
        AgentBuilder, Components, InMemoryCheckpointer, RunInput, RunOutcome, StaticPrompt,
        model_journal::ModelJournalBinding,
    };

    struct RecordingModel(std::sync::Mutex<Vec<ModelRequest>>);
    #[async_trait::async_trait]
    impl Model for RecordingModel {
        async fn complete(
            &self,
            request: ModelRequest,
            _: &RunContext,
        ) -> Result<ModelResponse, Error> {
            let is_compaction = request.messages.last().is_some_and(|m| {
                matches!(m, Message::User { content } if content.contains("Summarize the preceding conversation"))
            });
            self.0.lock().unwrap().push(request);
            Ok(ModelResponse {
                output: if is_compaction {
                    "Concise summary.".into()
                } else {
                    "Detailed prior answer. ".repeat(40)
                },
                input_tokens: 10,
                output_tokens: 8,
                ..ModelResponse::default()
            })
        }
    }

    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../modules/agent-foundation/context-compaction");
    let source = std::fs::read_to_string(root.join("compact.rhai")).unwrap();
    let model = Arc::new(RecordingModel(std::sync::Mutex::new(Vec::new())));
    let parameters = json!({
        "mode": "tail_keep",
        "context_window": 262144,
        "threshold_percent": 75,
        "keep_turns": 2,
        "manual_prefix": "/compact",
        "summary_prompt": "Summarize facts",
        "model_settings": {
            "max_output_tokens": 8192,
            "reasoning_effort": "low",
            "stream": true
        }
    });
    let ModuleInstance::ContextPolicy(policy) = ContextPolicyFactory::new(Arc::new(Trusted))
        .build(
            &json!({"source": source, "model": true, "parameters": parameters}),
            &BTreeMap::from([("model".into(), ModuleInstance::Model(model.clone()))]),
        )
        .unwrap()
    else {
        panic!("policy")
    };

    let mut components = Components::default();
    components.models.insert("model".into(), model.clone());
    components
        .prompts
        .insert("prompt".into(), Arc::new(StaticPrompt("system".into())));
    let agent = AgentBuilder::new("compact-test")
        .model("model")
        .prompt("prompt")
        .compile(&components)
        .unwrap()
        .with_context_policy("compact", policy)
        .unwrap()
        .with_binding("journal", Arc::new(ModelJournalBinding))
        .with_checkpointer(Arc::new(InMemoryCheckpointer::default()));

    let turn1 = agent
        .invoke(
            RunInput::new("prior work ".repeat(40)),
            RunContext::new("compact-thread", "run-1"),
        )
        .await
        .unwrap();
    assert!(matches!(turn1, RunOutcome::Completed { .. }));

    let turn2 = agent
        .invoke(
            RunInput::new("/compact keep invariants"),
            RunContext::new("compact-thread", "run-2"),
        )
        .await
        .unwrap();
    let RunOutcome::Completed { state, .. } = turn2 else {
        panic!("expected completed run after compaction");
    };
    assert!(
        matches!(&state.messages[1], Message::Assistant { content, .. } if content.contains("[Compacted history]\nConcise summary."))
    );
    let captured = model.0.lock().unwrap();
    let compaction_req = captured
        .iter()
        .find(|r| {
            r.messages.last().is_some_and(|m| {
                matches!(m, Message::User { content } if content.contains("Summarize the preceding conversation"))
            })
        })
        .expect("compaction model request recorded");
    assert_eq!(
        compaction_req.settings,
        json!({"max_output_tokens": 8192, "reasoning_effort": "low", "stream": true})
    );
}

#[tokio::test]
async fn compaction_skips_recompacting_sole_compacted_prefix_and_retains_original_if_not_smaller() {
    use nofy_agent_runtime::{
        AgentBuilder, Components, InMemoryCheckpointer, RunInput, RunOutcome, StaticPrompt,
        model_journal::ModelJournalBinding,
    };

    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../modules/agent-foundation/context-compaction");
    let source = std::fs::read_to_string(root.join("compact.rhai")).unwrap();
    let parameters = json!({
        "mode": "tail_keep",
        "context_window": 256,
        "threshold_percent": 50,
        "keep_turns": 1,
        "manual_prefix": "/compact",
        "summary_prompt": "Summarize facts",
        "model_settings": {"max_output_tokens": 4096, "stream": true}
    });
    let ModuleInstance::ContextPolicy(policy) = ContextPolicyFactory::new(Arc::new(Trusted))
        .build(
            &json!({"source": source, "model": true, "parameters": parameters}),
            &BTreeMap::from([("model".into(), ModuleInstance::Model(Arc::new(NoSampling)))]),
        )
        .unwrap()
    else {
        panic!("policy")
    };

    // 1. When messages[1] is already `[Compacted history]` and keep_turns keeps Turn 2 (keep == 2),
    // planning must return None instead of infinitely re-compacting the sole compacted summary.
    let mut already_compacted = RunState {
        messages: vec![
            Message::System {
                content: "system".into(),
            },
            Message::Assistant {
                content: "[Compacted history]\nprior summary".into(),
                tool_calls: vec![],
            },
            Message::User {
                content: "large retained turn ".repeat(80),
            },
            Message::Assistant {
                content: "large retained answer ".repeat(80),
                tool_calls: vec![],
            },
            Message::User {
                content: "current turn".into(),
            },
        ],
        ..RunState::default()
    };
    already_compacted.hook_progress.input_start_index = Some(4);
    let ctx = RunContext::new("thread-skip", "run-skip");
    assert!(
        policy
            .plan(&already_compacted, &ctx)
            .await
            .unwrap()
            .is_none(),
        "must not re-compact a single already-compacted summary"
    );

    // Adding another turn pushes keep > 2 so compaction legitimately plans again.
    already_compacted.messages.push(Message::Assistant {
        content: "turn 3 answer".into(),
        tool_calls: vec![],
    });
    already_compacted.messages.push(Message::User {
        content: "turn 4".into(),
    });
    already_compacted.hook_progress.input_start_index = Some(6);
    let plan = policy
        .plan(&already_compacted, &ctx)
        .await
        .unwrap()
        .expect("new uncompacted turn before keep_turns should trigger compaction");
    assert_eq!(plan["keep"], 4);

    // 2. When a summary is larger than the original history, compaction must retain original
    // history cleanly instead of crashing the run.
    struct VerboseSummaryModel;
    #[async_trait::async_trait]
    impl Model for VerboseSummaryModel {
        async fn complete(
            &self,
            request: ModelRequest,
            _: &RunContext,
        ) -> Result<ModelResponse, Error> {
            let is_compaction = request.messages.last().is_some_and(|m| {
                matches!(m, Message::User { content } if content.contains("Summarize the preceding conversation"))
            });
            Ok(ModelResponse {
                output: if is_compaction {
                    "Overly verbose summary ".repeat(40)
                } else {
                    "ok".into()
                },
                input_tokens: 5,
                output_tokens: 5,
                ..ModelResponse::default()
            })
        }
    }

    let verbose = Arc::new(VerboseSummaryModel);
    let ModuleInstance::ContextPolicy(verbose_policy) =
        ContextPolicyFactory::new(Arc::new(Trusted))
            .build(
                &json!({"source": source, "model": true, "parameters": parameters}),
                &BTreeMap::from([("model".into(), ModuleInstance::Model(verbose.clone()))]),
            )
            .unwrap()
    else {
        panic!("policy")
    };
    let mut components = Components::default();
    components.models.insert("model".into(), verbose);
    components
        .prompts
        .insert("prompt".into(), Arc::new(StaticPrompt("sys".into())));
    let agent = AgentBuilder::new("retain-test")
        .model("model")
        .prompt("prompt")
        .compile(&components)
        .unwrap()
        .with_context_policy("compact", verbose_policy)
        .unwrap()
        .with_binding("journal", Arc::new(ModelJournalBinding))
        .with_checkpointer(Arc::new(InMemoryCheckpointer::default()));

    let r1 = agent
        .invoke(RunInput::new("hi"), RunContext::new("retain-thread", "r1"))
        .await
        .unwrap();
    assert!(matches!(r1, RunOutcome::Completed { .. }));

    let r2 = agent
        .invoke(
            RunInput::new("/compact"),
            RunContext::new("retain-thread", "r2"),
        )
        .await
        .unwrap();
    let RunOutcome::Completed { state, output } = r2 else {
        panic!("non-reducing compaction must retain original history and complete the turn");
    };
    assert_eq!(output, "ok");
    assert!(
        matches!(&state.messages[1], Message::User { content } if content == "hi"),
        "original Turn 1 message must be retained when summary is not smaller"
    );
}

#[tokio::test]
async fn active_turn_compaction_keeps_raw_tool_receipts_and_bounds_model_view() {
    use nofy_agent_runtime::{
        AgentBuilder, Components, InMemoryCheckpointer, RunInput, RunOutcome, StaticPrompt,
        ToolCall, ToolCatalog, ToolEntry, model_journal::ModelJournalBinding,
    };
    use nofy_tool::runtime::{Tool, ToolCallContext, ToolError};
    use nofy_tool::types::ToolDescription;
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    const STEPS: usize = 120;
    struct Work(Arc<AtomicUsize>);
    impl Tool for Work {
        type Args = Value;
        type Output = Value;
        fn id(&self) -> nofy_tool::protocol::ToolId {
            nofy_tool::protocol::ToolId::new("work").unwrap()
        }
        fn description(&self, _: &nofy_tool::runtime::ListToolsContext) -> ToolDescription {
            let mut d = ToolDescription::new("work", "Record one verified result");
            d.arguments_schema = Some(json!({"type":"object"}));
            d
        }
        async fn run(&self, _: ToolCallContext, _: Value) -> Result<Value, ToolError> {
            let i = self.0.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"id":i,"proof":"observed rows and exact values ".repeat(22)}))
        }
    }
    #[derive(Default)]
    struct LongModel {
        main: AtomicUsize,
        summaries: AtomicUsize,
        requests: Mutex<Vec<ModelRequest>>,
    }
    #[async_trait::async_trait]
    impl Model for LongModel {
        async fn complete(
            &self,
            request: ModelRequest,
            _: &RunContext,
        ) -> Result<ModelResponse, Error> {
            if request.tools.is_empty() && request.messages.last().is_some_and(|m|matches!(m,Message::User{content} if content.contains("Closed execution groups"))) {
                self.summaries.fetch_add(1,Ordering::SeqCst);
                return Ok(ModelResponse{output:"Verified work completed; resume following the original goal.".into(),input_tokens:5,output_tokens:2,..Default::default()});
            }
            let i = self.main.fetch_add(1, Ordering::SeqCst);
            assert!(request.messages.iter().any(|m|matches!(m,Message::User{content} if content=="finish all work, retain this instruction")));
            self.requests.lock().unwrap().push(request);
            Ok(if i < STEPS {
                ModelResponse {
                    tool_calls: vec![ToolCall {
                        id: format!("work-{i}"),
                        name: "work".into(),
                        arguments: json!({}),
                    }],
                    ..Default::default()
                }
            } else {
                ModelResponse {
                    output: "done".into(),
                    ..Default::default()
                }
            })
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../modules/agent-foundation/context-compaction");
    let source = std::fs::read_to_string(root.join("compact.rhai")).unwrap();
    let model = Arc::new(LongModel::default());
    let parameters = json!({"mode":"tail_keep","context_window":8192,"threshold_percent":40,"keep_turns":2,"manual_prefix":"/compact","summary_prompt":"Summarize facts","model_settings":{}});
    let ModuleInstance::ContextPolicy(policy) = ContextPolicyFactory::new(Arc::new(Trusted))
        .build(
            &indexed_config(json!({"source":source,"model":true,"active_projection":true,"indexed_projection":true,"parameters":parameters,"max_input_bytes":65536,"max_output_bytes":65536})),
            &BTreeMap::from([("model".into(), ModuleInstance::Model(model.clone()))]),
        )
        .unwrap()
    else {
        panic!("policy")
    };
    let counter = Arc::new(AtomicUsize::new(0));
    let mut catalog = ToolCatalog::new();
    catalog
        .insert(ToolEntry::typed(Work(counter.clone())))
        .unwrap();
    let mut components = Components::default();
    components.models.insert("model".into(), model.clone());
    components
        .prompts
        .insert("prompt".into(), Arc::new(StaticPrompt("system".into())));
    components.tool_packs.insert("work".into(), catalog);
    let agent = AgentBuilder::new("long-test")
        .model("model")
        .prompt("prompt")
        .tools("work")
        .compile(&components)
        .unwrap()
        .with_context_policy("active-compact", policy)
        .unwrap()
        .with_binding("journal", Arc::new(ModelJournalBinding))
        .with_checkpointer(Arc::new(InMemoryCheckpointer::default()));
    let RunOutcome::Completed { state, .. } = agent
        .invoke(
            RunInput::new("finish all work, retain this instruction"),
            RunContext::new("long-thread", "long-run"),
        )
        .await
        .unwrap()
    else {
        panic!("completed")
    };
    assert_eq!(counter.load(Ordering::SeqCst), STEPS);
    assert_eq!(model.main.load(Ordering::SeqCst), STEPS + 1);
    assert!(model.summaries.load(Ordering::SeqCst) >= 2);
    assert!(state.context_progress.active_projections.len() >= 2);
    assert_eq!(
        state
            .messages
            .iter()
            .filter(|m| matches!(m, Message::Tool { .. }))
            .count(),
        STEPS
    );
    {
        let requests = model.requests.lock().unwrap();
        assert!(requests.iter().any(|r|r.messages.iter().any(|m|matches!(m,Message::Assistant{content,..} if content.contains("[Compacted active work]")))));
        assert!(
            serde_json::to_vec(&requests.last().unwrap().messages)
                .unwrap()
                .len()
                < serde_json::to_vec(&state.messages).unwrap().len()
        );
        assert!(
            serde_json::to_vec(&state.messages).unwrap().len() > 65_536,
            "raw audit must exceed the smaller pure-policy I/O bound"
        );
        assert!(requests.iter().all(|request| {
            nofy_agent_runtime::context_policy::estimate_model_request_text(request).unwrap()
                <= 8192
        }));
    }
    assert_eq!(state.output, "done");
    let previous_projection_count = state.context_progress.active_projections.len();
    let previous_digest = state.context_progress.active_projections[0]
        .source_digest
        .clone();
    let RunOutcome::Completed { state: next, .. } = agent
        .invoke(
            RunInput::new("follow-up correction: use the original evidence"),
            RunContext::new("long-thread", "long-run-2"),
        )
        .await
        .unwrap()
    else {
        panic!("next turn should not re-expand the raw transcript")
    };
    assert!(next.context_progress.active_projections.len() >= previous_projection_count);
    assert_eq!(
        next.context_progress.active_projections[0].source_digest,
        previous_digest
    );
    assert_eq!(counter.load(Ordering::SeqCst), STEPS);
    let captured = model.requests.lock().unwrap();
    let last = captured.last().unwrap();
    assert!(last.messages.iter().any(|m|matches!(m,Message::User{content} if content=="follow-up correction: use the original evidence")));
    assert!(
        last.messages.iter().any(
            |m| matches!(m,Message::Assistant{content,..} if content.contains(&previous_digest))
        )
    );
}

#[tokio::test]
async fn final_prepared_request_counts_dynamic_sources_and_pauses_before_model_admission() {
    use nofy_agent_runtime::{
        AgentBuilder, Components, InMemoryCheckpointer, RunInput, RunOutcome, StaticPrompt,
        memory::ContextSource,
    };
    struct LargeSource;
    #[async_trait::async_trait]
    impl ContextSource for LargeSource {
        async fn contribute(&self, _: &RunState, _: &RunContext) -> Result<Vec<Message>, Error> {
            Ok(vec![Message::User {
                content: "retrieved evidence ".repeat(400),
            }])
        }
    }
    let source = include_str!("../../../modules/agent-foundation/context-compaction/compact.rhai");
    let cfg = json!({"source":source,"active_projection":true,
        "parameters":{"mode":"tail_keep","context_window":512,"threshold_percent":75,"keep_turns":2,"manual_prefix":"/compact","summary_prompt":"Summarize facts","model_settings":{}}});
    let ModuleInstance::ContextPolicy(policy) = ContextPolicyFactory::new(Arc::new(Trusted))
        .build(&cfg, &BTreeMap::new())
        .unwrap()
    else {
        panic!("policy")
    };
    let mut components = Components::default();
    components
        .models
        .insert("model".into(), Arc::new(NoSampling));
    components
        .prompts
        .insert("prompt".into(), Arc::new(StaticPrompt("system".into())));
    components
        .context_sources
        .insert("large".into(), Arc::new(LargeSource));
    let agent = AgentBuilder::new("final-sizing")
        .model("model")
        .prompt("prompt")
        .context_source("large")
        .compile(&components)
        .unwrap()
        .with_context_policy("active-sizing", policy)
        .unwrap()
        .with_checkpointer(Arc::new(InMemoryCheckpointer::default()));
    let RunOutcome::Paused { reason, state } = agent
        .invoke(
            RunInput::new("short task"),
            RunContext::new("size-thread", "size-run"),
        )
        .await
        .unwrap()
    else {
        panic!("prepared request must pause before model call")
    };
    assert_eq!(reason["kind"], "context_estimate_exceeded");
    assert_eq!(reason["estimated"], true);
    assert!(reason["estimated_input_tokens"].as_u64().unwrap() > 512);
    assert_eq!(state.steps, 0);
    assert!(state.pending_model.is_none());
}

#[tokio::test]
async fn active_compaction_prioritizes_the_larger_closed_native_tool_source() {
    let source = include_str!("../../../modules/agent-foundation/context-compaction/compact.rhai");
    let cfg = indexed_config(
        json!({"source":source,"active_projection":true,"indexed_projection":true,
        "parameters":{"mode":"tail_keep","context_window":49152,"threshold_percent":45,"keep_turns":1,"manual_prefix":"/compact","summary_prompt":"Summarize facts","model_settings":{}}}),
    );
    let ModuleInstance::ContextPolicy(policy) = ContextPolicyFactory::new(Arc::new(Trusted))
        .build(&cfg, &BTreeMap::new())
        .unwrap()
    else {
        panic!("policy")
    };
    let state = RunState {
        messages: vec![
            Message::System {
                content: "protected".into(),
            },
            Message::User {
                content: "old source".into(),
            },
            Message::Opaque {
                provider: "openai.chat_completions/v1".into(),
                value: json!({"role":"assistant","content":"read small"}),
            },
            Message::Tool {
                call_id: "small".into(),
                content: json!("small authoritative source ".repeat(32)),
                is_error: false,
            },
            Message::User {
                content: "larger audit source".into(),
            },
            Message::Opaque {
                provider: "openai.chat_completions/v1".into(),
                value: json!({"role":"assistant","content":"read larger"}),
            },
            Message::Tool {
                call_id: "large".into(),
                content: json!("larger repeated audit source ".repeat(240)),
                is_error: false,
            },
            Message::User {
                content: "/compact retain exact facts".into(),
            },
        ],
        ..Default::default()
    };
    let mut state = state;
    state.hook_progress.input_start_index = Some(7);
    let context = RunContext::new("context-thread", "context-run");
    let plan = policy.plan(&state, &context).await.unwrap().unwrap();
    assert_eq!(
        plan["start"], 6,
        "must not let small first source block larger savings"
    );
    assert_eq!(plan["keep"], 7);
    assert_eq!(plan["tool_result"], true);
}

#[tokio::test]
async fn indexed_context_plans_hundreds_of_native_messages_with_tiny_pure_input_bound() {
    let source = include_str!("../../../modules/agent-foundation/context-compaction/compact.rhai");
    let cfg = indexed_config(
        json!({"source":source,"active_projection":true,"indexed_projection":true,
        "max_input_bytes":16384,"max_output_bytes":16384,"timeout_ms":1000,
        "parameters":{"mode":"tail_keep","context_window":49152,"threshold_percent":45,"keep_turns":1,"manual_prefix":"/compact","summary_prompt":"Summarize facts","model_settings":{}}}),
    );
    let ModuleInstance::ContextPolicy(policy) = ContextPolicyFactory::new(Arc::new(Trusted))
        .build(&cfg, &BTreeMap::new())
        .unwrap()
    else {
        panic!("policy")
    };
    let mut state = RunState::default();
    state.messages.push(Message::System {
        content: "system".into(),
    });
    for i in 0..100 {
        state.messages.push(Message::User {
            content: format!("verified input {i}"),
        });
        state.messages.push(Message::Opaque {
            provider: "openai.chat_completions/v1".into(),
            value: json!({"role":"assistant","content":"native reasoning ".repeat(100)}),
        });
        if i % 5 == 0 {
            state.messages.push(Message::Tool {
                call_id: format!("tool-{i}"),
                content: json!("audit detail ".repeat(if i == 90 { 650 } else { 200 })),
                is_error: false,
            });
        }
    }
    state.hook_progress.input_start_index = Some(state.messages.len());
    state.messages.push(Message::User {
        content: "/compact retain evidence".into(),
    });
    assert!(serde_json::to_vec(&state.messages).unwrap().len() > 180_000);
    let context = RunContext::new("large-native-thread", "large-native-run");
    let plan = policy.plan(&state, &context).await.unwrap().unwrap();
    let start = plan["start"].as_u64().unwrap() as usize;
    assert!(matches!(&state.messages[start],Message::Tool {call_id,..} if call_id == "tool-90"));
    assert_eq!(plan["keep"].as_u64(), Some(start as u64 + 1));
}

#[tokio::test]
async fn opted_in_native_exchange_provenance_survives_new_user_turn() {
    use nofy_agent_runtime::{
        AgentBuilder, CompletionInfo, Components, InMemoryCheckpointer, RunInput, RunOutcome,
        StaticPrompt, model_journal::ModelJournalBinding,
    };
    struct NativeModel;
    #[async_trait::async_trait]
    impl Model for NativeModel {
        async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
            Ok(ModelResponse {
                messages: vec![Message::Opaque {
                    provider: "openai.chat_completions/v1".into(),
                    value: json!({"role":"assistant","content":"visible result","reasoning_content":"private native"}),
                }],
                output: "visible result".into(),
                info: CompletionInfo {
                    stop_reason: Some("stop".into()),
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }
    let source = include_str!("../../../modules/agent-foundation/context-compaction/compact.rhai");
    let cfg = indexed_config(
        json!({"source":source,"active_projection":true,"indexed_projection":true,"native_epoch_recording":true,
        "parameters":{"mode":"tail_keep","context_window":49152,"threshold_percent":90,"keep_turns":1,"manual_prefix":"/compact","summary_prompt":"Summarize facts","model_settings":{}}}),
    );
    let ModuleInstance::ContextPolicy(policy) = ContextPolicyFactory::new(Arc::new(Trusted))
        .build(&cfg, &BTreeMap::new())
        .unwrap()
    else {
        panic!("policy")
    };
    let mut components = Components::default();
    components
        .models
        .insert("model".into(), Arc::new(NativeModel));
    components
        .prompts
        .insert("prompt".into(), Arc::new(StaticPrompt("system".into())));
    let agent = AgentBuilder::new("native-provenance")
        .model("model")
        .prompt("prompt")
        .compile(&components)
        .unwrap()
        .with_context_policy("native-provenance-policy", policy)
        .unwrap()
        .with_binding("journal", Arc::new(ModelJournalBinding))
        .with_checkpointer(Arc::new(InMemoryCheckpointer::default()));
    let RunOutcome::Completed { state: first, .. } = agent
        .invoke(
            RunInput::new("first goal"),
            RunContext::new("native-thread", "native-run-1"),
        )
        .await
        .unwrap()
    else {
        panic!("first complete")
    };
    assert_eq!(first.native_exchanges.len(), 1);
    let identity = first.native_exchanges[0].response_digest.clone();
    assert!(first.native_exchanges[0].closed(&first).unwrap().is_some());
    let RunOutcome::Completed { state: next, .. } = agent
        .invoke(
            RunInput::new("correct the goal"),
            RunContext::new("native-thread", "native-run-2"),
        )
        .await
        .unwrap()
    else {
        panic!("second complete")
    };
    assert_eq!(next.native_exchanges.len(), 2);
    assert_eq!(next.native_exchanges[0].response_digest, identity);
    assert_ne!(
        next.native_exchanges[0].operation_id,
        next.native_exchanges[1].operation_id
    );
    assert!(
        next.native_exchanges
            .iter()
            .all(|b| b.closed(&next).unwrap().is_some())
    );
}

#[tokio::test]
async fn historical_scope_planner_selects_whole_prior_turns_under_pressure_without_sampling() {
    let source = include_str!("../../../modules/agent-foundation/context-compaction/compact.rhai");
    let cfg = indexed_config(
        json!({"source":source,"active_projection":true,"indexed_projection":true,"historical_scopes":true,
        "parameters":{"mode":"tail_keep","context_window":16384,"threshold_percent":50,"keep_turns":2,"manual_prefix":"/compact","summary_prompt":"Select semantic structure","model_settings":{}}}),
    );
    let ModuleInstance::ContextPolicy(policy) = ContextPolicyFactory::new(Arc::new(Trusted))
        .build(&cfg, &BTreeMap::new())
        .unwrap()
    else {
        panic!("context policy")
    };
    let mut state = RunState {
        messages: vec![
            Message::System {
                content: "system".into(),
            },
            Message::User {
                content: "original goal".into(),
            },
            Message::Assistant {
                content: "previous task evidence ".repeat(80),
                tool_calls: vec![],
            },
            Message::User {
                content: "new correction".into(),
            },
            Message::Assistant {
                content: "corrected context ".repeat(70),
                tool_calls: vec![],
            },
            Message::User {
                content: "/compact current goal".into(),
            },
        ],
        ..Default::default()
    };
    state.hook_progress.input_start_index = Some(5);
    let plan = policy
        .plan(&state, &RunContext::new("scope-thread", "scope-run"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(plan["historical_scope"], true);
    assert_eq!(plan["start"], 1);
    assert_eq!(plan["keep"], 5);
    state.context_progress.manual_context_input = Some(5);
    assert!(
        policy
            .plan(&state, &RunContext::new("scope-thread", "scope-run"))
            .await
            .unwrap()
            .is_none(),
        "manual request must not force compaction again below pressure"
    );
}

#[tokio::test]
async fn native_optional_compact_unsolicited_local_call_retains_history_without_execution() {
    use nofy_agent_runtime::{
        AgentBuilder, Components, RunInput, RunOutcome, StaticPrompt, ToolCall, ToolCatalog,
        ToolEntry, durable::SqliteStore, events::RunEvent, model::ModelDispatch,
        model::physical::PhysicalObservation, model_journal::ModelJournalBinding,
    };
    use nofy_tool::runtime::{Tool, ToolCallContext, ToolError};
    use nofy_tool::types::ToolDescription;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct NeverExecute(Arc<AtomicUsize>);
    impl Tool for NeverExecute {
        type Args = Value;
        type Output = Value;
        fn id(&self) -> nofy_tool::protocol::ToolId {
            nofy_tool::protocol::ToolId::new("never_execute").unwrap()
        }
        fn description(&self, _: &nofy_tool::runtime::ListToolsContext) -> ToolDescription {
            let mut d = ToolDescription::new("never_execute", "must not be used by compaction");
            d.arguments_schema = Some(json!({"type":"object"}));
            d
        }
        async fn run(&self, _: ToolCallContext, _: Value) -> Result<Value, ToolError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(json!("unexpected execution"))
        }
    }

    #[derive(Default)]
    struct ModelProbe {
        main: AtomicUsize,
        compactions: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl Model for ModelProbe {
        fn tracks_dispatch(&self) -> bool {
            true
        }
        fn supports_deferred_accounting(&self) -> bool {
            true
        }
        fn supports_confirmed_length_discard(&self) -> bool {
            true
        }
        async fn complete(
            &self,
            request: ModelRequest,
            ctx: &RunContext,
        ) -> Result<ModelResponse, Error> {
            let dispatch = ctx.capabilities.get::<ModelDispatch>().unwrap();
            let sent = dispatch
                .before_physical_send("a".repeat(64), "b".repeat(64))
                .await?;
            sent.observe(PhysicalObservation::Usage {
                input_tokens: 7,
                output_tokens: 3,
            })
            .await?;
            if request.tools.is_empty() {
                self.compactions.fetch_add(1, Ordering::SeqCst);
                return Ok(ModelResponse {
                    output: "malformed summary should not be retained".into(),
                    tool_calls: vec![ToolCall {
                        id: "unsolicited-summary-call".into(),
                        name: "never_execute".into(),
                        arguments: json!({}),
                    }],
                    input_tokens: 7,
                    output_tokens: 3,
                    ..Default::default()
                });
            }
            let n = self.main.fetch_add(1, Ordering::SeqCst);
            if n > 0 {
                assert!(
                    request.messages.iter().any(|m| matches!(
                        m, Message::Assistant { content, tool_calls } if tool_calls.is_empty()
                            && content.contains("retained-original-proof")
                    )),
                    "original history must reach main after optional malformed compact"
                );
            }
            Ok(ModelResponse {
                output: if n == 0 {
                    "retained-original-proof ".repeat(150)
                } else {
                    "done".into()
                },
                input_tokens: 7,
                output_tokens: 3,
                ..Default::default()
            })
        }
    }

    let model = Arc::new(ModelProbe::default());
    let effects = Arc::new(AtomicUsize::new(0));
    let mut components = Components::default();
    components.models.insert("model".into(), model.clone());
    components
        .prompts
        .insert("prompt".into(), Arc::new(StaticPrompt("system".into())));
    let mut catalog = ToolCatalog::new();
    catalog
        .insert(ToolEntry::typed(NeverExecute(effects.clone())))
        .unwrap();
    components.tool_packs.insert("tools".into(), catalog);
    let ModuleInstance::ContextPolicy(policy) = ContextPolicyFactory::new(Arc::new(Trusted)).build(
        &json!({"native_policy":"indexed_compaction_v2","model":true,"active_projection":true,
            "indexed_projection":true,"historical_scopes":true,
            "parameters":{"mode":"tail_keep","context_window":262144,"threshold_percent":75,
                 "keep_turns":1,"manual_prefix":"/compact","summary_prompt":"Preserve facts","model_settings":{}}}),
        &BTreeMap::from([("model".into(),ModuleInstance::Model(model.clone()))])
    ).unwrap() else { panic!("native policy") };
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteStore::open(&dir.path().join("optional.sqlite")).unwrap());
    let runtime = AgentBuilder::new("compact-local-defect")
        .model("model")
        .prompt("prompt")
        .tools("tools")
        .compile(&components)
        .unwrap()
        .with_context_policy("compact-native", policy)
        .unwrap()
        .with_binding("journal", Arc::new(ModelJournalBinding))
        .with_checkpointer(store);
    assert!(matches!(
        runtime
            .invoke(
                RunInput::new("collect evidence"),
                RunContext::new("thread", "r1")
            )
            .await
            .unwrap(),
        RunOutcome::Completed { .. }
    ));
    let (tx, mut rx) = tokio::sync::mpsc::channel(128);
    let RunOutcome::Completed { output, state } = runtime
        .stream(
            RunInput::new("/compact follow through"),
            RunContext::new("thread", "r2"),
            tx,
        )
        .await
        .unwrap()
    else {
        panic!("optional semantic failure should preserve the original")
    };
    assert_eq!(output, "done");
    assert_eq!(model.main.load(Ordering::SeqCst), 2);
    assert_eq!(model.compactions.load(Ordering::SeqCst), 1);
    assert_eq!(effects.load(Ordering::SeqCst), 0);
    assert!(state.historical_context_scopes.is_empty());
    assert!(!state.messages.iter().any(
        |msg| matches!(msg, Message::Tool { call_id,.. } if call_id == "unsolicited-summary-call")
    ));
    let mut usage = vec![];
    while let Some(event) = rx.recv().await {
        if let RunEvent::ModelUsage {
            input_tokens,
            output_tokens,
            info,
        } = event
            && info.provider["purpose"] == "context_compaction"
        {
            assert_eq!(
                info.provider["diagnostic"]["reason"],
                "unsolicited_tool_calls"
            );
            assert_eq!(info.provider["diagnostic"]["retained_original"], true);
            usage.push((input_tokens, output_tokens));
        }
    }
    assert_eq!(usage, vec![(7, 3)]);
}
