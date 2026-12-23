use super::*;
use nofy_agent_runtime::supervisor::RunSupervisor;

fn conversation_document(url: &str) -> SystemDocument {
    let mut value = serde_json::to_value(document(url)).unwrap();
    value["programs"]["chat"]["definition"]["settings"]["model"]["max_output_tokens"] = json!(32);
    value["modules"].as_array_mut().unwrap().extend([
        json!({"reference":{"id":"ledger","version":"1"},"factory":"resource.budget","config":{}}),
        json!({"reference":{"id":"quota","version":"1"},"factory":"governance.budget","config":{"limits":{"max_model_calls":2,"max_duration_ms":60000}},"dependencies":{"budget":{"id":"ledger","version":"1"}}})
    ]);
    value["required_governance"] = json!([{"id":"quota","version":"1"}]);
    serde_json::from_value(value).unwrap()
}
#[tokio::test]
async fn queued_session_turns_and_shared_budget_continue_after_forward_and_reverse_migration() {
    let requests = Arc::new(Mutex::new(vec![]));
    let provider = serve(
        Router::new()
            .route(
                "/v1/chat/completions",
                route_post(super::super::super::provider),
            )
            .with_state(requests.clone()),
    )
    .await;
    let dir = nofy_test_support::canonical_tempdir().unwrap();
    let host = host(&dir.path().join("host"), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(host.router()).await;
    let doc = conversation_document(&provider.url);
    let registry = host
        .control()
        .prepare(doc.clone())
        .unwrap()
        .registry()
        .clone();
    let release = import(&server, &doc).await;
    let storage = storage(&server, &dir.path().join("external")).await;
    let created = post(
        &server,
        "/api/v1/sessions/send",
        json!({
            "session_id": "conversation",
            "run_id": "first",
            "thread_id": "stable-thread",
            "system": "portable-assistant",
            "release": release,
            "program": "chat",
            "text": "first",
            "attachments": []
        }),
    )
    .await;
    let adoption = created["session"].clone();
    for id in ["second", "third"] {
        post(
            &server,
            "/api/v1/sessions/send",
            json!({
                "session_id": "conversation",
                "run_id": id,
                "text": id,
                "attachments": []
            }),
        )
        .await;
    }
    RunSupervisor::new(host.store().unwrap().clone())
        .execute_submitted(&registry, "first")
        .await
        .unwrap();
    let scope = scoped(&host, "portable-assistant", "first").await;
    let original = budget(&host, &scope).await.unwrap();
    assert_eq!(original["used"]["model_calls"], 1);
    let first_turns = read(&server, "/api/v1/sessions/conversation?view=turns").await;
    let cursor = first_turns["turns"][0]["sequence"].as_u64().unwrap();
    let first_record = read(&server, "/api/v1/runs/first?view=result").await;
    let invalid = request(
        &server,
        reqwest::Method::POST,
        "/api/v1/resources/inspect",
        ADMIN,
        json!({
            "kind": "runtime_storage",
            "action": "plan",
            "params": selection(&storage, true)
        }),
    )
    .await;
    assert_eq!(invalid.0, 422, "{}", invalid.1);
    assert!(!host.loader().model_status().stopping);
    let abort_plan = plan(&server, &storage, false).await;
    prepare(&server, &storage, false, "session-abort", &abort_plan).await;
    assert_eq!(
        post(
            &server,
            "/api/v1/resources/apply",
            json!({
                "kind": "runtime_storage",
                "action": "abort",
                "payload": command("session-abort", &abort_plan)
            })
        )
        .await["phase"],
        "aborted"
    );
    assert!(!host.loader().model_status().stopping);
    assert_eq!(budget(&host, &scope).await.unwrap(), original);
    relocate(&host, &server, &storage, false, "session-forward").await;
    assert_eq!(budget(&host, &scope).await.unwrap(), original);
    assert_eq!(
        read(&server, "/api/v1/runs/first?view=result").await,
        first_record
    );
    let (stop, worker) = start(&host);
    assert_eq!(outcome(&server, "second").await["status"], "completed");
    assert_eq!(outcome(&server, "third").await["status"], "budget_exceeded");
    assert_eq!(requests.lock().unwrap().len(), 2);
    let messages = requests.lock().unwrap()[1]["messages"].to_string();
    assert!(messages.contains("first") && messages.contains("second"));
    let after = budget(&host, &scope).await.unwrap();
    assert_eq!(after["used"]["model_calls"], 2);
    assert_eq!(after["deadline_ms"], original["deadline_ms"]);
    assert_eq!(after["created_at_ms"], original["created_at_ms"]);
    let mut foreign = scope.clone().unwrap();
    foreign.root_run_id = "second".into();
    assert!(
        host.store()
            .unwrap()
            .inspect(&foreign)
            .await
            .unwrap()
            .is_none()
    );
    relocate(&host, &server, &storage, true, "session-reverse").await;
    assert_eq!(budget(&host, &scope).await.unwrap(), after);
    let session = read(&server, "/api/v1/sessions/conversation").await;
    assert_eq!(session["session_id"], adoption["session_id"]);
    assert_eq!(session["root_run_id"], adoption["root_run_id"]);
    assert_eq!(session["thread_id"], adoption["thread_id"]);
    assert_eq!(session["created_at_ms"], adoption["created_at_ms"]);
    assert_eq!(session["active_run_id"], "third");
    let tail = read(
        &server,
        &format!("/api/v1/sessions/conversation?view=turns&after={cursor}"),
    )
    .await;
    let tail = tail["turns"].as_array().unwrap();
    assert_eq!(tail.len(), 2);
    assert_eq!(tail[0]["run_id"], "second");
    assert_eq!(tail[1]["run_id"], "third");
    let retry = json!({"action": "resume", "idempotency_key": "still-exhausted"});
    post(&server, "/api/v1/runs/third/control", retry).await;
    let result = action_result(&server, "third", "still-exhausted").await;
    assert!(result["error"].is_null(), "{result}");
    assert_eq!(outcome(&server, "third").await["status"], "budget_exceeded");
    assert_eq!(requests.lock().unwrap().len(), 2);
    stop_worker(&host, stop, worker).await;
}

fn approval_document(url: &str) -> SystemDocument {
    let mut value = serde_json::to_value(document(url)).unwrap();
    value["name"] = json!("approval-continuity");
    value["required_policies"] = json!([{"id":"approval","version":"1"}]);
    value["modules"].as_array_mut().unwrap().extend([
        json!({"reference":{"id":"service","version":"1"},"factory":"resource.http","config":{"base_url":format!("{url}/"),"methods":["POST"]}}),
        json!({"reference":{"id":"effect","version":"1"},"factory":"tool.http_connected","config":{"contract":{"name":"effect"},"path":"effect","method":"POST"},"dependencies":{"connection":{"id":"service","version":"1"}}}),
        json!({"reference":{"id":"approval","version":"1"},"factory":"policy.approval","config":{}})
    ]);
    value["programs"]["chat"]["definition"]["tool_packs"] = json!([{"id":"effect","version":"1"}]);
    serde_json::from_value(value).unwrap()
}
fn approval_run(release: &str, id: &str) -> Value {
    json!({"run_id":id,"thread_id":id,"system":"approval-continuity","release":release,"program":"chat","text":id,"attachments":[]})
}
fn pending_cancel(host: &KernelHost) -> (u64, bool) {
    let db = rusqlite::Connection::open_with_flags(
        host.store().unwrap().path().unwrap(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    db.query_row(
        "SELECT sequence,acknowledged FROM agent_runtime_commands WHERE kind='cancel' AND command_id='cancel-original'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}
#[tokio::test]
async fn pending_approval_fifo_mail_and_durable_cancel_keep_original_identity_across_moves() {
    let models = Arc::new(Mutex::new(Vec::<Value>::new()));
    let model_requests = models.clone();
    let effects = Arc::new(AtomicUsize::new(0));
    let called = effects.clone();
    let service=serve(Router::new().route("/v1/chat/completions",route_post(move|Json(body):Json<Value>|{
        let requests=model_requests.clone();async move{
            let finished=body["messages"].as_array().unwrap().iter().any(|m|m["role"]=="tool");requests.lock().unwrap().push(body);
            let events=if finished{nofy_test_support::sse::chat_completion_events_exact("finished","test-model")}else{
                nofy_test_support::sse::chat_completions_reasoning_then_tool_call_events("","one-effect","effect","{}","test-model").into_iter().map(|e|axum::response::sse::Event::default().data(e.data)).collect()
            };Sse::new(futures::stream::iter(events.into_iter().map(Ok::<_,Infallible>)))
        }
    })).route("/effect",route_post(move||{let called=called.clone();async move{called.fetch_add(1,Ordering::SeqCst);Json(json!({"accepted":true}))}}))).await;
    let dir = nofy_test_support::canonical_tempdir().unwrap();
    let host = host(&dir.path().join("host"), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(host.router()).await;
    let release = import(&server, &approval_document(&service.url)).await;
    let storage = storage(&server, &dir.path().join("external")).await;
    let (stop, worker) = start(&host);
    post(&server, "/api/v1/runs", approval_run(&release, "approved")).await;
    assert_eq!(outcome(&server, "approved").await["status"], "paused");
    assert_eq!(effects.load(Ordering::SeqCst), 0);
    let approvals = read(&server, "/api/v1/runs/approved?view=recovery").await["approvals"].clone();
    assert_eq!(approvals.as_array().unwrap().len(), 1);
    let approval_id = approvals[0]["approval_id"].as_str().unwrap().to_owned();
    let record = host
        .store()
        .unwrap()
        .execution_record("approved")
        .await
        .unwrap()
        .unwrap();
    let address = nofy_agent_runtime::mailbox::InputAddress {
        root_run_id: "approved".into(),
        run_id: "approved".into(),
        thread_id: record.thread_id.clone(),
        agent: record.snapshot.name().to_owned(),
    };
    let mut input_ids = Vec::new();
    for (id, text) in [("mail-one", "first-mail"), ("mail-two", "second-mail")] {
        let accepted = post(
            &server,
            "/api/v1/runs/approved/inputs",
            json!({
                "kind": "steer",
                "text": text,
                "attachments": [],
                "thread_id": record.thread_id,
                "agent": record.snapshot.name(),
                "idempotency_key": id
            }),
        )
        .await;
        assert!(accepted["sequence"].as_u64().unwrap() > 0);
        input_ids.push(id);
    }
    relocate(&host, &server, &storage, false, "approval-forward").await;
    assert_eq!(
        read(&server, "/api/v1/runs/approved?view=recovery").await["approvals"],
        approvals
    );
    assert_eq!(effects.load(Ordering::SeqCst), 0);
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/runs/approved/control",
            ADMIN,
            json!({"action": "approve", "approval_id": "apr_0000000000000000", "allow": true})
        )
        .await
        .0,
        404
    );
    post(
        &server,
        "/api/v1/runs/approved/control",
        json!({"action": "approve", "approval_id": approval_id, "allow": true, "continue_run": false}),
    )
    .await;
    let resume = json!({"action": "resume", "idempotency_key": "resume-original"});
    post(&server, "/api/v1/runs/approved/control", resume.clone()).await;
    let receipt = action_result(&server, "approved", "resume-original").await;
    assert!(receipt["error"].is_null(), "{receipt}");
    assert_eq!(outcome(&server, "approved").await["status"], "completed");
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    let requests = models.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    let messages = requests[1]["messages"].to_string();
    assert!(messages.find("first-mail").unwrap() < messages.find("second-mail").unwrap());
    relocate(&host, &server, &storage, true, "approval-reverse").await;
    assert_eq!(
        post(&server, "/api/v1/runs/approved/control", resume).await["record"],
        receipt
    );
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    for id in input_ids {
        let status = nofy_agent_runtime::mailbox::MailboxSender::input_status(
            host.store().unwrap(),
            &address,
            id,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(serde_json::to_value(status).unwrap()["status"], "delivered");
    }
    post(&server, "/api/v1/runs", approval_run(&release, "cancelled")).await;
    assert_eq!(outcome(&server, "cancelled").await["status"], "paused");
    // Record the pending cancellation while no worker can consume it. The
    // preserve-across-transfer assertion then describes one durable state.
    stop_worker(&host, stop, worker).await;
    drop(server);
    drop(host);
    let host = crate::host(&dir.path().join("host"), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(host.router()).await;
    let cancelled = post(
        &server,
        "/api/v1/runs/cancelled/control",
        json!({"action": "cancel", "idempotency_key": "cancel-original"}),
    )
    .await;
    assert!(cancelled["cursor"].as_u64().unwrap() > 0);
    let original_cancel = pending_cancel(&host);
    assert!(!original_cancel.1);
    relocate(&host, &server, &storage, false, "cancel-forward").await;
    assert_eq!(pending_cancel(&host), original_cancel);
    post(
        &server,
        "/api/v1/runs/cancelled/control",
        json!({"action": "resume", "idempotency_key": "resume-cancelled"}),
    )
    .await;
    let (stop, worker) = start(&host);
    let cancelled = action_result(&server, "cancelled", "resume-cancelled").await;
    assert!(cancelled["error"].is_null(), "{cancelled}");
    assert_eq!(outcome(&server, "cancelled").await["status"], "cancelled");
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    stop_worker(&host, stop, worker).await;
}
