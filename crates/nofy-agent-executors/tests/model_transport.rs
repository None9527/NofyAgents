use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{
        IntoResponse, Response,
        sse::{Event, Sse},
    },
    routing::post,
};
use futures::{Stream, StreamExt};
use nofy_agent_executors::models::declarative::*;
use nofy_agent_runtime::{
    Error, Message, Model, ModelChunk, ModelDelta, ModelRequest, RunContext,
    credentials::CredentialProvider,
    registry::{ModuleFactory, ModuleInstance},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    convert::Infallible,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

#[derive(Default)]
struct Authority {
    reads: AtomicUsize,
    value: Mutex<String>,
}
#[async_trait::async_trait]
impl CredentialProvider for Authority {
    fn identity(&self) -> &str {
        "wire-authority"
    }
    async fn resolve(&self, _: &str) -> Result<Option<String>, Error> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        Ok(Some(self.value.lock().unwrap().clone()))
    }
}
#[derive(Default)]
struct Observed {
    requests: Mutex<Vec<(HeaderMap, Value)>>,
    dropped: Arc<AtomicUsize>,
}
struct PendingBody {
    first: Option<Bytes>,
    dropped: Arc<AtomicUsize>,
}
impl Stream for PendingBody {
    type Item = Result<Bytes, Infallible>;
    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.first.take() {
            Some(bytes) => Poll::Ready(Some(Ok(bytes))),
            None => Poll::Pending,
        }
    }
}
impl Drop for PendingBody {
    fn drop(&mut self) {
        self.dropped.fetch_add(1, Ordering::SeqCst);
    }
}
async fn invoke(
    State(observed): State<Arc<Observed>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    observed
        .requests
        .lock()
        .unwrap()
        .push((headers, request.clone()));
    let settings = &request["request"]["settings"];
    let scenario = settings["scenario"].as_str().unwrap_or("normal");
    let text = if request["attempt"] == 0 {
        "中"
    } else {
        "文"
    };
    let final_wire = json!({"text":text,"finished":true,"input_tokens":3,"output_tokens":2,
        "messages":[{"role":"opaque","provider":"wire-fixture","value":{"raw":[1,2,3]}}],
        "tool_calls":[{"id":"call-1","name":"inspect","arguments":{"path":"a"}}]});
    match scenario {
        "429" => (
            StatusCode::TOO_MANY_REQUESTS,
            [("retry-after", "2")],
            "must-not-appear-in-error",
        )
            .into_response(),
        "redirect" => (
            StatusCode::TEMPORARY_REDIRECT,
            [("location", "/elsewhere")],
            "",
        )
            .into_response(),
        "huge" => Response::builder()
            .body(Body::from(format!("data: {}", "x".repeat(4096))))
            .unwrap(),
        "429_diagnostic_drip" => {
            let body = futures::stream::unfold((), |_| async {
                tokio::time::sleep(Duration::from_millis(40)).await;
                Some((Ok::<_, Infallible>(Bytes::from_static(b" ")), ()))
            });
            Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header("retry-after", "2")
                .body(Body::from_stream(body))
                .unwrap()
        }
        "slow_headers" => {
            tokio::time::sleep(Duration::from_millis(250)).await;
            Json(final_wire).into_response()
        }
        "slow_first_body" => {
            let body = futures::stream::once(async move {
                tokio::time::sleep(Duration::from_millis(250)).await;
                Ok::<_, Infallible>(Bytes::from(format!("data: {}\n\n", final_wire)))
            });
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(body))
                .unwrap()
        }
        "heartbeats" | "long_heartbeats" => {
            let (count, gap) = if scenario == "long_heartbeats" {
                (19, Duration::from_secs(50))
            } else {
                (8, Duration::from_millis(40))
            };
            let heartbeats = futures::stream::unfold(0, move |index| async move {
                if index >= count {
                    return None;
                }
                tokio::time::sleep(gap).await;
                Some((
                    Ok::<_, Infallible>(Bytes::from_static(b": keep-alive\n\n")),
                    index + 1,
                ))
            });
            let final_frame = futures::stream::once(async move {
                Ok::<_, Infallible>(Bytes::from(format!("data: {}\n\n", final_wire)))
            });
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(heartbeats.chain(final_frame)))
                .unwrap()
        }
        "pending" => Response::builder()
            .header("content-type", "text/event-stream")
            .body(Body::from_stream(PendingBody {
                first: Some(Bytes::from_static(
                    b"data: {\"deltas\":[{\"kind\":\"text\",\"text\":\"first\"}]}\n\n",
                )),
                dropped: observed.dropped.clone(),
            }))
            .unwrap(),
        _ if settings["mode"] == "json" => Json(final_wire).into_response(),
        _ => {
            let first = json!({"deltas":[{"kind":"reasoning","text":"think"},
                {"kind":"tool_call","index":0,"id":"call-1","name":"inspect","arguments":"{\"path\":"},
                {"kind":"tool_call","index":0,"id":null,"name":null,"arguments":"\"a\"}"},
                {"kind":"text","text":"中"}]});
            let mut frames = vec![first];
            if scenario != "truncated" {
                frames.push(final_wire);
            }
            Sse::new(futures::stream::iter(frames.into_iter().map(|v| {
                Ok::<_, Infallible>(Event::default().event("wire").data(v.to_string()))
            })))
            .into_response()
        }
    }
}
struct Server {
    url: String,
    task: tokio::task::JoinHandle<()>,
    observed: Arc<Observed>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn server() -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let observed = Arc::new(Observed::default());
    let app = Router::new()
        .route("/invoke", post(invoke))
        .with_state(observed.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Server {
        url,
        task,
        observed,
    }
}
fn request(settings: Value) -> ModelRequest {
    ModelRequest {
        messages: vec![Message::User {
            content: "source input".into(),
        }],
        tools: vec![],
        settings,
    }
}
fn program(limits: Value) -> Value {
    json!({"source":{"kind":"inline","text":include_str!("wire.rhai")},"capabilities":{"streaming":true,"image_input":true,"structured_output":true},"limits":limits})
}
fn connection(url: &str) -> Value {
    json!({"base_url":url,"models":["wire"],"allow_insecure_http":true,"max_concurrency":1,
        "header_credentials":{"authorization":{"reference":"API_KEY","prefix":"Bearer "}},
        "endpoint_limits":{"wire":{"max_input_tokens":10,"max_output_tokens":20}}})
}
fn build(url: &str, authority: Arc<Authority>, limits: Value) -> Arc<dyn Model> {
    build_config(connection(url), authority, limits)
}
fn build_config(config: Value, authority: Arc<Authority>, limits: Value) -> Arc<dyn Model> {
    build_with_factory(config, ConnectionFactory::new(authority).unwrap(), limits)
}
fn build_resilient(config: Value, authority: Arc<Authority>, limits: Value) -> Arc<dyn Model> {
    build_with_factory(
        config,
        ConnectionFactory::resilient(authority).unwrap(),
        limits,
    )
}
fn build_with_factory(config: Value, factory: ConnectionFactory, limits: Value) -> Arc<dyn Model> {
    let protocol = ProtocolFactory::trusted()
        .build(&program(limits), &BTreeMap::new())
        .unwrap();
    let connection = factory.build(&config, &BTreeMap::new()).unwrap();
    match ProgrammedModelFactory::default()
        .build(
            &json!({"model":"wire"}),
            &BTreeMap::from([
                ("protocol".into(), protocol),
                ("connection".into(), connection),
            ]),
        )
        .unwrap()
    {
        ModuleInstance::Model(model) => model,
        _ => panic!("model kind"),
    }
}

#[tokio::test]
async fn resilient_lifecycle_separates_phase_limits_from_optional_total_deadline() {
    let wire = server().await;
    let creds = authority();
    let mut config = connection(&wire.url);
    config["headers_timeout_ms"] = json!(100);
    config["first_body_timeout_ms"] = json!(100);
    config["idle_timeout_ms"] = json!(100);
    let model = build_resilient(config.clone(), creds.clone(), json!({}));
    let started = std::time::Instant::now();
    model
        .complete(
            request(json!({"scenario":"heartbeats"})),
            &RunContext::default(),
        )
        .await
        .unwrap();
    assert!(started.elapsed() > Duration::from_millis(200));
    for (scenario, expected) in [
        ("slow_headers", "headers_deadline"),
        ("slow_first_body", "first_body_deadline"),
        ("pending", "idle_deadline"),
    ] {
        assert_eq!(
            code(
                model
                    .complete(
                        request(json!({"scenario":scenario})),
                        &RunContext::default()
                    )
                    .await
                    .unwrap_err()
            ),
            expected
        );
    }
    let started = std::time::Instant::now();
    let result = model
        .complete(
            request(json!({"scenario":"429_diagnostic_drip"})),
            &RunContext::default(),
        )
        .await;
    let Err(Error::ModelFailure(failure)) = result else {
        panic!("expected a terminal HTTP failure");
    };
    assert_eq!(failure.status, Some(429));
    assert_eq!(failure.retry_after_ms, Some(2000));
    assert!(failure.retryable);
    assert!(started.elapsed() < Duration::from_secs(2));
    // Explicit deadline on V2 remains an absolute bound across activity.
    config["timeout_ms"] = json!(180);
    let model = build_resilient(config, creds.clone(), json!({}));
    assert_eq!(
        code(
            model
                .complete(
                    request(json!({"scenario":"heartbeats"})),
                    &RunContext::default()
                )
                .await
                .unwrap_err()
        ),
        "deadline"
    );
    // Frozen V1 still honors the historical absolute deadline.
    let mut legacy = connection(&wire.url);
    legacy["timeout_ms"] = json!(180);
    legacy["idle_timeout_ms"] = json!(100);
    let model = build_config(legacy, creds, json!({}));
    let result = model
        .complete(
            request(json!({"scenario":"heartbeats"})),
            &RunContext::default(),
        )
        .await;
    assert!(
        result.is_err(),
        "V1 must not acquire the new no-total default"
    );
}
#[tokio::test]
#[ignore = "real 950-second wall-clock transport acceptance; run explicitly"]
async fn resilient_real_long_queue_heartbeats_exceed_legacy_deadline() {
    let wire = server().await;
    let model = build_resilient(connection(&wire.url), authority(), json!({}));
    let started = std::time::Instant::now();
    model
        .complete(
            request(json!({"scenario":"long_heartbeats"})),
            &RunContext::default(),
        )
        .await
        .unwrap();
    assert!(started.elapsed() >= Duration::from_secs(900));
    assert_eq!(wire.observed.requests.lock().unwrap().len(), 1);
}
#[tokio::test]
async fn idle_deadline_input_caps_and_unavailable_credentials_are_enforced() {
    let server = server().await;
    let authority = authority();
    let mut config = connection(&server.url);
    config["idle_timeout_ms"] = json!(20);
    let model = build_config(config, authority.clone(), json!({"max_input_bytes":256}));
    let mut large = request(json!({}));
    large.messages = vec![Message::User {
        content: "x".repeat(1024),
    }];
    assert_eq!(
        code(
            model
                .complete(large, &RunContext::default())
                .await
                .unwrap_err()
        ),
        "json_byte_limit"
    );
    assert_eq!(authority.reads.load(Ordering::SeqCst), 0);
    assert!(server.observed.requests.lock().unwrap().is_empty());
    // Use normal input/state limits for the pending response's bookkeeping.
    let mut config = connection(&server.url);
    config["idle_timeout_ms"] = json!(20);
    let model = build_config(config, authority.clone(), json!({}));
    assert_eq!(
        code(
            model
                .complete(
                    request(json!({"scenario":"pending"})),
                    &RunContext::default()
                )
                .await
                .unwrap_err()
        ),
        "idle_deadline"
    );
    assert_eq!(server.observed.requests.lock().unwrap().len(), 1);
    *authority.value.lock().unwrap() = "".into();
    assert_eq!(
        code(
            model
                .complete(request(json!({"mode":"json"})), &RunContext::default())
                .await
                .unwrap_err()
        ),
        "credential_unavailable"
    );
    *authority.value.lock().unwrap() = "canary\r\ninvalid-header".into();
    let error = model
        .complete(request(json!({"mode":"json"})), &RunContext::default())
        .await
        .unwrap_err();
    assert!(!error.to_string().contains("canary"));
    assert_eq!(code(error), "credential_header");
    assert_eq!(server.observed.requests.lock().unwrap().len(), 1);
    *authority.value.lock().unwrap() = "recovered-token".into();
    model
        .complete(request(json!({"mode":"json"})), &RunContext::default())
        .await
        .unwrap();
    assert_eq!(server.observed.requests.lock().unwrap().len(), 2);
}
#[tokio::test]
async fn governed_local_request_failure_releases_the_entire_transport_bound() {
    use nofy_agent_runtime::{
        AgentBuilder, Components, RunInput, Settings, StaticPrompt, governance::*,
    };
    let wire = server().await;
    let credentials = authority();
    let mut connection = connection(&wire.url);
    connection["endpoint_limits"]["wire"] =
        json!({"max_input_tokens":262144,"max_output_tokens":12288});
    let model = build_config(connection, credentials.clone(), json!({"max_requests":1}));
    let store = Arc::new(InMemoryBudgetStore::default());
    let resource = InstalledBudget::install(
        store.clone(),
        BudgetLimits::default(),
        "transport-budget",
        1,
    )
    .unwrap();
    let profile = Arc::new(
        GovernanceProfile::new(
            Arc::new(resource),
            BudgetLimits::default(),
            ModelRetryPolicy::default(),
        )
        .unwrap(),
    );
    let mut parts = Components::default();
    parts.models.insert("wire".into(), model);
    parts.prompts.insert(
        "prompt".into(),
        Arc::new(StaticPrompt("measure dispatch".into())),
    );
    let agent = AgentBuilder::new("transport-budget")
        .model("wire")
        .prompt("prompt")
        .settings(Settings {
            model: json!({"mode":"invalid-exchange-mode"}),
            ..Default::default()
        })
        .compile(&parts)
        .unwrap()
        .with_governance(profile.clone());
    let result = agent
        .invoke(
            RunInput::new("one request"),
            RunContext::new("thread", "root"),
        )
        .await;
    assert!(
        matches!(result, Err(Error::ModelFailure(ref f)) if f.code.as_deref()==Some("request_contract")),
        "{result:?}"
    );
    assert!(wire.observed.requests.lock().unwrap().is_empty());
    assert_eq!(credentials.reads.load(Ordering::SeqCst), 0);
    let page = store
        .inspect(&BudgetScope {
            root_run_id: "root".into(),
            identity: profile.identity().into(),
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(page.used.steps, 1);
    assert_eq!(
        (
            page.used.model_calls,
            page.used.input_tokens,
            page.used.output_tokens
        ),
        (0, 0, 0)
    );
    assert_eq!(page.reserved, BudgetCost::default());
    assert_eq!(page.active_operations, 0);
}

fn authority() -> Arc<Authority> {
    Arc::new(Authority {
        reads: AtomicUsize::new(0),
        value: Mutex::new("first-token".into()),
    })
}
#[tokio::test]
async fn cancellation_before_start_or_while_queued_is_not_reported_as_truncated_completion() {
    let server = server().await;
    let authority = authority();
    let model = build(&server.url, authority.clone(), json!({}));
    let cancelled = RunContext::default();
    cancelled.cancel.cancel();
    let error = model
        .complete(request(json!({})), &cancelled)
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Cancelled), "{error:?}");
    assert_eq!(authority.reads.load(Ordering::SeqCst), 0);
    let mut first = model
        .stream(
            request(json!({"scenario":"pending"})),
            &RunContext::default(),
        )
        .await
        .unwrap();
    first.next().await.unwrap().unwrap();
    let queued = RunContext::default();
    let mut second = model
        .stream(request(json!({"mode":"json"})), &queued)
        .await
        .unwrap();
    queued.cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(5), second.next())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
    assert_eq!(server.observed.requests.lock().unwrap().len(), 1);
    drop(first);
    drop(second);
    tokio::time::timeout(
        Duration::from_secs(5),
        model.complete(request(json!({"mode":"json"})), &RunContext::default()),
    )
    .await
    .unwrap()
    .unwrap();
}
fn code(error: Error) -> String {
    match error {
        Error::ModelFailure(failure) => failure.code.unwrap_or(failure.category),
        other => panic!("{other}"),
    }
}

#[tokio::test]
async fn streamed_reasoning_tool_arguments_opaque_history_and_live_secret_rotation() {
    let server = server().await;
    let authority = authority();
    let model = build(&server.url, authority.clone(), json!({}));
    assert_eq!(authority.reads.load(Ordering::SeqCst), 0);
    assert!(server.observed.requests.lock().unwrap().is_empty());
    let mut stream = model
        .stream(request(json!({})), &RunContext::default())
        .await
        .unwrap();
    let mut deltas = vec![];
    let mut completed = vec![];
    while let Some(chunk) = stream.next().await {
        match chunk.unwrap() {
            ModelChunk::Delta(delta) => deltas.push(delta),
            ModelChunk::Completed(response) => completed.push(response),
        }
    }
    assert_eq!(deltas.len(), 4);
    assert!(matches!(&deltas[0],ModelDelta::Reasoning {text} if text=="think"));
    assert!(matches!(&deltas[2],ModelDelta::ToolCall {arguments:Some(args),..} if args=="\"a\"}"));
    assert_eq!(completed.len(), 1);
    let response = &completed[0];
    assert_eq!(response.output, "中");
    assert_eq!((response.input_tokens, response.output_tokens), (3, 2));
    assert_eq!(response.tool_calls[0].arguments, json!({"path":"a"}));
    assert_eq!(response.info.provider["wire"], "preserved");
    assert_eq!(model.calls_used(response), Some(1));
    model
        .validate_live_history(&response.messages)
        .await
        .unwrap();
    assert!(
        model
            .validate_live_history(&[Message::Opaque {
                provider: "foreign".into(),
                value: json!({})
            }])
            .await
            .is_err()
    );
    *authority.value.lock().unwrap() = "rotated-token".into();
    model
        .complete(request(json!({"mode":"json"})), &RunContext::default())
        .await
        .unwrap();
    let requests = server.observed.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].0["authorization"], "Bearer first-token");
    assert_eq!(requests[1].0["authorization"], "Bearer rotated-token");
    for (headers, body) in requests.iter() {
        assert!(!headers.contains_key("user-agent"));
        assert!(
            !headers
                .keys()
                .any(|name| name.as_str().starts_with("x-nofy"))
        );
        assert_eq!(body["request"]["messages"][0]["content"], "source input");
        assert!(!body.to_string().contains("token"));
    }
}
#[tokio::test]
async fn explicit_followups_have_aggregate_budget_and_no_hidden_retries() {
    let server = server().await;
    let model = build(&server.url, authority(), json!({"max_requests":2}));
    let request = request(json!({"mode":"json","next":true}));
    let bounds = model
        .request_bound(&request, &RunContext::default())
        .await
        .unwrap();
    assert_eq!(
        (
            bounds.max_calls,
            bounds.max_input_tokens,
            bounds.max_output_tokens
        ),
        (2, Some(20), Some(40))
    );
    let response = model
        .complete(request, &RunContext::default())
        .await
        .unwrap();
    assert_eq!(response.output, "中文");
    assert_eq!((response.input_tokens, response.output_tokens), (6, 4));
    assert_eq!(model.calls_used(&response), Some(2));
    assert_eq!(server.observed.requests.lock().unwrap().len(), 2);
    let error = model
        .complete(
            crate::request(json!({"mode":"json","next":true,"repeat":true})),
            &RunContext::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(code(error), "request_count");
    assert_eq!(server.observed.requests.lock().unwrap().len(), 4);
}
#[tokio::test]
async fn truncation_frame_count_response_caps_and_path_escape_fail_closed() {
    let server = server().await;
    for (settings, limits, expected) in [
        (
            json!({"scenario":"truncated"}),
            json!({}),
            "truncated_stream",
        ),
        (json!({}), json!({"max_frames":1}), "frame_count"),
        (
            json!({"scenario":"huge"}),
            json!({"max_frame_bytes":256}),
            "frame_limit",
        ),
        (
            json!({"scenario":"huge"}),
            json!({"max_response_bytes":256}),
            "response_limit",
        ),
        (
            json!({"path":"https://elsewhere.invalid/"}),
            json!({}),
            "endpoint_escape",
        ),
        (json!({"path":"../escape"}), json!({}), "endpoint_escape"),
        (
            json!({"path":"%2e%2e/escape"}),
            json!({}),
            "endpoint_escape",
        ),
    ] {
        let model = build(&server.url, authority(), limits);
        let error = model
            .complete(request(settings), &RunContext::default())
            .await
            .unwrap_err();
        assert_eq!(code(error), expected);
    }
    assert_eq!(server.observed.requests.lock().unwrap().len(), 4);
}
#[tokio::test]
async fn errors_do_not_leak_bodies_or_follow_redirects() {
    let server = server().await;
    let model = build(&server.url, authority(), json!({}));
    let error = model
        .complete(request(json!({"scenario":"429"})), &RunContext::default())
        .await
        .unwrap_err();
    assert!(!error.to_string().contains("must-not-appear"));
    match error {
        Error::ModelFailure(failure) => {
            assert_eq!(failure.status, Some(429));
            assert!(failure.retryable);
            assert_eq!(failure.retry_after_ms, Some(2000));
        }
        other => panic!("{other}"),
    }
    let error = model
        .complete(
            request(json!({"scenario":"redirect"})),
            &RunContext::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error,Error::ModelFailure(failure) if failure.status==Some(307)));
    assert_eq!(server.observed.requests.lock().unwrap().len(), 2);
}
#[tokio::test]
async fn stream_drop_and_explicit_cancellation_retire_real_http_work_and_release_admission() {
    let server = server().await;
    let model = build(&server.url, authority(), json!({}));
    for explicit in [false, true] {
        let context = RunContext::default();
        let mut stream = model
            .stream(request(json!({"scenario":"pending"})), &context)
            .await
            .unwrap();
        assert!(matches!(
            stream.next().await.unwrap().unwrap(),
            ModelChunk::Delta(_)
        ));
        if explicit {
            context.cancel.cancel();
            assert!(matches!(
                stream.next().await.unwrap(),
                Err(Error::Cancelled)
            ));
        }
        drop(stream);
        tokio::time::timeout(
            Duration::from_secs(5),
            model.complete(request(json!({"mode":"json"})), &RunContext::default()),
        )
        .await
        .unwrap()
        .unwrap();
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while server.observed.dropped.load(Ordering::SeqCst) != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}
#[test]
fn declarations_reject_ambient_auth_unknown_fields_duplicate_headers_and_wrong_dependencies() {
    let factory = ConnectionFactory::new(authority()).unwrap();
    for patch in [
        json!({"api_key":"secret"}),
        json!({"headers":{"authorization":"secret"}}),
        json!({"headers":{"X-Test":"one","x-test":"two"}}),
        json!({"headers":{"host":"escape"}}),
        json!({"base_url":"http://example.invalid/","allow_insecure_http":false}),
        json!({"base_url":"https://user:secret@example.invalid/"}),
        json!({"tls":{"identity_ref":"bad-ref"}}),
        json!({"proxy_url":"http://user:secret@proxy.invalid/"}),
    ] {
        let mut config = connection("https://example.invalid/v1/");
        config
            .as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        assert!(factory.build(&config, &BTreeMap::new()).is_err(), "{patch}");
    }
    let plain = connection("https://example.invalid/v1/");
    let a = factory.build(&plain, &BTreeMap::new()).unwrap();
    let b = factory.build(&plain, &BTreeMap::new()).unwrap();
    match (&a, &b) {
        (ModuleInstance::Resource(a), ModuleInstance::Resource(b)) => {
            assert_eq!(a.identity(), b.identity())
        }
        _ => panic!("resource kind"),
    }
    assert!(
        ProgrammedModelFactory::default()
            .build(
                &json!({"model":"wire"}),
                &BTreeMap::from([("protocol".into(), a.clone()), ("connection".into(), a)])
            )
            .is_err()
    );
    let mut invalid = program(json!({}));
    invalid["source"]["text"] = json!("eval(\"1\")");
    assert!(
        ProtocolFactory::trusted()
            .build(&invalid, &BTreeMap::new())
            .is_err()
    );
}
#[tokio::test]
async fn operation_limits_stop_programs_before_network_and_do_not_poison_following_calls() {
    let server = server().await;
    let source = "if args.phase == \"history\" {return true;} let n=0; while true {n+=1;}";
    let config = json!({"source":{"kind":"inline","text":source},"capabilities":{},"limits":{"max_step_operations":1000}});
    let protocol = ProtocolFactory::trusted()
        .build(&config, &BTreeMap::new())
        .unwrap();
    let connection = ConnectionFactory::new(authority())
        .unwrap()
        .build(&connection(&server.url), &BTreeMap::new())
        .unwrap();
    let factory = ProgrammedModelFactory::default();
    let model = match factory
        .build(
            &json!({"model":"wire"}),
            &BTreeMap::from([
                ("protocol".into(), protocol),
                ("connection".into(), connection),
            ]),
        )
        .unwrap()
    {
        ModuleInstance::Model(model) => model,
        _ => panic!("model kind"),
    };
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        model.complete(request(json!({})), &RunContext::default()),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(code(error), "program");
    assert!(server.observed.requests.lock().unwrap().is_empty());
    build(&server.url, authority(), json!({}))
        .complete(request(json!({"mode":"json"})), &RunContext::default())
        .await
        .unwrap();
}

#[tokio::test]
async fn long_sse_stream_keeps_exact_fidelity_with_stateful_worker() {
    const FRAME_COUNT: usize = 3000;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/", listener.local_addr().unwrap());
    let router = Router::new().route(
        "/v1/chat/completions",
        post(|Json(_body): Json<Value>| async move {
            let mut events = Vec::with_capacity(FRAME_COUNT + 3);
            for i in 0..FRAME_COUNT {
                let piece = format!("t{i:04}-");
                let payload = json!({
                    "id": "chat-long",
                    "choices": [{"index": 0, "delta": {"content": piece}, "finish_reason": null}]
                });
                events.push(Ok::<_, Infallible>(
                    Event::default().event("message").data(payload.to_string()),
                ));
            }
            events.push(Ok::<_, Infallible>(
                Event::default()
                    .event("message")
                    .data(
                        json!({"id":"chat-long","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]})
                            .to_string(),
                    ),
            ));
            events.push(Ok::<_, Infallible>(
                Event::default()
                    .event("message")
                    .data(
                        json!({"id":"chat-long","choices":[],"usage":{"prompt_tokens":100,"completion_tokens":FRAME_COUNT}})
                            .to_string(),
                    ),
            ));
            events.push(Ok::<_, Infallible>(
                Event::default().event("message").data("[DONE]"),
            ));
            Sse::new(futures::stream::iter(events)).into_response()
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let source = format!(
        "{}\n{}",
        include_str!("../../../modules/models/chat-completions/common.rhai"),
        include_str!("../../../modules/models/chat-completions/chat_completions.rhai")
    );
    let proto_cfg = json!({
        "source": {"kind": "inline", "text": source},
        "capabilities": {"streaming": true, "image_input": true, "structured_output": true},
        "limits": {"max_operations": 50_000_000, "max_frames": 10_000}
    });
    let conn_cfg = json!({
        "base_url": url,
        "models": ["long-model"],
        "allow_insecure_http": true,
        "max_concurrency": 2
    });
    let expected_output: String = (0..FRAME_COUNT).map(|i| format!("t{i:04}-")).collect();
    let prompt = "context ".repeat(4096);

    // Stateful O(N) streaming path with 3,000 SSE frames + ~32 KiB initial prompt.
    let stateful_proto = ProtocolFactory::trusted()
        .build(&proto_cfg, &BTreeMap::new())
        .unwrap();
    let stateful_conn = ConnectionFactory::new(authority())
        .unwrap()
        .build(&conn_cfg, &BTreeMap::new())
        .unwrap();
    let ModuleInstance::Model(stateful_model) = ProgrammedModelFactory::default()
        .build(
            &json!({"model": "long-model"}),
            &BTreeMap::from([
                ("protocol".into(), stateful_proto),
                ("connection".into(), stateful_conn),
            ]),
        )
        .unwrap()
    else {
        panic!("model");
    };
    let req = ModelRequest {
        messages: vec![Message::User { content: prompt }],
        tools: vec![],
        settings: json!({"stream": true}),
    };
    let started = std::time::Instant::now();
    let mut stream = stateful_model
        .stream(req, &RunContext::default())
        .await
        .unwrap();
    let mut streamed_text = String::new();
    let mut delta_count = 0usize;
    let mut completed = None;
    while let Some(chunk) = stream.next().await {
        match chunk.unwrap() {
            ModelChunk::Delta(ModelDelta::Text { text }) => {
                streamed_text.push_str(&text);
                delta_count += 1;
            }
            ModelChunk::Delta(_) => {}
            ModelChunk::Completed(response) => completed = Some(response),
        }
    }
    let elapsed = started.elapsed();
    let stateful_response = completed.expect("completed response");
    assert_eq!(delta_count, FRAME_COUNT);
    assert_eq!(streamed_text, expected_output);
    assert_eq!(stateful_response.output, expected_output);
    assert_eq!(
        (
            stateful_response.input_tokens,
            stateful_response.output_tokens
        ),
        (100, FRAME_COUNT as u64)
    );
    assert!(
        elapsed < Duration::from_secs(15),
        "3,000-frame stateful SSE stream took too long: {elapsed:?}"
    );
    task.abort();
}
