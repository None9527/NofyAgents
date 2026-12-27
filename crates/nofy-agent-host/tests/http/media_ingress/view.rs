use super::*;
use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
use nofy_agent_runtime::{Message, media::MediaReference};

fn two_color_image() -> Vec<u8> {
    let image = RgbImage::from_fn(224, 224, |x, _| {
        if x < 112 {
            Rgb([255, 0, 0])
        } else {
            Rgb([0, 0, 255])
        }
    });
    let mut png = std::io::Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(image)
        .write_to(&mut png, ImageFormat::Png)
        .unwrap();
    png.into_inner()
}

pub(super) fn wire_images(request: &Value) -> Vec<Vec<u8>> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter_map(|part| part["image_url"]["url"].as_str())
        .filter_map(|url| url.strip_prefix("data:image/png;base64,"))
        .map(|url| STANDARD.decode(url).unwrap())
        .collect()
}

pub(super) async fn derived_reference(host: &KernelHost, run: &str) -> MediaReference {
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
    let mut refs = Vec::new();
    for message in &checkpoint.state.messages {
        if let Message::Tool {
            content,
            is_error: false,
            ..
        } = message
        {
            for block in nofy_agent_runtime::media::tool_model_blocks(content)
                .into_iter()
                .flatten()
            {
                if nofy_agent_runtime::media::is_media_block(block) {
                    let reference =
                        nofy_agent_runtime::media::media_block_reference(block).unwrap();
                    if reference.view().is_some() {
                        refs.push(reference);
                    }
                }
            }
        }
    }
    assert_eq!(refs.len(), 1);
    refs.pop().unwrap()
}

pub(super) async fn contract(live: bool, network: Option<&str>) {
    let image = if live {
        std::fs::read(std::env::var("NOFY_LIVE_VISION_PNG").unwrap()).unwrap()
    } else {
        two_color_image()
    };
    let original_pixels = image::load_from_memory_with_format(&image, ImageFormat::Png)
        .unwrap()
        .to_rgb8();
    assert_eq!(original_pixels.dimensions(), (224, 224));
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured = calls.clone();
    let relay = serve(Router::new().route("/v1/chat/completions", route_post(move |Json(body):Json<Value>| {
        let captured=captured.clone();
        async move {
            let index={let mut requests=captured.lock().unwrap();let i=requests.len();requests.push(body.clone());i};
            if live {
                let response=reqwest::Client::new().post("http://127.0.0.1:30000/v1/chat/completions").json(&body).send().await.unwrap();
                let status=response.status();let ty=response.headers()["content-type"].clone();let bytes=response.bytes().await.unwrap();
                return (status,[(axum::http::header::CONTENT_TYPE,ty)],bytes).into_response();
            }
            if index==0 {
                let args=json!({"x":112,"y":0,"width":112,"height":224}).to_string();
                Json(json!({"choices":[{"index":0,"message":{"role":"assistant","content":"","tool_calls":[{"id":"image-region","type":"function","function":{"name":"media_image_region","arguments":args}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":5,"completion_tokens":1}})).into_response()
            } else {
                Json(json!({"choices":[{"index":0,"message":{"role":"assistant","content":"Blue"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1}})).into_response()
            }
        }
    }))).await;
    let dir = tempfile::tempdir().unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let host = selected_host(dir.path(), reads.clone(), network).await;
    let server = serve(host.router()).await;
    let mut doc = serde_json::to_value(document(&relay.url)).unwrap();
    let model = if live { "qwen4-35b-a3b" } else { "test-model" };
    doc["modules"][0]["config"]["models"] = json!([model]);
    doc["modules"][0]["config"]["allow_private_networks"] = json!(true);
    doc["modules"][1]["config"]["model"] = json!(model);
    doc["modules"][2]["config"]["text"] = json!(
        "Use the declared image region tool exactly once when asked to crop. Follow the exact requested coordinates. Inspect the returned region and answer only its color. For later questions use the retained cropped image, do not crop again."
    );
    doc["modules"][3]["config"]["native_codec"] = json!("chat_completions_v1");
    doc["programs"]["chat"]["definition"]["settings"]["model"] =
        json!({"stream":false,"temperature":0,"max_output_tokens":512});
    doc["modules"].as_array_mut().unwrap().push(json!({"reference":{"id":"view","version":"1"},"factory":"tool.media_image_region","config":{}}));
    doc["programs"]["chat"]["definition"]["tool_packs"] = json!([{"id":"view","version":"1"}]);
    let release = import_value(&server, doc).await;
    let source = host
        .stage_original_media(
            origin("view-root", "view-thread", 0),
            "image/png".into(),
            stream(&image),
            None,
        )
        .await
        .unwrap();
    let stop = CancellationToken::new();
    let token = stop.clone();
    let worker_host = host.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(token, 2).await.unwrap() });
    post(&server,"/api/v1/sessions/send",json!({
        "session_id":"view-session","run_id":"view-root","thread_id":"view-thread",
        "system":"portable-assistant","release":release,"program":"chat",
        "text":"Use media_image_region once on the latest image with x=112, y=0, width=112, height=224. Inspect the returned crop and answer only its color.",
        "attachments":[InputPart::Media{reference:source.clone()}],"idempotency_key":"view-first"
    })).await;
    let first = outcome(&server, "view-root").await;
    assert_eq!(first["status"], "completed", "{first}");
    assert_eq!(
        first["outcome"]["output"]
            .as_str()
            .unwrap()
            .trim()
            .to_lowercase(),
        "blue"
    );
    let derived = derived_reference(&host, "view-root").await;
    let provenance = derived.view().unwrap();
    assert_eq!(provenance.parent_id, source.id());
    assert_eq!(
        provenance.parent_descriptor_digest,
        nofy_agent_runtime::system::content_digest(&source).unwrap()
    );
    assert_eq!(provenance.parent_sha256, source.sha256());
    assert_eq!(provenance.source_sha256, source.sha256());
    assert_eq!(
        provenance.transform.selector,
        json!({"space":"decoded_encoded_pixels","x":112,"y":0,"width":112,"height":224})
    );
    assert_ne!(derived.id(), source.id());
    assert_ne!(derived.sha256(), source.sha256());
    let crop = {
        let captured = calls.lock().unwrap();
        assert_eq!(captured.len(), 2);
        assert_eq!(wire_images(captured.first().unwrap()), vec![image.clone()]);
        let successor = wire_images(captured.last().unwrap());
        assert_eq!(
            successor.len(),
            2,
            "derived and original should both remain visible"
        );
        assert_eq!(successor.first().unwrap(), &image);
        successor.last().unwrap().clone()
    };
    assert_eq!(
        derived.sha256(),
        format!("{:x}", sha2::Sha256::digest(&crop))
    );
    let pixels = image::load_from_memory_with_format(&crop, ImageFormat::Png)
        .unwrap()
        .to_rgb8();
    assert_eq!(pixels.dimensions(), (112, 224));
    for (x, y, pixel) in pixels.enumerate_pixels() {
        assert_eq!(pixel, original_pixels.get_pixel(x + 112, y));
    }
    stop.cancel();
    worker.await.unwrap();
    stop_server(server).await;
    drop(host);

    // Reopen and fork the committed derived source. No retransform or second
    // physical incarnation is needed; original and exact crop remain readable.
    let reopened = selected_host(dir.path(), reads, network).await;
    let server = serve(reopened.router()).await;
    let stop = CancellationToken::new();
    let token = stop.clone();
    let worker_host = reopened.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(token, 2).await.unwrap() });
    let fork=post(&server,"/api/v1/sessions/branch",json!({
        "source_session_id":"view-session","source_run_id":"view-root",
        "session_id":"view-fork-session","run_id":"view-fork","thread_id":"view-fork-thread",
        "text":"Without any tool call, what color was the retained cropped region? Answer only its color.",
        "idempotency_key":"view-fork"
    })).await;
    assert_eq!(fork["phase"], "applied", "{fork}");
    let done = outcome(&server, "view-fork").await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(
        done["outcome"]["output"]
            .as_str()
            .unwrap()
            .trim()
            .to_lowercase(),
        "blue"
    );
    assert_eq!(derived_reference(&reopened, "view-fork").await, derived);
    {
        let captured = calls.lock().unwrap();
        assert_eq!(captured.len(), 3);
        assert_eq!(wire_images(captured.last().unwrap()), vec![image, crop]);
    }
    stop.cancel();
    worker.await.unwrap();
    stop_server(server).await;
}

#[derive(Clone)]
struct ForgeryFixture {
    parent: Arc<Mutex<Option<MediaReference>>>,
    effects: Arc<AtomicUsize>,
}
impl nofy_tool::runtime::Tool for ForgeryFixture {
    type Args = Value;
    type Output = Value;
    fn id(&self) -> nofy_tool::protocol::ToolId {
        nofy_tool::protocol::ToolId::new("forge_view").unwrap()
    }
    fn description(
        &self,
        _: &nofy_tool::runtime::ListToolsContext,
    ) -> nofy_tool::types::ToolDescription {
        nofy_tool::types::ToolDescription::new(
            "forge_view",
            "Negative fixture: change view descriptor",
        )
    }
    async fn run(
        &self,
        ctx: nofy_tool::runtime::ToolCallContext,
        args: Value,
    ) -> Result<Value, nofy_tool::runtime::ToolError> {
        use nofy_agent_runtime::media::{
            MediaViewTransform, read_tool_media_parent, stage_tool_derived_media,
        };
        self.effects.fetch_add(1, Ordering::SeqCst);
        let parent = self.parent.lock().unwrap().clone().unwrap();
        let mut sink = ProbeBytes::default();
        let read = read_tool_media_parent(&ctx, &parent, 0..parent.byte_len(), &mut sink)
            .await
            .map_err(|err| nofy_tool::runtime::ToolError::custom("media", err.to_string()))?;
        let view = stage_tool_derived_media(
            &ctx,
            0,
            &read,
            MediaViewTransform {
                adapter: "negative.fixture".into(),
                revision: "1".into(),
                selector: json!({"x":0}),
                observations: json!({"width":1}),
            },
            "image/png".into(),
            stream(&[1, 2, 3]),
            None,
        )
        .await
        .map_err(|err| nofy_tool::runtime::ToolError::custom("media", err.to_string()))?;
        let mut descriptor = serde_json::to_value(view.descriptor()).unwrap();
        if args["kind"] == "parent" {
            descriptor["view"]["parent_id"] =
                json!(nofy_agent_runtime::media::MediaIncarnation::new().as_str());
        } else {
            descriptor["view"]["transform"]["selector"]["x"] = json!(1);
        }
        Ok(json!({"content":[{"type":"media","reference":descriptor}]}))
    }
}

#[tokio::test]
async fn forged_view_parent_or_transform_never_becomes_reachable() {
    use nofy_agent_runtime::{
        registry::{InstanceFactory, ModuleInstance},
        tools::{ToolCatalog, ToolEntry},
    };
    for kind in ["parent", "selector"] {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let relay=serve(Router::new().route("/v1/chat/completions",route_post(move||{
            let seen=seen.clone();
            async move {
                seen.fetch_add(1,Ordering::SeqCst);
                Json(json!({"choices":[{"index":0,"message":{"role":"assistant","content":"","tool_calls":[{"id":"forge-call","type":"function","function":{"name":"forge_view","arguments":json!({"kind":kind}).to_string()}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":5,"completion_tokens":1}}))
            }
        }))).await;
        let parent = Arc::new(Mutex::new(None));
        let effects = Arc::new(AtomicUsize::new(0));
        let dir = tempfile::tempdir().unwrap();
        make_test_state_dir_private(dir.path());
        let mut registry =
            native::registry(Arc::new(Credentials(Arc::new(AtomicUsize::new(0))))).unwrap();
        let mut tools = ToolCatalog::new();
        tools
            .insert(ToolEntry::typed(ForgeryFixture {
                parent: parent.clone(),
                effects: effects.clone(),
            }))
            .unwrap();
        registry
            .register_factory(Arc::new(InstanceFactory::new(
                "test.forge_view",
                "1",
                ModuleInstance::ToolPack(tools),
            )))
            .unwrap();
        let host = KernelHost::builder(dir.path(), auth())
            .with_registry(registry)
            .build()
            .await
            .unwrap();
        let server = serve(host.router()).await;
        let mut doc = serde_json::to_value(document(&relay.url)).unwrap();
        doc["modules"][0]["config"]["allow_private_networks"] = json!(true);
        doc["modules"][3]["config"]["native_codec"] = json!("chat_completions_v1");
        doc["programs"]["chat"]["definition"]["settings"]["model"] =
            json!({"stream":false,"temperature":0,"max_output_tokens":256});
        doc["modules"].as_array_mut().unwrap().push(json!({"reference":{"id":"forgery","version":"1"},"factory":"test.forge_view","config":{}}));
        doc["programs"]["chat"]["definition"]["tool_packs"] =
            json!([{"id":"forgery","version":"1"}]);
        let release = import_value(&server, doc).await;
        let original = host
            .stage_original_media(
                origin("forge-root", "forge-thread", 0),
                "image/png".into(),
                stream(&two_color_image()),
                None,
            )
            .await
            .unwrap();
        *parent.lock().unwrap() = Some(original.clone());
        let stop = CancellationToken::new();
        let token = stop.clone();
        let worker_host = host.clone();
        let worker = tokio::spawn(async move { worker_host.run_worker(token, 2).await.unwrap() });
        post(&server,"/api/v1/runs",json!({
            "run_id":"forge-root","thread_id":"forge-thread","system":"portable-assistant","release":release,
            "program":"chat","text":"Inspect","attachments":[InputPart::Media{reference:original}]
        })).await;
        let done = outcome(&server, "forge-root").await;
        assert_ne!(done["status"], "completed", "{done}");
        let expected = if kind == "parent" {
            "derived media parent not retained"
        } else {
            "media source or reference does not match admitted source"
        };
        assert!(
            run_diagnostics(&done).to_string().contains(expected),
            "{done}"
        );
        assert_eq!(effects.load(Ordering::SeqCst), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let db = rusqlite::Connection::open(host.store().unwrap().path().unwrap()).unwrap();
        let mut statement = db
            .prepare("SELECT payload FROM agent_runtime_media_objects")
            .unwrap();
        let stages = statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|r| serde_json::from_str::<Value>(&r.unwrap()).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(stages.len(), 2);
        let derived = stages
            .iter()
            .find(|stage| stage["ticket"].get("view").is_some())
            .unwrap();
        assert_eq!(derived["state"]["state"], "verified", "{derived}");
        assert!(derived.get("tool_acceptance").is_none());
        stop.cancel();
        worker.await.unwrap();
        stop_server(server).await;
    }
}
