use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use nofy_agent_executors::{
    declarative::{ConnectedHttpToolFactory, HttpResourceFactory},
    http::{HttpConnection, Method},
    resources::*,
};
use nofy_agent_runtime::{registry::*, *};
use nofy_tool::runtime::{ToolCallContext, ToolError};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

struct Secret(AtomicUsize);
#[async_trait::async_trait]
impl CredentialProvider for Secret {
    async fn resolve(&self, reference: &str, _: &ToolCallContext) -> Result<String, ToolError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        if reference == "revoked" {
            Err(ToolError::custom(
                "credential_unavailable",
                "credential revoked",
            ))
        } else {
            Ok("test-secret-not-in-config".into())
        }
    }
}
#[derive(Clone)]
struct HttpState {
    calls: Arc<AtomicUsize>,
}
async fn handler(
    State(state): State<HttpState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    state.calls.fetch_add(1, Ordering::SeqCst);
    if matches!(body["name"].as_str(), Some("before_tool" | "before_model")) {
        return Json(json!({"decision":"deny","reason":"HTTP hook denied"})).into_response();
    }
    if body["action"] == "slow" {
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    if body["action"] == "redirect" {
        return (
            StatusCode::TEMPORARY_REDIRECT,
            [("location", "http://127.0.0.1:1/escape")],
        )
            .into_response();
    }
    if body["action"] == "status" {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if body["action"] == "forbidden" {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"denied":true,"private":"must_not_escape"})),
        )
            .into_response();
    }
    if body["action"] == "unauthorized" {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if body["action"] == "forbidden_incomplete" {
        let body = axum::body::Body::from_stream(futures::stream::unfold(0u8, |step| async move {
            match step {
                0 => Some((
                    Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"partial")),
                    1,
                )),
                1 => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    Some((
                        Err(std::io::Error::other("injected response interruption")),
                        2,
                    ))
                }
                _ => None,
            }
        }));
        return (StatusCode::FORBIDDEN, body).into_response();
    }
    if body["action"] == "forbidden_large" {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"data":"X".repeat(1000)})),
        )
            .into_response();
    }
    if body["action"] == "large" {
        return Json(json!({"data":"X".repeat(1000)})).into_response();
    }
    Json(json!({"data":body,"authorized":headers.get("authorization").is_some()})).into_response()
}
struct Server {
    url: String,
    calls: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn server() -> Server {
    let calls = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/api/", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/api/tool", post(handler))
        .with_state(HttpState {
            calls: calls.clone(),
        });
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Server { url, calls, task }
}
fn http_resource_config(server: &Server) -> Value {
    json!({
        "base_url": server.url,
        "methods": ["POST"],
        "credential_refs": ["token", "revoked"],
    })
}
fn http_resource(server: &Server, secret: Arc<Secret>) -> ModuleInstance {
    let factory = HttpResourceFactory::new("v1", secret).unwrap();
    let config = http_resource_config(server);
    nofy_agent_runtime::settings::validate_json_schema(&factory.descriptor().config_schema)
        .unwrap();
    nofy_agent_runtime::settings::validate_json_value(&factory.descriptor().config_schema, &config)
        .unwrap();
    factory.build(&config, &BTreeMap::new()).unwrap()
}
fn http_config() -> Value {
    json!({"contract":{"name":"lookup","input_schema":{"type":"object","required":["action"],"properties":{"action":{"type":"string"}}},"output_schema":{"type":"object"}},"path":"tool","method":"POST","credential_ref":"token"})
}
fn build_http(resource: &ModuleInstance, config: Value) -> ToolEntry {
    let factory = ConnectedHttpToolFactory;
    nofy_agent_runtime::settings::validate_json_schema(&factory.descriptor().config_schema)
        .unwrap();
    nofy_agent_runtime::settings::validate_json_value(&factory.descriptor().config_schema, &config)
        .unwrap();
    let ModuleInstance::ToolPack(catalog) = factory
        .build(
            &config,
            &BTreeMap::from([("connection".into(), resource.clone())]),
        )
        .unwrap()
    else {
        panic!("tool pack required")
    };
    catalog.get(&catalog.names()[0]).unwrap().clone()
}
async fn call(
    entry: &ToolEntry,
    args: Value,
    context: ToolCallContext,
) -> Result<Value, ToolError> {
    entry
        .dispatch
        .call_terminal(
            nofy_tool::protocol::ToolId::new(&entry.definition.function.name).unwrap(),
            args,
            context,
        )
        .await
        .map(|output| output.value)
}

#[tokio::test]
async fn http_configuration_is_pure_then_executes_mapping_schema_and_live_credentials() {
    let server = server().await;
    let secret = Arc::new(Secret(AtomicUsize::new(0)));
    let resource = http_resource(&server, secret.clone());
    let mut config = http_config();
    config["input"] = json!({"kind":"object","fields":{"action":{"kind":"input","pointer":"/action"},"fixed":{"kind":"literal","value":7}}});
    config["contract"]["output_pointer"] = json!("/data");
    let entry = build_http(&resource, config.clone());
    assert_eq!(server.calls.load(Ordering::SeqCst), 0);
    assert_eq!(secret.0.load(Ordering::SeqCst), 0);
    assert!(
        !serde_json::to_string(&ConnectedHttpToolFactory.descriptor())
            .unwrap()
            .contains("test-secret")
    );
    assert!(!config.to_string().contains("test-secret"));
    let result = call(&entry, json!({"action":"ok"}), Default::default())
        .await
        .unwrap();
    assert_eq!(result, json!({"action":"ok","fixed":7}));
    assert_eq!(secret.0.load(Ordering::SeqCst), 1);
    assert!(call(&entry, json!({}), Default::default()).await.is_err());
    assert_eq!(server.calls.load(Ordering::SeqCst), 1);
    let mut revoked = http_config();
    revoked["credential_ref"] = json!("revoked");
    assert!(
        call(
            &build_http(&resource, revoked),
            json!({"action":"ok"}),
            Default::default()
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("revoked")
    );
    assert_eq!(server.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn http_admission_escape_unknown_options_and_output_failures_are_explicit() {
    let server = server().await;
    let resource = http_resource(&server, Arc::new(Secret(AtomicUsize::new(0))));
    let deps = BTreeMap::from([("connection".into(), resource.clone())]);
    assert!(
        ConnectedHttpToolFactory
            .build(&http_config(), &BTreeMap::new())
            .is_err()
    );
    for (field, value) in [
        ("path", json!("../outside")),
        ("path", json!("https://elsewhere.invalid/")),
        ("path", json!("%2e%2e/outside")),
        ("method", json!("GET")),
        ("credential_ref", json!("unadmitted")),
        ("unexpected", json!(true)),
    ] {
        let mut config = http_config();
        config[field] = value;
        assert!(
            ConnectedHttpToolFactory.build(&config, &deps).is_err(),
            "{config}"
        );
    }
    let entry = build_http(&resource, http_config());
    for action in ["redirect", "status"] {
        let error = call(&entry, json!({"action":action}), Default::default())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("status"));
        assert!(!error.contains("test-secret"));
    }
    let mut config = http_config();
    config["contract"]["max_output_bytes"] = json!(100);
    assert!(
        call(
            &build_http(&resource, config),
            json!({"action":"large"}),
            Default::default()
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("byte limit")
    );
    let mut config = http_config();
    config["contract"]["output_schema"] = json!({"type":"integer"});
    assert!(
        call(
            &build_http(&resource, config),
            json!({"action":"ok"}),
            Default::default()
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn http_timeout_and_cancellation_are_bounded_without_retry() {
    let server = server().await;
    let resource = http_resource(&server, Arc::new(Secret(AtomicUsize::new(0))));
    let mut config = http_config();
    config["contract"]["timeout_ms"] = json!(40);
    assert!(
        call(
            &build_http(&resource, config),
            json!({"action":"slow"}),
            Default::default()
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("timed out")
    );
    let entry = build_http(&resource, http_config());
    let token = tokio_util::sync::CancellationToken::new();
    let mut ctx = ToolCallContext::default();
    ctx.insert(nofy_tool::runtime::Cancellation(token.clone()));
    let run = tokio::spawn(async move { call(&entry, json!({"action":"slow"}), ctx).await });
    tokio::time::sleep(Duration::from_millis(30)).await;
    token.cancel();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), run)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("cancelled")
    );
    assert!(server.calls.load(Ordering::SeqCst) <= 2);
}

#[tokio::test]
async fn http_effect_receipts_distinguish_presend_and_unconfirmed_delivery() {
    let server = server().await;
    let resource = http_resource(&server, Arc::new(Secret(AtomicUsize::new(0))));
    let mut config = http_config();
    config["contract"]["effect"] = json!("non_idempotent");
    let entry = build_http(&resource, config.clone());
    let invalid = call(&entry, json!({}), Default::default())
        .await
        .unwrap_err();
    assert_eq!(
        invalid.details.as_ref().unwrap()["code"],
        "invalid_arguments"
    );
    assert_eq!(server.calls.load(Ordering::SeqCst), 0);
    let mut revoked = config.clone();
    revoked["credential_ref"] = json!("revoked");
    let rejected = call(
        &build_http(&resource, revoked),
        json!({"action":"ok"}),
        Default::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(
        rejected.details.as_ref().unwrap()["code"],
        "credential_unavailable"
    );
    assert_eq!(server.calls.load(Ordering::SeqCst), 0);
    // The server records an invocation before returning its failure.
    let unconfirmed = call(&entry, json!({"action":"status"}), Default::default())
        .await
        .unwrap_err();
    assert_eq!(
        unconfirmed.details.as_ref().unwrap()["code"],
        "effect_unknown"
    );
    assert_eq!(
        unconfirmed.details.as_ref().unwrap()["cause_code"],
        "http_status"
    );
    assert_eq!(
        unconfirmed.details.as_ref().unwrap()["cause_details"]["http_status"],
        503
    );
    assert_eq!(server.calls.load(Ordering::SeqCst), 1);
    config["contract"]["max_output_bytes"] = json!(100);
    let oversized = call(
        &build_http(&resource, config.clone()),
        json!({"action":"large"}),
        Default::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(
        oversized.details.as_ref().unwrap()["code"],
        "effect_unknown"
    );
    assert_eq!(
        oversized.details.as_ref().unwrap()["cause_code"],
        "output_limit"
    );
    assert_eq!(server.calls.load(Ordering::SeqCst), 2);
    config["contract"]["effect"] = json!("read_only");
    let read_error = call(
        &build_http(&resource, config),
        json!({"action":"status"}),
        Default::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(read_error.details.as_ref().unwrap()["code"], "http_status");
    assert_eq!(server.calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn complete_authorization_refusals_are_known_failures_but_not_no_effect_proof() {
    let server = server().await;
    let resource = http_resource(&server, Arc::new(Secret(AtomicUsize::new(0))));
    let mut config = http_config();
    config["contract"]["effect"] = json!("non_idempotent");
    let entry = build_http(&resource, config.clone());
    use nofy_tool::runtime::ToolErrorKind;
    for (action, status, kind) in [
        ("forbidden", 403, ToolErrorKind::PermissionDenied),
        ("unauthorized", 401, ToolErrorKind::Unauthorized),
    ] {
        let rejection = call(&entry, json!({"action":action}), Default::default())
            .await
            .unwrap_err();
        assert_eq!(rejection.kind, kind);
        let details = rejection.details.as_ref().unwrap();
        assert_eq!(details["code"], "http_status");
        assert_eq!(details["http_status"], status);
        assert_eq!(details["response_complete"], true);
        assert_eq!(details["effect"], "unverified_partial_effects");
        assert!(!details.to_string().contains("must_not_escape"));
    }
    let incomplete = call(
        &entry,
        json!({"action":"forbidden_incomplete"}),
        Default::default(),
    )
    .await
    .unwrap_err();
    let details = incomplete.details.as_ref().unwrap();
    assert_eq!(details["code"], "effect_unknown");
    assert_eq!(details["cause_code"], "http_transport");
    assert_eq!(details["cause_details"]["http_status"], 403);
    let unavailable = call(&entry, json!({"action":"status"}), Default::default())
        .await
        .unwrap_err();
    assert_eq!(
        unavailable.details.as_ref().unwrap()["code"],
        "effect_unknown"
    );
    assert_eq!(
        unavailable.details.as_ref().unwrap()["cause_details"]["http_status"],
        503
    );
    config["contract"]["max_output_bytes"] = json!(100);
    let oversized = call(
        &build_http(&resource, config),
        json!({"action":"forbidden_large"}),
        Default::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(
        oversized.details.as_ref().unwrap()["code"],
        "effect_unknown"
    );
    assert_eq!(
        oversized.details.as_ref().unwrap()["cause_code"],
        "output_limit"
    );
    assert_eq!(
        oversized.details.as_ref().unwrap()["cause_details"]["http_status"],
        403
    );
    assert_eq!(
        server.calls.load(Ordering::SeqCst),
        5,
        "no underlying request retried"
    );
}

struct ToolModel;
#[async_trait::async_trait]
impl Model for ToolModel {
    async fn complete(
        &self,
        request: ModelRequest,
        _: &RunContext,
    ) -> Result<ModelResponse, Error> {
        if request
            .messages
            .iter()
            .any(|m| matches!(m, Message::Tool { .. }))
        {
            return Ok(ModelResponse {
                output: "done".into(),
                ..Default::default()
            });
        }
        Ok(ModelResponse {
            tool_calls: vec![ToolCall {
                id: "http-1".into(),
                name: "lookup".into(),
                arguments: json!({"action":"ok"}),
            }],
            ..Default::default()
        })
    }
}
#[tokio::test]
async fn json_document_builds_an_agent_that_executes_http_without_kernel_changes() {
    let server = server().await;
    let mut host = ModuleRegistry::default();
    host.register_factory(Arc::new(
        HttpResourceFactory::new("v1", Arc::new(Secret(AtomicUsize::new(0)))).unwrap(),
    ))
    .unwrap();
    host.register_factory(Arc::new(ConnectedHttpToolFactory))
        .unwrap();
    host.register_factory(Arc::new(StaticPromptFactory))
        .unwrap();
    host.register_factory(Arc::new(InstanceFactory::new(
        "model.test",
        "v1",
        ModuleInstance::Model(Arc::new(ToolModel)),
    )))
    .unwrap();
    let document=serde_json::from_value(json!({"modules":[
        {"reference":{"id":"model","version":"1"},"factory":"model.test","config":{}},
        {"reference":{"id":"prompt","version":"1"},"factory":"prompt.static","config":{"text":"Use the configured tool"}},
        {"reference":{"id":"service","version":"1"},"factory":"resource.http","config":http_resource_config(&server)},
        {"reference":{"id":"http","version":"1"},"factory":"tool.http_connected","dependencies":{"connection":{"id":"service","version":"1"}},"config":http_config()}
    ],"agent":{"name":"configured","model":{"id":"model","version":"1"},"prompt":{"id":"prompt","version":"1"},"tool_packs":[{"id":"http","version":"1"}]}})).unwrap();
    let compiled = nofy_agent_runtime::compile::compile_document(document, &host).unwrap();
    assert_eq!(server.calls.load(Ordering::SeqCst), 0);
    let result = compiled
        .agent
        .invoke(RunInput::new("go"), RunContext::new("thread", "run"))
        .await
        .unwrap();
    assert!(matches!(result, RunOutcome::Completed { .. }));
    assert_eq!(server.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn configured_http_executors_are_real_typed_hook_handlers() {
    use nofy_agent_executors::hooks::ExecutorHookFactory;
    use nofy_agent_runtime::hooks::*;
    let server = server().await;
    let resource = http_resource(&server, Arc::new(Secret(AtomicUsize::new(0))));
    let mut config = http_config();
    config["contract"]["input_schema"] = json!({"type":"object"});
    let http_entry = build_http(&resource, config);
    let name = http_entry.definition.function.name.clone();
    let mut catalog = ToolCatalog::new();
    catalog.insert(http_entry).unwrap();
    let ModuleInstance::HookHandler(handler) = ExecutorHookFactory
        .build(
            &json!({"tool":name}),
            &BTreeMap::from([("executor".into(), ModuleInstance::ToolPack(catalog))]),
        )
        .unwrap()
    else {
        panic!("handler")
    };
    let subscription = Arc::new(
        HookRegistration::new(
            "executor-hook-v1".into(),
            EventCatalog::runtime().get("before_tool").unwrap().clone(),
            HookRule {
                event: "before_tool".into(),
                priority: 0,
                timeout_ms: 30_000,
                failure: FailurePolicy::Closed,
                matches: None,
            },
            handler,
        )
        .unwrap(),
    );
    let bus = HookBus::new(EventCatalog::runtime(), vec![subscription]).unwrap();
    let result = bus
        .emit(
            &runtime_owner(),
            "before_tool",
            "call",
            json!({"args":1}),
            &RunContext::new("thread", "run"),
        )
        .await
        .unwrap();
    assert!(matches!(result.control, HookDecision::Deny { .. }));
}

#[tokio::test]
async fn executor_hooks_obey_host_policy_and_budget_even_when_failure_is_open() {
    use nofy_agent_executors::hooks::ExecutorHookFactory;
    use nofy_agent_runtime::{governance::*, hooks::*};
    for (limit, deny_policy, expected) in [(0, false, 0), (1, true, 0), (1, false, 1)] {
        let server = server().await;
        let resource = http_resource(&server, Arc::new(Secret(AtomicUsize::new(0))));
        let mut config = http_config();
        config["contract"]["input_schema"] = json!({"type":"object"});
        let entry = build_http(&resource, config);
        let name = entry.definition.function.name.clone();
        let mut catalog = ToolCatalog::new();
        catalog.insert(entry).unwrap();
        let ModuleInstance::HookHandler(handler) = ExecutorHookFactory
            .build(
                &json!({"tool":name}),
                &BTreeMap::from([("executor".into(), ModuleInstance::ToolPack(catalog))]),
            )
            .unwrap()
        else {
            panic!("handler")
        };
        let registration = Arc::new(
            HookRegistration::new(
                "http-hook-1".into(),
                EventCatalog::runtime().get("before_model").unwrap().clone(),
                HookRule {
                    event: "before_model".into(),
                    priority: 0,
                    timeout_ms: 3000,
                    failure: FailurePolicy::Open,
                    matches: None,
                },
                handler,
            )
            .unwrap(),
        );
        let bus = HookBus::new(EventCatalog::runtime(), vec![registration]).unwrap();
        let ledger = Arc::new(InMemoryBudgetStore::default());
        let profile = Arc::new(
            GovernanceProfile::new(
                Arc::new(
                    InstalledBudget::install(
                        ledger.clone(),
                        BudgetLimits {
                            max_tool_calls: Some(limit),
                            ..Default::default()
                        },
                        "host-1",
                        1,
                    )
                    .unwrap(),
                ),
                BudgetLimits::default(),
                ModelRetryPolicy::default(),
            )
            .unwrap(),
        );
        let mut components = Components::default();
        components.models.insert("m".into(), Arc::new(ToolModel));
        components
            .prompts
            .insert("p".into(), Arc::new(StaticPrompt("test".into())));
        let mut agent = AgentBuilder::new("hook-budget")
            .model("m")
            .prompt("p")
            .compile(&components)
            .unwrap()
            .with_hooks(bus)
            .with_governance(profile.clone());
        if deny_policy {
            agent = agent
                .with_required_policy("deny-1", Arc::new(policy::ToolAllowList(BTreeSet::new())))
                .unwrap();
        }
        let outcome = agent
            .invoke(RunInput::new("go"), RunContext::new("thread", "run"))
            .await
            .unwrap();
        assert!(if limit == 0 {
            matches!(outcome, RunOutcome::BudgetExceeded { .. })
        } else {
            matches!(outcome, RunOutcome::Completed { .. })
        });
        assert_eq!(server.calls.load(Ordering::SeqCst), expected);
        let summary = ledger
            .inspect(&BudgetScope {
                root_run_id: "run".into(),
                identity: profile.identity().into(),
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(summary.used.tool_calls, expected as u64);
    }
}

struct LostHookAck {
    inner: InMemoryCheckpointer,
    fail: std::sync::atomic::AtomicBool,
}
#[async_trait::async_trait]
impl Checkpointer for LostHookAck {
    async fn load(&self, key: &str) -> Result<Option<Checkpoint>, Error> {
        self.inner.load(key).await
    }
    async fn save(
        &self,
        key: &str,
        expected: Option<u64>,
        checkpoint: Checkpoint,
    ) -> Result<(), Error> {
        if checkpoint.state.data.get("hook").is_some()
            && checkpoint
                .state
                .data
                .get("decision")
                .is_some_and(|value| !value.is_null())
            && self.fail.swap(false, Ordering::SeqCst)
        {
            return Err(Error::Checkpoint("lost hook completion ack".into()));
        }
        self.inner.save(key, expected, checkpoint).await
    }
}

#[tokio::test]
async fn executor_hook_without_durable_budget_receipts_never_replays_an_unknown_effect() {
    use nofy_agent_executors::hooks::ExecutorHookFactory;
    use nofy_agent_runtime::{governance::*, hooks::*};
    for governed in [false, true] {
        let server = server().await;
        let resource = http_resource(&server, Arc::new(Secret(AtomicUsize::new(0))));
        let mut config = http_config();
        config["contract"]["input_schema"] = json!({"type":"object"});
        let entry = build_http(&resource, config);
        let name = entry.definition.function.name.clone();
        let mut tools = ToolCatalog::new();
        tools.insert(entry).unwrap();
        let ModuleInstance::HookHandler(handler) = ExecutorHookFactory
            .build(
                &json!({"tool":name}),
                &BTreeMap::from([("executor".into(), ModuleInstance::ToolPack(tools))]),
            )
            .unwrap()
        else {
            panic!("handler")
        };
        let registration = Arc::new(
            HookRegistration::new(
                "volatile-hook".into(),
                EventCatalog::runtime().get("before_model").unwrap().clone(),
                HookRule {
                    event: "before_model".into(),
                    priority: 0,
                    timeout_ms: 3000,
                    failure: FailurePolicy::Closed,
                    matches: None,
                },
                handler,
            )
            .unwrap(),
        );
        let bus = HookBus::new(EventCatalog::runtime(), vec![registration]).unwrap();
        let mut components = Components::default();
        components
            .models
            .insert("model".into(), Arc::new(ToolModel));
        components
            .prompts
            .insert("prompt".into(), Arc::new(StaticPrompt("test".into())));
        let checkpoint = Arc::new(LostHookAck {
            inner: InMemoryCheckpointer::default(),
            fail: std::sync::atomic::AtomicBool::new(true),
        });
        let mut agent = AgentBuilder::new("volatile-hook-agent")
            .model("model")
            .prompt("prompt")
            .compile(&components)
            .unwrap()
            .with_hooks(bus)
            .with_checkpointer(checkpoint);
        if governed {
            let resource = InstalledBudget::install(
                Arc::new(InMemoryBudgetStore::default()),
                BudgetLimits::default(),
                "volatile",
                1,
            )
            .unwrap();
            agent = agent.with_governance(Arc::new(
                GovernanceProfile::new(
                    Arc::new(resource),
                    BudgetLimits::default(),
                    ModelRetryPolicy::default(),
                )
                .unwrap(),
            ));
        }
        assert!(
            agent
                .invoke(RunInput::new("go"), RunContext::new("thread", "run"))
                .await
                .unwrap_err()
                .to_string()
                .contains("lost hook completion ack")
        );
        assert_eq!(server.calls.load(Ordering::SeqCst), 1);
        let outcome = agent
            .invoke(RunInput::resume(), RunContext::new("thread", "run"))
            .await
            .unwrap();
        let RunOutcome::Paused { reason, .. } = outcome else {
            panic!("{outcome:?}")
        };
        assert_eq!(reason["kind"], "uncertain_hook");
        assert_eq!(server.calls.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn http_connection_and_resource_block_plaintext_remote_credentials_and_ssrf_ips() {
    use nofy_agent_executors::declarative::HttpResourceFactory;

    let secret = Arc::new(Secret(AtomicUsize::new(0)));
    assert!(
        HttpConnection::install(
            "http://example.invalid/api/",
            "v1",
            BTreeSet::from([Method::Post]),
            BTreeSet::from(["token".into()]),
            secret.clone(),
        )
        .is_err()
    );
    assert!(
        HttpConnection::install(
            "http://169.254.169.254/latest/",
            "v1",
            BTreeSet::from([Method::Get]),
            BTreeSet::new(),
            secret.clone(),
        )
        .is_err()
    );
    assert!(
        HttpConnection::install(
            "https://10.0.0.1/api/",
            "v1",
            BTreeSet::from([Method::Get]),
            BTreeSet::new(),
            secret.clone(),
        )
        .is_err()
    );
    assert!(
        HttpConnection::install_with_policy(
            "http://example.invalid/api/",
            "v1",
            BTreeSet::from([Method::Post]),
            BTreeSet::from(["token".into()]),
            secret.clone(),
            true,
            false,
        )
        .is_ok()
    );

    let resource_factory = HttpResourceFactory::new("policy-test", secret).unwrap();
    assert!(
        resource_factory
            .build(
                &json!({"base_url": "http://example.invalid/api/", "methods": ["POST"], "credential_refs": ["TOKEN"]}),
                &BTreeMap::new()
            )
            .is_err()
    );
    assert!(
        resource_factory
            .build(
                &json!({"base_url": "http://169.254.169.254/latest/", "methods": ["GET"]}),
                &BTreeMap::new()
            )
            .is_err()
    );
    assert!(
        resource_factory
            .build(
                &json!({"base_url": "http://example.invalid/api/", "methods": ["POST"], "credential_refs": ["TOKEN"], "allow_insecure_http": true}),
                &BTreeMap::new()
            )
            .is_ok()
    );
    assert!(
        resource_factory
            .build(
                &json!({"base_url": "https://10.0.0.1/api/", "methods": ["GET"], "allow_private_networks": true}),
                &BTreeMap::new()
            )
            .is_ok()
    );
}
