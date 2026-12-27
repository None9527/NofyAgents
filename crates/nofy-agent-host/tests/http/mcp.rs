use super::*;
#[path = "../../../nofy-agent-executors/tests/mcp_http/service.rs"]
mod protocol_service;
use nofy_agent_runtime::{
    governance::{BudgetScope, BudgetStore},
    registry::{ModuleInstance, ModuleRef},
    supervisor::RunSupervisor,
};

fn r(id: &str) -> Value {
    json!({"id":id,"version":"1"})
}
fn source(endpoint: &str, approval: bool, max_calls: u64) -> Value {
    let mut source = json!({"schema_version":1,"name":"mcp-assistant","required_governance":[r("quota")],"modules":[
        {"reference":r("connection"),"factory":"resource.mcp_http","config":{"endpoint":endpoint,"credential_ref":"MCP_TOKEN"}},
        {"reference":r("tools"),"factory":"tool_source.mcp","config":{"namespace":"project","allowed_tools":["files.read"],"aliases":{"files.read":"read"}},"dependencies":{"connection":r("connection")}},
        {"reference":r("ledger"),"factory":"resource.budget","config":{}},
        {"reference":r("quota"),"factory":"governance.budget","config":{"limits":{"max_tool_calls":max_calls,"max_model_calls":0}},"dependencies":{"budget":r("ledger")}}
    ],"programs":{"execute":{"kind":"tool","definition":{"name":"mcp-tool","tool_sources":[r("tools")]},"call":{"id":"original-call","name":"project_read","arguments":{"value":7}}}}});
    if approval {
        source["required_policies"] = json!([r("approval")]);
        source["modules"]
            .as_array_mut()
            .unwrap()
            .push(json!({"reference":r("approval"),"factory":"policy.approval","config":{}}));
    }
    source
}
fn run(release: &Value) -> Value {
    json!({"run_id":"root","thread_id":"original-thread","system":"mcp-assistant","release":release,"program":"execute"})
}
async fn budget(host: &KernelHost, document: &Value) -> Value {
    let prepared = host
        .control()
        .prepare(serde_json::from_value(document.clone()).unwrap())
        .unwrap();
    let resolved = prepared
        .registry()
        .resolve(&[ModuleRef::new("quota", "1")])
        .unwrap();
    let ModuleInstance::Governance(profile) = &resolved.instances[&ModuleRef::new("quota", "1")]
    else {
        panic!("quota")
    };
    json!(
        host.store()
            .unwrap()
            .inspect(&BudgetScope {
                root_run_id: "root".into(),
                identity: profile.identity().into()
            })
            .await
            .unwrap()
    )
}
async fn execute(host: &KernelHost, document: &Value) {
    let prepared = host
        .control()
        .prepare(serde_json::from_value(document.clone()).unwrap())
        .unwrap();
    RunSupervisor::new(host.store().unwrap().clone())
        .execute_submitted(prepared.registry(), "root")
        .await
        .unwrap();
}
fn worker(host: &KernelHost) -> (CancellationToken, tokio::task::JoinHandle<()>) {
    let stop = CancellationToken::new();
    let signal = stop.clone();
    let host = host.clone();
    (
        stop,
        tokio::spawn(async move { host.run_worker(signal, 1).await.unwrap() }),
    )
}

#[tokio::test]
async fn mcp_declarations_approval_restart_credentials_budget_and_receipt_use_original_worker() {
    let protocol = protocol_service::server().await;
    *protocol.state.token.lock().unwrap() = "fixture-provider-token".into();
    let directory = tempfile::tempdir().unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let kernel = host(directory.path(), reads.clone()).await;
    let server = serve(kernel.router()).await;
    let example: SystemDocument = serde_json::from_value(example_system(include_str!(
        "../../examples/mcp-system.json"
    )))
    .unwrap();
    kernel.control().prepare(example).unwrap();
    let document = source(&protocol.url, true, 1);
    let validated = validate_doc(&server, document.clone()).await["bundle"].clone();
    let release = json!(import_value(&server, validated).await);
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    assert!(protocol.state.requests.lock().unwrap().is_empty());
    post(&server, "/api/v1/runs", run(&release)).await;
    execute(&kernel, &document).await;
    assert_eq!(outcome(&server, "root").await["status"], "paused");
    assert_eq!(
        protocol.state.calls.load(Ordering::SeqCst),
        0,
        "MCP readOnlyHint cannot bypass the original approval"
    );
    let approval = request(
        &server,
        reqwest::Method::GET,
        "/api/v1/runs/root?view=recovery",
        VIEW,
        Value::Null,
    )
    .await
    .1["approvals"][0]
        .clone();
    assert_eq!(approval["call"]["name"], "project_read");
    let approval_id = approval["approval_id"].as_str().unwrap().to_owned();
    let before = budget(&kernel, &document).await;
    kernel.shutdown();
    drop(server);
    drop(kernel);

    let kernel = host(directory.path(), reads.clone()).await;
    let server = serve(kernel.router()).await;
    assert_eq!(
        request(
            &server,
            reqwest::Method::GET,
            "/api/v1/runs/root?view=recovery",
            VIEW,
            Value::Null
        )
        .await
        .1["approvals"][0],
        approval
    );
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/runs/root/control",
            ADMIN,
            json!({"action":"approve","approval_id":"apr_0000000000000000","allow":true})
        )
        .await
        .0,
        404
    );
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/runs/root/control",
            ADMIN,
            json!({"action":"approve","approval_id":approval_id,"allow":true,"continue_run":false})
        )
        .await
        .0,
        200
    );
    assert_eq!(budget(&kernel, &document).await, before);
    let (stop, task) = worker(&kernel);
    let command = json!({"action":"resume","idempotency_key":"resume-original"});
    control(&server, "root", command.clone()).await;
    let receipt = action_result(&server, "root", "resume-original").await;
    assert!(receipt["error"].is_null(), "{receipt}");
    let completed = outcome(&server, "root").await;
    assert_eq!(completed["status"], "completed");
    let output: Value =
        serde_json::from_str(completed["outcome"]["output"].as_str().unwrap()).unwrap();
    assert_eq!(output["value"]["structuredContent"]["value"], 8);
    assert_eq!(budget(&kernel, &document).await["used"]["tool_calls"], 1);
    assert_eq!(protocol.state.calls.load(Ordering::SeqCst), 1);
    assert!(protocol.state.sessions.load(Ordering::SeqCst) >= 2);
    assert_eq!(control(&server, "root", command).await["record"], receipt);
    assert_eq!(protocol.state.calls.load(Ordering::SeqCst), 1);
    stop.cancel();
    task.await.unwrap();
}

#[tokio::test]
async fn mcp_budget_floor_refuses_call_before_any_remote_effect() {
    let protocol = protocol_service::server().await;
    let directory = tempfile::tempdir().unwrap();
    let kernel = host(directory.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(kernel.router()).await;
    let document = source(&protocol.url, false, 0);
    let release = json!(import_value(&server, document.clone()).await);
    post(&server, "/api/v1/runs", run(&release)).await;
    let (stop, task) = worker(&kernel);
    assert_eq!(outcome(&server, "root").await["status"], "budget_exceeded");
    assert_eq!(protocol.state.calls.load(Ordering::SeqCst), 0);
    assert_eq!(budget(&kernel, &document).await["used"]["tool_calls"], 0);
    stop.cancel();
    task.await.unwrap();
}

#[tokio::test]
async fn uncertain_mcp_process() {
    let Ok(directory) = std::env::var("NOFY_MCP_CRASH_STATE") else {
        return;
    };
    let endpoint = std::env::var("NOFY_MCP_CRASH_ENDPOINT").unwrap();
    let kernel = host(
        std::path::Path::new(&directory),
        Arc::new(AtomicUsize::new(0)),
    )
    .await;
    let server = serve(kernel.router()).await;
    let document = source(&endpoint, false, 1);
    let release = json!(import_value(&server, document.clone()).await);
    post(&server, "/api/v1/runs", run(&release)).await;
    let prepared = kernel
        .control()
        .prepare(serde_json::from_value(document).unwrap())
        .unwrap();
    let supervisor = RunSupervisor::new(kernel.store().unwrap().clone())
        .with_lease_ttl(Duration::from_secs(2))
        .unwrap();
    tokio::spawn(async move {
        supervisor
            .execute_submitted(prepared.registry(), "root")
            .await
            .unwrap();
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let calls: usize = reqwest::Client::new()
                .get(format!("{}/count", endpoint.trim_end_matches("/mcp")))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if calls == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    std::process::exit(79);
}

#[tokio::test]
async fn original_mcp_intent_recovers_after_real_exit_without_repeating_server_effect() {
    let protocol = protocol_service::server().await;
    protocol.state.mode("wait");
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path().to_owned();
    let endpoint = protocol.url.clone();
    let result = tokio::task::spawn_blocking(move || {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "mcp::uncertain_mcp_process", "--nocapture"])
            .env("NOFY_MCP_CRASH_STATE", state)
            .env("NOFY_MCP_CRASH_ENDPOINT", endpoint)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(
        result.status.code(),
        Some(79),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(protocol.state.calls.load(Ordering::SeqCst), 1);
    let actual_effect = protocol.state.effects.lock().unwrap()[0].clone();
    protocol.state.release.cancel();
    protocol.state.mode("");
    tokio::time::sleep(Duration::from_millis(2100)).await;
    let kernel = host(directory.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(kernel.router()).await;
    let document = source(&protocol.url, false, 1);
    execute(&kernel, &document).await;
    assert_eq!(outcome(&server, "root").await["status"], "paused");
    assert_eq!(protocol.state.calls.load(Ordering::SeqCst), 1);
    let (status, rec) = request(
        &server,
        reqwest::Method::GET,
        "/api/v1/runs/root?view=recovery",
        VIEW,
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{rec}");
    let pending = &rec["reconciliation"]["root_tool"];
    assert_eq!(pending["call"]["name"], "project_read");
    let command = json!({"action":"reconcile","reconcile_kind":"root_tool","idempotency_key":"original-mcp-result","receipt":{"model_sequence":pending["model_sequence"],"call":pending["call"],"result":actual_effect,"is_error":false}});
    let (stop, task) = worker(&kernel);
    control(&server, "root", command.clone()).await;
    let receipt = action_result(&server, "root", "original-mcp-result").await;
    assert!(receipt["error"].is_null(), "{receipt}");
    assert_eq!(outcome(&server, "root").await["status"], "completed");
    assert_eq!(control(&server, "root", command).await["record"], receipt);
    assert_eq!(protocol.state.calls.load(Ordering::SeqCst), 1);
    assert_eq!(budget(&kernel, &document).await["used"]["tool_calls"], 1);
    stop.cancel();
    task.await.unwrap();
}

#[tokio::test]
async fn mcp_image_uses_original_media_instead_of_inline_checkpoint_bytes() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let bytes = vec![81, 82, 83, 84, 85, 86];
    let encoded = STANDARD.encode(&bytes);
    let protocol = protocol_service::server().await;
    *protocol.state.token.lock().unwrap() = "fixture-provider-token".into();
    *protocol.state.image_data.lock().unwrap() = Some(encoded.clone());
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured = requests.clone();
    let provider=serve(Router::new().route("/v1/chat/completions",route_post(move |Json(body):Json<Value>|{
        let captured=captured.clone();
        async move{
            let index={let mut requests=captured.lock().unwrap();let index=requests.len();requests.push(body);index};
            if index==0 {
                Json(json!({"choices":[{"index":0,"message":{"role":"assistant","content":"","tool_calls":[{"id":"mcp-original","type":"function","function":{"name":"project_read","arguments":"{\"value\":7}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":5,"completion_tokens":1}}))
            } else {
                Json(json!({"choices":[{"index":0,"message":{"role":"assistant","content":"Image received"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1}}))
            }
        }
    }))).await;
    let mut doc = source(&protocol.url, false, 1);
    let mut model = serde_json::to_value(document(&provider.url)).unwrap();
    model["modules"][0]["config"]["allow_private_networks"] = json!(true);
    model["modules"][3]["config"]["native_codec"] = json!("chat_completions_v1");
    doc["modules"]
        .as_array_mut()
        .unwrap()
        .extend(model["modules"].as_array().unwrap().iter().cloned());
    doc["modules"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|module| module["reference"] == r("quota"))
        .unwrap()["config"]["limits"]["max_model_calls"] = json!(2);
    doc["programs"]["execute"] = json!({"kind":"agent","definition":{"name":"mcp-visual-agent","model":r("model"),"prompt":r("prompt"),"tool_sources":[r("tools")],"settings":{"model":{"stream":false,"max_output_tokens":64}}}});
    let dir = tempfile::tempdir().unwrap();
    let kernel = host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(kernel.router()).await;
    let release = import_value(&server, doc).await;
    let (stop, worker) = worker(&kernel);
    post(&server,"/api/v1/runs",json!({"run_id":"mcp-media","thread_id":"mcp-media-thread","system":"mcp-assistant","release":release,"program":"execute","text":"Read the image","attachments":[]})).await;
    let done = outcome(&server, "mcp-media").await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(protocol.state.calls.load(Ordering::SeqCst), 1);
    {
        let calls = requests.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(!calls[0].to_string().contains(&encoded));
        assert_eq!(calls[1].to_string().matches(&encoded).count(), 1);
    }
    use nofy_agent_runtime::Checkpointer;
    let job = kernel
        .runtime_queries()
        .execution_job("mcp-media")
        .await
        .unwrap()
        .unwrap();
    let cp = kernel
        .runtime()
        .load(&job.submission.thread_key())
        .await
        .unwrap()
        .unwrap();
    let raw = serde_json::to_string(&cp).unwrap();
    assert!(!raw.contains(&encoded), "MCP image copied into checkpoint");
    assert!(raw.contains("\"type\":\"media\""));
    assert!(raw.contains("\"structuredContent\":{\"value\":8}"));
    stop.cancel();
    worker.await.unwrap();
}
