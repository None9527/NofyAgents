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
#[tokio::test]
async fn nested_resource_path_reaches_only_the_matching_frozen_human_graph() {
    let calls = Arc::new(AtomicUsize::new(0));
    let service = effect_service(calls.clone()).await;
    let mut source = source(&service.url);
    let outer = json!({"host":{"name":"outer-host"},"entry":r("outer"),"tool_runtimes":[{"reference":r("tools"),"definition":{"name":"inner-review","tool_packs":[r("review-tool")]}}],"workflows":[{
        "reference":r("outer"),"input_schema":{"type":"object"},"output_schema":true,"nodes":[{"id":"inner","action":{"kind":"tool","runtime":r("tools"),"tool":"review"},"input":{"from":"object","fields":{"input":{"from":"input"}}}}],"output":{"from":"node","node":"inner"}
    }]});
    source["modules"].as_array_mut().unwrap().extend([
        json!({"reference":r("outer-resource"),"factory":"resource.workflow","config":{"document":outer,"bindings":{"review":"tool_pack"}},"dependencies":{"review":r("review-tool")}}),
        json!({"reference":r("outer-tool"),"factory":"tool.workflow_connected","config":{"name":"outer_review"},"dependencies":{"workflow":r("outer-resource")}}),
    ]);
    source["programs"]["nested"] = json!({"kind":"tool","definition":{"name":"nested-review","tool_packs":[r("outer-tool")]},"call":{"id":"outer-review-call","name":"outer_review","arguments":{"input":{"question":"continue"}}}});
    let dir = tempfile::tempdir().unwrap();
    let host = host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(host.router()).await;
    let release = import_value(&server, source).await;
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let worker = tokio::spawn(async move { host.run_worker(worker_stop, 2).await.unwrap() });
    post(&server, "/api/v1/runs", run(&release, "nested", "nested")).await;
    let gate = gate_id(&server, "nested").await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/runs/nested/control",
            ADMIN,
            human_control("wrong-gate", "hum_0000000000000000", json!(true)),
        )
        .await
        .0,
        404
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    control(
        &server,
        "nested",
        human_control("nested-answer", &gate, json!(true)),
    )
    .await;
    let receipt = action_result(&server, "nested", "nested-answer").await;
    assert!(receipt["error"].is_null(), "{receipt}");
    assert_eq!(outcome(&server, "nested").await["status"], "completed");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    stop.cancel();
    worker.await.unwrap();
}
pub(super) fn run(release: &str, id: &str, program: &str) -> Value {
    json!({"run_id":id,"thread_id":id,"system":"human-system","release":release,"program":program})
}
pub(super) fn human_control(idempotency_key: &str, gate_id: &str, value: Value) -> Value {
    json!({"action":"human","gate_id":gate_id,"value":value,"idempotency_key":idempotency_key})
}
pub(super) async fn gate_id(server: &Serving, root: &str) -> String {
    let state = outcome(server, root).await;
    assert_eq!(state["status"], "paused", "{state}");
    let rec = recovery(server, root).await;
    let gate = rec["human_gates"][0]["gate_id"]
        .as_str()
        .unwrap_or_else(|| {
            panic!("paused run lacks an actionable Human gate: result={state}; recovery={rec}")
        })
        .to_owned();
    assert!(gate.starts_with("hum_") && gate.len() == 20, "{rec}");
    gate
}
#[tokio::test]
async fn human_commands_bind_frozen_root_or_resource_and_preserve_completed_http_effects() {
    let calls = Arc::new(AtomicUsize::new(0));
    let service = effect_service(calls.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let host = host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(host.router()).await;
    let release = import_value(&server, source(&service.url)).await;
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let worker = tokio::spawn(async move { host.run_worker(worker_stop, 3).await.unwrap() });
    post(&server, "/api/v1/runs", run(&release, "direct", "direct")).await;
    let direct_gate = gate_id(&server, "direct").await;
    post(&server, "/api/v1/runs", run(&release, "module", "module")).await;
    let module_gate = gate_id(&server, "module").await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    // Forged or cross-run gate IDs return 404.
    for (root, bad_gate) in [
        ("direct", "hum_0000000000000000"),
        ("direct", module_gate.as_str()),
        ("module", direct_gate.as_str()),
    ] {
        assert_eq!(
            request(
                &server,
                reqwest::Method::POST,
                &format!("/api/v1/runs/{root}/control"),
                ADMIN,
                human_control("bad-gate", bad_gate, json!(true)),
            )
            .await
            .0,
            404
        );
    }
    // Schema-invalid value fails execution without advancing effects.
    control(
        &server,
        "direct",
        human_control("wrong-value", &direct_gate, json!("wrong")),
    )
    .await;
    let bad_receipt = action_result(&server, "direct", "wrong-value").await;
    assert!(bad_receipt["error"].is_string(), "{bad_receipt}");
    assert!(bad_receipt["outcome"].is_null());
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    for (root, gate) in [("direct", direct_gate), ("module", module_gate)] {
        let body = human_control(&format!("respond-{root}"), &gate, json!(true));
        assert_eq!(
            request(
                &server,
                reqwest::Method::POST,
                &format!("/api/v1/runs/{root}/control"),
                VIEW,
                body.clone()
            )
            .await
            .0,
            403
        );
        control(&server, root, body.clone()).await;
        let receipt = action_result(&server, root, &format!("respond-{root}")).await;
        assert!(receipt["error"].is_null(), "{receipt}");
        assert_eq!(outcome(&server, root).await["status"], "completed");
        assert_eq!(
            control(&server, root, body.clone()).await["record"],
            receipt
        );
        let mut changed = body.clone();
        changed["value"] = json!(false);
        assert_eq!(
            request(
                &server,
                reqwest::Method::POST,
                &format!("/api/v1/runs/{root}/control"),
                ADMIN,
                changed
            )
            .await
            .0,
            409
        );
        // Same idempotency_key + value but a wrong/forged gate_id must fail with 409 Conflict.
        let mut wrong_gate = body.clone();
        wrong_gate["gate_id"] = json!("hum_0000000000000000");
        assert_eq!(
            request(
                &server,
                reqwest::Method::POST,
                &format!("/api/v1/runs/{root}/control"),
                ADMIN,
                wrong_gate
            )
            .await
            .0,
            409
        );
        let mut stale = body;
        stale["idempotency_key"] = json!(format!("new-response-{root}"));
        assert_eq!(
            request(
                &server,
                reqwest::Method::POST,
                &format!("/api/v1/runs/{root}/control"),
                ADMIN,
                stale
            )
            .await
            .0,
            404
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    stop.cancel();
    worker.await.unwrap();
}
#[tokio::test]
async fn human_accept_then_exit_child() {
    let Ok(directory) = std::env::var("NOFY_HUMAN_ACCEPT_CHILD") else {
        return;
    };
    let url = std::env::var("NOFY_HUMAN_SERVICE").unwrap();
    let registry = native::registry(Arc::new(Credentials(Arc::new(AtomicUsize::new(0))))).unwrap();
    let dir_path = std::path::Path::new(&directory);
    make_test_state_dir_private(dir_path);
    let host = KernelHost::builder(dir_path, auth())
        .with_registry(registry.clone())
        .build()
        .await
        .unwrap();
    let server = serve(host.router()).await;
    let release = import_value(&server, source(&url)).await;
    post(
        &server,
        "/api/v1/runs",
        run(&release, "restart-human", "module"),
    )
    .await;
    nofy_agent_runtime::supervisor::RunSupervisor::new(host.store().unwrap().clone())
        .execute_submitted(&registry, "restart-human")
        .await
        .unwrap();
    let gate = gate_id(&server, "restart-human").await;
    let body = human_control("respond-after-restart", &gate, json!(true));
    assert_eq!(
        control(&server, "restart-human", body.clone()).await["record"]["finished"],
        false
    );
    use std::io::Write;
    let mut file =
        std::fs::File::create(std::path::Path::new(&directory).join("human-action.json")).unwrap();
    file.write_all(&serde_json::to_vec(&body).unwrap()).unwrap();
    file.sync_all().unwrap();
    std::process::exit(97);
}
#[tokio::test]
async fn human_acceptance_survives_actual_process_exit_and_continues_only_remaining_effect() {
    let calls = Arc::new(AtomicUsize::new(0));
    let service = effect_service(calls.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let directory = dir.path().to_owned();
    let url = service.url.clone();
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "human::human_accept_then_exit_child",
                "--nocapture",
            ])
            .env("NOFY_HUMAN_ACCEPT_CHILD", directory)
            .env("NOFY_HUMAN_SERVICE", url)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(
        output.status.code(),
        Some(97),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let host = host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(host.router()).await;
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let worker = tokio::spawn(async move { host.run_worker(worker_stop, 2).await.unwrap() });
    let receipt = action_result(&server, "restart-human", "respond-after-restart").await;
    assert!(receipt["error"].is_null(), "{receipt}");
    assert_eq!(
        outcome(&server, "restart-human").await["status"],
        "completed"
    );
    let body =
        serde_json::from_slice(&std::fs::read(dir.path().join("human-action.json")).unwrap())
            .unwrap();
    assert_eq!(
        control(&server, "restart-human", body).await["record"],
        receipt
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    stop.cancel();
    worker.await.unwrap();
}
