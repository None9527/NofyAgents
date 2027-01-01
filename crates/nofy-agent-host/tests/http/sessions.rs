use super::*;
use nofy_agent_runtime::{
    governance::{BudgetScope, BudgetStore},
    registry::{ModuleInstance, ModuleRef},
};

fn source(url: &str) -> SystemDocument {
    let mut value = serde_json::to_value(document(url)).unwrap();
    value["programs"]["chat"]["definition"]["settings"]["model"]["max_output_tokens"] = json!(32);
    value["modules"].as_array_mut().unwrap().extend([
        json!({"reference":{"id":"ledger","version":"1"},"factory":"resource.budget","config":{}}),
        json!({"reference":{"id":"quota","version":"1"},"factory":"governance.budget","config":{"limits":{"max_model_calls":2,"max_duration_ms":60000}},"dependencies":{"budget":{"id":"ledger","version":"1"}}}),
    ]);
    value["required_governance"] = json!([{"id":"quota","version":"1"}]);
    serde_json::from_value(value).unwrap()
}
fn send_turn(session_id: &str, release: &str, id: &str, key: &str) -> Value {
    json!({
        "session_id": session_id,
        "run_id": id,
        "thread_id": "stable-thread",
        "system": "portable-assistant",
        "release": release,
        "program": "chat",
        "text": id,
        "attachments": [],
        "idempotency_key": key,
    })
}
fn scope(host: &KernelHost, source: &SystemDocument) -> BudgetScope {
    let prepared = host.control().prepare(source.clone()).unwrap();
    let resolved = prepared
        .registry()
        .resolve(&[ModuleRef::new("quota", "1")])
        .unwrap();
    let ModuleInstance::Governance(profile) = &resolved.instances[&ModuleRef::new("quota", "1")]
    else {
        panic!("quota")
    };
    BudgetScope {
        root_run_id: "first".into(),
        identity: profile.identity().into(),
    }
}

#[tokio::test]
async fn real_http_sessions_enforce_task_scopes_and_queue_ownership_across_host_reopen() {
    let requests = Arc::new(Mutex::new(vec![]));
    let provider = serve(
        Router::new()
            .route("/v1/chat/completions", route_post(super::provider))
            .with_state(requests.clone()),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let original = host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(original.router()).await;
    let mut declaration = serde_json::to_value(source(&provider.url)).unwrap();
    let quota = declaration["modules"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|m| m["reference"]["id"] == "quota")
        .unwrap();
    quota["config"]["limits"]["max_model_calls"] = json!(1);
    let source: SystemDocument = serde_json::from_value(declaration).unwrap();
    let scope = scope(&original, &source);
    let release = import(&server, &source).await;
    let start_cmd = send_turn("conversation", &release, "first", "start-conv");
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/sessions/send",
            VIEW,
            start_cmd.clone()
        )
        .await
        .0,
        403
    );
    let receipt = post(&server, "/api/v1/sessions/send", start_cmd.clone()).await;
    assert_eq!(receipt["session"]["budget_root_run_id"], "first");
    assert!(receipt["session"].get("native_view_json").is_none());
    let replay = post(&server, "/api/v1/sessions/send", start_cmd.clone()).await;
    assert_eq!(replay["session"], receipt["session"]);
    assert_eq!(replay["created"], false);
    let mut conflicting = start_cmd.clone();
    conflicting["text"] = json!("different-payload");
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/sessions/send",
            ADMIN,
            conflicting
        )
        .await
        .0,
        409
    );
    assert_eq!(
        request(
            &server,
            reqwest::Method::GET,
            "/api/v1/sessions/missing",
            VIEW,
            Value::Null
        )
        .await
        .0,
        404
    );
    assert_eq!(
        request(
            &server,
            reqwest::Method::GET,
            "/api/v1/sessions?limit=0",
            VIEW,
            Value::Null
        )
        .await
        .0,
        422
    );
    let registry = original
        .control()
        .prepare(source.clone())
        .unwrap()
        .registry()
        .clone();
    nofy_agent_runtime::supervisor::RunSupervisor::new(original.store().unwrap().clone())
        .execute_submitted(&registry, "first")
        .await
        .unwrap();
    let before = original
        .store()
        .unwrap()
        .inspect(&scope)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(before.used.model_calls, 1);
    drop(server);
    drop(original);
    let reopened = host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(reopened.router()).await;
    let readback = post(&server, "/api/v1/sessions/send", start_cmd).await;
    assert_eq!(readback["session"]["budget_root_run_id"], "first");
    assert_eq!(readback["created"], false);
    let live_after_reopen = request(
        &server,
        reqwest::Method::GET,
        "/api/v1/sessions/conversation",
        VIEW,
        Value::Null,
    )
    .await
    .1;
    assert_eq!(live_after_reopen["active_run_id"], "first");
    for (id, key) in [("second", "turn-2"), ("third", "turn-3")] {
        post(
            &server,
            "/api/v1/sessions/send",
            json!({
                "session_id": "conversation",
                "run_id": id,
                "text": id,
                "attachments": [],
                "idempotency_key": key
            }),
        )
        .await;
    }
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let worker_host = reopened.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(worker_stop, 2).await.unwrap() });
    assert_eq!(outcome(&server, "second").await["status"], "completed");
    assert_eq!(outcome(&server, "third").await["status"], "budget_exceeded");
    assert_eq!(requests.lock().unwrap().len(), 2);
    let second_request = requests.lock().unwrap()[1].clone();
    let transcript = second_request["messages"].to_string();
    assert!(transcript.contains("first") && transcript.contains("second"));
    let after = reopened
        .store()
        .unwrap()
        .inspect(&scope)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.used.model_calls, 1);
    assert_eq!(after.deadline_ms, before.deadline_ms);
    assert_eq!(after.created_at_ms, before.created_at_ms);
    let second_scope = BudgetScope {
        root_run_id: "second".into(),
        ..scope.clone()
    };
    let second = reopened
        .store()
        .unwrap()
        .inspect(&second_scope)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.used.model_calls, 1);
    let third_scope = BudgetScope {
        root_run_id: "third".into(),
        ..scope
    };
    assert!(
        reopened
            .store()
            .unwrap()
            .inspect(&third_scope)
            .await
            .unwrap()
            .is_none()
    );
    let (status, session) = request(
        &server,
        reqwest::Method::GET,
        "/api/v1/sessions/conversation",
        VIEW,
        Value::Null,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(session["active_run_id"], "third");
    assert!(session.get("native_view_json").is_none());
    let (status, turns_page) = request(
        &server,
        reqwest::Method::GET,
        "/api/v1/sessions/conversation?view=turns&limit=2",
        VIEW,
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{turns_page}");
    let turns = turns_page["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0]["run_id"], "first");
    assert_eq!(turns[1]["run_id"], "second");
    let after_cursor = turns_page["next_cursor"].as_str().unwrap();
    let (status, tail_page) = request(
        &server,
        reqwest::Method::GET,
        &format!("/api/v1/sessions/conversation?view=turns&after={after_cursor}"),
        VIEW,
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{tail_page}");
    assert_eq!(tail_page["turns"][0]["run_id"], "third");
    assert_eq!(
        request(
            &server,
            reqwest::Method::GET,
            "/api/v1/sessions",
            VIEW,
            Value::Null
        )
        .await
        .1["sessions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    stop.cancel();
    worker.await.unwrap();
}

#[tokio::test]
async fn session_host_process() {
    let Ok(path) = std::env::var("NOFY_SESSION_STATE") else {
        return;
    };
    let url = std::env::var("NOFY_SESSION_SERVICE").unwrap();
    let host = host(std::path::Path::new(&path), Arc::new(AtomicUsize::new(0))).await;
    let source = source(&url);
    let registry = host
        .control()
        .prepare(source.clone())
        .unwrap()
        .registry()
        .clone();
    let server = serve(host.router()).await;
    let release = import(&server, &source).await;
    post(
        &server,
        "/api/v1/sessions/send",
        send_turn("conversation", &release, "first", "start-conv"),
    )
    .await;
    for (id, key) in [("second", "turn-2"), ("third", "turn-3")] {
        post(
            &server,
            "/api/v1/sessions/send",
            json!({
                "session_id": "conversation",
                "run_id": id,
                "text": id,
                "attachments": [],
                "idempotency_key": key
            }),
        )
        .await;
    }
    let supervisor =
        nofy_agent_runtime::supervisor::RunSupervisor::new(host.store().unwrap().clone())
            .with_lease_ttl(Duration::from_secs(2))
            .unwrap();
    supervisor
        .execute_submitted(&registry, "first")
        .await
        .unwrap();
    tokio::spawn(async move {
        supervisor
            .execute_submitted(&registry, "second")
            .await
            .unwrap()
    });
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let count: usize = reqwest::Client::new()
                .get(format!("{url}/count"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if count == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    // Deliberately abandon the second dispatched request without unwinding.
    std::process::exit(93);
}

#[tokio::test]
async fn hard_exit_during_a_later_root_reconciles_against_original_session_reservation_without_redispatch()
 {
    let count = Arc::new(AtomicUsize::new(0));
    let provider = serve(
        Router::new()
            .route(
                "/count",
                axum::routing::get({
                    let count = count.clone();
                    move || {
                        let count = count.clone();
                        async move { Json(count.load(Ordering::SeqCst)) }
                    }
                }),
            )
            .route(
                "/v1/chat/completions",
                route_post({
                    let count = count.clone();
                    move || {
                        let count = count.clone();
                        async move {
                            if count.fetch_add(1, Ordering::SeqCst) == 1 {
                                std::future::pending::<()>().await;
                            }
                            let events = nofy_test_support::sse::chat_completion_events_exact(
                                "first answer",
                                "test-model",
                            );
                            Sse::new(futures::stream::iter(
                                events.into_iter().map(Ok::<_, Infallible>),
                            ))
                        }
                    }
                }),
            ),
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().to_owned();
    let url = provider.url.clone();
    let output = tokio::time::timeout(
        Duration::from_secs(30),
        tokio::task::spawn_blocking(move || {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "sessions::session_host_process", "--nocapture"])
                .env("NOFY_SESSION_STATE", path)
                .env("NOFY_SESSION_SERVICE", url)
                .output()
                .unwrap()
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        output.status.code(),
        Some(93),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(count.load(Ordering::SeqCst), 2);
    tokio::time::sleep(Duration::from_millis(2100)).await;
    let reopened = host(directory.path(), Arc::new(AtomicUsize::new(0))).await;
    let scope = scope(&reopened, &source(&provider.url));
    let before = reopened
        .store()
        .unwrap()
        .inspect(&scope)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(before.used.model_calls, 1);
    assert_eq!(before.reserved.model_calls, 1);
    let server = serve(reopened.router()).await;
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let worker_host = reopened.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(worker_stop, 2).await.unwrap() });
    assert_eq!(outcome(&server, "second").await["status"], "paused");
    let (status, rec) = request(
        &server,
        reqwest::Method::GET,
        "/api/v1/runs/second?view=recovery",
        VIEW,
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{rec}");
    let targets = &rec["reconciliation"]["models"];
    assert_eq!(targets.as_array().unwrap().len(), 1);
    assert_eq!(targets[0]["ticket"]["request"]["run_id"], "second");
    let response = nofy_agent_runtime::ModelResponse {
        output: "recovered answer".into(),
        input_tokens: 3,
        output_tokens: 2,
        ..Default::default()
    };
    let proof_cmd = json!({
        "action": "reconcile",
        "reconcile_kind": "model",
        "idempotency_key": "proof",
        "receipt": {
            "ticket": targets[0]["ticket"],
            "result": {"kind": "completed", "response": response}
        }
    });
    control(&server, "second", proof_cmd.clone()).await;
    let action = action_result(&server, "second", "proof").await;
    assert!(action["error"].is_null(), "{action}");
    assert_eq!(action["outcome"]["Completed"]["output"], "recovered answer");
    assert_eq!(outcome(&server, "third").await["status"], "budget_exceeded");
    assert_eq!(count.load(Ordering::SeqCst), 2);
    let after = reopened
        .store()
        .unwrap()
        .inspect(&scope)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.used.model_calls, 2);
    assert_eq!(after.reserved.model_calls, 0);
    assert_eq!(after.created_at_ms, before.created_at_ms);
    assert_eq!(after.deadline_ms, before.deadline_ms);
    assert_eq!(
        request(
            &server,
            reqwest::Method::GET,
            "/api/v1/sessions/conversation",
            VIEW,
            Value::Null
        )
        .await
        .1["active_run_id"],
        "third"
    );
    assert_eq!(
        control(&server, "second", proof_cmd).await["record"],
        action
    );
    assert_eq!(count.load(Ordering::SeqCst), 2);
    stop.cancel();
    worker.await.unwrap();
}

#[tokio::test]
async fn http_pin_mode_and_queued_turns_always_execute_target_release() {
    let v1_requests = Arc::new(Mutex::new(vec![]));
    let v2_requests = Arc::new(Mutex::new(vec![]));
    let provider_v1 = serve(
        Router::new()
            .route("/v1/chat/completions", route_post(super::provider))
            .with_state(v1_requests.clone()),
    )
    .await;
    let provider_v2 = serve(
        Router::new()
            .route("/v1/chat/completions", route_post(super::provider))
            .with_state(v2_requests.clone()),
    )
    .await;

    let dir = tempfile::tempdir().unwrap();
    let original = host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(original.router()).await;

    let doc1 = document(&provider_v1.url);
    let system_name = doc1.name.clone();
    let rel1 = import(&server, &doc1).await;
    activate(&server, &system_name, &rel1, "apply-v1", None).await;
    // Exercise a real native archived history prefix, not only the inline
    // tail, when the next turn adopts a different frozen composition.
    let mut first = send_turn("pin-http", &rel1, "r1", "start-1");
    first["attachments"] =
        json!((0..3).map(|i|
        json!({"type":"text","text":format!("c12-history-{i}:{}", "x".repeat(32768))})
    ).collect::<Vec<_>>());
    let started = post(&server, "/api/v1/sessions/send", first).await;
    let rev = started["session_revision"].as_str().unwrap().to_string();

    // Run Turn 1 on rel1.
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let worker_host = original.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(worker_stop, 2).await.unwrap() });
    assert_eq!(outcome(&server, "r1").await["status"], "completed");
    assert_eq!(v1_requests.lock().unwrap().len(), 1);
    assert_eq!(v2_requests.lock().unwrap().len(), 0);
    stop.cancel();
    worker.await.unwrap();
    drop(server);
    drop(original);

    // Reopen host without a worker running, activate rel2, then queue TWO consecutive HTTP turns!
    let reopened = host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(reopened.router()).await;
    let rel2 = import(&server, &document(&provider_v2.url)).await;
    assert_ne!(rel1, rel2);
    activate(&server, &system_name, &rel2, "apply-v2", Some("1")).await;
    for (cmd_id, run_id, text) in [("t2", "r2", "second"), ("t3", "r3", "third")] {
        post(
            &server,
            "/api/v1/sessions/send",
            json!({
                "session_id": "pin-http",
                "run_id": run_id,
                "text": text,
                "attachments": [],
                "expected_revision": rev,
                "idempotency_key": cmd_id
            }),
        )
        .await;
    }

    // Start worker -> BOTH r2 and r3 must execute on provider_v2!
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let worker_host = reopened.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(worker_stop, 2).await.unwrap() });
    assert_eq!(outcome(&server, "r2").await["status"], "completed");
    assert_eq!(outcome(&server, "r3").await["status"], "completed");
    assert_eq!(v1_requests.lock().unwrap().len(), 1);
    assert_eq!(v2_requests.lock().unwrap().len(), 2);
    {
        let requests = v2_requests.lock().unwrap();
        for request in requests.iter() {
            let history = request["messages"].to_string();
            for i in 0..3 {
                assert!(history.contains(&format!("c12-history-{i}:{}", "x".repeat(32768))));
            }
        }
    }

    // Pin back to rel1 via session.mutate -> next HTTP turn MUST execute rel1!
    let pinned = post(
        &server,
        "/api/v1/sessions/pin-http/mutate",
        json!({
            "action": "pin_release",
            "pin_mode": {"mode": "pinned", "release": rel1},
            "expected_revision": rev,
            "idempotency_key": "pin-back-r1"
        }),
    )
    .await;
    let pin_rev = pinned["session_revision"].as_str().unwrap().to_owned();
    post(
        &server,
        "/api/v1/sessions/send",
        json!({
            "session_id": "pin-http",
            "run_id": "r4",
            "text": "back-to-v1",
            "attachments": [],
            "expected_revision": pin_rev,
            "idempotency_key": "t4"
        }),
    )
    .await;
    assert_eq!(outcome(&server, "r4").await["status"], "completed");
    assert_eq!(v1_requests.lock().unwrap().len(), 2);
    assert_eq!(v2_requests.lock().unwrap().len(), 2);
    {
        let requests = v1_requests.lock().unwrap();
        let history = requests[1]["messages"].to_string();
        for i in 0..3 {
            assert!(history.contains(&format!("c12-history-{i}:{}", "x".repeat(32768))));
        }
    }
    assert_eq!(
        reopened
            .store()
            .unwrap()
            .session("pin-http")
            .await
            .unwrap()
            .unwrap()
            .session
            .release,
        rel1
    );

    stop.cancel();
    worker.await.unwrap();
}

#[tokio::test]
async fn implicit_start_and_fork_replay_freeze_original_release_and_source() {
    let provider1 = serve(
        Router::new()
            .route("/v1/chat/completions", route_post(super::provider))
            .with_state(Arc::new(Mutex::new(vec![]))),
    )
    .await;
    let provider2 = serve(
        Router::new()
            .route("/v1/chat/completions", route_post(super::provider))
            .with_state(Arc::new(Mutex::new(vec![]))),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let kernel = host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(kernel.router()).await;
    let doc1 = document(&provider1.url);
    let system = doc1.name.clone();
    let release1 = import(&server, &doc1).await;
    activate(&server, &system, &release1, "implicit-release-1", None).await;
    let run_body = json!({"system":system,"text":"original root","idempotency_key":"implicit-run"});
    let session_body = json!({"session_id":"implicit-session","system":system,"text":"first turn","idempotency_key":"implicit-start"});
    let run_first = post(&server, "/api/v1/runs", run_body.clone()).await;
    let session_first = post(&server, "/api/v1/sessions/send", session_body.clone()).await;
    let session_root = session_first["run_id"].as_str().unwrap().to_owned();
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let worker_host = kernel.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(worker_stop, 2).await.unwrap() });
    assert_eq!(outcome(&server, &session_root).await["status"], "completed");
    let fork_body = json!({"source_session_id":"implicit-session","session_id":"implicit-child","idempotency_key":"implicit-fork","text":"new branch"});
    let fork_first = post(&server, "/api/v1/sessions/branch", fork_body.clone()).await;

    let release2 = import(&server, &document(&provider2.url)).await;
    assert_ne!(release1, release2);
    activate(&server, &system, &release2, "implicit-release-2", Some("1")).await;
    let turn = post(&server, "/api/v1/sessions/send",
        json!({"session_id":"implicit-session","text":"second turn","idempotency_key":"implicit-turn"})).await;
    assert_eq!(
        outcome(&server, turn["run_id"].as_str().unwrap()).await["status"],
        "completed"
    );

    let root_replay = post(&server, "/api/v1/runs", run_body).await;
    assert_eq!(root_replay["run_id"], run_first["run_id"]);
    assert_eq!(root_replay["release"], release1);
    assert_eq!(root_replay["created"], false);
    let start_replay = post(&server, "/api/v1/sessions/send", session_body.clone()).await;
    assert_eq!(
        start_replay["request_digest"],
        session_first["request_digest"]
    );
    assert_eq!(start_replay["session"]["release"], release1);
    assert_eq!(start_replay["created"], false);
    let fork_replay = post(&server, "/api/v1/sessions/branch", fork_body).await;
    assert_eq!(fork_replay["request_digest"], fork_first["request_digest"]);
    assert_eq!(fork_replay["session"]["release"], release1);
    let mut changed = session_body;
    changed["release"] = json!(release2);
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/sessions/send",
            ADMIN,
            changed
        )
        .await
        .0,
        409
    );
    stop.cancel();
    worker.await.unwrap();
}
