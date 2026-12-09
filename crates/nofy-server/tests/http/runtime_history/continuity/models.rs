use super::*;

async fn targets(server: &Serving, target: &str) -> Value {
    let (status, value) = request(
        server,
        reqwest::Method::GET,
        "/api/v1/runs/root?view=recovery",
        VIEW,
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{value}");
    let items: Vec<Value> = value["reconciliation"]["models"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| {
            entry["ticket"]["target_run_id"]
                .as_str()
                .is_none_or(|id| id == target)
        })
        .collect();
    Value::Array(items)
}
#[tokio::test]
async fn original_root_and_child_model_tickets_preserve_claims_and_history_across_migration_in_both_budget_modes()
 {
    for unmetered in [false, true] {
        for child in [false, true] {
            let initial = Arc::new(AtomicUsize::new(0));
            let followups = Arc::new(AtomicUsize::new(0));
            let effects = Arc::new(AtomicUsize::new(0));
            let started = initial.clone();
            let next = followups.clone();
            let done = effects.clone();
            let count = initial.clone();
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
            let dir = nofy_test_support::canonical_tempdir().unwrap();
            let state = dir.path().join("host");
            exited(
                "runtime_history::continuity::models::uncertain_model_process",
                vec![
                    ("NOFY_MODEL_EVIDENCE_STATE", state.to_str().unwrap().into()),
                    ("NOFY_MODEL_EVIDENCE_SERVICE", service.url.clone()),
                    (
                        "NOFY_MODEL_EVIDENCE_CHILD",
                        if child { "yes" } else { "no" }.into(),
                    ),
                    (
                        "NOFY_MODEL_EVIDENCE_UNMETERED",
                        if unmetered { "yes" } else { "no" }.into(),
                    ),
                ],
                97,
            )
            .await;
            let host = host(&state, Arc::new(AtomicUsize::new(0))).await;
            let server = serve(host.router()).await;
            expired_leases(&host).await;
            pause_original(&host, "model-evidence").await;
            let paused = read(&server, "/api/v1/runs/root?view=result").await;
            assert_eq!(paused["status"], "paused");
            let target = if child {
                host.store()
                    .children("root")
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|c| c.kind.as_deref() == Some("agent"))
                    .unwrap()
                    .run_id
            } else {
                "root".into()
            };
            let page = targets(&server, &target).await;
            assert_eq!(page.as_array().unwrap().len(), 1, "{page}");
            assert_eq!(
                page[0]
                    .get("unmetered")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                unmetered
            );
            let scope = scoped(&host, "model-evidence", "root").await;
            assert_eq!(scope.is_none(), unmetered);
            let before = budget(&host, &scope).await;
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
            let command = json!({
                "action": "reconcile",
                "reconcile_kind": "model",
                "idempotency_key": "original-model-proof",
                "receipt": {
                    "ticket": page[0]["ticket"],
                    "result": {"kind": "completed", "response": response}
                }
            });
            let accepted =
                post(&server, "/api/v1/runs/root/control", command.clone()).await["record"].clone();
            assert_eq!(accepted["finished"], false);
            let storage = storage(&server, &dir.path().join("external")).await;
            relocate(&host, &server, &storage, false, "model-forward").await;
            assert_eq!(targets(&server, &target).await, page);
            assert_eq!(budget(&host, &scope).await, before);
            assert_eq!(
                read(&server, "/api/v1/runs/root?action_id=original-model-proof").await,
                accepted
            );
            assert_eq!(initial.load(Ordering::SeqCst), 1);
            assert_eq!(effects.load(Ordering::SeqCst), 0);
            let (stop, worker) = start(&host);
            let receipt = action_result(&server, "root", "original-model-proof").await;
            assert!(receipt["error"].is_null(), "{receipt}");
            assert_eq!(outcome(&server, "root").await["status"], "completed");
            assert!(
                targets(&server, &target)
                    .await
                    .as_array()
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(initial.load(Ordering::SeqCst), 1);
            assert_eq!(followups.load(Ordering::SeqCst), if child { 0 } else { 1 });
            assert_eq!(effects.load(Ordering::SeqCst), 1);
            if let Some(scope) = &scope {
                let after = host.store().inspect(scope).await.unwrap().unwrap();
                assert_eq!(after.used.model_calls, if child { 1 } else { 2 });
                assert_eq!(
                    after.reserved,
                    nofy_agent_runtime::governance::BudgetCost::default()
                );
                assert!(
                    after.used.input_tokens
                        >= page[0]["reserved"]["input_tokens"].as_u64().unwrap()
                );
                assert!(
                    after.used.output_tokens
                        >= page[0]["reserved"]["output_tokens"].as_u64().unwrap()
                );
            }
            let completed = read(&server, "/api/v1/runs/root?view=result").await;
            relocate(&host, &server, &storage, true, "model-reverse").await;
            assert_eq!(
                read(&server, "/api/v1/runs/root?view=result").await,
                completed
            );
            assert_eq!(
                post(&server, "/api/v1/runs/root/control", command).await["record"],
                receipt
            );
            assert_eq!(initial.load(Ordering::SeqCst), 1);
            assert_eq!(effects.load(Ordering::SeqCst), 1);
            finish.cancel();
            stop_worker(&host, stop, worker).await;
        }
    }
}

pub(super) fn model_evidence_source(url: &str, child: bool, unmetered: bool) -> Value {
    let r = |id: &str| json!({"id": id, "version": "1"});
    let mut source = example_system("system.json");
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
        json!({"reference":r("effect"),"factory":"tool.http_connected","config":{"contract":{"name":"effect"},"path":"done","method":"POST"},"dependencies":{"connection":r("service")}}),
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
    let document = model_evidence_source(&url, child, unmetered);
    let registry = host
        .control()
        .prepare(serde_json::from_value(document.clone()).unwrap())
        .unwrap()
        .registry()
        .clone();
    let server = serve(host.router()).await;
    let release = publish_doc(&server, document).await["release"].clone();
    let mut run = json!({"run_id":"root","thread_id":"thread","system":"model-evidence","release":release,"program":"execute"});
    if !child {
        run["text"] = json!("continue");
        run["attachments"] = json!([]);
    }
    post(&server, "/api/v1/runs", run).await;
    let supervisor = nofy_agent_runtime::supervisor::RunSupervisor::new(host.store().clone())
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
