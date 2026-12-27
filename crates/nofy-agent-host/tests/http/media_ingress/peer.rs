//! Native child-origin media delivered to the root through the real
//! agent_messages dispatch, retained across a Host restart and branch cut.
use super::*;
use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
use nofy_agent_runtime::{
    Message,
    mailbox::{InputAddress, InputKind},
    media::MailboxMediaOrigin,
};

fn answer(text: &str) -> Value {
    json!({"choices":[{"index":0,"message":{"role":"assistant","content":text},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":5,"completion_tokens":1}})
}
fn call(name: &str, id: &str, args: Value) -> Value {
    json!({"choices":[{"index":0,"message":{"role":"assistant","content":"",
        "tool_calls":[{"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}}]},
        "finish_reason":"tool_calls"}],"usage":{"prompt_tokens":5,"completion_tokens":1}})
}

pub(super) async fn contract(live: bool, network: Option<&str>) {
    contract_with_mode(live, false, network).await;
}

pub(super) async fn contract_with_mode(live: bool, full_live: bool, network: Option<&str>) {
    let image = {
        let pixels = RgbImage::from_pixel(224, 224, Rgb([0, 0, 255]));
        let mut bytes = std::io::Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(pixels)
            .write_to(&mut bytes, ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    };
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let responses = Arc::new(Mutex::new(Vec::<Value>::new()));
    let entered = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::new(tokio::sync::Notify::new());
    let relay = serve(Router::new().route("/v1/chat/completions",route_post({
        let requests=requests.clone(); let responses=responses.clone();
        let entered=entered.clone(); let gate=gate.clone();
        move |Json(body): Json<Value>| {
            let requests=requests.clone(); let responses=responses.clone();
            let entered=entered.clone(); let gate=gate.clone();
            async move {
                let index={let mut records=requests.lock().unwrap(); let index=records.len(); records.push(body.clone()); index};
                if index == 1 { entered.notify_one(); gate.notified().await; }
                if live && (full_live || index >= 2) {
                    let result=reqwest::Client::new().post("http://127.0.0.1:30000/v1/chat/completions").json(&body).send().await.unwrap();
                    let status=result.status();let ty=result.headers()["content-type"].clone();
                    let bytes=result.bytes().await.unwrap();
                    if let Ok(value)=serde_json::from_slice::<Value>(&bytes) {responses.lock().unwrap().push(value);}
                    return (status,[(axum::http::header::CONTENT_TYPE,ty)],bytes).into_response();
                }
                let result = match index {
                    0 => call("task","peer-delegate",json!({"skill":"delegate","args":"Wait for an image from the operator. When an image arrives, call agent_messages action send_media to exact run_id peer-root, transferring the actual image; then reply Done. Never forward just a color name."})),
                    1 => answer("Ready"),
                    2 => call("agent_messages","peer-send",json!({"action":"send_media","to":"peer-root","note":"Original image from child."})),
                    3 => answer("Done"),
                    _ => {
                        if super::view::wire_images(&body).is_empty() { answer("No image") } else { answer("Blue") }
                    }
                };
                responses.lock().unwrap().push(result.clone());
                Json(result).into_response()
            }
        }
    }))).await;
    let dir = tempfile::tempdir().unwrap();
    let credentials = Arc::new(AtomicUsize::new(0));
    let host = selected_host(dir.path(), credentials.clone(), network).await;
    let server = serve(host.router()).await;
    let model = if live { "qwen4-35b-a3b" } else { "test-model" };
    let mut doc = serde_json::to_value(document(&relay.url)).unwrap();
    doc["modules"][0]["config"]["models"] = json!([model]);
    doc["modules"][0]["config"]["allow_private_networks"] = json!(true);
    doc["modules"][1]["config"]["model"] = json!(model);
    doc["modules"][2]["config"]["text"] = json!(
        "On the very first request, call task with skill delegate and args Wait for image, send_media to exact peer-root, then Done. When a peer actually delivers an image, identify its solid color and reply only the color. If no image in the retained context and asked whether it is present, reply No image. Do not call further tools for color or presence."
    );
    doc["modules"][3]["config"]["native_codec"] = json!("chat_completions_v1");
    doc["modules"][3]["config"]["media_navigation"] = json!(true);
    doc["modules"].as_array_mut().unwrap().extend([
        json!({"reference":{"id":"messages","version":"1"},"factory":"tool.agent_messages","config":{"media_handoff":true}}),
        json!({"reference":{"id":"delegate","version":"1"},"factory":"tool.skills","config":{
            "skill_tool_name":"task","skills":[{"name":"delegate","description":"Delegate to a visual child","path":"/fixture/delegate.json","scope":"delegate",
            "body":"If no image yet, reply Ready only. When an image arrives, use agent_messages with action send_media and to exact peer-root; no other tools. After the offer returns, reply Done.","allowed_tools":["agent_messages"]}],
            "execution":{"default_model":"model","tool_packs":["tools"],"model_settings":{"stream":false,"temperature":0,"max_output_tokens":512}}},
            "dependencies":{"model":{"id":"model","version":"1"},"tools":{"id":"messages","version":"1"}}}),
    ]);
    doc["programs"]["chat"]["definition"]["tool_packs"] =
        json!([{"id":"messages","version":"1"},{"id":"delegate","version":"1"}]);
    doc["programs"]["chat"]["definition"]["settings"] =
        json!({"model":{"stream":false,"temperature":0,"max_output_tokens":512}});
    let release = import_value(&server, doc).await;
    let stop = CancellationToken::new();
    let token = stop.clone();
    let worker_host = host.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(token, 2).await.unwrap() });
    post(&server,"/api/v1/sessions/send",json!({
        "session_id":"peer-session","run_id":"peer-root","thread_id":"peer-thread","system":"portable-assistant",
        "release":release,"program":"chat","text":"Delegate image receipt to the child. Then identify the actual received image's solid color, reply only the color.","idempotency_key":"peer-start"
    })).await;
    tokio::time::timeout(
        Duration::from_secs(if full_live { 90 } else { 20 }),
        entered.notified(),
    )
    .await
    .unwrap();
    let children = host.runtime_queries().children("peer-root").await.unwrap();
    let child = children
        .iter()
        .find(|c| c.kind.as_deref() == Some("agent") && c.status == "running")
        .unwrap();
    let address = InputAddress {
        root_run_id: child.root_run_id.clone(),
        run_id: child.run_id.clone(),
        thread_id: child.thread_id.clone(),
        agent: child.agent_name.clone(),
    };
    let reference = host
        .stage_mailbox_media(
            MailboxMediaOrigin {
                address: address.clone(),
                input_id: "peer-child-image".into(),
                kind: InputKind::Interject,
                attachment_index: 0,
            },
            "image/png".into(),
            stream(&image),
            None,
        )
        .await
        .unwrap();
    let input=post(&server,"/api/v1/runs/peer-root/inputs",json!({"kind":"steer","text":"Transfer the actual attached image using agent_messages action send_media to exact peer-root, then reply Done. Do not just send text.",
        "attachments":[InputPart::Media{reference:reference.clone()}],"target_run_id":address.run_id,"idempotency_key":"peer-child-image"})).await;
    assert_eq!(input["status"], "pending");
    gate.notify_one();
    let done = super::navigation::navigation_outcome(&server, "peer-root").await;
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
    let record = host
        .runtime_queries()
        .execution_job("peer-root")
        .await
        .unwrap()
        .unwrap();
    let cp = host
        .runtime()
        .load(&record.submission.thread_key())
        .await
        .unwrap()
        .unwrap();
    let peer_index=cp.state.messages.iter().position(|m|matches!(m,Message::UserParts{content} if content.iter().any(|p|matches!(p,InputPart::Media{reference:actual} if actual==&reference)))).expect("root peer original");
    assert!(!cp.state.input_progress.capture.contains_key(&peer_index));
    assert!(
        cp.state
            .hook_progress
            .synthetic_inputs
            .contains(&peer_index)
    );
    {
        let req = requests.lock().unwrap();
        assert!(super::view::wire_images(&req[0]).is_empty());
        assert!(super::view::wire_images(&req[1]).is_empty());
        assert_eq!(
            super::view::wire_images(req.last().unwrap()),
            vec![image.clone()]
        );
        assert!(
            req.iter()
                .skip(2)
                .any(|r| super::view::wire_images(r) == vec![image.clone()]
                    && r["tools"].as_array().is_some_and(|ts| ts
                        .iter()
                        .any(|t| t["function"]["name"] == "agent_messages"
                            && t.to_string().contains("send_media"))))
        );
        assert!(
            responses
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.to_string().contains("send_media"))
        );
    }
    if network.is_none() {
        let db = rusqlite::Connection::open(host.store().unwrap().path().unwrap()).unwrap();
        let count: u64 = db
            .query_row(
                "SELECT COUNT(*) FROM agent_runtime_media_objects",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "one original, not a copy");
        let (count,accepted):(u64,u64)=db.query_row("SELECT COUNT(*), SUM(json_extract(payload,'$.acceptance') IS NOT NULL) FROM agent_runtime_media_handoffs",[],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
        assert_eq!((count, accepted), (1, 1));
    }
    eprintln!(
        "peer root completed; original={} bytes, provider requests={}, full live={full_live}, synthetic index={peer_index}",
        image.len(),
        requests.lock().unwrap().len()
    );
    stop.cancel();
    worker.await.unwrap();
    stop_server(server).await;
    drop(host);
    let host = selected_host(dir.path(), credentials, network).await;
    let server = serve(host.router()).await;
    let stop = CancellationToken::new();
    let token = stop.clone();
    let worker_host = host.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(token, 2).await.unwrap() });
    let before = requests.lock().unwrap().len();
    let fork=post(&server,"/api/v1/sessions/branch",json!({"source_session_id":"peer-session","source_run_id":"peer-root","session_id":"peer-fork-session","run_id":"peer-fork","thread_id":"peer-fork-thread",
        "text":"Use the retained peer image, with no new tool calls. Answer its solid color only.","idempotency_key":"peer-fork"})).await;
    assert_eq!(fork["phase"], "applied");
    let fork_done = super::navigation::navigation_outcome(&server, "peer-fork").await;
    assert_eq!(fork_done["status"], "completed", "{fork_done}");
    assert_eq!(
        fork_done["outcome"]["output"]
            .as_str()
            .unwrap()
            .trim()
            .to_lowercase(),
        "blue"
    );
    {
        let req = requests.lock().unwrap();
        assert_eq!(req.len(), before + 1);
        assert_eq!(
            super::view::wire_images(req.last().unwrap()),
            vec![image.clone()]
        );
    }
    let cut=post(&server,"/api/v1/sessions/branch",json!({"source_session_id":"peer-session","source_run_id":"peer-root","session_id":"peer-cut-session","run_id":"peer-cut","thread_id":"peer-cut-thread",
        "through_message":peer_index,"text":"If no actual image in retained context, reply only No image. Do not call any tools.","idempotency_key":"peer-cut"})).await;
    assert_eq!(cut["phase"], "applied", "{cut}");
    let cut_done = super::navigation::navigation_outcome(&server, "peer-cut").await;
    assert_eq!(cut_done["status"], "completed", "{cut_done}");
    assert_eq!(
        cut_done["outcome"]["output"]
            .as_str()
            .unwrap()
            .trim()
            .to_lowercase(),
        "no image",
        "{cut_done}"
    );
    assert!(super::view::wire_images(requests.lock().unwrap().last().unwrap()).is_empty());
    stop.cancel();
    worker.await.unwrap();
    stop_server(server).await;
}
