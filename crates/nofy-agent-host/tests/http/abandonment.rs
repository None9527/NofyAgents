use super::*;
use nofy_agent_runtime::{
    governance::{BudgetScope, BudgetStore},
    registry::{ModuleInstance, ModuleRef},
    system::content_digest,
};

#[tokio::test]
async fn abandoning_crashed_native_model_preserves_usage_and_seals_root_and_descendants() {
    for unmetered in [false, true] {
        for child in [false, true] {
            let count = Arc::new(AtomicUsize::new(0));
            let effects = Arc::new(AtomicUsize::new(0));
            let finish = CancellationToken::new();
            let started = count.clone();
            let read = count.clone();
            let done = effects.clone();
            let pending = finish.clone();
            let service = serve(
                Router::new()
                    .route(
                        "/v1/chat/completions",
                        route_post(move || {
                            let started = started.clone();
                            let pending = pending.clone();
                            async move {
                                started.fetch_add(1, Ordering::SeqCst);
                                pending.cancelled().await;
                                Json(json!({"error":{"message":"closed"}}))
                            }
                        }),
                    )
                    .route(
                        "/count",
                        axum::routing::get(move || {
                            let read = read.clone();
                            async move { Json(read.load(Ordering::SeqCst)) }
                        }),
                    )
                    .route(
                        "/done",
                        route_post(move || {
                            let done = done.clone();
                            async move {
                                done.fetch_add(1, Ordering::SeqCst);
                                Json(json!({"done":true}))
                            }
                        }),
                    ),
            )
            .await;
            let directory = tempfile::tempdir().unwrap();
            let state = directory.path().to_owned();
            let url = service.url.clone();
            let output = tokio::task::spawn_blocking(move || {
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "model_reconciliation::uncertain_model_process",
                        "--nocapture",
                    ])
                    .env("NOFY_MODEL_EVIDENCE_STATE", state)
                    .env("NOFY_MODEL_EVIDENCE_SERVICE", url)
                    .env(
                        "NOFY_MODEL_EVIDENCE_CHILD",
                        if child { "yes" } else { "no" },
                    )
                    .env(
                        "NOFY_MODEL_EVIDENCE_UNMETERED",
                        if unmetered { "yes" } else { "no" },
                    )
                    .output()
                    .unwrap()
            })
            .await
            .unwrap();
            assert_eq!(
                output.status.code(),
                Some(97),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            tokio::time::sleep(Duration::from_millis(2100)).await;
            let host = host(directory.path(), Arc::new(AtomicUsize::new(0))).await;
            let prepared = host
                .control()
                .prepare(
                    serde_json::from_value(super::model_reconciliation::source(
                        &service.url,
                        child,
                        unmetered,
                    ))
                    .unwrap(),
                )
                .unwrap();
            let scope = if unmetered {
                None
            } else {
                let resolved = prepared
                    .registry()
                    .resolve(&[ModuleRef::new("quota", "1")])
                    .unwrap();
                let ModuleInstance::Governance(profile) =
                    &resolved.instances[&ModuleRef::new("quota", "1")]
                else {
                    panic!("quota")
                };
                Some(BudgetScope {
                    root_run_id: "root".into(),
                    identity: profile.identity().into(),
                })
            };
            let server = serve(host.router()).await;
            // Enqueue before starting the worker: administrative priority must
            // beat normal automatic recovery of the crash-persisted job.
            let command = json!({
                "action": "abandon",
                "reason": "provider outcome unknown; retain evidence",
                "acknowledge_unresolved": true,
                "idempotency_key": "abandon"
            });
            assert_eq!(
                request(
                    &server,
                    reqwest::Method::POST,
                    "/api/v1/runs/root/control",
                    VIEW,
                    command.clone()
                )
                .await
                .0,
                403
            );
            let mut invalid = command.clone();
            invalid["acknowledge_unresolved"] = json!(false);
            assert_eq!(
                request(
                    &server,
                    reqwest::Method::POST,
                    "/api/v1/runs/root/control",
                    ADMIN,
                    invalid
                )
                .await
                .0,
                422
            );
            let before = if let Some(scope) = &scope {
                Some(content_digest(&host.store().unwrap().inspect(scope).await.unwrap()).unwrap())
            } else {
                None
            };
            let original = host
                .store()
                .unwrap()
                .execution_record("root")
                .await
                .unwrap()
                .unwrap();
            control(&server, "root", command.clone()).await;
            let stop = CancellationToken::new();
            let worker_stop = stop.clone();
            let worker_host = host.clone();
            let worker =
                tokio::spawn(async move { worker_host.run_worker(worker_stop, 1).await.unwrap() });
            let settled = action_result(&server, "root", "abandon").await;
            assert!(
                settled["error"].is_null() && settled["outcome"].is_null(),
                "{settled}"
            );
            assert_eq!(settled["abandonment"]["run_id"], "root");
            assert!(settled["abandonment"]["checkpoint_revision"].is_u64());
            if child {
                assert!(settled["abandonment"]["child_count"].as_u64().unwrap() > 0);
            }
            let view = outcome(&server, "root").await;
            assert_eq!(view["job_status"], "abandoned");
            assert_eq!(view["status"], "abandoned");
            let current_record = host
                .store()
                .unwrap()
                .execution_record("root")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                serde_json::to_value(current_record.outcome).unwrap(),
                serde_json::to_value(original.outcome).unwrap()
            );
            assert_eq!(
                control(&server, "root", command.clone()).await["record"],
                settled
            );
            assert_eq!(
                request(
                    &server,
                    reqwest::Method::POST,
                    "/api/v1/runs/root/control",
                    ADMIN,
                    json!({"action":"resume","idempotency_key":"resume"})
                )
                .await
                .0,
                409
            );
            let orig_req = host
                .store()
                .unwrap()
                .managed_run("root")
                .await
                .unwrap()
                .unwrap()
                .request;
            let mut next = json!({
                "run_id": "new-same-thread",
                "thread_id": orig_req.thread_id,
                "system": orig_req.system,
                "release": orig_req.release,
                "program": orig_req.program,
            });
            if let Some(input) = orig_req.input {
                next["text"] = json!(input.text);
                next["attachments"] = json!(input.attachments);
            }
            assert_eq!(
                request(&server, reqwest::Method::POST, "/api/v1/runs", ADMIN, next)
                    .await
                    .0,
                409
            );
            assert_eq!(
                request(
                    &server,
                    reqwest::Method::POST,
                    "/api/v1/runs/root/control",
                    ADMIN,
                    json!({"action":"cancel","idempotency_key":"after-abandon"})
                )
                .await
                .0,
                409
            );
            if let Some(scope) = &scope {
                assert_eq!(
                    Some(
                        content_digest(&host.store().unwrap().inspect(scope).await.unwrap())
                            .unwrap()
                    ),
                    before
                );
            }
            assert_eq!(count.load(Ordering::SeqCst), 1);
            assert_eq!(effects.load(Ordering::SeqCst), 0);
            stop.cancel();
            worker.await.unwrap();
            drop(server);
            drop(host);
            let reopened = host_after_reopen(directory.path()).await;
            assert_eq!(
                reopened
                    .store()
                    .unwrap()
                    .abandonment("root")
                    .await
                    .unwrap()
                    .unwrap()
                    .command_id,
                "abandon"
            );
            assert_eq!(
                reopened
                    .store()
                    .unwrap()
                    .managed_action("abandon")
                    .await
                    .unwrap()
                    .unwrap()
                    .abandonment
                    .unwrap()
                    .run_id,
                "root"
            );
            finish.cancel();
        }
    }
}
async fn host_after_reopen(path: &std::path::Path) -> KernelHost {
    host(path, Arc::new(AtomicUsize::new(0))).await
}

/// Cross-platform direct native operator rail: a real approval pause has
/// not dispatched its HTTP effect. No helper, credential provider, model
/// registry or worker is needed to reopen and seal that exact root.
#[tokio::test]
async fn retained_admin_reopens_existing_runtime_and_seals_only_exact_acknowledged_job() {
    use nofy_agent_host::retained_admin::{RetainedRunBinding, RetainedRuntimeAdmin};
    use nofy_agent_runtime::runtime_contract::{JobStatus, ManagedAction, RunCommand};
    let effects = Arc::new(AtomicUsize::new(0));
    let count = effects.clone();
    let service = serve(Router::new().route(
        "/service/execute",
        route_post(move || {
            let count = count.clone();
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                Json(json!({"accepted":true}))
            }
        }),
    ))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path().join("state");
    let reads = Arc::new(AtomicUsize::new(0));
    let host = unbound_host(&state, reads.clone()).await;
    let state = host.state_dir().to_owned();
    let server = serve(host.router()).await;
    let document=serde_json::from_value(json!({"schema_version":1,"name":"retained-admin-tool","required_policies":[{"id":"approval","version":"1"}],"modules":[
        {"reference":{"id":"service","version":"1"},"factory":"resource.http","config":{"base_url":format!("{}/service/",service.url),"methods":["POST"]}},
        {"reference":{"id":"tools","version":"1"},"factory":"tool.http_connected","dependencies":{"connection":{"id":"service","version":"1"}},"config":{"contract":{"name":"effect"},"path":"execute","method":"POST"}},
        {"reference":{"id":"approval","version":"1"},"factory":"policy.approval","config":{}}
    ],"programs":{"execute":{"kind":"tool","definition":{"name":"effect-program","tool_packs":[{"id":"tools","version":"1"}]},"call":{"id":"one-effect","name":"effect","arguments":{}}}}})).unwrap();
    let release = import(&server, &document).await;
    post(&server,"/api/v1/runs",json!({"run_id":"admin-root","thread_id":"admin-thread","system":"retained-admin-tool","release":release,"program":"execute"})).await;
    let stop = CancellationToken::new();
    let child_stop = stop.clone();
    let worker_host = host.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(child_stop, 1).await.unwrap() });
    assert_eq!(outcome(&server, "admin-root").await["status"], "paused");
    stop.cancel();
    worker.await.unwrap();
    let store = host.store().unwrap();
    let native = store.execution_job("admin-root").await.unwrap().unwrap();
    let original = store.execution_record("admin-root").await.unwrap().unwrap();
    assert_eq!(native.status, JobStatus::Waiting);
    assert_eq!(effects.load(Ordering::SeqCst), 0);
    let observed = RetainedRunBinding {
        run_id: "admin-root".into(),
        thread_id: "admin-thread".into(),
        effective_release: release,
        job_sequence: native.sequence,
        submission_digest: native.digest,
        execution_record_digest: content_digest(&original).unwrap(),
        status: JobStatus::Waiting,
    };
    let action = ManagedAction {
        run_id: "admin-root".into(),
        command_id: "exact-operator-seal".into(),
        command: RunCommand::Abandon {
            reason: "synthetic paused approval, preserve evidence".into(),
            acknowledge_unresolved: true,
        },
    };
    let reads_before = reads.load(Ordering::SeqCst);
    let sentinel = state.join("loader/process-sessions/admin-sentinel.json");
    std::fs::write(&sentinel, b"never reopen a process-session manager").unwrap();
    let admin = RetainedRuntimeAdmin::open_existing(&state).await.unwrap();
    let mut wrong = observed.clone();
    wrong.submission_digest = "wrong".into();
    assert!(admin.abandon_exact(&wrong, action.clone()).await.is_err());
    wrong = observed.clone();
    wrong.execution_record_digest = "wrong".into();
    assert!(admin.abandon_exact(&wrong, action.clone()).await.is_err());
    let mut wrong_action = action.clone();
    wrong_action.command = RunCommand::Resume;
    assert!(admin.abandon_exact(&observed, wrong_action).await.is_err());
    assert!(
        admin
            .queries()
            .managed_action(&action.command_id)
            .await
            .unwrap()
            .is_none()
    );
    let receipt = admin
        .abandon_exact(&observed, action.clone())
        .await
        .unwrap();
    assert_eq!(receipt.command_id, action.command_id);
    assert_eq!(
        admin
            .queries()
            .execution_job("admin-root")
            .await
            .unwrap()
            .unwrap()
            .status,
        JobStatus::Abandoned
    );
    drop(admin);
    let admin = RetainedRuntimeAdmin::open_existing(&state).await.unwrap();
    let replay = admin
        .abandon_exact(&observed, action.clone())
        .await
        .unwrap();
    assert_eq!(
        content_digest(&receipt).unwrap(),
        content_digest(&replay).unwrap()
    );
    let mut other = action;
    other.command_id = "other-operator-seal".into();
    assert!(admin.abandon_exact(&observed, other).await.is_err());
    drop(admin);
    assert_eq!(effects.load(Ordering::SeqCst), 0);
    assert_eq!(reads.load(Ordering::SeqCst), reads_before);
    assert_eq!(
        std::fs::read(&sentinel).unwrap(),
        b"never reopen a process-session manager"
    );

    // Missing placement protection must not be re-created by retained open.
    let db = store.path().unwrap();
    let mut marker_path = db.as_os_str().to_owned();
    marker_path.push(".placement");
    let marker = std::path::PathBuf::from(marker_path);
    let saved = state.join("placement-marker-fixture");
    std::fs::rename(&marker, &saved).unwrap();
    let result = RetainedRuntimeAdmin::open_existing(&state).await;
    assert!(result.is_err());
    assert!(
        !marker.exists(),
        "admin path must not reseed placement protection"
    );
    std::fs::rename(saved, marker).unwrap();
    let missing = state.join("absent-retained-host");
    assert!(RetainedRuntimeAdmin::open_existing(&missing).await.is_err());
    assert!(!missing.exists());
}
