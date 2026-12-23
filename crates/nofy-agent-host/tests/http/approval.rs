use super::*;
#[tokio::test]
async fn exact_approval_and_durable_resume_execute_one_http_effect_through_the_original_supervisor()
{
    let calls = Arc::new(AtomicUsize::new(0));
    let effects = calls.clone();
    let service = serve(Router::new().route(
        "/service/execute",
        route_post(move || {
            let effects = effects.clone();
            async move {
                effects.fetch_add(1, Ordering::SeqCst);
                Json(json!({"accepted":true}))
            }
        }),
    ))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let registry = native::registry(Arc::new(Credentials(Arc::new(AtomicUsize::new(0))))).unwrap();
    let host = KernelHost::builder(directory.path().join("state"), auth())
        .with_registry(registry)
        .build()
        .await
        .unwrap();
    let server = serve(host.router()).await;
    let document=serde_json::from_value(json!({"schema_version":1,"name":"managed-http-tool","required_policies":[{"id":"approval","version":"1"}],"modules":[
        {"reference":{"id":"service","version":"1"},"factory":"resource.http","config":{"base_url":format!("{}/service/", service.url),"methods":["POST"]}},
        {"reference":{"id":"tools","version":"1"},"factory":"tool.http_connected","dependencies":{"connection":{"id":"service","version":"1"}},"config":{"contract":{"name":"effect"},"path":"execute","method":"POST"}},
        {"reference":{"id":"approval","version":"1"},"factory":"policy.approval","config":{}}
    ],"programs":{"execute":{"kind":"tool","definition":{"name":"effect-program","tool_packs":[{"id":"tools","version":"1"}]},"call":{"id":"one-effect","name":"effect","arguments":{}}}}})).unwrap();
    let release = import(&server, &document).await;
    post(&server,"/api/v1/runs",json!({"run_id":"approval-run","thread_id":"approval-thread","system":"managed-http-tool","release":release,"program":"execute"})).await;
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let store = host.store().unwrap().clone();
    let worker = tokio::spawn(async move { host.run_worker(worker_stop, 2).await.unwrap() });
    assert_eq!(outcome(&server, "approval-run").await["status"], "paused");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let (status, rec) = request(
        &server,
        reqwest::Method::GET,
        "/api/v1/runs/approval-run?view=recovery",
        VIEW,
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{rec}");
    let approvals = rec["approvals"].as_array().unwrap();
    assert_eq!(approvals.len(), 1);
    let approval_id = approvals[0]["approval_id"].as_str().unwrap().to_owned();
    assert!(approval_id.starts_with("apr_") && approval_id.len() == 20);
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/runs/approval-run/control",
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
            "/api/v1/runs/approval-run/control",
            ADMIN,
            json!({"action":"approve","approval_id":approval_id,"allow":true,"continue_run":false})
        )
        .await
        .0,
        200
    );
    // Identical idempotent replay succeeds with 200.
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/runs/approval-run/control",
            ADMIN,
            json!({"action":"approve","approval_id":approval_id,"allow":true,"continue_run":false})
        )
        .await
        .0,
        200
    );
    // Conflicting allow decision returns 409 Conflict.
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/runs/approval-run/control",
            ADMIN,
            json!({"action":"approve","approval_id":approval_id,"allow":false,"continue_run":false})
        )
        .await
        .0,
        409
    );
    // Conflicting approval scope returns 409 Conflict.
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/runs/approval-run/control",
            ADMIN,
            json!({"action":"approve","approval_id":approval_id,"allow":true,"scope":"session","continue_run":false})
        )
        .await
        .0,
        409
    );
    let action = json!({"action":"resume","idempotency_key":"resume-approval"});
    control(&server, "approval-run", action.clone()).await;
    let receipt = action_result(&server, "approval-run", "resume-approval").await;
    assert!(receipt["error"].is_null());
    assert_eq!(
        outcome(&server, "approval-run").await["status"],
        "completed"
    );
    assert_eq!(
        control(&server, "approval-run", action).await["record"],
        receipt
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    for (id, decision) in [
        ("auto-allow", Some(true)),
        ("auto-deny", Some(false)),
        ("abort", None),
    ] {
        post(&server,"/api/v1/runs",json!({"run_id":id,"thread_id":id,"system":"managed-http-tool","release":release,"program":"execute"})).await;
        assert_eq!(outcome(&server, id).await["status"], "paused");
        // Cross-run apr_* short ID from another run must fail closed with 404.
        assert_eq!(
            request(
                &server,
                reqwest::Method::POST,
                &format!("/api/v1/runs/{id}/control"),
                ADMIN,
                json!({"action":"approve","approval_id":approval_id,"allow":true})
            )
            .await
            .0,
            404
        );
        let approval = store.pending_approvals(id).await.unwrap().pop().unwrap();
        let expected = if let Some(allow) = decision {
            for _ in 0..2 {
                store
                    .decide_scoped_and_continue(id, &approval, allow, Default::default())
                    .await
                    .unwrap();
            }
            "completed"
        } else {
            control(
                &server,
                id,
                json!({"action":"cancel","idempotency_key":"abort-approval"}),
            )
            .await;
            "cancelled"
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if outcome(&server, id).await["status"] == expected {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert!(store.pending_approvals(id).await.unwrap().is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        if decision.is_none() {
            assert!(
                store
                    .decide_scoped_and_continue(id, &approval, true, Default::default())
                    .await
                    .is_err()
            );
        }
    }
    let mut document = document;
    document.required_policies.clear();
    let release = import(&server, &document).await;
    for (id, mode, scope, expected_effects) in [
        ("mode-build-first", "build", Some("workspace"), 3),
        ("mode-build-repeat", "build", None, 4),
        ("mode-guarded-first", "guarded", None, 5),
        ("mode-guarded-repeat", "guarded", None, 6),
        ("mode-full", "yolo", None, 7),
    ] {
        let thread = mode;
        post(
            &server,
            "/api/v1/runs",
            json!({
                "run_id":id,"thread_id":thread,"system":"managed-http-tool","release":release,
                "program":"execute","approval_mode":mode
            }),
        )
        .await;
        if let Some(scope) = scope {
            assert_eq!(outcome(&server, id).await["status"], "paused");
            let rec = recovery(&server, id).await;
            let apr_id = rec["approvals"][0]["approval_id"]
                .as_str()
                .unwrap()
                .to_owned();
            assert_eq!(calls.load(Ordering::SeqCst), expected_effects - 1);
            // Default continue_run=true resumes atomically.
            let resp = control(
                &server,
                id,
                json!({"action":"approve","approval_id":apr_id,"allow":true,"scope":scope}),
            )
            .await;
            assert_eq!(resp["continue_run"], true);
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if outcome(&server, id).await["status"] == "completed" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), expected_effects);
    }
    let mut guarded_document = serde_json::to_value(&document).unwrap();
    guarded_document["programs"]["execute"]["call"]["arguments"] =
        json!({"command":"git reset --hard HEAD"});
    let release = import(&server, &serde_json::from_value(guarded_document).unwrap()).await;
    for (id, mode, expected) in [
        ("guarded-risk-one", "guarded", "paused"),
        ("guarded-risk-repeat", "guarded", "paused"),
        ("yolo-risk", "yolo", "completed"),
    ] {
        post(
            &server,
            "/api/v1/runs",
            json!({
                "run_id":id,"thread_id":id,"system":"managed-http-tool","release":release,
                "program":"execute","approval_mode":mode
            }),
        )
        .await;
        assert_eq!(outcome(&server, id).await["status"], expected);
        if expected == "paused" {
            let pending = store.pending_approvals(id).await.unwrap().pop().unwrap();
            assert!(pending.policy_id.is_none());
            assert!(
                store
                    .decide_scoped_and_continue(
                        id,
                        &pending,
                        true,
                        nofy_agent_runtime::supervisor::ApprovalScope::Thread
                    )
                    .await
                    .is_err()
            );
            store
                .decide_scoped_and_continue(id, &pending, true, Default::default())
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if outcome(&server, id).await["status"] == "completed" {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
        }
    }
    assert_eq!(calls.load(Ordering::SeqCst), 10);
    let mut read_document = serde_json::to_value(&document).unwrap();
    read_document["modules"][1]["config"]["contract"]["effect"] = json!("read_only");
    let release = import(&server, &serde_json::from_value(read_document).unwrap()).await;
    post(
        &server,
        "/api/v1/runs",
        json!({
            "run_id":"build-read","thread_id":"build-read","system":"managed-http-tool",
            "release":release,"program":"execute","approval_mode":"build"
        }),
    )
    .await;
    assert_eq!(outcome(&server, "build-read").await["status"], "completed");
    assert!(
        store
            .pending_approvals("build-read")
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 11);
    stop.cancel();
    worker.await.unwrap();
}
