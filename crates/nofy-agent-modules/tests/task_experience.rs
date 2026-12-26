//! The same running Agent learns an evidence-backed conditional procedure,
//! resumes after a definite provider rejection, and uses that learned
//! procedure on a later subgoal without a separate memory writer or learner.
use nofy_agent_modules::task_experience::TaskExperienceFactory;
use nofy_agent_runtime::{
    durable::SqliteStore,
    governance::{
        BudgetLimits, BudgetScope, BudgetStore, GovernanceProfile, InstalledBudget,
        ModelRetryCommand,
    },
    model::{ModelFailure, ModelRequestBound},
    model_journal::ModelJournalBinding,
    registry::{ModuleFactory, ModuleInstance},
    task_evidence::TaskEvidenceBinding,
    *,
};
use nofy_tool::{
    protocol::ToolId,
    runtime::{ContentBlock, ListToolsContext, Tool, ToolCallContext, ToolError, ToolOutput},
    types::ToolDescription,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

#[derive(Serialize)]
struct Observation {
    revision: u32,
    key: String,
    hidden: String,
}
impl ToolOutput for Observation {
    fn model_output(&self) -> Vec<ContentBlock> {
        vec![ContentBlock::Text {
            text: json!({"revision":self.revision,"verified_key":self.key}).to_string(),
        }]
    }
}
struct Observe(Arc<AtomicUsize>);
impl Tool for Observe {
    type Args = Value;
    type Output = Observation;
    fn id(&self) -> ToolId {
        ToolId::new("observe_rule").unwrap()
    }
    fn description(&self, _: &ListToolsContext) -> ToolDescription {
        let mut d = ToolDescription::new("observe_rule", "return an externally verified task rule");
        d.arguments_schema = Some(
            json!({"type":"object","properties":{"revision":{"type":"integer","enum":[2,3]}},"required":["revision"],"additionalProperties":false}),
        );
        d
    }
    async fn run(&self, _: ToolCallContext, args: Value) -> Result<Observation, ToolError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        let revision = args["revision"].as_u64().unwrap() as u32;
        Ok(Observation {
            revision,
            key: if revision == 2 {
                "tenant,customer_id"
            } else {
                "tenant,customer_id,region"
            }
            .into(),
            hidden: "PRIVATE-TYPED-ONLY".into(),
        })
    }
}
struct Apply(Arc<AtomicUsize>);
impl Tool for Apply {
    type Args = Value;
    type Output = Value;
    fn id(&self) -> ToolId {
        ToolId::new("apply_rule").unwrap()
    }
    fn description(&self, _: &ListToolsContext) -> ToolDescription {
        let mut d = ToolDescription::new("apply_rule", "independently verify applying the rule");
        d.arguments_schema = Some(
            json!({"type":"object","properties":{"revision":{"type":"integer"},"key":{"type":"string"}},"required":["revision","key"],"additionalProperties":false}),
        );
        d
    }
    async fn run(&self, _: ToolCallContext, args: Value) -> Result<Value, ToolError> {
        let revision = args["revision"].as_u64().unwrap();
        let expected = if revision == 2 {
            "tenant,customer_id"
        } else {
            "tenant,customer_id,region"
        };
        assert_eq!(args["key"], expected);
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"verified":true,"revision":revision}))
    }
}
#[derive(Default)]
struct Probe {
    failed: AtomicBool,
    calls: AtomicUsize,
}
fn result<'a>(request: &'a ModelRequest, id: &str) -> Option<(&'a Value, bool)> {
    request.messages.iter().rev().find_map(|m| match m {
        Message::Tool {
            call_id,
            content,
            is_error,
        } if call_id == id => Some((content, *is_error)),
        _ => None,
    })
}
fn output(request: &ModelRequest, id: &str) -> Option<Value> {
    result(request, id).map(|(v, error)| {
        assert!(!error, "{id} unexpected error {v}");
        v["value"].clone()
    })
}
fn call(id: &str, name: &str, args: Value) -> ModelResponse {
    ModelResponse {
        tool_calls: vec![ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: args,
        }],
        ..Default::default()
    }
}
fn native(action: Value, id: &str) -> ModelResponse {
    call(id, "task_experience", action)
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
            max_input_tokens: Some(32768),
            max_output_tokens: Some(1024),
        })
    }
    async fn complete(&self, q: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let advertised = q.tools.iter().any(|t| t.function.name == "task_experience");
        if q.messages
            .iter()
            .any(|m| matches!(m,Message::User{content} if content=="new isolated task"))
        {
            assert!(
                !advertised,
                "task authority must not inherit access to earlier task-local proof"
            );
            return Ok(ModelResponse {
                output: "new task isolated".into(),
                ..Default::default()
            });
        }
        if result(&q, "observe-2").is_none() {
            assert!(!advertised);
            return Ok(call("observe-2", "observe_rule", json!({"revision":2})));
        }
        assert!(advertised);
        if result(&q, "list-2").is_none() {
            return Ok(native(json!({"action":"evidence"}), "list-2"));
        }
        let evidence = output(&q, "list-2").unwrap()["items"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        if result(&q, "read-2").is_none() {
            return Ok(native(
                json!({"action":"read","evidence_id":evidence}),
                "read-2",
            ));
        }
        let raw = output(&q, "read-2").unwrap().to_string();
        assert!(raw.contains("tenant,customer_id") && !raw.contains("PRIVATE-TYPED-ONLY"));
        if result(&q, "invalid-proposal").is_none() {
            return Ok(native(
                json!({"action":"propose","lesson":"unproven","applies_when":"later","evidence_ids":["0".repeat(64)]}),
                "invalid-proposal",
            ));
        }
        assert!(result(&q, "invalid-proposal").unwrap().1);
        if result(&q, "proposal-2").is_none() {
            return Ok(native(
                json!({"action":"propose","lesson":"tenant,customer_id","applies_when":"revision 2 join","evidence_ids":[evidence]}),
                "proposal-2",
            ));
        }
        let proposal = output(&q, "proposal-2").unwrap()["proposal"].clone();
        assert_eq!(proposal["authority"], "model_proposal");
        if !self.failed.swap(true, Ordering::SeqCst) {
            return Err(ModelFailure {
                category: "provider".into(),
                message: "fixture definite rejection".into(),
                status: Some(503),
                retryable: false,
                retry_after_ms: None,
                code: None,
                details: Value::Null,
            }
            .into());
        }
        if result(&q, "lessons-2").is_none() {
            return Ok(native(json!({"action":"lessons"}), "lessons-2"));
        }
        let lesson = output(&q, "lessons-2").unwrap()["items"][0].clone();
        assert_eq!(lesson["id"], proposal["id"]);
        if result(&q, "apply-2").is_none() {
            return Ok(call(
                "apply-2",
                "apply_rule",
                json!({"revision":2,"key":lesson["lesson"]}),
            ));
        }
        if result(&q, "observe-3").is_none() {
            return Ok(call("observe-3", "observe_rule", json!({"revision":3})));
        }
        if result(&q, "list-3").is_none() {
            return Ok(native(json!({"action":"evidence"}), "list-3"));
        }
        let latest = output(&q, "list-3").unwrap()["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["call_id"] == "observe-3")
            .unwrap()["id"]
            .clone();
        if result(&q, "proposal-3").is_none() {
            return Ok(native(
                json!({"action":"propose","lesson":"tenant,customer_id,region","applies_when":"revision 3 join","evidence_ids":[latest],"supersedes":proposal["id"]}),
                "proposal-3",
            ));
        }
        if result(&q, "lessons-3").is_none() {
            return Ok(native(json!({"action":"lessons"}), "lessons-3"));
        }
        let newest = output(&q, "lessons-3").unwrap();
        assert_eq!(newest["count"], 1);
        let lesson = &newest["items"][0];
        assert_eq!(lesson["supersedes"], proposal["id"]);
        assert_ne!(lesson["id"], proposal["id"]);
        if result(&q, "apply-3").is_none() {
            return Ok(call(
                "apply-3",
                "apply_rule",
                json!({"revision":3,"key":lesson["lesson"]}),
            ));
        }
        Ok(ModelResponse {
            output: "verified two subgoals with latest working lesson".into(),
            ..Default::default()
        })
    }
}
#[tokio::test]
async fn same_task_proposes_reuses_and_supersedes_evidence_backed_working_lessons_after_reopen() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("task.sqlite");
    let store = Arc::new(SqliteStore::open(&path).unwrap());
    let model = Arc::new(Probe::default());
    let observations = Arc::new(AtomicUsize::new(0));
    let applications = Arc::new(AtomicUsize::new(0));
    let profile = Arc::new(
        GovernanceProfile::new(
            Arc::new(
                InstalledBudget::install(
                    store.clone(),
                    BudgetLimits {
                        max_model_calls: Some(32),
                        ..Default::default()
                    },
                    "task-experience@1",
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
        let ModuleInstance::ToolPack(mut tools) = TaskExperienceFactory
            .build(&json!({}), &BTreeMap::new())
            .unwrap()
        else {
            panic!("toolpack")
        };
        tools
            .insert(ToolEntry::typed(Observe(observations.clone())))
            .unwrap();
        tools
            .insert(ToolEntry::typed(Apply(applications.clone())))
            .unwrap();
        let mut c = Components::default();
        c.models.insert("model".into(), model.clone());
        c.prompts
            .insert("prompt".into(), Arc::new(StaticPrompt("system".into())));
        c.tool_packs.insert("tools".into(), tools);
        AgentBuilder::new("experience")
            .model("model")
            .prompt("prompt")
            .tools("tools")
            .compile(&c)
            .unwrap()
            .with_binding("task-evidence", Arc::new(TaskEvidenceBinding))
            .with_binding("journal", Arc::new(ModelJournalBinding))
            .with_governance(profile.clone())
            .with_checkpointer(store)
    };
    let agent = build(store.clone());
    assert!(matches!(
        agent
            .invoke(
                RunInput::new("complete two subgoals; rule can change"),
                RunContext::new("thread", "root")
            )
            .await,
        Err(Error::ModelFailure(_))
    ));
    assert_eq!(observations.load(Ordering::SeqCst), 1);
    assert_eq!(applications.load(Ordering::SeqCst), 0);
    let ticket = agent
        .model_retry_ticket("thread", "root")
        .await
        .unwrap()
        .unwrap();
    drop(agent);
    let agent = build(Arc::new(SqliteStore::open(&path).unwrap()));
    let RunOutcome::Completed { state, output } = agent
        .invoke(
            RunInput::retry_model(ModelRetryCommand {
                command_id: "retry".into(),
                ticket,
            }),
            RunContext::new("thread", "root"),
        )
        .await
        .unwrap()
    else {
        panic!("complete")
    };
    assert_eq!(output, "verified two subgoals with latest working lesson");
    assert_eq!(observations.load(Ordering::SeqCst), 2);
    assert_eq!(applications.load(Ordering::SeqCst), 2);
    assert_eq!(state.committed_tool_evidence.len(), 12);
    assert_eq!(model.calls.load(Ordering::SeqCst), 14);
    let budget = store
        .inspect(&BudgetScope {
            root_run_id: "root".into(),
            identity: profile.identity().into(),
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(budget.used.tool_calls, 12);
    assert_eq!(budget.used.model_calls, 14);
    assert_eq!(budget.reserved.tool_calls, 0);
    assert_eq!(budget.reserved.model_calls, 0);
    let RunOutcome::Completed { state, .. } = agent
        .invoke(
            RunInput::new("new isolated task"),
            RunContext::new("thread", "other"),
        )
        .await
        .unwrap()
    else {
        panic!("new task")
    };
    assert!(state.committed_tool_evidence.is_empty());
    assert_eq!(applications.load(Ordering::SeqCst), 2);
}
