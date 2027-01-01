use super::*;
use nofy_agent_runtime::supervisor::RunSupervisor;

fn source(url: &str, script: bool) -> SystemDocument {
    let mut d = serde_json::to_value(document(url)).unwrap();
    d["programs"]["chat"]["definition"]["schema_version"] = json!(2);
    d["programs"]["chat"]["definition"]["session_policy"] = json!({"id":"session","version":"1"});
    let module = if script {
        json!({"reference":{"id":"session","version":"1"},"factory":"session_policy.programmed","config":{"source":
        "#{decision: \"allow\", reason: \"external source\", session_id: args.request.session_id, display_name: if args.phase == \"create\" { \"source session\" } else { () }, archive: false}"}})
    } else {
        json!({"reference":{"id":"session","version":"1"},"factory":"session_policy.rules","config":{
        "naming":{"prefix":"coding"},"admission":{"when_busy":"queue"},"routing":{"mode":"labels","keys":["project"]},"history":{"archive_after_idle_seconds":null}}})
    };
    d["modules"].as_array_mut().unwrap().push(module);
    serde_json::from_value(d).unwrap()
}
fn start(release: &str, id: &str) -> Value {
    json!({
        "session_id": "conversation",
        "run_id": "first",
        "thread_id": "first",
        "system": "portable-assistant",
        "release": release,
        "program": "chat",
        "text": "hello",
        "attachments": [],
        "labels": {"project": "nofy"},
        "idempotency_key": id
    })
}
fn mutate_cmd(action: &str, id: &str, revision: &str) -> Value {
    json!({
        "action": action,
        "expected_revision": revision,
        "idempotency_key": id
    })
}
async fn get(server: &Serving, path: &str) -> Value {
    let (status, value) = request(server, reqwest::Method::GET, path, ADMIN, Value::Null).await;
    assert_eq!(status, 200, "{value}");
    value
}
#[tokio::test]
async fn declared_rules_and_session_http_controls_share_exact_replay_and_quiescent_boundary() {
    let calls = Arc::new(Mutex::new(vec![]));
    let provider = serve(
        Router::new()
            .route("/v1/chat/completions", route_post(super::provider))
            .with_state(calls.clone()),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let kernel = host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(kernel.router()).await;
    let source = source(&provider.url, false);
    let registry = kernel
        .control()
        .prepare(source.clone())
        .unwrap()
        .registry()
        .clone();
    let release = import(&server, &source).await;
    assert!(
        get(&server, "/api/v1/protocol").await["operations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|op| op["operation"] == "session.mutate")
    );
    let command = start(&release, "start");
    let first = post(&server, "/api/v1/sessions/send", command.clone()).await;
    assert_eq!(first["phase"], "applied");
    assert_eq!(first["session"]["display_name"], "coding conversation");
    assert!(calls.lock().unwrap().is_empty());
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/sessions/conversation/mutate",
            ADMIN,
            mutate_cmd("close", "busy", "0")
        )
        .await
        .0,
        409
    );
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/sessions/conversation/mutate",
            VIEW,
            mutate_cmd("close", "deny", "0")
        )
        .await
        .0,
        403
    );
    RunSupervisor::new(kernel.store().unwrap().clone())
        .execute_submitted(&registry, "first")
        .await
        .unwrap();
    let proposal = post(
        &server,
        "/api/v1/sessions/conversation/mutate",
        json!({"action":"archive","dry_run":true,"expected_revision":"0"}),
    )
    .await;
    assert_eq!(proposal["applicable"], true);
    assert_eq!(
        get(&server, "/api/v1/sessions/conversation").await["session_revision"],
        "0"
    );
    let mut update = mutate_cmd("metadata", "metadata", "0");
    update["display_name"] = json!("renamed");
    update["labels"] = json!({"project":"updated"});
    let edited = post(
        &server,
        "/api/v1/sessions/conversation/mutate",
        update.clone(),
    )
    .await;
    assert_eq!(edited["session_revision"], "1");
    post(
        &server,
        "/api/v1/sessions/conversation/mutate",
        mutate_cmd("close", "close", "1"),
    )
    .await;
    post(
        &server,
        "/api/v1/sessions/conversation/mutate",
        mutate_cmd("archive", "archive", "2"),
    )
    .await;
    assert!(
        get(&server, "/api/v1/sessions").await["sessions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        get(&server, "/api/v1/sessions?include_archived=true").await["sessions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let replay_start = post(&server, "/api/v1/sessions/send", command).await;
    assert_eq!(replay_start["command_id"], first["command_id"]);
    assert_eq!(replay_start["session"], first["session"]);
    assert_eq!(
        get(
            &server,
            "/api/v1/sessions/conversation?view=command&command_id=metadata"
        )
        .await,
        edited
    );
    assert_eq!(
        post(&server, "/api/v1/sessions/conversation/mutate", update).await,
        edited
    );
    post(
        &server,
        "/api/v1/sessions/conversation/mutate",
        mutate_cmd("unarchive", "unarchive", "3"),
    )
    .await;
    post(
        &server,
        "/api/v1/sessions/conversation/mutate",
        mutate_cmd("reopen", "reopen", "4"),
    )
    .await;
    assert_eq!(calls.lock().unwrap().len(), 1);
    let p = get(&server, "/api/v1/sessions/conversation?view=policy").await;
    assert!(p["runtime_store"].is_object(), "{p}");
    assert!(p.get("runtime_store_json").is_none());
}

#[cfg(feature = "rhai-extensions")]
#[tokio::test]
async fn programmed_session_factory_runs_in_real_loader_and_keeps_frozen_source_after_reopen() {
    let calls = Arc::new(Mutex::new(vec![]));
    let provider = serve(
        Router::new()
            .route("/v1/chat/completions", route_post(super::provider))
            .with_state(calls.clone()),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let kernel = host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(kernel.router()).await;
    let original = source(&provider.url, true);
    let release = import(&server, &original).await;
    let first = post(
        &server,
        "/api/v1/sessions/send",
        start(&release, "source-start"),
    )
    .await;
    assert_eq!(first["phase"], "applied");
    assert_eq!(first["session"]["display_name"], "source session");
    assert!(calls.lock().unwrap().is_empty());
    let binding = get(
        &server,
        "/api/v1/sessions/conversation?view=binding&run_id=first",
    )
    .await;
    assert_eq!(binding["policy_admission"]["phase"], "allowed", "{binding}");
    assert!(binding.get("policy_admission_json").is_none());
    drop(server);
    drop(kernel);
    let reopened = host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(reopened.router()).await;
    let replayed = post(
        &server,
        "/api/v1/sessions/send",
        start(&release, "source-start"),
    )
    .await;
    assert_eq!(replayed["session"], first["session"]);
    assert_eq!(replayed["created"], false);
    let state = get(&server, "/api/v1/sessions/conversation").await;
    assert_eq!(state["policy"]["module"]["id"], "session");
    assert_eq!(state["display_name"], "source session");
}

#[cfg(feature = "rhai-extensions")]
#[tokio::test]
async fn malformed_policy_output_rejects_start_without_dispatch_and_can_be_queried_without_instance()
 {
    let dir = tempfile::tempdir().unwrap();
    let kernel = host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(kernel.router()).await;
    let mut d = serde_json::to_value(source("http://127.0.0.1:1", true)).unwrap();
    d["modules"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|m| m["factory"] == "session_policy.programmed")
        .unwrap()["config"]["source"] = json!("#{decision: \"allow\"}");
    let release = import(&server, &serde_json::from_value(d).unwrap()).await;
    let failed = post(
        &server,
        "/api/v1/sessions/send",
        start(&release, "invalid-source"),
    )
    .await;
    assert_eq!(failed["phase"], "rejected");
    assert_eq!(failed["error"]["code"], "policy_invalid");
    assert!(
        kernel
            .store()
            .unwrap()
            .execution_job("first")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        kernel
            .store()
            .unwrap()
            .session("conversation")
            .await
            .unwrap()
            .is_none()
    );
    let readback = get(
        &server,
        "/api/v1/sessions/conversation?view=command&command_id=invalid-source",
    )
    .await;
    assert_eq!(readback["phase"], failed["phase"]);
    assert_eq!(readback["error"], failed["error"]);
}

#[cfg(feature = "rhai-extensions")]
#[tokio::test]
async fn rejected_turn_releases_fifo_from_its_receipt() {
    let calls = Arc::new(Mutex::new(vec![]));
    let provider = serve(
        Router::new()
            .route("/v1/chat/completions", route_post(super::provider))
            .with_state(calls.clone()),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let kernel = host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(kernel.router()).await;
    let mut doc = serde_json::to_value(source(&provider.url, true)).unwrap();
    doc["modules"].as_array_mut().unwrap().last_mut().unwrap()["config"]["source"] = json!(
        r#"#{decision: if args.phase == "admit_turn" && args.session.busy { "deny" } else { "allow" },
            reason: "busy policy", session_id: args.request.session_id, display_name: (), archive: false}"#
    );
    let doc: SystemDocument = serde_json::from_value(doc).unwrap();
    let registry = kernel
        .control()
        .prepare(doc.clone())
        .unwrap()
        .registry()
        .clone();
    let release = import(&server, &doc).await;
    post(&server, "/api/v1/sessions/send", start(&release, "start")).await;
    let submit = |id| {
        let mut body = run(&release, id);
        body["thread_id"] = json!("first");
        body
    };
    post(&server, "/api/v1/runs", submit("policy-denied")).await;
    let store = kernel.store().unwrap();
    let supervisor = RunSupervisor::new(store.clone());
    supervisor
        .execute_submitted(&registry, "first")
        .await
        .unwrap();
    assert_eq!(
        store.managed_queue_heads(0, 10).await.unwrap()[0].1,
        "policy-denied"
    );
    let error = supervisor
        .execute_queue_head(&registry, "policy-denied")
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("policy_rejected: busy policy"),
        "{error}"
    );
    let receipt = get(&server, "/api/v1/runs/policy-denied").await;
    assert_eq!(receipt["run"]["status"], "cancelled");
    assert!(receipt["execution"].is_null());
    let denied = get(
        &server,
        "/api/v1/sessions/conversation?view=binding&run_id=policy-denied",
    )
    .await;
    assert!(denied["native_admission"].is_null());
    assert_eq!(denied["policy_admission"]["phase"], "rejected");
    assert_eq!(denied["policy_admission"]["proposal"]["decision"], "deny");
    assert!(denied["policy_admission"]["error"].is_null());
    assert!(store.managed_queue_heads(0, 10).await.unwrap().is_empty());

    // Inject a policy evaluator outcome that could not be confirmed. The
    // ordinary managed job stays independently auditable, but never became
    // an execution member and must not appear as a fake denied proposal.
    use nofy_agent_runtime::runtime_contract::{SessionError, SessionLifecycle};
    post(&server, "/api/v1/runs", submit("policy-faulted")).await;
    let intent = SessionLifecycle::prepare_session_admission(store, "policy-faulted")
        .await
        .unwrap()
        .unwrap();
    SessionLifecycle::persist_session_admission_fault(
        store,
        intent,
        SessionError {
            code: "policy_evaluation_unconfirmed".into(),
            message: "fixture evaluator unknown".into(),
        },
    )
    .await
    .unwrap();
    let faulted = get(
        &server,
        "/api/v1/sessions/conversation?view=binding&run_id=policy-faulted",
    )
    .await;
    assert!(faulted["native_admission"].is_null());
    assert_eq!(faulted["policy_admission"]["phase"], "evaluation_failed");
    assert_eq!(
        faulted["policy_admission"]["error"]["code"],
        "policy_evaluation_unconfirmed"
    );
    assert!(faulted["policy_admission"]["proposal"].is_null());
    let receipt = get(&server, "/api/v1/runs/policy-faulted").await;
    assert_eq!(receipt["run"]["status"], "cancelled");
    assert!(receipt["execution"].is_null());
    let history = get(&server, "/api/v1/sessions/conversation?view=turns").await;
    assert_eq!(
        history["turns"]
            .as_array()
            .unwrap()
            .iter()
            .map(|turn| turn["run_id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["first"]
    );
    assert!(store.managed_queue_heads(0, 10).await.unwrap().is_empty());
    post(&server, "/api/v1/runs", submit("after-denial")).await;
    supervisor
        .execute_queue_head(&registry, "after-denial")
        .await
        .unwrap();
    assert_eq!(
        get(&server, "/api/v1/runs/after-denial").await["execution"]["status"],
        "completed"
    );
    let history = get(&server, "/api/v1/sessions/conversation?view=turns").await;
    assert_eq!(
        history["turns"]
            .as_array()
            .unwrap()
            .iter()
            .map(|turn| turn["run_id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["first", "after-denial"]
    );
    assert_eq!(calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn session_titles_skip_governed_models_and_require_a_completed_response() {
    let calls = Arc::new(Mutex::new(vec![]));
    let provider = serve(
        Router::new()
            .route("/v1/chat/completions", route_post(super::provider))
            .with_state(calls.clone()),
    )
    .await;
    for limit in [Some(0), Some(1), None] {
        calls.lock().unwrap().clear();
        let dir = tempfile::tempdir().unwrap();
        let kernel = host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
        let server = serve(kernel.router()).await;
        let mut doc = serde_json::to_value(document(&provider.url)).unwrap();
        if let Some(limit) = limit {
            doc["required_governance"] = json!([{"id":"quota","version":"1"}]);
            doc["modules"].as_array_mut().unwrap().extend([
                json!({"reference":{"id":"ledger","version":"1"},"factory":"resource.budget","config":{}}),
                json!({"reference":{"id":"quota","version":"1"},"factory":"governance.budget",
                    "config":{"limits":{"max_model_calls":limit}},"dependencies":{"budget":{"id":"ledger","version":"1"}}}),
            ]);
        }
        let doc: SystemDocument = serde_json::from_value(doc).unwrap();
        let registry = kernel
            .control()
            .prepare(doc.clone())
            .unwrap()
            .registry()
            .clone();
        let release = import(&server, &doc).await;
        post(&server, "/api/v1/sessions/send", start(&release, "start")).await;
        let store = kernel.store().unwrap();
        let supervisor = RunSupervisor::new(store.clone());
        supervisor
            .execute_submitted(&registry, "first")
            .await
            .unwrap();
        let (claim, waiting) = store.claim_session_title().await.unwrap();
        assert_eq!(claim.is_some(), limit != Some(0));
        assert!(!waiting);
        let title = supervisor
            .generate_session_title(&registry, "first", CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(title.is_some(), limit.is_none());
        assert_eq!(calls.lock().unwrap().len(), limit.unwrap_or(2));
        assert_eq!(
            get(&server, "/api/v1/sessions/conversation").await["display_name"],
            "hello"
        );
    }
}
