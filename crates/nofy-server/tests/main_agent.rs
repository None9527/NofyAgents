//! The shipped Omni source template, using trusted in-process SDK adapters.
//! These deterministic adapters are not a real-provider or OS-isolation test.
use nofy_agent_host::{
    KernelHost,
    auth::{Authorizer, Scope},
    native,
};
use nofy_agent_project::{FactoryKinds, Source, TemplateRegistry, build, inspect, patch};
use nofy_agent_runtime::{registry::*, supervisor::RunSupervisor, *};
use nofy_protocol::PatchOp;
use nofy_server::ServerBuilder;
use nofy_tool::runtime::{ToolCallContext, ToolDispatch, ToolStream, TypedToolOutput};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

const TOKEN: &str = "omni-fixture-administrator-token-00000001";
#[derive(Default)]
struct Evidence {
    effects: AtomicUsize,
    models: AtomicUsize,
    requests: Mutex<Vec<ModelRequest>>,
}
struct Credentials;
#[async_trait::async_trait]
impl credentials::CredentialProvider for Credentials {
    fn identity(&self) -> &str {
        "omni-no-credentials"
    }
    async fn resolve(&self, _: &str) -> Result<Option<String>, Error> {
        Ok(None)
    }
}
struct FixtureFactory {
    evidence: Arc<Evidence>,
    model: bool,
}
fn descriptor(factory: &str, kind: ModuleKind) -> ModuleDescriptor {
    ModuleDescriptor {
        factory: factory.into(),
        revision: "1".into(),
        kind,
        config_schema: json!({"type":"object","additionalProperties":false}),
        input_schema: None,
        output_schema: None,
        required_capabilities: Default::default(),
        dependencies: Default::default(),
    }
}
impl ModuleFactory for FixtureFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        if self.model {
            descriptor("host.main_fixture_model", ModuleKind::Model)
        } else {
            descriptor("host.main_fixture_effect", ModuleKind::ToolPack)
        }
    }
    fn build(
        &self,
        _: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, Error> {
        if self.model {
            Ok(ModuleInstance::Model(Arc::new(FixtureModel(
                self.evidence.clone(),
            ))))
        } else {
            let mut tools = ToolCatalog::new();
            tools.insert(ToolEntry {
                definition: nofy_tool::types::ToolDefinition::function(
                    "count_effect",
                    Some("Count one test effect"),
                    json!({"type":"object","additionalProperties":false}),
                ),
                dispatch: Arc::new(Effect(self.evidence.clone())),
            })?;
            Ok(ModuleInstance::ToolPack(tools))
        }
    }
}
struct Effect(Arc<Evidence>);
#[async_trait::async_trait]
impl ToolDispatch for Effect {
    fn is_resumable(&self) -> bool {
        true
    }
    fn recovery_identity(&self) -> Option<String> {
        Some("main-fixture-effect/v1".into())
    }
    async fn call(
        &self,
        id: nofy_tool::protocol::ToolId,
        _: Value,
        _: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        let count = self.0.effects.fetch_add(1, Ordering::SeqCst) + 1;
        nofy_tool::runtime::terminal_only(Ok(TypedToolOutput::from_value(
            id,
            json!({"count":count}),
        )))
    }
}
struct FixtureModel(Arc<Evidence>);
fn call(id: &str, name: &str, arguments: Value) -> ModelResponse {
    ModelResponse {
        tool_calls: vec![ToolCall {
            id: id.into(),
            name: name.into(),
            arguments,
        }],
        ..Default::default()
    }
}
fn result<'a>(request: &'a ModelRequest, id: &str) -> Option<&'a Value> {
    request.messages.iter().rev().find_map(|m| match m {
        Message::Tool {
            call_id, content, ..
        } if call_id == id => Some(content),
        _ => None,
    })
}
fn assembled_child_spec(
    assembly: &nofy_tool::types::ToolDefinition,
    prompt_text: &str,
) -> (Value, Value) {
    let description = assembly.function.description.as_ref().unwrap();
    let available = description
        .split("Available dependencies: ")
        .nth(1)
        .unwrap()
        .split(". Local modules")
        .next()
        .unwrap();
    let choices: Vec<Value> = serde_json::from_str(available).unwrap();
    let reference =
        |kind: &str| choices.iter().find(|v| v["kind"] == kind).unwrap()["reference"].clone();
    let prompt = json!({"id":"dynamic-prompt","version":"1"});
    let agent = json!({"name":"constructed-worker","model":reference("model"),"prompt":prompt,"tool_packs":[reference("tool_pack")],"settings":{"max_steps":4}});
    let modules =
        json!([{"reference":prompt,"factory":"prompt.static","config":{"text":prompt_text}}]);
    (modules, agent)
}
#[async_trait::async_trait]
impl Model for FixtureModel {
    async fn complete(
        &self,
        request: ModelRequest,
        _: &RunContext,
    ) -> Result<ModelResponse, Error> {
        self.0.models.fetch_add(1, Ordering::SeqCst);
        self.0.requests.lock().unwrap().push(request.clone());
        // State is derived solely from durable model history, never a process counter.
        if let Some(assembly) = request.tools.iter().find(|t| t.function.name == "assemble") {
            let (modules, agent) = assembled_child_spec(
                assembly,
                "Perform the counted effect once, then broadcast its result via agent_messages.",
            );
            Ok(if result(&request, "worker").is_none() {
                call(
                    "worker",
                    "assemble",
                    json!({"kind":"agent","document":{"modules":modules,"agent":agent},"prompt":"Perform the counted effect, then broadcast its result."}),
                )
            } else if result(&request, "messages").is_none() {
                call(
                    "messages",
                    "agent_messages",
                    json!({"action":"read","after":0}),
                )
            } else if result(&request, "human").is_none() {
                call(
                    "human",
                    "ask_user",
                    json!({"input":{"question":"Accept the child result?","options":["yes","no"]}}),
                )
            } else {
                ModelResponse {
                    output: "omni completed after human answer".into(),
                    ..Default::default()
                }
            })
        } else {
            Ok(if result(&request, "effect").is_none() {
                call("effect", "count_effect", json!({}))
            } else if result(&request, "report").is_none() {
                call(
                    "report",
                    "agent_messages",
                    json!({"action":"send","message_id":"child-result","to":"*","body":{"result":result(&request,"effect")}}),
                )
            } else {
                ModelResponse {
                    output: "child completed".into(),
                    ..Default::default()
                }
            })
        }
    }
}
fn registry(evidence: Arc<Evidence>) -> ModuleRegistry {
    let mut registry = native::registry(Arc::new(Credentials)).unwrap();
    registry
        .register_factory(Arc::new(FixtureFactory {
            evidence: evidence.clone(),
            model: true,
        }))
        .unwrap();
    registry
        .register_factory(Arc::new(FixtureFactory {
            evidence,
            model: false,
        }))
        .unwrap();
    registry
}
fn kinds(registry: &ModuleRegistry) -> FactoryKinds {
    registry
        .descriptors()
        .into_iter()
        .map(|d| {
            (
                d.factory,
                serde_json::to_value(d.kind)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .into(),
            )
        })
        .collect()
}
fn templates() -> TemplateRegistry {
    TemplateRegistry::open(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../presets"))
        .unwrap()
}
fn system(source: &Source, registry: &ModuleRegistry) -> Value {
    build(source, &kinds(registry)).unwrap()["document"].clone()
}
fn auth() -> Authorizer {
    Authorizer::new(vec![(
        TOKEN.into(),
        [
            Scope::Read,
            Scope::Edit,
            Scope::Publish,
            Scope::Resources,
            Scope::Execute,
        ]
        .into(),
    )])
    .unwrap()
}
struct Server {
    url: String,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn open_host(state: &std::path::Path, registry: ModuleRegistry) -> KernelHost {
    ServerBuilder::new(state, auth())
        .with_registry(registry)
        .with_loader_helper(nofy_sandbox::locate_daemon_binary().expect("nofy-proc-daemon"))
        .build()
        .await
        .unwrap()
}
async fn serve(host: &KernelHost) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let router = host.router();
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Server { url, task }
}
async fn request(server: &Server, method: reqwest::Method, path: &str, body: Value) -> Value {
    let response = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
        .request(method, format!("{}{path}", server.url))
        .bearer_auth(TOKEN)
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let value: Value = response.json().await.unwrap();
    assert!(status.is_success(), "{status}: {value}");
    value
}
async fn post(server: &Server, path: &str, body: Value) -> Value {
    request(server, reqwest::Method::POST, path, body).await
}
async fn get(server: &Server, path: &str) -> Value {
    request(server, reqwest::Method::GET, path, Value::Null).await
}
async fn submit(server: &Server, document: Value, id: &str) {
    let name = document["name"].clone();
    let release = post(
        server,
        "/api/v1/releases/deploy",
        json!({"mode": "publish", "source": {"document": document}}),
    )
    .await["release"]
        .clone();
    post(server,"/api/v1/runs",json!({"run_id":id,"thread_id":id,"system":name,"release":release,"program":"main","text":"delegate then ask me","attachments":[]})).await;
}
fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_stack_size(nofy_agent_host::WORKER_STACK_BYTES)
        .enable_all()
        .build()
        .unwrap()
}

// Runtime resources are bound by the host loader. The bootstrap registry alone
// intentionally does not contain the durable budget/checkpointer factories.
fn prepared_registry(host: &KernelHost, document: &Value) -> ModuleRegistry {
    host.control()
        .prepare(serde_json::from_value(document.clone()).unwrap())
        .unwrap()
        .registry()
        .clone()
}

// The Omni preset path deliberately uses public source/package APIs.
fn omni_source(
    registry: &ModuleRegistry,
    effect: bool,
    allowed: bool,
    budget: Option<u64>,
) -> Source {
    use nofy_agent_project::repository::*;
    let kinds = kinds(registry);
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let (packages, revision) = load_repository_directory(&root.join("modules")).unwrap();
    assert_eq!(packages.len(), 16);
    let temporary = tempfile::tempdir().unwrap();
    let store = ModuleStore::open(temporary.path()).unwrap();
    let repo = store
        .put(
            "nofy",
            None,
            RepositoryOrigin::Directory {
                host_path: root.join("modules").canonicalize().unwrap(),
            },
        )
        .unwrap();
    store
        .synchronize("nofy", &repo.revision, packages, revision)
        .unwrap();
    let mut source = templates().get("main-agent", Some("0.3.0"), None).unwrap();
    assert_eq!(imports(&source).unwrap().len(), 13);
    verify_package_sources(&source).unwrap();
    assert!(
        build(&source, &kinds).is_err(),
        "provider must be configured explicitly"
    );
    let op = |v: Value| serde_json::from_value::<PatchOp>(v).unwrap();
    patch(
        &mut source,
        &[op(json!({
            "op": "upsert_module",
            "module_id": "model",
            "factory": "host.main_fixture_model",
            "config": {},
            "agent": "main",
            "slot": "model",
            "replace_slot": true
        }))],
        &kinds,
        |r, n, v| store.package(r, n, v),
    )
    .unwrap();
    for (alias, package, version, bindings) in [
        (
            "delegate",
            "main-agent-delegate",
            "0.2.0",
            json!({"model":"model","tools":"child-tools"}),
        ),
        (
            "assembly",
            "dynamic-assembly",
            "0.2.0",
            json!({"model":"model","tools":"child-tools"}),
        ),
        (
            "compaction",
            "context-compaction",
            "0.2.2",
            json!({"model":"model"}),
        ),
    ] {
        let parameters = imports(&source).unwrap()[alias].parameters.clone();
        use_package(
            &mut source,
            &store.package("nofy", package, version).unwrap(),
            &json!({"agent":"main","alias":alias,"parameters":parameters,"bindings":bindings,"replace_import":true}),
            &kinds,
        )
        .unwrap();
    }
    for alias in [
        "supply",
        "provider",
        "provider-responses",
        "provider-messages",
    ] {
        unuse_package(&mut source, alias).unwrap();
    }
    if effect {
        let mut allowed_tools = vec![
            "task",
            "agent_messages",
            "ask_user",
            "workflow_execute",
            "workflow_agent",
            "assemble",
        ];
        if allowed {
            allowed_tools.push("count_effect");
        }
        let mut settings = json!({
            "allowed_tools": allowed_tools,
            "child_allowed_tools": ["agent_messages", "count_effect"]
        });
        if let Some(limit) = budget {
            settings["budget"] = json!({"max_model_calls": limit});
        }
        patch(
            &mut source,
            &[
                op(json!({
                    "op": "upsert_module",
                    "module_id": "effect",
                    "factory": "host.main_fixture_effect",
                    "config": {},
                    "agent": "main"
                })),
                op(json!({
                    "op": "upsert_module",
                    "module_id": "child-tools",
                    "factory": "tool.compose",
                    "config": {"packs": ["messages", "effect"]},
                    "dependencies": {
                        "messages": {"$module": "coordination.messages"},
                        "effect": {"$module": "effect"}
                    }
                })),
                op(json!({
                    "op": "configure",
                    "agent": "main",
                    "settings": settings
                })),
            ],
            &kinds,
            |r, n, v| store.package(r, n, v),
        )
        .unwrap();
    }
    let source = store.hydrate(&source).unwrap();
    assert_eq!(inspect(&source, &kinds).unwrap()["status"], "complete");
    source
}

#[test]
fn omni_repository_is_pinned_exportable_and_provider_source_is_complete() {
    use nofy_agent_project::repository::*;
    let registry = registry(Arc::new(Evidence::default()));
    let kinds = kinds(&registry);
    let source = omni_source(&registry, false, false, None);
    let before = build(&source, &kinds).unwrap()["document"].clone();
    let dir = tempfile::tempdir().unwrap();
    nofy_agent_project::write_directory(&dir.path().join("export"), &source, None).unwrap();
    let restored = nofy_agent_project::load_directory(&dir.path().join("export")).unwrap();
    assert_eq!(build(&restored, &kinds).unwrap()["document"], before);
    assert_eq!(
        nofy_agent_project::pack(&source).unwrap(),
        nofy_agent_project::pack(&restored).unwrap()
    );
    let mut tampered = restored.clone();
    let pin = imports(&tampered).unwrap()["assembly"].digest.clone();
    tampered.files.insert(
        package_file(&pin).unwrap(),
        nofy_agent_project::File::text("{}"),
    );
    assert!(build(&tampered, &kinds).is_err());
    let mut provider = templates()
        .get("main-agent", Some("0.3.0"), Some("assistant"))
        .unwrap();
    let configure_op: PatchOp = serde_json::from_value(json!({
        "op": "configure",
        "agent": "assistant",
        "settings": {
            "model": "fixture",
            "connection": {
                "base_url": "https://example.invalid/v1/",
                "models": ["fixture"],
                "header_credentials": {
                    "authorization": {"reference": "MODEL_KEY", "prefix": "Bearer "}
                }
            }
        }
    }))
    .unwrap();
    patch(&mut provider, &[configure_op], &kinds, |_, _, _| {
        unreachable!("no package resolution needed")
    })
    .unwrap();
    let document = system(&provider, &registry);
    assert!(document["programs"].get("assistant").is_some());
    assert!(document["programs"].get("main").is_none());
    let encoded = serde_json::to_string(&document).unwrap();
    assert!(encoded.contains("chat_completions.rhai"));
    assert!(!encoded.contains("$file"));
    assert!(!encoded.contains("$parameter"));
    assert!(encoded.contains("assemble"));
    // Prepare uses the actual host factory set, but never invokes the model.
    runtime().block_on(async {
        let temporary = tempfile::tempdir().unwrap();
        let state = temporary.path().join("state");
        let host = open_host(&state, registry.clone()).await;
        host.control()
            .prepare(serde_json::from_value(document).unwrap())
            .unwrap();
    });
}

#[test]
fn model_supply_package_enforces_enabled_and_cross_flag_schema_and_route_order() {
    use nofy_agent_project::repository::*;
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let pkg = load_package_directory(&root.join("modules/models/supply")).unwrap();
    let manifest = PackageManifest::from_source(&pkg).unwrap();
    let check = |value: Value| {
        nofy_agent_runtime::settings::validate_json_value(&manifest.parameters_schema, &value)
    };

    // Valid: completely disabled supply layer.
    assert!(check(json!({"enabled": false})).is_ok());

    // Invalid: enabled=false with any sub-feature enabled must fail schema validation.
    assert!(check(json!({"enabled": false, "backup_enabled": true, "backup_model": "b"})).is_err());
    assert!(check(json!({"enabled": false, "image_fallback_enabled": true})).is_err());

    // Invalid: cross-flag prerequisites missing.
    assert!(
        check(json!({
            "enabled": true,
            "backup_connection_enabled": true,
            "backup_connection": {"base_url": "https://example.invalid/v1/", "models": ["b"]}
        }))
        .is_err()
    );
    assert!(check(json!({"enabled": true, "compaction_with_backup": true})).is_err());
    assert!(check(json!({"enabled": true, "subagent_with_backup": true})).is_err());
    assert!(check(json!({"enabled": true, "vision_with_backup": true})).is_err());
    assert!(check(json!({"enabled": true, "structured_with_backup": true})).is_err());
    assert!(check(json!({"enabled": true, "backup_protocol_enabled": true})).is_err());

    // Valid: explicit cross-flag combination passes.
    assert!(
        check(json!({
            "enabled": true,
            "backup_enabled": true,
            "backup_model": "backup-m",
            "compaction_enabled": true,
            "compaction_model": "compact-m",
            "compaction_with_backup": true,
            "vision_enabled": true,
            "vision_model": "vision-m",
            "vision_with_backup": true,
            "structured_enabled": true,
            "structured_model": "struct-m",
            "structured_with_backup": true
        }))
        .is_ok()
    );

    // Explicit route rules (compaction, subagent) precede predicate rules (vision, structured).
    let main_mod = manifest
        .modules
        .iter()
        .find_map(|m| {
            let body = m.get("$when").and_then(|w| w.get("value")).unwrap_or(m);
            (body.pointer("/reference/$module") == Some(&json!("main"))).then_some(body)
        })
        .expect("supply main router module");
    let route_names: Vec<&str> = main_mod["config"]["routes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        route_names,
        ["compaction", "subagent", "vision", "structured"]
    );
}

#[test]
fn omni_root_floor_blocks_child_effect_and_budget_is_shared() {
    runtime().block_on(async {
        for (id, allowed, budget) in [("floor", false, None), ("budget", true, Some(2))] {
            let evidence = Arc::new(Evidence::default());
            let registry = registry(evidence.clone());
            let dir = tempfile::tempdir().unwrap();
            let host = open_host(&dir.path().join("state"), registry.clone()).await;
            let server = serve(&host).await;
            let document = system(&omni_source(&registry, true, allowed, budget), &registry);
            submit(&server, document.clone(), id).await;
            let execution_registry = prepared_registry(&host, &document);
            let supervisor = RunSupervisor::new(host.store().unwrap().clone());
            let outcome = tokio::time::timeout(
                Duration::from_secs(20),
                supervisor.execute_submitted(&execution_registry, id),
            )
            .await
            .unwrap();
            let state = get(&server, &format!("/api/v1/runs/{id}?view=result")).await;
            if budget.is_some() {
                assert!(
                    evidence.models.load(Ordering::SeqCst) <= 2,
                    "shared limit exceeded"
                );
                assert!(
                    state.to_string().contains("budget")
                        || format!("{outcome:?}").contains("Budget"),
                    "{state}; {outcome:?}"
                );
            } else {
                assert_eq!(evidence.effects.load(Ordering::SeqCst), 0);
                let history = serde_json::to_string(&*evidence.requests.lock().unwrap()).unwrap();
                assert!(
                    history.contains("denied")
                        || history.contains("not allowed")
                        || history.contains("policy"),
                    "{state}; {outcome:?}; {history}"
                );
            }
        }
    });
}

struct AssemblyModel(Arc<Evidence>);
struct AssemblyModelFactory(Arc<Evidence>);
impl ModuleFactory for AssemblyModelFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        descriptor("host.main_fixture_model", ModuleKind::Model)
    }
    fn build(
        &self,
        _: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, Error> {
        Ok(ModuleInstance::Model(Arc::new(AssemblyModel(
            self.0.clone(),
        ))))
    }
}
#[async_trait::async_trait]
impl Model for AssemblyModel {
    async fn complete(
        &self,
        request: ModelRequest,
        _: &RunContext,
    ) -> Result<ModelResponse, Error> {
        self.0.models.fetch_add(1, Ordering::SeqCst);
        self.0.requests.lock().unwrap().push(request.clone());
        let Some(assembly) = request.tools.iter().find(|t| t.function.name == "assemble") else {
            return Ok(if result(&request, "effect").is_none() {
                call("effect", "count_effect", json!({}))
            } else {
                ModelResponse {
                    output: "dynamic child completed".into(),
                    ..Default::default()
                }
            });
        };
        let (modules, agent) = assembled_child_spec(
            assembly,
            "Execute the bounded counted effect once and finish.",
        );
        Ok(if result(&request, "dynamic-agent").is_none() {
            call(
                "dynamic-agent",
                "assemble",
                json!({"kind":"agent","document":{"modules":modules,"agent":agent},"prompt":"count once"}),
            )
        } else if result(&request, "graph").is_none() {
            call(
                "graph",
                "assemble",
                json!({"kind":"workflow","document":{"modules":modules,"agents":[{"reference":{"id":"worker","version":"1"},"definition":agent}],"host":{"name":"constructed-graph"},"entry":{"id":"pipeline","version":"1"},"workflows":[{"reference":{"id":"pipeline","version":"1"},"input_schema":true,"output_schema":true,"nodes":[{"id":"prepare","input":{"from":"literal","value":"count again"},"action":{"kind":"transform"}},{"id":"execute","needs":["prepare"],"input":{"from":"node","node":"prepare"},"action":{"kind":"agent","agent":{"id":"worker","version":"1"}}}],"output":{"from":"node","node":"execute"}}]},"input":{}}),
            )
        } else {
            ModelResponse {
                output: "omni completed dynamically constructed agent and graph".into(),
                ..Default::default()
            }
        })
    }
}

#[test]
fn omni_executes_model_authored_child_and_workflow_with_existing_host() {
    runtime().block_on(async {
        let evidence = Arc::new(Evidence::default());
        let mut registry = native::registry(Arc::new(Credentials)).unwrap();
        registry
            .register_factory(Arc::new(AssemblyModelFactory(evidence.clone())))
            .unwrap();
        registry
            .register_factory(Arc::new(FixtureFactory {
                evidence: evidence.clone(),
                model: false,
            }))
            .unwrap();
        let source = omni_source(&registry, true, true, None);
        let document = system(&source, &registry);
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let host = open_host(&state, registry.clone()).await;
        let server = serve(&host).await;
        submit(&server, document.clone(), "constructed-omni").await;
        let registry = prepared_registry(&host, &document);
        let supervisor = RunSupervisor::new(host.store().unwrap().clone());
        let outcome = tokio::time::timeout(
            Duration::from_secs(30),
            supervisor.execute_submitted(&registry, "constructed-omni"),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            matches!(outcome, Some(RunOutcome::Completed { .. })),
            "{outcome:?}"
        );
        let state = get(&server, "/api/v1/runs/constructed-omni").await;
        assert_eq!(state["execution"]["status"], "completed", "{state}");
        {
            let requests = evidence.requests.lock().unwrap();
            for id in ["dynamic-agent", "graph"] {
                let (value, is_error) = requests
                    .iter()
                    .flat_map(|r| &r.messages)
                    .find_map(|message| match message {
                        Message::Tool {
                            call_id,
                            content,
                            is_error,
                            ..
                        } if call_id == id => Some((content, *is_error)),
                        _ => None,
                    })
                    .unwrap();
                assert!(!is_error, "{id}: {value}");
                assert!(
                    value.to_string().contains("dynamic child completed"),
                    "{id}: {value}"
                );
            }
            assert_eq!(
                evidence.effects.load(Ordering::SeqCst),
                2,
                "Both structurally-created children must execute, not just receive prompts"
            );
        }
        let before = evidence.models.load(Ordering::SeqCst);
        supervisor
            .execute_submitted(&registry, "constructed-omni")
            .await
            .unwrap();
        assert_eq!(evidence.effects.load(Ordering::SeqCst), 2);
        assert_eq!(evidence.models.load(Ordering::SeqCst), before);
    });
}

#[test]
fn omni_reopens_static_human_workflow_without_repeating_effect() {
    runtime().block_on(async {
        let evidence = Arc::new(Evidence::default());
        let registry = registry(evidence.clone());
        let document = system(&omni_source(&registry, true, true, None), &registry);
        let temporary = tempfile::tempdir().unwrap();
        let state = temporary.path().join("state");
        let host = open_host(&state, registry.clone()).await;
        let server = serve(&host).await;
        submit(&server, document.clone(), "omni-human").await;
        let execution_registry = prepared_registry(&host, &document);
        let supervisor = RunSupervisor::new(host.store().unwrap().clone());
        let first = tokio::time::timeout(
            Duration::from_secs(30),
            supervisor.execute_submitted(&execution_registry, "omni-human"),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            matches!(first, Some(RunOutcome::Paused { .. })),
            "{first:?}"
        );
        assert_eq!(evidence.effects.load(Ordering::SeqCst), 1);
        let requests = evidence.requests.lock().unwrap().clone();
        assert!(requests.iter().any(|r| {
            result(r, "messages").is_some_and(|v| v.to_string().contains("child-result"))
        }));
        let root_requests: Vec<_> = requests
            .iter()
            .filter(|r| r.tools.iter().any(|tool| tool.function.name == "assemble"))
            .collect();
        let observed = |r: &ModelRequest| {
            r.messages
                .iter()
                .filter_map(|message| match message {
                    Message::User { content }
                        if content.starts_with("Runtime resource observation") =>
                    {
                        Some(content.clone())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            root_requests.len(),
            3,
            "resource observation must not add model calls"
        );
        assert_eq!(requests.len(), 6, "three root + three child calls");
        assert!(
            observed(root_requests[0]).is_empty(),
            "empty default task adds no advisory"
        );
        assert_eq!(observed(root_requests[1]).len(), 1);
        assert!(observed(root_requests[1])[0].contains("\"child_calls\":1"));
        assert!(observed(root_requests[1])[0].contains("\"model_calls\":4"));
        assert_eq!(observed(root_requests[2]).len(), 1);
        assert!(
            requests
                .iter()
                .filter(|r| !r.tools.iter().any(|tool| tool.function.name == "assemble"))
                .all(|r| observed(r).is_empty()),
            "advisory is only attached to official Main Agent"
        );

        // Managed discovery may restore accepted constraints, but must never
        // drop a policy or governance floor added by the current host.
        for governance in [false, true] {
            let mut stricter = registry.clone();
            let required = ModuleRef::new("new-host-floor", "1");
            if governance {
                stricter.require_governance(required);
            } else {
                stricter.require_policy(required);
            }
            let error = supervisor
                .human_recovery_targets(&stricter, "omni-human")
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains("missing a current host floor"),
                "{error}"
            );
        }
        let recovery = get(&server, "/api/v1/runs/omni-human?view=recovery").await;
        let gates = recovery["human_gates"].as_array().unwrap();
        assert_eq!(gates.len(), 1, "{recovery}");
        let gate_id = gates[0]["gate_id"].as_str().unwrap().to_owned();
        assert_eq!(
            gates[0]["expected_request"]["question"],
            "Accept the child result?"
        );
        let action = json!({
            "action": "human",
            "gate_id": gate_id,
            "value": {"answer": "yes"},
            "idempotency_key": "answer-omni"
        });
        drop(supervisor);
        drop(execution_registry);
        drop(server);
        drop(host);
        let host = open_host(&state, registry).await;
        let server = serve(&host).await;
        assert_eq!(
            get(&server, "/api/v1/runs/omni-human?view=recovery").await,
            recovery
        );
        post(&server, "/api/v1/runs/omni-human/control", action.clone()).await;
        let registry = prepared_registry(&host, &document);
        let supervisor = RunSupervisor::new(host.store().unwrap().clone());
        let receipt = tokio::time::timeout(
            Duration::from_secs(30),
            supervisor.execute_managed_action(&registry, "answer-omni"),
        )
        .await
        .unwrap()
        .unwrap();
        let receipt = serde_json::to_value(receipt).unwrap();
        assert!(receipt["error"].is_null(), "{receipt}");
        assert_eq!(
            get(&server, "/api/v1/runs/omni-human").await["execution"]["status"],
            "completed"
        );
        assert_eq!(evidence.effects.load(Ordering::SeqCst), 1);
        let before = evidence.models.load(Ordering::SeqCst);
        let replayed = post(&server, "/api/v1/runs/omni-human/control", action).await;
        assert_eq!(replayed["record"], receipt);
        supervisor
            .execute_submitted(&registry, "omni-human")
            .await
            .unwrap();
        assert_eq!(evidence.effects.load(Ordering::SeqCst), 1);
        assert_eq!(evidence.models.load(Ordering::SeqCst), before);
    });
}
