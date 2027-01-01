#![cfg(feature = "sqlite")]
use nofy_agent_runtime::{
    compile::*, durable::*, governance::*, mailbox::*, registry::*, supervisor::*, *,
};
use nofy_tool::runtime::{Tool, ToolCallContext};
use nofy_tool::types::ToolDescription;
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
use tokio::sync::Notify;

struct Effect(Arc<AtomicUsize>);
struct UnknownEffect {
    count: Arc<AtomicUsize>,
    started: Arc<Notify>,
}
impl Tool for UnknownEffect {
    type Args = Value;
    type Output = Value;
    fn id(&self) -> nofy_tool::protocol::ToolId {
        nofy_tool::protocol::ToolId::new("effect").unwrap()
    }
    fn description(&self, _: &nofy_tool::runtime::ListToolsContext) -> ToolDescription {
        ToolDescription::new("effect", "A dispatched effect without a receipt")
    }
    async fn run(
        &self,
        _: ToolCallContext,
        _: Value,
    ) -> Result<Value, nofy_tool::runtime::ToolError> {
        self.count.fetch_add(1, Ordering::SeqCst);
        self.started.notify_one();
        std::future::pending().await
    }
}
impl Tool for Effect {
    type Args = Value;
    type Output = Value;
    fn id(&self) -> nofy_tool::protocol::ToolId {
        nofy_tool::protocol::ToolId::new("effect").unwrap()
    }
    fn description(&self, _: &nofy_tool::runtime::ListToolsContext) -> ToolDescription {
        ToolDescription::new("effect", "Count the committed effect")
    }
    async fn run(
        &self,
        _: ToolCallContext,
        _: Value,
    ) -> Result<Value, nofy_tool::runtime::ToolError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"committed":true}))
    }
}
struct Leaf {
    seen: Arc<Mutex<Vec<ModelRequest>>>,
    started: Arc<Notify>,
    release: Arc<Notify>,
    wait: AtomicBool,
}
#[async_trait::async_trait]
impl Model for Leaf {
    async fn complete(
        &self,
        request: ModelRequest,
        _: &RunContext,
    ) -> Result<ModelResponse, Error> {
        let after = request
            .messages
            .iter()
            .any(|m| matches!(m, Message::Tool { .. }));
        self.seen.lock().unwrap().push(request);
        if !after {
            return Ok(ModelResponse {
                tool_calls: vec![ToolCall {
                    id: "effect-call".into(),
                    name: "effect".into(),
                    arguments: json!({}),
                }],
                ..Default::default()
            });
        }
        if self.wait.swap(false, Ordering::SeqCst) {
            self.started.notify_one();
            self.release.notified().await;
        }
        Ok(ModelResponse {
            output: "leaf done".into(),
            ..Default::default()
        })
    }
}
struct ApprovalGate(Arc<AtomicBool>);
#[async_trait::async_trait]
impl Policy for ApprovalGate {
    async fn admit(
        &self,
        call: &ToolCall,
        _: &RunState,
        _: &RunContext,
    ) -> Result<Admission, Error> {
        Ok(if call.name == "effect" && !self.0.load(Ordering::SeqCst) {
            Admission::Pause(json!({"approval":true}))
        } else {
            Admission::Allow
        })
    }
}
struct Parent {
    seen: Arc<AtomicUsize>,
    graph: bool,
    final_only: bool,
}
#[async_trait::async_trait]
impl Model for Parent {
    async fn complete(
        &self,
        request: ModelRequest,
        _: &RunContext,
    ) -> Result<ModelResponse, Error> {
        self.seen.fetch_add(1, Ordering::SeqCst);
        Ok(
            if self.final_only
                || request
                    .messages
                    .iter()
                    .any(|m| matches!(m, Message::Tool { .. }))
            {
                ModelResponse {
                    output: "parent done".into(),
                    ..Default::default()
                }
            } else {
                ModelResponse {
                    tool_calls: vec![ToolCall {
                        id: "child-call".into(),
                        name: "child".into(),
                        arguments: if self.graph {
                            json!({"input":"task"})
                        } else {
                            json!({"prompt":"task"})
                        },
                    }],
                    ..Default::default()
                }
            },
        )
    }
}
fn reference(id: &str) -> ModuleRef {
    ModuleRef::new(id, "1")
}
fn install(registry: &mut ModuleRegistry, id: &str, instance: ModuleInstance) {
    registry
        .register_factory(Arc::new(InstanceFactory::new(id, "1", instance)))
        .unwrap();
    registry
        .define(ModuleDefinition {
            reference: reference(id),
            factory: id.into(),
            config: json!({}),
            dependencies: Default::default(),
        })
        .unwrap();
}
struct Fixture {
    compiled: Arc<nofy_agent_runtime::program::CompiledProgram>,
    registry: ModuleRegistry,
    effects: Arc<AtomicUsize>,
    parents: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<ModelRequest>>>,
    started: Arc<Notify>,
    release: Arc<Notify>,
    approval: Arc<AtomicBool>,
    profile: Arc<GovernanceProfile>,
}
fn fixture(store: &SqliteStore, shape: &str, duration: Option<u64>) -> Fixture {
    let effects = Arc::new(AtomicUsize::new(0));
    let parents = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let approval = Arc::new(AtomicBool::new(shape != "approval"));
    let mut registry = ModuleRegistry::default();
    if shape == "approval" {
        install(
            &mut registry,
            "approval",
            ModuleInstance::Policy(Arc::new(ApprovalGate(approval.clone()))),
        );
        registry.require_policy(reference("approval"));
    }
    install(
        &mut registry,
        "leaf-model",
        ModuleInstance::Model(Arc::new(Leaf {
            seen: requests.clone(),
            started: started.clone(),
            release: release.clone(),
            wait: AtomicBool::new(true),
        })),
    );
    install(
        &mut registry,
        "prompt",
        ModuleInstance::Prompt(Arc::new(StaticPrompt("system".into()))),
    );
    let mut tools = ToolCatalog::new();
    tools
        .insert(if shape == "uncertain" {
            ToolEntry::typed(UnknownEffect {
                count: effects.clone(),
                started: started.clone(),
            })
        } else {
            ToolEntry::typed(Effect(effects.clone()))
        })
        .unwrap();
    install(&mut registry, "effects", ModuleInstance::ToolPack(tools));
    let profile = Arc::new(
        GovernanceProfile::new(
            Arc::new(
                InstalledBudget::install(
                    Arc::new(store.clone()),
                    BudgetLimits {
                        max_model_calls: Some(20),
                        max_tool_calls: Some(20),
                        max_child_calls: Some(20),
                        max_duration_ms: duration,
                        ..Default::default()
                    },
                    "root-budget",
                    1,
                )
                .unwrap(),
            ),
            BudgetLimits::default(),
            ModelRetryPolicy::default(),
        )
        .unwrap(),
    );
    install(
        &mut registry,
        "budget",
        ModuleInstance::Governance(profile.clone()),
    );
    install(
        &mut registry,
        "parent-model",
        ModuleInstance::Model(Arc::new(Parent {
            seen: parents.clone(),
            graph: matches!(shape, "graph" | "subflow"),
            final_only: shape == "hook",
        })),
    );
    let leaf=compile_agent(serde_json::from_value(json!({"name":"leaf","model":reference("leaf-model"),"prompt":reference("prompt"),"tool_packs":[reference("effects")]})).unwrap(),&registry).unwrap();
    let entry = if shape == "nested" {
        let mut pack = ToolCatalog::new();
        pack.insert(leaf.agent.as_tool("child", "Leaf")).unwrap();
        install(
            &mut registry,
            "middle-tools",
            ModuleInstance::ToolPack(pack),
        );
        let middle=compile_agent(serde_json::from_value(json!({"name":"middle","model":reference("parent-model"),"prompt":reference("prompt"),"tool_packs":[reference("middle-tools")]})).unwrap(),&registry).unwrap();
        Some(middle.agent.as_tool("child", "Middle"))
    } else if matches!(shape, "graph" | "subflow" | "hook") {
        #[cfg(feature = "workflow")]
        {
            use nofy_agent_runtime::workflow::{compile::*, modules::*};
            let body = json!({"reference":reference("body"),"input_schema":true,"output_schema":true,"nodes":[{"id":"work","input":{"from":"literal","value":"task"},"action":{"kind":"agent","agent":reference("leaf")}}],"output":{"from":"node","node":"work","pointer":"/output"}});
            let workflows = if shape == "subflow" {
                vec![
                    body,
                    json!({"reference":reference("main"),"input_schema":true,"output_schema":true,"nodes":[{"id":"inner","input":{"from":"input"},"action":{"kind":"subworkflow","workflow":reference("body")}}],"output":{"from":"node","node":"inner"}}),
                ]
            } else {
                vec![body]
            };
            let mut doc = json!({"entry":reference(if shape=="subflow" {"main"}else{"body"}),"host":{"name":"graph-host"},"agents":[{"reference":reference("leaf"),"definition":{"name":"leaf","model":reference("leaf-model"),"prompt":reference("prompt"),"tool_packs":[reference("effects")]}}],"workflows":workflows});
            if shape == "hook" {
                doc["workflows"][0]["output"] =
                    json!({"from":"literal","value":{"decision":"continue"}});
            }
            let graph = compile_workflow(serde_json::from_value(doc).unwrap(), &registry).unwrap();
            if shape == "hook" {
                registry
                    .register_factory(Arc::new(WorkflowHookFactory(
                        WorkflowLibrary::new(std::collections::BTreeMap::from([(
                            "hook@1".into(),
                            graph,
                        )]))
                        .unwrap(),
                    )))
                    .unwrap();
                registry
                    .register_factory(Arc::new(hooks::HookFactory::new(
                        hooks::EventCatalog::runtime(),
                    )))
                    .unwrap();
                registry
                    .define(ModuleDefinition {
                        reference: reference("handler"),
                        factory: "hook.workflow".into(),
                        config: json!({"workflow":"hook@1"}),
                        dependencies: Default::default(),
                    })
                    .unwrap();
                registry
                    .define(ModuleDefinition {
                        reference: reference("hook"),
                        factory: "hook.subscription".into(),
                        config: json!({"event":"before_model","timeout_ms":60000}),
                        dependencies: std::collections::BTreeMap::from([(
                            "handler".into(),
                            reference("handler"),
                        )]),
                    })
                    .unwrap();
                None
            } else {
                Some(graph.as_tool("child", "Graph"))
            }
        }
        #[cfg(not(feature = "workflow"))]
        {
            panic!("workflow feature required")
        }
    } else {
        Some(leaf.agent.as_tool("child", "Leaf"))
    };
    let mut pack = ToolCatalog::new();
    if let Some(entry) = entry {
        pack.insert(entry).unwrap();
    }
    install(&mut registry, "root-tools", ModuleInstance::ToolPack(pack));
    let mut definition = json!({"name":"root-agent","model":reference("parent-model"),"prompt":reference("prompt"),"tool_packs":[reference("root-tools")],"governance":[reference("budget")]});
    if shape == "hook" {
        definition["hooks"] = json!([reference("hook")]);
    }
    let compiled = nofy_agent_runtime::program::CompiledProgram::for_agent(
        &compile_agent(serde_json::from_value(definition).unwrap(), &registry).unwrap(),
    )
    .unwrap();
    Fixture {
        compiled: Arc::new(compiled),
        registry,
        effects,
        parents,
        requests,
        started,
        release,
        approval,
        profile,
    }
}
fn context() -> RunContext {
    RunContext::new("thread", "root")
}
async fn submit_root(store: &SqliteStore, fixture: &Fixture) {
    RunSupervisor::new(store.clone())
        .submit_program(
            nofy_agent_runtime::supervisor::jobs::ProgramSubmission::for_program(
                &fixture.compiled,
                "thread",
                "root",
                Some(PendingInterjection {
                    text: "start".into(),
                    attachments: Vec::new(),
                }),
            )
            .unwrap(),
        )
        .await
        .unwrap();
}
async fn control_root(
    supervisor: &RunSupervisor,
    store: &SqliteStore,
    fixture: &Fixture,
    control: RunControlCommand,
) -> Result<RunOutcome, Error> {
    let command_id = match &control {
        RunControlCommand::ResumeChildCancel(c) => c.command_id.clone(),
        RunControlCommand::RetryModel(c) => c.command_id.clone(),
    };
    store
        .enqueue_managed_action(nofy_agent_runtime::supervisor::jobs::ManagedAction {
            command_id: command_id.clone(),
            run_id: "root".into(),
            command: nofy_agent_runtime::supervisor::jobs::RunCommand::Control { control },
        })
        .await?;
    let receipt = supervisor
        .execute_managed_action(&fixture.registry, &command_id)
        .await?;
    if let Some(error) = receipt.error {
        return Err(Error::Checkpoint(error));
    }
    receipt
        .outcome
        .ok_or_else(|| Error::Checkpoint("missing action outcome".into()))
}
async fn cancel_leaf(store: &SqliteStore, fixture: &Fixture) -> (InputAddress, u64) {
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        fixture.started.notified(),
    )
    .await
    .unwrap();
    let leaf = store
        .children("root")
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.agent_name == "leaf")
        .unwrap();
    let address = InputAddress {
        root_run_id: "root".into(),
        run_id: leaf.run_id,
        thread_id: leaf.thread_id,
        agent: leaf.agent_name,
    };
    let cursor = store.cancel(&address, "cancel-leaf").await.unwrap();
    (address, cursor)
}
async fn cancelled_fixture(store: &SqliteStore, fixture: &Fixture) -> (InputAddress, u64) {
    submit_root(store, fixture).await;
    let worker_store = store.clone();
    let registry = fixture.registry.clone();
    let worker = tokio::spawn(async move {
        RunSupervisor::new(worker_store)
            .execute_submitted(&registry, "root")
            .await
    });
    let result = cancel_leaf(store, fixture).await;
    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_secs(10), worker)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        Some(RunOutcome::Cancelled { .. })
    ));
    assert_eq!(
        store
            .children("root")
            .await
            .unwrap()
            .into_iter()
            .find(|c| c.agent_name == "leaf")
            .unwrap()
            .status,
        "cancelled"
    );
    result
}
#[tokio::test]
async fn explicit_child_cancel_resume_preserves_effects_hierarchy_and_total_quota() {
    #[cfg(not(feature = "workflow"))]
    let shapes = vec!["direct", "nested"];
    #[cfg(feature = "workflow")]
    let shapes = vec!["direct", "nested", "graph", "subflow", "hook"];
    for shape in shapes {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("runtime.db");
        let store = SqliteStore::open(&path).unwrap();
        let fixture = fixture(&store, shape, None);
        let (address, cursor) = cancelled_fixture(&store, &fixture).await;
        let supervisor = RunSupervisor::new(store.clone());
        assert!(matches!(
            supervisor
                .execute_program(&fixture.compiled, RunInput::resume(), context())
                .await
                .unwrap(),
            RunOutcome::Cancelled { .. }
        ));
        assert_eq!(fixture.requests.lock().unwrap().len(), 2);
        let command = ChildCancelResumeCommand {
            command_id: "resume-leaf".into(),
            address: address.clone(),
            through: cursor,
        };
        let outcome = control_root(
            &supervisor,
            &store,
            &fixture,
            RunControlCommand::ResumeChildCancel(command.clone()),
        )
        .await;
        assert!(
            matches!(&outcome, Ok(RunOutcome::Completed { .. })),
            "{shape}: {outcome:?}"
        );
        assert_eq!(fixture.effects.load(Ordering::SeqCst), 1, "{shape}");
        assert_eq!(fixture.requests.lock().unwrap().len(), 3, "{shape}");
        let seen = fixture.requests.lock().unwrap().clone();
        assert_eq!(
            serde_json::to_value(&seen[1]).unwrap(),
            serde_json::to_value(&seen[2]).unwrap()
        );
        let summary = store
            .inspect(&BudgetScope {
                root_run_id: "root".into(),
                identity: fixture.profile.identity().into(),
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            summary.used.model_calls,
            if shape == "nested" {
                7
            } else if shape == "hook" {
                4
            } else {
                5
            },
            "{shape}"
        );
        assert_eq!(
            summary.used.child_calls,
            match shape {
                "nested" | "graph" | "subflow" | "hook" => 2,
                _ => 1,
            },
            "{shape}"
        );
        assert_eq!(summary.active_children, 0, "{shape}");
        control_root(
            &supervisor,
            &store,
            &fixture,
            RunControlCommand::ResumeChildCancel(command.clone()),
        )
        .await
        .unwrap();
        assert_eq!(fixture.requests.lock().unwrap().len(), 3);
        let mut invalid = command;
        invalid.through += 1;
        assert!(
            control_root(
                &supervisor,
                &store,
                &fixture,
                RunControlCommand::ResumeChildCancel(invalid),
            )
            .await
            .is_err()
        );
        let ack: bool = rusqlite::Connection::open(&path)
            .unwrap()
            .query_row(
                "SELECT acknowledged FROM agent_runtime_commands WHERE kind = 'cancel' AND sequence = ?1",
                [cursor],
                |r| r.get(0),
            )
            .unwrap();
        assert!(ack);
    }
}

struct ManualClock(AtomicU64);
impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

#[tokio::test]
async fn an_old_cancel_resume_never_acknowledges_a_newer_cancel() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("runtime.db");
    let store = SqliteStore::open(&path).unwrap();
    let fixture = fixture(&store, "direct", None);
    let (address, first) = cancelled_fixture(&store, &fixture).await;
    let second = store.cancel(&address, "new-cancel").await.unwrap();
    assert!(second > first);
    let supervisor = RunSupervisor::new(store.clone());
    let old = ChildCancelResumeCommand {
        command_id: "resume-old".into(),
        address: address.clone(),
        through: first,
    };
    assert!(matches!(
        control_root(
            &supervisor,
            &store,
            &fixture,
            RunControlCommand::ResumeChildCancel(old.clone()),
        )
        .await
        .unwrap(),
        RunOutcome::Cancelled { .. }
    ));
    assert_eq!(fixture.requests.lock().unwrap().len(), 2);
    let sql = rusqlite::Connection::open(&path).unwrap();
    let ack: bool = sql
        .query_row(
            "SELECT acknowledged FROM agent_runtime_commands WHERE kind = 'cancel' AND sequence = ?1",
            [second],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!ack);
    let new = ChildCancelResumeCommand {
        command_id: "resume-new".into(),
        address,
        through: second,
    };
    assert!(matches!(
        control_root(
            &supervisor,
            &store,
            &fixture,
            RunControlCommand::ResumeChildCancel(new),
        )
        .await
        .unwrap(),
        RunOutcome::Completed { .. }
    ));
    control_root(
        &supervisor,
        &store,
        &fixture,
        RunControlCommand::ResumeChildCancel(old),
    )
    .await
    .unwrap();
    assert_eq!(fixture.requests.lock().unwrap().len(), 3);
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cancel_resume_cannot_replay_an_uncertain_primitive() {
    let temp = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&temp.path().join("runtime.db")).unwrap();
    let fixture = fixture(&store, "uncertain", None);
    let (address, cursor) = cancelled_fixture(&store, &fixture).await;
    let command = ChildCancelResumeCommand {
        command_id: "resume-uncertain".into(),
        address,
        through: cursor,
    };
    let supervisor = RunSupervisor::new(store.clone());
    let outcome = control_root(
        &supervisor,
        &store,
        &fixture,
        RunControlCommand::ResumeChildCancel(command),
    )
    .await
    .unwrap();
    assert!(matches!(outcome, RunOutcome::Paused { .. }), "{outcome:?}");
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn cancelled_child_without_its_first_checkpoint_initializes_once_after_confirmation() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("runtime.db");
    let store = SqliteStore::open(&path).unwrap();
    let fixture = fixture(&store, "direct", None);
    let sql = rusqlite::Connection::open(&path).unwrap();
    sql.execute_batch("CREATE TRIGGER cancel_first_child AFTER INSERT ON agent_runtime_children WHEN json_extract(NEW.payload,'$.agent_name')='leaf' BEGIN INSERT INTO agent_runtime_commands(scope,command_id,run_id,kind,address,acknowledged,digest,payload) VALUES('cancel','cancel-before-checkpoint',json_extract(NEW.payload,'$.root_run_id'),'cancel',json_object('root_run_id',json_extract(NEW.payload,'$.root_run_id'),'run_id',json_extract(NEW.payload,'$.run_id'),'thread_id',json_extract(NEW.payload,'$.thread_id'),'agent',json_extract(NEW.payload,'$.agent_name')),0,'d','{}'); END;").unwrap();
    submit_root(&store, &fixture).await;
    let supervisor = RunSupervisor::new(store.clone());
    assert!(matches!(
        supervisor
            .execute_submitted(&fixture.registry, "root")
            .await
            .unwrap(),
        Some(RunOutcome::Cancelled { .. })
    ));
    let child = store
        .children("root")
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.agent_name == "leaf")
        .unwrap();
    assert!(
        store
            .load(child.checkpoint_key.as_deref().unwrap())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 0);
    assert!(fixture.requests.lock().unwrap().is_empty());
    let cursor = sql
        .query_row(
            "SELECT sequence FROM agent_runtime_commands WHERE kind = 'cancel' AND command_id = 'cancel-before-checkpoint'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let address = InputAddress {
        root_run_id: "root".into(),
        run_id: child.run_id,
        thread_id: child.thread_id,
        agent: child.agent_name,
    };
    fixture.release.notify_one();
    let outcome = control_root(
        &supervisor,
        &store,
        &fixture,
        RunControlCommand::ResumeChildCancel(ChildCancelResumeCommand {
            command_id: "start-cancelled-child".into(),
            address,
            through: cursor,
        }),
    )
    .await;
    assert!(
        matches!(&outcome, Ok(RunOutcome::Completed { .. })),
        "{outcome:?}"
    );
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.requests.lock().unwrap().len(), 2);
}
#[tokio::test]
async fn child_cancel_ack_survives_expired_root_deadline_without_model_or_tool_io() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("runtime.db");
    let clock = Arc::new(ManualClock(AtomicU64::new(1000)));
    let store = SqliteStore::open_with_clock(&path, clock.clone()).unwrap();
    let fixture = fixture(&store, "direct", Some(10000));
    let (address, cursor) = cancelled_fixture(&store, &fixture).await;
    clock.0.store(12000, Ordering::SeqCst);
    let command = ChildCancelResumeCommand {
        command_id: "expired-resume".into(),
        address,
        through: cursor,
    };
    let supervisor = RunSupervisor::new(store.clone());
    let outcome = control_root(
        &supervisor,
        &store,
        &fixture,
        RunControlCommand::ResumeChildCancel(command),
    )
    .await
    .unwrap();
    assert!(matches!(outcome, RunOutcome::BudgetExceeded { .. }));
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.requests.lock().unwrap().len(), 2);
    assert_eq!(fixture.parents.load(Ordering::SeqCst), 1);
    let ack: bool = rusqlite::Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT acknowledged FROM agent_runtime_commands WHERE kind = 'cancel' AND sequence = ?1",
            [cursor],
            |r| r.get(0),
        )
        .unwrap();
    assert!(ack);
    let summary = store
        .inspect(&BudgetScope {
            root_run_id: "root".into(),
            identity: fixture.profile.identity().into(),
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(summary.deadline_ms, Some(11000));
    assert_eq!(summary.used.model_calls, 3);
}

#[tokio::test]
async fn invalid_recipient_cursor_or_command_body_preserves_the_previous_run_receipt() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("runtime.db");
    let store = SqliteStore::open(&path).unwrap();
    let fixture = fixture(&store, "direct", None);
    let (address, cursor) = cancelled_fixture(&store, &fixture).await;
    let supervisor = RunSupervisor::new(store.clone());
    let command = ChildCancelResumeCommand {
        command_id: "resume-valid".into(),
        address,
        through: cursor,
    };
    let before = serde_json::to_value(store.execution_record("root").await.unwrap()).unwrap();
    let before_job = serde_json::to_value(store.execution_job("root").await.unwrap()).unwrap();
    for variant in 0..7 {
        let mut invalid = command.clone();
        invalid.command_id = format!("invalid-{variant}");
        match variant {
            0 => invalid.address.root_run_id = "foreign".into(),
            1 => invalid.address.run_id = "root".into(),
            2 => invalid.address.agent = "wrong".into(),
            3 => invalid.address.thread_id = "wrong".into(),
            4 => invalid.through = 0,
            5 => invalid.through += 100,
            _ => invalid.command_id.clear(),
        }
        assert!(
            control_root(
                &supervisor,
                &store,
                &fixture,
                RunControlCommand::ResumeChildCancel(invalid.clone()),
            )
            .await
            .is_err()
        );
        assert_eq!(
            serde_json::to_value(store.execution_record("root").await.unwrap()).unwrap(),
            before
        );
        assert_eq!(
            serde_json::to_value(store.execution_job("root").await.unwrap()).unwrap(),
            before_job
        );
        if variant < 6 {
            let receipt = store
                .managed_action(&invalid.command_id)
                .await
                .unwrap()
                .unwrap();
            assert!(receipt.finished && receipt.error.is_some() && receipt.outcome.is_none());
            let original = serde_json::to_value(&receipt).unwrap();
            assert!(
                control_root(
                    &supervisor,
                    &store,
                    &fixture,
                    RunControlCommand::ResumeChildCancel(invalid.clone())
                )
                .await
                .is_err()
            );
            let replayed = store
                .managed_action(&invalid.command_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(serde_json::to_value(replayed).unwrap(), original);
        }
    }
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.requests.lock().unwrap().len(), 2);
    control_root(
        &supervisor,
        &store,
        &fixture,
        RunControlCommand::ResumeChildCancel(command.clone()),
    )
    .await
    .unwrap();
    let complete = serde_json::to_value(store.execution_record("root").await.unwrap()).unwrap();
    let conflict = ModelRetryCommand {
        command_id: command.command_id,
        ticket: ModelRetryTicket {
            thread_id: "thread".into(),
            run_id: "root".into(),
            operation_id: "forged".into(),
            operation_scope: None,
            request_fingerprint: "forged".into(),
            generation: 0,
        },
    };
    assert!(
        control_root(
            &supervisor,
            &store,
            &fixture,
            RunControlCommand::RetryModel(conflict),
        )
        .await
        .is_err()
    );
    assert_eq!(
        serde_json::to_value(store.execution_record("root").await.unwrap()).unwrap(),
        complete
    );
    assert_eq!(fixture.requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn controlled_begin_fault_rolls_back_root_job_and_controller_then_replays_once() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("runtime.db");
    let store = SqliteStore::open(&path).unwrap();
    let fixture = fixture(&store, "direct", None);
    let (address, cursor) = cancelled_fixture(&store, &fixture).await;
    let before = serde_json::to_value(store.execution_record("root").await.unwrap()).unwrap();
    let before_job = serde_json::to_value(store.execution_job("root").await.unwrap()).unwrap();
    let sql = rusqlite::Connection::open(&path).unwrap();
    let journal = || -> Vec<(String, i64, String)> {
        let mut stmt = sql.prepare("SELECT key, revision, payload FROM agent_runtime_checkpoints WHERE key LIKE 'child-controls-v1:%' ORDER BY key").unwrap();
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    let before_controller = journal();
    sql.execute_batch("CREATE TRIGGER fail_controlled_begin BEFORE UPDATE ON agent_runtime_runs WHEN NEW.id = 'root' AND json_extract(NEW.payload,'$.status') = 'running' BEGIN SELECT RAISE(ABORT,'controlled begin fault'); END;").unwrap();
    let command = ChildCancelResumeCommand {
        command_id: "atomic-control".into(),
        address,
        through: cursor,
    };
    let supervisor = RunSupervisor::new(store.clone());
    assert!(
        control_root(
            &supervisor,
            &store,
            &fixture,
            RunControlCommand::ResumeChildCancel(command.clone())
        )
        .await
        .is_err()
    );
    assert_eq!(
        serde_json::to_value(store.execution_record("root").await.unwrap()).unwrap(),
        before
    );
    assert_eq!(
        serde_json::to_value(store.execution_job("root").await.unwrap()).unwrap(),
        before_job
    );
    assert_eq!(journal(), before_controller);
    let pending = store
        .managed_action(&command.command_id)
        .await
        .unwrap()
        .unwrap();
    assert!(!pending.finished && pending.outcome.is_none() && pending.error.is_none());
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.requests.lock().unwrap().len(), 2);
    sql.execute_batch("DROP TRIGGER fail_controlled_begin")
        .unwrap();
    let reopened_store = SqliteStore::open(&path).unwrap();
    let reopened = RunSupervisor::new(reopened_store.clone());
    assert!(matches!(
        control_root(
            &reopened,
            &reopened_store,
            &fixture,
            RunControlCommand::ResumeChildCancel(command.clone())
        )
        .await
        .unwrap(),
        RunOutcome::Completed { .. }
    ));
    let settled = reopened_store
        .managed_action(&command.command_id)
        .await
        .unwrap()
        .unwrap();
    assert!(settled.finished && settled.outcome.is_some() && settled.error.is_none());
    let accepted_controller = journal();
    assert_ne!(accepted_controller, before_controller);
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.requests.lock().unwrap().len(), 3);
    control_root(
        &reopened,
        &reopened_store,
        &fixture,
        RunControlCommand::ResumeChildCancel(command),
    )
    .await
    .unwrap();
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.requests.lock().unwrap().len(), 3);
    assert_eq!(journal(), accepted_controller);
}

#[tokio::test]
async fn unreadable_controller_after_unknown_ack_leaves_original_control_pending() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("runtime.db");
    let store = SqliteStore::open(&path).unwrap();
    let fixture = fixture(&store, "direct", None);
    let (address, cursor) = cancelled_fixture(&store, &fixture).await;
    let sql = rusqlite::Connection::open(&path).unwrap();
    sql.execute_batch("CREATE TRIGGER lose_control_ack BEFORE UPDATE ON agent_runtime_commands WHEN NEW.kind = 'cancel' AND NEW.acknowledged = 1 BEGIN SELECT RAISE(ABORT,'indeterminate cancel ack'); END;").unwrap();
    let command = ChildCancelResumeCommand {
        command_id: "pending-control-read-failure".into(),
        address,
        through: cursor,
    };
    let supervisor = RunSupervisor::new(store.clone());
    let attempt = || {
        control_root(
            &supervisor,
            &store,
            &fixture,
            RunControlCommand::ResumeChildCancel(command.clone()),
        )
    };
    assert!(attempt().await.is_err());
    let pending = store
        .managed_action(&command.command_id)
        .await
        .unwrap()
        .unwrap();
    assert!(!pending.finished && pending.error.is_none() && pending.outcome.is_none());
    assert_eq!(
        store
            .execution_record("root")
            .await
            .unwrap()
            .unwrap()
            .status,
        "running"
    );
    let (key, revision, payload): (String, i64, String) = sql.query_row("SELECT key,revision,payload FROM agent_runtime_checkpoints WHERE key LIKE 'child-controls-v1:%'",[], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?))).unwrap();
    sql.execute_batch("DROP TRIGGER lose_control_ack").unwrap();
    // Simulate unreadable persisted controller evidence. The command may
    // already be committed: retry must not permanently reject it.
    sql.execute(
        "UPDATE agent_runtime_checkpoints SET payload='not valid JSON' WHERE key=?1",
        [&key],
    )
    .unwrap();
    assert!(attempt().await.is_err());
    let uncertain = store
        .managed_action(&command.command_id)
        .await
        .unwrap()
        .unwrap();
    assert!(!uncertain.finished && uncertain.error.is_none() && uncertain.outcome.is_none());
    assert_eq!(
        store
            .execution_record("root")
            .await
            .unwrap()
            .unwrap()
            .status,
        "running"
    );
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.requests.lock().unwrap().len(), 2);
    sql.execute(
        "UPDATE agent_runtime_checkpoints SET payload=?1 WHERE key=?2",
        rusqlite::params![payload, key],
    )
    .unwrap();
    let reopened_store = SqliteStore::open(&path).unwrap();
    let reopened = RunSupervisor::new(reopened_store.clone());
    assert!(matches!(
        control_root(
            &reopened,
            &reopened_store,
            &fixture,
            RunControlCommand::ResumeChildCancel(command.clone())
        )
        .await
        .unwrap(),
        RunOutcome::Completed { .. }
    ));
    let settled = reopened_store
        .managed_action(&command.command_id)
        .await
        .unwrap()
        .unwrap();
    assert!(settled.finished && settled.error.is_none() && settled.outcome.is_some());
    let final_revision: i64 = sql
        .query_row(
            "SELECT revision FROM agent_runtime_checkpoints WHERE key=?1",
            [&key],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(final_revision, revision);
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn lost_cancel_ack_resumes_accepted_authority_after_database_reopen() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("runtime.db");
    let store = SqliteStore::open(&path).unwrap();
    let fixture = fixture(&store, "direct", None);
    let (address, cursor) = cancelled_fixture(&store, &fixture).await;
    let sql = rusqlite::Connection::open(&path).unwrap();
    sql.execute_batch("CREATE TRIGGER lose_cancel_ack BEFORE UPDATE ON agent_runtime_commands WHEN NEW.kind = 'cancel' AND NEW.acknowledged = 1 BEGIN SELECT RAISE(ABORT,'lost cancel ack'); END;").unwrap();
    let command = ChildCancelResumeCommand {
        command_id: "durable-cancel-confirmation".into(),
        address,
        through: cursor,
    };
    let supervisor = RunSupervisor::new(store.clone());
    assert!(matches!(
        control_root(
            &supervisor,
            &store,
            &fixture,
            RunControlCommand::ResumeChildCancel(command),
        )
        .await,
        Err(Error::Storage(ref fault))
                    if fault.kind == StorageFailureKind::Fault
                        && fault.phase == StoragePhase::Operation
                        && fault.backend == "sqlite"
                        && fault.native_code.as_deref() == Some("1811")
    ));
    assert_eq!(fixture.requests.lock().unwrap().len(), 2);
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    sql.execute_batch("DROP TRIGGER lose_cancel_ack").unwrap();
    let reopened = RunSupervisor::new(SqliteStore::open(&path).unwrap());
    assert!(matches!(
        reopened
            .execute_program(&fixture.compiled, RunInput::resume(), context())
            .await
            .unwrap(),
        RunOutcome::Completed { .. }
    ));
    assert_eq!(fixture.requests.lock().unwrap().len(), 3);
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn pending_cancel_of_an_already_paused_child_can_be_confirmed_without_a_spurious_run() {
    let temp = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&temp.path().join("runtime.db")).unwrap();
    let fixture = fixture(&store, "approval", None);
    submit_root(&store, &fixture).await;
    let supervisor = RunSupervisor::new(store.clone());
    assert!(matches!(
        supervisor
            .execute_submitted(&fixture.registry, "root")
            .await
            .unwrap(),
        Some(RunOutcome::Paused { .. })
    ));
    let target = store
        .children("root")
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.agent_name == "leaf")
        .unwrap();
    assert_eq!(target.status, "paused");
    let address = InputAddress {
        root_run_id: "root".into(),
        run_id: target.run_id,
        thread_id: target.thread_id,
        agent: target.agent_name,
    };
    let cursor = store.cancel(&address, "cancel-while-paused").await.unwrap();
    fixture.approval.store(true, Ordering::SeqCst);
    fixture.release.notify_one();
    let outcome = control_root(
        &supervisor,
        &store,
        &fixture,
        RunControlCommand::ResumeChildCancel(ChildCancelResumeCommand {
            command_id: "continue-paused-child".into(),
            address,
            through: cursor,
        }),
    )
    .await
    .unwrap();
    assert!(matches!(outcome, RunOutcome::Completed { .. }));
    assert_eq!(fixture.effects.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn child_cancel_process_worker() {
    let Ok(directory) = std::env::var("NOFY_CHILD_CANCEL_WORKER") else {
        return;
    };
    let phase = std::env::var("NOFY_CHILD_CANCEL_PHASE").unwrap();
    let directory = std::path::Path::new(&directory);
    let path = directory.join("runtime.db");
    let store = SqliteStore::open(&path).unwrap();
    let fixture = fixture(&store, "direct", None);
    let supervisor = RunSupervisor::new(store.clone());
    match phase.as_str() {
        "cancel" => {
            let (address, cursor) = cancelled_fixture(&store, &fixture).await;
            let command = ChildCancelResumeCommand {
                command_id: "resume-after-process-exit".into(),
                address,
                through: cursor,
            };
            std::fs::write(
                directory.join("command.json"),
                serde_json::to_vec(&command).unwrap(),
            )
            .unwrap();
            std::fs::write(
                directory.join("request.json"),
                serde_json::to_vec(&fixture.requests.lock().unwrap()[1]).unwrap(),
            )
            .unwrap();
        }
        "authorize" => {
            let sql = rusqlite::Connection::open(&path).unwrap();
            sql.execute_batch("CREATE TRIGGER lose_cancel_ack BEFORE UPDATE ON agent_runtime_commands WHEN NEW.kind = 'cancel' AND NEW.acknowledged = 1 BEGIN SELECT RAISE(ABORT,'lost cancel ack'); END;").unwrap();
            let command =
                serde_json::from_slice(&std::fs::read(directory.join("command.json")).unwrap())
                    .unwrap();
            assert!(matches!(
                control_root(
                    &supervisor,
                    &store,
                    &fixture,
                    RunControlCommand::ResumeChildCancel(command),
                )
                .await,
                Err(Error::Storage(ref fault))
                    if fault.kind == StorageFailureKind::Fault
                        && fault.phase == StoragePhase::Operation
                        && fault.backend == "sqlite"
                        && fault.native_code.as_deref() == Some("1811")
            ));
            sql.execute_batch("DROP TRIGGER lose_cancel_ack").unwrap();
        }
        "resume" => {
            fixture.release.notify_one();
            assert!(matches!(
                supervisor
                    .execute_submitted(&fixture.registry, "root")
                    .await
                    .unwrap(),
                Some(RunOutcome::Completed { .. })
            ));
            let previous: Value =
                serde_json::from_slice(&std::fs::read(directory.join("request.json")).unwrap())
                    .unwrap();
            assert_eq!(
                serde_json::to_value(&fixture.requests.lock().unwrap()[0]).unwrap(),
                previous
            );
            let summary = store
                .inspect(&BudgetScope {
                    root_run_id: "root".into(),
                    identity: fixture.profile.identity().into(),
                })
                .await
                .unwrap()
                .unwrap();
            assert_eq!(summary.active_children, 0);
            assert_eq!(summary.used.model_calls, 5);
            assert_eq!(summary.used.child_calls, 1);
        }
        "cached" => {
            let command =
                serde_json::from_slice(&std::fs::read(directory.join("command.json")).unwrap())
                    .unwrap();
            assert!(matches!(
                control_root(
                    &supervisor,
                    &store,
                    &fixture,
                    RunControlCommand::ResumeChildCancel(command),
                )
                .await
                .unwrap(),
                RunOutcome::Completed { .. }
            ));
        }
        _ => unreachable!(),
    }
    std::fs::write(directory.join(format!("{phase}.json")),serde_json::to_vec(&json!({"effects":fixture.effects.load(Ordering::SeqCst),"models":fixture.requests.lock().unwrap().len(),"parents":fixture.parents.load(Ordering::SeqCst)})).unwrap()).unwrap();
    if matches!(phase.as_str(), "cancel" | "authorize") {
        std::process::exit(97)
    }
}
#[test]
fn cancel_confirmation_survives_real_process_exit_without_repeating_effects_or_resetting_quota() {
    let temp = tempfile::tempdir().unwrap();
    for phase in ["cancel", "authorize", "resume", "cached"] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "child_cancel_process_worker", "--nocapture"])
            .env("NOFY_CHILD_CANCEL_WORKER", temp.path())
            .env("NOFY_CHILD_CANCEL_PHASE", phase)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(if matches!(phase, "cancel" | "authorize") {
                97
            } else {
                0
            }),
            "{phase}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let counts: Value = serde_json::from_slice(
            &std::fs::read(temp.path().join(format!("{phase}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(
            counts,
            match phase {
                "cancel" => json!({"effects":1,"models":2,"parents":1}),
                "resume" => json!({"effects":0,"models":1,"parents":1}),
                _ => json!({"effects":0,"models":0,"parents":0}),
            }
        );
    }
}
