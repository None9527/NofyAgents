use super::*;
use nofy_agent_runtime::{
    RunContext,
    registry::{ModuleInstance, ModuleRef},
};

const FUEL_EXHAUSTING: &str =
    "{% for i in range(4000) %}{% for j in range(4000) %}{{ i }}{% endfor %}{% endfor %}";

fn body(template: &str) -> Value {
    let mut body = preview_body();
    body["document"]["fragments"] = json!([{
        "id": "isolated",
        "content": {"kind": "template", "text": template},
        "source": {"kind": "test", "reference": "isolation", "version": "1"}
    }]);
    body
}

#[tokio::test]
async fn unbound_host_renders_prompts_in_process_and_status_is_lightweight_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let host = super::super::unbound_host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(host.router()).await;
    let (status, metadata) = request(
        &server,
        reqwest::Method::POST,
        "/api/v1/resources/inspect",
        VIEW,
        json!({"kind": "prompts", "action": "status"}),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(metadata["helper_bound"], false);
    assert_eq!(metadata["started"], 0);
    assert!(!metadata.to_string().contains(dir.path().to_str().unwrap()));
    let (status, rendered) = request(
        &server,
        reqwest::Method::POST,
        "/api/v1/resources/inspect",
        VIEW,
        prompt_preview_req(preview_body()),
    )
    .await;
    assert_eq!(status, 200, "{rendered}");
    assert_eq!(
        rendered["text"],
        "Help support. Tools: skill\n\nKeep {{ literal }} exactly."
    );
    assert_eq!(host.loader().prompt_status().started, 1);
    assert_eq!(host.loader().prompt_status().in_flight, 0);
}

#[tokio::test]
async fn constant_folding_and_intermediate_memory_cpu_and_output_limits_never_kill_the_host() {
    let dir = tempfile::tempdir().unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let host = resident(dir.path(), reads.clone()).await;
    let server = serve(host.router()).await;
    let mut system = source();
    config(&mut system, "prompt")["fragments"] =
        body("{{ 'x' * 1099511627776 }}")["document"]["fragments"].clone();
    let before = host.loader().prompt_status().started;
    let (validate_status, validate_body) = validate_as(&server, VIEW, system).await;
    assert_eq!(validate_status, 422, "{validate_body}");
    assert_eq!(
        host.loader().prompt_status().started,
        before,
        "pure validation must reject amplification statically without rendering"
    );
    let concat_chain = format!(
        "{{% set s = 'xx' %}}{}{{{{ s[:1] }}}}",
        "{% set s = s ~ s %}".repeat(30)
    );
    let range_add_chain = format!(
        "{{% set a = range(4096) %}}{}{{{{ a | sum }}}}",
        "{% set a = a + a %}".repeat(20)
    );
    for template in [
        "{{ 'x' * 1099511627776 }}",
        "{{ team * 1099511627776 }}",
        "{% set huge %}{{ team * 1099511627776 }}{% endset %}{{ huge[:1] }}",
        "{{ (range(100000) * 100000) | sum }}",
        "{{ team | indent(1099511627776) }}",
        "{{ [1] | batch(1099511627776) }}",
        "{{ [1] | slice(1099511627776) }}",
        "{% macro d(n, s) %}{% if n == 0 %}{{ s[:1] }}{% else %}{{ d(n-1, s ~ s) }}{% endif %}{% endmacro %}{{ d(30, 'xx') }}",
        concat_chain.as_str(),
        range_add_chain.as_str(),
        "{{ range(100000) | join(',') }}",
        FUEL_EXHAUSTING,
    ] {
        let (status, value) = request(
            &server,
            reqwest::Method::POST,
            "/api/v1/resources/inspect",
            VIEW,
            prompt_preview_req(body(template)),
        )
        .await;
        assert_eq!(status, 422, "{template}: {value}");
        assert_eq!(host.loader().prompt_status().in_flight, 0);
        assert_eq!(
            request(
                &server,
                reqwest::Method::GET,
                "/api/v1/protocol",
                VIEW,
                Value::Null
            )
            .await
            .0,
            200
        );
    }
    for template in [
        "{{ env.NOFY_SECRET_MODEL_TOKEN }}",
        "{% include '/etc/passwd' %}",
        "{% for i in range(65) %}{{ team }}{% endfor %}",
    ] {
        let mut oversized = body(template);
        if template.contains("range") {
            oversized["variables"] = json!({"team":"é".repeat(8192)});
        }
        assert_eq!(
            request(
                &server,
                reqwest::Method::POST,
                "/api/v1/resources/inspect",
                VIEW,
                prompt_preview_req(oversized)
            )
            .await
            .0,
            422
        );
    }
    let mut complex = body("{% set x %}{{ team * 2 }}{% endset %}{{ x[:3] }} {{ range(5)|sum }}");
    complex["variables"] = json!({"team":"proof"});
    assert_eq!(
        post(
            &server,
            "/api/v1/resources/inspect",
            prompt_preview_req(complex)
        )
        .await["text"],
        "pro 10"
    );
    let mut too_complex = body(&"{{ team }}".repeat(1500));
    too_complex["document"]["values"]["team"] = json!("short");
    let before = host.loader().prompt_status().started;
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/resources/inspect",
            VIEW,
            prompt_preview_req(too_complex)
        )
        .await
        .0,
        422
    );
    assert_eq!(host.loader().prompt_status().started, before);
    assert_eq!(reads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn cancelled_prompt_context_and_shutdown_reject_new_renders_and_drain_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let host = resident(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let mut source = source();
    config(&mut source, "prompt")["fragments"] =
        body("Hello {{ team }}")["document"]["fragments"].clone();
    let system = host
        .control()
        .prepare(serde_json::from_value(source).unwrap())
        .unwrap();
    let resolved = system
        .registry()
        .resolve(&[ModuleRef::new("prompt", "1")])
        .unwrap();
    let ModuleInstance::Prompt(prompt) = &resolved.instances[&ModuleRef::new("prompt", "1")] else {
        panic!("prompt")
    };
    let context = RunContext::new("render-thread", "render-run");
    context.cancel.cancel();
    let before = host.loader().prompt_status().started;
    assert!(prompt.render(&context, &[]).await.is_err());
    assert_eq!(host.loader().prompt_status().started, before);
    assert_eq!(host.loader().prompt_status().in_flight, 0);

    let server = serve(host.router()).await;
    let (a, b, c, d) = tokio::join!(
        post(
            &server,
            "/api/v1/resources/inspect",
            prompt_preview_req(preview_body())
        ),
        post(
            &server,
            "/api/v1/resources/inspect",
            prompt_preview_req(preview_body())
        ),
        post(
            &server,
            "/api/v1/resources/inspect",
            prompt_preview_req(preview_body())
        ),
        post(
            &server,
            "/api/v1/resources/inspect",
            prompt_preview_req(preview_body())
        ),
    );
    assert_eq!(
        a["text"],
        "Help support. Tools: skill\n\nKeep {{ literal }} exactly."
    );
    assert_eq!(a, b);
    assert_eq!(b, c);
    assert_eq!(c, d);
    assert_eq!(host.loader().prompt_status().in_flight, 0);

    let stop = CancellationToken::new();
    let worker_host = host.clone();
    let worker_stop = stop.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(worker_stop, 1).await.unwrap() });
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(6), worker)
        .await
        .unwrap()
        .unwrap();
    let (status, _) = request(
        &server,
        reqwest::Method::POST,
        "/api/v1/resources/inspect",
        VIEW,
        prompt_preview_req(preview_body()),
    )
    .await;
    assert_eq!(status, 503);
    assert!(host.loader().prompt_status().stopping);
    assert_eq!(host.loader().prompt_status().in_flight, 0);
}

#[tokio::test]
async fn resource_maintenance_fences_do_not_block_existing_document_prompt_rendering() {
    let dir = tempfile::tempdir().unwrap();
    let host = resident(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let commit = host.loader().commits.exclusive().unwrap();
    let usage = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.path().join("loader/lifecycle/lease.lock"))
        .unwrap();
    fs2::FileExt::try_lock_exclusive(&usage).unwrap();
    let server = serve(host.router()).await;
    assert_eq!(
        post(
            &server,
            "/api/v1/resources/inspect",
            prompt_preview_req(preview_body())
        )
        .await["text"],
        "Help support. Tools: skill\n\nKeep {{ literal }} exactly."
    );
    drop((commit, usage));
}

#[tokio::test]
async fn actual_model_root_enforces_in_process_prompt_limits_before_credentials_or_dispatch() {
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let provider = serve(
        Router::new()
            .route("/v1/chat/completions", post_handler())
            .with_state(requests.clone()),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let host = resident(dir.path(), reads.clone()).await;
    let server = serve(host.router()).await;
    let mut source = source();
    let baseline = serde_json::to_value(document(&provider.url)).unwrap();
    source["modules"].as_array_mut().unwrap().extend(
        baseline["modules"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|module| module["reference"]["id"] != "prompt")
            .cloned(),
    );
    source["programs"]["chat"] = json!({
        "kind": "agent",
        "definition": {
            "name": "isolated-root",
            "model": {"id": "model", "version": "1"},
            "prompt": {"id": "prompt", "version": "1"}
        }
    });
    config(&mut source, "prompt")["fragments"] =
        body("{{ 'x' * 1099511627776 }}")["document"]["fragments"].clone();
    let (rejected_status, rejected_body) = publish_as(&server, ADMIN, source.clone()).await;
    assert_eq!(rejected_status, 422, "{rejected_body}");
    assert_eq!(host.loader().prompt_status().started, 0);

    config(&mut source, "prompt")["fragments"] =
        body(FUEL_EXHAUSTING)["document"]["fragments"].clone();
    let bad = publish_doc(&server, source.clone()).await;
    assert_eq!(host.loader().prompt_status().started, 0);
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let worker_host = host.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(worker_stop, 1).await.unwrap() });
    post(
        &server,
        "/api/v1/runs",
        launch(bad["release"].as_str().unwrap(), "isolated-bad", "chat"),
    )
    .await;
    let failed = outcome(&server, "isolated-bad").await;
    assert_eq!(failed["status"], "failed", "{failed}");
    assert!(requests.lock().unwrap().is_empty());
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    assert_eq!(host.loader().prompt_status().started, 1);
    assert_eq!(host.loader().prompt_status().in_flight, 0);

    config(&mut source, "prompt")["fragments"] =
        body("normal after isolated failure")["document"]["fragments"].clone();
    let good = publish_doc(&server, source).await;
    post(
        &server,
        "/api/v1/runs",
        launch(good["release"].as_str().unwrap(), "isolated-good", "chat"),
    )
    .await;
    assert_eq!(
        outcome(&server, "isolated-good").await["status"],
        "completed"
    );
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    stop.cancel();
    worker.await.unwrap();
}

#[tokio::test]
async fn binary_restart_starts_with_clean_prompt_status_and_renders_in_process() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("native.json");
    tokio::fs::write(&source, example_bytes("native-system.json"))
        .await
        .unwrap();
    let (server, mut parent) = super::super::process::binary(dir.path(), &source).await;
    assert_eq!(
        post(
            &server,
            "/api/v1/resources/inspect",
            prompt_preview_req(preview_body())
        )
        .await["tools"],
        json!(["skill"])
    );
    parent.kill().await.unwrap();
    parent.wait().await.unwrap();
    drop(server);

    let (server, mut parent) = super::super::process::binary(dir.path(), &source).await;
    let (code, status) = request(
        &server,
        reqwest::Method::POST,
        "/api/v1/resources/inspect",
        ADMIN,
        json!({"kind": "prompts", "action": "status"}),
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(status["in_flight"], 0);
    assert_eq!(status["started"], 0);
    assert_eq!(
        post(
            &server,
            "/api/v1/resources/inspect",
            prompt_preview_req(preview_body())
        )
        .await["tools"],
        json!(["skill"])
    );
    parent.kill().await.unwrap();
    parent.wait().await.unwrap();
}
