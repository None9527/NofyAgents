//! Real public chart continuity diagnostic. Native source staging, no resize.
use super::*;

const SOURCE_SHA: &str = "78c9ef3ffc8d93ae87941852425aa6d75f3ac74488728460b978a4fb96f5e4dc";

async fn wait_chart(server: &Serving, run: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(300), async {
        loop {
            let (code, value) = request(
                server,
                reqwest::Method::GET,
                &format!("/api/v1/runs/{run}?view=result"),
                ADMIN,
                Value::Null,
            )
            .await;
            assert_eq!(code, 200, "{value}");
            if matches!(
                value["status"].as_str(),
                Some("completed" | "failed" | "paused" | "cancelled" | "abandoned")
            ) {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("observer deadline; no invented terminal status")
}

#[tokio::test]
#[ignore = "explicit local Qwen4 real public original image; two independent chart goals"]
async fn c11_public_chart_reopens_exact_original() {
    let image = std::fs::read(std::env::var("NOFY_C11_CHART_JPEG").unwrap()).unwrap();
    assert_eq!(format!("{:x}", sha2::Sha256::digest(&image)), SOURCE_SHA);
    let encoded = STANDARD.encode(&image);
    let expected_encoded = encoded.clone();
    let observations = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured = observations.clone();
    let relay = serve(Router::new().route(
        "/v1/chat/completions",
        route_post(move |Json(body): Json<Value>| {
            let captured = captured.clone();
            let expected_encoded = expected_encoded.clone();
            async move {
                let started = std::time::Instant::now();
                let wire = serde_json::to_string(&body).unwrap();
                let original_count = wire.matches(&expected_encoded).count();
                let response = reqwest::Client::new()
                    .post("http://127.0.0.1:30000/v1/chat/completions")
                    .timeout(Duration::from_secs(270))
                    .json(&body)
                    .send()
                    .await
                    .unwrap();
                let status = response.status();
                let content_type = response.headers()["content-type"].clone();
                let bytes = response.bytes().await.unwrap();
                let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                captured.lock().unwrap().push(json!({
                    "original_count":original_count,"request_bytes":wire.len(),
                    "request_digest":format!("{:x}",sha2::Sha256::digest(wire.as_bytes())),
                    "http":status.as_u16(),"usage":value.get("usage"),
                    "provider_ms":started.elapsed().as_millis() as u64
                }));
                (
                    status,
                    [(axum::http::header::CONTENT_TYPE, content_type)],
                    bytes,
                )
                    .into_response()
            }
        }),
    ))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let primary = selected_host(dir.path(), reads.clone(), None).await;
    let server = serve(primary.router()).await;
    let mut doc = serde_json::to_value(document(&relay.url)).unwrap();
    doc["modules"][0]["config"]["models"] = json!(["qwen4-35b-a3b"]);
    doc["modules"][0]["config"]["allow_private_networks"] = json!(true);
    doc["modules"][1]["config"]["model"] = json!("qwen4-35b-a3b");
    doc["modules"][2]["config"]["text"] = json!(
        "Read the labels in the actual source image carefully. Return only the requested JSON, using integer tenths to avoid rounding."
    );
    doc["modules"][3]["config"]["native_codec"] = json!("chat_completions_v1");
    doc["programs"]["chat"]["definition"]["settings"]["model"] =
        json!({"stream":false,"temperature":0,"max_output_tokens":16384});
    let release = import_value(&server, doc).await;
    let reference = primary
        .stage_original_media(
            origin("c11-chart-one", "c11-chart-thread", 0),
            "image/jpeg".into(),
            stream(&image),
            None,
        )
        .await
        .unwrap();
    assert_eq!(reference.byte_len(), image.len() as u64);
    assert_eq!(reference.sha256(), SOURCE_SHA);

    let cases = [
        (
            "c11-chart-one",
            "Read the gold Ours bar for each benchmark from the original chart. Return exactly a JSON object with six keys HotpotQA, DROP, HumanEval, MBPP, GSM8K, Math; each value is the printed performance score multiplied by ten as an integer (for example 12.3 becomes 123), no other keys or markdown.",
            json!({"HotpotQA":735,"DROP":806,"HumanEval":947,"MBPP":834,"GSM8K":935,"Math":562}),
        ),
        (
            "c11-chart-two",
            "New goal: read the original previous chart, not just your earlier answer. For HumanEval, MBPP and Math individually, identify the highest NON-Ours baseline (include ties). Return only a JSON object keyed HumanEval, MBPP, Math. Each value has baseline_score_tenths (integer printed score times ten), baseline_methods (lexically sorted exact legend strings, all ties), and ours_minus_baseline_tenths (integer difference in tenths). No other keys or Markdown.",
            json!({
               "HumanEval":{"baseline_score_tenths":916,"baseline_methods":["CoT SC","MedPrompt"],"ours_minus_baseline_tenths":31},
               "MBPP":{"baseline_score_tenths":736,"baseline_methods":["CoT SC","MedPrompt","MultiPersona"],"ours_minus_baseline_tenths":98},
               "Math":{"baseline_score_tenths":508,"baseline_methods":["MultiPersona"],"ours_minus_baseline_tenths":54}
            }),
        ),
    ];
    let mut results = Vec::new();
    let mut host = primary;
    let mut http = server;
    for (index, (run, prompt, expected)) in cases.into_iter().enumerate() {
        let stop = CancellationToken::new();
        let token = stop.clone();
        let worker_host = host.clone();
        let worker = tokio::spawn(async move { worker_host.run_worker(token, 2).await.unwrap() });
        let attachments = if index == 0 {
            json!([InputPart::Media {
                reference: reference.clone()
            }])
        } else {
            json!([])
        };
        let started = std::time::Instant::now();
        let sent = post(
            &http,
            "/api/v1/sessions/send",
            json!({
                "session_id":"c11-chart-session","run_id":run,"thread_id":"c11-chart-thread",
                "system":"portable-assistant","release":release,"program":"chat",
                "text":prompt,"attachments":attachments,"idempotency_key":run
            }),
        )
        .await;
        let outcome = wait_chart(&http, run).await;
        let output = outcome["outcome"]["output"].as_str().unwrap_or("");
        let parsed = serde_json::from_str::<Value>(output.trim()).ok();
        let record = host
            .runtime_queries()
            .execution_job(run)
            .await
            .unwrap()
            .unwrap();
        let checkpoint = host
            .runtime()
            .load(&record.submission.thread_key())
            .await
            .unwrap()
            .unwrap();
        let serialized = serde_json::to_string(&checkpoint).unwrap();
        let result = json!({
            "run":run,"session_id":sent["session_id"],"status":outcome["status"],
            "wall_ms":started.elapsed().as_millis() as u64,
            "raw_output":output,"parsed":parsed,"expected":expected,
            "artifact_passed":parsed.as_ref()==Some(&expected),
            "original_ref_preserved":serialized.contains(reference.id()),
            "base64_in_checkpoint":serialized.contains(&encoded)
        });
        println!("c11_chart {}", result);
        results.push(result);
        stop.cancel();
        worker.await.unwrap();
        stop_server(http).await;
        drop(host);
        if index == 0 {
            host = selected_host(dir.path(), reads.clone(), None).await;
            http = serve(host.router()).await;
        } else {
            break;
        }
    }
    let observations = observations.lock().unwrap();
    println!("c11_chart_provider {}", json!(*observations));
    assert_eq!(
        observations.len(),
        2,
        "one actual provider request per simple chart goal"
    );
    assert!(
        observations
            .iter()
            .all(|x| x["original_count"] == 1 && x["http"] == 200 && x["usage"].is_object())
    );
    assert!(results.iter().all(|x| x["status"] == "completed"
        && x["artifact_passed"] == true
        && x["original_ref_preserved"] == true
        && x["base64_in_checkpoint"] == false));
    assert_eq!(results[0]["session_id"], results[1]["session_id"]);
}
