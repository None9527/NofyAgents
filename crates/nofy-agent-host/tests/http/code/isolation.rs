use super::*;
use nofy_agent_executors::code::{Executor, Request};
use nofy_tool::runtime::ToolError;

fn request_for(source: &str) -> Request {
    Request {
        source: source.into(),
        input: json!({"n":7}),
        max_operations: 10_000_000,
        timeout_ms: 600_000,
        max_input_bytes: 1_048_576,
        max_output_bytes: 1_048_576,
    }
}
fn error_code(error: &ToolError) -> &str {
    error.details.as_ref().unwrap()["code"].as_str().unwrap()
}
fn heavy() -> Request {
    let mut request = request_for("loop { let found = args.data.contains(\"not-present\"); }");
    request.input = json!({"data": "x".repeat(64 * 1024)});
    request
}
async fn until(mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}
fn spawn(
    loader: &nofy_agent_host::loader::Loader,
    source: Request,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<Result<Value, ToolError>> {
    let loader = loader.clone();
    tokio::spawn(async move { loader.evaluate(source, cancel).await })
}

#[tokio::test]
async fn in_process_code_execution_needs_no_helper_and_enforces_deterministic_limits() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let engines = native::registry(Arc::new(Credentials(Arc::new(AtomicUsize::new(0))))).unwrap();
    assert!(
        !engines
            .descriptors()
            .iter()
            .any(|factory| factory.factory == "tool.rhai")
    );
    let host = unbound_host(&state, Arc::new(AtomicUsize::new(0))).await;
    let definition: Value = json!({"schema_version":1,"name":"pure-code","modules":[{
        "reference":{"id":"method","version":"1"},"factory":"tool.rhai",
        "config":{"contract":{"name":"method"},"source":"complete(#{result:args.n*2});"}}
    ],"programs":{"compute":{"kind":"tool","definition":{"name":"compute","tool_packs":[{"id":"method","version":"1"}]},
        "call":{"id":"call","name":"method","arguments":{"n":7}}}}});
    let before = host
        .control()
        .prepare(serde_json::from_value(definition.clone()).unwrap())
        .unwrap()
        .bundle
        .digest;
    assert_eq!(host.loader().code_status().started, 0);
    assert_eq!(
        host.loader()
            .evaluate(request_for("42"), Default::default())
            .await
            .unwrap(),
        json!(42)
    );
    assert_eq!(host.loader().code_status().started, 1);

    host.loader()
        .set_helper(&nofy_sandbox::locate_daemon_binary().expect("nofy-proc-daemon"))
        .unwrap();
    let after = host
        .control()
        .prepare(serde_json::from_value(definition).unwrap())
        .unwrap()
        .bundle
        .digest;
    assert_eq!(before, after);
    assert_eq!(
        host.loader()
            .evaluate(
                request_for(
                    "fn done(n){complete(#{result:n*2});} done(args.n); throw \"unreachable\";"
                ),
                Default::default()
            )
            .await
            .unwrap(),
        json!({"result":14})
    );
    let mut limited = request_for("try { loop {} } catch(e) { 42 }");
    limited.max_operations = 1000;
    let error = host
        .loader()
        .evaluate(limited, Default::default())
        .await
        .unwrap_err();
    assert_eq!(error_code(&error), "operation_limit");

    let mut output = request_for("#{value:12345}");
    output.max_output_bytes = 4;
    assert_eq!(
        error_code(
            &host
                .loader()
                .evaluate(output, Default::default())
                .await
                .unwrap_err()
        ),
        "output_limit"
    );

    let mem_bomb = request_for(
        "let s = \"x\"; for i in 0..16 { s += s; } let a = []; for i in 0..1024 { a.push(s + i); } a",
    );
    assert_eq!(
        error_code(
            &host
                .loader()
                .evaluate(mem_bomb, Default::default())
                .await
                .unwrap_err()
        ),
        "memory_limit"
    );
    assert_eq!(host.loader().code_status().in_flight, 0);
    host.shutdown();
}

#[tokio::test]
async fn code_status_requires_read_and_never_runs_code_or_reads_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let reads = Arc::new(AtomicUsize::new(0));
    let host = host(&state, reads.clone()).await;
    let server = serve(host.router()).await;
    let (status, body) = request(
        &server,
        reqwest::Method::POST,
        "/api/v1/resources/inspect",
        VIEW,
        json!({"kind":"code"}),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        body,
        json!({"protocol":"nofy.code-program-evaluate/v1","slots":2,"in_flight":0,
        "started":0,"helper_bound":true,"stopping":false})
    );
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    assert!(!body.to_string().contains(state.to_str().unwrap()));
    let execute = Authorizer::new(vec![(ADMIN.into(), [Scope::Execute].into())]).unwrap();
    let other = tempfile::tempdir().unwrap();
    let limited = KernelHost::builder(other.path().join("state"), execute)
        .with_registry(native::registry(Arc::new(Credentials(reads))).unwrap())
        .build()
        .await
        .unwrap();
    let limited = serve(limited.router()).await;
    assert_eq!(
        request(
            &limited,
            reqwest::Method::POST,
            "/api/v1/resources/inspect",
            ADMIN,
            json!({"kind":"code"})
        )
        .await
        .0,
        403
    );
    host.shutdown();
}

#[tokio::test]
async fn cancelled_dropped_queued_and_shutdown_calls_release_in_process_slots_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let host = host(&state, Arc::new(AtomicUsize::new(0))).await;
    let loader = host.loader();
    let first = spawn(loader, heavy(), Default::default());
    until(|| loader.code_status().in_flight == 1).await;
    let cancel = CancellationToken::new();
    let second = spawn(loader, heavy(), cancel.clone());
    until(|| loader.code_status().in_flight == 2).await;

    let mut queued = request_for("42");
    queued.timeout_ms = 20;
    assert_eq!(
        error_code(
            &loader
                .evaluate(queued, Default::default())
                .await
                .unwrap_err()
        ),
        "timeout"
    );
    assert_eq!(loader.code_status().started, 2);

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert_eq!(
        error_code(
            &loader
                .evaluate(request_for("42"), cancelled)
                .await
                .unwrap_err()
        ),
        "cancelled"
    );

    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    until(|| loader.code_status().in_flight == 1).await;

    cancel.cancel();
    assert_eq!(error_code(&second.await.unwrap().unwrap_err()), "cancelled");
    assert_eq!(loader.code_status().in_flight, 0);
    assert_eq!(
        loader
            .evaluate(request_for("42"), Default::default())
            .await
            .unwrap(),
        json!(42)
    );

    let active = spawn(loader, heavy(), Default::default());
    until(|| loader.code_status().in_flight == 1).await;
    let owned = host.clone();
    let worker = tokio::spawn(async move { owned.run_worker(Default::default(), 1).await });
    host.shutdown();
    worker.await.unwrap().unwrap();
    assert_eq!(error_code(&active.await.unwrap().unwrap_err()), "cancelled");
    assert_eq!(loader.code_status().in_flight, 0);
    assert_eq!(
        error_code(
            &loader
                .evaluate(request_for("42"), Default::default())
                .await
                .unwrap_err()
        ),
        "cancelled"
    );
}

#[tokio::test]
async fn explicit_wall_clock_deadline_and_memory_faults_leave_host_responsive() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let host = host(&state, Arc::new(AtomicUsize::new(0))).await;
    let server = serve(host.router()).await;

    let mut source = heavy();
    source.timeout_ms = 80;
    let begin = std::time::Instant::now();
    let error = host
        .loader()
        .evaluate(source, Default::default())
        .await
        .unwrap_err();
    assert_eq!(error_code(&error), "timeout");
    assert!(begin.elapsed() < Duration::from_secs(2));
    assert_eq!(host.loader().code_status().in_flight, 0);

    let mut multi_var = "let seed = \"x\"; for n in 0..21 { seed += seed; }\n".to_string();
    for n in 0..24 {
        multi_var.push_str(&format!("let v{n} = seed + \"{n}\";\n"));
    }
    multi_var.push_str("true");
    let error = host
        .loader()
        .evaluate(request_for(&multi_var), Default::default())
        .await
        .unwrap_err();
    assert_eq!(error_code(&error), "memory_limit");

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
    assert_eq!(
        host.loader()
            .evaluate(request_for("42"), Default::default())
            .await
            .unwrap(),
        json!(42)
    );
    host.shutdown();
}
