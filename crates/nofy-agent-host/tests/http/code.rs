use super::*;
#[path = "code/isolation.rs"]
mod isolation;
#[tokio::test]
async fn source_code_from_one_file_runs_as_tool_and_hook_then_changes_in_the_same_kernel() {
    let requests = Arc::new(Mutex::new(vec![]));
    let provider = serve(
        Router::new()
            .route("/v1/chat/completions", post_handler())
            .with_state(requests.clone()),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let host = host(dir.path(), reads.clone()).await;
    let server = serve(host.router()).await;
    let mut source: Value = nofy_test_support::fixture::code_system_document();
    let module = |value: &mut Value, id: &str, field: &str, new: Value| {
        value["modules"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|m| m["reference"]["id"] == id)
            .unwrap()["config"][field] = new;
    };
    module(
        &mut source,
        "provider",
        "base_url",
        json!(format!("{}/v1/", provider.url)),
    );
    module(&mut source, "provider", "models", json!(["test-model"]));
    module(&mut source, "model", "model", json!("test-model"));
    let release = import_value(&server, source.clone()).await;
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    assert!(requests.lock().unwrap().is_empty());
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let worker = tokio::spawn(async move { host.run_worker(worker_stop, 4).await.unwrap() });
    let submit = |release: &str, id: &str| json!({"run_id":id,"thread_id":id,"system":"portable-assistant","release":release,"program":"do_work"});
    post(&server, "/api/v1/runs", submit(&release, "code-one")).await;
    let first = outcome(&server, "code-one").await;
    assert_eq!(first["status"], "completed");
    let first_output: Value =
        serde_json::from_str(first["outcome"]["output"].as_str().unwrap()).unwrap();
    assert_eq!(first_output["value"]["result"], 14);
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    post(&server, "/api/v1/runs", run(&release, "source-hook-one")).await;
    assert_eq!(
        outcome(&server, "source-hook-one").await["outcome"]["output"],
        "code hook one"
    );
    module(
        &mut source,
        "calculate",
        "source",
        json!("complete(#{result: args.value * 3});"),
    );
    module(
        &mut source,
        "hook-code",
        "source",
        json!(
            "let payload=args.payload;payload.request.messages[0].content=\"code hook two\";#{decision:\"patch\",payload:payload}"
        ),
    );
    let next = import_value(&server, source).await;
    post(&server, "/api/v1/runs", submit(&next, "code-two")).await;
    let second = outcome(&server, "code-two").await;
    assert_eq!(second["status"], "completed");
    let second_output: Value =
        serde_json::from_str(second["outcome"]["output"].as_str().unwrap()).unwrap();
    assert_eq!(second_output["value"]["result"], 21);
    post(&server, "/api/v1/runs", run(&next, "source-hook-two")).await;
    assert_eq!(
        outcome(&server, "source-hook-two").await["outcome"]["output"],
        "code hook two"
    );
    post(&server, "/api/v1/runs", submit(&release, "code-old")).await;
    assert_eq!(outcome(&server, "code-old").await["status"], "completed");
    post(&server, "/api/v1/runs", submit(&release, "code-one")).await;
    assert_eq!(requests.lock().unwrap().len(), 2);
    stop.cancel();
    worker.await.unwrap();
}

/// A local diagnostic: distinguish the native index/assembly from the exact
/// installed policy's Rhai invocation using the real Host code executor.
/// No provider or external files are accessed; no timing threshold is a gate.
#[tokio::test]
#[ignore = "manual C13 compaction policy profile"]
async fn profile_indexed_compaction_policy_host_boundary() {
    use nofy_agent_executors::code::{ContextPolicyFactory, Executor, Request};
    use nofy_agent_runtime::{
        Message, Model, ModelRequest, ModelResponse, RunContext, RunState,
        registry::{ModuleFactory, ModuleInstance},
    };
    use std::{collections::BTreeMap, time::Instant};

    struct NoSampling;
    #[async_trait::async_trait]
    impl Model for NoSampling {
        async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
            panic!("plan must not sample");
        }
    }

    struct Meter {
        inner: Arc<dyn Executor>,
        samples: Mutex<Vec<(usize, f64)>>,
    }
    #[async_trait::async_trait]
    impl Executor for Meter {
        async fn evaluate(
            &self,
            request: Request,
            cancel: CancellationToken,
        ) -> Result<Value, nofy_tool::runtime::ToolError> {
            let bytes = serde_json::to_vec(&request.input).unwrap().len();
            let start = Instant::now();
            let result = self.inner.evaluate(request, cancel).await;
            self.samples
                .lock()
                .unwrap()
                .push((bytes, start.elapsed().as_secs_f64() * 1000.0));
            result
        }
    }

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../modules/agent-foundation/context-compaction");
    let source = std::fs::read_to_string(root.join("compact.rhai")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let host = host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let meter = Arc::new(Meter {
        inner: Arc::new(host.loader().clone()),
        samples: Mutex::new(Vec::new()),
    });
    let native = std::env::var_os("NOFY_C13_PROFILE_NATIVE").is_some();
    let mut config = json!({"model":true,"active_projection":true,
        "indexed_projection":true,"native_epoch_recording":true,
        "native_epoch_selection":true,"historical_scopes":true,
        "media_projection":true,"max_operations":1000000,
        "max_input_bytes":16777216,"max_output_bytes":16777216,
        "parameters":{"context_window":262144,"threshold_percent":75,
            "manual_prefix":"/compact","summary_prompt":"Summarize facts","model_settings":{}}});
    if native {
        config["native_policy"] = json!("indexed_compaction_v1");
    } else {
        config["source"] = json!(source);
    }
    let ModuleInstance::ContextPolicy(policy) = ContextPolicyFactory::new(meter.clone())
        .build(
            &config,
            &BTreeMap::from([("model".into(), ModuleInstance::Model(Arc::new(NoSampling)))]),
        )
        .unwrap()
    else {
        panic!("context policy");
    };
    let groups = std::env::var("NOFY_C13_PROFILE_GROUPS")
        .ok()
        .map(|v| v.parse::<usize>().unwrap())
        .unwrap_or(64);
    let repeats = std::env::var("NOFY_C13_PROFILE_REPEATS")
        .ok()
        .map(|v| v.parse::<usize>().unwrap())
        .unwrap_or(6);
    assert!(groups > 0 && repeats > 0);
    for history_bytes in [1usize << 20, 10usize << 20] {
        let mut state = RunState::default();
        state.messages.push(Message::System {
            content: "system".into(),
        });
        for _ in 0..groups {
            state.messages.push(Message::User {
                content: "prior goal".into(),
            });
            state.messages.push(Message::Assistant {
                content: "x".repeat(history_bytes / groups),
                tool_calls: vec![],
            });
        }
        state.hook_progress.input_start_index = Some(state.messages.len());
        state.messages.push(Message::User {
            content: "/compact now".into(),
        });
        for i in 0..repeats {
            let context = RunContext::new("profile", "plan");
            let start = Instant::now();
            let result = policy.plan(&state, &context).await;
            let total = start.elapsed().as_secs_f64() * 1000.0;
            let sample = meter.samples.lock().unwrap().pop();
            assert_eq!(
                sample.is_none(),
                native,
                "native must not enter script executor"
            );
            let (input, script) = sample.unwrap_or((0, 0.0));
            println!(
                "context_plan native={native} history_bytes={history_bytes} groups={groups} repeat={i} result={result:?} plan_ms={total:.3} host_script_ms={script:.3} script_input_bytes={input}"
            );
            assert!(
                input < history_bytes,
                "the planner must not receive original history"
            );
            assert!(
                result.unwrap().is_some(),
                "manual fixture must select an eligible scope"
            );
        }
    }
    let status = host.loader().code_status();
    assert_eq!(
        status.started,
        if native { 0 } else { (repeats * 2) as u64 }
    );
    assert_eq!(status.in_flight, 0);
    host.shutdown();
}
