use super::*;

#[tokio::test]
async fn unknown_root_effect_and_accepted_recovery_move_without_redispatch_with_or_without_budget()
{
    for metered in [false, true] {
        let calls = Arc::new(AtomicUsize::new(0));
        let effects = calls.clone();
        let observed = calls.clone();
        let finish = CancellationToken::new();
        let pending = finish.clone();
        let service = serve(
            Router::new()
                .route(
                    "/service/effect",
                    route_post(move || {
                        let effects = effects.clone();
                        let pending = pending.clone();
                        async move {
                            effects.fetch_add(1, Ordering::SeqCst);
                            pending.cancelled().await;
                            Json(json!({"accepted":true}))
                        }
                    }),
                )
                .route(
                    "/count",
                    axum::routing::get(move || {
                        let observed = observed.clone();
                        async move { Json(observed.load(Ordering::SeqCst)) }
                    }),
                ),
        )
        .await;
        let dir = nofy_test_support::canonical_tempdir().unwrap();
        let state = dir.path().join("host");
        exited(
            "runtime_history::continuity::effects::uncertain_root_process",
            vec![
                ("NOFY_ROOT_EVIDENCE_STATE", state.to_str().unwrap().into()),
                ("NOFY_ROOT_EVIDENCE_SERVICE", service.url.clone()),
                (
                    "NOFY_ROOT_EVIDENCE_BUDGET",
                    if metered { "yes" } else { "no" }.into(),
                ),
            ],
            97,
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let host = host(&state, Arc::new(AtomicUsize::new(0))).await;
        let server = serve(host.router()).await;
        expired_leases(&host).await;
        pause_original(&host, "root-evidence").await;
        let scope = scoped(&host, "root-evidence", "root").await;
        assert_eq!(scope.is_some(), metered);
        let before = budget(&host, &scope).await;
        let pending =
            read(&server, "/api/v1/runs/root?view=recovery").await["reconciliation"]["root_tool"]
                .clone();
        assert_eq!(pending["call"]["name"], "effect");
        if let Some(value) = &before {
            assert_eq!(value["used"]["tool_calls"], 0);
            assert_eq!(value["reserved"]["tool_calls"], 1);
        }
        let command = json!({
            "action": "reconcile",
            "reconcile_kind": "root_tool",
            "idempotency_key": "original-root-proof",
            "receipt": {
                "model_sequence": pending["model_sequence"],
                "call": pending["call"],
                "result": {"accepted": true},
                "is_error": false
            }
        });
        let accepted =
            post(&server, "/api/v1/runs/root/control", command.clone()).await["record"].clone();
        assert_eq!(accepted["finished"], false);
        let storage = storage(&server, &dir.path().join("external")).await;
        relocate(&host, &server, &storage, false, "root-forward").await;
        assert_eq!(budget(&host, &scope).await, before);
        assert_eq!(
            read(&server, "/api/v1/runs/root?view=recovery").await["reconciliation"]["root_tool"],
            pending
        );
        assert_eq!(
            read(&server, "/api/v1/runs/root?action_id=original-root-proof").await,
            accepted
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let (stop, worker) = start(&host);
        let receipt = action_result(&server, "root", "original-root-proof").await;
        assert!(receipt["error"].is_null(), "{receipt}");
        assert_eq!(outcome(&server, "root").await["status"], "completed");
        assert!(
            read(&server, "/api/v1/runs/root?view=recovery").await["reconciliation"]["root_tool"]
                .is_null()
        );
        if let Some(scope) = &scope {
            let after = host.store().unwrap().inspect(scope).await.unwrap().unwrap();
            assert_eq!(after.used.tool_calls, 1);
            assert_eq!(after.reserved.tool_calls, 0);
            assert_eq!(after.active_operations, 0);
        }
        relocate(&host, &server, &storage, true, "root-reverse").await;
        assert_eq!(
            post(&server, "/api/v1/runs/root/control", command).await["record"],
            receipt
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        finish.cancel();
        stop_worker(&host, stop, worker).await;
    }
}

#[tokio::test]
async fn uncertain_root_process() {
    let Ok(directory) = std::env::var("NOFY_ROOT_EVIDENCE_STATE") else {
        return;
    };
    let url = std::env::var("NOFY_ROOT_EVIDENCE_SERVICE").unwrap();
    let budget = std::env::var("NOFY_ROOT_EVIDENCE_BUDGET").unwrap() == "yes";
    let host = host(
        std::path::Path::new(&directory),
        Arc::new(AtomicUsize::new(0)),
    )
    .await;
    let r = |id: &str| json!({"id": id, "version": "1"});
    let mut document = json!({"schema_version":1,"name":"root-evidence","modules":[
        {"reference":r("service"),"factory":"resource.http","config":{"base_url":format!("{url}/service/"),"methods":["POST"]}},
        {"reference":r("effect"),"factory":"tool.http_connected","config":{"contract":{"name":"effect"},"path":"effect","method":"POST"},"dependencies":{"connection":r("service")}}
    ],"programs":{"execute":{"kind":"tool","definition":{"name":"root-effect","tool_packs":[r("effect")]},"call":{"id":"external-effect","name":"effect","arguments":{}}}}});
    if budget {
        document["required_governance"] = json!([r("quota")]);
        document["modules"].as_array_mut().unwrap().extend([
            json!({"reference":r("ledger"),"factory":"resource.budget","config":{}}),
            json!({"reference":r("quota"),"factory":"governance.budget","config":{"limits":{"max_tool_calls":1,"max_model_calls":0}},"dependencies":{"budget":r("ledger")}}),
        ]);
    }
    let registry = host
        .control()
        .prepare(serde_json::from_value(document.clone()).unwrap())
        .unwrap()
        .registry()
        .clone();
    let server = serve(host.router()).await;
    let release = publish_doc(&server, document).await["release"].clone();
    post(&server, "/api/v1/runs", json!({"run_id":"root","thread_id":"thread","system":"root-evidence","release":release,"program":"execute"})).await;
    let supervisor =
        nofy_agent_runtime::supervisor::RunSupervisor::new(host.store().unwrap().clone())
            .with_lease_ttl(Duration::from_secs(2))
            .unwrap();
    tokio::spawn(async move {
        supervisor
            .execute_submitted(&registry, "root")
            .await
            .unwrap()
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let count: usize = reqwest::Client::new()
                .get(format!("{url}/count"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if count == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    std::process::exit(97);
}

#[tokio::test]
async fn effect_exit_process() {
    let Ok(path) = std::env::var("NOFY_HOOK_RECOVERY_STATE") else {
        return;
    };
    let url = std::env::var("NOFY_HOOK_RECOVERY_SERVICE").unwrap();
    let unmetered = std::env::var("NOFY_HOOK_RECOVERY_UNMETERED").unwrap() == "yes";
    let host = host(std::path::Path::new(&path), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(host.router()).await;
    let r = |id: &str| json!({"id": id, "version": "1"});
    let mut doc = super::models::model_evidence_source(&url, false, unmetered);
    doc["modules"].as_array_mut().unwrap().extend([
        json!({"reference":r("close-tool"),"factory":"tool.http_connected","config":{"contract":{"name":"close_effect"},"path":"effect","method":"POST"},"dependencies":{"connection":r("service")}}),
        json!({"reference":r("close-handler"),"factory":"hook.executor","config":{"tool":"close_effect"},"dependencies":{"executor":r("close-tool")}}),
        json!({"reference":r("close-hook"),"factory":"hook.subscription","config":{"event":"before_stop","timeout_ms":30000},"dependencies":{"handler":r("close-handler")}}),
    ]);
    doc["programs"]["execute"]["definition"]["hooks"] = json!([r("close-hook")]);
    let registry = host
        .control()
        .prepare(serde_json::from_value(doc.clone()).unwrap())
        .unwrap()
        .registry()
        .clone();
    let release = publish_doc(&server, doc).await["release"].clone();
    post(&server, "/api/v1/runs", json!({"run_id":"root","thread_id":"thread","system":"model-evidence","release":release,"program":"execute","text":"finish","attachments":[]})).await;
    let supervisor =
        nofy_agent_runtime::supervisor::RunSupervisor::new(host.store().unwrap().clone())
            .with_lease_ttl(Duration::from_secs(2))
            .unwrap();
    tokio::spawn(async move {
        supervisor
            .execute_submitted(&registry, "root")
            .await
            .unwrap()
    });
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let count: Value = reqwest::get(format!("{url}/count"))
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if count["effects"] == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let (status, view) = request(
        &server,
        reqwest::Method::GET,
        "/api/v1/runs/root?view=recovery",
        VIEW,
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{view}");
    let hooks = &view["reconciliation"]["hooks"];
    assert_eq!(hooks["targets"].as_array().unwrap().len(), 1, "{view}");
    std::fs::write(
        std::path::Path::new(&path).join("ticket.json"),
        serde_json::to_vec(&hooks["targets"][0]["ticket"]).unwrap(),
    )
    .unwrap();
    std::process::exit(76);
}

async fn hook_service() -> (Serving, Arc<[AtomicUsize; 3]>, CancellationToken) {
    let counts = Arc::new([
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
    ]);
    let model = counts.clone();
    let effects = counts.clone();
    let work = counts.clone();
    let observed = counts.clone();
    let finish = CancellationToken::new();
    let pending = finish.clone();
    let service=serve(Router::new()
        .route("/v1/chat/completions",route_post(move||{let model=model.clone();async move{model[0].fetch_add(1,Ordering::SeqCst);Sse::new(futures::stream::iter(nofy_test_support::sse::chat_completion_events_exact("complete","test-model").into_iter().map(Ok::<_,Infallible>)))}}))
        .route("/effect",route_post(move||{let effects=effects.clone();let pending=pending.clone();async move{effects[1].fetch_add(1,Ordering::SeqCst);pending.cancelled().await;Json(json!({"decision":"continue"}))}}))
        .route("/done",route_post(move||{let work=work.clone();async move{work[2].fetch_add(1,Ordering::SeqCst);Json(json!({"work":true}))}}))
        .route("/count",axum::routing::get(move||{let observed=observed.clone();async move{Json(json!({"models":observed[0].load(Ordering::SeqCst),"effects":observed[1].load(Ordering::SeqCst),"work":observed[2].load(Ordering::SeqCst)}))}}))).await;
    (service, counts, finish)
}
fn counts(values: &[AtomicUsize; 3]) -> Vec<usize> {
    values.iter().map(|n| n.load(Ordering::SeqCst)).collect()
}
#[tokio::test]
async fn original_hook_ticket_and_pending_budget_settle_after_migration_and_reverse_without_new_effect()
 {
    for unmetered in [false, true] {
        let (service, observed, finish) = hook_service().await;
        let dir = nofy_test_support::canonical_tempdir().unwrap();
        let state = dir.path().join("host");
        exited(
            "runtime_history::continuity::effects::effect_exit_process",
            vec![
                ("NOFY_HOOK_RECOVERY_STATE", state.to_str().unwrap().into()),
                ("NOFY_HOOK_RECOVERY_SERVICE", service.url.clone()),
                (
                    "NOFY_HOOK_RECOVERY_UNMETERED",
                    if unmetered { "yes" } else { "no" }.into(),
                ),
            ],
            76,
        )
        .await;
        assert_eq!(counts(&observed), [1, 1, 0]);
        let original_ticket: Value =
            serde_json::from_slice(&std::fs::read(state.join("ticket.json")).unwrap()).unwrap();
        let host = host(&state, Arc::new(AtomicUsize::new(0))).await;
        let server = serve(host.router()).await;
        expired_leases(&host).await;
        let target =
            read(&server, "/api/v1/runs/root?view=recovery").await["reconciliation"]["hooks"]
                .clone();
        assert_eq!(target["targets"][0]["ticket"], original_ticket);
        let scope = scoped(&host, "model-evidence", "root").await;
        assert_eq!(scope.is_none(), unmetered);
        let before = budget(&host, &scope).await;
        let record = host
            .store()
            .unwrap()
            .execution_record("root")
            .await
            .unwrap()
            .unwrap();
        let command = json!({
            "action": "reconcile",
            "reconcile_kind": "hook",
            "idempotency_key": "original-hook-proof",
            "receipt": {
                "ticket": original_ticket,
                "resolution": {"kind": "decision", "decision": {"decision": "continue"}}
            }
        });
        let accepted =
            post(&server, "/api/v1/runs/root/control", command.clone()).await["record"].clone();
        assert_eq!(accepted["finished"], false);
        let storage = storage(&server, &dir.path().join("external")).await;
        relocate(&host, &server, &storage, false, "hook-forward").await;
        assert_eq!(
            read(&server, "/api/v1/runs/root?view=recovery").await["reconciliation"]["hooks"],
            target
        );
        assert_eq!(budget(&host, &scope).await, before);
        assert_eq!(
            read(&server, "/api/v1/runs/root?action_id=original-hook-proof").await,
            accepted
        );
        let (stop, worker) = start(&host);
        let receipt = action_result(&server, "root", "original-hook-proof").await;
        assert!(receipt["error"].is_null(), "{receipt}");
        assert!(receipt["outcome"]["Completed"].is_object(), "{receipt}");
        assert_eq!(counts(&observed), [1, 1, 0]);
        assert!(
            read(&server, "/api/v1/runs/root?view=recovery").await["reconciliation"]["hooks"]
                ["targets"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        let completed = host
            .store()
            .unwrap()
            .execution_record("root")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.composition, record.composition);
        assert_eq!(completed.thread_id, record.thread_id);
        if let Some(scope) = &scope {
            let ledger = host.store().unwrap().inspect(scope).await.unwrap().unwrap();
            assert_eq!(ledger.used.model_calls, 1);
            assert_eq!(ledger.used.tool_calls, 1);
            assert_eq!(ledger.reserved.tool_calls, 0);
        }
        relocate(&host, &server, &storage, true, "hook-reverse").await;
        assert_eq!(
            post(&server, "/api/v1/runs/root/control", command).await["record"],
            receipt
        );
        assert_eq!(counts(&observed), [1, 1, 0]);
        finish.cancel();
        stop_worker(&host, stop, worker).await;
    }
}
