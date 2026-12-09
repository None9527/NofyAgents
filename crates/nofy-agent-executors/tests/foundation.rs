#![cfg(feature = "rhai")]
use nofy_agent_executors::code::{ContextPolicyFactory, Trusted};
use nofy_agent_runtime::{
    Error, Message, Model, ModelRequest, ModelResponse, RunContext, RunState, registry::*,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path, sync::Arc};
/// A negative capability: planning must not invoke any sampling at all.
struct NoSampling;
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
