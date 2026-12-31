use super::*;
use crate::{
    RunInput, RunOutcome, Settings,
    policy::{ToolAllowList, ToolRulesFactory},
    registry::{ModuleFactory, ModuleInstance},
};
use nofy_tool::runtime::{ToolDispatch, ToolStream, TypedToolOutput};
use nofy_tool::types::ToolDefinition;

#[derive(Default)]
struct Effects {
    count: AtomicUsize,
    entered: Notify,
    release: Notify,
    unfinished: Notify,
}
struct Primitive(Arc<Effects>);
#[async_trait::async_trait]
impl ToolDispatch for Primitive {
    async fn call(
        &self,
        id: nofy_tool::protocol::ToolId,
        args: Value,
        _: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        self.0.count.fetch_add(1, Ordering::SeqCst);
        self.0.entered.notify_one();
        let command = args["argv"][0].as_str().unwrap();
        if command == "block" {
            self.0.release.notified().await;
        } else if command == "uncertain" {
            self.0.unfinished.notify_one();
            std::future::pending::<()>().await;
        }
        nofy_tool::runtime::terminal_only(Ok(TypedToolOutput::from_value(
            id,
            json!({"ok":false,"error":{"code":"exit_nonzero","result":{"exit_code":7,"argv":args["argv"]}}}),
        )))
    }
}
struct Independent(Arc<Effects>);
#[async_trait::async_trait]
impl ToolDispatch for Independent {
    async fn call(
        &self,
        id: nofy_tool::protocol::ToolId,
        _: Value,
        _: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        tokio::time::timeout(std::time::Duration::from_secs(3), self.0.entered.notified())
            .await
            .unwrap();
        // The attached primitive cannot exit until this independent foreground
        // operation begins. A synchronous fake background path deadlocks here.
        self.0.release.notify_one();
        nofy_tool::runtime::terminal_only(Ok(TypedToolOutput::from_value(id, json!("independent"))))
    }
}
struct Script {
    calls: Vec<ToolCall>,
    results: Arc<Mutex<BTreeMap<String, Value>>>,
    pause_after_spawn: Option<(Arc<Notify>, AtomicBool)>,
}
#[async_trait::async_trait]
impl Model for Script {
    async fn complete(
        &self,
        request: ModelRequest,
        _: &RunContext,
    ) -> Result<ModelResponse, Error> {
        let responses: Vec<_> = request
            .messages
            .iter()
            .filter_map(|m| match m {
                Message::Tool {
                    call_id, content, ..
                } => Some((call_id, content)),
                _ => None,
            })
            .collect();
        for (id, value) in &responses {
            self.results
                .lock()
                .unwrap()
                .insert((*id).clone(), (*value).clone());
        }
        if responses.len() == 1
            && let Some((notify, already_paused)) = &self.pause_after_spawn
            && !already_paused.swap(true, Ordering::SeqCst)
        {
            notify.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(if let Some(call) = self.calls.get(responses.len()) {
            ModelResponse {
                tool_calls: vec![call.clone()],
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
fn call(id: &str, name: &str, args: Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: args,
    }
}
fn start(id: &str, task: &str, tool: &str, argv: &str) -> ToolCall {
    call(
        id,
        "agent_tasks",
        json!({"action":"spawn","task_id":task,"tool":tool,"arguments":{"argv":[argv]}}),
    )
}
fn wait(id: &str, task: &str) -> ToolCall {
    call(
        id,
        "agent_tasks",
        json!({"action":"wait","task_id":task,"timeout_ms":5000}),
    )
}
fn parent(effects: Arc<Effects>, model: Script, enabled: bool) -> crate::Agent {
    let mut tools = ToolCatalog::new();
    for name in ["run_command", "denied_static"] {
        tools.insert(ToolEntry{
            definition:ToolDefinition::function(name,Some("non-resumable process fixture"),json!({"type":"object","additionalProperties":false,"properties":{"argv":{"type":"array","minItems":1,"items":{"type":"string"}}},"required":["argv"]})),
            dispatch:Arc::new(Primitive(effects.clone()))
        }).unwrap();
    }
    tools
        .insert(ToolEntry {
            definition: ToolDefinition::function(
                "independent",
                None::<String>,
                json!({"type":"object"}),
            ),
            dispatch: Arc::new(Independent(effects)),
        })
        .unwrap();
    tools
        .insert(ToolEntry {
            definition: ToolDefinition::function(
                "agent_tasks",
                None::<String>,
                json!({"type":"object"}),
            ),
            dispatch: Arc::new(TestScopeTool),
        })
        .unwrap();
    let mut components = Components::default();
    components.models.insert("model".into(), Arc::new(model));
    components
        .prompts
        .insert("prompt".into(), Arc::new(StaticPrompt("test".into())));
    components.policies.insert(
        "scope".into(),
        Arc::new(ToolAllowList(
            ["run_command", "independent", "agent_tasks"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
        )),
    );
    let ModuleInstance::Policy(argv_policy) = ToolRulesFactory.build(
        &json!({"default":"allow","unknown_command":"deny","rules":[
            {"id":"deny-argv","action":"deny","tools":["run_command"],"category":"command","command":{"pointer":"/argv","prefixes":[["forbidden"]]}}
        ]}),
        &BTreeMap::new()
    ).unwrap() else { panic!("expected command policy") };
    components.policies.insert("argv".into(), argv_policy);
    components.tool_packs.insert("tools".into(), tools);
    AgentBuilder::new("parent")
        .model("model")
        .prompt("prompt")
        .tools("tools")
        .policy("scope")
        .policy("argv")
        .settings(Settings {
            attached_tool_programs: if enabled {
                vec!["run_command".into(), "denied_static".into()]
            } else {
                vec![]
            },
            ..Default::default()
        })
        .compile(&components)
        .unwrap()
        .with_checkpointer(Arc::new(InMemoryCheckpointer::default()))
}

#[tokio::test]
async fn opted_in_primitive_overlaps_foreground_uses_exact_result_and_keeps_scope() {
    let effects = Arc::new(Effects::default());
    let results = Arc::new(Mutex::new(BTreeMap::new()));
    let model = Script {
        calls: vec![
            start("start", "cmd", "run_command", "block"),
            call("independent", "independent", json!({})),
            wait("wait", "cmd"),
            start("duplicate", "cmd", "run_command", "block"),
            start("deny_argv", "bad", "run_command", "forbidden"),
            wait("bad_result", "bad"),
            call("direct", "run_command", json!({"argv":["direct"]})),
        ],
        results: results.clone(),
        pause_after_spawn: None,
    };
    let agent = parent(effects.clone(), model, true);
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        agent.invoke(RunInput::new("run"), RunContext::new("thread", "root")),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(result, RunOutcome::Completed { .. }), "{result:?}");
    let results = results.lock().unwrap();
    assert_eq!(results["start"]["value"]["status"], "running");
    assert_eq!(results["independent"]["value"], "independent");
    let settled = &results["wait"]["value"];
    assert_eq!(settled["status"], "completed", "{settled}");
    assert_eq!(settled["result"]["ok"], false);
    assert_eq!(settled["result"]["error"]["result"]["exit_code"], 7);
    assert_eq!(
        settled["result"]["error"]["result"]["argv"],
        json!(["block"])
    );
    assert_eq!(results["duplicate"]["value"]["status"], "completed");
    assert_eq!(results["bad_result"]["value"]["status"], "failed");
    assert!(
        results["bad_result"]
            .to_string()
            .contains("denied by permission rule deny-argv")
    );
    assert_eq!(
        results["direct"]["value"]["error"]["result"]["exit_code"],
        7
    );
    assert_eq!(effects.count.load(Ordering::SeqCst), 2);
}
#[tokio::test]
async fn old_unopted_and_scope_denied_primitives_are_not_attached_drivers() {
    for (enabled, target) in [(false, "run_command"), (true, "denied_static")] {
        let effects = Arc::new(Effects::default());
        let results = Arc::new(Mutex::new(BTreeMap::new()));
        let model = Script {
            calls: vec![start("start", "cmd", target, "other")],
            results,
            pause_after_spawn: None,
        };
        let agent = parent(effects.clone(), model, enabled);
        let error = agent
            .invoke(RunInput::new("run"), RunContext::new("thread", "root"))
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("not an authorized resumable driver"),
            "{error}"
        );
        assert_eq!(effects.count.load(Ordering::SeqCst), 0);
    }
}
#[tokio::test]
async fn interrupted_primitive_effect_remains_uncertain_and_is_not_dispatched_again() {
    let effects = Arc::new(Effects::default());
    let results = Arc::new(Mutex::new(BTreeMap::new()));
    let after_spawn = Arc::new(Notify::new());
    let agent = parent(
        effects.clone(),
        Script {
            calls: vec![
                start("start", "cmd", "run_command", "uncertain"),
                wait("wait", "cmd"),
            ],
            results: results.clone(),
            pause_after_spawn: Some((after_spawn.clone(), AtomicBool::new(false))),
        },
        true,
    );
    let context = RunContext::new("thread", "root");
    let execution = tokio::spawn({
        let agent = agent.clone();
        let context = context.clone();
        async move { agent.invoke(RunInput::new("run"), context).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        effects.unfinished.notified().await;
        after_spawn.notified().await;
    })
    .await
    .unwrap();
    execution.abort();
    assert!(execution.await.unwrap_err().is_cancelled());
    // Reopen the retained checkpoint; the pending physical call has no
    // committed receipt and is not resumable. Wait for the actual paused
    // result, never infer success merely from unchanged count.
    let reopened = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        agent.invoke(RunInput::resume(), context),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        matches!(reopened, RunOutcome::Paused { .. }),
        "{reopened:?}"
    );
    let results = results.lock().unwrap();
    let observed = &results["wait"]["value"];
    assert_eq!(observed["status"], "paused", "{observed}");
    assert!(
        observed.to_string().contains("uncertain_tool"),
        "{observed}"
    );
    assert_eq!(effects.count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn attached_primitive_cancellation_settles_child_not_parent() {
    let effects = Arc::new(Effects::default());
    let results = Arc::new(Mutex::new(BTreeMap::new()));
    let agent = parent(
        effects.clone(),
        Script {
            calls: vec![
                start("start", "cmd", "run_command", "uncertain"),
                call("independent", "independent", json!({})),
                call(
                    "cancel",
                    "agent_tasks",
                    json!({"action":"cancel","task_id":"cmd"}),
                ),
                wait("wait", "cmd"),
                call("direct", "run_command", json!({"argv":["direct"]})),
            ],
            results: results.clone(),
            pause_after_spawn: None,
        },
        true,
    );
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        agent.invoke(RunInput::new("run"), RunContext::new("thread", "root")),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        matches!(outcome, RunOutcome::Completed { .. }),
        "{outcome:?}"
    );
    let results = results.lock().unwrap();
    assert_eq!(results["wait"]["value"]["status"], "cancelled");
    assert_eq!(
        results["direct"]["value"]["error"]["result"]["exit_code"],
        7
    );
    assert_eq!(effects.count.load(Ordering::SeqCst), 2);
}
