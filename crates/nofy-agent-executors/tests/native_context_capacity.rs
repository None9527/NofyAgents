//! Versioned native context planning must not turn a local estimator into
//! a model-provider admission limit. Runs with or without Rhai.
use nofy_agent_executors::code::{ContextPolicyFactory, Trusted};
use nofy_agent_runtime::{context_policy::ContextPolicy, registry::*, *};
use serde_json::json;
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

struct Endpoint {
    expected: String,
    calls: Arc<AtomicUsize>,
    reject: bool,
}
#[async_trait::async_trait]
impl Model for Endpoint {
    async fn complete(
        &self,
        request: ModelRequest,
        _: &RunContext,
    ) -> Result<ModelResponse, Error> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert!(request.messages.iter().any(
            |message| matches!(message, Message::User { content } if content == &self.expected)
        ));
        if self.reject {
            return Err(model::ModelFailure {
                category: "context_length".into(),
                message: "actual provider capacity exceeded".into(),
                status: Some(400),
                retryable: false,
                retry_after_ms: None,
                code: None,
                details: json!({}),
            }
            .into());
        }
        Ok(ModelResponse {
            output: "complete".into(),
            ..Default::default()
        })
    }
}

fn policy(version: &str) -> Arc<dyn ContextPolicy> {
    let config = json!({
        "native_policy": version,
        "active_projection": true, "indexed_projection": true,
        "parameters": { "context_window": 512, "threshold_percent": 75,
            "keep_turns": 2, "summary_prompt": "Summarize", "model_settings": {} }
    });
    let ModuleInstance::ContextPolicy(policy) = ContextPolicyFactory::new(Arc::new(Trusted))
        .build(&config, &BTreeMap::new())
        .unwrap()
    else {
        panic!("context policy")
    };
    policy
}

#[tokio::test]
async fn native_v2_planning_target_does_not_refuse_exact_input_before_provider() {
    let prompt = "retain original evidence ".repeat(4096);
    for (version, reject) in [
        ("indexed_compaction_v1", false),
        ("indexed_compaction_v2", false),
        ("indexed_compaction_v2", true),
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut components = Components::default();
        components.models.insert(
            "route".into(),
            Arc::new(Endpoint {
                expected: prompt.clone(),
                calls: calls.clone(),
                reject,
            }),
        );
        components
            .prompts
            .insert("prompt".into(), Arc::new(StaticPrompt("sys".into())));
        let agent = AgentBuilder::new("capacity-test")
            .model("route")
            .prompt("prompt")
            .compile(&components)
            .unwrap()
            .with_context_policy(version, policy(version))
            .unwrap();
        let result = agent
            .invoke(RunInput::new(&prompt), RunContext::new("t", "r"))
            .await;
        if version.ends_with("v1") {
            assert!(
                matches!(result, Ok(RunOutcome::Paused {reason, ..}) if reason["kind"]=="context_estimate_exceeded")
            );
            assert_eq!(calls.load(Ordering::SeqCst), 0);
        } else {
            if reject {
                assert!(
                    matches!(result, Err(Error::ModelFailure(failure)) if failure.category == "context_length" && failure.status == Some(400))
                );
            } else {
                assert!(
                    matches!(result, Ok(RunOutcome::Completed {output, ..}) if output == "complete")
                );
            }
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
    }
}
