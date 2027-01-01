//! Exercise the shipped source packages, their real HTTP effects and Human API.
use super::*;
use nofy_agent_project::{FactoryKinds, Source, build, repository::*};

mod human {
    use super::*;
    pub(super) fn r(id: &str) -> Value {
        json!({"id":id,"version":"1"})
    }
    pub(super) fn source(url: &str) -> Value {
        let graph = json!({"host":{"name":"review-host"},"entry":r("review"),"tool_runtimes":[{"reference":r("effects"),"definition":{"name":"effects","tool_packs":[r("effect")]}}],"workflows":[{
            "reference":r("review"),"input_schema":{"type":"object","required":["question"],"properties":{"question":{"type":"string"}},"additionalProperties":false},"output_schema":{"type":"boolean"},
            "nodes":[
                {"id":"before","input":{"from":"literal","value":{}},"action":{"kind":"tool","runtime":r("effects"),"tool":"effect"}},
                {"id":"human","needs":["before"],"input":{"from":"input"},"action":{"kind":"human","response_schema":{"type":"boolean"}}},
                {"id":"after","needs":["human"],"input":{"from":"literal","value":{}},"action":{"kind":"tool","runtime":r("effects"),"tool":"effect"}}
            ],"output":{"from":"node","node":"human"}
        }]});
        json!({"schema_version":1,"name":"human-system","modules":[
            {"reference":r("connection"),"factory":"resource.http","config":{"base_url":format!("{url}/service/"),"methods":["POST"]}},
            {"reference":r("effect"),"factory":"tool.http_connected","config":{"contract":{"name":"effect"},"path":"effect","method":"POST"},"dependencies":{"connection":r("connection")}},
            {"reference":r("review-resource"),"factory":"resource.workflow","config":{"document":graph,"bindings":{"effects":"tool_pack"}},"dependencies":{"effects":r("effect")}},
            {"reference":r("review-tool"),"factory":"tool.workflow_connected","config":{"name":"review"},"dependencies":{"workflow":r("review-resource")}}
        ],"programs":{
            "direct":{"kind":"workflow","document":graph,"input":{"question":"continue"}},
            "module":{"kind":"tool","definition":{"name":"review-program","tool_packs":[r("review-tool")]},"call":{"id":"review-call","name":"review","arguments":{"input":{"question":"continue"}}}}
        }})
    }
    pub(super) async fn effect_service(calls: Arc<AtomicUsize>) -> Serving {
        serve(Router::new().route(
            "/service/effect",
            route_post(move || {
                let calls = calls.clone();
                async move { Json(json!({"effect":calls.fetch_add(1, Ordering::SeqCst)+1})) }
            }),
        ))
        .await
    }
    pub(super) fn run(release: &str, id: &str, program: &str) -> Value {
        json!({"run_id":id,"thread_id":id,"system":"human-system","release":release,"program":program})
    }
}

fn package_system(root: &std::path::Path, service: &str) -> Value {
    let store = ModuleStore::open(&root.join("library")).unwrap();
    let mut repo = store
        .put("foundation", None, RepositoryOrigin::Managed)
        .unwrap();
    let packages =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../modules/agent-foundation");
    let kinds: FactoryKinds = [
        ("resource.workflow".into(), "resource".into()),
        ("tool.workflow_connected".into(), "tool_pack".into()),
        ("resource.http".into(), "resource".into()),
        ("tool.http_connected".into(), "tool_pack".into()),
    ]
    .into();
    let mut source = Source::empty("unused", "foundation-system").unwrap();
    let modules = json!([
        {"reference":{"$module":"http"},"factory":"resource.http","config":{"base_url":format!("{service}/effects/"),"methods":["POST"]}},
        {"reference":{"$module":"normal"},"factory":"tool.http_connected","config":{"contract":{"name":"normal"},"method":"POST","path":"normal"},"dependencies":{"connection":{"$module":"http"}}},
        {"reference":{"$module":"elevated"},"factory":"tool.http_connected","config":{"contract":{"name":"elevated"},"method":"POST","path":"elevated"},"dependencies":{"connection":{"$module":"http"}}}
    ]);
    source.put_json(&source.declaration.clone(), &json!({"schema_version":1,"name":"foundation-system","modules":modules,"programs":{
        "unused":{"kind":"agent","definition":{"schema_version":1,"name":"unused"}},
        "ask":{"kind":"tool","definition":{"name":"ask","tool_packs":[{"$module":"ask.tool"}]},"call":{"id":"ask-call","name":"ask_user","arguments":{"input":{"question":"Choose a branch","options":["A","B"]}}}},
        "escalate":{"kind":"tool","definition":{"name":"escalate","tool_packs":[{"$module":"escalate.tool"}]},"call":{"id":"escalate-call","name":"execution_escalation","arguments":{"input":{"fail":true}}}},
        "success":{"kind":"tool","definition":{"name":"success","tool_packs":[{"$module":"escalate.tool"}]},"call":{"id":"success-call","name":"execution_escalation","arguments":{"input":{"fail":false}}}}
    }})).unwrap();
    for (name, alias, input) in [
        ("ask-user", "ask", json!({})),
        (
            "execution-escalation",
            "escalate",
            json!({"parameters":{"normal_tool":"normal","elevated_tool":"elevated"},"bindings":{"normal":"normal","elevated":"elevated"}}),
        ),
    ] {
        let (next, package) = store
            .publish(
                "foundation",
                &repo.revision,
                load_package_directory(&packages.join(name)).unwrap(),
            )
            .unwrap();
        repo = next;
        let mut args = input;
        args["alias"] = json!(alias);
        args["agent"] = json!("unused");
        use_package(&mut source, &package, &args, &kinds).unwrap();
    }
    // Packages are assembled against a source Agent; these executions use
    // Tool roots so Human and escalation behavior needs no model substitute.
    let mut declaration = source.json(&source.declaration).unwrap();
    declaration["programs"]
        .as_object_mut()
        .unwrap()
        .remove("unused");
    source
        .put_json(&source.declaration.clone(), &declaration)
        .unwrap();
    let built = build(&store.hydrate(&source).unwrap(), &kinds).unwrap();
    built["document"].clone()
}
async fn answer(server: &Serving, root: &str, value: Value) -> Value {
    let recovery = read_humans(server, root).await;
    let gates = recovery["human_gates"].as_array().unwrap();
    assert_eq!(gates.len(), 1, "{recovery}");
    let target = &gates[0];
    let gate_id = target["gate_id"].as_str().unwrap().to_owned();
    assert!(!target["expected_request"].is_null());
    let validator = jsonschema_for_answer(&target["response_schema"], &value);
    assert!(validator);
    let id = format!("answer-{root}");
    let action = json!({
        "action": "human",
        "gate_id": gate_id,
        "value": value,
        "idempotency_key": id
    });
    post(
        server,
        &format!("/api/v1/runs/{root}/control"),
        action.clone(),
    )
    .await;
    let receipt = action_result(server, root, &id).await;
    assert!(receipt["error"].is_null(), "{receipt}");
    assert_eq!(
        post(server, &format!("/api/v1/runs/{root}/control"), action).await["record"],
        receipt
    );
    assert!(
        read_humans(server, root).await["human_gates"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    outcome(server, root).await
}
async fn read_humans(server: &Serving, root: &str) -> Value {
    let (status, body) = request(
        server,
        reqwest::Method::GET,
        &format!("/api/v1/runs/{root}?view=recovery"),
        VIEW,
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    body
}
// Use the same production JSON validator as compilation, not a test substitute.
fn jsonschema_for_answer(schema: &Value, value: &Value) -> bool {
    nofy_agent_runtime::settings::validate_json_value(schema, value).is_ok()
}
#[tokio::test]
async fn shipped_human_and_escalation_packages_resume_only_remaining_real_effects() {
    let narrow = Arc::new(AtomicUsize::new(0));
    let wide = Arc::new(AtomicUsize::new(0));
    let n = narrow.clone();
    let w = wide.clone();
    let service = serve(
        Router::new()
            .route(
                "/effects/normal",
                route_post(move |Json(input): Json<Value>| {
                    let n = n.clone();
                    async move {
                        n.fetch_add(1, Ordering::SeqCst);
                        if input["fail"] == true {
                            (
                                axum::http::StatusCode::FORBIDDEN,
                                Json(json!({"denied":true})),
                            )
                        } else {
                            (axum::http::StatusCode::OK, Json(json!({"normal":true})))
                        }
                    }
                }),
            )
            .route(
                "/effects/elevated",
                route_post(move || {
                    let w = w.clone();
                    async move { Json(json!({"effect":w.fetch_add(1, Ordering::SeqCst)+1})) }
                }),
            ),
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let host = host(directory.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(host.router()).await;
    let document = package_system(directory.path(), &service.url);
    let release = publish_doc(&server, document).await["release"]
        .as_str()
        .unwrap()
        .to_owned();
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let worker = tokio::spawn(async move { host.run_worker(worker_stop, 3).await.unwrap() });
    for (id, program) in [
        ("question", "ask"),
        ("allow", "escalate"),
        ("deny", "escalate"),
        ("plain", "success"),
    ] {
        post(&server, "/api/v1/runs", json!({"run_id":id,"thread_id":id,"system":"foundation-system","release":release,"program":program})).await;
        let state = outcome(&server, id).await;
        assert_eq!(
            state["status"],
            if id == "plain" { "completed" } else { "paused" },
            "{state}"
        );
    }
    assert_eq!(narrow.load(Ordering::SeqCst), 3);
    assert_eq!(wide.load(Ordering::SeqCst), 0);
    for (root, reply) in [
        ("question", json!({"answer":"B"})),
        (
            "allow",
            json!({"allow":true,"acknowledge_partial_effects":true}),
        ),
        (
            "deny",
            json!({"allow":false,"acknowledge_partial_effects":true}),
        ),
    ] {
        let state = answer(&server, root, reply).await;
        assert_eq!(state["status"], "completed", "{state}");
    }
    assert_eq!(
        narrow.load(Ordering::SeqCst),
        3,
        "completed narrower attempts must not replay"
    );
    assert_eq!(
        wide.load(Ordering::SeqCst),
        1,
        "only the explicitly allowed branch may execute"
    );
    stop.cancel();
    worker.await.unwrap();
}

#[tokio::test]
async fn shipped_escalation_unconfirmed_http_effect_requires_reconciliation_not_human_widening() {
    let narrow = Arc::new(AtomicUsize::new(0));
    let wide = Arc::new(AtomicUsize::new(0));
    let n = narrow.clone();
    let w = wide.clone();
    let service = serve(
        Router::new()
            .route(
                "/effects/normal",
                route_post(move || {
                    let n = n.clone();
                    async move {
                        // A real external effect followed by a gateway/server
                        // failure cannot prove the operation did not complete.
                        n.fetch_add(1, Ordering::SeqCst);
                        (
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({"uncertain":true})),
                        )
                    }
                }),
            )
            .route(
                "/effects/elevated",
                route_post(move || {
                    let w = w.clone();
                    async move { Json(json!({"effect":w.fetch_add(1, Ordering::SeqCst)+1})) }
                }),
            ),
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let host = host(directory.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(host.router()).await;
    let document = package_system(directory.path(), &service.url);
    let release = publish_doc(&server, document).await["release"]
        .as_str()
        .unwrap()
        .to_owned();
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let worker = tokio::spawn(async move { host.run_worker(worker_stop, 3).await.unwrap() });
    post(&server,"/api/v1/runs",json!({"run_id":"unknown","thread_id":"unknown","system":"foundation-system","release":release,"program":"escalate"})).await;
    let state = outcome(&server, "unknown").await;
    assert_eq!(state["status"], "paused", "{state}");
    let recovery = read_humans(&server, "unknown").await;
    assert!(
        recovery["human_gates"].as_array().unwrap().is_empty(),
        "{recovery}"
    );
    assert!(
        recovery["reconciliation"]["children"]["targets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|target| target["call"]["name"] == "normal"
                && target["call"]["id"] == "node:normal:0"),
        "{recovery}"
    );
    assert_eq!(narrow.load(Ordering::SeqCst), 1);
    assert_eq!(wide.load(Ordering::SeqCst), 0);
    stop.cancel();
    worker.await.unwrap();
}

#[tokio::test]
async fn human_recovery_discovers_direct_and_nested_frozen_paths_without_client_guesses() {
    let effects = Arc::new(AtomicUsize::new(0));
    let service = human::effect_service(effects.clone()).await;
    let mut document = human::source(&service.url);
    let r = human::r;
    let mut nested_modules = document["modules"].clone();
    nested_modules[2]["config"]["document"]["host"]["name"] = json!("nested-review-host");
    let outer = json!({"host":{"name":"outer"},"entry":r("outer"),"modules":nested_modules,"tool_runtimes":[{"reference":r("inner"),"definition":{"name":"inner","tool_packs":[r("review-tool")]}}],"workflows":[{"reference":r("outer"),"input_schema":{"type":"object"},"output_schema":true,"nodes":[{"id":"inner","action":{"kind":"tool","runtime":r("inner"),"tool":"review"},"input":{"from":"object","fields":{"input":{"from":"input"}}}}],"output":{"from":"node","node":"inner"}}]});
    document["modules"].as_array_mut().unwrap().extend([
        json!({"reference":r("outer-resource"),"factory":"resource.workflow","config":{"document":outer,"bindings":{}},"dependencies":{}}),
        json!({"reference":r("outer-tool"),"factory":"tool.workflow_connected","config":{"name":"outer_review"},"dependencies":{"workflow":r("outer-resource")}}),
    ]);
    document["programs"]["nested"] = json!({"kind":"tool","definition":{"name":"nested","tool_packs":[r("outer-tool")]},"call":{"id":"outer-call","name":"outer_review","arguments":{"input":{"question":"continue"}}}});
    let directory = tempfile::tempdir().unwrap();
    let host = host(directory.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(host.router()).await;
    let release = publish_doc(&server, document).await["release"]
        .as_str()
        .unwrap()
        .to_owned();
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let worker = tokio::spawn(async move { host.run_worker(worker_stop, 3).await.unwrap() });
    for program in ["direct", "module", "nested"] {
        post(
            &server,
            "/api/v1/runs",
            human::run(&release, program, program),
        )
        .await;
        assert_eq!(outcome(&server, program).await["status"], "paused");
        let page = read_humans(&server, program).await;
        let gates = page["human_gates"].as_array().unwrap();
        assert_eq!(gates.len(), 1, "{page}");
        let target = &gates[0];
        assert_eq!(target["response_schema"], json!({"type":"boolean"}));
        assert_eq!(target["expected_request"], json!({"question":"continue"}));
        let gate_id = target["gate_id"].as_str().unwrap();
        let id = format!("template-{program}");
        post(
            &server,
            &format!("/api/v1/runs/{program}/control"),
            json!({
                "action": "human",
                "gate_id": gate_id,
                "value": true,
                "idempotency_key": id
            }),
        )
        .await;
        assert!(action_result(&server, program, &id).await["error"].is_null());
        assert_eq!(outcome(&server, program).await["status"], "completed");
    }
    assert_eq!(effects.load(Ordering::SeqCst), 6);
    stop.cancel();
    worker.await.unwrap();
}
