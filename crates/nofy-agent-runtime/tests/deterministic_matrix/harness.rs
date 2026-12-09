use nofy_agent_runtime::{
    control::{ApplyCommand, ControlPlane, FileCatalogStore},
    durable::{Clock, SqliteStore},
    governance::{
        BudgetLimits,
        declarative::{BudgetResourceFactory, ConnectedBudgetFactory},
    },
    model::{ModelCapabilities, ModelFailure},
    registry::{InstanceFactory, ModuleInstance, ModuleRegistry, StaticPromptFactory},
    supervisor::{
        DurableApprovalPolicy, RunSupervisor,
        jobs::{ManagedRunRequest, SessionStart, SessionTurnInput, SessionTurnRequest},
    },
    system::{CompiledSystem, SystemDocument},
    tasks::declarative::{
        MessagesToolFactory, TasksBindingFactory, TasksResourceFactory, TasksToolFactory,
    },
    workflow::declarative::{ConnectedWorkflowToolFactory, WorkflowResourceFactory},
    *,
};
use nofy_tool::runtime::{Tool, ToolCallContext, ToolError};
use nofy_tool::types::ToolDescription;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;

/// Deterministic millisecond clock for lease expiry, budget deadlines, and timestamps.
pub struct SimClock(AtomicU64);

impl SimClock {
    pub fn new(start_ms: u64) -> Arc<Self> {
        Arc::new(Self(AtomicU64::new(start_ms)))
    }

    pub fn advance_ms(&self, delta: u64) -> u64 {
        self.0.fetch_add(delta, Ordering::SeqCst) + delta
    }

    pub fn now(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

impl Clock for SimClock {
    fn now_ms(&self) -> u64 {
        self.now()
    }
}

/// Fault modes injected at checkpoint persistence boundaries.
#[derive(Clone)]
pub enum FaultMode {
    None,
    /// Abort before writing to the inner checkpointer when predicate matches.
    FailBeforeCommitWhen(Arc<dyn Fn(&Checkpoint) -> bool + Send + Sync>),
    /// Write to the inner checkpointer, then fail before returning ack when predicate matches.
    FailAfterCommitBeforeAckWhen(Arc<dyn Fn(&Checkpoint) -> bool + Send + Sync>),
}

/// Programmable checkpointer wrapper for deterministic pre-commit and post-commit/pre-ack crashes.
pub struct FaultInjectingCheckpointer<C> {
    inner: Arc<C>,
    mode: Mutex<FaultMode>,
    save_attempts: AtomicUsize,
    committed_saves: AtomicUsize,
    injected_faults: AtomicUsize,
}

impl<C> FaultInjectingCheckpointer<C> {
    pub fn new(inner: Arc<C>, mode: FaultMode) -> Arc<Self> {
        Arc::new(Self {
            inner,
            mode: Mutex::new(mode),
            save_attempts: AtomicUsize::new(0),
            committed_saves: AtomicUsize::new(0),
            injected_faults: AtomicUsize::new(0),
        })
    }

    pub fn clear_fault(&self) {
        *self.mode.lock().unwrap() = FaultMode::None;
    }

    pub fn injected_faults(&self) -> usize {
        self.injected_faults.load(Ordering::SeqCst)
    }

    pub fn committed_saves(&self) -> usize {
        self.committed_saves.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl<C: Checkpointer + 'static> Checkpointer for FaultInjectingCheckpointer<C> {
    fn is_durable(&self) -> bool {
        self.inner.is_durable()
    }

    async fn load(&self, key: &str) -> Result<Option<Checkpoint>, Error> {
        self.inner.load(key).await
    }

    async fn save(
        &self,
        key: &str,
        expected: Option<u64>,
        checkpoint: Checkpoint,
    ) -> Result<(), Error> {
        let attempt = self.save_attempts.fetch_add(1, Ordering::SeqCst) + 1;
        let mode = self.mode.lock().unwrap().clone();
        match mode {
            FaultMode::FailBeforeCommitWhen(pred) if pred(&checkpoint) => {
                self.injected_faults.fetch_add(1, Ordering::SeqCst);
                Err(Error::Checkpoint(format!(
                    "injected crash before commit at save #{attempt}"
                )))
            }
            FaultMode::FailAfterCommitBeforeAckWhen(pred) if pred(&checkpoint) => {
                self.inner.save(key, expected, checkpoint).await?;
                self.committed_saves.fetch_add(1, Ordering::SeqCst);
                self.injected_faults.fetch_add(1, Ordering::SeqCst);
                Err(Error::Checkpoint(format!(
                    "injected crash after commit before ack at save #{attempt}"
                )))
            }
            _ => {
                self.inner.save(key, expected, checkpoint).await?;
                self.committed_saves.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }
    }
}

/// Scripted action for a deterministic test model.
#[allow(dead_code)]
pub enum ModelAction {
    Reply(String),
    ReplyWithOpaque {
        output: String,
        opaque_tag: String,
    },
    ToolCalls(Vec<ToolCall>),
    FailRetryable(String),
    GateThenReply {
        entered: Arc<Notify>,
        release: Arc<Notify>,
        output: String,
    },
    Hang {
        entered: Arc<Notify>,
    },
}

pub struct ScriptedModel {
    pub id: String,
    pub caps: ModelCapabilities,
    pub allow_opaque: bool,
    pub actions: Mutex<VecDeque<ModelAction>>,
    pub seen: Mutex<Vec<ModelRequest>>,
    pub default_reply: String,
}

impl ScriptedModel {
    pub fn new(id: &str, image_input: bool, actions: Vec<ModelAction>) -> Arc<Self> {
        Arc::new(Self {
            id: id.into(),
            caps: ModelCapabilities {
                streaming: false,
                image_input,
                structured_output: false,
                settings_schema: None,
            },
            allow_opaque: true,
            actions: Mutex::new(actions.into()),
            seen: Mutex::new(Vec::new()),
            default_reply: format!("ok:{id}"),
        })
    }

    pub fn call_count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    pub fn requests(&self) -> Vec<ModelRequest> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl Model for ScriptedModel {
    fn capabilities(&self) -> ModelCapabilities {
        self.caps.clone()
    }

    async fn validate_live_history(&self, messages: &[Message]) -> Result<(), Error> {
        if !self.allow_opaque && messages.iter().any(|m| matches!(m, Message::Opaque { .. })) {
            return Err(Error::Composition("opaque history rejected".into()));
        }
        Ok(())
    }

    async fn complete(
        &self,
        request: ModelRequest,
        context: &RunContext,
    ) -> Result<ModelResponse, Error> {
        self.seen.lock().unwrap().push(request);
        let action = self.actions.lock().unwrap().pop_front();
        match action {
            Some(ModelAction::Reply(output)) => Ok(ModelResponse {
                output,
                ..Default::default()
            }),
            Some(ModelAction::ReplyWithOpaque { output, opaque_tag }) => Ok(ModelResponse {
                messages: vec![
                    Message::Opaque {
                        provider: "matrix".into(),
                        value: json!({"tag": opaque_tag, "model": self.id}),
                    },
                    Message::Assistant {
                        content: output.clone(),
                        tool_calls: vec![],
                    },
                ],
                output,
                ..Default::default()
            }),
            Some(ModelAction::ToolCalls(tool_calls)) => Ok(ModelResponse {
                tool_calls,
                ..Default::default()
            }),
            Some(ModelAction::FailRetryable(message)) => Err(Error::ModelFailure(ModelFailure {
                category: "provider_transient".into(),
                message,
                status: Some(503),
                retryable: true,
                retry_after_ms: None,
                code: None,
                details: Value::Null,
            })),
            Some(ModelAction::GateThenReply {
                entered,
                release,
                output,
            }) => {
                entered.notify_one();
                tokio::select! {
                    _ = release.notified() => Ok(ModelResponse {
                        output,
                        ..Default::default()
                    }),
                    _ = context.cancel.cancelled() => Err(Error::Cancelled),
                }
            }
            Some(ModelAction::Hang { entered }) => {
                entered.notify_one();
                context.cancel.cancelled().await;
                Err(Error::Cancelled)
            }
            None => Ok(ModelResponse {
                output: self.default_reply.clone(),
                ..Default::default()
            }),
        }
    }
}

/// Deterministic counting effect tool with optional barrier/hang.
pub struct CountingTool {
    pub tool_name: String,
    pub calls: Arc<AtomicUsize>,
    pub entered: Option<Arc<Notify>>,
    pub release: Option<Arc<Notify>>,
    pub hang: Arc<AtomicBool>,
}

impl CountingTool {
    pub fn instant(name: &str) -> (Self, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Self {
                tool_name: name.into(),
                calls: calls.clone(),
                entered: None,
                release: None,
                hang: Arc::new(AtomicBool::new(false)),
            },
            calls,
        )
    }

    pub fn gated(name: &str) -> (Self, Arc<AtomicUsize>, Arc<Notify>, Arc<Notify>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        (
            Self {
                tool_name: name.into(),
                calls: calls.clone(),
                entered: Some(entered.clone()),
                release: Some(release.clone()),
                hang: Arc::new(AtomicBool::new(false)),
            },
            calls,
            entered,
            release,
        )
    }

    pub fn hanging(name: &str) -> (Self, Arc<AtomicUsize>, Arc<Notify>) {
        let (tool, calls, entered, _) = Self::toggle_hanging(name);
        (tool, calls, entered)
    }

    pub fn toggle_hanging(name: &str) -> (Self, Arc<AtomicUsize>, Arc<Notify>, Arc<AtomicBool>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(Notify::new());
        let hang = Arc::new(AtomicBool::new(true));
        (
            Self {
                tool_name: name.into(),
                calls: calls.clone(),
                entered: Some(entered.clone()),
                release: None,
                hang: hang.clone(),
            },
            calls,
            entered,
            hang,
        )
    }
}

impl Tool for CountingTool {
    type Args = Value;
    type Output = Value;

    fn id(&self) -> nofy_tool::protocol::ToolId {
        nofy_tool::protocol::ToolId::new(&self.tool_name).unwrap()
    }

    fn description(&self, _: &nofy_tool::runtime::ListToolsContext) -> ToolDescription {
        ToolDescription::new(&self.tool_name, "Deterministic test effect")
    }

    async fn run(&self, ctx: ToolCallContext, args: Value) -> Result<Value, ToolError> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(entered) = &self.entered {
            entered.notify_one();
        }
        if self.hang.load(Ordering::SeqCst) {
            if let Some(run_ctx) = ctx.get::<RunContext>() {
                run_ctx.cancel.cancelled().await;
            } else {
                std::future::pending::<()>().await;
            }
            return Err(ToolError::custom("cancelled", "tool cancelled"));
        }
        if let Some(release) = &self.release {
            if let Some(run_ctx) = ctx.get::<RunContext>() {
                tokio::select! {
                    _ = release.notified() => {},
                    _ = run_ctx.cancel.cancelled() => {
                        return Err(ToolError::custom("cancelled", "tool cancelled"));
                    }
                }
            } else {
                release.notified().await;
            }
        }
        Ok(json!({"effect": self.tool_name, "n": n, "args": args}))
    }
}

/// Deterministic test environment bundling `SimClock`, `SqliteStore`, `RunSupervisor`,
/// `ControlPlane`, and `ModuleRegistry`.
pub struct MatrixEnv {
    pub _dir: tempfile::TempDir,
    pub db_path: PathBuf,
    pub clock: Arc<SimClock>,
    pub store: SqliteStore,
    pub supervisor: RunSupervisor,
    pub registry: ModuleRegistry,
}

impl MatrixEnv {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("matrix.sqlite");
        let clock = SimClock::new(1_000_000);
        let store = SqliteStore::open_with_clock(&db_path, clock.clone()).unwrap();
        let supervisor = RunSupervisor::new(store.clone())
            .with_lease_ttl(Duration::from_millis(500))
            .unwrap();
        let mut registry = ModuleRegistry::default();
        registry
            .register_factory(Arc::new(StaticPromptFactory))
            .unwrap();
        registry
            .register_factory(Arc::new(WorkflowResourceFactory))
            .unwrap();
        registry
            .register_factory(Arc::new(ConnectedWorkflowToolFactory))
            .unwrap();
        registry
            .register_factory(Arc::new(
                BudgetResourceFactory::new(
                    Arc::new(store.clone()),
                    "matrix-budget",
                    BudgetLimits {
                        max_steps: Some(100),
                        max_model_calls: Some(100),
                        max_tool_calls: Some(100),
                        max_child_calls: Some(50),
                        max_depth: Some(10),
                        max_active_children: Some(16),
                        max_duration_ms: Some(600_000),
                        ..Default::default()
                    },
                    5,
                )
                .unwrap(),
            ))
            .unwrap();
        registry
            .register_factory(Arc::new(ConnectedBudgetFactory))
            .unwrap();
        registry
            .register_factory(Arc::new(TasksResourceFactory))
            .unwrap();
        registry
            .register_factory(Arc::new(TasksBindingFactory))
            .unwrap();
        registry
            .register_factory(Arc::new(TasksToolFactory))
            .unwrap();
        registry
            .register_factory(Arc::new(MessagesToolFactory))
            .unwrap();
        registry
            .register_factory(Arc::new(InstanceFactory::new(
                "policy.approval",
                "1",
                ModuleInstance::Policy(Arc::new(DurableApprovalPolicy::new(store.clone()))),
            )))
            .unwrap();
        Self {
            _dir: dir,
            db_path,
            clock,
            store,
            supervisor,
            registry,
        }
    }

    pub fn register_model(&mut self, factory: &str, model: Arc<dyn Model>) {
        self.registry
            .register_factory(Arc::new(InstanceFactory::new(
                factory,
                "1",
                ModuleInstance::Model(model),
            )))
            .unwrap();
    }

    pub fn register_tool(&mut self, factory: &str, tool: CountingTool) {
        let mut catalog = ToolCatalog::new();
        catalog.insert(ToolEntry::typed(tool)).unwrap();
        self.registry
            .register_factory(Arc::new(InstanceFactory::new(
                factory,
                "1",
                ModuleInstance::ToolPack(catalog),
            )))
            .unwrap();
    }

    pub fn register_tools(&mut self, factory: &str, tools: Vec<CountingTool>) {
        let mut catalog = ToolCatalog::new();
        for tool in tools {
            catalog.insert(ToolEntry::typed(tool)).unwrap();
        }
        self.registry
            .register_factory(Arc::new(InstanceFactory::new(
                factory,
                "1",
                ModuleInstance::ToolPack(catalog),
            )))
            .unwrap();
    }

    pub fn control_plane(&self) -> ControlPlane {
        let catalog_path = self._dir.path().join("catalog.json");
        let catalog = Arc::new(FileCatalogStore::open(&catalog_path).unwrap());
        ControlPlane::new(catalog, self.registry.clone())
    }

    pub async fn publish_and_apply(
        &self,
        cp: &ControlPlane,
        doc: Value,
        expected_gen: Option<u64>,
        command_id: &str,
    ) -> (String, CompiledSystem) {
        let doc: SystemDocument = serde_json::from_value(doc).unwrap();
        let name = doc.name.clone();
        let expected_draft = cp
            .inspect()
            .await
            .unwrap()
            .and_then(|v| v.data.drafts.get(&name).map(|d| d.revision));
        let draft = cp.save_draft(&name, expected_draft, doc).await.unwrap();
        let pub_rec = cp.publish(&name, draft.revision).await.unwrap();
        cp.apply(ApplyCommand {
            system: name,
            release: pub_rec.bundle.digest.clone(),
            command_id: command_id.into(),
            expected_generation: expected_gen,
        })
        .await
        .unwrap();
        let system = pub_rec.bundle.restore(&self.registry).unwrap();
        (pub_rec.bundle.digest, system)
    }

    pub fn raw_sql(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(&self.db_path).unwrap()
    }
}

pub fn mref(id: &str) -> Value {
    json!({"id": id, "version": "1"})
}

pub fn call(id: &str, name: &str, args: Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: args,
    }
}

pub fn text_input(text: &str) -> PendingInterjection<InputPart> {
    PendingInterjection {
        text: text.into(),
        attachments: vec![],
    }
}

pub fn image_input(text: &str) -> PendingInterjection<InputPart> {
    PendingInterjection {
        text: text.into(),
        attachments: vec![InputPart::Image {
            url: "data:image/png;base64,iVBORw0KGgo=".into(),
        }],
    }
}

/// Build a standard agent system document with optional budget, approval, and tool packs.
pub fn agent_system_doc(
    system_name: &str,
    model_factory: &str,
    tool_factory: Option<&str>,
    approval: bool,
    budget_limits: Option<Value>,
) -> Value {
    let mut modules = vec![
        json!({"reference": mref("model"), "factory": model_factory, "config": {}}),
        json!({"reference": mref("prompt"), "factory": "prompt.static", "config": {"text": "deterministic system"}}),
    ];
    let mut tool_packs = Vec::new();
    let mut policies = Vec::new();
    let mut governance = Vec::new();
    if let Some(tf) = tool_factory {
        modules.push(json!({"reference": mref("tools"), "factory": tf, "config": {}}));
        tool_packs.push(mref("tools"));
    }
    if approval {
        modules.push(
            json!({"reference": mref("approval"), "factory": "policy.approval", "config": {}}),
        );
        policies.push(mref("approval"));
    }
    if let Some(limits) = budget_limits {
        modules
            .push(json!({"reference": mref("ledger"), "factory": "resource.budget", "config": {}}));
        modules.push(json!({
            "reference": mref("quota"),
            "factory": "governance.budget",
            "config": {"limits": limits},
            "dependencies": {"budget": mref("ledger")}
        }));
        governance.push(mref("quota"));
    }
    json!({
        "schema_version": 1,
        "name": system_name,
        "modules": modules,
        "programs": {
            "chat": {
                "kind": "agent",
                "definition": {
                    "name": "worker-agent",
                    "model": mref("model"),
                    "prompt": mref("prompt"),
                    "tool_packs": tool_packs,
                    "policies": policies,
                    "governance": governance,
                    "settings": {"scope_identity": "hashed_v2"}
                }
            }
        }
    })
}

/// Build a workflow system document containing a Human node followed by a Tool node.
pub fn human_workflow_doc(system_name: &str, tool_factory: &str) -> Value {
    json!({
        "schema_version": 1,
        "name": system_name,
        "modules": [
            {"reference": mref("tools"), "factory": tool_factory, "config": {}}
        ],
        "programs": {
            "review": {
                "kind": "workflow",
                "input": {},
                "document": {
                    "host": {"name": "review-host", "scope_identity": "hashed_v2"},
                    "entry": mref("main"),
                    "tool_runtimes": [{
                        "reference": mref("rt"),
                        "definition": {"name": "rt", "tool_packs": [mref("tools")]}
                    }],
                    "workflows": [{
                        "reference": mref("main"),
                        "input_schema": true,
                        "output_schema": true,
                        "nodes": [
                            {
                                "id": "ask",
                                "action": {
                                    "kind": "human",
                                    "response_schema": {
                                        "type": "object",
                                        "required": ["ok"],
                                        "properties": {"ok": {"type": "boolean"}}
                                    }
                                },
                                "input": {"from": "literal", "value": {"step": 1}}
                            },
                            {
                                "id": "apply",
                                "needs": ["ask"],
                                "action": {"kind": "tool", "runtime": mref("rt"), "tool": "effect"},
                                "input": {"from": "node", "node": "ask"}
                            }
                        ],
                        "output": {"from": "node", "node": "apply"}
                    }]
                }
            }
        }
    })
}

pub fn managed_req(
    run_id: &str,
    thread_id: &str,
    system: &str,
    release: &str,
    program: &str,
    input: Option<PendingInterjection<InputPart>>,
) -> ManagedRunRequest {
    ManagedRunRequest {
        approval_mode: None,
        run_id: run_id.into(),
        thread_id: thread_id.into(),
        system: system.into(),
        release: release.into(),
        program: program.into(),
        input,
        parameters: None,
    }
}

pub async fn start_managed_session(
    supervisor: &RunSupervisor,
    system: &CompiledSystem,
    session_id: &str,
    run_id: &str,
    thread_id: &str,
    input: PendingInterjection<InputPart>,
) -> String {
    let req = managed_req(
        run_id,
        thread_id,
        &system.bundle.document.name,
        &system.bundle.digest,
        "chat",
        Some(input),
    );
    let receipt = supervisor
        .start_session(
            SessionStart {
                session_id: session_id.into(),
                command_id: format!("start-{session_id}"),
                expected_session_revision: (),
                request_json: serde_json::to_string(&req).unwrap(),
                labels: Default::default(),
            },
            system,
        )
        .await
        .unwrap();
    receipt.session_revision.expect("session revision")
}

pub async fn submit_next_turn(
    supervisor: &RunSupervisor,
    session_id: &str,
    command_id: &str,
    run_id: &str,
    expected_revision: u64,
    input: PendingInterjection<InputPart>,
    target_system: Option<&CompiledSystem>,
) -> Result<(), Error> {
    supervisor
        .submit_session_turn(
            session_id,
            SessionTurnRequest {
                command_id: command_id.into(),
                source_run_id: None,
                expected_source_revision: 0,
                turn: SessionTurnInput::New {
                    run_id: run_id.into(),
                    input,
                },
            },
            Some(expected_revision),
            target_system,
        )
        .await
        .map(|_| ())
}
