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
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

const TOKEN: &str = "omni-fixture-administrator-token-00000001";
#[derive(Default)]
struct Evidence {
    archive_mode: bool,
    capture_only: bool,
    experience_mode: bool,
    native_mode: bool,
    native_route_changed: AtomicBool,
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
        if self.0.archive_mode {
            return nofy_tool::runtime::terminal_only(Ok(TypedToolOutput {
                tool_id: id,
                direct_result_proof: None,
                value: json!({"count":count,"internal":"ARCHIVE-HIDDEN-BUSINESS"}),
                model_output: vec![nofy_tool::runtime::ContentBlock::Text {
                    text: format!(
                        "observed row {count}: {}",
                        "ARCHIVE-VISIBLE-PROOF ".repeat(300)
                    ),
                }],
            }));
        }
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
    fn native_epoch_identity(&self) -> Result<Option<String>, Error> {
        Ok(self.0.native_mode.then(|| {
            if self.0.native_route_changed.load(Ordering::SeqCst) {
                "fixture-chat-native-v2".into()
            } else {
                "fixture-chat-native-v1".into()
            }
        }))
    }
    async fn validate_live_history(&self, messages: &[Message]) -> Result<(), Error> {
        if messages
            .iter()
            .any(|m| matches!(m, Message::Opaque { provider, .. } if provider != "fixture-chat/v1"))
        {
            return Err(Error::Composition("foreign fixture native history".into()));
        }
        Ok(())
    }
    async fn certify_native_epoch(
        &self,
        exchange: &model::native_epoch::ClosedNativeExchange,
        _: &RunContext,
    ) -> Result<Option<model::native_epoch::NativeEpochCertificate>, Error> {
        if !self.0.native_mode
            || exchange.producer_adapter_identity.as_deref() != Some("fixture-chat-native-v1")
        {
            return Ok(None);
        }
        let [Message::Opaque { provider, value }] = exchange.native_messages.as_slice() else {
            return Ok(None);
        };
        if provider != "fixture-chat/v1" {
            return Ok(None);
        }
        Ok(Some(model::native_epoch::NativeEpochCertificate {
            source_digest: exchange.source_digest.clone(),
            adapter_identity: "fixture-chat-native-v1".into(),
            assistant_text: value["content"].as_str().unwrap().to_owned(),
        }))
    }
    async fn complete(
        &self,
        request: ModelRequest,
        _: &RunContext,
    ) -> Result<ModelResponse, Error> {
        self.0.models.fetch_add(1, Ordering::SeqCst);
        self.0.requests.lock().unwrap().push(request.clone());
        if self.0.capture_only {
            return Ok(ModelResponse {
                output: "captured".into(),
                ..Default::default()
            });
        }
        if self.0.experience_mode {
            let advertised = request
                .tools
                .iter()
                .any(|t| t.function.name == "task_experience");
            if result(&request, "initial-observation").is_none() {
                assert!(
                    !advertised,
                    "ordinary initial request must not advertise a lesson tool before any evidence"
                );
                return Ok(call("initial-observation", "count_effect", json!({})));
            }
            assert!(advertised);
            if result(&request, "list-observations").is_none() {
                return Ok(call(
                    "list-observations",
                    "task_experience",
                    json!({"action":"evidence"}),
                ));
            }
            let evidence_id =
                result(&request, "list-observations").unwrap()["value"]["items"][0]["id"].clone();
            if result(&request, "propose-working-lesson").is_none() {
                return Ok(call(
                    "propose-working-lesson",
                    "task_experience",
                    json!({"action":"propose","lesson":"count_effect is an acknowledged counted operation","applies_when":"next independent counted subgoal","evidence_ids":[evidence_id]}),
                ));
            }
            if result(&request, "reuse-working-lesson").is_none() {
                return Ok(call(
                    "reuse-working-lesson",
                    "task_experience",
                    json!({"action":"lessons"}),
                ));
            }
            let current = &result(&request, "reuse-working-lesson").unwrap()["value"]["items"][0];
            assert_eq!(
                current["lesson"],
                "count_effect is an acknowledged counted operation"
            );
            assert_eq!(current["authority"], "model_proposal");
            if result(&request, "second-subgoal").is_none() {
                return Ok(call("second-subgoal", "count_effect", json!({})));
            }
            return Ok(ModelResponse {
                output: "used a working lesson across two subgoals".into(),
                ..Default::default()
            });
        }
        if self.0.archive_mode {
            if request.tools.is_empty() {
                let encoded = serde_json::to_string(&request).unwrap();
                assert!(
                    !encoded.contains("ARCHIVE-HIDDEN-BUSINESS")
                        && !encoded.contains("NATIVE-HIDDEN-REASONING"),
                    "summary may not receive hidden raw value"
                );
                return Ok(ModelResponse {
                    output: "Observed fixture rows; preserve original evidence and constraints."
                        .into(),
                    ..Default::default()
                });
            }
            let count = self.0.effects.load(Ordering::SeqCst);
            if count < 8 {
                let mut response = call(&format!("large-{count}"), "count_effect", json!({}));
                if self.0.native_mode {
                    response.messages = vec![Message::Opaque {
                        provider: "fixture-chat/v1".into(),
                        value: json!({"role":"assistant","content":"Read committed row","reasoning_content":"NATIVE-HIDDEN-REASONING ".repeat(320),"tool_calls":response.tool_calls}),
                    }];
                    response.info.stop_reason = Some("tool_calls".into());
                    response.info.provider =
                        json!({"_model_runtime":{"native_epoch_adapter":"fixture-chat-native-v1"}});
                }
                return Ok(response);
            }
            let followup=request.messages.iter().any(|m|matches!(m,Message::User{content} if content.ends_with("recall archive continuity follow-up")));
            let recall_id = if followup {
                "recall-followup"
            } else {
                "recall-main"
            };
            if let Some(recalled) = result(&request, recall_id) {
                let encoded = recalled.to_string();
                assert!(encoded.contains("ARCHIVE-VISIBLE-PROOF"));
                assert!(!encoded.contains("ARCHIVE-HIDDEN-BUSINESS"));
                return Ok(ModelResponse {
                    output: "archive continuity verified".into(),
                    ..Default::default()
                });
            }
            let native_note = if followup && self.0.native_mode {
                request.messages.iter().find_map(|m| match m {
                    Message::Assistant { content, .. }
                        if content.contains("Nofy historical working note") =>
                    {
                        Some((content.as_str(), 2))
                    }
                    _ => None,
                })
            } else {
                None
            };
            if followup && self.0.native_mode {
                assert!(
                    native_note.is_some(),
                    "automatic context planning must consolidate certified historical work"
                );
            }
            let (note, offset) = native_note
                .or_else(|| {
                    request.messages.iter().find_map(|message| match message {
                        Message::Assistant { content, .. }
                            if content.contains("original source ") =>
                        {
                            Some((content.as_str(), 1))
                        }
                        Message::Tool { content, .. } => content
                            .as_str()
                            .filter(|value| value.contains("original source "))
                            .map(|value| (value, 0)),
                        _ => None,
                    })
                })
                .expect("managed Main must carry a model-visible context source");
            let digest = note
                .split("original source ")
                .nth(1)
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap();
            assert!(
                request
                    .tools
                    .iter()
                    .any(|tool| tool.function.name == "context_evidence")
            );
            if followup && self.0.native_mode {
                match result(&request, "search-original") {
                    None => {
                        return Ok(call(
                            "search-original",
                            "context_evidence",
                            json!({"operation":"search","query":"archive-visible-proof","source_digest":digest,"page_items":1}),
                        ));
                    }
                    Some(hit) => {
                        let hit = &hit["value"]["matches"][0];
                        assert_eq!(hit["source_digest"], digest);
                        assert_eq!(hit["message_offset"], 2);
                        let fragment = hit["json_fragment"].as_str().unwrap();
                        assert!(
                            fragment.contains("ARCHIVE-VISIBLE-PROOF")
                                && !fragment.contains("ARCHIVE-HIDDEN-BUSINESS")
                        );
                    }
                }
                // Reproduce the actual paid L7 regression: the model first
                // mistakes the raw absolute source index for a relative one.
                match result(&request, "recall-bad-offset") {
                    None => {
                        return Ok(call(
                            "recall-bad-offset",
                            "context_evidence",
                            json!({"source_digest":digest,"message_offset":9999,"page_bytes":256}),
                        ));
                    }
                    Some(error) => {
                        assert_eq!(error["details"]["code"], "evidence_selection_invalid");
                        assert!(error["details"]["message_count"].as_u64().unwrap() > 8);
                        assert!(request.messages.iter().any(|m| matches!(m,
                            Message::Tool {call_id,is_error:true,..} if call_id=="recall-bad-offset")));
                    }
                }
            }
            return Ok(call(
                recall_id,
                "context_evidence",
                json!({"source_digest":digest,"message_offset":offset,"pointer":"/content/model_output/0/text","page_bytes":256}),
            ));
        }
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
    assert_eq!(packages.len(), 18);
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
    let mut source = templates().get("main-agent", None, None).unwrap();
    assert_eq!(imports(&source).unwrap().len(), 15);
    assert!(imports(&source).unwrap().contains_key("media-view"));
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
    for (alias, package, bindings) in [
        (
            "delegate",
            "main-agent-delegate",
            json!({"model":"model","tools":"child-tools"}),
        ),
        (
            "assembly",
            "dynamic-assembly",
            json!({"model":"model","tools":"child-tools"}),
        ),
        ("compaction", "context-compaction", json!({"model":"model"})),
    ] {
        // Rebind the exact artifact already pinned by the official template.
        // Do not silently substitute a historical or latest package version.
        let pinned = imports(&source).unwrap()[alias].clone();
        assert_eq!(pinned.name, package);
        let parameters = pinned.parameters.clone();
        use_package(
            &mut source,
            &store.package("nofy", package, &pinned.version).unwrap(),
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
        .get("main-agent", None, Some("assistant"))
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
    // The complete official provider is now schema-only: the pinned native
    // implementation belongs to the kernel, not a bundled script.
    let modules = document["modules"].as_array().unwrap();
    let protocol = modules
        .iter()
        .find(|m| m["reference"]["id"] == "provider.protocol")
        .unwrap();
    assert_eq!(protocol["config"]["native_codec"], "chat_completions_v2");
    assert_eq!(protocol["config"]["source"]["kind"], "native");
    assert!(protocol["config"]["source"].get("entries").is_none());
    let artifact = modules
        .iter()
        .find(|m| m["reference"]["id"] == "provider.artifact")
        .unwrap();
    let files = artifact["config"]["bundle"]["files"].as_object().unwrap();
    assert_eq!(files.len(), 1);
    assert!(files.contains_key("parameters.schema.json"));
    assert!(!encoded.contains("chat_completions.rhai"));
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
        if self.0.capture_only {
            return Ok(ModelResponse {
                output: "captured".into(),
                ..Default::default()
            });
        }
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

#[test]
fn main_agent_archives_committed_sources_and_recalls_after_host_reopen_in_next_turn() {
    archive_continuity(false);
}

#[test]
fn main_agent_automatically_retires_proven_native_history_and_recalls_after_reopen() {
    archive_continuity(true);
}

fn archive_continuity(native_mode: bool) {
    runtime().block_on(async {
        let evidence=Arc::new(Evidence{archive_mode:true,native_mode,..Default::default()});
        let registry=registry(evidence.clone());
        let kinds=kinds(&registry);
        let mut source=omni_source(&registry,true,true,None);
        let configure:PatchOp=serde_json::from_value(json!({
            "op":"configure","agent":"main","settings":{
                "allowed_tools":["count_effect","context_evidence"],
                "context_window":if native_mode {65536} else {16384},
                "compaction_threshold_percent":if native_mode {12} else {25},
                "model_settings":{"max_output_tokens":512,"stream":false},
                "compaction_model_settings":{"max_output_tokens":1024,"stream":false}
            }
        })).unwrap();
        let direct_effect:PatchOp=serde_json::from_value(json!({"op":"upsert_module","module_id":"effect","factory":"host.main_fixture_effect","config":{},"agent":"main","slot":"tool_packs"})).unwrap();
        patch(&mut source,&[configure,direct_effect],&kinds,|_,_,_|unreachable!("no package resolution")).unwrap();
        let document=system(&source,&registry);
        let temporary=tempfile::tempdir().unwrap();
        let state_dir=temporary.path().join("state");
        let host=open_host(&state_dir,registry.clone()).await;
        let server=serve(&host).await;
        let release=post(&server,"/api/v1/releases/deploy",json!({"mode":"publish","source":{"document":document.clone()}})).await["release"].clone();
        post(&server,"/api/v1/runs",json!({"run_id":"archive-one","thread_id":"archive-thread","system":document["name"],"release":release,"program":"main","text":"archive continuity","attachments":[]})).await;
        let execution_registry=prepared_registry(&host,&document);
        let supervisor=RunSupervisor::new(host.store().unwrap().clone());
        let first=tokio::time::timeout(Duration::from_secs(45),supervisor.execute_submitted(&execution_registry,"archive-one")).await.unwrap().unwrap();
        let Some(RunOutcome::Completed{state:first_state,..})=first else {panic!("first archive run did not complete")};
        assert_eq!(first_state.output,"archive continuity verified");
        if native_mode {
            assert_eq!(first_state.native_exchanges.len(),8);
            assert_eq!(first_state.native_scope_proofs.len(),8);
            assert!(first_state.historical_context_scopes.is_empty());
            assert!(first_state.native_epoch_projections.is_empty(),"do not retire current native reasoning turn");
        }
        assert!(!first_state.context_progress.active_projections.is_empty());
        assert!(serde_json::to_string(&first_state.messages).unwrap().contains("ARCHIVE-HIDDEN-BUSINESS"));
        let digest=first_state.context_progress.active_projections[0].source_digest.clone();
        assert_eq!(evidence.effects.load(Ordering::SeqCst),8);
        drop(supervisor);drop(server);drop(host);
        let host=open_host(&state_dir,registry.clone()).await;
        let server=serve(&host).await;
        post(&server,"/api/v1/runs",json!({"run_id":"archive-two","thread_id":"archive-thread","system":document["name"],"release":release,"program":"main","text":if native_mode {"/compact recall archive continuity follow-up"} else {"recall archive continuity follow-up"},"attachments":[]})).await;
        let execution_registry=prepared_registry(&host,&document);
        let supervisor=RunSupervisor::new(host.store().unwrap().clone());
        let next=tokio::time::timeout(Duration::from_secs(45),supervisor.execute_submitted(&execution_registry,"archive-two")).await.unwrap_or_else(|e| { let history=evidence.requests.lock().unwrap(); let tail=history.iter().rev().take(8).map(|r| (r.tools.len(),r.messages.iter().filter_map(|m| match m {Message::Tool{call_id,is_error,..}=>Some((call_id.clone(),*is_error)),_=>None}).collect::<Vec<_>>())).collect::<Vec<_>>(); panic!("archive-two timeout: {e}, request count {}, tail {tail:?}",history.len()) }).unwrap();
        let Some(RunOutcome::Completed{state:next_state,..})=next else {panic!("follow-up archive run did not complete")};
        assert_eq!(next_state.output,"archive continuity verified");
        assert_eq!(next_state.context_progress.active_projections[0].source_digest,digest);
        if native_mode {
            assert!(!next_state.historical_context_scopes.is_empty());
            assert_eq!(next_state.native_scope_proofs.len(),8);
            assert!(next_state.messages.iter().any(|m| matches!(m, Message::Tool {call_id,is_error:true,..} if call_id=="recall-bad-offset")));
            assert!(next_state.messages.iter().any(|m| matches!(m, Message::Tool {call_id,is_error:false,..} if call_id=="recall-followup")));
            let raw=serde_json::to_string(&next_state.messages).unwrap();
            assert!(raw.contains("NATIVE-HIDDEN-REASONING"));
            assert!(raw.contains("ARCHIVE-HIDDEN-BUSINESS"));
            let projected=context_policy::projected_messages(&next_state).unwrap();
            assert!(projected.iter().any(|m| matches!(m,Message::Assistant{content,..} if content.contains("Nofy historical working note"))));
            assert!(projected.iter().filter(|m|matches!(m,Message::Opaque{..})).count()<8);
            // An already certified view survives another actual Host reopen,
            // but an incompatible adapter must pause before *any* model work,
            // including new compaction, and preserve its authoritative source.
            let proof = next_state.native_scope_proofs[0].certificate.clone();
            let preserved_scope = serde_json::to_value(&next_state.historical_context_scopes).unwrap();
            drop(supervisor); drop(server); drop(host);
            evidence.native_route_changed.store(true,Ordering::SeqCst);
            let before=evidence.models.load(Ordering::SeqCst);
            let host=open_host(&state_dir, registry.clone()).await;
            let server=serve(&host).await;
            post(&server,"/api/v1/runs",json!({"run_id":"archive-three","thread_id":"archive-thread","system":document["name"],"release":release,"program":"main","text":"/compact route changed","attachments":[]})).await;
            let execution_registry=prepared_registry(&host,&document);
            let supervisor=RunSupervisor::new(host.store().unwrap().clone());
            let third=tokio::time::timeout(Duration::from_secs(45),supervisor.execute_submitted(&execution_registry,"archive-three")).await.unwrap().unwrap();
            let Some(RunOutcome::Paused{state:third_state,reason})=third else {panic!("incompatible adapter must pause")};
            assert_eq!(reason["kind"],"native_epoch_adapter_changed");
            assert_eq!(third_state.native_scope_proofs[0].certificate,proof);
            assert_eq!(serde_json::to_value(&third_state.historical_context_scopes).unwrap(),preserved_scope);
            assert_eq!(before,evidence.models.load(Ordering::SeqCst),"no provider sampling on identity change");
        }
        assert_eq!(evidence.effects.load(Ordering::SeqCst),8);
    });
}

#[test]
fn canonical_main_uses_task_local_experience_module_without_extra_learner() {
    runtime().block_on(async {
        let evidence=Arc::new(Evidence{experience_mode:true,..Default::default()});
        let registry=registry(evidence.clone());
        let kinds=kinds(&registry);
        let mut source=omni_source(&registry,true,true,None);
        let configure:PatchOp=serde_json::from_value(json!({"op":"configure","agent":"main","settings":{
            "allowed_tools":["count_effect","task_experience"]
        }})).unwrap();
        let direct_effect:PatchOp=serde_json::from_value(json!({"op":"upsert_module","module_id":"effect","factory":"host.main_fixture_effect","config":{},"agent":"main","slot":"tool_packs"})).unwrap();
        patch(&mut source,&[configure,direct_effect],&kinds,|_,_,_|unreachable!("no package resolution")).unwrap();
        let document=system(&source,&registry);
        let temp=tempfile::tempdir().unwrap();
        let host=open_host(&temp.path().join("state"),registry.clone()).await;
        let server=serve(&host).await;
        let release=post(&server,"/api/v1/releases/deploy",json!({"mode":"publish","source":{"document":document.clone()}})).await["release"].clone();
        post(&server,"/api/v1/runs",json!({"run_id":"experience-run","thread_id":"experience-thread","system":document["name"],"release":release,"program":"main","text":"two related subgoals","attachments":[]})).await;
        let supervisor=RunSupervisor::new(host.store().unwrap().clone());
        let execution_registry=prepared_registry(&host,&document);
        let outcome=tokio::time::timeout(Duration::from_secs(45),supervisor.execute_submitted(&execution_registry,"experience-run")).await.unwrap().unwrap();
        let Some(RunOutcome::Completed{state,..})=outcome else{panic!("main experience case not completed")};
        assert_eq!(state.output,"used a working lesson across two subgoals");
        assert_eq!(state.committed_tool_evidence.len(),5);
        assert_eq!(evidence.effects.load(Ordering::SeqCst),2);
        assert_eq!(evidence.models.load(Ordering::SeqCst),6);
        assert_eq!(state.messages.iter().filter(|m|matches!(m,Message::Tool {is_error:true,..})).count(),0);
    });
}

#[test]
fn main_agent_tier_b_tool_catalog_eliminates_duplication_without_hiding_tools() {
    runtime().block_on(async {
        for (label, with_workspace) in [
            ("default_no_workspace", false),
            ("workspace_and_command_enabled", true),
        ] {
            let evidence = Arc::new(Evidence {
                capture_only: true,
                ..Default::default()
            });
            let registry = registry(evidence.clone());
            let kinds = kinds(&registry);
            let mut source = omni_source(&registry, false, false, None);
            let temp = tempfile::tempdir().unwrap();
            if with_workspace {
                let single_preflight = nofy_sandbox::ProcessSandboxConfig {
                    processes: nofy_sandbox::SandboxProcesses::Single,
                    ..Default::default()
                }
                .preflight();
                let namespace_preflight = nofy_sandbox::ProcessSandboxConfig {
                    backend: nofy_sandbox::SandboxBackend::Namespace,
                    processes: nofy_sandbox::SandboxProcesses::Tree,
                    ..Default::default()
                }
                .preflight();
                if let Err(err) = single_preflight.and(namespace_preflight) {
                    assert_ne!(
                        std::env::var("NOFY_REQUIRE_SANDBOX").as_deref(),
                        Ok("1"),
                        "{err}"
                    );
                    nofy_test_support::capability::skip(
                        "confined workspace and namespace command isolation",
                        &err.to_string(),
                    );
                    continue;
                }
                let workspace_dir = temp.path().join("workspace");
                std::fs::create_dir_all(&workspace_dir).unwrap();
                let workspace_dir = std::fs::canonicalize(&workspace_dir).unwrap();
                let executable = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
                let exec_dir = executable.parent().unwrap().to_path_buf();
                let env_cfg = json!({
                    "executable": executable,
                    "prefix_args": [],
                    "env": {"LANG": "C.UTF-8"},
                    "paths": [{"path": exec_dir, "execute": true}]
                });
                let configure: PatchOp = serde_json::from_value(json!({
                    "op": "configure",
                    "agent": "main",
                    "settings": {
                        "workspace_enabled": true,
                        "command_enabled": true,
                        "command_isolation": "namespace",
                        "workspace": workspace_dir,
                        "workspace_environment": env_cfg,
                        "command_environment": env_cfg
                    }
                }))
                .unwrap();
                patch(&mut source, &[configure], &kinds, |_, _, _| {
                    unreachable!("no package resolution")
                })
                .unwrap();
            }
            let document = system(&source, &registry);
            let host = open_host(&temp.path().join("state"), registry.clone()).await;
            let server = serve(&host).await;
            let release = post(
                &server,
                "/api/v1/releases/deploy",
                json!({"mode": "publish", "source": {"document": document.clone()}}),
            )
            .await["release"]
                .clone();
            post(
                &server,
                "/api/v1/runs",
                json!({
                    "run_id": format!("measure-{label}"),
                    "thread_id": format!("measure-thread-{label}"),
                    "system": document["name"],
                    "release": release,
                    "program": "main",
                    "text": "hello",
                    "attachments": []
                }),
            )
            .await;
            let supervisor = RunSupervisor::new(host.store().unwrap().clone());
            let execution_registry = prepared_registry(&host, &document);
            let outcome = tokio::time::timeout(
                Duration::from_secs(45),
                supervisor.execute_submitted(&execution_registry, &format!("measure-{label}")),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(matches!(outcome, Some(RunOutcome::Completed { .. })));

            let requests = evidence.requests.lock().unwrap();
            let req = requests.first().expect("captured initial model request");
            let prompt_bytes = match req.messages.first() {
                Some(Message::System { content }) => content.len(),
                other => panic!("expected initial system prompt message, got {other:?}"),
            };
            let tools_json = serde_json::to_string(&req.tools).unwrap();
            let mut names: Vec<&str> = req
                .tools
                .iter()
                .map(|t| t.function.name.as_str())
                .collect();
            names.sort_unstable();

            let expected_default = vec![
                "agent_messages",
                "ask_user",
                "assemble",
                "nofy_package_init",
                "nofy_package_list",
                "nofy_run_control",
                "nofy_run_input",
                "nofy_run_inspect",
                "nofy_run_list",
                "nofy_run_start",
                "nofy_run_wait",
                "nofy_schema",
                "task",
            ];
            let mut expected = expected_default;
            if with_workspace {
                expected.extend([
                    "edit_file",
                    "list_files",
                    "make_directory",
                    "read_file",
                    "run_command",
                    "search_files",
                    "write_file",
                ]);
                expected.sort_unstable();
            }
            assert_eq!(names, expected, "{label}: no tools may be hidden");

            let assemble = req
                .tools
                .iter()
                .find(|t| t.function.name == "assemble")
                .unwrap();
            let assemble_desc = assemble.function.description.as_deref().unwrap();
            assert!(assemble_desc.contains("Available dependencies: "));
            assert!(assemble_desc.contains(". Local modules"));
            assert!(assemble_desc.contains("nofy_schema"));
            assert!(assemble_desc.contains("tool.dynamic_assembly"));
            assert!(!assemble_desc.contains("Example workflow"));
            assert!(!assemble_desc.contains("Example agent"));

            let run_start = req
                .tools
                .iter()
                .find(|t| t.function.name == "nofy_run_start")
                .unwrap();
            assert!(
                run_start.function.parameters.get("allOf").is_none(),
                "{label}: nofy_run_start must not duplicate already-advertised attached target schemas: {}",
                run_start.function.parameters
            );
            assert!(
                run_start.function.parameters["properties"]["arguments"]
                    .get("properties")
                    .is_none(),
                "{label}: nofy_run_start arguments must stay generic when all attached targets are advertised top-level"
            );

            let run_control = req
                .tools
                .iter()
                .find(|t| t.function.name == "nofy_run_control")
                .unwrap();
            assert_eq!(
                run_control.function.parameters["properties"]["action"]["enum"],
                json!(["cancel", "resume", "retry_model"])
            );
            for operator_only in [
                "approval_id",
                "allow",
                "gate_id",
                "limits",
                "reconcile_kind",
                "value",
            ] {
                assert!(
                    run_control.function.parameters["properties"]
                        .get(operator_only)
                        .is_none(),
                    "{label}: operator-only field `{operator_only}` should not be advertised in-process"
                );
            }

            let assemble_json = serde_json::to_string(assemble).unwrap();
            let run_start_json = serde_json::to_string(run_start).unwrap();
            let run_control_json = serde_json::to_string(run_control).unwrap();
            assert!(
                prompt_bytes < 4_000,
                "{label}: prompt unexpectedly bloated to {prompt_bytes} bytes"
            );
            assert!(
                assemble_json.len() < 2_000,
                "{label}: assemble unexpectedly bloated to {} bytes",
                assemble_json.len()
            );
            assert!(
                run_start_json.len() < 1_000,
                "{label}: nofy_run_start unexpectedly bloated to {} bytes",
                run_start_json.len()
            );
            assert!(
                run_control_json.len() < 650,
                "{label}: nofy_run_control unexpectedly bloated to {} bytes",
                run_control_json.len()
            );
            let tool_budget = if with_workspace { 14_500 } else { 9_500 };
            assert!(
                tools_json.len() < tool_budget,
                "{label}: tool catalog unexpectedly bloated to {} bytes (budget {tool_budget})",
                tools_json.len()
            );
        }
    });
}
