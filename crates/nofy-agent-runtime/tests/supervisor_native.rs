#![cfg(any(feature = "sqlite", feature = "network-storage"))]
//! Public SDK contract: identical Supervisor over typed or erased native
//! authority. No concrete store methods are used inside the shared fixture.
use nofy_agent_runtime::{
    compile::compile_agent,
    context::ContextBinding,
    governance::{BudgetLimits, GovernanceProfile, InstalledBudget, ModelRetryPolicy},
    mailbox::InputAddress,
    program::CompiledProgram,
    registry::{InstanceFactory, ModuleDefinition, ModuleInstance, ModuleRef, ModuleRegistry},
    runtime_contract::{
        ApprovalMode, ApprovalScope, JobStatus, ManagedAction, ManagedRunRequest,
        ProgramSubmission, RunCommand, RuntimeAuthority, RuntimeHandle,
    },
    supervisor::RunSupervisor,
    tool_program::compile_tools,
    *,
};
use nofy_tool::runtime::{Tool, ToolCallContext};
use nofy_tool::types::ToolDescription;
use serde_json::{Value, json};
use std::{
    io::Write,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;

fn r(id: &str) -> ModuleRef {
    ModuleRef::new(id, "1")
}
fn install(registry: &mut ModuleRegistry, id: &str, instance: ModuleInstance) {
    registry
        .register_factory(Arc::new(InstanceFactory::new(id, "1", instance)))
        .unwrap();
    registry
        .define(ModuleDefinition {
            reference: r(id),
            factory: id.into(),
            config: json!({}),
            dependencies: Default::default(),
        })
        .unwrap();
}
struct Echo(Arc<AtomicUsize>);
#[async_trait::async_trait]
impl Model for Echo {
    async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ModelResponse {
            output: "native-agent".into(),
            ..Default::default()
        })
    }
}
struct Clear;
impl ContextBinding for Clear {
    fn bind(&self, context: &mut RunContext) -> Result<(), Error> {
        context.capabilities = Default::default();
        Ok(())
    }
}
struct Effect {
    path: PathBuf,
    calls: Arc<AtomicUsize>,
    started: Arc<Notify>,
}
impl Tool for Effect {
    type Args = Value;
    type Output = Value;
    fn id(&self) -> nofy_tool::protocol::ToolId {
        nofy_tool::protocol::ToolId::new("effect").unwrap()
    }
    fn description(&self, _: &nofy_tool::runtime::ListToolsContext) -> ToolDescription {
        ToolDescription::new("effect", "Append a real external effect")
    }
    async fn run(
        &self,
        _: ToolCallContext,
        args: Value,
    ) -> Result<Value, nofy_tool::runtime::ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .and_then(|mut f| f.write_all(b"effect\n"))
            .map_err(|e| nofy_tool::runtime::ToolError::custom("effect", e.to_string()))?;
        if args.get("wait") == Some(&json!(true)) {
            self.started.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(args)
    }
}
fn call(wait: bool) -> ToolCall {
    ToolCall {
        id: "effect-call".into(),
        name: "effect".into(),
        arguments: json!({"wait":wait,"value":7}),
    }
}
fn input(text: &str) -> PendingInterjection<InputPart> {
    PendingInterjection {
        text: text.into(),
        attachments: Vec::new(),
    }
}
async fn contract<A: RuntimeAuthority + nofy_agent_runtime::events::EventHistoryReader>(
    store: A,
    reader: A,
    base: &str,
) {
    let mut registry = ModuleRegistry::default();
    let effects = Arc::new(AtomicUsize::new(0));
    let models = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::new());
    let temp = tempfile::tempdir().unwrap();
    let physical = temp.path().join("effects");
    let mut pack = ToolCatalog::new();
    pack.insert(ToolEntry::typed(Effect {
        path: physical.clone(),
        calls: effects.clone(),
        started: started.clone(),
    }))
    .unwrap();
    install(&mut registry, "effects", ModuleInstance::ToolPack(pack));
    install(
        &mut registry,
        "model",
        ModuleInstance::Model(Arc::new(Echo(models.clone()))),
    );
    install(
        &mut registry,
        "prompt",
        ModuleInstance::Prompt(Arc::new(StaticPrompt("system".into()))),
    );
    install(
        &mut registry,
        "clear",
        ModuleInstance::Binding(Arc::new(Clear)),
    );
    let profile = Arc::new(
        GovernanceProfile::new(
            Arc::new(
                InstalledBudget::install(
                    Arc::new(store.clone()),
                    BudgetLimits {
                        max_model_calls: Some(32),
                        max_steps: Some(64),
                        max_tool_calls: Some(32),
                        max_child_calls: Some(16),
                        ..Default::default()
                    },
                    "supervisor-test",
                    1,
                )
                .unwrap(),
            ),
            BudgetLimits::default(),
            ModelRetryPolicy::default(),
        )
        .unwrap(),
    );
    install(&mut registry, "budget", ModuleInstance::Governance(profile));
    let typed = RunSupervisor::new(store.clone());
    let erased = RunSupervisor::new(RuntimeHandle::erase(store.clone()));

    let program = CompiledProgram::for_agent(
        &compile_agent(
            serde_json::from_value(json!({
                "name":"native-agent","model":r("model"),"prompt":r("prompt"),
                "governance":[r("budget")],"bindings":[r("clear")]
            }))
            .unwrap(),
            &registry,
        )
        .unwrap(),
    )
    .unwrap();
    let agent_id = format!("{base}/agent");
    let agent_thread = format!("{base}/agent-thread");
    typed
        .submit_program(
            ProgramSubmission::for_program(&program, &agent_thread, &agent_id, Some(input("task")))
                .unwrap(),
        )
        .await
        .unwrap();
    for out in [
        typed.execute_submitted(&registry, &agent_id).await.unwrap(),
        erased
            .execute_submitted(&registry, &agent_id)
            .await
            .unwrap(),
    ] {
        assert!(matches!(out,Some(RunOutcome::Completed{output,..}) if output=="native-agent"));
    }
    assert_eq!(models.load(Ordering::SeqCst), 1);
    let agent_record = reader.execution_record(&agent_id).await.unwrap().unwrap();
    assert_eq!(agent_record.status, "completed");
    assert_eq!(
        reader
            .execution_job(&agent_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        JobStatus::Closed
    );
    let key = program.checkpoint_key(&agent_thread);
    let old = store
        .acquire_lease(key.clone(), "original".into(), Duration::from_secs(60))
        .await
        .unwrap();
    store.release_lease(&old).await.unwrap();
    let lease = store
        .acquire_lease(key, "replacement".into(), Duration::from_secs(60))
        .await
        .unwrap();
    assert!(
        store
            .finish_execution(&old, agent_record.clone())
            .await
            .is_err()
    );
    store
        .finish_execution(&lease, agent_record.clone())
        .await
        .unwrap();
    let mut forged = agent_record.clone();
    if let Some(RunOutcome::Completed { output, .. }) = forged.outcome.as_mut() {
        *output = "forged".into();
    }
    assert!(store.finish_execution(&lease, forged).await.is_err());
    assert_eq!(
        json!(reader.execution_record(&agent_id).await.unwrap().unwrap()),
        json!(agent_record)
    );
    store.release_lease(&lease).await.unwrap();

    let runtime = compile_tools(
        serde_json::from_value(json!({
            "name":"native-tool","scope_identity":"hashed_v2","tool_packs":[r("effects")],
            "governance":[r("budget")],"bindings":[r("clear")],
        }))
        .unwrap(),
        &registry,
    )
    .unwrap();
    let tool = CompiledProgram::for_tool(&runtime, call(false)).unwrap();
    let tool_id = format!("{base}/tool");
    let tool_thread = format!("{base}/tool-thread");
    let submission = ProgramSubmission::for_program(&tool, &tool_thread, &tool_id, None).unwrap();
    // This exercises the installed TurnApprovalPolicy, not an explicit policy
    // module; a ContextBinding deliberately clears extensions.
    store
        .enqueue_managed_job(
            ManagedRunRequest {
                approval_mode: Some(ApprovalMode::Build),
                run_id: tool_id.clone(),
                thread_id: tool_thread,
                system: "test".into(),
                release: "a".repeat(64),
                program: "native-tool".into(),
                input: None,
                parameters: None,
            },
            submission,
            None,
        )
        .await
        .unwrap();
    assert!(matches!(
        erased.execute_submitted(&registry, &tool_id).await.unwrap(),
        Some(RunOutcome::Paused { .. })
    ));
    assert_eq!(effects.load(Ordering::SeqCst), 0);
    let requests = reader.pending_approvals(&tool_id).await.unwrap();
    assert_eq!(requests.len(), 1);
    let approve = ManagedAction {
        command_id: format!("{base}/approve"),
        run_id: tool_id.clone(),
        command: RunCommand::Approve {
            request: requests.into_iter().next().unwrap(),
            allow: true,
            scope: ApprovalScope::Once,
        },
    };
    store.enqueue_work_action(approve.clone()).await.unwrap();
    let decided = typed
        .execute_managed_action(&registry, &approve.command_id)
        .await
        .unwrap();
    assert!(decided.finished);
    assert!(matches!(
        decided.outcome,
        Some(RunOutcome::Completed { .. })
    ));
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    assert_eq!(models.load(Ordering::SeqCst), 1);
    let replay = erased
        .execute_managed_action(&registry, &approve.command_id)
        .await
        .unwrap();
    assert_eq!(json!(replay), json!(decided));
    assert_eq!(
        reader
            .execution_job(&tool_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        JobStatus::Closed
    );

    #[cfg(feature = "workflow")]
    {
        let graph=nofy_agent_runtime::workflow::compile::compile_workflow(
            serde_json::from_value(json!({
                "entry":r("main"),
                "host":{"name":"native-graph","scope_identity":"hashed_v2","governance":[r("budget")],"bindings":[r("clear")]},
                "tool_runtimes":[{"reference":r("tools"),"definition":{"name":"tools","tool_packs":[r("effects")]}}],
                "agents":[{"reference":r("worker"),"definition":{"name":"worker","model":r("model"),"prompt":r("prompt"),"bindings":[r("clear")]}}],
                "workflows":[{"reference":r("main"),"input_schema":true,"output_schema":true,
                    "nodes":[
                        {"id":"effect","input":{"from":"literal","value":{"wait":false}},"action":{"kind":"tool","runtime":r("tools"),"tool":"effect"}},
                        {"id":"agent","needs":["effect"],"input":{"from":"literal","value":"task"},"action":{"kind":"agent","agent":r("worker")}}
                    ],"output":{"from":"node","node":"agent"}
                }]
            })).unwrap(),&registry,
        ).unwrap();
        let workflow = CompiledProgram::for_workflow(&graph, json!({})).unwrap();
        let graph_id = format!("{base}/workflow");
        let graph_thread = format!("{base}/workflow-thread");
        assert!(matches!(
            typed
                .execute_program(
                    &workflow,
                    RunInput::default(),
                    RunContext::new(graph_thread, graph_id.clone())
                )
                .await
                .unwrap(),
            RunOutcome::Completed { .. }
        ));
        let tree = reader.children(&graph_id).await.unwrap();
        assert!(
            tree.iter()
                .any(|c| c.agent_name == "worker" && c.status == "completed")
        );
        assert!(
            tree.iter()
                .any(|c| c.kind.as_deref() == Some("tool_program") && c.status == "completed")
        );
        assert!(
            !reader
                .read_page(&graph_id, 0, 256)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            reader
                .execution_record(&graph_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "completed"
        );
        assert_eq!(models.load(Ordering::SeqCst), 2);
        assert_eq!(effects.load(Ordering::SeqCst), 2);
    }

    let prior = effects.load(Ordering::SeqCst);
    let wait = Arc::new(CompiledProgram::for_tool(&runtime, call(true)).unwrap());
    let wait_id = format!("{base}/unknown");
    let wait_thread = format!("{base}/unknown-thread");
    let runner = store.clone();
    let worker_plan = wait.clone();
    let context = RunContext::new(&wait_thread, &wait_id);
    let worker_context = context.clone();
    let handle = tokio::spawn(async move {
        RunSupervisor::new(runner)
            .execute_program(&worker_plan, RunInput::default(), worker_context)
            .await
    });
    tokio::time::timeout(Duration::from_secs(15), started.notified())
        .await
        .unwrap();
    let address = InputAddress {
        root_run_id: wait_id.clone(),
        run_id: wait_id.clone(),
        thread_id: wait_thread,
        agent: "native-tool".into(),
    };
    let cursor = reader
        .cancel(&address, &format!("{base}/cancel"))
        .await
        .unwrap();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(15), handle)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        RunOutcome::Cancelled { .. }
    ));
    assert!(matches!(
        erased
            .execute_program(
                &wait,
                RunInput::resume_after_cancel(cursor),
                context.clone()
            )
            .await
            .unwrap(),
        RunOutcome::Paused { .. }
    ));
    let unknown = reader
        .root_recovery_target(&wait_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unknown.call.id, "effect-call");
    assert_eq!(effects.load(Ordering::SeqCst), prior + 1);
    // Operator provides the independently observed filesystem effect; never
    // redispatch the uncertain call.
    assert_eq!(
        std::fs::read_to_string(&physical).unwrap().lines().count(),
        prior + 1
    );
    let settled = typed
        .execute_program(
            &wait,
            RunInput {
                resume: true,
                reconciled: Some((unknown.call.id, json!({"verified":true}), false)),
                ..Default::default()
            },
            context,
        )
        .await
        .unwrap();
    assert!(
        matches!(settled, RunOutcome::Completed { .. }),
        "{settled:?}"
    );
    assert_eq!(effects.load(Ordering::SeqCst), prior + 1);
    assert_eq!(
        std::fs::read_to_string(&physical).unwrap().lines().count(),
        prior + 1
    );
    assert_eq!(
        reader
            .execution_record(&wait_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        "completed"
    );
    peer_message_approval_contract(store, reader, base).await;
}

/// The current official paged message tool is internal coordination, not a
/// workspace mutation or authorization to offer retained media. Build mode
/// should not require a human approval for each read/send/wait.
async fn peer_message_approval_contract<A: RuntimeAuthority>(store: A, reader: A, base: &str) {
    struct PeerModel {
        media: bool,
    }
    #[async_trait::async_trait]
    impl Model for PeerModel {
        async fn complete(
            &self,
            req: ModelRequest,
            _: &RunContext,
        ) -> Result<ModelResponse, Error> {
            if req
                .messages
                .iter()
                .any(|m| matches!(m, Message::Tool { .. }))
            {
                return Ok(ModelResponse {
                    output: "peer-done".into(),
                    ..Default::default()
                });
            }
            let call = |id: &str, args: Value| ToolCall {
                id: id.into(),
                name: "agent_messages".into(),
                arguments: args,
            };
            let calls = if self.media {
                vec![call(
                    "media-offer",
                    json!({"action":"send_media","to":"other","reference_id":"source"}),
                )]
            } else {
                vec![
                    call(
                        "peer-send",
                        json!({"action":"send","to":"*","message_id":"m","body":{"note":"internal"}}),
                    ),
                    call("peer-read", json!({"action":"read","after":0,"limit":1})),
                    call(
                        "peer-wait",
                        json!({"action":"wait","after":1,"timeout_ms":0,"limit":1}),
                    ),
                ]
            };
            Ok(ModelResponse {
                tool_calls: calls,
                ..Default::default()
            })
        }
    }
    for media in [false, true] {
        let mut registry = ModuleRegistry::default();
        install(
            &mut registry,
            "peer-model",
            ModuleInstance::Model(Arc::new(PeerModel { media })),
        );
        install(
            &mut registry,
            "peer-prompt",
            ModuleInstance::Prompt(Arc::new(StaticPrompt("system".into()))),
        );
        registry
            .register_factory(Arc::new(
                nofy_agent_runtime::tasks::declarative::MessagesToolFactory,
            ))
            .unwrap();
        registry
            .define(ModuleDefinition {
                reference: r("peer-messages"),
                factory: "tool.agent_messages".into(),
                config: json!({"media_handoff":true,"paged_reads":true}),
                dependencies: Default::default(),
            })
            .unwrap();
        let program=CompiledProgram::for_agent(&compile_agent(serde_json::from_value(json!({
            "name":"peer-agent","model":r("peer-model"),"prompt":r("peer-prompt"),"tool_packs":[r("peer-messages")]
        })).unwrap(),&registry).unwrap()).unwrap();
        let run = format!("{base}/peer-{media}");
        let thread = format!("{base}/peer-thread-{media}");
        let submission =
            ProgramSubmission::for_program(&program, &thread, &run, Some(input("coordinate")))
                .unwrap();
        store
            .enqueue_managed_job(
                ManagedRunRequest {
                    approval_mode: Some(ApprovalMode::Build),
                    run_id: run.clone(),
                    thread_id: thread,
                    system: "test".into(),
                    release: "a".repeat(64),
                    program: "peer-agent".into(),
                    input: Some(input("coordinate")),
                    parameters: None,
                },
                submission,
                None,
            )
            .await
            .unwrap();
        let outcome = RunSupervisor::new(store.clone())
            .execute_submitted(&registry, &run)
            .await
            .unwrap();
        let approvals = reader.pending_approvals(&run).await.unwrap();
        if media {
            assert!(matches!(outcome, Some(RunOutcome::Paused { .. })));
            assert_eq!(approvals.len(), 1);
            assert_eq!(approvals.first().unwrap().call.name, "agent_messages");
        } else {
            assert!(
                matches!(outcome,Some(RunOutcome::Completed{output,..}) if output=="peer-done"),
                "internal peer control unexpectedly paused"
            );
            assert!(
                approvals.is_empty(),
                "internal peer control should not request approval"
            );
        }
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_public_supervisor_contract() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runtime.db");
    let store = nofy_agent_runtime::durable::SqliteStore::open(&path).unwrap();
    let reader = nofy_agent_runtime::durable::SqliteStore::open(&path).unwrap();
    contract(store, reader, "sdk/sqlite").await;
}
#[cfg(feature = "network-storage")]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL native database"]
async fn postgres_public_supervisor_contract() {
    let url = std::env::var("NOFY_TEST_RUNTIME_POSTGRES_URL").expect("test PG URL");
    let store = nofy_agent_runtime::network_storage::NetworkRuntimeCore::connect(&url)
        .await
        .unwrap();
    let reader = nofy_agent_runtime::network_storage::NetworkRuntimeCore::connect(&url)
        .await
        .unwrap();
    contract(store, reader, &format!("sdk/{}", uuid::Uuid::new_v4())).await;
}
#[cfg(feature = "network-storage")]
#[tokio::test]
#[ignore = "requires disposable MySQL native database"]
async fn mysql_public_supervisor_contract() {
    let url = std::env::var("NOFY_TEST_RUNTIME_MYSQL_URL").expect("test MySQL URL");
    let store = nofy_agent_runtime::network_storage::NetworkRuntimeCore::connect(&url)
        .await
        .unwrap();
    let reader = nofy_agent_runtime::network_storage::NetworkRuntimeCore::connect(&url)
        .await
        .unwrap();
    contract(store, reader, &format!("sdk/{}", uuid::Uuid::new_v4())).await;
}

// The query-only rail must serve the last committed snapshot while another
// connection holds an IMMEDIATE writer lock and has uncommitted changes.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_session_projection_never_waits_for_uncommitted_writer() {
    use nofy_agent_runtime::durable::SqliteStore;
    use nofy_agent_runtime::runtime_contract::{JobLifecycle, RunQueries, SessionQueries};
    use nofy_agent_runtime::supervisor::jobs::SessionRequest;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("runtime.db");
    let store = SqliteStore::open(&path).unwrap();
    let mut registry = ModuleRegistry::default();
    install(
        &mut registry,
        "model",
        ModuleInstance::Model(Arc::new(Echo(Arc::new(AtomicUsize::new(0))))),
    );
    install(
        &mut registry,
        "prompt",
        ModuleInstance::Prompt(Arc::new(StaticPrompt("system".into()))),
    );
    let program = CompiledProgram::for_agent(
        &compile_agent(
            serde_json::from_value(
                json!({"name":"view-agent","model":r("model"),"prompt":r("prompt")}),
            )
            .unwrap(),
            &registry,
        )
        .unwrap(),
    )
    .unwrap();
    let submission =
        ProgramSubmission::for_program(&program, "view-thread", "view-root", Some(input("task")))
            .unwrap();
    JobLifecycle::enqueue_managed_job(
        &store,
        ManagedRunRequest {
            approval_mode: None,
            run_id: "view-root".into(),
            thread_id: "view-thread".into(),
            system: "test".into(),
            release: "a".repeat(64),
            program: "view-agent".into(),
            input: submission.input.clone(),
            parameters: None,
        },
        submission,
        None,
    )
    .await
    .unwrap();
    RunSupervisor::new(store.clone())
        .create_session(SessionRequest {
            id: "session".into(),
            root_run_id: "view-root".into(),
        })
        .await
        .unwrap();
    let baseline = json!(SessionQueries::session(&store, "session").await.unwrap());
    let baseline_states = json!(
        SessionQueries::session_states(&store, "", 16, true)
            .await
            .unwrap()
    );
    assert!(
        SessionQueries::session(&store, "session")
            .await
            .unwrap()
            .is_some()
    );

    let grant = nofy_agent_runtime::runtime_contract::ApprovalGrant {
        protocol: "nofy.approval-grant/v1".into(),
        grant_id: "grant".into(),
        scope: "root".into(),
        anchor: "root:view-root".into(),
        policy_id: "a".repeat(64),
        rule_key: "b".repeat(64),
        summary: json!({"test":true}),
        source_approval: "source".into(),
        allow: true,
        revision: 1,
        active: true,
        created_at_ms: 1,
        revoke_command_id: None,
    };
    let raw = rusqlite::Connection::open(store.path().unwrap()).unwrap();
    raw.execute("INSERT INTO agent_runtime_approval_grants(grant_id,anchor,policy_id,rule_key,active,digest,payload) VALUES(?1,?2,?3,?4,?5,?6,?7)",
        rusqlite::params![grant.grant_id,grant.anchor,grant.policy_id,grant.rule_key,grant.active,
            nofy_agent_runtime::system::content_digest(&grant).unwrap(),serde_json::to_string(&grant).unwrap()]).unwrap();
    drop(raw);
    let baseline_grants = json!(store.approval_grants("", 16, true).await.unwrap());
    let entered = Arc::new(Notify::new());
    let writer_entered = entered.clone();
    let physical = store.path().unwrap();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let writer = tokio::task::spawn_blocking(move || {
        let connection = rusqlite::Connection::open(&physical).unwrap();
        connection.execute_batch("BEGIN IMMEDIATE; UPDATE agent_runtime_sessions SET display_name='uncommitted' WHERE id='session'; UPDATE agent_runtime_approval_grants SET active=0 WHERE grant_id='grant';").unwrap();
        writer_entered.notify_one();
        release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        connection.execute_batch("ROLLBACK").unwrap();
    });
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let read = tokio::time::timeout(Duration::from_secs(2), async {
        assert_eq!(
            json!(store.approval_grants("", 16, true).await.unwrap()),
            baseline_grants
        );
        assert!(
            SessionQueries::session_state(&store, "session")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            !SessionQueries::session_tree(&store, "session")
                .await
                .unwrap()
                .is_null()
        );
        assert!(
            SessionQueries::session_turn_receipt(&store, "session", "unknown")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            SessionQueries::session_command_receipt(&store, "session", "unknown")
                .await
                .unwrap()
                .is_none()
        );
        let states_for_title = SessionQueries::session_states(&store, "", 16, true)
            .await
            .unwrap();
        SessionQueries::project_session_titles(&store, states_for_title)
            .await
            .unwrap();
        SessionQueries::session_title_is_current(&store, "session")
            .await
            .unwrap();
        SessionQueries::session_policy_admission(&store, "session", "view-root")
            .await
            .unwrap();
        assert_eq!(
            JobLifecycle::next_queued_job(&store, &program.checkpoint_key("view-thread"))
                .await
                .unwrap()
                .as_deref(),
            Some("view-root")
        );
        assert!(
            nofy_agent_runtime::runtime_contract::SessionLifecycle::replay_session_operation(
                &store, "missing", "a", true
            )
            .await
            .unwrap()
            .is_none()
        );
        let visible = SessionQueries::session(&store, "session").await.unwrap();
        let sessions = SessionQueries::sessions(&store, "", 16).await.unwrap();
        let states = SessionQueries::session_states(&store, "", 16, true)
            .await
            .unwrap();
        let turns = SessionQueries::session_turns(&store, "session", 0, 16)
            .await
            .unwrap();
        let job = RunQueries::execution_job(&store, "view-root")
            .await
            .unwrap();
        (
            json!(visible),
            sessions.len(),
            json!(states),
            turns.len(),
            job.is_some(),
        )
    })
    .await;
    let elapsed = started.elapsed();
    release_tx.send(()).unwrap();
    writer.await.unwrap();
    let (visible, len, states, turns, job_exists) =
        read.expect("pure projections must not wait for writer");
    assert_eq!(visible, baseline);
    assert_eq!(states, baseline_states);
    assert_eq!(len, 1);
    assert_eq!(turns, 1);
    assert!(job_exists);
    eprintln!(
        "last-committed projection batch while writer held: {:?}",
        elapsed
    );
}
