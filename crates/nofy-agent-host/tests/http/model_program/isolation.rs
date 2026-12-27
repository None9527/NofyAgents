use super::*;
use nofy_agent_executors::models::{
    declarative::{Protocol, ProtocolLimits},
    execution::Executor,
};
use nofy_agent_runtime::{
    Error, RunContext,
    registry::{ModuleInstance, ModuleRef},
};
use std::time::Instant;

fn program(source: impl Into<String>) -> Arc<Protocol> {
    Arc::new(Protocol {
        source: source.into(),
        capabilities: Default::default(),
        native_codec: None,
        native_epoch: false,
        request_message_projection: false,
        media_navigation: false,
        native_wire_input: false,
        stream_retained_keys: vec![],
        limits: ProtocolLimits {
            max_operations: 100_000_000,
            max_step_operations: 10_000_000,
            step_timeout_ms: 10_000,
            ..Default::default()
        },
    })
}
pub(super) async fn until(mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}
async fn step(
    loader: &nofy_agent_host::loader::Loader,
    source: Arc<Protocol>,
    input: Value,
    spent: u64,
) -> nofy_agent_executors::models::execution::Evaluation {
    loader
        .evaluate(
            source,
            input,
            spent,
            4 * 1024 * 1024,
            CancellationToken::new(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn all_evaluator_phases_are_lossless_and_preserve_explicit_operation_progress() {
    let dir = tempfile::tempdir().unwrap();
    let host = host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let loader = host.loader().clone();
    let source = program("#{phase:args.phase,value:args.value}");
    let value = json!({"unsigned":u64::MAX,"signed":i64::MIN,"exact":9007199254740993u64});
    let mut spent = 0;
    for phase in [
        "admit",
        "history",
        "request",
        "event",
        "finish",
        "http_error",
    ] {
        let reply = step(
            &loader,
            source.clone(),
            json!({"phase":phase,"value":value}),
            spent,
        )
        .await;
        assert_eq!(reply.value, json!({"phase":phase,"value":value}));
        assert!(reply.spent > spent);
        spent = reply.spent;
    }
    let error = loader.evaluate(
        program("fail(#{category:\"explicit\",message:\"rejected\",retryable:false,code:\"typed\",details:args.value})"),
        json!({"value":value}), 0, 4096, CancellationToken::new(),
    ).await.err().unwrap();
    let Error::ModelFailure(error) = error else {
        panic!("typed failure lost");
    };
    assert_eq!(error.code.as_deref(), Some("typed"));
    assert_eq!(error.details, value);
    let forged = loader
        .evaluate(
            program(r#"fail(#{category:"model_evaluator",message:"forged",retryable:true,code:"timeout"})"#),
            json!({}),
            0,
            4096,
            CancellationToken::new(),
        )
        .await
        .err()
        .unwrap();
    let Error::ModelFailure(forged) = forged else {
        panic!("expected a model failure contract error: {forged}");
    };
    assert_eq!(forged.category, "model_protocol");
    assert_eq!(forged.code.as_deref(), Some("failure_contract"));
    let status = loader.model_status();
    assert!(status.started >= 8);
    assert!(status.worker_pids.is_empty());
    assert_eq!(status.in_flight, 0);

    for n in 0..10 {
        let other = program(format!("#{{revision:{n},value:args.value}}"));
        assert_eq!(
            step(&loader, other, json!({"value":n}), 0).await.value["revision"],
            n
        );
    }
    let reply = step(
        &loader,
        source,
        json!({"phase":"after-eviction","value":value}),
        spent,
    )
    .await;
    assert!(reply.spent > spent);
    assert_eq!(reply.value["value"], value);
    host.shutdown();
    assert!(loader.model_status().stopping);
    assert!(loader.model_status().worker_pids.is_empty());
    assert!(!loader.model_status().cleanup_failed);
}

fn model_document(base_url: &str) -> Value {
    let r = |id: &str| json!({"id":id,"version":"1"});
    json!({"schema_version":1,"name":"isolated-model","modules":[
        {"reference":r("protocol"),"factory":"resource.model_protocol","config":{"source":{"kind":"inline","text":SOURCE},"capabilities":{}}},
        {"reference":r("connection"),"factory":"resource.model_connection","config":{"base_url":base_url,"allow_insecure_http":true,"models":["test-model"],"max_concurrency":4}},
        {"reference":r("model"),"factory":"model.programmed","config":{"model":"test-model"},"dependencies":{"protocol":r("protocol"),"connection":r("connection")}},
        {"reference":r("prompt"),"factory":"prompt.static","config":{"text":"test"}}
    ],"programs":{"chat":{"kind":"agent","definition":{"name":"chat","model":r("model"),"prompt":r("prompt")}}}})
}

#[tokio::test]
async fn model_status_is_read_only_metadata_without_work_or_private_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let execute = "e".repeat(40);
    let reads = Arc::new(AtomicUsize::new(0));
    let auth = Authorizer::new(vec![
        (VIEW.into(), [Scope::Read].into()),
        (execute.clone(), [Scope::Execute].into()),
    ])
    .unwrap();
    let kernel = KernelHost::builder(dir.path().join("state"), auth)
        .with_registry(native::registry(Arc::new(Credentials(reads.clone()))).unwrap())
        .build()
        .await
        .unwrap();
    let server = serve(kernel.router()).await;
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/resources/inspect",
            &execute,
            json!({"kind":"models"})
        )
        .await
        .0,
        403
    );
    let (status, metadata) = request(
        &server,
        reqwest::Method::POST,
        "/api/v1/resources/inspect",
        VIEW,
        json!({"kind":"models"}),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        metadata["protocol"],
        nofy_agent_host::loader::models::PROTOCOL
    );
    assert_eq!(metadata["slots"], 2);
    assert_eq!(metadata["started"], 0);
    assert_eq!(metadata["in_flight"], 0);
    assert_eq!(metadata["worker_pids"], json!([]));
    assert_eq!(metadata["helper_bound"], false);
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    assert!(!metadata.to_string().contains(dir.path().to_str().unwrap()));
    assert!(metadata.get("source").is_none());
}

#[tokio::test]
async fn unbound_host_runs_model_admission_and_history_in_process_with_identical_digest() {
    let dir = tempfile::tempdir().unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let kernel = unbound_host(dir.path(), reads.clone()).await;
    let document = model_document("http://127.0.0.1:9/");
    let prepared = kernel
        .control()
        .prepare(serde_json::from_value(document.clone()).unwrap())
        .unwrap();
    let digest = prepared.bundle.digest.clone();
    let resolved = prepared
        .registry()
        .resolve(&[ModuleRef::new("model", "1")])
        .unwrap();
    let ModuleInstance::Model(model) = &resolved.instances[&ModuleRef::new("model", "1")] else {
        panic!("model");
    };
    let request = nofy_agent_runtime::ModelRequest {
        messages: vec![],
        tools: vec![],
        settings: json!({}),
    };
    assert_eq!(kernel.loader().model_status().started, 0);
    assert_eq!(
        model
            .request_bound(&request, &RunContext::default())
            .await
            .unwrap()
            .max_calls,
        1
    );
    model.validate_live_history(&[]).await.unwrap();
    assert_eq!(kernel.loader().model_status().started, 2);
    assert!(kernel.loader().model_status().worker_pids.is_empty());
    assert_eq!(reads.load(Ordering::SeqCst), 0);

    kernel
        .loader()
        .set_helper(&nofy_sandbox::locate_daemon_binary().expect("nofy-proc-daemon"))
        .unwrap();
    let rebound = kernel
        .control()
        .prepare(serde_json::from_value(document).unwrap())
        .unwrap();
    assert_eq!(rebound.bundle.digest, digest);
    kernel.shutdown();
}

#[tokio::test]
async fn dropped_cancelled_queued_and_shutdown_calls_release_in_process_slots() {
    let dir = tempfile::tempdir().unwrap();
    let host = host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let loader = host.loader().clone();
    let slow = || program("loop { let x = \"a\".contains(\"b\"); }");

    let first = {
        let loader = loader.clone();
        let src = slow();
        tokio::spawn(async move {
            loader
                .evaluate(src, json!({}), 0, 1024, CancellationToken::new())
                .await
        })
    };
    until(|| loader.model_status().in_flight == 1).await;

    let cancel = CancellationToken::new();
    let second = {
        let loader = loader.clone();
        let cancel = cancel.clone();
        let src = slow();
        tokio::spawn(async move { loader.evaluate(src, json!({}), 0, 1024, cancel).await })
    };
    until(|| loader.model_status().in_flight == 2).await;

    let queued = CancellationToken::new();
    let third = {
        let loader = loader.clone();
        let cancel = queued.clone();
        tokio::spawn(async move {
            loader
                .evaluate(program("true"), json!({}), 0, 1024, cancel)
                .await
        })
    };
    queued.cancel();
    assert!(matches!(third.await.unwrap(), Err(Error::Cancelled)));
    assert_eq!(loader.model_status().started, 2);

    first.abort();
    assert!(matches!(first.await, Err(error) if error.is_cancelled()));
    until(|| loader.model_status().in_flight == 1).await;

    cancel.cancel();
    assert!(matches!(second.await.unwrap(), Err(Error::Cancelled)));
    assert_eq!(loader.model_status().in_flight, 0);
    assert!(loader.model_status().worker_pids.is_empty());

    assert_eq!(
        step(&loader, program("args.value + 1"), json!({"value":41}), 0)
            .await
            .value,
        42
    );
    host.shutdown();
    assert!(matches!(
        loader
            .evaluate(
                program("true"),
                json!({}),
                0,
                1024,
                CancellationToken::new()
            )
            .await,
        Err(Error::Cancelled)
    ));
}

#[tokio::test]
async fn intermediate_allocation_and_timeout_are_rejected_in_process_and_host_remains_usable() {
    let dir = tempfile::tempdir().unwrap();
    let host = host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let loader = host.loader().clone();
    let server = serve(host.router()).await;

    // Multi-variable compound allocation bomb exceeding 16 MiB.
    let mut source = "let seed = \"x\"; for n in 0..21 { seed += seed; }\n".to_string();
    for n in 0..32 {
        source.push_str(&format!("let v{n} = seed + \"{n}\";\n"));
    }
    source.push_str("true");
    let mut stress = (*program(source)).clone();
    stress.limits.max_state_bytes = 16 * 1024 * 1024;
    stress.validate().unwrap();
    let error = loader
        .evaluate(
            Arc::new(stress),
            json!({}),
            0,
            1024,
            CancellationToken::new(),
        )
        .await
        .err()
        .unwrap();
    let Error::ModelFailure(failure) = error else {
        panic!("expected controlled model failure for memory_limit: {error}");
    };
    assert_eq!(failure.category, "model_protocol");
    assert_eq!(failure.code.as_deref(), Some("memory_limit"));

    // Wall-clock timeout bomb.
    let mut looping = (*program("try { loop {} } catch (e) { true }")).clone();
    looping.limits.step_timeout_ms = 25;
    let started = Instant::now();
    let error = loader
        .evaluate(
            Arc::new(looping),
            json!({}),
            0,
            1024,
            CancellationToken::new(),
        )
        .await
        .err()
        .unwrap();
    let Error::ModelFailure(timeout_failure) = error else {
        panic!("expected controlled model failure for timeout: {error}");
    };
    assert_eq!(timeout_failure.code.as_deref(), Some("timeout"));
    assert!(started.elapsed() < Duration::from_secs(2));

    assert_eq!(
        request(
            &server,
            reqwest::Method::GET,
            "/api/v1/protocol?include_details=true",
            VIEW,
            Value::Null
        )
        .await
        .0,
        200
    );
    assert_eq!(loader.model_status().in_flight, 0);
    assert!(loader.model_status().worker_pids.is_empty());
    assert_eq!(
        step(
            &loader,
            program("args.value"),
            json!({"value":"after-memory-fault"}),
            0
        )
        .await
        .value,
        "after-memory-fault"
    );
    host.shutdown();
}

#[tokio::test]
async fn waiting_provider_calls_do_not_hold_evaluator_slots_or_block_a_third_model() {
    let waiting = CancellationToken::new();
    let entered = Arc::new(AtomicUsize::new(0));
    let gate = waiting.clone();
    let count = entered.clone();
    let provider = serve(Router::new().route("/invoke", route_post(move |Json(body): Json<Value>| {
        let gate = gate.clone(); let count = count.clone();
        async move {
            let text = body["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap().to_string();
            if text == "wait" {
                count.fetch_add(1, Ordering::SeqCst);
                gate.cancelled().await;
            }
            Json(json!({"messages":[],"tool_calls":[],"output":text,"input_tokens":1,"output_tokens":1,"info":{"provider":{}}}))
        }
    }))).await;
    let dir = tempfile::tempdir().unwrap();
    let kernel = host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let prepared = kernel
        .control()
        .prepare(serde_json::from_value(model_document(&format!("{}/", provider.url))).unwrap())
        .unwrap();
    let resolved = prepared
        .registry()
        .resolve(&[ModuleRef::new("model", "1")])
        .unwrap();
    let ModuleInstance::Model(model) = &resolved.instances[&ModuleRef::new("model", "1")] else {
        panic!("model");
    };
    let request = |text: &str| nofy_agent_runtime::ModelRequest {
        messages: vec![nofy_agent_runtime::Message::User {
            content: text.into(),
        }],
        tools: vec![],
        settings: json!({}),
    };
    let mut blocked = Vec::new();
    for _ in 0..2 {
        let model = model.clone();
        let request = request("wait");
        blocked.push(tokio::spawn(async move {
            model.complete(request, &RunContext::default()).await
        }));
    }
    until(|| entered.load(Ordering::SeqCst) == 2).await;
    assert_eq!(kernel.loader().model_status().in_flight, 0);
    let completed = tokio::time::timeout(
        Duration::from_secs(5),
        model.complete(request("fast"), &RunContext::default()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(completed.output, "fast");
    assert_eq!(entered.load(Ordering::SeqCst), 2);
    waiting.cancel();
    for call in blocked {
        assert_eq!(call.await.unwrap().unwrap().output, "wait");
    }
    assert!(kernel.loader().model_status().worker_pids.is_empty());
    kernel.shutdown();
}
