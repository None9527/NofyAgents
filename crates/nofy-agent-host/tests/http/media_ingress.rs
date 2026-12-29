use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use nofy_agent_runtime::{
    Checkpointer, InputPart,
    media::{JobMediaOrigin, MediaBlobStore, MediaByteStream, MediaStoreResolver},
};

fn stream(bytes: &[u8]) -> MediaByteStream {
    Box::pin(futures::stream::iter(
        bytes
            .chunks(91)
            .map(|part| Ok(part.to_vec()))
            .collect::<Vec<_>>(),
    ))
}

fn origin(run: &str, thread: &str, attachment_index: u64) -> JobMediaOrigin {
    JobMediaOrigin {
        run_id: run.into(),
        thread_id: thread.into(),
        attachment_index,
    }
}

#[tokio::test]
async fn default_host_streaming_media_admission_and_restart() {
    contract(None, None).await;
}

#[tokio::test]
#[ignore = "explicit WSL Qwen4 local visual endpoint"]
async fn real_qwen_default_host_streaming_media_admission_and_restart() {
    let image = std::fs::read(std::env::var("NOFY_LIVE_VISION_PNG").unwrap()).unwrap();
    contract(Some(image), None).await;
}

#[cfg(feature = "network-runtime-storage")]
#[tokio::test]
#[ignore = "requires a dedicated native PostgreSQL media Host database"]
async fn network_media_postgres() {
    contract(
        None,
        Some(&std::env::var("NOFY_TEST_RUNTIME_MEDIA_POSTGRES_URL").unwrap()),
    )
    .await;
}

#[cfg(feature = "network-runtime-storage")]
#[tokio::test]
#[ignore = "requires a dedicated native MySQL media Host database"]
async fn network_media_mysql() {
    contract(
        None,
        Some(&std::env::var("NOFY_TEST_RUNTIME_MEDIA_MYSQL_URL").unwrap()),
    )
    .await;
}

async fn selected_host(
    path: &std::path::Path,
    reads: Arc<AtomicUsize>,
    url: Option<&str>,
) -> KernelHost {
    make_test_state_dir_private(path);
    let builder = KernelHost::builder(path, auth())
        .with_registry(native::registry(Arc::new(Credentials(reads))).unwrap());
    #[cfg(feature = "network-runtime-storage")]
    let builder = match url {
        Some(url) => builder.with_network_runtime(url.to_owned()),
        None => builder,
    };
    #[cfg(not(feature = "network-runtime-storage"))]
    assert!(url.is_none());
    builder.build().await.unwrap()
}

async fn stop_server(mut server: Serving) {
    server.task.abort();
    let _ = (&mut server.task).await;
}

async fn contract(real: Option<Vec<u8>>, network: Option<&str>) {
    let live = real.is_some();
    let image = real.unwrap_or_else(|| STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aFZkAAAAASUVORK5CYII=").unwrap());
    let encoded = STANDARD.encode(&image);
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured = calls.clone();
    let relay = serve(Router::new().route(
        "/v1/chat/completions",
        route_post(move |Json(body): Json<Value>| {
            let captured = captured.clone();
            async move {
                {
                    captured.lock().unwrap().push(body.clone());
                }
                if live {
                    let response = reqwest::Client::new()
                        .post("http://127.0.0.1:30000/v1/chat/completions")
                        .json(&body)
                        .send()
                        .await
                        .unwrap();
                    let status = response.status();
                    let content_type = response.headers()["content-type"].clone();
                    let bytes = response.bytes().await.unwrap();
                    return (status, [(axum::http::header::CONTENT_TYPE, content_type)], bytes)
                        .into_response();
                }
                let latest_user = body["messages"].as_array().unwrap().iter().rev().find(|m| m["role"] == "user").unwrap();
                let content = if latest_user.to_string().contains("right half") { "Blue" } else { "Red" };
                Json(json!({"choices":[{"index":0,"message":{"role":"assistant","content":content},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1}})).into_response()
            }
        }),
    )).await;
    let dir = tempfile::tempdir().unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let primary = selected_host(dir.path(), reads.clone(), network).await;
    let server = serve(primary.router()).await;
    let model = if live { "qwen4-35b-a3b" } else { "test-model" };
    let mut doc = serde_json::to_value(document(&relay.url)).unwrap();
    doc["modules"][0]["config"]["models"] = json!([model]);
    doc["modules"][0]["config"]["allow_private_networks"] = json!(true);
    doc["modules"][1]["config"]["model"] = json!(model);
    doc["modules"][2]["config"]["text"] =
        json!("Inspect the supplied image. Reply only with the requested color.");
    doc["modules"][3]["config"]["native_codec"] = json!("chat_completions_v1");
    doc["programs"]["chat"]["definition"]["settings"]["model"] =
        json!({"stream":false,"temperature":0,"max_output_tokens":256});
    let release = import_value(&server, doc).await;
    let reference = primary
        .stage_original_media(
            origin("first", "media-thread", 0),
            "image/png".into(),
            stream(&image),
            None,
        )
        .await
        .unwrap();
    assert_eq!(reference.byte_len(), image.len() as u64);
    assert_eq!(
        reference.sha256(),
        format!("{:x}", sha2::Sha256::digest(&image))
    );
    let attachment = serde_json::to_value(InputPart::Media {
        reference: reference.clone(),
    })
    .unwrap();
    assert!(!attachment.to_string().contains(&encoded));
    let wrong = json!({"run_id":"wrong","thread_id":"wrong-thread","system":"portable-assistant","release":release,"program":"chat","text":"read original","attachments":[attachment.clone()]});
    let (status, _) = request(&server, reqwest::Method::POST, "/api/v1/runs", ADMIN, wrong).await;
    assert!((400..600).contains(&status));
    assert!(
        primary
            .runtime_queries()
            .execution_job("wrong")
            .await
            .unwrap()
            .is_none()
    );
    let wrong_index = json!({"run_id":"first","thread_id":"media-thread","system":"portable-assistant","release":release,"program":"chat","text":"read original","attachments":[{"type":"text","text":"wrong index"},attachment.clone()]});
    let (status, _) = request(
        &server,
        reqwest::Method::POST,
        "/api/v1/runs",
        ADMIN,
        wrong_index,
    )
    .await;
    assert!((400..600).contains(&status));
    assert!(
        primary
            .runtime_queries()
            .execution_job("first")
            .await
            .unwrap()
            .is_none()
    );
    assert!(calls.lock().unwrap().is_empty());
    let first = json!({"session_id":"media-session","run_id":"first","thread_id":"media-thread","system":"portable-assistant","release":release,"program":"chat","text":"What is the color of the left half? Reply only with the color.","attachments":[attachment],"idempotency_key":"first-media"});
    let receipt = post(&server, "/api/v1/sessions/send", first.clone()).await;
    assert_eq!(receipt["created"], true);
    let replay = post(&server, "/api/v1/sessions/send", first.clone()).await;
    assert_eq!(replay["created"], false);

    // Staged and admitted before worker dispatch; reopen the actual Host,
    // not a custom resolver or an isolated Runtime instance. With an
    // already-cancelled worker, graceful shutdown releases the native
    // scheduler without executing the queued job.
    let shutdown = CancellationToken::new();
    shutdown.cancel();
    primary.run_worker(shutdown, 2).await.unwrap();
    assert!(calls.lock().unwrap().is_empty());
    stop_server(server).await;
    drop(primary);
    let reopened = selected_host(dir.path(), reads.clone(), network).await;
    let server = serve(reopened.router()).await;
    let stop = CancellationToken::new();
    let token = stop.clone();
    let worker_host = reopened.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(token, 2).await.unwrap() });
    let first_done = outcome(&server, "first").await;
    assert_eq!(first_done["status"], "completed", "{first_done}");
    let first_output = first_done["outcome"]["output"]
        .as_str()
        .unwrap()
        .trim()
        .to_lowercase();
    assert_eq!(first_output, "red");
    stop.cancel();
    worker.await.unwrap();
    stop_server(server).await;
    drop(reopened);

    // A later text-only job on the same session must use the same durable
    // store identity, catalog history, and verified original.
    let reopened = selected_host(dir.path(), reads, network).await;
    let server = serve(reopened.router()).await;
    let stop = CancellationToken::new();
    let token = stop.clone();
    let worker_host = reopened.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(token, 2).await.unwrap() });
    let second = json!({"session_id":"media-session","run_id":"second","thread_id":"media-thread","system":"portable-assistant","release":release,"program":"chat","text":"What is the color of the right half of the previous image? Reply only with the color.","attachments":[],"idempotency_key":"second-media"});
    post(&server, "/api/v1/sessions/send", second).await;
    let done = outcome(&server, "second").await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(
        done["outcome"]["output"]
            .as_str()
            .unwrap()
            .trim()
            .to_lowercase(),
        "blue"
    );
    let record = reopened
        .runtime_queries()
        .execution_job("second")
        .await
        .unwrap()
        .unwrap();
    let checkpoint = reopened
        .runtime()
        .load(&record.submission.thread_key())
        .await
        .unwrap()
        .unwrap();
    let serialized = serde_json::to_string(&checkpoint).unwrap();
    assert!(serialized.contains(reference.id()));
    assert!(!serialized.contains(&encoded));
    {
        let requests = calls.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests.iter() {
            assert_eq!(request.to_string().matches(&encoded).count(), 1);
        }
    }
    let second_boundary = checkpoint.state.messages.len();
    // The original image is inherited without re-upload or a new producer
    // ticket. A nested branch rewinds through the exact committed prefix.
    let fork = json!({"source_session_id":"media-session","source_run_id":"second","session_id":"media-fork-session","run_id":"media-fork","thread_id":"media-fork-thread","text":"Inspect the previous original again. What is the color of its left half? Reply only with the color.","idempotency_key":"media-fork"});
    let fork_receipt = post(&server, "/api/v1/sessions/branch", fork).await;
    assert_eq!(fork_receipt["phase"], "applied", "{fork_receipt}");
    let fork_done = outcome(&server, "media-fork").await;
    assert_eq!(fork_done["status"], "completed", "{fork_done}");
    assert_eq!(
        fork_done["outcome"]["output"]
            .as_str()
            .unwrap()
            .trim()
            .to_lowercase(),
        "red"
    );
    let nested = json!({"source_session_id":"media-fork-session","source_run_id":"media-fork","through_message":second_boundary,"session_id":"media-nested-session","run_id":"media-nested","thread_id":"media-nested-thread","text":"Look at the right half of the original image, not the prior response. Reply only with the color.","idempotency_key":"media-nested"});
    let nested_receipt = post(&server, "/api/v1/sessions/branch", nested).await;
    assert_eq!(nested_receipt["phase"], "applied", "{nested_receipt}");
    let nested_done = outcome(&server, "media-nested").await;
    assert_eq!(nested_done["status"], "completed", "{nested_done}");
    assert_eq!(
        nested_done["outcome"]["output"]
            .as_str()
            .unwrap()
            .trim()
            .to_lowercase(),
        "blue"
    );
    let record = reopened
        .runtime_queries()
        .execution_job("media-nested")
        .await
        .unwrap()
        .unwrap();
    let branch_checkpoint = reopened
        .runtime()
        .load(&record.submission.thread_key())
        .await
        .unwrap()
        .unwrap();
    let serialized = serde_json::to_string(&branch_checkpoint).unwrap();
    assert!(serialized.contains(reference.id()));
    assert!(!serialized.contains(&encoded));
    {
        let requests = calls.lock().unwrap();
        assert_eq!(requests.len(), 4);
        for request in requests.iter() {
            assert_eq!(request.to_string().matches(&encoded).count(), 1);
        }
    }

    // Add an original of identical bytes under a different admitted ticket.
    // The subsequent rewind must not inherit it; content equality is not
    // source membership. Exercise the native catalog before model dispatch.
    let late_reference = reopened
        .stage_original_media(
            origin("media-late", "media-thread", 0),
            "image/png".into(),
            stream(&image),
            None,
        )
        .await
        .unwrap();
    assert_ne!(reference.id(), late_reference.id());
    assert_eq!(reference.sha256(), late_reference.sha256());
    let late = json!({"session_id":"media-session","run_id":"media-late","thread_id":"media-thread","system":"portable-assistant","release":release,"program":"chat","text":"What is the color of the left half of the additional image? Reply only with the color.","attachments":[serde_json::to_value(InputPart::Media { reference: late_reference.clone() }).unwrap()],"idempotency_key":"media-late"});
    post(&server, "/api/v1/sessions/send", late).await;
    let late_done = outcome(&server, "media-late").await;
    assert_eq!(late_done["status"], "completed", "{late_done}");
    stop.cancel();
    worker.await.unwrap();
    stop_server(server).await;
    drop(reopened);
    let reopened = selected_host(dir.path(), Arc::new(AtomicUsize::new(0)), network).await;
    let server = serve(reopened.router()).await;
    let rewind = json!({"source_session_id":"media-session","source_run_id":"media-late","through_message":second_boundary,"session_id":"media-rewind-session","run_id":"media-rewind","thread_id":"media-rewind-thread","text":"Inspect the right half of the retained original. Reply only with the color.","idempotency_key":"media-rewind"});
    let rewind_receipt = post(&server, "/api/v1/sessions/branch", rewind).await;
    assert_eq!(rewind_receipt["phase"], "applied", "{rewind_receipt}");
    stop_server(server).await;
    drop(reopened);
    let reopened = selected_host(dir.path(), Arc::new(AtomicUsize::new(0)), network).await;
    let server = serve(reopened.router()).await;
    let stop = CancellationToken::new();
    let token = stop.clone();
    let worker_host = reopened.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(token, 2).await.unwrap() });
    let rewind_done = outcome(&server, "media-rewind").await;
    assert_eq!(rewind_done["status"], "completed", "{rewind_done}");
    assert_eq!(
        rewind_done["outcome"]["output"]
            .as_str()
            .unwrap()
            .trim()
            .to_lowercase(),
        "blue"
    );
    {
        let requests = calls.lock().unwrap();
        assert_eq!(requests.len(), 6);
        assert_eq!(requests[4].to_string().matches(&encoded).count(), 2);
        assert_eq!(requests[5].to_string().matches(&encoded).count(), 1);
    }
    stop.cancel();
    worker.await.unwrap();
    if live {
        // The entire six-turn run above uses only actual Host execution and
        // real requests. Keep the isolated native negative fixture separate.
        return;
    }
    stop_server(server).await;
    drop(reopened);
    let reopened = selected_host(dir.path(), Arc::new(AtomicUsize::new(0)), network).await;
    let server = serve(reopened.router()).await;
    let probe = json!({"source_session_id":"media-session","source_run_id":"media-late","through_message":second_boundary,"session_id":"media-probe-session","run_id":"media-probe","thread_id":"media-probe-thread","text":"native catalog probe only","idempotency_key":"media-probe"});
    let receipt = post(&server, "/api/v1/sessions/branch", probe).await;
    assert_eq!(receipt["phase"], "applied", "{receipt}");
    let record = reopened
        .runtime_queries()
        .execution_job("media-probe")
        .await
        .unwrap()
        .unwrap();
    use nofy_agent_runtime::{
        lease::LeaseAuthority,
        media::{HistoricalMediaReadRequest, MediaReadAdmission},
        runtime_contract::{JobLifecycle, RunLifecycle, RuntimeAuthorityPort},
    };
    let runtime = reopened.runtime();
    let lease = runtime
        .acquire_lease(
            record.submission.thread_key(),
            "media-proof-test".into(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    let claimed = runtime
        .claim_queued_job(&lease, "media-probe", &record.digest, false)
        .await
        .unwrap()
        .unwrap();
    let fenced = runtime.fenced_state(&lease).unwrap();
    let mut seed = fenced.load(lease.key()).await.unwrap().unwrap();
    let mut execution = nofy_agent_runtime::history::ExecutionRecord {
        submission: Some(record.digest.clone()),
        run_id: "media-probe".into(),
        thread_id: "media-probe-thread".into(),
        snapshot: record.submission.snapshot.clone(),
        composition: seed.composition.clone(),
        status: "running".into(),
        outcome: None,
        error: None,
        model_failure: None,
    };
    runtime
        .begin_execution(&lease, execution.clone(), false)
        .await
        .unwrap();
    let previous_revision = seed.revision;
    seed.revision += 1;
    seed.state.execution_run_id = Some("media-probe".into());
    seed.state.input_progress.initial = Some(claimed.saved.proof().unwrap());
    seed.state.messages.push(nofy_agent_runtime::Message::User {
        content: "native catalog probe only".into(),
    });
    fenced
        .save(lease.key(), Some(previous_revision), seed.clone())
        .await
        .unwrap();
    runtime
        .acknowledge_initial_job_input(&lease, &claimed.saved)
        .await
        .unwrap();
    let catalog = runtime.media_catalog().unwrap();
    let retained = HistoricalMediaReadRequest::fresh(
        "media-probe".into(),
        "media-probe-thread".into(),
        reference.clone(),
        0..reference.byte_len(),
    )
    .unwrap();
    let discarded = HistoricalMediaReadRequest::fresh(
        "media-probe".into(),
        "media-probe-thread".into(),
        late_reference.clone(),
        0..late_reference.byte_len(),
    )
    .unwrap();
    let error = catalog
        .hold_historical_job_media(&lease, &discarded)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("exact committed branch prefix"),
        "{error}"
    );
    let MediaReadAdmission::Granted(grant) = catalog
        .hold_historical_job_media(&lease, &retained)
        .await
        .unwrap()
    else {
        panic!("retained original must be readable");
    };
    catalog.finish_media_read(&grant).await.unwrap();
    execution.status = "cancelled".into();
    execution.outcome = Some(nofy_agent_runtime::RunOutcome::Cancelled { state: seed.state });
    runtime.finish_execution(&lease, execution).await.unwrap();
    runtime.release_lease(&lease).await.unwrap();
}

#[tokio::test]
async fn managed_ingress_does_not_poll_source_for_custom_resolver_or_invalid_origin() {
    struct Custom;
    impl MediaStoreResolver for Custom {
        fn resolve(&self, _: &str) -> std::result::Result<Arc<dyn MediaBlobStore>, Error> {
            Err(Error::Checkpoint("custom".into()))
        }
    }
    let dir = tempfile::tempdir().unwrap();
    make_test_state_dir_private(dir.path());
    let host = KernelHost::builder(dir.path(), auth())
        .with_media_store_resolver(Arc::new(Custom))
        .build()
        .await
        .unwrap();
    let polls = Arc::new(AtomicUsize::new(0));
    let observed = polls.clone();
    let source = Box::pin(futures::stream::once(async move {
        observed.fetch_add(1, Ordering::SeqCst);
        Ok(vec![1, 2, 3])
    }));
    assert!(
        host.stage_original_media(origin("run", "thread", 0), "image/png".into(), source, None)
            .await
            .is_err()
    );
    assert_eq!(polls.load(Ordering::SeqCst), 0);
    assert!(!dir.path().join("media").exists());
    drop(host);
    let host = unbound_host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let observed = polls.clone();
    let source = Box::pin(futures::stream::once(async move {
        observed.fetch_add(1, Ordering::SeqCst);
        Ok(vec![1, 2, 3])
    }));
    assert!(
        host.stage_original_media(origin("", "thread", 0), "image/png".into(), source, None)
            .await
            .is_err()
    );
    assert_eq!(polls.load(Ordering::SeqCst), 0);
    assert!(
        host.stage_original_media(
            origin("run", "thread", 0),
            "image/png".into(),
            stream(&[1, 2, 3]),
            Some(2)
        )
        .await
        .is_err()
    );
    assert_eq!(
        std::fs::read_dir(dir.path().join("media")).unwrap().count(),
        1
    );
}

use sha2::Digest;

#[tokio::test]
async fn mailbox_media_steer_live_native_request() {
    mailbox_media_contract(vec![1, 2, 3], vec![4, 5, 6], false, None).await;
}

#[cfg(feature = "network-runtime-storage")]
#[tokio::test]
#[ignore = "requires a dedicated native PostgreSQL media Host database"]
async fn network_media_mailbox_postgres() {
    let url = std::env::var("NOFY_TEST_RUNTIME_MEDIA_MAILBOX_POSTGRES_URL").unwrap();
    mailbox_media_contract(vec![1, 2, 3], vec![4, 5, 6], false, Some(&url)).await;
}

#[cfg(feature = "network-runtime-storage")]
#[tokio::test]
#[ignore = "requires a dedicated native MySQL media Host database"]
async fn network_media_mailbox_mysql() {
    let url = std::env::var("NOFY_TEST_RUNTIME_MEDIA_MAILBOX_MYSQL_URL").unwrap();
    mailbox_media_contract(vec![1, 2, 3], vec![4, 5, 6], false, Some(&url)).await;
}

#[tokio::test]
#[ignore = "explicit WSL Qwen4 local visual endpoint"]
async fn real_qwen_mailbox_media_steer() {
    let a = std::fs::read(std::env::var("NOFY_LIVE_MEDIA_A").unwrap()).unwrap();
    let b = std::fs::read(std::env::var("NOFY_LIVE_MEDIA_B").unwrap()).unwrap();
    mailbox_media_contract(a, b, true, None).await;
}

async fn mailbox_media_contract(a: Vec<u8>, b: Vec<u8>, live: bool, network: Option<&str>) {
    use nofy_agent_runtime::{
        mailbox::{InputAddress, InputKind},
        media::MailboxMediaOrigin,
    };
    let a_wire = STANDARD.encode(&a);
    let b_wire = STANDARD.encode(&b);
    assert_ne!(a_wire, b_wire);
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured = calls.clone();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release_first = Arc::new(tokio::sync::Notify::new());
    let pending = entered.clone();
    let gate = release_first.clone();
    let relay = serve(Router::new().route(
        "/v1/chat/completions",
        route_post(move |Json(body): Json<Value>| {
            let captured = captured.clone();
            let pending = pending.clone();
            let gate = gate.clone();
            async move {
                let index = {
                    let mut requests = captured.lock().unwrap();
                    let index = requests.len();
                    requests.push(body.clone());
                    index
                };
                if index == 0 {
                    pending.notify_one();
                    gate.notified().await;
                }
                if live {
                    let response = reqwest::Client::new()
                        .post("http://127.0.0.1:30000/v1/chat/completions")
                        .json(&body).send().await.unwrap();
                    let status = response.status();
                    let content_type = response.headers()["content-type"].clone();
                    let bytes = response.bytes().await.unwrap();
                    return (status, [(axum::http::header::CONTENT_TYPE, content_type)], bytes).into_response();
                }
                let content = if index == 0 { "Red" } else { "Blue" };
                Json(json!({"choices":[{"index":0,"message":{"role":"assistant","content":content},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1}})).into_response()
            }
        }),
    )).await;
    let dir = tempfile::tempdir().unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let host = selected_host(dir.path(), reads.clone(), network).await;
    let server = serve(host.router()).await;
    let model = if live { "qwen4-35b-a3b" } else { "test-model" };
    let mut doc = serde_json::to_value(document(&relay.url)).unwrap();
    doc["modules"][0]["config"]["models"] = json!([model]);
    doc["modules"][0]["config"]["allow_private_networks"] = json!(true);
    doc["modules"][1]["config"]["model"] = json!(model);
    doc["modules"][2]["config"]["text"] = json!(
        "Answer the user's latest visual question using the latest supplied image. Reply only with the requested color."
    );
    doc["modules"][3]["config"]["native_codec"] = json!("chat_completions_v1");
    doc["programs"]["chat"]["definition"]["settings"]["model"] =
        json!({"stream":false,"temperature":0,"max_output_tokens":256});
    let release = import_value(&server, doc).await;
    let first = host
        .stage_original_media(
            origin("mail-root", "mail-thread", 0),
            "image/png".into(),
            stream(&a),
            None,
        )
        .await
        .unwrap();
    let first_part = serde_json::to_value(InputPart::Media { reference: first }).unwrap();
    let stop = CancellationToken::new();
    let worker_host = host.clone();
    let token = stop.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(token, 2).await.unwrap() });

    post(
        &server,
        "/api/v1/sessions/send",
        json!({
            "session_id":"mail-media-session","run_id":"mail-root","thread_id":"mail-thread",
            "system":"portable-assistant","release":release,"program":"chat",
            "text":"What color is the image? Reply only with the color.","attachments":[first_part],
            "idempotency_key":"initial"
        }),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(10), entered.notified())
        .await
        .unwrap();
    let address = InputAddress {
        root_run_id: "mail-root".into(),
        run_id: "mail-root".into(),
        thread_id: "mail-thread".into(),
        agent: "assistant".into(),
    };
    let rejected = host
        .stage_mailbox_media(
            MailboxMediaOrigin {
                address: address.clone(),
                input_id: "unsupported".into(),
                kind: InputKind::FollowUp,
                attachment_index: 0,
            },
            "application/pdf".into(),
            stream(&[71, 72, 73]),
            None,
        )
        .await
        .unwrap();
    let rejected_input = json!({"kind":"follow_up","text":"Unsupported attachment for the image route.",
        "attachments":[InputPart::Media{reference:rejected.clone()}],"idempotency_key":"unsupported"});
    let rejected_queued = post(
        &server,
        "/api/v1/runs/mail-root/inputs",
        rejected_input.clone(),
    )
    .await;
    assert_eq!(rejected_queued["status"], "pending");

    let next = host
        .stage_mailbox_media(
            MailboxMediaOrigin {
                address: address.clone(),
                input_id: "correction".into(),
                kind: InputKind::Interject,
                attachment_index: 0,
            },
            "image/png".into(),
            stream(&b),
            None,
        )
        .await
        .unwrap();
    let next_part = serde_json::to_value(InputPart::Media {
        reference: next.clone(),
    })
    .unwrap();
    let input = json!({"kind":"steer","text":"Correction: use this new image instead. What color is it? Reply only with the color.","attachments":[next_part],"idempotency_key":"correction"});
    let mut wrong = input.clone();
    wrong["idempotency_key"] = json!("wrong-id");
    let path = "/api/v1/runs/mail-root/inputs";
    let (status, _) = request(&server, reqwest::Method::POST, path, ADMIN, wrong).await;
    assert!((400..600).contains(&status));
    let receipt = post(&server, path, input.clone()).await;
    assert_eq!(receipt["status"], "pending");
    assert_eq!(post(&server, path, input.clone()).await, receipt);
    assert_eq!(calls.lock().unwrap().len(), 1);
    assert!(!calls.lock().unwrap()[0].to_string().contains(&b_wire));
    release_first.notify_one();

    let done = outcome(&server, "mail-root").await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(
        done["outcome"]["output"]
            .as_str()
            .unwrap()
            .trim()
            .to_lowercase(),
        "blue",
        "{done}"
    );
    let refused = post(&server, path, rejected_input).await;
    assert_eq!(refused["status"], "rejected");
    assert_eq!(refused["sequence"], rejected_queued["sequence"]);
    let delivered = post(&server, path, input).await;
    assert_eq!(delivered["status"], "delivered");
    assert_eq!(delivered["sequence"], receipt["sequence"]);
    {
        let requests = calls.lock().unwrap();
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert_eq!(requests[0].to_string().matches(&a_wire).count(), 1);
        assert_eq!(requests[0].to_string().matches(&b_wire).count(), 0);
        assert_eq!(requests[1].to_string().matches(&b_wire).count(), 1);
    }
    let job = host
        .runtime_queries()
        .execution_job("mail-root")
        .await
        .unwrap()
        .unwrap();
    let cp = host
        .runtime()
        .load(&job.submission.thread_key())
        .await
        .unwrap()
        .unwrap();
    let wire = serde_json::to_string(&cp).unwrap();
    assert!(wire.contains(next.id()));
    assert!(!wire.contains(rejected.id()));
    assert!(!wire.contains(&a_wire) && !wire.contains(&b_wire));
    stop.cancel();
    worker.await.unwrap();
    stop_server(server).await;
    drop(host);

    // Ordinary durable reader after full Host reopen, no reupload.
    let host = selected_host(dir.path(), reads, network).await;
    let server = serve(host.router()).await;
    let stop = CancellationToken::new();
    let token = stop.clone();
    let worker_host = host.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(token, 2).await.unwrap() });
    post(
        &server,
        "/api/v1/sessions/send",
        json!({
            "session_id":"mail-media-session","run_id":"mail-next","thread_id":"mail-thread",
            "system":"portable-assistant","release":release,"program":"chat",
            "text":"What color was the most recent image I supplied? Reply only with the color.",
            "attachments":[],"idempotency_key":"next"
        }),
    )
    .await;
    let done = outcome(&server, "mail-next").await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(
        done["outcome"]["output"]
            .as_str()
            .unwrap()
            .trim()
            .to_lowercase(),
        "blue",
        "{done}"
    );
    let fork_receipt = post(
        &server,
        "/api/v1/sessions/branch",
        json!({
            "source_session_id":"mail-media-session","source_run_id":"mail-next",
            "session_id":"mail-fork-session","run_id":"mail-fork","thread_id":"mail-fork-thread",
            "text":"Inspect the most recent image in this conversation. Reply only with the color.",
            "idempotency_key":"fork-with-mail"
        }),
    )
    .await;
    assert_eq!(fork_receipt["phase"], "applied", "{fork_receipt}");
    let fork = outcome(&server, "mail-fork").await;
    assert_eq!(fork["status"], "completed", "{fork}");
    assert_eq!(
        fork["outcome"]["output"]
            .as_str()
            .unwrap()
            .trim()
            .to_lowercase(),
        "blue"
    );
    {
        let requests = calls.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[2].to_string().matches(&b_wire).count(), 1);
        assert_eq!(requests[3].to_string().matches(&b_wire).count(), 1);
    }
    stop.cancel();
    worker.await.unwrap();
    stop_server(server).await;
}

#[tokio::test]
async fn mailbox_media_after_tool_and_before_successor_restarts_exactly_once() {
    mailbox_media_barrier_contract(vec![31, 32, 33, 34], vec![41, 42, 43, 44], false, None).await;
}

#[tokio::test]
#[ignore = "explicit WSL Qwen4 local visual endpoint"]
async fn real_qwen_mailbox_media_after_tool_and_before_successor() {
    let a = std::fs::read(std::env::var("NOFY_LIVE_MEDIA_A").unwrap()).unwrap();
    let b = std::fs::read(std::env::var("NOFY_LIVE_MEDIA_B").unwrap()).unwrap();
    mailbox_media_barrier_contract(a, b, true, None).await;
}

#[cfg(feature = "network-runtime-storage")]
#[tokio::test]
#[ignore = "requires a dedicated native PostgreSQL media Host database"]
async fn network_media_barrier_postgres() {
    let url = std::env::var("NOFY_TEST_RUNTIME_MEDIA_BARRIER_POSTGRES_URL").unwrap();
    mailbox_media_barrier_contract(
        vec![31, 32, 33, 34],
        vec![41, 42, 43, 44],
        false,
        Some(&url),
    )
    .await;
}

#[cfg(feature = "network-runtime-storage")]
#[tokio::test]
#[ignore = "requires a dedicated native MySQL media Host database"]
async fn network_media_barrier_mysql() {
    let url = std::env::var("NOFY_TEST_RUNTIME_MEDIA_BARRIER_MYSQL_URL").unwrap();
    mailbox_media_barrier_contract(
        vec![31, 32, 33, 34],
        vec![41, 42, 43, 44],
        false,
        Some(&url),
    )
    .await;
}

async fn mailbox_media_barrier_contract(a: Vec<u8>, b: Vec<u8>, live: bool, network: Option<&str>) {
    use nofy_agent_runtime::{
        mailbox::{InputAddress, InputKind},
        media::MailboxMediaOrigin,
    };
    let a_wire = STANDARD.encode(&a);
    let b_wire = STANDARD.encode(&b);
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured = calls.clone();
    let effect_count = Arc::new(AtomicUsize::new(0));
    let count = effect_count.clone();
    let tool_entered = Arc::new(tokio::sync::Notify::new());
    let entered = tool_entered.clone();
    let tool_gate = Arc::new(tokio::sync::Notify::new());
    let gate = tool_gate.clone();
    let pause_count = Arc::new(AtomicUsize::new(0));
    let paused = pause_count.clone();
    let relay = serve(Router::new()
        .route("/v1/chat/completions", route_post(move |Json(body): Json<Value>| {
            let captured = captured.clone();
            async move {
                let index = {
                    let mut requests = captured.lock().unwrap();
                    let index = requests.len();
                    requests.push(body.clone());
                    index
                };
                if live {
                    let response = reqwest::Client::new()
                        .post("http://127.0.0.1:30000/v1/chat/completions")
                        .json(&body).send().await.unwrap();
                    let status = response.status();
                    let content_type = response.headers()["content-type"].clone();
                    let bytes = response.bytes().await.unwrap();
                    return (status, [(axum::http::header::CONTENT_TYPE, content_type)], bytes).into_response();
                }
                (if index == 0 {
                    Json(json!({"choices":[{"index":0,"message":{"role":"assistant","content":"","tool_calls":[{"id":"effect-call","type":"function","function":{"name":"effect","arguments":"{}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":5,"completion_tokens":1}}))
                } else {
                    Json(json!({"choices":[{"index":0,"message":{"role":"assistant","content":"Blue"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1}}))
                }).into_response()
            }
        }))
        .route("/service/effect", route_post(move || {
            let count=count.clone(); let entered=entered.clone(); let gate=gate.clone();
            async move {
                count.fetch_add(1,Ordering::SeqCst);
                entered.notify_one();
                gate.notified().await;
                Json(json!({"confirmed":true}))
            }
        }))
        .route("/service/before-model", route_post(move |Json(event): Json<Value>| {
            let paused=paused.clone();
            async move {
                if event["payload"]["request"]["messages"].to_string().contains("new picture") {
                    paused.fetch_add(1,Ordering::SeqCst);
                    Json(json!({"decision":"pause","reason":{"kind":"fixture_before_successor"}}))
                } else {
                    Json(json!({"decision":"continue"}))
                }
            }
        }))
    ).await;
    let dir = tempfile::tempdir().unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let host = selected_host(dir.path(), reads.clone(), network).await;
    let server = serve(host.router()).await;
    let mut doc = serde_json::to_value(document(&relay.url)).unwrap();
    let model = if live { "qwen4-35b-a3b" } else { "test-model" };
    doc["modules"][0]["config"]["models"] = json!([model]);
    doc["modules"][1]["config"]["model"] = json!(model);
    doc["modules"][2]["config"]["text"] = json!(
        "When the user requests the effect tool, call it exactly once before answering. After its result, obey the most recent user question, using the newest image rather than an earlier image. Reply only with the color, without calling the tool again."
    );
    doc["modules"][0]["config"]["allow_private_networks"] = json!(true);
    doc["modules"][3]["config"]["native_codec"] = json!("chat_completions_v1");
    doc["programs"]["chat"]["definition"]["settings"]["model"] =
        json!({"stream":false,"temperature":0,"max_output_tokens":256});
    doc["modules"].as_array_mut().unwrap().extend([
        json!({"reference":{"id":"service","version":"1"},"factory":"resource.http","config":{"base_url":format!("{}/service/",relay.url),"methods":["POST"]}}),
        json!({"reference":{"id":"effect","version":"1"},"factory":"tool.http_connected","config":{"contract":{"name":"effect"},"path":"effect","method":"POST"},"dependencies":{"connection":{"id":"service","version":"1"}}}),
        json!({"reference":{"id":"pause-tool","version":"1"},"factory":"tool.http_connected","config":{"contract":{"name":"pause_before_successor"},"path":"before-model","method":"POST"},"dependencies":{"connection":{"id":"service","version":"1"}}}),
        json!({"reference":{"id":"pause-handler","version":"1"},"factory":"hook.executor","config":{"tool":"pause_before_successor"},"dependencies":{"executor":{"id":"pause-tool","version":"1"}}}),
        json!({"reference":{"id":"pause-hook","version":"1"},"factory":"hook.subscription","config":{"event":"before_model","timeout_ms":30000},"dependencies":{"handler":{"id":"pause-handler","version":"1"}}}),
    ]);
    doc["programs"]["chat"]["definition"]["tool_packs"] = json!([{"id":"effect","version":"1"}]);
    doc["programs"]["chat"]["definition"]["hooks"] = json!([{"id":"pause-hook","version":"1"}]);
    let release = import_value(&server, doc).await;
    let first = host
        .stage_original_media(
            origin("barrier-root", "barrier-thread", 0),
            "image/png".into(),
            stream(&a),
            None,
        )
        .await
        .unwrap();
    let stop = CancellationToken::new();
    let token = stop.clone();
    let worker_host = host.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(token, 2).await.unwrap() });
    post(&server,"/api/v1/sessions/send",json!({"session_id":"barrier-session","run_id":"barrier-root","thread_id":"barrier-thread","system":"portable-assistant","release":release,"program":"chat","text":"Inspect the picture, call the effect tool once, then respond.","attachments":[InputPart::Media{reference:first}],"idempotency_key":"start"})).await;
    tokio::time::timeout(Duration::from_secs(10), tool_entered.notified())
        .await
        .unwrap();
    let next = host
        .stage_mailbox_media(
            MailboxMediaOrigin {
                address: InputAddress {
                    root_run_id: "barrier-root".into(),
                    run_id: "barrier-root".into(),
                    thread_id: "barrier-thread".into(),
                    agent: "assistant".into(),
                },
                input_id: "correction".into(),
                kind: InputKind::Interject,
                attachment_index: 0,
            },
            "image/png".into(),
            stream(&b),
            None,
        )
        .await
        .unwrap();
    let input = json!({"kind":"steer","text":"Use this new picture instead. Reply only with its color.","attachments":[InputPart::Media{reference:next.clone()}],"idempotency_key":"correction"});
    let path = "/api/v1/runs/barrier-root/inputs";
    let pending_receipt = post(&server, path, input.clone()).await;
    assert_eq!(pending_receipt["status"], "pending");
    assert_eq!(effect_count.load(Ordering::SeqCst), 1);
    assert_eq!(calls.lock().unwrap().len(), 1);
    assert_eq!(
        calls.lock().unwrap()[0]
            .to_string()
            .matches(&b_wire)
            .count(),
        0
    );
    tool_gate.notify_one();
    let paused = outcome(&server, "barrier-root").await;
    assert_eq!(paused["status"], "paused", "{}", run_diagnostics(&paused));
    assert_eq!(pause_count.load(Ordering::SeqCst), 1);
    assert_eq!(effect_count.load(Ordering::SeqCst), 1);
    assert_eq!(calls.lock().unwrap().len(), 1);
    let job = host
        .runtime_queries()
        .execution_job("barrier-root")
        .await
        .unwrap()
        .unwrap();
    let cp = host
        .runtime()
        .load(&job.submission.thread_key())
        .await
        .unwrap()
        .unwrap();
    assert!(cp.state.input_progress.unacknowledged.is_none());
    assert_eq!(
        cp.state
            .input_progress
            .delivered
            .get(&pending_receipt["sequence"].as_u64().unwrap())
            .unwrap(),
        pending_receipt["digest"].as_str().unwrap()
    );
    assert!(serde_json::to_string(&cp).unwrap().contains(next.id()));
    stop.cancel();
    worker.await.unwrap();
    stop_server(server).await;
    drop(host);

    // Reopen the same durable Host while paused after committed input but
    // before the successor physical request. A lost ACK reuses the exact ID.
    let host = selected_host(dir.path(), reads, network).await;
    let server = serve(host.router()).await;
    let delivered = post(&server, path, input).await;
    assert_eq!(delivered["status"], "delivered");
    assert_eq!(delivered["sequence"], pending_receipt["sequence"]);
    let stop = CancellationToken::new();
    let token = stop.clone();
    let worker_host = host.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(token, 2).await.unwrap() });
    let rec = recovery(&server, "barrier-root").await;
    let ticket = rec["reconciliation"]["hooks"]["targets"][0]["ticket"].clone();
    assert_eq!(ticket["kind"], "gate", "{rec}");
    control(&server,"barrier-root",json!({"action":"reconcile","reconcile_kind":"hook","idempotency_key":"resume-before-model","receipt":{"ticket":ticket,"resolution":{"kind":"decision","decision":{"decision":"continue"}}}})).await;
    let action = action_result(&server, "barrier-root", "resume-before-model").await;
    assert!(action["error"].is_null(), "{action}");
    let done = outcome(&server, "barrier-root").await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(
        done["outcome"]["output"]
            .as_str()
            .unwrap()
            .trim()
            .to_lowercase(),
        "blue"
    );
    assert_eq!(effect_count.load(Ordering::SeqCst), 1);
    assert_eq!(pause_count.load(Ordering::SeqCst), 1);
    {
        let requests = calls.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].to_string().matches(&a_wire).count(), 1);
        assert_eq!(requests[0].to_string().matches(&b_wire).count(), 0);
        assert_eq!(requests[1].to_string().matches(&b_wire).count(), 1);
        let messages = requests[1]["messages"].as_array().unwrap();
        let effect = messages
            .iter()
            .position(|m| m["role"] == "tool" && m["tool_call_id"].as_str().is_some())
            .unwrap();
        let correction = messages
            .iter()
            .position(|m| m["role"] == "user" && m.to_string().contains(&b_wire))
            .unwrap();
        assert!(effect < correction);
    }
    stop.cancel();
    worker.await.unwrap();
    stop_server(server).await;
}

#[tokio::test]
async fn mailbox_media_attached_child_isolates_exact_recipient() {
    child_media_contract(vec![51, 52, 53, 54], false, None).await;
}

#[tokio::test]
#[ignore = "explicit WSL Qwen4 local visual endpoint"]
async fn real_qwen_attached_child_mailbox_media() {
    let b = std::fs::read(std::env::var("NOFY_LIVE_MEDIA_B").unwrap()).unwrap();
    child_media_contract(b, true, None).await;
}

#[cfg(feature = "network-runtime-storage")]
#[tokio::test]
#[ignore = "requires a dedicated native PostgreSQL media Host database"]
async fn network_media_child_postgres() {
    let url = std::env::var("NOFY_TEST_RUNTIME_MEDIA_CHILD_POSTGRES_URL").unwrap();
    child_media_contract(vec![51, 52, 53, 54], false, Some(&url)).await;
}

#[cfg(feature = "network-runtime-storage")]
#[tokio::test]
#[ignore = "requires a dedicated native MySQL media Host database"]
async fn network_media_child_mysql() {
    let url = std::env::var("NOFY_TEST_RUNTIME_MEDIA_CHILD_MYSQL_URL").unwrap();
    child_media_contract(vec![51, 52, 53, 54], false, Some(&url)).await;
}

async fn child_media_contract(b: Vec<u8>, live: bool, network: Option<&str>) {
    use nofy_agent_runtime::{
        mailbox::{InputAddress, InputKind},
        media::MailboxMediaOrigin,
    };
    let wire = STANDARD.encode(&b);
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured = calls.clone();
    let first_entered = Arc::new(tokio::sync::Notify::new());
    let first_signal = first_entered.clone();
    let first_gate = Arc::new(tokio::sync::Notify::new());
    let gate = first_gate.clone();
    let second_entered = Arc::new(tokio::sync::Notify::new());
    let peer_signal = second_entered.clone();
    let second_gate = Arc::new(tokio::sync::Notify::new());
    let peer_gate = second_gate.clone();
    let relay=serve(Router::new().route("/v1/chat/completions",route_post(move |Json(body):Json<Value>|{
        let captured=captured.clone();let first_signal=first_signal.clone();let gate=gate.clone();let peer_signal=peer_signal.clone();let peer_gate=peer_gate.clone();
        async move {
            let index={let mut requests=captured.lock().unwrap();let index=requests.len();requests.push(body.clone());index};
            if index==0 {first_signal.notify_one();gate.notified().await;}
            if index==2 {peer_signal.notify_one();peer_gate.notified().await;}
            if live {
                let response=reqwest::Client::new().post("http://127.0.0.1:30000/v1/chat/completions").json(&body).send().await.unwrap();
                let status=response.status();let ty=response.headers()["content-type"].clone();let bytes=response.bytes().await.unwrap();
                return (status,[(axum::http::header::CONTENT_TYPE,ty)],bytes).into_response();
            }
            let answer=if index==1 {"Blue"}else{"Ready"};
            Json(json!({"choices":[{"index":0,"message":{"role":"assistant","content":answer},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1}})).into_response()
        }
    }))).await;
    let dir = tempfile::tempdir().unwrap();
    let host = selected_host(dir.path(), Arc::new(AtomicUsize::new(0)), network).await;
    let server = serve(host.router()).await;
    let model = if live { "qwen4-35b-a3b" } else { "test-model" };
    let mut doc = serde_json::to_value(document(&relay.url)).unwrap();
    doc["modules"][0]["config"]["models"] = json!([model]);
    doc["modules"][0]["config"]["allow_private_networks"] = json!(true);
    doc["modules"][1]["config"]["model"] = json!(model);
    doc["modules"][2]["config"]["text"] = json!(
        "Follow the most recent user message. If an image is supplied and the user asks its color, reply only with that color."
    );
    doc["modules"][3]["config"]["native_codec"] = json!("chat_completions_v1");
    let def = json!({"name":"visual-worker","model":{"id":"model","version":"1"},"prompt":{"id":"prompt","version":"1"},"settings":{"model":{"stream":false,"temperature":0,"max_output_tokens":256}}});
    doc["programs"] = json!({"execute":{"kind":"workflow","input":{},"document":{
        "host":{"name":"visual-workflow"},"entry":{"id":"main","version":"1"},
        "agents":[{"reference":{"id":"worker","version":"1"},"definition":def}],
        "workflows":[{"reference":{"id":"main","version":"1"},"input_schema":true,"output_schema":true,
            "nodes":[{"id":"first","input":{"from":"literal","value":"Reply only Ready until given a picture."},"action":{"kind":"agent","agent":{"id":"worker","version":"1"}}},
                     {"id":"peer","needs":["first"],"input":{"from":"literal","value":"Reply only Ready."},"action":{"kind":"agent","agent":{"id":"worker","version":"1"}}}],
            "output":{"from":"node","node":"first"}}]
    }}});
    let release = import_value(&server, doc).await;
    let stop = CancellationToken::new();
    let token = stop.clone();
    let worker_host = host.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(token, 2).await.unwrap() });
    post(&server,"/api/v1/runs",json!({"run_id":"child-media-root","thread_id":"child-media-thread","system":"portable-assistant","release":release,"program":"execute"})).await;
    tokio::time::timeout(Duration::from_secs(15), first_entered.notified())
        .await
        .unwrap();
    let children = host
        .runtime_queries()
        .children("child-media-root")
        .await
        .unwrap();
    let first = children
        .iter()
        .find(|child| child.agent_name == "visual-worker" && child.status == "running")
        .unwrap();
    let address = InputAddress {
        root_run_id: first.root_run_id.clone(),
        run_id: first.run_id.clone(),
        thread_id: first.thread_id.clone(),
        agent: first.agent_name.clone(),
    };
    let reference = host
        .stage_mailbox_media(
            MailboxMediaOrigin {
                address: address.clone(),
                input_id: "child-correction".into(),
                kind: InputKind::Interject,
                attachment_index: 0,
            },
            "image/png".into(),
            stream(&b),
            None,
        )
        .await
        .unwrap();
    let path = "/api/v1/runs/child-media-root/inputs";
    let input = json!({"kind":"steer","text":"What color is this new image? Reply only with its color.","attachments":[InputPart::Media{reference:reference.clone()}],"target_run_id":address.run_id,"idempotency_key":"child-correction"});
    let receipt = post(&server, path, input.clone()).await;
    assert_eq!(receipt["status"], "pending");
    assert_eq!(post(&server, path, input.clone()).await, receipt);
    first_gate.notify_one();
    tokio::time::timeout(Duration::from_secs(15), second_entered.notified())
        .await
        .unwrap();
    let children = host
        .runtime_queries()
        .children("child-media-root")
        .await
        .unwrap();
    let peer = children
        .iter()
        .find(|child| {
            child.agent_name == "visual-worker"
                && child.run_id != first.run_id
                && child.status == "running"
        })
        .unwrap();
    let foreign = json!({"kind":"steer","text":"Foreign source","attachments":[InputPart::Media{reference:reference.clone()}],"target_run_id":peer.run_id,"idempotency_key":"child-correction"});
    let (status, _) = request(&server, reqwest::Method::POST, path, ADMIN, foreign).await;
    assert!((400..600).contains(&status));
    {
        let requests = calls.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].to_string().matches(&wire).count(), 0);
        assert_eq!(requests[1].to_string().matches(&wire).count(), 1);
        assert_eq!(requests[2].to_string().matches(&wire).count(), 0);
    }
    second_gate.notify_one();
    let done = outcome(&server, "child-media-root").await;
    assert_eq!(done["status"], "completed", "{done}");
    let delivered = post(&server, path, input).await;
    assert_eq!(delivered["status"], "delivered");
    assert_eq!(delivered["sequence"], receipt["sequence"]);
    // Actual child output is part of the workflow result, not the parent's
    // ability to materialize the child's retained image.
    assert!(
        done["outcome"]["output"]
            .to_string()
            .to_lowercase()
            .contains("blue"),
        "{done}"
    );
    stop.cancel();
    worker.await.unwrap();
    stop_server(server).await;
}

#[derive(Clone)]
struct FixtureImageTool {
    image: Arc<Vec<u8>>,
    calls: Arc<AtomicUsize>,
    block_index: u64,
}
impl nofy_tool::runtime::Tool for FixtureImageTool {
    type Args = Value;
    type Output = Value;
    fn id(&self) -> nofy_tool::protocol::ToolId {
        nofy_tool::protocol::ToolId::new("capture_image").unwrap()
    }
    fn description(
        &self,
        _: &nofy_tool::runtime::ListToolsContext,
    ) -> nofy_tool::types::ToolDescription {
        nofy_tool::types::ToolDescription::new(
            "capture_image",
            "Capture one new image and return its original for visual inspection",
        )
    }
    async fn run(
        &self,
        ctx: nofy_tool::runtime::ToolCallContext,
        _: Value,
    ) -> Result<Value, nofy_tool::runtime::ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let reference = nofy_agent_runtime::media::stage_tool_media(
            &ctx,
            self.block_index,
            "image/png".into(),
            stream(&self.image),
            None,
        )
        .await
        .map_err(|err| nofy_tool::runtime::ToolError::custom("media", err.to_string()))?;
        Ok(json!({"content":[{"type":"media","reference":reference.descriptor()}]}))
    }
}
async fn tool_media_host(
    path: &std::path::Path,
    image: Arc<Vec<u8>>,
    calls: Arc<AtomicUsize>,
    network: Option<&str>,
    block_index: u64,
) -> KernelHost {
    use nofy_agent_runtime::{
        registry::{InstanceFactory, ModuleInstance},
        tools::{ToolCatalog, ToolEntry},
    };
    make_test_state_dir_private(path);
    let mut registry =
        native::registry(Arc::new(Credentials(Arc::new(AtomicUsize::new(0))))).unwrap();
    let mut tools = ToolCatalog::new();
    tools
        .insert(ToolEntry::typed(FixtureImageTool {
            image,
            calls,
            block_index,
        }))
        .unwrap();
    registry
        .register_factory(Arc::new(InstanceFactory::new(
            "test.media_tool",
            "1",
            ModuleInstance::ToolPack(tools),
        )))
        .unwrap();
    let builder = KernelHost::builder(path, auth()).with_registry(registry);
    #[cfg(feature = "network-runtime-storage")]
    let builder = match network {
        Some(url) => builder.with_network_runtime(url.to_owned()),
        None => builder,
    };
    #[cfg(not(feature = "network-runtime-storage"))]
    assert!(network.is_none());
    builder.build().await.unwrap()
}

#[tokio::test]
async fn tool_original_media_commit_reopen_and_inherit() {
    tool_original_media_contract(vec![61, 62, 63, 64], false, None).await;
}

#[tokio::test]
#[ignore = "explicit WSL Qwen4 local visual endpoint"]
async fn real_qwen_tool_original_media() {
    let b = std::fs::read(std::env::var("NOFY_LIVE_MEDIA_B").unwrap()).unwrap();
    tool_original_media_contract(b, true, None).await;
}

#[cfg(feature = "network-runtime-storage")]
#[tokio::test]
#[ignore = "requires a dedicated native PostgreSQL media Host database"]
async fn network_media_tool_postgres() {
    let url = std::env::var("NOFY_TEST_RUNTIME_MEDIA_TOOL_POSTGRES_URL").unwrap();
    tool_original_media_contract(vec![61, 62, 63, 64], false, Some(&url)).await;
}
#[cfg(feature = "network-runtime-storage")]
#[tokio::test]
#[ignore = "requires a dedicated native MySQL media Host database"]
async fn network_media_tool_mysql() {
    let url = std::env::var("NOFY_TEST_RUNTIME_MEDIA_TOOL_MYSQL_URL").unwrap();
    tool_original_media_contract(vec![61, 62, 63, 64], false, Some(&url)).await;
}

async fn tool_original_media_contract(b: Vec<u8>, live: bool, network: Option<&str>) {
    let encoded = STANDARD.encode(&b);
    let image = Arc::new(b);
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured = calls.clone();
    let pause_count = Arc::new(AtomicUsize::new(0));
    let paused = pause_count.clone();
    let relay=serve(Router::new()
        .route("/v1/chat/completions",route_post(move |Json(body):Json<Value>|{
            let captured=captured.clone();
            async move{
                let index={let mut requests=captured.lock().unwrap();let i=requests.len();requests.push(body.clone());i};
                if live {
                    let response=reqwest::Client::new().post("http://127.0.0.1:30000/v1/chat/completions").json(&body).send().await.unwrap();
                    let status=response.status();let ty=response.headers()["content-type"].clone();let bytes=response.bytes().await.unwrap();
                    return (status,[(axum::http::header::CONTENT_TYPE,ty)],bytes).into_response();
                }
                if index==0 {
                    Json(json!({"choices":[{"index":0,"message":{"role":"assistant","content":"","tool_calls":[{"id":"capture-call","type":"function","function":{"name":"capture_image","arguments":"{}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":5,"completion_tokens":1}})).into_response()
                }else {
                    Json(json!({"choices":[{"index":0,"message":{"role":"assistant","content":"Blue"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1}})).into_response()
                }
            }
        }))
        .route("/service/pause",route_post(move |Json(event):Json<Value>|{
            let paused=paused.clone();
            async move {
                let has_tool=event["payload"]["request"]["messages"].as_array().is_some_and(|m|m.iter().any(|m|m["role"]=="tool"));
                if has_tool && paused.fetch_add(1,Ordering::SeqCst)==0{
                    Json(json!({"decision":"pause","reason":{"kind":"fixture_tool_media_committed"}}))
                } else {Json(json!({"decision":"continue"}))}
            }
        }))
    ).await;
    let dir = tempfile::tempdir().unwrap();
    let host = tool_media_host(dir.path(), image.clone(), tool_calls.clone(), network, 0).await;
    let server = serve(host.router()).await;
    let model = if live { "qwen4-35b-a3b" } else { "test-model" };
    let mut doc = serde_json::to_value(document(&relay.url)).unwrap();
    doc["modules"][0]["config"]["models"] = json!([model]);
    doc["modules"][0]["config"]["allow_private_networks"] = json!(true);
    doc["modules"][1]["config"]["model"] = json!(model);
    doc["modules"][2]["config"]["text"] = json!(
        "If the user asks to capture an image, call capture_image exactly once. Inspect its returned image and answer only its color. For later questions use the most recent image already in history, do not capture again."
    );
    doc["modules"][3]["config"]["native_codec"] = json!("chat_completions_v1");
    doc["programs"]["chat"]["definition"]["settings"]["model"] =
        json!({"stream":false,"temperature":0,"max_output_tokens":256});
    doc["modules"].as_array_mut().unwrap().extend([
        json!({"reference":{"id":"capture","version":"1"},"factory":"test.media_tool","config":{}}),
        json!({"reference":{"id":"service","version":"1"},"factory":"resource.http","config":{"base_url":format!("{}/service/",relay.url),"methods":["POST"]}}),
        json!({"reference":{"id":"pause-tool","version":"1"},"factory":"tool.http_connected","config":{"contract":{"name":"pause_after_capture"},"path":"pause","method":"POST"},"dependencies":{"connection":{"id":"service","version":"1"}}}),
        json!({"reference":{"id":"pause-handler","version":"1"},"factory":"hook.executor","config":{"tool":"pause_after_capture"},"dependencies":{"executor":{"id":"pause-tool","version":"1"}}}),
        json!({"reference":{"id":"pause-hook","version":"1"},"factory":"hook.subscription","config":{"event":"before_model","timeout_ms":30000},"dependencies":{"handler":{"id":"pause-handler","version":"1"}}})
    ]);
    doc["programs"]["chat"]["definition"]["tool_packs"] = json!([{"id":"capture","version":"1"}]);
    doc["programs"]["chat"]["definition"]["hooks"] = json!([{"id":"pause-hook","version":"1"}]);
    let release = import_value(&server, doc).await;
    let stop = CancellationToken::new();
    let token = stop.clone();
    let worker_host = host.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(token, 2).await.unwrap() });
    post(&server,"/api/v1/sessions/send",json!({
        "session_id":"tool-media-session","run_id":"tool-media-root","thread_id":"tool-media-thread",
        "system":"portable-assistant","release":release,"program":"chat",
        "text":"Capture an image with your tool and tell me its color. Reply only with the color.",
        "attachments":[],"idempotency_key":"tool-media-start"
    })).await;
    let paused = outcome(&server, "tool-media-root").await;
    assert_eq!(paused["status"], "paused", "{}", run_diagnostics(&paused));
    assert_eq!(tool_calls.load(Ordering::SeqCst), 1);
    assert_eq!(calls.lock().unwrap().len(), 1);
    let job = host
        .runtime_queries()
        .execution_job("tool-media-root")
        .await
        .unwrap()
        .unwrap();
    let cp = host
        .runtime()
        .load(&job.submission.thread_key())
        .await
        .unwrap()
        .unwrap();
    let raw = serde_json::to_string(&cp).unwrap();
    assert!(!raw.contains(&encoded), "checkpoint retained raw bytes");
    assert!(raw.contains("\"type\":\"media\""), "missing typed original");
    stop.cancel();
    worker.await.unwrap();
    stop_server(server).await;
    drop(host);
    let host = tool_media_host(dir.path(), image, tool_calls.clone(), network, 0).await;
    let server = serve(host.router()).await;
    let stop = CancellationToken::new();
    let token = stop.clone();
    let worker_host = host.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(token, 2).await.unwrap() });
    let rec = recovery(&server, "tool-media-root").await;
    let ticket = rec["reconciliation"]["hooks"]["targets"][0]["ticket"].clone();
    assert_eq!(ticket["kind"], "gate", "{rec}");
    control(&server,"tool-media-root",json!({"action":"reconcile","reconcile_kind":"hook","idempotency_key":"resume-media-tool","receipt":{"ticket":ticket,"resolution":{"kind":"decision","decision":{"decision":"continue"}}}})).await;
    let action = action_result(&server, "tool-media-root", "resume-media-tool").await;
    assert!(action["error"].is_null(), "{action}");
    let done = outcome(&server, "tool-media-root").await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(
        done["outcome"]["output"]
            .as_str()
            .unwrap()
            .trim()
            .to_lowercase(),
        "blue"
    );
    let fork=post(&server,"/api/v1/sessions/branch",json!({"source_session_id":"tool-media-session","source_run_id":"tool-media-root","session_id":"tool-media-fork-session","run_id":"tool-media-fork","thread_id":"tool-media-fork-thread","text":"What color was the original captured image? Reply only with the color.","idempotency_key":"tool-media-fork"})).await;
    assert_eq!(fork["phase"], "applied", "{fork}");
    let done = outcome(&server, "tool-media-fork").await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(
        done["outcome"]["output"]
            .as_str()
            .unwrap()
            .trim()
            .to_lowercase(),
        "blue"
    );
    assert_eq!(tool_calls.load(Ordering::SeqCst), 1);
    {
        let requests = calls.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].to_string().matches(&encoded).count(), 0);
        assert_eq!(requests[1].to_string().matches(&encoded).count(), 1);
        assert_eq!(requests[2].to_string().matches(&encoded).count(), 1);
    }
    stop.cancel();
    worker.await.unwrap();
    stop_server(server).await;
}

#[tokio::test]
async fn tool_media_wrong_output_slot_cannot_publish_or_reach_model() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let service=serve(Router::new().route("/v1/chat/completions",route_post(move||{
        let seen=seen.clone();
        async move {
            seen.fetch_add(1,Ordering::SeqCst);
            Json(json!({"choices":[{"index":0,"message":{"role":"assistant","content":"","tool_calls":[{"id":"capture-call","type":"function","function":{"name":"capture_image","arguments":"{}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":5,"completion_tokens":1}}))
        }
    }))).await;
    let dir = tempfile::tempdir().unwrap();
    let effects = Arc::new(AtomicUsize::new(0));
    let host = tool_media_host(
        dir.path(),
        Arc::new(vec![91, 92, 93]),
        effects.clone(),
        None,
        1,
    )
    .await;
    let server = serve(host.router()).await;
    let mut doc = serde_json::to_value(document(&service.url)).unwrap();
    doc["modules"][0]["config"]["allow_private_networks"] = json!(true);
    doc["modules"][3]["config"]["native_codec"] = json!("chat_completions_v1");
    doc["programs"]["chat"]["definition"]["settings"]["model"] =
        json!({"stream":false,"temperature":0,"max_output_tokens":256});
    doc["modules"].as_array_mut().unwrap().push(
        json!({"reference":{"id":"capture","version":"1"},"factory":"test.media_tool","config":{}}),
    );
    doc["programs"]["chat"]["definition"]["tool_packs"] = json!([{"id":"capture","version":"1"}]);
    let release = import_value(&server, doc).await;
    let stop = CancellationToken::new();
    let token = stop.clone();
    let worker_host = host.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(token, 2).await.unwrap() });
    post(&server,"/api/v1/runs",json!({"run_id":"bad-tool-media","thread_id":"bad-tool-media-thread","system":"portable-assistant","release":release,"program":"chat","text":"Capture the image","attachments":[]})).await;
    let done = outcome(&server, "bad-tool-media").await;
    assert_ne!(done["status"], "completed", "{done}");
    assert!(
        run_diagnostics(&done)
            .to_string()
            .contains("media source or reference does not match admitted source"),
        "{done}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(effects.load(Ordering::SeqCst), 1);
    // The native checkpoint transaction failed; the original stays verified
    // (pinned), but it is not a published source or a model-visible result.
    let db = rusqlite::Connection::open(host.store().unwrap().path().unwrap()).unwrap();
    let payload: String = db
        .query_row(
            "SELECT payload FROM agent_runtime_media_objects",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let record: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(record["state"]["state"], "verified", "{record}");
    assert!(record.get("tool_acceptance").is_none());
    assert_eq!(
        db.query_row(
            "SELECT COUNT(*) FROM agent_runtime_media_reads",
            [],
            |row| row.get::<_, u64>(0)
        )
        .unwrap(),
        0
    );
    stop.cancel();
    worker.await.unwrap();
    stop_server(server).await;
}

#[derive(Default)]
struct ProbeBytes(Vec<u8>);
#[async_trait::async_trait]
impl nofy_agent_runtime::media::MediaRangeSink for ProbeBytes {
    async fn write_chunk(&mut self, chunk: &[u8]) -> Result<(), Error> {
        self.0.extend_from_slice(chunk);
        Ok(())
    }
}

#[derive(Clone)]
struct FixtureRangeProbe {
    refs: Arc<Mutex<Option<[nofy_agent_runtime::media::MediaReference; 2]>>>,
    observed: Arc<AtomicUsize>,
}
impl nofy_tool::runtime::Tool for FixtureRangeProbe {
    type Args = Value;
    type Output = Value;
    fn id(&self) -> nofy_tool::protocol::ToolId {
        nofy_tool::protocol::ToolId::new("probe_range").unwrap()
    }
    fn description(
        &self,
        _: &nofy_tool::runtime::ListToolsContext,
    ) -> nofy_tool::types::ToolDescription {
        nofy_tool::types::ToolDescription::new("probe_range", "Inspect an exact media byte range")
    }
    async fn run(
        &self,
        ctx: nofy_tool::runtime::ToolCallContext,
        _: Value,
    ) -> Result<Value, nofy_tool::runtime::ToolError> {
        let [visible, foreign] = self.refs.lock().unwrap().clone().unwrap();
        let context = ctx.get::<nofy_agent_runtime::RunContext>().unwrap();
        let mut sink = ProbeBytes::default();
        assert!(
            nofy_agent_runtime::media::read_original_media_range_to(
                &context,
                &foreign,
                2..5,
                &mut sink
            )
            .await
            .is_err()
        );
        assert!(sink.0.is_empty());
        let observation = nofy_agent_runtime::media::read_original_media_range_to(
            &context,
            &visible,
            2..5,
            &mut sink,
        )
        .await
        .map_err(|err| nofy_tool::runtime::ToolError::custom("range", err.to_string()))?;
        assert_eq!(sink.0, [30, 40, 50]);
        assert_eq!(observation.bytes_read, 3);
        self.observed.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"range_sha256":observation.sha256, "verified":true}))
    }
}

#[tokio::test]
async fn native_tool_range_reads_only_its_exact_admitted_original() {
    use nofy_agent_runtime::{
        registry::{InstanceFactory, ModuleInstance},
        tools::{ToolCatalog, ToolEntry},
    };
    let observed = Arc::new(AtomicUsize::new(0));
    let refs = Arc::new(Mutex::new(None));
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let relay = serve(Router::new().route(
        "/v1/chat/completions",
        route_post(move |Json(_): Json<Value>| {
            let seen = seen.clone();
            async move {
                let index = seen.fetch_add(1, Ordering::SeqCst);
                if index.is_multiple_of(2) {
                    Json(json!({"choices":[{"index":0,"message":{"role":"assistant","content":"","tool_calls":[{"id":format!("range-call-{index}"),"type":"function","function":{"name":"probe_range","arguments":"{}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":5,"completion_tokens":1}}))
                } else {
                    Json(json!({"choices":[{"index":0,"message":{"role":"assistant","content":"verified"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1}}))
                }
            }
        }),
    )).await;
    let dir = tempfile::tempdir().unwrap();
    make_test_state_dir_private(dir.path());
    let make_host = || async {
        let mut registry =
            native::registry(Arc::new(Credentials(Arc::new(AtomicUsize::new(0))))).unwrap();
        let mut tools = ToolCatalog::new();
        tools
            .insert(ToolEntry::typed(FixtureRangeProbe {
                refs: refs.clone(),
                observed: observed.clone(),
            }))
            .unwrap();
        registry
            .register_factory(Arc::new(InstanceFactory::new(
                "test.media_probe",
                "1",
                ModuleInstance::ToolPack(tools),
            )))
            .unwrap();
        KernelHost::builder(dir.path(), auth())
            .with_registry(registry)
            .build()
            .await
            .unwrap()
    };
    let host = make_host().await;
    let server = serve(host.router()).await;
    let mut doc = serde_json::to_value(document(&relay.url)).unwrap();
    doc["modules"][0]["config"]["allow_private_networks"] = json!(true);
    doc["modules"][3]["config"]["native_codec"] = json!("chat_completions_v1");
    doc["programs"]["chat"]["definition"]["settings"]["model"] =
        json!({"stream":false,"temperature":0,"max_output_tokens":256});
    doc["modules"].as_array_mut().unwrap().push(
        json!({"reference":{"id":"probe","version":"1"},"factory":"test.media_probe","config":{}}),
    );
    doc["programs"]["chat"]["definition"]["tool_packs"] = json!([{"id":"probe","version":"1"}]);
    let release = import_value(&server, doc).await;
    let bytes = [10, 20, 30, 40, 50, 60];
    let original = host
        .stage_original_media(
            origin("range-root", "range-thread", 0),
            "image/png".into(),
            stream(&bytes),
            None,
        )
        .await
        .unwrap();
    let foreign = host
        .stage_original_media(
            origin("range-foreign", "foreign-thread", 0),
            "image/png".into(),
            stream(&bytes),
            None,
        )
        .await
        .unwrap();
    assert_eq!(original.sha256(), foreign.sha256());
    *refs.lock().unwrap() = Some([original.clone(), foreign]);
    let stop = CancellationToken::new();
    let token = stop.clone();
    let worker_host = host.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(token, 2).await.unwrap() });
    post(
        &server,
        "/api/v1/sessions/send",
        json!({
            "session_id":"range-session","run_id":"range-root","thread_id":"range-thread",
            "system":"portable-assistant","release":release,"program":"chat",
            "text":"probe the original","attachments":[InputPart::Media {reference:original}],
            "idempotency_key":"range-first"
        }),
    )
    .await;
    let done = outcome(&server, "range-root").await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(observed.load(Ordering::SeqCst), 1);
    stop.cancel();
    worker.await.unwrap();
    stop_server(server).await;
    drop(host);

    let host = make_host().await;
    let server = serve(host.router()).await;
    let stop = CancellationToken::new();
    let token = stop.clone();
    let worker_host = host.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(token, 2).await.unwrap() });
    let fork = post(
        &server,
        "/api/v1/sessions/branch",
        json!({
            "source_session_id":"range-session","source_run_id":"range-root",
            "session_id":"range-fork-session","run_id":"range-fork","thread_id":"range-fork-thread",
            "text":"probe retained original","idempotency_key":"range-fork"
        }),
    )
    .await;
    assert_eq!(fork["phase"], "applied", "{fork}");
    let done = outcome(&server, "range-fork").await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(observed.load(Ordering::SeqCst), 2);
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    stop.cancel();
    worker.await.unwrap();
    stop_server(server).await;
}

#[path = "media_ingress/view.rs"]
mod view;

#[tokio::test]
async fn image_view_provenance_survives_native_checkpoint_and_fork() {
    view::contract(false, None).await;
}
#[cfg(feature = "network-runtime-storage")]
#[tokio::test]
#[ignore = "requires a dedicated native PostgreSQL media-view Host database"]
async fn network_media_view_postgres() {
    let url = std::env::var("NOFY_TEST_RUNTIME_MEDIA_VIEW_POSTGRES_URL").unwrap();
    view::contract(false, Some(&url)).await;
}
#[cfg(feature = "network-runtime-storage")]
#[tokio::test]
#[ignore = "requires a dedicated native MySQL media-view Host database"]
async fn network_media_view_mysql() {
    let url = std::env::var("NOFY_TEST_RUNTIME_MEDIA_VIEW_MYSQL_URL").unwrap();
    view::contract(false, Some(&url)).await;
}
#[tokio::test]
#[ignore = "explicit WSL Qwen4 local visual endpoint"]
async fn real_qwen_derived_image_view_and_original() {
    view::contract(true, None).await;
}

#[path = "media_ingress/navigation.rs"]
mod navigation;
#[tokio::test]
async fn media_navigation_preserves_oversize_original_and_delivers_region() {
    navigation::contract(false, None).await;
}
#[cfg(feature = "network-runtime-storage")]
#[tokio::test]
#[ignore = "requires dedicated native PostgreSQL media navigation Host database"]
async fn network_media_navigation_postgres() {
    let url = std::env::var("NOFY_TEST_RUNTIME_MEDIA_NAV_POSTGRES_URL").unwrap();
    navigation::contract(false, Some(&url)).await;
}
#[cfg(feature = "network-runtime-storage")]
#[tokio::test]
#[ignore = "requires dedicated native MySQL media navigation Host database"]
async fn network_media_navigation_mysql() {
    let url = std::env::var("NOFY_TEST_RUNTIME_MEDIA_NAV_MYSQL_URL").unwrap();
    navigation::contract(false, Some(&url)).await;
}
#[tokio::test]
#[ignore = "explicit WSL Qwen4 local visual endpoint"]
async fn real_qwen_media_navigation_oversize_original() {
    navigation::contract(true, None).await;
}

#[tokio::test]
async fn media_navigation_selects_declared_full_route_and_recalls_exact_reference() {
    navigation::route_contract(true, false).await;
}
#[tokio::test]
async fn media_navigation_text_only_route_marks_unobserved_without_read() {
    navigation::route_contract(false, false).await;
}
#[tokio::test]
#[ignore = "explicit WSL Qwen4 local endpoint with declared text-only route"]
async fn real_qwen_media_navigation_text_only_route() {
    navigation::route_contract(false, true).await;
}

#[tokio::test]
async fn media_navigation_mailbox_accepts_typed_refs_on_text_only_route() {
    navigation::mailbox_contract().await;
}

#[path = "media_ingress/peer.rs"]
mod peer;

#[tokio::test]
async fn peer_media_child_original_survives_root_and_fork() {
    peer::contract(false, None).await;
}

#[tokio::test]
#[ignore = "explicit WSL Qwen4 local visual endpoint"]
async fn real_qwen_peer_media_child_original_survives_root_and_fork() {
    peer::contract(true, None).await;
}
#[tokio::test]
#[ignore = "explicit WSL Qwen4 local visual endpoint, all model calls real"]
async fn real_qwen_peer_media_full_model_agent_loop() {
    peer::contract_with_mode(true, true, None).await;
}
#[cfg(feature = "network-runtime-storage")]
#[tokio::test]
#[ignore = "requires dedicated native PostgreSQL peer media Host database"]
async fn network_media_peer_postgres() {
    peer::contract(
        false,
        Some(&std::env::var("NOFY_TEST_RUNTIME_MEDIA_PEER_POSTGRES_URL").unwrap()),
    )
    .await;
}
#[cfg(feature = "network-runtime-storage")]
#[tokio::test]
#[ignore = "requires dedicated native MySQL peer media Host database"]
async fn network_media_peer_mysql() {
    peer::contract(
        false,
        Some(&std::env::var("NOFY_TEST_RUNTIME_MEDIA_PEER_MYSQL_URL").unwrap()),
    )
    .await;
}

#[tokio::test]
async fn normal_dialog_media_not_limited_by_compact_or_control_budget() {
    navigation::lossless_normal_wire(false, true).await;
    navigation::lossless_normal_wire(false, false).await;
}
#[tokio::test]
#[ignore = "explicit local Qwen4 visual endpoint"]
async fn real_qwen_normal_dialog_media_not_limited_by_compact_or_control_budget() {
    navigation::lossless_normal_wire(true, true).await;
    navigation::lossless_normal_wire(true, false).await;
}

#[path = "media_ingress/c11_chart.rs"]
mod c11_chart;
