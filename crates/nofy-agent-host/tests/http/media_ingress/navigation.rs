//! A real oversized original can be retained without blocking the Agent from
//! selecting a lossless smaller region. Native wire/receipt assertions are
//! independent of a scripted or real provider's answer.
use super::*;
use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
use nofy_agent_runtime::Message;

const WIDTH: u32 = 1536;
const HEIGHT: u32 = 1024;
const DECLARED_PROVIDER_TEST_CAP: usize = 2 * 1024 * 1024;

fn large_image() -> (RgbImage, Vec<u8>) {
    let mut noise = 0x7f4a7c15u32;
    let pixel = RgbImage::from_fn(WIDTH, HEIGHT, |x, _| {
        if x >= WIDTH / 2 {
            Rgb([0, 0, 255])
        } else {
            noise ^= noise << 13;
            noise ^= noise >> 17;
            noise ^= noise << 5;
            let b = noise.to_le_bytes();
            Rgb([b[0], b[1], b[2]])
        }
    });
    let mut out = std::io::Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(pixel.clone())
        .write_to(&mut out, ImageFormat::Png)
        .unwrap();
    (pixel, out.into_inner())
}

pub(super) async fn navigation_outcome(server: &Serving, id: &str) -> Value {
    let mut last = Value::Null;
    tokio::time::timeout(Duration::from_secs(90), async {
        loop {
            let (status, value) = request(
                server,
                reqwest::Method::GET,
                &format!("/api/v1/runs/{id}?view=result"),
                ADMIN,
                Value::Null,
            )
            .await;
            assert_eq!(status, 200, "{value}");
            if value["status"] != "running" && !value["status"].is_null() {
                return value;
            }
            last = value;
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("navigation timeout {id}: {last}"))
}

fn tool_answer(name: &str, id: &str, args: Value) -> Value {
    json!({"choices":[{"index":0,"message":{"role":"assistant","content":"",
        "tool_calls":[{"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}}]},
        "finish_reason":"tool_calls"}],"usage":{"prompt_tokens":5,"completion_tokens":1}})
}
fn bind_journal(doc: &mut Value) {
    doc["modules"][0]["factory"] = json!("resource.model_connection_v2");
    doc["modules"].as_array_mut().unwrap().push(json!({"reference":{"id":"journal","version":"1"},"factory":"binding.model_journal","config":{}}));
    doc["programs"]["chat"]["definition"]["bindings"] = json!([{"id":"journal","version":"1"}]);
}

fn assert_journal(host: &KernelHost, run_id: &str, calls: usize, input: u64, output: u64) {
    let db = rusqlite::Connection::open(host.store().unwrap().path().unwrap()).unwrap();
    let mut statement = db
        .prepare("SELECT payload FROM agent_runtime_checkpoints")
        .unwrap();
    let rows = statement.query_map([], |r| r.get::<_, String>(0)).unwrap();
    let mut count = 0;
    let (mut i, mut o) = (0u64, 0u64);
    for row in rows {
        let value: Value = serde_json::from_str(&row.unwrap()).unwrap();
        let data = &value["state"]["data"];
        if data["ticket"]["request"]["run_id"] != run_id {
            continue;
        }
        if let Some(receipts) = data["requests"].as_array() {
            assert_eq!(
                data["closed"], true,
                "native journal must close each attempt"
            );
            for receipt in receipts {
                assert_eq!(receipt["observation"]["kind"], "usage");
                i += receipt["observation"]["input_tokens"].as_u64().unwrap();
                o += receipt["observation"]["output_tokens"].as_u64().unwrap();
                count += 1;
            }
        }
    }
    assert_eq!(count, calls, "exact settled physical attempts for {run_id}");
    assert_eq!(
        (i, o),
        (input, output),
        "native usage matches logical charged input/output"
    );
}

fn answer(text: &str) -> Value {
    json!({"choices":[{"index":0,"message":{"role":"assistant","content":text},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":5,"completion_tokens":1}})
}

pub(super) async fn contract(live: bool, network: Option<&str>) {
    let (pixels, image) = large_image();
    assert!(image.len().div_ceil(3) * 4 > DECLARED_PROVIDER_TEST_CAP);
    let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
    let db_path = Arc::new(Mutex::new(None::<std::path::PathBuf>));
    let read_counts = Arc::new(Mutex::new(Vec::<u64>::new()));
    let relay = serve(Router::new().route(
        "/v1/chat/completions",
        route_post({
            let captured = captured.clone();
            let db_path = db_path.clone();
            let read_counts = read_counts.clone();
            move |Json(body): Json<Value>| {
                let captured = captured.clone();
                let db_path = db_path.clone();
                let read_counts = read_counts.clone();
                async move {
                    let index = {
                        let mut requests = captured.lock().unwrap();
                        let i = requests.len();
                        requests.push(body.clone());
                        i
                    };
                    if let Some(path) = db_path.lock().unwrap().as_ref() {
                        let db = rusqlite::Connection::open(path).unwrap();
                        let n = db
                            .query_row(
                                "SELECT COUNT(*) FROM agent_runtime_media_reads",
                                [],
                                |row| row.get::<_, u64>(0),
                            )
                            .unwrap();
                        read_counts.lock().unwrap().push(n);
                    }
                    if live {
                        let response = reqwest::Client::new()
                            .post("http://127.0.0.1:30000/v1/chat/completions")
                            .json(&body)
                            .send()
                            .await
                            .unwrap();
                        let status = response.status();
                        let ty = response.headers()["content-type"].clone();
                        let bytes = response.bytes().await.unwrap();
                        return (status, [(axum::http::header::CONTENT_TYPE, ty)], bytes)
                            .into_response();
                    }
                    Json(match index {
                        0 => tool_answer("media_image_info", "geometry", json!({})),
                        1 => tool_answer(
                            "media_image_region",
                            "region",
                            json!({"x":WIDTH-128,"y":0,"width":128,"height":128}),
                        ),
                        _ => answer("Blue"),
                    })
                    .into_response()
                }
            }
        }),
    ))
    .await;

    let dir = tempfile::tempdir().unwrap();
    let credential_reads = Arc::new(AtomicUsize::new(0));
    let host = selected_host(dir.path(), credential_reads.clone(), network).await;
    if network.is_none() {
        *db_path.lock().unwrap() = Some(host.store().unwrap().path().unwrap().to_path_buf());
    }
    let server = serve(host.router()).await;
    let mut doc = serde_json::to_value(document(&relay.url)).unwrap();
    let model = if live { "qwen4-35b-a3b" } else { "test-model" };
    doc["modules"][0]["config"]["models"] = json!([model]);
    doc["modules"][0]["config"]["allow_private_networks"] = json!(true);
    doc["modules"][1]["config"]["model"] = json!(model);
    doc["modules"][2]["config"]["text"] = json!(
        "You may receive explicitly unobserved original media because a route has a real wire limit. You cannot infer pixels from metadata. For the original, obtain trusted dimensions with media_image_info when necessary, then select a small useful region on the far right using media_image_region. Inspect its actual pixels. Answer only the color. For subsequent questions use the retained image view and do not crop again."
    );
    doc["modules"][3]["config"]["native_codec"] = json!("chat_completions_v1");
    doc["modules"][3]["config"]["media_navigation"] = json!(true);
    doc["modules"][3]["config"]["limits"]["max_wire_input_bytes"] =
        json!(DECLARED_PROVIDER_TEST_CAP);
    doc["programs"]["chat"]["definition"]["settings"]["model"] =
        json!({"stream":false,"temperature":0,"max_output_tokens":512});
    doc["modules"].as_array_mut().unwrap().push(json!({"reference":{"id":"view","version":"1"},"factory":"tool.media_image_region","config":{"geometry":true}}));
    doc["modules"].as_array_mut().unwrap().push(json!({"reference":{"id":"evidence","version":"1"},"factory":"tool.context_evidence","config":{"discover_scopes":true,"media_evidence":true,"retained_media_evidence":true}}));
    doc["programs"]["chat"]["definition"]["tool_packs"] =
        json!([{"id":"view","version":"1"},{"id":"evidence","version":"1"}]);
    bind_journal(&mut doc);
    let release = import_value(&server, doc).await;
    let source = host
        .stage_original_media(
            origin("nav-root", "nav-thread", 0),
            "image/png".into(),
            Box::pin(futures::stream::iter(
                image
                    .chunks(64 * 1024)
                    .map(|p| Ok(p.to_vec()))
                    .collect::<Vec<_>>(),
            )),
            None,
        )
        .await
        .unwrap();
    let stop = CancellationToken::new();
    let token = stop.clone();
    let worker_host = host.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(token, 2).await.unwrap() });
    let started = std::time::Instant::now();
    post(&server,"/api/v1/sessions/send",json!({
        "session_id":"nav-session","run_id":"nav-root","thread_id":"nav-thread",
        "system":"portable-assistant","release":release,"program":"chat",
        "text":"What is the solid color in the far-right area of the supplied original? If you cannot see it, get image geometry and choose a small region on the far right. Answer only the color.",
        "attachments":[InputPart::Media{reference:source.clone()}],"idempotency_key":"nav-start"
    })).await;
    let first = navigation_outcome(&server, "nav-root").await;
    assert_eq!(first["status"], "completed", "{first}");
    assert_eq!(
        first["outcome"]["output"]
            .as_str()
            .unwrap()
            .trim()
            .to_lowercase(),
        "blue"
    );
    let derived = view::derived_reference(&host, "nav-root").await;
    let prov = derived.view().unwrap();
    assert_eq!(prov.parent_id, source.id());
    assert_eq!(prov.parent_sha256, source.sha256());
    let selector = &prov.transform.selector;
    let x = selector["x"].as_u64().unwrap() as u32;
    let y = selector["y"].as_u64().unwrap() as u32;
    assert!(x >= WIDTH / 2, "should select far-right region: {selector}");
    let crop = {
        let requests = captured.lock().unwrap();
        assert!(
            requests.len() >= 3,
            "geometry+region+answer must arrive through real request path"
        );
        assert!(view::wire_images(&requests[0]).is_empty());
        assert!(requests[0].to_string().contains("NOT observed"));
        assert!(requests[0].to_string().contains(source.id()));
        assert!(requests[0].to_string().contains("wire capacity"));
        assert!(
            requests[0]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["function"]["name"] == "media_image_info")
        );
        assert!(
            requests
                .iter()
                .any(|r| r.to_string().contains("Verified header geometry")
                    && r.to_string().contains(&WIDTH.to_string())
                    && r.to_string().contains(&HEIGHT.to_string()))
        );
        assert!(
            requests
                .iter()
                .all(|r| !view::wire_images(r).contains(&image)),
            "oversized original must not materialize"
        );
        let images = view::wire_images(requests.last().unwrap());
        assert_eq!(images.len(), 1);
        assert!(requests.last().unwrap().to_string().contains(source.id()));
        images[0].clone()
    };
    assert_eq!(
        derived.sha256(),
        format!("{:x}", sha2::Sha256::digest(&crop))
    );
    let actual = image::load_from_memory_with_format(&crop, ImageFormat::Png)
        .unwrap()
        .to_rgb8();
    assert_eq!(
        actual.dimensions(),
        (
            selector["width"].as_u64().unwrap() as u32,
            selector["height"].as_u64().unwrap() as u32
        )
    );
    for (cx, cy, pixel) in actual.enumerate_pixels() {
        assert_eq!(pixel, pixels.get_pixel(x + cx, y + cy));
        assert_eq!(pixel, &Rgb([0, 0, 255]));
    }
    if network.is_none() {
        let counts = read_counts.lock().unwrap();
        assert_eq!(
            counts[0], 0,
            "a metadata-only first request must not acquire any source read hold"
        );
        assert!(counts[1] > 0, "geometry read requires a native source hold");
    }
    let record = host
        .runtime_queries()
        .execution_job("nav-root")
        .await
        .unwrap()
        .unwrap();
    let cp = host
        .runtime()
        .load(&record.submission.thread_key())
        .await
        .unwrap()
        .unwrap();
    if network.is_none() {
        assert_journal(
            &host,
            "nav-root",
            captured.lock().unwrap().len(),
            cp.state.input_tokens,
            cp.state.output_tokens,
        );
    }
    let delivery = cp.state.completion_info.provider["_model_runtime"]["media_delivery"]
        .as_array()
        .unwrap();
    assert!(
        delivery
            .iter()
            .any(|d| d["reference_id"] == source.id() && d["status"] == "not_observed")
    );
    assert!(
        delivery
            .iter()
            .any(|d| d["reference_id"] == derived.id() && d["status"] == "delivered")
    );
    assert!(cp.state.messages.iter().any(|m|matches!(m,Message::UserParts{content} if content.iter().any(|p|matches!(p,InputPart::Media{reference} if reference==&source)))));
    eprintln!(
        "navigation root elapsed={:?}, original={}B, crop={}B, provider_requests={}",
        started.elapsed(),
        image.len(),
        crop.len(),
        captured.lock().unwrap().len()
    );
    stop.cancel();
    worker.await.unwrap();
    stop_server(server).await;
    drop(host);

    let reopened = selected_host(dir.path(), credential_reads, network).await;
    let server = serve(reopened.router()).await;
    let stop = CancellationToken::new();
    let token = stop.clone();
    let worker_host = reopened.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(token, 2).await.unwrap() });
    let before = captured.lock().unwrap().len();
    let fork=post(&server,"/api/v1/sessions/branch",json!({"source_session_id":"nav-session","source_run_id":"nav-root",
        "session_id":"nav-fork-session","run_id":"nav-fork","thread_id":"nav-fork-thread",
        "text":"Without any new tool calls, what is the retained cropped region's color? Answer only the color.",
        "idempotency_key":"nav-fork"})).await;
    assert_eq!(fork["phase"], "applied", "{fork}");
    let done = navigation_outcome(&server, "nav-fork").await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(
        done["outcome"]["output"]
            .as_str()
            .unwrap()
            .trim()
            .to_lowercase(),
        "blue"
    );
    assert_eq!(
        view::derived_reference(&reopened, "nav-fork").await,
        derived
    );
    {
        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), before + 1);
        assert_eq!(view::wire_images(requests.last().unwrap()), vec![crop]);
        assert!(requests.last().unwrap().to_string().contains(source.id()));
    }
    stop.cancel();
    worker.await.unwrap();
    stop_server(server).await;
}

/// Two declared routes use the same immutable source. The physical provider
/// sees only the full-capable target, or one explicit metadata-only request
/// when no alternative exists. Recall relays the same original reference.
pub(super) async fn route_contract(fallback: bool, live: bool) {
    let (_, image) = large_image();
    // Use a small image with independent known pixel truth for modality
    // rather than bytes. It fits either protocol envelope.
    let small = image::load_from_memory_with_format(&image, ImageFormat::Png)
        .unwrap()
        .crop_imm(WIDTH - 32, 0, 32, 32);
    let mut png = std::io::Cursor::new(Vec::new());
    small.write_to(&mut png, ImageFormat::Png).unwrap();
    let image = png.into_inner();
    let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
    let reference = Arc::new(Mutex::new(None::<String>));
    let relay=serve(Router::new().route("/v1/chat/completions",route_post({
        let captured=captured.clone();let reference=reference.clone();
        move |Json(body):Json<Value>| {
            let captured=captured.clone();let reference=reference.clone();
            async move {
                let index={let mut reqs=captured.lock().unwrap();let i=reqs.len();reqs.push(body.clone());i};
                if live {
                    let response=reqwest::Client::new().post("http://127.0.0.1:30000/v1/chat/completions").json(&body).send().await.unwrap();
                    let status=response.status();let ty=response.headers()["content-type"].clone();let bytes=response.bytes().await.unwrap();
                    return (status,[(axum::http::header::CONTENT_TYPE,ty)],bytes).into_response();
                }
                if fallback && index==1 {
                    return Json(tool_answer("context_evidence","recall-original",json!({"operation":"media","reference_id":reference.lock().unwrap().clone().unwrap()}))).into_response();
                }
                Json(answer(if fallback {"Blue"} else {"Not observed"})).into_response()
            }
        }
    }))).await;
    let dir = tempfile::tempdir().unwrap();
    let host = selected_host(dir.path(), Arc::new(AtomicUsize::new(0)), None).await;
    let server = serve(host.router()).await;
    let mut doc = serde_json::to_value(document(&relay.url)).unwrap();
    let primary = if live {
        "qwen4-35b-a3b"
    } else {
        "text-only-route"
    };
    let backup = "vision-route";
    doc["modules"][0]["config"]["models"] = if fallback {
        json!([primary, backup])
    } else {
        json!([primary])
    };
    doc["modules"][0]["config"]["endpoint_image_input"] = if fallback {
        json!({(primary):false,(backup):true})
    } else {
        json!({(primary):false})
    };
    doc["modules"][0]["config"]["allow_private_networks"] = json!(true);
    doc["modules"][1]["config"]["model"] = json!(primary);
    doc["modules"][2]["config"]["text"] = json!(
        "Inspect only actually delivered pixels. If pixels are not supplied and you receive an explicit NOT observed marker, answer exactly Not observed. If the image is visible, answer its color only. When asked to recall the original, use context_evidence with its exact retained reference and inspect the returned pixels."
    );
    doc["modules"][3]["config"]["native_codec"] = json!("chat_completions_v1");
    doc["modules"][3]["config"]["media_navigation"] = json!(true);
    doc["programs"]["chat"]["definition"]["settings"]["model"] =
        json!({"stream":false,"temperature":0,"max_output_tokens":256});
    if fallback {
        let mut b = doc["modules"][1].clone();
        b["reference"]["id"] = json!("backup-model");
        b["config"]["model"] = json!(backup);
        doc["modules"].as_array_mut().unwrap().push(b);
        doc["modules"].as_array_mut().unwrap().push(json!({"reference":{"id":"supply","version":"1"},"factory":"model.fallback","config":{"backups":["backup"]},"dependencies":{"primary":{"id":"model","version":"1"},"backup":{"id":"backup-model","version":"1"}}}));
        doc["programs"]["chat"]["definition"]["model"] = json!({"id":"supply","version":"1"});
        doc["modules"].as_array_mut().unwrap().push(json!({"reference":{"id":"evidence","version":"1"},"factory":"tool.context_evidence","config":{"discover_scopes":true,"media_evidence":true,"retained_media_evidence":true}}));
        doc["programs"]["chat"]["definition"]["tool_packs"] =
            json!([{"id":"evidence","version":"1"}]);
    }
    bind_journal(&mut doc);
    let release = import_value(&server, doc).await;
    let source = host
        .stage_original_media(
            origin("route-first", "route-thread", 0),
            "image/png".into(),
            stream(&image),
            None,
        )
        .await
        .unwrap();
    *reference.lock().unwrap() = Some(source.id().to_owned());
    let stop = CancellationToken::new();
    let token = stop.clone();
    let worker_host = host.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(token, 2).await.unwrap() });
    post(&server,"/api/v1/sessions/send",json!({"session_id":"route-session","run_id":"route-first","thread_id":"route-thread",
        "system":"portable-assistant","release":release,"program":"chat","text":"What color is the image? Answer Not observed if you cannot see its pixels.",
        "attachments":[InputPart::Media{reference:source.clone()}],"idempotency_key":"route-first"})).await;
    let result = navigation_outcome(&server, "route-first").await;
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(
        result["outcome"]["output"]
            .as_str()
            .unwrap()
            .trim()
            .to_lowercase(),
        if fallback { "blue" } else { "not observed" }
    );
    {
        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 1);
        if fallback {
            assert_eq!(requests[0]["model"], backup);
            assert_eq!(view::wire_images(&requests[0]), vec![image.clone()]);
            assert!(
                requests[0]["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["function"]["name"] == "context_evidence")
            );
        } else {
            assert_eq!(requests[0]["model"], primary);
            assert!(view::wire_images(&requests[0]).is_empty());
            assert!(
                requests[0].to_string().contains("NOT observed")
                    && requests[0].to_string().contains("unsupported modality")
            );
        }
    }
    let record = host
        .runtime_queries()
        .execution_job("route-first")
        .await
        .unwrap()
        .unwrap();
    let cp = host
        .runtime()
        .load(&record.submission.thread_key())
        .await
        .unwrap()
        .unwrap();
    assert_journal(
        &host,
        "route-first",
        1,
        cp.state.input_tokens,
        cp.state.output_tokens,
    );
    let metadata = &cp.state.completion_info.provider;
    assert_eq!(
        metadata["_model_runtime"]["media_delivery"][0]["reference_id"],
        source.id()
    );
    if fallback {
        assert_eq!(metadata["_model_fallback"]["selected"], "backup");
        assert_eq!(metadata["_model_fallback"]["calls"], 1);
        assert_eq!(
            metadata["_model_runtime"]["media_delivery"][0]["status"],
            "delivered"
        );
        post(&server,"/api/v1/sessions/send",json!({"session_id":"route-session","run_id":"route-recall","thread_id":"route-thread","system":"portable-assistant","release":release,"program":"chat",
            "text":format!("Recall the original exact reference {} using context_evidence and answer its color again.",source.id()),
            "attachments":[],"idempotency_key":"route-recall"})).await;
        let recalled = navigation_outcome(&server, "route-recall").await;
        assert_eq!(recalled["status"], "completed", "{recalled}");
        assert_eq!(recalled["outcome"]["output"], "Blue");
        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests.iter().all(|r| r["model"] == backup));
        assert_eq!(
            view::wire_images(requests.last().unwrap()),
            vec![image.clone(), image]
        );
        let db = rusqlite::Connection::open(host.store().unwrap().path().unwrap()).unwrap();
        assert_eq!(
            db.query_row(
                "SELECT COUNT(*) FROM agent_runtime_media_objects",
                [],
                |r| r.get::<_, u64>(0)
            )
            .unwrap(),
            1,
            "recall must not allocate a new original"
        );
    } else {
        assert_eq!(
            metadata["_model_runtime"]["media_delivery"][0]["status"],
            "not_observed"
        );
        assert_eq!(
            metadata["_model_runtime"]["media_delivery"][0]["withheld_reason"],
            "unsupported_modality"
        );
        let db = rusqlite::Connection::open(host.store().unwrap().path().unwrap()).unwrap();
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM agent_runtime_media_reads", [], |r| {
                r.get::<_, u64>(0)
            })
            .unwrap(),
            0
        );
    }
    stop.cancel();
    worker.await.unwrap();
    stop_server(server).await;
}

/// In-turn mailbox admission must preserve the same authenticated typed
/// references as initial submission, even when the route only presents
/// metadata. Old strictly image-only routes retain their previous behavior.
pub(super) async fn mailbox_contract() {
    use nofy_agent_runtime::{
        mailbox::{InputAddress, InputKind},
        media::MailboxMediaOrigin,
    };
    let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
    let entered = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::new(tokio::sync::Notify::new());
    let relay = serve(Router::new().route(
        "/v1/chat/completions",
        route_post({
            let captured = captured.clone();
            let entered = entered.clone();
            let gate = gate.clone();
            move |Json(body): Json<Value>| {
                let captured = captured.clone();
                let entered = entered.clone();
                let gate = gate.clone();
                async move {
                    let index = {
                        let mut calls = captured.lock().unwrap();
                        let i = calls.len();
                        calls.push(body);
                        i
                    };
                    if index == 0 {
                        entered.notify_one();
                        gate.notified().await;
                    }
                    Json(answer(if index == 0 { "Ready" } else { "Not observed" })).into_response()
                }
            }
        }),
    ))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let host = selected_host(dir.path(), Arc::new(AtomicUsize::new(0)), None).await;
    let server = serve(host.router()).await;
    let mut doc = serde_json::to_value(document(&relay.url)).unwrap();
    doc["modules"][0]["config"]["allow_private_networks"] = json!(true);
    doc["modules"][0]["config"]["endpoint_image_input"] = json!({"test-model":false});
    doc["modules"][3]["config"]["native_codec"] = json!("chat_completions_v1");
    doc["modules"][3]["config"]["media_navigation"] = json!(true);
    doc["programs"]["chat"]["definition"]["settings"]["model"] =
        json!({"stream":false,"temperature":0,"max_output_tokens":256});
    bind_journal(&mut doc);
    let release = import_value(&server, doc).await;
    let stop = CancellationToken::new();
    let token = stop.clone();
    let worker_host = host.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(token, 2).await.unwrap() });
    post(&server,"/api/v1/sessions/send",json!({"session_id":"mail-nav-session","run_id":"mail-nav-root","thread_id":"mail-nav-thread",
        "system":"portable-assistant","release":release,"program":"chat","text":"Wait for attached evidence.",
        "attachments":[],"idempotency_key":"mail-nav-first"})).await;
    tokio::time::timeout(Duration::from_secs(10), entered.notified())
        .await
        .unwrap();
    let address = InputAddress {
        root_run_id: "mail-nav-root".into(),
        run_id: "mail-nav-root".into(),
        thread_id: "mail-nav-thread".into(),
        agent: "assistant".into(),
    };
    let mut attachments = Vec::new();
    for (i, mime) in ["image/png", "application/pdf"].into_iter().enumerate() {
        // Deliberate synthetic opaque byte sources: not decoded on a text-only route.
        let reference = host
            .stage_mailbox_media(
                MailboxMediaOrigin {
                    address: address.clone(),
                    input_id: "nav-steer".into(),
                    kind: InputKind::Interject,
                    attachment_index: i as u64,
                },
                mime.into(),
                stream(&[1, 2, 3, 4 + i as u8]),
                None,
            )
            .await
            .unwrap();
        attachments.push(reference);
    }
    let input = json!({"kind":"steer","text":"New evidence is attached; if not observed say so.",
        "attachments":attachments.iter().map(|r|InputPart::Media{reference:r.clone()}).collect::<Vec<_>>(),
        "idempotency_key":"nav-steer"});
    let path = "/api/v1/runs/mail-nav-root/inputs";
    let queued = post(&server, path, input.clone()).await;
    assert_eq!(queued["status"], "pending");
    gate.notify_one();
    let result = navigation_outcome(&server, "mail-nav-root").await;
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(result["outcome"]["output"], "Not observed");
    let delivered = post(&server, path, input).await;
    assert_eq!(delivered["status"], "delivered");
    assert_eq!(delivered["sequence"], queued["sequence"]);
    {
        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(view::wire_images(&requests[1]).is_empty());
        for r in &attachments {
            assert!(!requests[0].to_string().contains(r.id()));
            assert!(requests[1].to_string().contains(r.id()));
        }
        assert_eq!(requests[1].to_string().matches("NOT observed").count(), 2);
    }
    let record = host
        .runtime_queries()
        .execution_job("mail-nav-root")
        .await
        .unwrap()
        .unwrap();
    let cp = host
        .runtime()
        .load(&record.submission.thread_key())
        .await
        .unwrap()
        .unwrap();
    assert_journal(
        &host,
        "mail-nav-root",
        2,
        cp.state.input_tokens,
        cp.state.output_tokens,
    );
    let db = rusqlite::Connection::open(host.store().unwrap().path().unwrap()).unwrap();
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM agent_runtime_media_reads", [], |r| {
            r.get::<_, u64>(0)
        })
        .unwrap(),
        0
    );
    for r in &attachments {
        assert!(cp.state.messages.iter().any(|m|matches!(m,Message::UserParts{content} if content.iter().any(|p|matches!(p,InputPart::Media{reference} if reference==r)))));
    }
    stop.cancel();
    worker.await.unwrap();
    stop_server(server).await;
}

/// Normal conversation must carry the full original image bytes irrespective
/// of the pure control evaluator's much smaller JSON resource guard.
pub(super) async fn lossless_normal_wire(live: bool, navigation: bool) {
    let (mut pixels, first) = large_image();
    for y in 0..HEIGHT {
        for x in WIDTH / 2..WIDTH {
            pixels.put_pixel(x, y, Rgb([255, 0, 0]));
        }
    }
    let mut second = std::io::Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(pixels)
        .write_to(&mut second, ImageFormat::Png)
        .unwrap();
    let second = second.into_inner();
    assert!((first.len() + second.len()).div_ceil(3) * 4 > 4 * 1024 * 1024);
    let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
    let calls = captured.clone();
    let relay = serve(
        Router::new()
            .route(
                "/v1/chat/completions",
                route_post(move |Json(body): Json<Value>| {
                    let calls = calls.clone();
                    async move {
                        calls.lock().unwrap().push(body.clone());
                        if live {
                            let response = reqwest::Client::new()
                                .post("http://127.0.0.1:30000/v1/chat/completions")
                                .json(&body)
                                .send()
                                .await
                                .unwrap();
                            let status = response.status();
                            let ty = response.headers()["content-type"].clone();
                            let bytes = response.bytes().await.unwrap();
                            return (status, [(axum::http::header::CONTENT_TYPE, ty)], bytes)
                                .into_response();
                        }
                        Json(answer("Blue, Red")).into_response()
                    }
                }),
            )
            .layer(axum::extract::DefaultBodyLimit::disable()),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let host = selected_host(dir.path(), Arc::new(AtomicUsize::new(0)), None).await;
    let server = serve(host.router()).await;
    let mut doc = serde_json::to_value(document(&relay.url)).unwrap();
    let model = if live { "qwen4-35b-a3b" } else { "test-model" };
    doc["modules"][0]["config"]["models"] = json!([model]);
    doc["modules"][0]["config"]["allow_private_networks"] = json!(true);
    doc["modules"][1]["config"]["model"] = json!(model);
    doc["modules"][2]["config"]["text"] = json!(
        "Observe both supplied original images. Report the solid color on the right half of the FIRST image, then that of the SECOND image, in order. Reply only two color words separated by a comma."
    );
    doc["modules"][3]["config"]["native_codec"] = json!("chat_completions_v1");
    doc["modules"][3]["config"]["media_navigation"] = json!(navigation);
    // Deliberately exercise a small script limit without the legacy opt-in.
    // No transport capacity is declared for this ordinary conversation.
    assert!(
        doc["modules"][3]["config"]
            .get("native_wire_input")
            .is_none()
    );
    doc["modules"][3]["config"]["limits"]["max_input_bytes"] = json!(1024 * 1024);
    doc["programs"]["chat"]["definition"]["settings"]["model"] =
        json!({"stream":false,"temperature":0,"max_output_tokens":256});
    bind_journal(&mut doc);
    let release = import_value(&server, doc).await;
    let mut parts = Vec::new();
    for (index, bytes) in [&first, &second].into_iter().enumerate() {
        let source = host
            .stage_original_media(
                origin("lossless-wire-root", "lossless-wire-thread", index as u64),
                "image/png".into(),
                Box::pin(futures::stream::iter(
                    bytes
                        .chunks(64 * 1024)
                        .map(|part| Ok(part.to_vec()))
                        .collect::<Vec<_>>(),
                )),
                None,
            )
            .await
            .unwrap();
        parts.push(InputPart::Media { reference: source });
    }
    let stop = CancellationToken::new();
    let token = stop.clone();
    let worker_host = host.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(token, 2).await.unwrap() });
    post(&server,"/api/v1/sessions/send",json!({
        "session_id":"lossless-wire-session","run_id":"lossless-wire-root","thread_id":"lossless-wire-thread",
        "system":"portable-assistant","release":release,"program":"chat",
        "text":"Right half colors of the two attached images, in order, comma separated.","attachments":parts,
        "idempotency_key":"lossless-wire-start"
    })).await;
    let done = navigation_outcome(&server, "lossless-wire-root").await;
    assert_eq!(done["status"], "completed", "{done}");
    let output = done["outcome"]["output"]
        .as_str()
        .unwrap()
        .trim()
        .to_lowercase();
    assert_eq!(output.replace(' ', ""), "blue,red", "{done}");
    {
        let rows = captured.lock().unwrap();
        assert_eq!(rows.len(), 1);
        let actual = view::wire_images(rows.first().unwrap());
        assert_eq!(
            actual.len(),
            2,
            "normal provider must receive both originals"
        );
        assert!(
            actual.first() == Some(&first) && actual.get(1) == Some(&second),
            "normal provider images must be byte-exact and ordered"
        );
        assert!(!rows.first().unwrap().to_string().contains("NOT observed"));
    }
    let record = host
        .runtime_queries()
        .execution_job("lossless-wire-root")
        .await
        .unwrap()
        .unwrap();
    let cp = host
        .runtime()
        .load(&record.submission.thread_key())
        .await
        .unwrap()
        .unwrap();
    if navigation {
        let deliver = cp.state.completion_info.provider["_model_runtime"]["media_delivery"]
            .as_array()
            .unwrap();
        assert_eq!(deliver.len(), 2);
        assert!(deliver.iter().all(|v| v["status"] == "delivered"));
    }
    assert_journal(
        &host,
        "lossless-wire-root",
        1,
        cp.state.input_tokens,
        cp.state.output_tokens,
    );
    eprintln!(
        "normal original wire: two originals {} + {} bytes, 1 MiB control guard, exact provider input, colors={output}, real={live}, navigation={navigation}",
        first.len(),
        second.len()
    );
    stop.cancel();
    worker.await.unwrap();
    stop_server(server).await;
}
