use super::*;
use nofy_agent_runtime::runtime_contract::RunQueries;
use nofy_agent_runtime::{
    governance::{BudgetScope, BudgetStore},
    lease::LeaseAuthority,
    registry::{ModuleInstance, ModuleRef},
};

async fn selected(path: &std::path::Path, url: Option<&str>) -> KernelHost {
    make_test_state_dir_private(path);
    let builder = KernelHost::builder(path, auth()).with_registry(
        native::registry(Arc::new(Credentials(Arc::new(AtomicUsize::new(0))))).unwrap(),
    );
    #[cfg(feature = "network-runtime-storage")]
    let builder = match url {
        Some(url) => builder.with_network_runtime(url.to_owned()),
        None => builder,
    };
    #[cfg(not(feature = "network-runtime-storage"))]
    assert!(url.is_none());
    builder.build().await.unwrap()
}
async fn worker(host: &KernelHost) -> (CancellationToken, tokio::task::JoinHandle<()>) {
    let stop = CancellationToken::new();
    let token = stop.clone();
    let host = host.clone();
    (
        stop,
        tokio::spawn(async move {
            host.run_worker(token, 2).await.unwrap();
        }),
    )
}
async fn stop_serving(mut server: Serving) {
    server.task.abort();
    let _ = (&mut server.task).await;
}
async fn contract(url: Option<&str>, wrong_url: Option<&str>) {
    let calls = Arc::new(Mutex::new(vec![]));
    let provider = serve(
        Router::new()
            .route("/v1/chat/completions", route_post(super::provider))
            .with_state(calls.clone()),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let original = selected(dir.path(), url).await;
    let authority = original.runtime().authority_identity().to_owned();
    if url.is_some() {
        assert!(original.store().is_err());
        assert!(!dir.path().join("runtime.sqlite").exists());
    }
    let server = serve(original.router()).await;
    let physical = post(
        &server,
        "/api/v1/resources/inspect",
        json!({"kind":"runtime_storage","action":"status"}),
    )
    .await;
    if url.is_some() {
        assert_eq!(physical["file_transfer_supported"], false);
    }
    let mut source = serde_json::to_value(document(&provider.url)).unwrap();
    source["programs"]["chat"]["definition"]["settings"]["model"]["max_output_tokens"] = json!(32);
    source["modules"].as_array_mut().unwrap().extend([
        json!({"reference":{"id":"ledger","version":"1"},"factory":"resource.budget","config":{}}),
        json!({"reference":{"id":"quota","version":"1"},"factory":"governance.budget","config":{"limits":{"max_model_calls":1,"max_active_children":1,"max_duration_ms":60000}},"dependencies":{"budget":{"id":"ledger","version":"1"}}}),
    ]);
    source["required_governance"] = json!([{"id":"quota","version":"1"}]);
    let document: SystemDocument = serde_json::from_value(source).unwrap();
    let prepared = original.control().prepare(document.clone()).unwrap();
    let resolved = prepared
        .registry()
        .resolve(&[ModuleRef::new("quota", "1")])
        .unwrap();
    let ModuleInstance::Governance(profile) = &resolved.instances[&ModuleRef::new("quota", "1")]
    else {
        panic!("governance profile")
    };
    let release = import(&server, &document).await;
    let prefix = format!("backend-contract-{}", uuid::Uuid::new_v4());
    let first = format!("{prefix}-first");
    let second = format!("{prefix}-second");
    let third = format!("{prefix}-third");
    let scope = BudgetScope {
        root_run_id: first.clone(),
        identity: profile.identity().into(),
    };
    let session = format!("{prefix}-session");
    let start = json!({"session_id":session,"run_id":first,"thread_id":format!("{prefix}-thread"),"system":"portable-assistant","release":release,"program":"chat","text":first,"attachments":[],"idempotency_key":format!("{prefix}-start")});
    let receipt = post(&server, "/api/v1/sessions/send", start.clone()).await;
    assert_eq!(receipt["session"]["budget_root_run_id"], first);
    let replay = post(&server, "/api/v1/sessions/send", start.clone()).await;
    assert_eq!(replay["created"], false);
    let (stop, task) = worker(&original).await;
    let done = outcome(&server, &first).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["job_status"], "closed", "{done}");
    let before = original.runtime().inspect(&scope).await.unwrap().unwrap();
    assert_eq!(before.used.model_calls, 1);
    let observed=post(&server,"/api/v1/resources/inspect",json!({"kind":"loader","action":"references","params":{"objects":[{"kind":"artifact","digest":"a".repeat(64)}]}})).await;
    assert_eq!(observed["runtime"]["opaque_compositions"], 0, "{observed}");
    assert_eq!(observed["deletion_authorized"], false);
    if url.is_some() {
        use nofy_agent_host::loader::{
            references::ObjectKey,
            unload::{UnloadCommand, UnloadRequest, UnloadState},
        };
        let bundle = nofy_agent_runtime::artifact::ArtifactBundle {
            schema_version: 1,
            files: [("fixture.txt".into(), "unused native object".into())].into(),
        };
        let info = original.loader().artifacts.put(bundle.clone()).unwrap();
        let plan = original
            .plan_unload(UnloadRequest {
                objects: vec![ObjectKey::Artifact {
                    digest: info.digest.clone(),
                }],
            })
            .await
            .unwrap();
        assert!(plan.eligible);
        let command = UnloadCommand {
            command_id: format!("{prefix}-unload"),
            expected_revision: plan.revision,
            fingerprint: plan.fingerprint,
            objects: plan.objects,
        };
        let mut stale = command.clone();
        stale.fingerprint = "0".repeat(64);
        assert!(original.unload_objects(stale).await.is_err());
        let receipt = original.unload_objects(command.clone()).await.unwrap();
        assert_eq!(receipt.state, UnloadState::Complete);
        assert!(original.loader().artifacts.get(&info.digest).is_err());
        original.loader().artifacts.put(bundle).unwrap();
        assert_eq!(
            original.unload_objects(command).await.unwrap().revision,
            receipt.revision
        );
        assert!(original.loader().artifacts.get(&info.digest).is_ok());
        let physical = post(
            &server,
            "/api/v1/resources/inspect",
            json!({"kind":"runtime_storage","action":"status"}),
        )
        .await;
        assert_eq!(physical["retirement_pending"], false);
    }
    stop.cancel();
    task.await.unwrap();
    stop_serving(server).await;
    drop(original);
    #[cfg(feature = "network-runtime-storage")]
    if url.is_some() {
        assert!(
            KernelHost::builder(dir.path(), auth())
                .build()
                .await
                .is_err()
        );
        assert!(!dir.path().join("runtime.sqlite").exists());
        if let Some(wrong) = wrong_url {
            assert!(
                KernelHost::builder(dir.path(), auth())
                    .with_network_runtime(wrong.to_owned())
                    .build()
                    .await
                    .is_err()
            );
        }
    }
    #[cfg(not(feature = "network-runtime-storage"))]
    let _ = wrong_url;
    let reopened = selected(dir.path(), url).await;
    assert_eq!(reopened.runtime().authority_identity(), authority);
    let server = serve(reopened.router()).await;
    let replay = post(&server, "/api/v1/sessions/send", start).await;
    assert_eq!(replay["created"], false);
    // A continuation cannot gain a new ledger by changing a governance
    // declaration under the same reference in a different release. Exercise
    // the actual native admission transaction on each installed backend.
    {
        use nofy_agent_runtime::interjection::PendingInterjection;
        use nofy_agent_runtime::runtime_contract::{SessionTurnInput, SessionTurnRequest};
        let mut changed = document.clone();
        let quota = changed
            .modules
            .iter_mut()
            .find(|m| m.reference.id == "quota")
            .unwrap();
        quota.config["limits"]["max_model_calls"] = json!(10);
        let changed = reopened.control().prepare(changed).unwrap();
        let refused_run = format!("{prefix}-changed-continued");
        let err = reopened
            .supervisor()
            .submit_session_turn(
                &session,
                SessionTurnRequest {
                    command_id: format!("{prefix}-changed-continuation"),
                    source_run_id: Some(first.clone()),
                    expected_source_revision: 0,
                    turn: SessionTurnInput::New {
                        run_id: refused_run.clone(),
                        input: PendingInterjection {
                            text: "continue".into(),
                            attachments: vec![],
                        },
                    },
                },
                None,
                Some(&changed),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("task_governance_changed"), "{err}");
        assert!(
            reopened
                .runtime()
                .execution_job(&refused_run)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(calls.lock().unwrap().len(), 1);
    }
    // A new turn takes the existing thread admission lease; enqueue the
    // planned FIFO batch before dispatch (live interjections use the mailbox).
    for (id, key) in [(&second, "turn-2"), (&third, "turn-3")] {
        post(&server,"/api/v1/sessions/send",json!({"session_id":session,"run_id":id,"text":id,"attachments":[],"idempotency_key":format!("{prefix}-{key}")})).await;
    }
    let background_command = json!({"scope":"background","session_id":session,
        "system":"portable-assistant","release":release,"program":"chat",
        "text":"late task child","idempotency_key":format!("{prefix}-late-background")});
    let admitted_background = post(&server, "/api/v1/runs", background_command.clone()).await;
    let background_run = admitted_background["run_id"].as_str().unwrap().to_owned();
    let bg_job = reopened
        .runtime()
        .execution_job(&background_run)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        bg_job.submission.resource_root_run_id(),
        Some(first.as_str())
    );
    let (stop, task) = worker(&reopened).await;
    let result = outcome(&server, &second).await;
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(result["job_status"], "closed", "{result}");
    let result = outcome(&server, &third).await;
    assert_eq!(result["status"], "budget_exceeded", "{result}");
    assert_eq!(result["job_status"], "waiting", "{result}");
    assert_eq!(
        outcome(&server, &background_run).await["status"],
        "budget_exceeded"
    );
    let replay_background = post(&server, "/api/v1/runs", background_command).await;
    assert_eq!(replay_background["run_id"], background_run);
    assert_eq!(replay_background["created"], false);
    assert_eq!(calls.lock().unwrap().len(), 2);
    let transcript = calls.lock().unwrap()[1]["messages"].to_string();
    assert!(transcript.contains(&first) && transcript.contains(&second));
    let after = reopened.runtime().inspect(&scope).await.unwrap().unwrap();
    assert_eq!(after.used.model_calls, 1);
    assert_eq!(before.deadline_ms, after.deadline_ms);
    assert_eq!(
        (
            after.active_children,
            after.reserved.child_calls,
            after.used.child_calls
        ),
        (1, 1, 0)
    );
    // An explicit max-active-child floor is shared even across separately
    // supervised background roots. The original is waiting on its exhausted
    // model budget, so a second sibling cannot claim a logical child slot.
    let compiled = reopened.control().prepare(document.clone()).unwrap();
    let sibling_request = |key: &str| nofy_agent_runtime::runtime_contract::ManagedRunRequest {
        run_id: String::new(),
        thread_id: String::new(),
        system: "portable-assistant".into(),
        release: release.clone(),
        program: "chat".into(),
        input: Some(nofy_agent_runtime::interjection::PendingInterjection {
            text: key.into(),
            attachments: vec![],
        }),
        parameters: None,
        approval_mode: None,
    };
    let sibling = reopened
        .supervisor()
        .start_work(
            &session,
            &first,
            &format!("{prefix}-sibling"),
            sibling_request("sibling"),
            &compiled,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        outcome(&server, &sibling.run_id).await["status"],
        "budget_exceeded"
    );
    let held = reopened.runtime().inspect(&scope).await.unwrap().unwrap();
    assert_eq!(
        (
            held.active_children,
            held.reserved.child_calls,
            held.used.child_calls
        ),
        (1, 1, 0)
    );
    // This explicit synthetic administrative terminal evidence releases only
    // the original logical child, not any unresolved provider effect.
    let close_id = format!("{prefix}-close-first-bg");
    post(&server,&format!("/api/v1/runs/{background_run}/control"),json!({"action":"abandon","reason":"synthetic fixture terminal","acknowledge_unresolved":true,"idempotency_key":close_id})).await;
    let closed = action_result(&server, &background_run, &close_id).await;
    assert_eq!(closed["abandonment"]["run_id"], background_run);
    let released = reopened.runtime().inspect(&scope).await.unwrap().unwrap();
    assert_eq!(
        (
            released.active_children,
            released.reserved.child_calls,
            released.used.child_calls
        ),
        (0, 0, 1)
    );
    let later = reopened
        .supervisor()
        .start_work(
            &session,
            &first,
            &format!("{prefix}-later-sibling"),
            sibling_request("later"),
            &compiled,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        outcome(&server, &later.run_id).await["status"],
        "budget_exceeded"
    );
    let now = reopened.runtime().inspect(&scope).await.unwrap().unwrap();
    assert_eq!(
        (
            now.active_children,
            now.reserved.child_calls,
            now.used.child_calls
        ),
        (1, 1, 1)
    );
    assert_eq!(calls.lock().unwrap().len(), 2);
    let next_scope = BudgetScope {
        root_run_id: second.clone(),
        ..scope.clone()
    };
    assert_eq!(
        reopened
            .runtime()
            .inspect(&next_scope)
            .await
            .unwrap()
            .unwrap()
            .used
            .model_calls,
        1
    );
    assert!(
        reopened
            .runtime()
            .inspect(&BudgetScope {
                root_run_id: third.clone(),
                ..scope
            })
            .await
            .unwrap()
            .is_none()
    );
    let (status, turns) = request(
        &server,
        reqwest::Method::GET,
        &format!("/api/v1/sessions/{session}?view=turns&limit=8"),
        VIEW,
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{turns}");
    assert_eq!(turns["turns"].as_array().unwrap().len(), 3);
    let (status, events) = request(
        &server,
        reqwest::Method::GET,
        &format!("/api/v1/runs/{first}/wait?mode=events&timeout_ms=50"),
        ADMIN,
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{events}");
    // The same assembled Host also executes an attached workflow and its
    // human gate, preserving the already completed external effect on resume.
    let effects = Arc::new(AtomicUsize::new(0));
    let service = super::human::effect_service(effects.clone()).await;
    let flow_release = import_value(&server, super::human::source(&service.url)).await;
    let direct = format!("{prefix}-workflow");
    let nested = format!("{prefix}-attached-workflow");
    for (id, program) in [(&direct, "direct"), (&nested, "module")] {
        post(
            &server,
            "/api/v1/runs",
            super::human::run(&flow_release, id, program),
        )
        .await;
        let gate = super::human::gate_id(&server, id).await;
        let count = effects.load(Ordering::SeqCst);
        let key = format!("{id}-human");
        let response = super::human::human_control(&key, &gate, json!(true));
        control(&server, id, response.clone()).await;
        let receipt = action_result(&server, id, &key).await;
        assert!(receipt["error"].is_null(), "{receipt}");
        assert_eq!(outcome(&server, id).await["status"], "completed");
        assert_eq!(effects.load(Ordering::SeqCst), count + 1);
        assert_eq!(control(&server, id, response).await["record"], receipt);
        assert_eq!(effects.load(Ordering::SeqCst), count + 1);
    }
    assert_eq!(effects.load(Ordering::SeqCst), 4);
    // A separately governed HTTP effect requires the original approval,
    // then executes exactly once after explicit continuation.
    let approval_run = format!("{prefix}-approval");
    let approval_source = json!({"schema_version":1,"name":"managed-http-tool","required_policies":[{"id":"approval","version":"1"}],"modules":[
        {"reference":{"id":"service","version":"1"},"factory":"resource.http","config":{"base_url":format!("{}/service/",service.url),"methods":["POST"]}},
        {"reference":{"id":"tools","version":"1"},"factory":"tool.http_connected","dependencies":{"connection":{"id":"service","version":"1"}},"config":{"contract":{"name":"effect"},"path":"effect","method":"POST"}},
        {"reference":{"id":"approval","version":"1"},"factory":"policy.approval","config":{}}
    ],"programs":{"execute":{"kind":"tool","definition":{"name":"effect-program","tool_packs":[{"id":"tools","version":"1"}]},"call":{"id":"one-effect","name":"effect","arguments":{}}}}});
    let release = import_value(&server, approval_source).await;
    post(&server,"/api/v1/runs",json!({"run_id":approval_run,"thread_id":approval_run,"system":"managed-http-tool","release":release,"program":"execute"})).await;
    assert_eq!(outcome(&server, &approval_run).await["status"], "paused");
    assert_eq!(effects.load(Ordering::SeqCst), 4);
    let rec = recovery(&server, &approval_run).await;
    let approval = rec["approvals"][0]["approval_id"].as_str().unwrap();
    let vote = json!({"action":"approve","approval_id":approval,"allow":true,"continue_run":false});
    control(&server, &approval_run, vote.clone()).await;
    control(&server, &approval_run, vote).await;
    let key = format!("{prefix}-resume-approval");
    let resume = json!({"action":"resume","idempotency_key":key});
    control(&server, &approval_run, resume.clone()).await;
    let receipt = action_result(&server, &approval_run, &key).await;
    assert!(receipt["error"].is_null(), "{receipt}");
    assert_eq!(outcome(&server, &approval_run).await["status"], "completed");
    assert_eq!(
        control(&server, &approval_run, resume).await["record"],
        receipt
    );
    assert_eq!(effects.load(Ordering::SeqCst), 5);
    // A live streaming model may be observed, interjected and cancelled while
    // the local declaration fence is held. Neither a disconnected client nor
    // an inherited checkpoint may depend on renewed resource admission.
    let live_calls = Arc::new(AtomicUsize::new(0));
    let signal = Arc::new(tokio::sync::Notify::new());
    let count = live_calls.clone();
    let started = signal.clone();
    let slow = serve(Router::new().route(
        "/v1/chat/completions",
        route_post(move || {
            let count = count.clone();
            let started = started.clone();
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                started.notify_one();
                let frames = nofy_test_support::sse::chat_completion_events_exact(
                    "partial output",
                    "test-model",
                );
                Sse::new(async_stream::stream! {
                    for frame in frames.into_iter().take(2){yield Ok::<_,Infallible>(frame);}
                    std::future::pending::<()>().await;
                })
            }
        }),
    ))
    .await;
    let release = import(&server, &super::document(&slow.url)).await;
    let live = format!("{prefix}-live-cancel");
    post(&server, "/api/v1/runs", run(&release, &live)).await;
    tokio::time::timeout(Duration::from_secs(10), signal.notified())
        .await
        .unwrap();
    let response = reqwest::Client::new()
        .get(format!("{}/api/v1/runs/{live}/stream", server.url))
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let mut frames = response.bytes_stream();
    use futures::StreamExt;
    let frame = tokio::time::timeout(Duration::from_secs(3), frames.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(&frame).contains("event: runtime"));
    drop(frames);
    let maintenance = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match reopened.loader().commits.exclusive() {
                Ok(guard) => break guard,
                Err(nofy_agent_host::HostError::Unavailable(_)) => {
                    tokio::time::sleep(Duration::from_millis(2)).await
                }
                Err(error) => panic!("unexpected maintenance error: {error}"),
            }
        }
    })
    .await
    .unwrap();
    let record = nofy_agent_runtime::history::ExecutionHistoryReader::execution_record(
        reopened.runtime(),
        &live,
    )
    .await
    .unwrap()
    .unwrap();
    let input=post(&server,&format!("/api/v1/runs/{live}/inputs"),json!({"kind":"host_tool","tool":"maintenance-input","arguments":{},"thread_id":record.thread_id,"agent":record.snapshot.name(),"idempotency_key":format!("{prefix}-interjection")})).await;
    assert!(input["sequence"].as_u64().unwrap() > 0);
    let cancelled = control(
        &server,
        &live,
        json!({"action":"cancel","idempotency_key":format!("{prefix}-cancel")}),
    )
    .await;
    assert!(cancelled["cursor"].as_u64().unwrap() > 0);
    assert_eq!(outcome(&server, &live).await["status"], "cancelled");
    drop(maintenance);
    assert_eq!(live_calls.load(Ordering::SeqCst), 1);
    let observed=post(&server,"/api/v1/resources/inspect",json!({"kind":"loader","action":"references","params":{"objects":[{"kind":"artifact","digest":"b".repeat(64)}]}})).await;
    assert_eq!(observed["runtime"]["opaque_compositions"], 0, "{observed}");
    stop.cancel();
    task.await.unwrap();
    stop_serving(server).await;
    drop(reopened);
}
#[tokio::test]
async fn sqlite_backend_contract() {
    contract(None, None).await;
}
#[cfg(feature = "network-runtime-storage")]
#[tokio::test]
#[ignore = "requires a dedicated fresh native Host PostgreSQL database"]
async fn postgres_backend_contract() {
    contract(
        Some(&std::env::var("NOFY_TEST_RUNTIME_HOST_POSTGRES_URL").unwrap()),
        Some(&std::env::var("NOFY_TEST_RUNTIME_POSTGRES_URL").unwrap()),
    )
    .await;
}
#[cfg(feature = "network-runtime-storage")]
#[tokio::test]
#[ignore = "requires a dedicated fresh native Host MySQL database"]
async fn mysql_backend_contract() {
    contract(
        Some(&std::env::var("NOFY_TEST_RUNTIME_HOST_MYSQL_URL").unwrap()),
        Some(&std::env::var("NOFY_TEST_RUNTIME_MYSQL_URL").unwrap()),
    )
    .await;
}
