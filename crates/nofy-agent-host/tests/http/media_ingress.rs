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
                let content = if body.to_string().contains("right half") { "Blue" } else { "Red" };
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
    stop.cancel();
    worker.await.unwrap();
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
