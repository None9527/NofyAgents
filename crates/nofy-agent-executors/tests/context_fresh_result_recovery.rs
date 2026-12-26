#![cfg(feature = "rhai")]

use nofy_agent_executors::code::{ContextPolicyFactory, Trusted};
use nofy_agent_runtime::{
    durable::SqliteStore,
    governance::{
        BudgetLimits, BudgetScope, BudgetStore, GovernanceProfile, InstalledBudget,
        ModelRetryCommand,
    },
    model::{ModelFailure, ModelRequestBound},
    model_journal::ModelJournalBinding,
    registry::{ModuleFactory, ModuleInstance},
    *,
};
use nofy_tool::{
    protocol::ToolId,
    runtime::{ListToolsContext, Tool, ToolCallContext, ToolError},
    types::ToolDescription,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

struct Effect(Arc<AtomicUsize>);
impl Tool for Effect {
    type Args = Value;
    type Output = Value;
    fn id(&self) -> ToolId {
        ToolId::new("observe_revision").unwrap()
    }
    fn description(&self, _: &ListToolsContext) -> ToolDescription {
        let mut d = ToolDescription::new("observe_revision", "Observe one current revision");
        d.arguments_schema = Some(json!({"type":"object"}));
        d
    }
    async fn run(&self, _: ToolCallContext, _: Value) -> Result<Value, ToolError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"authority":"verified", "revision":2,
            "key":["tenant","customer_id"],
            "proof":"ONLY-SUPERSEDING-REVISION-2",
            "large_audit_context":"routine audit data ".repeat(450)}))
    }
}

#[derive(Default)]
struct Probe {
    calls: AtomicUsize,
    summaries: AtomicUsize,
}
#[async_trait::async_trait]
impl Model for Probe {
    async fn request_bound(
        &self,
        _: &ModelRequest,
        _: &RunContext,
    ) -> Result<ModelRequestBound, Error> {
        Ok(ModelRequestBound {
            max_calls: 1,
            max_input_tokens: Some(16_384),
            max_output_tokens: Some(1024),
        })
    }
    async fn complete(
        &self,
        request: ModelRequest,
        _: &RunContext,
    ) -> Result<ModelResponse, Error> {
        if request.tools.is_empty() {
            self.summaries.fetch_add(1, Ordering::SeqCst);
            return Ok(ModelResponse {
                output: "non-authoritative short note".into(),
                ..Default::default()
            });
        }
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            return Ok(ModelResponse {
                tool_calls: vec![ToolCall {
                    id: "revision-observation".into(),
                    name: "observe_revision".into(),
                    arguments: json!({}),
                }],
                ..Default::default()
            });
        }
        let observation = request
            .messages
            .iter()
            .find_map(|message| match message {
                Message::Tool {
                    call_id,
                    content,
                    is_error: false,
                } if call_id == "revision-observation" => Some(content),
                _ => None,
            })
            .expect("fresh tool receipt must survive before next successful primary response");
        assert!(
            observation
                .to_string()
                .contains("ONLY-SUPERSEDING-REVISION-2"),
            "must not replace unseen evidence with a working note"
        );
        assert!(observation.to_string().contains("customer_id"));
        assert!(observation.to_string().contains("tenant"));
        if call == 1 {
            // Definite provider rejection: this attempt did not consume the
            // observation successfully and must be explicitly retried.
            return Err(ModelFailure {
                category: "provider".into(),
                message: "fixture rejected before successful admission".into(),
                status: Some(503),
                retryable: false,
                retry_after_ms: None,
                code: None,
                details: Value::Null,
            }
            .into());
        }
        assert_eq!(call, 2);
        Ok(ModelResponse {
            output: "verified revision 2: tenant,customer_id".into(),
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn fresh_superseding_result_is_not_compacted_on_admission_failure_or_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("fresh-result.sqlite");
    let store = Arc::new(SqliteStore::open(&path).unwrap());
    let probe = Arc::new(Probe::default());
    let effects = Arc::new(AtomicUsize::new(0));
    let profile = Arc::new(
        GovernanceProfile::new(
            Arc::new(
                InstalledBudget::install(
                    store.clone(),
                    BudgetLimits {
                        max_model_calls: Some(8),
                        ..Default::default()
                    },
                    "fresh-evidence@1",
                    1,
                )
                .unwrap(),
            ),
            Default::default(),
            Default::default(),
        )
        .unwrap(),
    );
    let build = |store: Arc<SqliteStore>| {
        let mut components = Components::default();
        components.models.insert("model".into(), probe.clone());
        components
            .prompts
            .insert("prompt".into(), Arc::new(StaticPrompt("system".into())));
        let mut tools = ToolCatalog::new();
        tools
            .insert(ToolEntry::typed(Effect(effects.clone())))
            .unwrap();
        components.tool_packs.insert("tools".into(), tools);
        let source =
            include_str!("../../../modules/agent-foundation/context-compaction/compact.rhai");
        let ModuleInstance::ContextPolicy(policy) = ContextPolicyFactory::new(Arc::new(Trusted)).build(
            &json!({"source":source,"model":true,"active_projection":true,"indexed_projection":true,
                    "native_epoch_recording":true,"native_epoch_selection":true,
                    "parameters":{"mode":"tail_keep","context_window":16384,"threshold_percent":5,"keep_turns":1,"manual_prefix":"/compact","summary_prompt":"Preserve facts","model_settings":{}}}),
            &BTreeMap::from([("model".into(),ModuleInstance::Model(probe.clone()))])
        ).unwrap() else {panic!("actual indexed policy")};
        AgentBuilder::new("fresh-evidence")
            .model("model")
            .prompt("prompt")
            .tools("tools")
            .compile(&components)
            .unwrap()
            .with_context_policy("current-indexed-epoch", policy)
            .unwrap()
            .with_binding("journal", Arc::new(ModelJournalBinding))
            .with_checkpointer(store)
            .with_governance(profile.clone())
    };
    let agent = build(store.clone());
    assert!(matches!(
        agent
            .invoke(
                RunInput::new("Old hypothesis revision 1. Observe the latest verified key."),
                RunContext::new("fresh-thread", "fresh-run")
            )
            .await,
        Err(Error::ModelFailure(_))
    ));
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(probe.calls.load(Ordering::SeqCst), 2);
    assert_eq!(probe.summaries.load(Ordering::SeqCst), 0);
    let ticket = agent
        .model_retry_ticket("fresh-thread", "fresh-run")
        .await
        .unwrap()
        .unwrap();
    drop(agent);
    let reopened = build(Arc::new(SqliteStore::open(&path).unwrap()));
    let RunOutcome::Completed { output, state } = reopened
        .invoke(
            RunInput::retry_model(ModelRetryCommand {
                command_id: "retry-superseding-observation".into(),
                ticket,
            }),
            RunContext::new("fresh-thread", "fresh-run"),
        )
        .await
        .unwrap()
    else {
        panic!("retry should complete")
    };
    assert_eq!(output, "verified revision 2: tenant,customer_id");
    assert!(state.messages.iter().any(
        |m| matches!(m,Message::Tool {call_id,is_error:false,..} if call_id=="revision-observation")
    ));
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(probe.calls.load(Ordering::SeqCst), 3);
    assert_eq!(probe.summaries.load(Ordering::SeqCst), 0);
    let budget = store
        .inspect(&BudgetScope {
            root_run_id: "fresh-run".into(),
            identity: profile.identity().into(),
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(budget.used.tool_calls, 1);
    assert_eq!(budget.used.model_calls, 3);
    assert_eq!(budget.reserved.model_calls, 0);
}
