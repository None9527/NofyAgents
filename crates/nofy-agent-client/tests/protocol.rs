use nofy_agent_client::*;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use zeroize::Zeroizing;

fn full_engine(client: KernelClient) -> Engine {
    Engine::new(client).with_toolset(ToolsetMask::FULL)
}

struct Serving {
    url: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Serving {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(router: axum::Router) -> Serving {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    Serving { url, task }
}

#[tokio::test]
async fn idempotent_writes_auto_issue_uuid_v7_and_preserve_caller_key() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let log = seen.clone();
    let server = serve(
        axum::Router::new()
            .route(
                "/api/v1/sessions/send",
                axum::routing::post({
                    let log = log.clone();
                    move |axum::Json(body): axum::Json<Value>| async move {
                        log.lock().unwrap().push(body.clone());
                        axum::Json(json!({
                            "session_id": "s1",
                            "run_id": "r1",
                            "idempotency_key": body["idempotency_key"],
                        }))
                    }
                }),
            )
            .route(
                "/api/v1/releases/deploy",
                axum::routing::post({
                    let log = log.clone();
                    move |axum::Json(body): axum::Json<Value>| async move {
                        log.lock().unwrap().push(body.clone());
                        (
                            axum::http::StatusCode::ACCEPTED,
                            axum::Json(json!({
                                "active": {"generation": u64::MAX.to_string(), "release": "rel-1"},
                                "idempotency_key": body["idempotency_key"],
                            })),
                        )
                    }
                }),
            ),
    )
    .await;

    let engine = full_engine(KernelClient::new(&server.url, None, Duration::from_secs(2)).unwrap());

    // Without idempotency_key -> transport auto-issues UUIDv7 and echoes it in refs.
    let auto = engine
        .execute("session.send", json!({"text": "hello"}))
        .await;
    assert!(!auto.is_error(), "{auto:?}");
    assert_eq!(auto.status, EnvelopeStatus::Ok);
    let generated_key = auto.refs["idempotency_key"]
        .as_deref()
        .expect("idempotency_key in refs");
    let parsed_uuid = uuid::Uuid::parse_str(generated_key).expect("valid uuid");
    assert_eq!(parsed_uuid.get_version_num(), 7, "must be UUIDv7");
    assert_eq!(auto.data["session_id"], "s1");
    assert!(auto.data.get("native_json").is_none());

    // With explicit idempotency_key + ExactU64 expected_revision -> preserved verbatim.
    let explicit = engine
        .execute(
            "release.deploy",
            json!({
                "mode": "activate",
                "source": {"release": "rel-1"},
                "system": "coder",
                "expected_revision": u64::MAX.to_string(),
                "idempotency_key": "caller-key-123",
            }),
        )
        .await;
    assert!(!explicit.is_error(), "{explicit:?}");
    assert_eq!(explicit.status, EnvelopeStatus::Accepted);
    assert_eq!(
        explicit.refs["idempotency_key"].as_deref(),
        Some("caller-key-123")
    );
    assert_eq!(
        explicit.refs["generation"].as_deref(),
        Some(u64::MAX.to_string().as_str())
    );

    let recorded = seen.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0]["idempotency_key"], generated_key);
    assert_eq!(recorded[1]["idempotency_key"], "caller-key-123");
    assert_eq!(recorded[1]["expected_revision"], u64::MAX.to_string());
}

#[tokio::test]
async fn route_mapping_covers_run_wait_underscore_work_ids_delete_query_gate_abort_and_credential_put()
 {
    let captured_abort = Arc::new(Mutex::new(None::<Value>));
    let abort_slot = captured_abort.clone();
    let captured_cred = Arc::new(Mutex::new(None::<Value>));
    let cred_slot = captured_cred.clone();

    let server = serve(
        axum::Router::new()
            .route(
                "/api/v1/runs/{id}/wait",
                axum::routing::get(
                    |axum::extract::Path(id): axum::extract::Path<String>,
                     axum::extract::Query(query): axum::extract::Query<
                        BTreeMap<String, String>,
                    >| async move {
                        axum::Json(json!({
                            "path_id": id,
                            "session_id": query.get("session_id"),
                            "mode": query.get("mode"),
                            "work_ids": query.get("work_ids"),
                            "more": true,
                            "watermark": "42",
                        }))
                    },
                ),
            )
            .route(
                "/api/v1/projects/{id}",
                axum::routing::delete(
                    |axum::extract::Path(id): axum::extract::Path<String>,
                     axum::extract::Query(query): axum::extract::Query<
                        BTreeMap<String, String>,
                    >| async move {
                        axum::Json(json!({
                            "project_id": id,
                            "deleted_revision": query.get("expected_revision"),
                        }))
                    },
                ),
            )
            .route(
                "/api/v1/credentials/{reference}",
                axum::routing::put({
                    let cred_slot = cred_slot.clone();
                    move |axum::extract::Path(reference): axum::extract::Path<String>,
                          axum::Json(body): axum::Json<Value>| async move {
                        *cred_slot.lock().unwrap() = Some(body);
                        axum::Json(json!({"reference": reference, "revision": "5"}))
                    }
                })
                .delete(
                    |axum::extract::Path(reference): axum::extract::Path<String>,
                     axum::extract::Query(query): axum::extract::Query<
                        BTreeMap<String, String>,
                    >| async move {
                        axum::Json(json!({
                            "reference": reference,
                            "deleted_revision": query.get("expected_revision"),
                        }))
                    },
                ),
            )
            .route(
                "/api/v1/gates/{gate_id}/abort",
                axum::routing::post({
                    let abort_slot = abort_slot.clone();
                    move |axum::extract::Path(gate_id): axum::extract::Path<String>,
                          axum::Json(body): axum::Json<Value>| async move {
                        *abort_slot.lock().unwrap() = Some(body);
                        axum::Json(json!({"gate_id": gate_id, "state": "aborted"}))
                    }
                }),
            ),
    )
    .await;

    let engine = full_engine(KernelClient::new(&server.url, None, Duration::from_secs(2)).unwrap());

    // run.wait without run_id -> `/api/v1/runs/_/wait?session_id=...&mode=changes&work_ids=w1,w2`
    let waited = engine
        .execute(
            "run.wait",
            json!({
                "session_id": "sess-9",
                "mode": "changes",
                "work_ids": ["w1", "w2"],
            }),
        )
        .await;
    assert!(!waited.is_error(), "{waited:?}");
    assert_eq!(waited.data["path_id"], "_");
    assert_eq!(waited.data["session_id"], "sess-9");
    assert_eq!(waited.data["mode"], "changes");
    assert_eq!(waited.data["work_ids"], "w1,w2");
    assert_eq!(waited.next_cursor.as_deref(), Some("42"));

    // project.delete -> DELETE /api/v1/projects/{id}?expected_revision=...
    let del_proj = engine
        .execute(
            "project.delete",
            json!({"project_id": "p1", "expected_revision": "rev-3"}),
        )
        .await;
    assert!(!del_proj.is_error(), "{del_proj:?}");
    assert_eq!(del_proj.data["project_id"], "p1");
    assert_eq!(del_proj.data["deleted_revision"], "rev-3");

    // credential.delete -> DELETE /api/v1/credentials/{reference}?expected_revision=...
    let del_cred = engine
        .execute(
            "credential.delete",
            json!({"reference": "openai", "expected_revision": "5"}),
        )
        .await;
    assert!(!del_cred.is_error(), "{del_cred:?}");
    assert_eq!(del_cred.data["reference"], "openai");
    assert_eq!(del_cred.data["deleted_revision"], "5");

    // credential.put via generic execute is blocked; via put_credential sends {value, expected_revision}.
    let blocked = engine
        .execute("credential.put", json!({"reference": "openai"}))
        .await;
    assert!(blocked.is_error());
    assert_eq!(blocked.error_code(), Some("local_input"));

    let stored = engine
        .put_credential(
            json!({"reference": "openai", "expected_revision": "4"}),
            Zeroizing::new("sk-test-secret".to_owned()),
        )
        .await;
    assert!(!stored.is_error(), "{stored:?}");
    assert_eq!(stored.refs["revision"].as_deref(), Some("5"));
    assert_eq!(
        *captured_cred.lock().unwrap(),
        Some(json!({"expected_revision": "4", "value": "sk-test-secret"}))
    );

    // gate.abort strips gate_id from body and does not inject idempotency_key.
    let aborted = engine
        .execute(
            "gate.abort",
            json!({"gate_id": "g-1", "reason": "operator stop"}),
        )
        .await;
    assert!(!aborted.is_error(), "{aborted:?}");
    assert_eq!(
        *captured_abort.lock().unwrap(),
        Some(json!({"reason": "operator stop"}))
    );
}

#[tokio::test]
async fn interrupted_writes_keep_auto_generated_idempotency_key_and_never_retry() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let server = serve(axum::Router::new().route(
        "/api/v1/runs",
        axum::routing::post(move || {
            let calls = counter.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(1)).await;
                axum::Json(json!({}))
            }
        }),
    ))
    .await;

    let engine =
        full_engine(KernelClient::new(&server.url, None, Duration::from_millis(50)).unwrap());
    let output = engine
        .execute("run.start", json!({"system": "coder", "program": "main"}))
        .await;
    assert_eq!(output.status, EnvelopeStatus::Unconfirmed);
    assert_eq!(output.error_code(), Some("result_unconfirmed"));
    assert_eq!(output.exit_code(), 6);
    assert!(
        output
            .refs
            .get("idempotency_key")
            .and_then(|v| v.as_deref())
            .and_then(|k| uuid::Uuid::parse_str(k).ok())
            .is_some_and(|u| u.get_version_num() == 7),
        "unconfirmed write must return auto-issued UUIDv7 idempotency_key in refs: {:?}",
        output.refs
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn redirects_do_not_forward_tokens_and_conflicts_preserve_current_revision() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let target = serve(axum::Router::new().route(
        "/capture",
        axum::routing::get(move || {
            let count = count.clone();
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                "captured"
            }
        }),
    ))
    .await;
    let location = format!("{}/capture", target.url);
    let server = serve(
        axum::Router::new()
            .route(
                "/api/v1/protocol",
                axum::routing::get(move || {
                    let location = location.clone();
                    async move { axum::response::Redirect::temporary(&location) }
                }),
            )
            .route(
                "/api/v1/projects/{id}/patch",
                axum::routing::post(|| async {
                    (
                        axum::http::StatusCode::CONFLICT,
                        axum::Json(json!({
                            "error": {
                                "code": "conflict",
                                "message": "revision mismatch",
                                "details": {
                                    "current_revision": "rev-9",
                                    "reason": "stale_revision",
                                }
                            }
                        })),
                    )
                }),
            ),
    )
    .await;

    let client = KernelClient::new(
        &server.url,
        Some("private-test-token-value".into()),
        Duration::from_secs(2),
    )
    .unwrap();
    assert!(client.authorize().await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let engine = full_engine(client);
    let conflict = engine
        .execute(
            "project.patch",
            json!({
                "project_id": "p1",
                "ops": [{"op": "configure", "system_name": "demo"}],
                "expected_revision": "rev-1",
            }),
        )
        .await;
    assert!(conflict.is_error());
    assert_eq!(conflict.error_code(), Some("conflict"));
    assert_eq!(conflict.exit_code(), 4);
    let err = conflict.error.as_ref().unwrap();
    assert_eq!(err.details["current_revision"], "rev-9");
    assert_eq!(err.details["reason"], "stale_revision");
}

#[tokio::test]
async fn sse_streams_read_events_without_encoding_exact() {
    let seen_run_query = Arc::new(Mutex::new(None::<String>));
    let rq = seen_run_query.clone();
    let seen_last_id = Arc::new(Mutex::new(None::<String>));
    let lid = seen_last_id.clone();

    let server = serve(
        axum::Router::new()
            .route(
                "/api/v1/runs/{id}/stream",
                axum::routing::get({
                    let rq = rq.clone();
                    let lid = lid.clone();
                    move |uri: axum::http::Uri, headers: axum::http::HeaderMap| async move {
                        *rq.lock().unwrap() = uri.query().map(str::to_owned);
                        *lid.lock().unwrap() = headers
                            .get("last-event-id")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        (
                            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                            "id: 10\nevent: runtime\ndata: {\"cursor\":\"10\",\"event\":\"done\"}\n\n",
                        )
                    }
                }),
            )
            .route(
                "/api/v1/workspace/changes",
                axum::routing::get(
                    |axum::extract::Query(q): axum::extract::Query<BTreeMap<String, String>>| async move {
                        let topics = q.get("topics").cloned().unwrap_or_default();
                        (
                            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                            format!("event: workspace\ndata: {{\"topics\":\"{topics}\"}}\n\n"),
                        )
                    },
                ),
            ),
    )
    .await;

    let client = KernelClient::new(&server.url, None, Duration::from_secs(2)).unwrap();
    let mut run_stream = client
        .stream_run("run-1", Some("9"), Some("9"))
        .await
        .unwrap();
    let frame = run_stream.next_frame().await.unwrap().unwrap();
    assert_eq!(frame.id.as_deref(), Some("10"));
    assert_eq!(frame.event.as_deref(), Some("runtime"));
    assert_eq!(frame.json().unwrap()["event"], "done");
    assert_eq!(seen_run_query.lock().unwrap().as_deref(), Some("after=9"));
    assert_eq!(seen_last_id.lock().unwrap().as_deref(), Some("9"));

    let mut ws_stream = client
        .stream_workspace_changes(Some(&["sessions".to_owned(), "runs".to_owned()]))
        .await
        .unwrap();
    let ws_frame = ws_stream.next_frame().await.unwrap().unwrap();
    assert_eq!(ws_frame.event.as_deref(), Some("workspace"));
    assert_eq!(ws_frame.json().unwrap()["topics"], "sessions,runs");
}

#[tokio::test]
async fn describe_enforces_kernel_protocol_and_offline_package_init_and_schema_work() {
    let server = serve(axum::Router::new().route(
        "/api/v1/protocol",
        axum::routing::get(
            |axum::extract::Query(q): axum::extract::Query<BTreeMap<String, String>>| async move {
                axum::Json(json!({
                    "protocol": KERNEL_PROTOCOL,
                    "contract_revision": CONTRACT_REVISION,
                    "seen_toolset": q.get("toolset"),
                    "scopes": ["read", "execute"],
                }))
            },
        ),
    ))
    .await;

    let engine = Engine::new(KernelClient::new(&server.url, None, Duration::from_secs(2)).unwrap())
        .with_toolset(ToolsetMask::RUN);
    let described = engine.execute("describe", json!({})).await;
    assert!(!described.is_error(), "{described:?}");
    assert_eq!(described.data["protocol"], KERNEL_PROTOCOL);
    assert_eq!(described.data["toolset"], "run");
    assert_eq!(described.data["seen_toolset"], "run");
    assert_eq!(described.data["operations"].as_array().unwrap().len(), 13);

    // Hidden operation cannot be inspected via schema.
    let hidden = engine
        .execute("schema", json!({"operation": "project.patch"}))
        .await;
    assert!(hidden.is_error());
    assert_eq!(hidden.error_code(), Some("unsupported_operation"));

    // Offline build engine can run package.init and schema(operation) without daemon.
    let mut offline =
        Engine::new(KernelClient::new("http://127.0.0.1:1", None, Duration::from_secs(1)).unwrap())
            .with_toolset(ToolsetMask::BUILD);
    offline.offline = true;

    let init = offline
        .execute(
            "package.init",
            json!({"name": "greeter", "version": "1.2.3", "kind": "prompt"}),
        )
        .await;
    assert!(!init.is_error(), "{init:?}");
    assert_eq!(init.data["package"]["name"], "greeter");

    let patch_schema = offline
        .execute("schema", json!({"operation": "project.patch"}))
        .await;
    assert!(!patch_schema.is_error(), "{patch_schema:?}");
    let schema_text = patch_schema.data["input_schema"].to_string();
    assert!(schema_text.contains("upsert_module"), "{schema_text}");
    assert!(schema_text.contains("put_file"), "{schema_text}");
}

#[tokio::test]
async fn write_acknowledgment_must_be_valid_and_keep_original_identity() {
    for (status, body) in [
        (200, "<html>bad response</html>"),
        (200, ""),
        (200, "{\"unexpected\":true}"),
        (200, "{\"run_id\":\"wrong-run\"}"),
        (503, "proxy unavailable"),
        (500, "{\"error\":{\"code\":\"storage_fault\"}}"),
    ] {
        let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
        let log = calls.clone();
        let server = serve(axum::Router::new().route(
            "/api/v1/runs",
            axum::routing::post(move |axum::Json(input): axum::Json<Value>| {
                let log = log.clone();
                async move {
                    log.lock().unwrap().push(input);
                    (axum::http::StatusCode::from_u16(status).unwrap(), body)
                }
            }),
        ))
        .await;
        let engine =
            full_engine(KernelClient::new(&server.url, None, Duration::from_secs(2)).unwrap());
        let mut input = json!({"run_id":"wanted-run","system":"coder","program":"main"});
        engine.prepare_input("run.start", &mut input).unwrap();
        let result = engine.execute("run.start", input.clone()).await;
        assert_eq!(
            result.status,
            EnvelopeStatus::Unconfirmed,
            "{status} {body}: {result:?}"
        );
        assert_eq!(result.error_code(), Some("result_unconfirmed"));
        assert_eq!(
            result.refs["idempotency_key"].as_deref(),
            input["idempotency_key"].as_str()
        );
        assert_eq!(calls.lock().unwrap().as_slice(), &[input]);
    }

    let server = serve(axum::Router::new().route(
        "/api/v1/runs",
        axum::routing::post(|| async {
            (axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(json!({"error":{"code":"storage_fault","message":"committed state unavailable"}})))
        }),
    )).await;
    let engine = full_engine(KernelClient::new(&server.url, None, Duration::from_secs(2)).unwrap());
    let result = engine
        .execute("run.start", json!({"system":"coder","program":"main"}))
        .await;
    assert_eq!(result.status, EnvelopeStatus::Error);
    assert_eq!(result.error_code(), Some("storage_fault"));
}

#[tokio::test]
async fn rejected_admission_with_unknown_policy_effect_keeps_original_identity() {
    let server = serve(axum::Router::new().route(
        "/api/v1/sessions/send",
        axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
            axum::Json(json!({"session_id":"s","command_id":body["idempotency_key"],"phase":"rejected",
                "error":{"code":"policy_evaluation_unconfirmed","message":"policy effect unknown"}}))
        }),
    )).await;
    let engine = full_engine(KernelClient::new(&server.url, None, Duration::from_secs(2)).unwrap());
    let result = engine
        .execute(
            "session.send",
            json!({"session_id":"s","text":"hello","idempotency_key":"original"}),
        )
        .await;
    assert_eq!(result.status, EnvelopeStatus::Unconfirmed);
    assert_eq!(result.error_code(), Some("result_unconfirmed"));
    assert_eq!(result.refs["idempotency_key"].as_deref(), Some("original"));
    let error = result.error.unwrap();
    assert_eq!(
        error.details["native_code"],
        "policy_evaluation_unconfirmed"
    );
    assert_eq!(error.details["receipt"]["phase"], "rejected");
}
