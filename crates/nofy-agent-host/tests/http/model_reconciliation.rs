use super::*;
use nofy_agent_runtime::{
    governance::{BudgetScope, BudgetStore},
    registry::{ModuleInstance, ModuleRef},
};
fn r(id: &str) -> Value {
    json!({"id":id,"version":"1"})
}
pub(super) fn source(url: &str, child: bool, unmetered: bool) -> Value {
    let mut source = example_system(include_str!("../../examples/system.json"));
    source["name"] = json!("model-evidence");
    source["modules"][0]["config"]["base_url"] = json!(format!("{url}/v1/"));
    source["modules"][0]["config"]["models"] = json!(["test-model"]);
    source["modules"][0]["config"]["endpoint_limits"] =
        json!({"test-model":{"max_input_tokens":64,"max_output_tokens":32}});
    source["modules"][1]["config"]["model"] = json!("test-model");
    source["required_governance"] = json!([r("quota")]);
    source["modules"].as_array_mut().unwrap().extend([
        json!({"reference":r("ledger"),"factory":"resource.budget","config":{}}),
        json!({"reference":r("quota"),"factory":"governance.budget","config":{"limits":{"max_model_calls":2,"max_tool_calls":3}},"dependencies":{"budget":r("ledger")}}),
        json!({"reference":r("service"),"factory":"resource.http","config":{"base_url":format!("{url}/"),"methods":["POST"]}}),
        json!({"reference":r("effect"),"factory":"tool.http_connected","config":{"contract":{"name":"effect"},"path":"done","method":"POST"},"dependencies":{"connection":r("service")}})
    ]);
    let definition = json!({"name":"evidence-agent","model":r("model"),"prompt":r("prompt"),"tool_packs":[r("effect")],"settings":{"model":{"max_output_tokens":16}}});
    source["programs"] = if child {
        json!({"execute":{"kind":"workflow","input":{},"document":{"host":{"name":"workflow-root"},"entry":r("main"),"agents":[{"reference":r("worker"),"definition":definition}],"tool_runtimes":[{"reference":r("tools"),"definition":{"name":"effects","tool_packs":[r("effect")]}}],"workflows":[{"reference":r("main"),"input_schema":true,"output_schema":true,"nodes":[
            {"id":"agent","input":{"from":"literal","value":"continue"},"action":{"kind":"agent","agent":r("worker")}},
            {"id":"effect","needs":["agent"],"input":{"from":"literal","value":{}},"action":{"kind":"tool","runtime":r("tools"),"tool":"effect"}}
        ],"output":{"from":"node","node":"effect"}}]}}})
    } else {
        json!({"execute":{"kind":"agent","definition":definition}})
    };
    if unmetered {
        source
            .as_object_mut()
            .unwrap()
            .remove("required_governance");
        source["modules"]
            .as_array_mut()
            .unwrap()
            .retain(|m| m["factory"] != "resource.budget" && m["factory"] != "governance.budget");
        source["modules"]
            .as_array_mut()
            .unwrap()
            .push(json!({"reference":r("journal"),"factory":"binding.model_journal","config":{}}));
        if child {
            source["programs"]["execute"]["document"]["host"]["bindings"] = json!([r("journal")]);
        } else {
            source["programs"]["execute"]["definition"]["bindings"] = json!([r("journal")]);
        }
    }
    source
}
#[tokio::test]
async fn uncertain_model_process() {
    let Ok(directory) = std::env::var("NOFY_MODEL_EVIDENCE_STATE") else {
        return;
    };
    let url = std::env::var("NOFY_MODEL_EVIDENCE_SERVICE").unwrap();
    let child = std::env::var("NOFY_MODEL_EVIDENCE_CHILD").unwrap() == "yes";
    let unmetered = std::env::var("NOFY_MODEL_EVIDENCE_UNMETERED").unwrap_or_default() == "yes";
    let host = host(
        std::path::Path::new(&directory),
        Arc::new(AtomicUsize::new(0)),
    )
    .await;
    let document = source(&url, child, unmetered);
    let registry = host
        .control()
        .prepare(serde_json::from_value(document.clone()).unwrap())
        .unwrap()
        .registry()
        .clone();
    let server = serve(host.router()).await;
    let release = import_value(&server, document).await;
    let mut run = json!({"run_id":"root","thread_id":"thread","system":"model-evidence","release":release,"program":"execute"});
    if !child {
        run["text"] = json!("continue");
        run["attachments"] = json!([]);
    }
    post(&server, "/api/v1/runs", run).await;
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
async fn targets(server: &Serving) -> Value {
    let (status, rec) = request(
        server,
        reqwest::Method::GET,
        "/api/v1/runs/root?view=recovery",
        VIEW,
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{rec}");
    rec["reconciliation"]["models"].clone()
}
#[tokio::test]
async fn real_model_intent_reconciles_root_or_workflow_child_without_repeating_the_original_request()
 {
    for unmetered in [false, true] {
        for child in [false, true] {
            let initial = Arc::new(AtomicUsize::new(0));
            let followups = Arc::new(AtomicUsize::new(0));
            let effects = Arc::new(AtomicUsize::new(0));
            let count = initial.clone();
            let started = initial.clone();
            let next = followups.clone();
            let done = effects.clone();
            let finish = CancellationToken::new();
            let pending = finish.clone();
            let service = serve(
                Router::new()
                    .route(
                        "/v1/chat/completions",
                        route_post(move |Json(body): Json<Value>| {
                            let started = started.clone();
                            let next = next.clone();
                            let pending = pending.clone();
                            async move {
                                if body["messages"]
                                    .as_array()
                                    .unwrap()
                                    .iter()
                                    .any(|m| m["role"] == "tool")
                                {
                                    next.fetch_add(1, Ordering::SeqCst);
                                } else {
                                    started.fetch_add(1, Ordering::SeqCst);
                                    pending.cancelled().await;
                                }
                                Sse::new(futures::stream::iter(
                                    nofy_test_support::sse::chat_completion_events_exact(
                                        "finished",
                                        "test-model",
                                    )
                                    .into_iter()
                                    .map(Ok::<_, Infallible>),
                                ))
                            }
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
                    )
                    .route(
                        "/count",
                        axum::routing::get(move || {
                            let count = count.clone();
                            async move { Json(count.load(Ordering::SeqCst)) }
                        }),
                    ),
            )
            .await;
            let dir = tempfile::tempdir().unwrap();
            let directory = dir.path().to_owned();
            let url = service.url.clone();
            let output = tokio::task::spawn_blocking(move || {
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "model_reconciliation::uncertain_model_process",
                        "--nocapture",
                    ])
                    .env("NOFY_MODEL_EVIDENCE_STATE", directory)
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
            let host = host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
            let prepared = host
                .control()
                .prepare(serde_json::from_value(source(&service.url, child, unmetered)).unwrap())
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
            let stop = CancellationToken::new();
            let worker_stop = stop.clone();
            let worker_host = host.clone();
            let worker =
                tokio::spawn(async move { worker_host.run_worker(worker_stop, 1).await.unwrap() });
            let paused = outcome(&server, "root").await;
            assert_eq!(paused["status"], "paused", "{paused}");
            let page = targets(&server).await;
            assert_eq!(page.as_array().unwrap().len(), 1, "{page}");
            assert_eq!(
                page[0]
                    .get("unmetered")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                unmetered
            );
            let response = nofy_agent_runtime::ModelResponse {
                output: "evidence-result".into(),
                input_tokens: 3,
                output_tokens: 2,
                tool_calls: if child {
                    vec![]
                } else {
                    vec![nofy_agent_runtime::ToolCall {
                        id: "finish".into(),
                        name: "effect".into(),
                        arguments: json!({}),
                    }]
                },
                ..Default::default()
            };
            let command = json!({"action":"reconcile","reconcile_kind":"model","idempotency_key":"model-proof","receipt":{"ticket":page[0]["ticket"],"result":{"kind":"completed","response":response}}});
            for (id, field, value) in [
                ("wrong-generation", "generation", json!(1)),
                (
                    "wrong-fingerprint",
                    "request_fingerprint",
                    json!("0".repeat(64)),
                ),
                ("foreign-run", "run_id", json!("foreign")),
                ("wrong-scope", "operation_scope", json!("other")),
            ] {
                let mut bad = command.clone();
                bad["idempotency_key"] = json!(id);
                bad["receipt"]["ticket"]["request"][field] = value;
                control(&server, "root", bad).await;
                assert!(action_result(&server, "root", id).await["error"].is_string());
                assert_eq!(initial.load(Ordering::SeqCst), 1);
                assert_eq!(effects.load(Ordering::SeqCst), 0);
            }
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
            control(&server, "root", command.clone()).await;
            let settled = action_result(&server, "root", "model-proof").await;
            assert!(settled["error"].is_null(), "{settled}");
            assert_eq!(outcome(&server, "root").await["status"], "completed");
            assert!(targets(&server).await.as_array().unwrap().is_empty());
            assert_eq!(
                control(&server, "root", command.clone()).await["record"],
                settled
            );
            let mut bad = command.clone();
            bad["idempotency_key"] = json!("changed-response");
            bad["receipt"]["result"]["response"]["output"] = json!("replacement");
            control(&server, "root", bad).await;
            assert!(action_result(&server, "root", "changed-response").await["error"].is_string());
            let mut same = command;
            same["idempotency_key"] = json!("same-response");
            control(&server, "root", same).await;
            assert!(action_result(&server, "root", "same-response").await["error"].is_null());
            if let Some(scope) = &scope {
                let summary = host.store().unwrap().inspect(scope).await.unwrap().unwrap();
                assert_eq!(summary.used.model_calls, if child { 1 } else { 2 });
                // The root flow also receives the one-word SSE follow-up (10 in, 1 out).
                assert_eq!(
                    (summary.used.input_tokens, summary.used.output_tokens),
                    if child { (3, 2) } else { (13, 3) }
                );
                assert_eq!(
                    summary.reserved,
                    nofy_agent_runtime::governance::BudgetCost::default()
                );
            } else {
                assert_eq!(
                    page[0]["reserved"],
                    serde_json::to_value(nofy_agent_runtime::governance::BudgetCost::default())
                        .unwrap()
                );
            }
            assert_eq!(initial.load(Ordering::SeqCst), 1);
            assert_eq!(followups.load(Ordering::SeqCst), usize::from(!child));
            assert_eq!(effects.load(Ordering::SeqCst), 1);
            finish.cancel();
            stop.cancel();
            worker.await.unwrap();
        }
    }
}

#[tokio::test]
async fn retry_model_control_validates_short_ticket_id_and_completes_failed_root() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = attempts.clone();
    let provider = serve(Router::new().route(
        "/v1/chat/completions",
        route_post(move || {
            let counter = counter.clone();
            async move {
                let n = counter.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    (
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error":{"message":"transient overload"}})),
                    )
                        .into_response()
                } else {
                    Sse::new(futures::stream::iter(
                        nofy_test_support::sse::chat_completion_events_exact(
                            "recovered after retry",
                            "test-model",
                        )
                        .into_iter()
                        .map(Ok::<_, Infallible>),
                    ))
                    .into_response()
                }
            }
        }),
    ))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let kernel = host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(kernel.router()).await;
    let doc = source(&provider.url, false, true);
    let release = import_value(&server, doc).await;
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let worker_host = kernel.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(worker_stop, 2).await.unwrap() });
    post(
        &server,
        "/api/v1/runs",
        json!({
            "run_id": "retry-root",
            "thread_id": "retry-thread",
            "system": "model-evidence",
            "release": release,
            "program": "execute",
            "text": "hello",
            "attachments": []
        }),
    )
    .await;
    let failed = outcome(&server, "retry-root").await;
    assert_eq!(failed["status"], "failed", "{failed}");
    let rec = recovery(&server, "retry-root").await;
    let ticket_id = rec["model_retry"]["ticket_id"]
        .as_str()
        .expect("model_retry ticket_id")
        .to_owned();
    assert!(
        ticket_id.starts_with("rtk_") && ticket_id.len() == 20,
        "{rec}"
    );
    // Forged and wrong-prefix short IDs return 404.
    for bad in [
        "rtk_0000000000000000",
        "apr_0000000000000000",
        "not-a-ticket",
    ] {
        assert_eq!(
            request(
                &server,
                reqwest::Method::POST,
                "/api/v1/runs/retry-root/control",
                ADMIN,
                json!({"action": "retry_model", "ticket_id": bad, "idempotency_key": "bad-retry"})
            )
            .await
            .0,
            404
        );
    }
    let retry_cmd = json!({
        "action": "retry_model",
        "ticket_id": ticket_id,
        "idempotency_key": "retry-1"
    });
    control(&server, "retry-root", retry_cmd.clone()).await;
    let settled = action_result(&server, "retry-root", "retry-1").await;
    assert!(settled["error"].is_null(), "{settled}");
    let done = outcome(&server, "retry-root").await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["outcome"]["output"], "recovered after retry");
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    // Idempotent replay returns the original action record.
    assert_eq!(
        control(&server, "retry-root", retry_cmd).await["record"],
        settled
    );
    // Stale ticket_id with a fresh idempotency_key returns 404.
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/runs/retry-root/control",
            ADMIN,
            json!({"action": "retry_model", "ticket_id": ticket_id, "idempotency_key": "retry-stale"})
        )
        .await
        .0,
        404
    );
    stop.cancel();
    worker.await.unwrap();
}

#[tokio::test]
async fn settled_failed_sample_steer_precedes_stale_effect() {
    steer_failure_case(false).await;
}

#[tokio::test]
async fn steer_after_settled_failure_precedes_explicit_retry() {
    steer_failure_case(true).await;
}

async fn steer_failure_case(late: bool) {
    use axum::response::sse::Event;
    let entered = Arc::new(tokio::sync::Notify::new());
    let release_failure = Arc::new(tokio::sync::Notify::new());
    let effects = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = requests.clone();
    let provider_entered = entered.clone();
    let provider_release = release_failure.clone();
    let done = effects.clone();
    let provider = serve(Router::new()
        .route("/v1/chat/completions", route_post(move |Json(body): Json<Value>| {
            let capture = capture.clone();
            let entered = provider_entered.clone();
            let release_failure = provider_release.clone();
            async move {
                let index = {
                    let mut requests = capture.lock().unwrap();
                    requests.push(body.clone());
                    requests.len() - 1
                };
                if index == 1 {
                    assert!(body["messages"].to_string().contains("verified_value"));
                    entered.notify_one();
                    release_failure.notified().await;
                    return (axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error":{"message":"settled transient overload"}}))).into_response();
                }
                let revised = body["messages"].to_string().contains("REVISED_GOAL");
                let events = if index == 0 || index == 2 && !revised {
                    nofy_test_support::sse::chat_completions_reasoning_then_tool_call_events(
                        "", if index == 0 {"observe"} else {"obsolete-write"}, "effect", "{}", "test-model"
                    ).into_iter().map(|e| Event::default().data(e.data)).collect::<Vec<_>>()
                } else {
                    nofy_test_support::sse::chat_completion_events_exact(
                        if revised {"revised:73"} else {"stale goal returned"}, "test-model")
                };
                Sse::new(futures::stream::iter(events.into_iter().map(Ok::<_,Infallible>))).into_response()
            }
        }))
        .route("/done", route_post(move || {
            let done = done.clone();
            async move {
                done.fetch_add(1, Ordering::SeqCst);
                Json(json!({"verified_value":73}))
            }
        }))
    ).await;
    let dir = tempfile::tempdir().unwrap();
    let kernel = host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(kernel.router()).await;
    let mut doc = source(&provider.url, false, true);
    doc["programs"]["execute"]["definition"]["settings"]["model"]["max_output_tokens"] = json!(32);
    let release = import_value(&server, doc).await;
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let worker = tokio::spawn(async move { kernel.run_worker(worker_stop, 1).await.unwrap() });
    post(&server, "/api/v1/runs", json!({"run_id":"steer-retry","thread_id":"steer-thread",
        "system":"model-evidence","release":release,"program":"execute","text":"Observe evidence, then perform original task","attachments":[]})).await;
    tokio::time::timeout(Duration::from_secs(10), entered.notified())
        .await
        .expect("after verified observation");
    if late {
        release_failure.notify_one();
        let failed = outcome(&server, "steer-retry").await;
        assert_eq!(failed["status"], "failed", "{failed}");
    }
    let steer = post(&server, "/api/v1/runs/steer-retry/inputs",
        json!({"kind":"steer","text":"REVISED_GOAL: do not execute any more effect; report verified observation only","idempotency_key":"revised"})).await;
    assert_eq!(steer["status"], "pending");
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    if late {
        let rec = recovery(&server, "steer-retry").await;
        let ticket = rec["model_retry"]["ticket_id"]
            .as_str()
            .expect("settled failure ticket");
        let retry = json!({"action":"retry_model","ticket_id":ticket,"idempotency_key":"retry-after-steer"});
        control(&server, "steer-retry", retry.clone()).await;
        let settled = action_result(&server, "steer-retry", "retry-after-steer").await;
        assert!(settled["error"].is_null(), "{settled}");
        assert_eq!(
            control(&server, "steer-retry", retry).await["record"],
            settled
        );
    } else {
        release_failure.notify_one();
    }
    let result = outcome(&server, "steer-retry").await;
    stop.cancel();
    worker.await.unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(
        requests.len(),
        3,
        "one model call per observation, failure and revised goal"
    );
    assert_eq!(result["outcome"]["output"], "revised:73", "{result}");
    assert_eq!(
        effects.load(Ordering::SeqCst),
        1,
        "a settled failure must not reissue an old-goal action after the correction; model calls={}",
        requests.len()
    );
    assert!(
        requests[2]["messages"].to_string().contains("REVISED_GOAL"),
        "retry received stale goal"
    );
    assert!(
        requests[2]["messages"]
            .to_string()
            .contains("verified_value"),
        "lost committed observation"
    );
}
