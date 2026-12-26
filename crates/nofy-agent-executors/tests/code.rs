#![cfg(feature = "rhai")]
use nofy_agent_executors::code::RhaiToolFactory;
use nofy_agent_runtime::{ToolEntry, registry::*};
use nofy_tool::runtime::{ToolCallContext, ToolError};
use serde_json::{Value, json};
fn config(source: &str) -> Value {
    json!({"contract":{"name":"method"},"source":source})
}
#[tokio::test]
async fn pure_methods_cannot_read_the_ambient_clock_directly_or_through_fn() {
    for source in ["timestamp()", "let clock=Fn(\"timestamp\");clock.call()"] {
        let entry = build(config(source)).unwrap();
        let error = call(&entry, json!({}), Default::default())
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("wall clock unavailable"),
            "{error}"
        );
    }
}
fn build(value: Value) -> Result<ToolEntry, nofy_agent_runtime::Error> {
    let ModuleInstance::ToolPack(catalog) =
        RhaiToolFactory::trusted().build(&value, &Default::default())?
    else {
        panic!("not tool pack")
    };
    Ok(catalog.get("method").unwrap().clone())
}
async fn call(
    entry: &ToolEntry,
    args: Value,
    context: ToolCallContext,
) -> Result<Value, ToolError> {
    entry
        .dispatch
        .call_terminal(
            nofy_tool::protocol::ToolId::new("method").unwrap(),
            args,
            context,
        )
        .await
        .map(|o| o.value)
}
#[tokio::test]
async fn real_vm_computes_json_nested_completion_and_original_bindings_and_schema() {
    let entry = build(config("#{result: args.value * 2}")).unwrap();
    assert_eq!(
        call(&entry, json!({"value":7}), Default::default())
            .await
            .unwrap(),
        json!({"result":14})
    );
    let mut source = config("fn done(value) {complete(#{result:value * 2});} done(args.value); 0");
    source["input"] = json!({"kind":"input","pointer":"/payload"});
    source["contract"]["output_pointer"] = json!("/result");
    source["contract"]["output_schema"] = json!({"type":"integer"});
    assert_eq!(
        call(
            &build(source).unwrap(),
            json!({"payload":{"value":9}}),
            Default::default()
        )
        .await
        .unwrap(),
        json!(18)
    );
    let mut source = config("true");
    source["contract"]["output_schema"] = json!({"type":"object"});
    assert!(
        call(&build(source).unwrap(), json!({}), Default::default())
            .await
            .is_err()
    );
}
#[tokio::test]
async fn source_and_limits_are_validated_without_ignored_options_or_host_capabilities() {
    for source in ["", "let = broken;", "eval(\"1+1\")"] {
        assert!(build(config(source)).is_err(), "{source}");
    }
    for (name, value) in [
        ("max_operations", json!(0)),
        ("max_operations", json!(10000001)),
        ("agent_budget", json!(1)),
    ] {
        let mut source = config("42");
        source[name] = value;
        assert!(build(source).is_err());
    }
    for source in [
        "agent(\"go\")",
        "read_file(\"/etc/passwd\")",
        "http_get(\"https://example.invalid/\")",
    ] {
        let entry = build(config(source)).unwrap();
        assert!(call(&entry, json!({}), Default::default()).await.is_err());
    }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("private.rhai");
    std::fs::write(&file, "let hidden = \"private-file-content\";").unwrap();
    let source = format!(
        "import {:?} as private; private::hidden",
        file.to_str().unwrap()
    );
    match build(config(&source)) {
        Err(_) => {}
        Ok(entry) => {
            let error = call(&entry, json!({}), Default::default())
                .await
                .unwrap_err();
            assert!(!error.to_string().contains("private-file-content"));
        }
    }
}
#[tokio::test]
async fn loops_data_input_output_and_timeout_limits_are_enforced() {
    let mut source = config("try {loop {}} catch(e) {42}");
    source["max_operations"] = json!(1000);
    let error = call(&build(source).unwrap(), json!({}), Default::default())
        .await
        .unwrap_err();
    assert_eq!(
        error.details.as_ref().unwrap()["code"],
        "operation_limit",
        "{error:?}"
    );
    let mut source = config("loop {}");
    source["max_operations"] = json!(10000000);
    source["contract"]["timeout_ms"] = json!(1);
    let error = call(&build(source).unwrap(), json!({}), Default::default())
        .await
        .unwrap_err();
    assert_eq!(
        error.details.as_ref().unwrap()["code"],
        "timeout",
        "{error:?}"
    );
    let mut source = config("args");
    source["contract"]["max_input_bytes"] = json!(4);
    assert!(
        call(
            &build(source).unwrap(),
            json!({"large":"input"}),
            Default::default()
        )
        .await
        .is_err()
    );
    let mut source = config("#{value:12345}");
    source["contract"]["max_output_bytes"] = json!(4);
    assert!(
        call(&build(source).unwrap(), json!({}), Default::default())
            .await
            .is_err()
    );
    let mut source = config("let result=[];for n in 0..5000 {result.push(n);} result");
    source["max_operations"] = json!(1000000);
    assert!(
        call(&build(source).unwrap(), json!({}), Default::default())
            .await
            .is_err()
    );
}
#[test]
fn cancelled_and_dropped_calls_release_the_blocking_worker() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut source = config("loop {for n in 0..1000 {let square=n*n;}}");
        source["max_operations"] = json!(10000000);
        source["contract"]["timeout_ms"] = json!(600000);
        let entry = build(source).unwrap();
        let token = tokio_util::sync::CancellationToken::new();
        let mut context = ToolCallContext::default();
        context.insert(nofy_tool::runtime::Cancellation(token.clone()));
        token.cancel();
        assert!(call(&entry, json!({}), context).await.is_err());
        let pending =
            tokio::spawn(async move { call(&entry, json!({}), Default::default()).await });
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        pending.abort();
        let _ = pending.await;
        assert_eq!(
            tokio::time::timeout(
                std::time::Duration::from_secs(1),
                tokio::task::spawn_blocking(|| 42)
            )
            .await
            .unwrap()
            .unwrap(),
            42
        );
    });
}

#[tokio::test]
async fn pure_build_does_not_fold_source_expressions_or_execute_completion() {
    let source = "let value = 1 / 0; complete(value);";
    let entry = build(config(source)).unwrap();
    let error = call(&entry, json!({}), Default::default())
        .await
        .unwrap_err();
    assert_eq!(error.details.as_ref().unwrap()["code"], "script_error");
    let literal = build(config("complete(#{value: 42}); throw \"unreachable\";")).unwrap();
    assert_eq!(
        call(&literal, json!({}), Default::default()).await.unwrap(),
        json!({"value":42})
    );
}

#[tokio::test]
async fn execution_request_preserves_limits_and_reports_typed_errors() {
    use nofy_agent_executors::code::{Executor, Request, Trusted};
    let request = || Request {
        source: "args".into(),
        input: json!({"n":7}),
        max_operations: 100_000,
        timeout_ms: 30_000,
        max_input_bytes: 1_048_576,
        max_output_bytes: 1_048_576,
    };
    assert_eq!(
        Trusted
            .evaluate(request(), Default::default())
            .await
            .unwrap(),
        json!({"n":7})
    );
    let mut invalid = request();
    invalid.timeout_ms = 600_001;
    assert!(invalid.validate().is_err());
    let mut largest = request();
    largest.timeout_ms = 600_000;
    largest.max_input_bytes = 16_777_216;
    largest.max_output_bytes = 16_777_216;
    largest.max_operations = 10_000_000;
    largest.validate().unwrap();
    let mut limited = request();
    limited.max_output_bytes = 1;
    let error = Trusted
        .evaluate(limited, Default::default())
        .await
        .unwrap_err();
    assert_eq!(error.details.as_ref().unwrap()["code"], "output_limit");
}

#[tokio::test]
async fn raw_whitelist_forbids_sleep_blocks_container_bombs_and_times_out_promptly() {
    for expr in ["sleep(1)", "sleep(0.5)", "Fn(\"sleep\").call(1)"] {
        let entry = build(config(expr)).unwrap();
        assert!(call(&entry, json!({}), Default::default()).await.is_err());
    }
    let bomb = build(config(
        "let a = [1, 2, 3, 4]; for i in 0..20 { a = [a, a]; } a",
    ))
    .unwrap();
    assert!(call(&bomb, json!({}), Default::default()).await.is_err());

    let mut slow = config("loop { let s = args.data.contains(\"missing\"); }");
    slow["max_operations"] = json!(10_000_000);
    slow["contract"]["timeout_ms"] = json!(15);
    let entry = build(slow).unwrap();
    let started = std::time::Instant::now();
    let error = call(
        &entry,
        json!({"data": "x".repeat(500_000)}),
        Default::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.details.as_ref().unwrap()["code"], "timeout");
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
}

fn verified_config(verifier: &str) -> Value {
    json!({"contract":{"name":"method","effect":"read_only","output_schema":{"type":"object","required":["result"],"properties":{"result":{"type":"integer"}},"additionalProperties":false}},
        "source":"#{result: args.value * 2}","verify_source":verifier})
}
fn build_verified(value: Value) -> Result<ToolEntry, nofy_agent_runtime::Error> {
    let ModuleInstance::ToolPack(catalog) =
        RhaiToolFactory::verified(std::sync::Arc::new(nofy_agent_executors::code::Trusted))
            .build(&value, &Default::default())?
    else {
        panic!("not pack")
    };
    Ok(catalog.get("method").unwrap().clone())
}
#[tokio::test]
async fn verified_final_methods_require_independent_boolean_proof_and_keep_old_schema() {
    let source = verified_config("args.result.result == args.arguments.value * 2");
    assert!(
        build(source.clone()).is_err(),
        "old immutable factory must reject new fields"
    );
    let entry = build_verified(source.clone()).unwrap();
    let contract = entry.dispatch.direct_result_contract().unwrap();
    assert_eq!(
        entry.dispatch.recovery_identity().as_deref(),
        Some(contract.identity.as_str())
    );
    assert_eq!(
        call(&entry, json!({"value":7}), Default::default())
            .await
            .unwrap(),
        json!({"result":14})
    );
    for script in [
        "false",
        "#{ok:true}",
        "args.result.result == args.arguments.value * 3",
    ] {
        let e = call(
            &build_verified(verified_config(script)).unwrap(),
            json!({"value":7}),
            Default::default(),
        )
        .await
        .unwrap_err();
        assert_eq!(e.details.as_ref().unwrap()["code"], "verification_failed");
    }
    let other = build_verified(verified_config("true")).unwrap();
    assert_ne!(
        other.dispatch.recovery_identity(),
        entry.dispatch.recovery_identity()
    );
    let mut invalid = source.clone();
    invalid["contract"]["effect"] = json!("unknown");
    assert!(build_verified(invalid).is_err());
    let mut invalid = source.clone();
    invalid["contract"]["output_schema"] = json!({});
    assert!(build_verified(invalid).is_err());
    let mut invalid = source.clone();
    invalid.as_object_mut().unwrap().remove("verify_source");
    assert!(build_verified(invalid).is_err());
}

#[tokio::test]
async fn observe_mode_uses_same_verifier_but_cannot_claim_direct_delivery() {
    let mut cfg = verified_config("args.result.result == args.arguments.value * 2");
    cfg["result_delivery"] = json!("observe");
    let e = build_verified(cfg.clone()).unwrap();
    assert!(e.dispatch.direct_result_contract().is_none());
    assert_eq!(
        call(&e, json!({"value":7}), Default::default())
            .await
            .unwrap(),
        json!({"result":14})
    );
    cfg["verify_source"] = json!("false");
    assert_eq!(
        call(
            &build_verified(cfg).unwrap(),
            json!({"value":7}),
            Default::default()
        )
        .await
        .unwrap_err()
        .details
        .unwrap()["code"],
        "verification_failed"
    );
}
