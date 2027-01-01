use axum::{
    Json, Router,
    extract::{Path, State},
    response::{
        IntoResponse, Response,
        sse::{Event, Sse},
    },
    routing::post,
};
use futures::StreamExt;
use nofy_agent_executors::models::declarative::{
    ConnectionFactory, ProgrammedModelFactory, ProtocolFactory,
};
use nofy_agent_runtime::{
    Error, Message, Model, ModelChunk, ModelDelta, ModelRequest, RunContext,
    artifact::ArtifactFactory,
    credentials::CredentialProvider,
    registry::{ModuleFactory, ModuleInstance},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    convert::Infallible,
    sync::{Arc, Mutex},
};

enum Wire {
    Json(Value),
    #[cfg(feature = "rhai")]
    RecallMedia,
    Sse(Vec<(String, String)>),
    Error(u16, Value),
    Wait(Arc<tokio::sync::Notify>),
    Broken,
    BrokenAfter(String),
}
#[derive(Default)]
struct Capture {
    plans: Mutex<VecDeque<Wire>>,
    requests: Mutex<Vec<(String, Value)>>,
}
async fn provider(
    Path(path): Path<String>,
    State(capture): State<Arc<Capture>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if path == "messages" {
        assert_eq!(headers["anthropic-version"], "2023-06-01");
        assert_eq!(headers["x-api-key"], "private-profile-token");
    } else {
        assert_eq!(headers["authorization"], "Bearer private-profile-token");
    }
    assert!(!body.to_string().contains("private-profile-token"));
    capture.requests.lock().unwrap().push((path, body));
    let wire = capture
        .plans
        .lock()
        .unwrap()
        .pop_front()
        .expect("unexpected extra physical model request");
    match wire {
        Wire::Json(value) => Json(value).into_response(),
        #[cfg(feature = "rhai")]
        Wire::RecallMedia => {
            let requests = capture.requests.lock().unwrap();
            let body = requests.last().unwrap().1.to_string();
            let digest = body
                .split("original source ")
                .skip(1)
                .find_map(|rest| {
                    let candidate = rest.get(..64)?;
                    candidate
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit())
                        .then_some(candidate)
                })
                .expect("certified source in working note");
            let args = json!({"operation":"media","source_digest":digest,"message_offset":0});
            let mut response = chat("");
            response["choices"][0]["message"]["tool_calls"] = json!([{"id":"recall-original","type":"function","function":{"name":"context_evidence","arguments":args.to_string()}}]);
            response["choices"][0]["finish_reason"] = json!("tool_calls");
            Json(response).into_response()
        }
        Wire::Error(status, value) => (
            axum::http::StatusCode::from_u16(status).unwrap(),
            Json(value),
        )
            .into_response(),
        Wire::Wait(gate) => {
            gate.notified().await;
            Json(chat("late")).into_response()
        }
        wire @ (Wire::Broken | Wire::BrokenAfter(_)) => {
            let body = match wire {
                Wire::BrokenAfter(body) => axum::body::Bytes::from(body),
                _ => axum::body::Bytes::from_static(b"data: "),
            };
            let stream = futures::stream::once(async move { Ok::<_, std::io::Error>(body) }).chain(
                futures::stream::once(async {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    Err(std::io::Error::other("fixture connection closed"))
                }),
            );
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                axum::body::Body::from_stream(stream),
            )
                .into_response()
        }
        Wire::Sse(frames) => {
            Sse::new(futures::stream::iter(frames.into_iter().map(
                |(event, data)| Ok::<_, Infallible>(Event::default().event(event).data(data)),
            )))
            .into_response()
        }
    }
}
struct Server {
    url: String,
    capture: Arc<Capture>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn server(plans: Vec<Wire>) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/", listener.local_addr().unwrap());
    let capture = Arc::new(Capture {
        plans: Mutex::new(plans.into()),
        ..Default::default()
    });
    let router = Router::new()
        .route("/v1/{*path}", post(provider))
        .with_state(capture.clone());
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Server { url, capture, task }
}
struct Credentials;
#[async_trait::async_trait]
impl CredentialProvider for Credentials {
    fn identity(&self) -> &str {
        "profile-authority"
    }
    async fn resolve(&self, reference: &str) -> Result<Option<String>, Error> {
        assert_eq!(reference, "MODEL_KEY");
        Ok(Some("private-profile-token".into()))
    }
}
fn manifest() -> Value {
    json!({
        "schema_version": 1,
        "profiles": {
            "chat_completions": {
                "protocol": {
                    "source": {"kind": "artifact", "entries": ["common.rhai", "chat_completions.rhai"], "settings_schema": "parameters.schema.json"},
                    "stream_retained_keys": ["request","trail"],
                    "request_message_projection":true,
                    "capabilities": {"streaming": true, "image_input": true, "structured_output": true},
                    "limits": {"max_requests": 8,"max_eval_memory_bytes":134217728}
                },
                "connection": {"headers": {}, "header_credentials": {"authorization": {"reference": "MODEL_KEY", "prefix": "Bearer "}}}
            },
            "responses": {
                "protocol": {
                    "source": {"kind": "artifact", "entries": ["common.rhai", "responses.rhai"], "settings_schema": "parameters.schema.json"},
                    "capabilities": {"streaming": true, "image_input": true, "structured_output": true},
                    "limits": {"max_requests": 8}
                },
                "connection": {"headers": {}, "header_credentials": {"authorization": {"reference": "MODEL_KEY", "prefix": "Bearer "}}}
            },
            "messages": {
                "protocol": {
                    "source": {"kind": "artifact", "entries": ["common.rhai", "messages.rhai"], "settings_schema": "parameters.schema.json"},
                    "capabilities": {"streaming": true, "image_input": true, "structured_output": true},
                    "limits": {"max_requests": 8}
                },
                "connection": {"headers": {"anthropic-version": "2023-06-01"}, "header_credentials": {"x-api-key": {"reference": "MODEL_KEY", "prefix": ""}}}
            }
        }
    })
}
fn declarations(profile: &str) -> (Value, Value) {
    let bundle = json!({"schema_version":1,"files":{
        "common.rhai":include_str!("../../../modules/models/chat-completions/common.rhai"),
        "chat_completions.rhai":include_str!("../../../modules/models/chat-completions/chat_completions.rhai"),
        "responses.rhai":include_str!("../../../modules/models/responses/responses.rhai"),
        "messages.rhai":include_str!("../../../modules/models/messages/messages.rhai"),
        "parameters.schema.json":include_str!("../../../modules/models/chat-completions/parameters.schema.json")}});
    (
        json!({"bundle":bundle}),
        manifest()["profiles"][profile]["protocol"].clone(),
    )
}
fn select_native_control(profile: &str, artifact: &mut Value, config: &mut Value) {
    if std::env::var_os("NOFY_TEST_NATIVE_CONTROL").is_some()
        || (profile == "chat_completions"
            && std::env::var_os("NOFY_TEST_CHAT_CONTROL_NATIVE").is_some())
    {
        let schema = artifact["bundle"]["files"]["parameters.schema.json"].clone();
        artifact["bundle"]["files"] = json!({"parameters.schema.json":schema});
        config["source"] = json!({"kind":"native","settings_schema":"parameters.schema.json"});
        config["native_codec"] = json!(match profile {
            "chat_completions" => "chat_completions_v2",
            "responses" => "responses_v2",
            "messages" => "messages_v3",
            _ => unreachable!("test profile"),
        });
        config["request_message_projection"] = json!(true);
    }
}
fn model(url: &str, profile: &str) -> Arc<dyn Model> {
    model_with_endpoint(url, profile, None)
}
fn model_with_endpoint(url: &str, profile: &str, endpoint: Option<(u64, u64)>) -> Arc<dyn Model> {
    model_with_control(url, profile, endpoint, false)
}
fn model_with_control(
    url: &str,
    profile: &str,
    endpoint: Option<(u64, u64)>,
    force_native: bool,
) -> Arc<dyn Model> {
    let (mut artifact, mut config) = declarations(profile);
    if force_native {
        let schema = artifact["bundle"]["files"]["parameters.schema.json"].clone();
        artifact["bundle"]["files"] = json!({"parameters.schema.json":schema});
        config["source"] = json!({"kind":"native","settings_schema":"parameters.schema.json"});
        config["native_codec"] = json!(match profile {
            "chat_completions" => "chat_completions_v2",
            "responses" => "responses_v2",
            "messages" => "messages_v3",
            _ => unreachable!("test profile"),
        });
        config["request_message_projection"] = json!(true);
    } else {
        select_native_control(profile, &mut artifact, &mut config);
    }
    let artifact = ArtifactFactory.build(&artifact, &BTreeMap::new()).unwrap();
    let protocol = ProtocolFactory::trusted()
        .build(&config, &BTreeMap::from([("artifact".into(), artifact)]))
        .unwrap();
    let mut config = manifest()["profiles"][profile]["connection"].clone();
    config["base_url"] = json!(url);
    config["allow_insecure_http"] = json!(true);
    config["models"] = json!(["model"]);
    if let Some((input, output)) = endpoint {
        config["endpoint_limits"] =
            json!({"model":{"max_input_tokens":input,"max_output_tokens":output}});
    }
    let connection = ConnectionFactory::new(Arc::new(Credentials))
        .unwrap()
        .build(&config, &BTreeMap::new())
        .unwrap();
    match ProgrammedModelFactory::default()
        .build(
            &json!({"model":"model"}),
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
fn request(settings: Value) -> ModelRequest {
    ModelRequest {
        messages: vec![Message::User {
            content: "question".into(),
        }],
        tools: vec![],
        settings,
    }
}
fn chat(text: &str) -> Value {
    json!({"id":"chat_1","model":"model","choices":[{"index":0,"message":{"role":"assistant","content":text},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2}})
}

#[tokio::test]
async fn chat_projected_large_prefix_is_exact_in_every_physical_retry() {
    let mut incomplete = chat("");
    incomplete["choices"][0]["finish_reason"] = json!("length");
    let server = server(vec![Wire::Json(incomplete), Wire::Json(chat("complete"))]).await;
    let model = model(&server.url, "chat_completions");
    let mut req =
        request(json!({"stream":false,"max_output_tokens":12288,"completion_length_retries":1}));
    req.messages.clear();
    for i in 0..100 {
        req.messages.push(Message::User {
            content: format!("input {i}: {}", "source evidence ".repeat(150)),
        });
        req.messages.push(Message::Opaque{provider:"openai.chat_completions/v1".into(),value:json!({"role":"assistant","content":format!("answer {i}"),"reasoning_content":"native continuity ".repeat(150)})});
    }
    let response = model
        .complete(req.clone(), &RunContext::default())
        .await
        .unwrap();
    assert_eq!(response.output, "complete");
    assert_eq!((response.input_tokens, response.output_tokens), (6, 4));
    let captured = server.capture.requests.lock().unwrap();
    assert_eq!(captured.len(), 2);
    let first = captured[0].1["messages"].as_array().unwrap();
    let second = captured[1].1["messages"].as_array().unwrap();
    assert_eq!(first.len(), 200);
    assert_eq!(second.len(), 201);
    assert!(
        first.as_slice() == &second[..200],
        "physical retry must retain byte-equivalent original history"
    );
    for (canon, wire) in req.messages.iter().zip(first) {
        let expected = match canon {
            Message::User { content } => json!({"role":"user","content":content}),
            Message::Opaque { value, .. } => value.clone(),
            _ => unreachable!(),
        };
        assert!(
            *wire == expected,
            "ordered message projection changed an original"
        );
    }
    assert!(
        second.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("previous response exceeded")
    );
}

#[tokio::test]
async fn native_hosted_tools_preserve_wire_items_and_messages_continue_pause_turn() {
    let mut native = response("answer");
    native["output"].as_array_mut().unwrap().insert(0,json!({"type":"web_search_call","id":"search-1","status":"completed","action":{"type":"search","query":"query"}}));
    let server = server(vec![Wire::Json(native)]).await;
    let response = model(&server.url, "responses")
        .complete(
            request(json!({"stream":false,"hosted_tools":[{"type":"web_search"}]})),
            &RunContext::default(),
        )
        .await
        .unwrap();
    assert!(response.tool_calls.is_empty());
    assert!(
        serde_json::to_string(&response.messages)
            .unwrap()
            .contains("web_search_call")
    );
    assert_eq!(
        server.capture.requests.lock().unwrap()[0].1["tools"][0]["type"],
        "web_search"
    );
    let paused = json!({"id":"pause-1","role":"assistant","type":"message","content":[{"type":"server_tool_use","id":"search-1","name":"web_search","input":{"query":"query"}},{"type":"web_search_tool_result","tool_use_id":"search-1","content":[]}],"stop_reason":"pause_turn","usage":{"input_tokens":3,"output_tokens":2}});
    let server = self::server(vec![Wire::Json(paused), Wire::Json(message("answer"))]).await;
    let model = model(&server.url, "messages");
    let req = request(
        json!({"stream":false,"hosted_tools":[{"type":"web_search_20250305","name":"web_search"}],"hosted_tool_rounds":1}),
    );
    assert_eq!(
        model
            .request_bound(&req, &RunContext::default())
            .await
            .unwrap()
            .max_calls,
        2
    );
    let response = model.complete(req, &RunContext::default()).await.unwrap();
    assert!(response.tool_calls.is_empty());
    assert_eq!(response.input_tokens, 6);
    assert_eq!(response.output_tokens, 4);
    assert!(
        serde_json::to_string(&response.messages)
            .unwrap()
            .contains("server_tool_use")
    );
    let requests = server.capture.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].1["messages"][1]["content"][0]["type"],
        "server_tool_use"
    );
}
#[tokio::test]
async fn image_fallback_reserves_two_attempts_and_preserves_original_input() {
    let server = server(vec![
        Wire::Error(
            415,
            json!({"error":{"code":"unsupported_image","message":"image rejected"}}),
        ),
        Wire::Json(response("text answer")),
    ])
    .await;
    let wrapped = nofy_agent_runtime::model::image_fallback::ImageFallbackFactory
        .build(
            &json!({}),
            &BTreeMap::from([(
                "model".into(),
                ModuleInstance::Model(model(&server.url, "responses")),
            )]),
        )
        .unwrap();
    let ModuleInstance::Model(wrapped) = wrapped else {
        panic!("model")
    };
    let mut req = request(json!({"stream":false}));
    req.messages = vec![Message::UserParts {
        content: vec![
            nofy_agent_runtime::InputPart::Text {
                text: "describe".into(),
            },
            nofy_agent_runtime::InputPart::Image {
                url: "https://example.invalid/image.png".into(),
            },
        ],
    }];
    assert_eq!(
        wrapped
            .request_bound(&req, &RunContext::default())
            .await
            .unwrap()
            .max_calls,
        2
    );
    let result = wrapped
        .complete(req.clone(), &RunContext::default())
        .await
        .unwrap();
    assert_eq!(wrapped.calls_used(&result), Some(2));
    assert_eq!(result.info.provider["_image_fallback"]["removed_images"], 1);
    assert!(matches!(req.messages[0], Message::UserParts { .. }));
    let requests = server.capture.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].1["input"][0]["content"][1]["type"],
        "input_image"
    );
    assert_eq!(
        requests[1].1["input"][0]["content"][1]["type"],
        "input_text"
    );
}
#[tokio::test]
async fn confirmed_context_overflow_retries_one_tail_view_without_mutating_history() {
    let server = server(vec![
        Wire::Error(400, json!({"error":{"code":"context_length_exceeded"}})),
        Wire::Json(response("recovered")),
    ])
    .await;
    let ModuleInstance::Model(wrapped) =
        nofy_agent_runtime::model::image_fallback::ContextFallbackFactory
            .build(
                &json!({"keep_turns":1}),
                &BTreeMap::from([(
                    "model".into(),
                    ModuleInstance::Model(model(&server.url, "responses")),
                )]),
            )
            .unwrap()
    else {
        panic!("model")
    };
    let mut req = request(json!({"stream":false}));
    req.messages = vec![
        Message::System {
            content: "system invariant".into(),
        },
        Message::User {
            content: "old turn".repeat(100),
        },
        Message::Assistant {
            content: "old answer".into(),
            tool_calls: vec![],
        },
        Message::User {
            content: "current turn".into(),
        },
    ];
    assert_eq!(
        wrapped
            .request_bound(&req, &RunContext::default())
            .await
            .unwrap()
            .max_calls,
        2
    );
    let out = wrapped
        .complete(req.clone(), &RunContext::default())
        .await
        .unwrap();
    assert_eq!(out.output, "recovered");
    assert_eq!(wrapped.calls_used(&out), Some(2));
    assert_eq!(
        out.info.provider["_context_fallback"]["removed_messages"],
        2
    );
    assert_eq!(req.messages.len(), 4);
    let requests = server.capture.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let retry = requests[1].1["input"].to_string();
    assert!(retry.contains("system invariant") && retry.contains("current turn"));
    assert!(!retry.contains("old turn"));
    assert!(retry.contains("omitted"));
}
fn response(text: &str) -> Value {
    json!({"id":"resp_1","status":"completed","output":[{"type":"message","id":"msg_1","role":"assistant","content":[{"type":"output_text","text":text,"annotations":[]}]}],"usage":{"input_tokens":3,"output_tokens":2}})
}
fn message(text: &str) -> Value {
    json!({"id":"msg_1","type":"message","role":"assistant","model":"model","content":[{"type":"text","text":text}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2}})
}

#[tokio::test]
async fn all_profiles_compile_from_artifacts_and_accept_json_responses() {
    for (profile, value) in [
        ("chat_completions", chat("ok")),
        ("responses", response("ok")),
        ("messages", message("ok")),
    ] {
        let server = server(vec![Wire::Json(value)]).await;
        let model = model(&server.url, profile);
        let response = model
            .complete(request(json!({"stream":false})), &RunContext::default())
            .await
            .unwrap();
        assert_eq!(response.output, "ok");
        assert_eq!((response.input_tokens, response.output_tokens), (3, 2));
        model
            .validate_live_history(&response.messages)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn requested_output_cap_is_not_a_provider_token_guarantee() {
    for profile in ["chat_completions", "responses", "messages"] {
        let server = server(vec![]).await;
        let req =
            request(json!({"stream":false,"max_output_tokens":16,"completion_length_retries":1}));
        let unknown = model(&server.url, profile)
            .request_bound(&req, &RunContext::default())
            .await
            .unwrap();
        assert_eq!(
            (
                unknown.max_calls,
                unknown.max_input_tokens,
                unknown.max_output_tokens
            ),
            (2, None, None)
        );
        let known = model_with_endpoint(&server.url, profile, Some((256, 80)))
            .request_bound(&req, &RunContext::default())
            .await
            .unwrap();
        assert_eq!(
            (
                known.max_calls,
                known.max_input_tokens,
                known.max_output_tokens
            ),
            (2, Some(512), Some(160))
        );
        assert!(
            server.capture.requests.lock().unwrap().is_empty(),
            "bound is local; no tokenizer/provider calls"
        );
    }
}

#[tokio::test]
async fn default_metering_accepts_actual_usage_above_requested_cap_but_hard_authority_requires_bound()
 {
    use nofy_agent_runtime::{
        AgentBuilder, Components, RunInput, RunOutcome, Settings, StaticPrompt, governance::*,
    };
    for (limit, endpoint, expected_dispatch) in [
        (None, None, true),
        (Some(128), None, false),
        (Some(128), Some((32, 128)), false),
        (Some(256), Some((32, 128)), true),
    ] {
        let mut response = chat("answer");
        // A mock endpoint ignores the requested output size. The actual
        // provider meter, rather than the request option, is authoritative.
        response["usage"]["completion_tokens"] = json!(40);
        let server = server(vec![Wire::Json(response)]).await;
        let store = Arc::new(InMemoryBudgetStore::default());
        let resource = InstalledBudget::install(
            store.clone(),
            BudgetLimits {
                max_total_tokens: limit,
                ..Default::default()
            },
            "endpoint-proof",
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
        parts.models.insert(
            "model".into(),
            model_with_endpoint(&server.url, "chat_completions", endpoint),
        );
        parts
            .prompts
            .insert("prompt".into(), Arc::new(StaticPrompt("test".into())));
        let agent = AgentBuilder::new("endpoint-proof")
            .model("model")
            .prompt("prompt")
            .settings(Settings {
                model: json!({"stream":false,"max_output_tokens":16}),
                ..Default::default()
            })
            .compile(&parts)
            .unwrap()
            .with_governance(profile.clone());
        let outcome = agent
            .invoke(RunInput::new("question"), RunContext::new("thread", "root"))
            .await;
        assert_eq!(
            server.capture.requests.lock().unwrap().len(),
            usize::from(expected_dispatch)
        );
        if expected_dispatch {
            assert!(
                matches!(outcome, Ok(RunOutcome::Completed { .. })),
                "{outcome:?}"
            );
            let summary = store
                .inspect(&BudgetScope {
                    root_run_id: "root".into(),
                    identity: profile.identity().into(),
                })
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                (summary.used.input_tokens, summary.used.output_tokens),
                (3, 40)
            );
        } else if endpoint.is_none() {
            let Err(Error::Composition(reason)) = outcome else {
                panic!("missing guarantee must refuse before dispatch: {outcome:?}")
            };
            assert!(reason.contains("hard token budgets require"));
        } else {
            assert!(
                matches!(outcome, Ok(RunOutcome::BudgetExceeded { .. })),
                "{outcome:?}"
            );
        }
    }
}

#[tokio::test]
async fn chat_profile_json_native_history_and_ordinary_budget_are_real_artifact_driven() {
    let server = server(vec![Wire::Json(chat("answer")), Wire::Json(chat("next"))]).await;
    let model = model(&server.url, "chat_completions");
    let request = request(json!({"stream":false,"max_output_tokens":32}));
    let bound = model
        .request_bound(&request, &RunContext::default())
        .await
        .unwrap();
    assert_eq!(
        (
            bound.max_calls,
            bound.max_input_tokens,
            bound.max_output_tokens
        ),
        (1, None, None)
    );
    let response = model
        .complete(request.clone(), &RunContext::default())
        .await
        .unwrap();
    assert_eq!(response.output, "answer");
    assert_eq!((response.input_tokens, response.output_tokens), (3, 2));
    model
        .validate_live_history(&response.messages)
        .await
        .unwrap();
    let mut next = request;
    next.messages.extend(response.messages.clone());
    model.complete(next, &RunContext::default()).await.unwrap();
    let requests = server.capture.requests.lock().unwrap();
    assert_eq!(requests[0].0, "chat/completions");
    assert_eq!(requests[0].1["max_completion_tokens"], 32);
    assert_eq!(
        requests[1].1["messages"][1],
        json!({"role":"assistant","content":"answer"})
    );
    assert_eq!(model.calls_used(&response), Some(1));
}

fn frames(profile: &str, body: Value) -> Wire {
    let mut frames = Vec::new();
    let mut push = |kind: &str, value: Value| frames.push((kind.to_owned(), value.to_string()));
    match profile {
        "chat_completions" => {
            let mut delta = body["choices"][0]["message"].clone();
            let calls = delta
                .as_object_mut()
                .unwrap()
                .remove("tool_calls")
                .unwrap_or(json!([]));
            push(
                "message",
                json!({"choices":[{"index":0,"delta":delta,"finish_reason":null}]}),
            );
            for (index, invocation) in calls.as_array().unwrap().iter().enumerate() {
                let arguments = invocation["function"]["arguments"].as_str().unwrap();
                push(
                    "message",
                    json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":index,"id":invocation["id"],"type":"function","function":{"name":invocation["function"]["name"],"arguments":"{"}}]}}]}),
                );
                push(
                    "message",
                    json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":index,"function":{"arguments":arguments.strip_prefix('{').unwrap()}}]}}]}),
                );
            }
            push(
                "message",
                json!({"choices":[{"index":0,"delta":{},"finish_reason":body["choices"][0]["finish_reason"]}]}),
            );
            push("message", json!({"choices":[],"usage":body["usage"]}));
            frames.push(("message".into(), "[DONE]".into()));
        }
        "responses" => {
            push(
                "response.created",
                json!({"type":"response.created","response":{"id":"resp_1","output":[]}}),
            );
            for (index, item) in body["output"].as_array().unwrap().iter().enumerate() {
                let mut start = item.clone();
                if item["type"] == "function_call" {
                    start["arguments"] = json!("");
                }
                push(
                    "response.output_item.added",
                    json!({"type":"response.output_item.added","output_index":index,"item":start}),
                );
                if item["type"] == "message" {
                    for part in item["content"].as_array().unwrap() {
                        if part["type"] == "output_text" {
                            push(
                                "response.output_text.delta",
                                json!({"type":"response.output_text.delta","delta":part["text"]}),
                            );
                        }
                    }
                } else if item["type"] == "reasoning" {
                    push(
                        "response.reasoning_summary_text.delta",
                        json!({"type":"response.reasoning_summary_text.delta","delta":"consider"}),
                    );
                } else if item["type"] == "function_call" {
                    let arguments = item["arguments"].as_str().unwrap();
                    for fragment in ["{", arguments.strip_prefix('{').unwrap()] {
                        push(
                            "response.function_call_arguments.delta",
                            json!({"type":"response.function_call_arguments.delta","output_index":index,"delta":fragment}),
                        );
                    }
                }
                push(
                    "response.output_item.done",
                    json!({"type":"response.output_item.done","output_index":index,"item":item}),
                );
            }
            let terminal = if body["status"] == "incomplete" {
                "response.incomplete"
            } else {
                "response.completed"
            };
            push(terminal, json!({"type":terminal,"response":body}));
        }
        "messages" => {
            let mut start = body.clone();
            start["content"] = json!([]);
            start["stop_reason"] = Value::Null;
            push(
                "message_start",
                json!({"type":"message_start","message":start}),
            );
            for (index, block) in body["content"].as_array().unwrap().iter().enumerate() {
                let mut start = block.clone();
                match block["type"].as_str().unwrap() {
                    "text" => start["text"] = json!(""),
                    "thinking" => {
                        start["thinking"] = json!("");
                        start["signature"] = json!("");
                    }
                    "tool_use" => start["input"] = json!({}),
                    _ => {}
                }
                push(
                    "content_block_start",
                    json!({"type":"content_block_start","index":index,"content_block":start}),
                );
                match block["type"].as_str().unwrap() {
                    "text" => push(
                        "content_block_delta",
                        json!({"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":block["text"]}}),
                    ),
                    "thinking" => {
                        push(
                            "content_block_delta",
                            json!({"type":"content_block_delta","index":index,"delta":{"type":"thinking_delta","thinking":block["thinking"]}}),
                        );
                        push(
                            "content_block_delta",
                            json!({"type":"content_block_delta","index":index,"delta":{"type":"signature_delta","signature":block["signature"]}}),
                        );
                    }
                    "tool_use" => {
                        let arguments = block["input"].to_string();
                        for fragment in ["{", arguments.strip_prefix('{').unwrap()] {
                            push(
                                "content_block_delta",
                                json!({"type":"content_block_delta","index":index,"delta":{"type":"input_json_delta","partial_json":fragment}}),
                            );
                        }
                    }
                    _ => {}
                }
                push(
                    "content_block_stop",
                    json!({"type":"content_block_stop","index":index}),
                );
            }
            push(
                "message_delta",
                json!({"type":"message_delta","delta":{"stop_reason":body["stop_reason"]},"usage":body["usage"]}),
            );
            push("message_stop", json!({"type":"message_stop"}));
        }
        _ => panic!("unknown profile"),
    }
    Wire::Sse(frames)
}
fn tool_answer(profile: &str) -> Value {
    match profile {
        "chat_completions" => {
            let mut value = chat("answer");
            value["choices"][0]["message"]["reasoning_content"] = json!("consider");
            value["choices"][0]["message"]["tool_calls"] = json!([{"id":"call_1","type":"function","function":{"name":"inspect","arguments":"{\"path\":\"src\"}"}}]);
            value
        }
        "responses" => {
            let mut value = response("answer");
            value["output"].as_array_mut().unwrap().insert(0,json!({"type":"reasoning","id":"reason_1","summary":[{"type":"summary_text","text":"consider"}],"encrypted_content":"sealed"}));
            value["output"].as_array_mut().unwrap().insert(1,json!({"type":"function_call","id":"fc_1","call_id":"call_1","name":"inspect","arguments":"{\"path\":\"src\"}"}));
            value
        }
        "messages" => {
            let mut value = message("answer");
            value["stop_reason"] = json!("tool_use");
            value["content"].as_array_mut().unwrap().insert(
                0,
                json!({"type":"thinking","thinking":"consider","signature":"sealed"}),
            );
            value["content"].as_array_mut().unwrap().insert(
                1,
                json!({"type":"tool_use","id":"call_1","name":"inspect","input":{"path":"src"}}),
            );
            value
        }
        _ => panic!("unknown profile"),
    }
}
fn ordinary(profile: &str, text: &str) -> Value {
    match profile {
        "chat_completions" => chat(text),
        "responses" => response(text),
        "messages" => message(text),
        _ => panic!("profile"),
    }
}

#[tokio::test]
async fn every_protocol_preserves_explicit_tool_blocks_and_business_fields() {
    let payload = json!({"output":{"ticket":"private-business-value"},
        "prompt_text":"ordinary banner", "effective_tool_name":null});
    let raw_value = json!({"value":{"answer":42},"ticket":"preserved-sibling"});
    let structured = json!({"ticket":"structured-id"});
    let cases = [
        (
            json!({"tool_id":"compute","value":payload,
            "model_output":[{"type":"text","text":payload.to_string()}]}),
            payload.to_string(),
            false,
        ),
        (
            json!({"tool_id":"compute","value":payload,
                "model_output":[{"type":"text","text":"compact receipt; full value retained"}]}),
            "compact receipt; full value retained".to_owned(),
            false,
        ),
        (payload.clone(), payload.to_string(), true),
        (raw_value.clone(), raw_value.to_string(), true),
        (
            json!({"content":[{"type":"text","text":"details"}],
            "structuredContent":structured}),
            format!("{structured}\ndetails"),
            false,
        ),
    ];
    for profile in ["chat_completions", "responses", "messages"] {
        for (content, expected, compare_json) in &cases {
            let server = server(vec![Wire::Json(ordinary(profile, "ok"))]).await;
            let model = model(&server.url, profile);
            let mut input = request(json!({"stream":false,"max_output_tokens":16}));
            input.messages.push(Message::Assistant {
                content: String::new(),
                tool_calls: vec![nofy_agent_runtime::ToolCall {
                    id: "call_1".into(),
                    name: "compute".into(),
                    arguments: json!({}),
                }],
            });
            input.messages.push(Message::Tool {
                call_id: "call_1".into(),
                content: content.clone(),
                is_error: false,
            });
            model.complete(input, &RunContext::default()).await.unwrap();
            let requests = server.capture.requests.lock().unwrap();
            let body = &requests[0].1;
            let actual = match profile {
                "chat_completions" => body["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|m| m["role"] == "tool")
                    .unwrap()["content"]
                    .as_str()
                    .unwrap(),
                "responses" => body["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|m| m["type"] == "function_call_output")
                    .unwrap()["output"]
                    .as_str()
                    .unwrap(),
                _ => body["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .flat_map(|m| m["content"].as_array().unwrap())
                    .find(|b| b["type"] == "tool_result")
                    .unwrap()["content"][0]["text"]
                    .as_str()
                    .unwrap(),
            };
            if *compare_json {
                // Business JSON object order is not semantic; all fields and
                // values must survive even with serde_json/preserve_order.
                assert_eq!(
                    serde_json::from_str::<Value>(actual).unwrap(),
                    serde_json::from_str::<Value>(expected).unwrap(),
                    "{profile}: {content}"
                );
            } else {
                // Explicit text blocks and MCP text remain byte-exact.
                assert_eq!(actual, expected, "{profile}: {content}");
            }
        }
    }
}

#[tokio::test]
async fn all_three_stream_reasoning_tools_and_replay_signed_native_items_without_reencoding_them_as_text()
 {
    for profile in ["chat_completions", "responses", "messages"] {
        let body = tool_answer(profile);
        let server = server(vec![
            frames(profile, body),
            Wire::Json(ordinary(profile, "next")),
        ])
        .await;
        let model = model(&server.url, profile);
        let mut original = request(json!({"reasoning_effort":"high"}));
        original.tools=serde_json::from_value(json!([{"type":"function","function":{"name":"inspect","parameters":{"type":"object","properties":{"path":{"type":"string"}}}}}])).unwrap();
        let mut stream = model
            .stream(original.clone(), &RunContext::default())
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
        assert_eq!(completed.len(), 1, "{profile}");
        let result = completed.remove(0);
        assert_eq!(result.output, "answer", "{profile}");
        assert!(
            deltas
                .iter()
                .any(|d| matches!(d,ModelDelta::Reasoning {text} if text=="consider")),
            "{profile}"
        );
        assert!(
            deltas
                .iter()
                .filter(|d| matches!(d, ModelDelta::ToolCall { .. }))
                .count()
                >= 2,
            "{profile}"
        );
        assert_eq!(result.tool_calls[0].arguments, json!({"path":"src"}));
        assert_eq!((result.input_tokens, result.output_tokens), (3, 2));
        let mut next = original;
        next.settings["stream"] = json!(false);
        next.messages.extend(result.messages.clone());
        next.messages.push(Message::Tool {call_id:"call_1".into(),content:json!({"prompt_text":"found","content":[{"type":"image","mime_type":"image/png","data":"aGVsbG8="}]}),is_error:false});
        model.complete(next, &RunContext::default()).await.unwrap();
        let requests = server.capture.requests.lock().unwrap();
        let text = requests[1].1.to_string();
        assert!(text.contains("aGVsbG8="), "{profile}");
        if profile == "responses" {
            assert_eq!(requests[1].1["input"][1]["encrypted_content"], "sealed");
        }
        if profile == "messages" {
            assert_eq!(
                requests[1].1["messages"][1]["content"][0]["signature"],
                "sealed"
            );
        }
    }
}
#[tokio::test]
async fn structured_repair_reserves_only_requested_attempts_and_keeps_every_successful_round_in_history()
 {
    for profile in ["chat_completions", "responses", "messages"] {
        let server = server(vec![
            Wire::Json(ordinary(profile, "not JSON")),
            Wire::Json(ordinary(profile, "{\"ok\":true}")),
        ])
        .await;
        let model = model(&server.url, profile);
        let request = request(
            json!({"stream":false,"max_output_tokens":16,"json_schema":{"$defs":{"answer":{"type":"object","required":["ok"],"properties":{"ok":{"const":true}},"additionalProperties":false}},"$ref":"#/$defs/answer"},"structured_output_retries":1}),
        );
        let bound = model
            .request_bound(&request, &RunContext::default())
            .await
            .unwrap();
        assert_eq!(
            (bound.max_calls, bound.max_output_tokens),
            (2, None),
            "{profile}"
        );
        let result = model
            .complete(request, &RunContext::default())
            .await
            .unwrap();
        assert_eq!(
            result.info.structured_output,
            Some(json!({"ok":true})),
            "{profile}"
        );
        assert_eq!((result.input_tokens, result.output_tokens), (6, 4));
        assert_eq!(model.calls_used(&result), Some(2));
        assert!(result.messages.iter().any(
            |m| matches!(m,Message::User {content} if content.contains("Correct the final answer"))
        ));
        let requests = server.capture.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        if profile == "chat_completions" {
            assert_eq!(requests[0].1["response_format"]["type"], "json_schema");
        }
        if profile == "responses" {
            assert_eq!(requests[0].1["text"]["format"]["type"], "json_schema");
            assert_eq!(requests[0].1["store"], false);
        }
        if profile == "messages" {
            assert!(
                requests[0].1["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["name"] == "StructuredOutput")
            );
            assert!(requests[0].1["output_config"]["format"].is_null());
        }
    }
}

fn failure_code(error: Error) -> String {
    match error {
        Error::ModelFailure(failure) => failure.code.unwrap_or(failure.category),
        other => panic!("{other}"),
    }
}
#[tokio::test]
async fn all_profiles_map_mixed_user_images_and_reject_file_urls_before_network() {
    for profile in ["chat_completions", "responses", "messages"] {
        let server = server(vec![Wire::Json(ordinary(profile, "ok"))]).await;
        let model = model(&server.url, profile);
        let mut input = request(json!({"stream":false}));
        input.messages=serde_json::from_value(json!([{"role":"user_parts","content":[{"type":"text","text":"inspect image"},{"type":"image","url":"data:image/png;base64,aGVsbG8="},{"type":"image","url":"https://example.invalid/image.png"}]}])).unwrap();
        model
            .complete(input.clone(), &RunContext::default())
            .await
            .unwrap();
        let wire = server.capture.requests.lock().unwrap()[0].1.clone();
        match profile {
            "chat_completions" => assert_eq!(
                wire["messages"][0]["content"][1]["image_url"]["url"],
                "data:image/png;base64,aGVsbG8="
            ),
            "responses" => assert_eq!(
                wire["input"][0]["content"][1]["image_url"],
                "data:image/png;base64,aGVsbG8="
            ),
            "messages" => {
                assert_eq!(
                    wire["messages"][0]["content"][1]["source"]["media_type"],
                    "image/png"
                );
                assert_eq!(
                    wire["messages"][0]["content"][2]["source"]["url"],
                    "https://example.invalid/image.png"
                );
            }
            _ => unreachable!(),
        }
        input.messages = serde_json::from_value(
            json!([{"role":"user_parts","content":[{"type":"image","url":"file:///etc/passwd"}]}]),
        )
        .unwrap();
        assert_eq!(
            failure_code(
                model
                    .complete(input, &RunContext::default())
                    .await
                    .unwrap_err()
            ),
            "image_input"
        );
        assert_eq!(server.capture.requests.lock().unwrap().len(), 1);
    }
}
#[tokio::test]
async fn invalid_parameters_foreign_opaque_and_unavailable_tools_do_not_dispatch_requests() {
    for profile in ["chat_completions", "responses", "messages"] {
        let server = server(vec![]).await;
        let model = model(&server.url, profile);
        for (settings, code) in [
            (json!({"structured_output_retries":1}), "invalid_settings"),
            (
                json!({"json_schema":{"$ref":"https://example.invalid/schema"}}),
                "invalid_schema",
            ),
            (
                json!({"tool_choice":{"function":"not-registered"}}),
                "tool_choice",
            ),
            (json!({"tool_choice":"required"}), "tool_choice"),
        ] {
            assert_eq!(
                failure_code(
                    model
                        .request_bound(&request(settings), &RunContext::default())
                        .await
                        .unwrap_err()
                ),
                code,
                "{profile}"
            );
        }
        let mut input = request(json!({"stream":false}));
        input.messages.push(Message::Opaque {
            provider: "foreign/v1".into(),
            value: json!({"signed":"must-not-be-dropped"}),
        });
        assert!(model.validate_live_history(&input.messages).await.is_err());
        assert_eq!(
            failure_code(
                model
                    .complete(input, &RunContext::default())
                    .await
                    .unwrap_err()
            ),
            "opaque_history"
        );
        assert!(server.capture.requests.lock().unwrap().is_empty());
    }
}
#[tokio::test]
async fn repair_exhaustion_is_bounded_and_missing_usage_never_becomes_a_free_success() {
    for profile in ["chat_completions", "responses", "messages"] {
        let mut no_usage = ordinary(profile, "answer");
        no_usage.as_object_mut().unwrap().remove("usage");
        let server = server(vec![
            Wire::Json(ordinary(profile, "invalid")),
            Wire::Json(ordinary(profile, "invalid again")),
            Wire::Json(no_usage),
        ])
        .await;
        let model = model(&server.url, profile);
        let error = model
            .complete(
                request(json!({"stream":false,"json_schema":true,"structured_output_retries":1})),
                &RunContext::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            failure_code(error),
            "structured_output_invalid",
            "{profile}"
        );
        assert_eq!(server.capture.requests.lock().unwrap().len(), 2);
        let error = model
            .complete(request(json!({"stream":false})), &RunContext::default())
            .await
            .unwrap_err();
        assert_eq!(failure_code(error), "usage_unavailable", "{profile}");
        assert_eq!(server.capture.requests.lock().unwrap().len(), 3);
    }
}
#[tokio::test]
async fn messages_invalid_finalizer_batch_never_reaches_dispatch_and_closes_all_native_tool_calls_for_repair()
 {
    let mut invalid = message("");
    invalid["content"] = json!([
        {"type":"tool_use","id":"business_1","name":"inspect","input":{"path":"src"}},
        {"type":"tool_use","id":"final_1","name":"StructuredOutput","input":{"value":{"ok":true}}}]);
    invalid["stop_reason"] = json!("tool_use");
    let mut valid = message("");
    valid["content"] = json!([{"type":"tool_use","id":"final_2","name":"StructuredOutput","input":{"value":{"ok":true}}}]);
    let server = server(vec![Wire::Json(invalid), Wire::Json(valid)]).await;
    let model = model(&server.url, "messages");
    let mut input = request(
        json!({"stream":false,"json_schema":{"type":"object","required":["ok"],"properties":{"ok":{"const":true}}},"structured_output_retries":1}),
    );
    input.tools = serde_json::from_value(
        json!([{"type":"function","function":{"name":"inspect","parameters":{"type":"object"}}}]),
    )
    .unwrap();
    let result = model.complete(input, &RunContext::default()).await.unwrap();
    assert!(result.tool_calls.is_empty());
    assert_eq!(result.info.structured_output, Some(json!({"ok":true})));
    let errors = result
        .messages
        .iter()
        .filter(|m| matches!(m, Message::Tool { is_error: true, .. }))
        .count();
    assert_eq!(errors, 2);
    assert!(
        result
            .messages
            .iter()
            .any(|m| matches!(m,Message::Tool {call_id,is_error:false,..} if call_id=="final_2"))
    );
    let requests = server.capture.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let results = &requests[1].1["messages"][2]["content"];
    assert_eq!(results[0]["type"], "tool_result");
    assert_eq!(results[0]["is_error"], true);
    assert_eq!(results[1]["type"], "tool_result");
    assert_eq!(results[1]["is_error"], true);
}
#[tokio::test]
async fn provider_errors_are_typed_without_body_leaks_or_automatic_auth_retries() {
    for profile in ["chat_completions", "responses", "messages"] {
        let server = server(vec![Wire::Error(
            401,
            json!({"error":{"type":"invalid_api_key","message":"secret-canary"}}),
        )])
        .await;
        let model = model(&server.url, profile);
        let error = model
            .complete(request(json!({})), &RunContext::default())
            .await
            .unwrap_err();
        assert!(!error.to_string().contains("secret-canary"));
        match error {
            Error::ModelFailure(failure) => {
                assert_eq!(failure.status, Some(401));
                assert_eq!(failure.category, "authentication");
                assert!(!failure.retryable);
                assert_eq!(failure.code.as_deref(), Some("invalid_api_key"));
            }
            other => panic!("{other}"),
        }
        assert_eq!(server.capture.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn refusal_is_not_repaired_and_length_policy_is_explicit_for_all_profiles() {
    for profile in ["chat_completions", "responses", "messages"] {
        let mut refusal = ordinary(profile, "");
        let mut limited = ordinary(profile, "partial");
        match profile {
            "chat_completions" => {
                refusal["choices"][0]["message"]["refusal"] = json!("declined");
                refusal["choices"][0]["finish_reason"] = json!("content_filter");
                limited["choices"][0]["finish_reason"] = json!("length");
            }
            "responses" => {
                refusal["output"][0]["content"] = json!([{"type":"refusal","refusal":"declined"}]);
                limited["status"] = json!("incomplete");
                limited["incomplete_details"] = json!({"reason":"max_output_tokens"});
            }
            "messages" => {
                refusal["stop_reason"] = json!("refusal");
                limited["stop_reason"] = json!("max_tokens");
            }
            _ => unreachable!(),
        }
        let server = server(vec![
            Wire::Json(refusal),
            Wire::Json(limited.clone()),
            Wire::Json(limited),
        ])
        .await;
        let model = model(&server.url, profile);
        let result = model
            .complete(
                request(json!({"stream":false,"json_schema":true})),
                &RunContext::default(),
            )
            .await
            .unwrap();
        assert!(result.info.refusal.is_some(), "{profile}");
        assert_eq!(model.calls_used(&result), Some(1));
        let error = model
            .complete(request(json!({"stream":false})), &RunContext::default())
            .await
            .unwrap_err();
        assert_eq!(failure_code(error), "completion_length", "{profile}");
        let result = model
            .complete(
                request(json!({"stream":false,"length_policy":"complete_partial"})),
                &RunContext::default(),
            )
            .await
            .unwrap();
        assert_eq!(result.output, "partial");
        assert_eq!(result.info.stop_reason.as_deref(), Some("length"));
        assert_eq!(server.capture.requests.lock().unwrap().len(), 3);
    }
}
#[tokio::test]
async fn unsigned_tool_arguments_and_opaque_metadata_round_trip_through_every_protocol() {
    for profile in ["chat_completions", "responses", "messages"] {
        let mut body = tool_answer(profile);
        let arguments = json!({"id":u64::MAX,"signed":i64::MIN});
        match profile {
            "chat_completions" => {
                body["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"] =
                    json!(arguments.to_string())
            }
            "responses" => body["output"][1]["arguments"] = json!(arguments.to_string()),
            "messages" => body["content"][1]["input"] = arguments.clone(),
            _ => unreachable!(),
        }
        let server = server(vec![
            frames(profile, body),
            Wire::Json(ordinary(profile, "next")),
        ])
        .await;
        let model = model(&server.url, profile);
        let result = model
            .complete(
                request(json!({"reasoning_effort":"high"})),
                &RunContext::default(),
            )
            .await
            .unwrap();
        assert_eq!(result.tool_calls[0].arguments, arguments, "{profile}");
        model.validate_live_history(&result.messages).await.unwrap();
        let mut next = request(json!({"stream":false,"reasoning_effort":"high"}));
        next.messages.extend(result.messages);
        next.messages.push(Message::Tool {
            call_id: "call_1".into(),
            content: json!({"id":u64::MAX}),
            is_error: false,
        });
        model.complete(next, &RunContext::default()).await.unwrap();
        assert!(
            server.capture.requests.lock().unwrap()[1]
                .1
                .to_string()
                .contains("18446744073709551615")
        );
    }
}
#[tokio::test]
async fn selected_tools_and_prompt_cache_metadata_are_mapped_without_product_headers() {
    for profile in ["chat_completions", "responses", "messages"] {
        let server = server(vec![Wire::Json(ordinary(profile, "ok"))]).await;
        let model = model(&server.url, profile);
        let mut input = request(
            json!({"stream":false,"tool_choice":{"function":"inspect"},"reasoning_effort":"high"}),
        );
        input.tools=serde_json::from_value(json!([{"type":"function","function":{"name":"inspect","parameters":{"type":"object"}}}])).unwrap();
        if profile == "responses" {
            input.settings["prompt_cache_key"] = json!("stable-key");
            input.settings["reasoning_summary"] = json!("concise");
        }
        model.complete(input, &RunContext::default()).await.unwrap();
        let body = &server.capture.requests.lock().unwrap()[0].1;
        match profile {
            "chat_completions" => assert_eq!(body["tool_choice"]["function"]["name"], "inspect"),
            "responses" => {
                assert_eq!(body["tool_choice"]["name"], "inspect");
                assert_eq!(body["reasoning"]["summary"], "concise");
                assert_eq!(body["prompt_cache_key"], "stable-key");
            }
            "messages" => {
                assert_eq!(body["tool_choice"]["name"], "inspect");
                assert_eq!(body["thinking"]["type"], "adaptive");
                assert_eq!(
                    body["messages"][0]["content"][0]["cache_control"]["type"],
                    "ephemeral"
                );
                assert!(body["output_config"]["format"].is_null());
            }
            _ => unreachable!(),
        }
    }
}
#[tokio::test]
async fn messages_none_disables_tools_cache_usage_is_counted_and_signed_history_cannot_be_silently_stripped()
 {
    let mut body = message("{\"ok\":true}");
    body["usage"]["cache_creation_input_tokens"] = json!(5);
    body["usage"]["cache_read_input_tokens"] = json!(7);
    let server = server(vec![Wire::Json(body)]).await;
    let model = model(&server.url, "messages");
    let result = model
        .complete(
            request(json!({"stream":false,"tool_choice":"none","json_schema":true})),
            &RunContext::default(),
        )
        .await
        .unwrap();
    assert_eq!(result.input_tokens, 15);
    assert!(server.capture.requests.lock().unwrap()[0].1["tools"].is_null());
    let mut input = request(json!({"stream":false,"reasoning_effort":"none"}));
    input.messages.push(Message::Opaque {provider:"anthropic.messages/v1".into(),value:json!({"role":"assistant","content":[{"type":"thinking","thinking":"private","signature":"sealed"}]})});
    assert_eq!(
        failure_code(
            model
                .complete(input, &RunContext::default())
                .await
                .unwrap_err()
        ),
        "thinking_history"
    );
    assert_eq!(server.capture.requests.lock().unwrap().len(), 1);
}
#[test]
fn protocol_source_selection_requires_the_exact_declared_artifact_and_closed_paths() {
    let (artifact, mut config) = declarations("chat_completions");
    assert!(
        ProtocolFactory::trusted()
            .build(&config, &BTreeMap::new())
            .is_err()
    );
    let artifact = ArtifactFactory.build(&artifact, &BTreeMap::new()).unwrap();
    let deps = BTreeMap::from([("artifact".into(), artifact)]);
    assert_eq!(
        ProtocolFactory::trusted()
            .config_dependencies(&config)
            .unwrap()
            .len(),
        1
    );
    for paths in [
        json!(["../escape"]),
        json!(["/etc/passwd"]),
        json!(["common.rhai", "common.rhai"]),
        json!(["missing.rhai"]),
    ] {
        config["source"]["entries"] = paths;
        assert!(ProtocolFactory::trusted().build(&config, &deps).is_err());
    }
    config["source"] = json!("return true;");
    assert!(ProtocolFactory::trusted().build(&config, &deps).is_err());
}

#[tokio::test]
async fn messages_can_require_or_name_the_declared_finalizer_without_business_tools() {
    let mut value = message("");
    value["stop_reason"] = json!("tool_use");
    value["content"] = json!([{"type":"tool_use","id":"final_1","name":"StructuredOutput","input":{"value":{"ok":true}}}]);
    let server = server(vec![Wire::Json(value.clone()), Wire::Json(value)]).await;
    let model = model(&server.url, "messages");
    for choice in [json!("required"), json!({"function":"StructuredOutput"})] {
        let input = request(
            json!({"stream":false,"tool_choice":choice,"json_schema":true,"structured_output_retries":0}),
        );
        assert_eq!(
            model
                .request_bound(&input, &RunContext::default())
                .await
                .unwrap()
                .max_calls,
            1
        );
        let result = model.complete(input, &RunContext::default()).await.unwrap();
        assert_eq!(result.info.structured_output, Some(json!({"ok":true})));
        assert!(result.tool_calls.is_empty());
    }
    let requests = server.capture.requests.lock().unwrap();
    assert_eq!(requests[0].1["tool_choice"]["type"], "any");
    assert_eq!(requests[1].1["tool_choice"]["name"], "StructuredOutput");
}

fn wire_tool_call(profile: &str, id: &str, name: &str, args: &str, truncated: bool) -> Wire {
    match profile {
        "chat_completions" => Wire::Json(json!({
            "id": "cmpl_tc",
            "choices": [{
                "index": 0,
                "finish_reason": if truncated { "length" } else { "tool_calls" },
                "message": {
                    "role": "assistant",
                    "content": if truncated { "partial" } else { "" },
                    "tool_calls": [{
                        "id": id,
                        "type": "function",
                        "function": {"name": name, "arguments": args}
                    }]
                }
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5}
        })),
        "responses" => Wire::Json(json!({
            "id": "resp_tc",
            "status": if truncated { "incomplete" } else { "completed" },
            "incomplete_details": if truncated { json!({"reason": "max_output_tokens"}) } else { Value::Null },
            "output": if truncated {
                json!([
                    {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "partial"}]},
                    {"type": "function_call", "call_id": id, "name": name, "arguments": args}
                ])
            } else {
                json!([{"type": "function_call", "call_id": id, "name": name, "arguments": args}])
            },
            "usage": {"input_tokens": 10, "output_tokens": 5}
        })),
        "messages" => Wire::Sse(vec![
            (
                "message_start".into(),
                json!({"type":"message_start","message":{"id":"msg_tc","role":"assistant","content":[],"usage":{"input_tokens":10,"output_tokens":0}}}).to_string(),
            ),
            (
                "content_block_start".into(),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":if truncated { "partial" } else { "" }}}).to_string(),
            ),
            (
                "content_block_stop".into(),
                json!({"type":"content_block_stop","index":0}).to_string(),
            ),
            (
                "content_block_start".into(),
                json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":id,"name":name,"input":{}}}).to_string(),
            ),
            (
                "content_block_delta".into(),
                json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":args}}).to_string(),
            ),
            (
                "content_block_stop".into(),
                json!({"type":"content_block_stop","index":1}).to_string(),
            ),
            (
                "message_delta".into(),
                json!({"type":"message_delta","delta":{"stop_reason":if truncated { "max_tokens" } else { "tool_use" }},"usage":{"output_tokens":5}}).to_string(),
            ),
            (
                "message_stop".into(),
                json!({"type":"message_stop"}).to_string(),
            ),
        ]),
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn native_invalid_terminal_never_yields_an_executable_tool_call() {
    for profile in ["chat_completions", "responses", "messages"] {
        for terminal in [
            Value::Null,
            json!("unexpected"),
            json!("cancelled"),
            json!("refused"),
        ] {
            let Wire::Json(mut raw) = wire_tool_call(profile, "safe-call", "ping", "{}", false)
            else {
                // Messages JSON follows the same native content representation.
                let mut raw = json!({"id":"m","role":"assistant","content":[{"type":"tool_use","id":"safe-call","name":"ping","input":{}}],"usage":{"input_tokens":10,"output_tokens":5}});
                raw["stop_reason"] = if terminal == "refused" {
                    json!("refusal")
                } else {
                    terminal.clone()
                };
                let server = server(vec![Wire::Json(raw)]).await;
                let result = model_with_control(&server.url, profile, None, true)
                    .complete(request(json!({"stream":false})), &RunContext::default())
                    .await;
                assert!(
                    result.as_ref().is_err() || result.unwrap().tool_calls.is_empty(),
                    "Messages terminal {terminal}"
                );
                continue;
            };
            match profile {
                "chat_completions" => {
                    raw["choices"][0]["finish_reason"] = if terminal == "refused" {
                        json!("content_filter")
                    } else {
                        terminal.clone()
                    };
                }
                "responses" => {
                    raw["status"] = if terminal == "refused" {
                        json!("incomplete")
                    } else {
                        terminal.clone()
                    };
                    if terminal == "refused" {
                        raw["incomplete_details"] = json!({"reason":"content_filter"});
                    }
                }
                _ => unreachable!(),
            }
            let server = server(vec![Wire::Json(raw)]).await;
            let result = model_with_control(&server.url, profile, None, true)
                .complete(request(json!({"stream":false})), &RunContext::default())
                .await;
            assert!(
                result.as_ref().is_err() || result.unwrap().tool_calls.is_empty(),
                "{profile} terminal {terminal}"
            );
        }
    }
}

#[tokio::test]
async fn native_stream_requires_consistent_terminal_state_and_final_usage() {
    for profile in ["chat_completions", "responses", "messages"] {
        let Wire::Json(mut raw) = wire_tool_call(profile, "safe-call", "ping", "{}", false) else {
            let raw = json!({"id":"m","role":"assistant","content":[{"type":"tool_use","id":"safe-call","name":"ping","input":{}}],"stop_reason":"tool_use","usage":{"input_tokens":10,"output_tokens":5}});
            let Wire::Sse(mut f) = frames(profile, raw.clone()) else {
                unreachable!()
            };
            // A message_start usage snapshot cannot prove final output usage.
            f.retain(|(name, _)| name != "message_delta");
            let bad = server(vec![Wire::Sse(f)]).await;
            assert!(
                model_with_control(&bad.url, profile, None, true)
                    .complete(request(json!({"stream":true})), &RunContext::default())
                    .await
                    .is_err()
            );
            let good = server(vec![frames(profile, raw)]).await;
            assert_eq!(
                model_with_control(&good.url, profile, None, true)
                    .complete(request(json!({"stream":true})), &RunContext::default())
                    .await
                    .unwrap()
                    .tool_calls
                    .len(),
                1
            );
            continue;
        };
        let good = server(vec![frames(profile, raw.clone())]).await;
        assert_eq!(
            model_with_control(&good.url, profile, None, true)
                .complete(request(json!({"stream":true})), &RunContext::default())
                .await
                .unwrap()
                .tool_calls
                .len(),
            1
        );
        if profile == "chat_completions" {
            raw["choices"][0]["finish_reason"] = Value::Null;
        } else {
            raw["status"] = json!("incomplete");
            raw["incomplete_details"] = json!({"reason":"max_output_tokens"});
        }
        let mut invalid_wire = frames(profile, raw);
        if profile == "responses" {
            let Wire::Sse(ref mut frames) = invalid_wire else {
                unreachable!()
            };
            // Deliberate completed event/incomplete body disagreement.
            let (event, payload) = frames.last_mut().unwrap();
            *event = "response.completed".into();
            let mut raw: Value = serde_json::from_str(payload).unwrap();
            raw["type"] = json!("response.completed");
            *payload = raw.to_string();
        }
        let bad = server(vec![invalid_wire]).await;
        assert!(
            model_with_control(&bad.url, profile, None, true)
                .complete(request(json!({"stream":true})), &RunContext::default())
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn native_semantic_failure_settles_every_independently_observed_usage() {
    use nofy_agent_runtime::{
        AgentBuilder, Components, InMemoryCheckpointer, RunInput, Settings, StaticPrompt,
        governance::*,
    };
    for protocol in ["chat_completions", "responses", "messages"] {
        let provider = server(vec![
            Wire::Json(ordinary(protocol, "invalid")),
            Wire::Json(ordinary(protocol, "still invalid")),
        ])
        .await;
        let store = Arc::new(InMemoryBudgetStore::default());
        let installed = InstalledBudget::install(
            store.clone(),
            BudgetLimits {
                max_model_calls: Some(4),
                ..Default::default()
            },
            "semantic-usage@1",
            1,
        )
        .unwrap();
        let policy = Arc::new(
            GovernanceProfile::new(
                Arc::new(installed),
                BudgetLimits::default(),
                ModelRetryPolicy::default(),
            )
            .unwrap(),
        );
        let mut parts = Components::default();
        parts.models.insert(
            "m".into(),
            model_with_control(&provider.url, protocol, Some((128, 64)), true),
        );
        parts
            .prompts
            .insert("p".into(), Arc::new(StaticPrompt("test".into())));
        let agent = AgentBuilder::new("semantic-usage").model("m").prompt("p")
            .settings(Settings { model: json!({"stream":false,"max_output_tokens":64,"json_schema":true,"structured_output_retries":1}), ..Default::default() })
            .compile(&parts).unwrap().with_governance(policy.clone()).with_checkpointer(Arc::new(InMemoryCheckpointer::default()));
        let error = agent
            .invoke(
                RunInput::new("structured"),
                RunContext::new("thread", "root"),
            )
            .await
            .unwrap_err();
        assert_eq!(
            failure_code(error),
            "structured_output_invalid",
            "{protocol}"
        );
        let summary = store
            .inspect(&BudgetScope {
                root_run_id: "root".into(),
                identity: policy.identity().into(),
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                summary.used.model_calls,
                summary.used.input_tokens,
                summary.used.output_tokens
            ),
            (2, 6, 4),
            "{protocol}"
        );
        assert_eq!(summary.reserved, BudgetCost::default(), "{protocol}");
        let result = agent
            .invoke(RunInput::resume(), RunContext::new("thread", "root"))
            .await
            .unwrap_err();
        assert_eq!(
            failure_code(result),
            "structured_output_invalid",
            "{protocol}"
        );
        assert_eq!(provider.capture.requests.lock().unwrap().len(), 2);
    }
}
#[tokio::test]
async fn native_explicit_zero_and_missing_usage_have_distinct_diagnostics() {
    for protocol in ["chat_completions", "responses", "messages"] {
        let mut reported_zero = ordinary(protocol, "");
        for (_, value) in reported_zero["usage"].as_object_mut().unwrap() {
            *value = json!(0);
        }
        let mut missing = reported_zero.clone();
        missing.as_object_mut().unwrap().remove("usage");
        let provider = server(vec![Wire::Json(reported_zero), Wire::Json(missing)]).await;
        let m = model_with_control(&provider.url, protocol, None, true);
        let first = m
            .complete(request(json!({"stream":false})), &RunContext::default())
            .await
            .unwrap_err();
        let Error::ModelFailure(failure) = first else {
            panic!("expected model failure")
        };
        assert_eq!(
            failure.details["provider_reported_usage"],
            json!({"input_tokens":0,"output_tokens":0}),
            "{protocol}"
        );
        let second = m
            .complete(request(json!({"stream":false})), &RunContext::default())
            .await
            .unwrap_err();
        let Error::ModelFailure(failure) = second else {
            panic!("expected model failure")
        };
        assert!(
            failure.details.get("provider_reported_usage").is_none(),
            "{protocol}"
        );
    }
}

#[tokio::test]
async fn opt_in_length_recovery_discards_partial_call_and_accounts_fresh_request() {
    for profile in ["chat_completions", "responses", "messages"] {
        for streaming in [false, true] {
            if profile == "messages" && !streaming {
                continue;
            }
            let wire = |id: &str, args: &str, truncated: bool| match wire_tool_call(
                profile, id, "edit", args, truncated,
            ) {
                Wire::Json(body) if streaming => frames(profile, body),
                other => other,
            };
            let server = server(vec![
                wire("partial_unexecuted", "{\"path\":\"secret-partial", true),
                wire("fresh_complete", "{\"path\":\"safe\"}", false),
            ])
            .await;
            let model = model(&server.url, profile);
            let req = request(
                json!({"stream":streaming,"max_output_tokens":64,"completion_length_retries":1}),
            );
            let bound = model
                .request_bound(&req, &RunContext::default())
                .await
                .unwrap();
            assert_eq!(bound.max_calls, 2);
            assert_eq!(bound.max_output_tokens, None);
            let mut stream = model.stream(req, &RunContext::default()).await.unwrap();
            let mut statuses = Vec::new();
            let mut result = None;
            while let Some(chunk) = stream.next().await {
                match chunk.unwrap() {
                    ModelChunk::Delta(ModelDelta::Status { name, data })
                        if name == "completion_length_retry" =>
                    {
                        statuses.push(data)
                    }
                    ModelChunk::Completed(response) => {
                        assert!(result.is_none());
                        result = Some(response);
                    }
                    _ => {}
                }
            }
            assert_eq!(
                statuses,
                vec![
                    json!({"discarded_request":1,"confirmed_input_tokens":10,"confirmed_output_tokens":5})
                ]
            );
            let result = result.unwrap();
            assert_eq!(result.tool_calls.len(), 1, "{profile}");
            assert_eq!(result.tool_calls[0].id, "fresh_complete");
            assert_eq!(result.tool_calls[0].arguments, json!({"path":"safe"}));
            assert!(result.malformed_tool_calls.is_empty());
            assert_eq!((result.input_tokens, result.output_tokens), (20, 10));
            assert_eq!(model.calls_used(&result), Some(2));
            assert_eq!(result.info.provider["completion_length_retries_used"], 1);
            let published = serde_json::to_string(&result.messages).unwrap();
            assert!(
                !published.contains("partial_unexecuted")
                    && !published.contains("secret-partial")
                    && !published.contains("previous response exceeded")
            );
            let requests = server.capture.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            let first = &requests[0].1;
            let second = &requests[1].1;
            assert_eq!(first["model"], second["model"]);
            let output_key = match profile {
                "chat_completions" => "max_completion_tokens",
                "responses" => "max_output_tokens",
                _ => "max_tokens",
            };
            assert_eq!(first[output_key], second[output_key]);
            assert!(
                second
                    .to_string()
                    .contains("only one complete small local tool call")
            );
            assert!(
                !second.to_string().contains("partial_unexecuted")
                    && !second.to_string().contains("secret-partial")
            );
        }
    }
}

#[tokio::test]
async fn length_recovery_retains_confirmed_discard_before_unknown_transport_failure() {
    for profile in ["chat_completions", "responses", "messages"] {
        let first = match wire_tool_call(profile, "discarded", "edit", "{\"path\":", true) {
            Wire::Json(body) => frames(profile, body),
            other => other,
        };
        let server = server(vec![first, Wire::Broken]).await;
        let model = model(&server.url, profile);
        let mut stream = model
            .stream(
                request(
                    json!({"stream":true,"max_output_tokens":64,"completion_length_retries":1}),
                ),
                &RunContext::default(),
            )
            .await
            .unwrap();
        let mut failure = None;
        let mut discarded_status = 0;
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(ModelChunk::Completed(_)) => panic!("no partial tool batch may complete"),
                Ok(ModelChunk::Delta(ModelDelta::Status { name, .. }))
                    if name == "completion_length_retry" =>
                {
                    discarded_status += 1
                }
                Ok(_) => {}
                Err(Error::ModelFailure(error)) => {
                    assert!(failure.is_none());
                    failure = Some(error);
                }
                Err(other) => panic!("expected typed transport failure: {other}"),
            }
        }
        let failure = failure.unwrap();
        assert_eq!(failure.category, "transport", "{profile}: {failure:?}");
        assert_eq!(failure.code.as_deref(), Some("response_transport"));
        assert!(failure.retryable);
        assert!(
            failure
                .details
                .get("_model_runtime_failure_usage")
                .is_none()
        );
        assert_eq!(
            failure.details["_model_runtime_partial_usage"],
            json!({
                "dispatched_requests":2,"unclassified_requests":1,
                "discarded_responses":[{"request":1,"input_tokens":10,"output_tokens":5}]
            })
        );
        assert_eq!(discarded_status, 1);
        assert_eq!(server.capture.requests.lock().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn length_recovery_is_bounded_and_requires_confirmed_usage() {
    for profile in ["chat_completions", "responses", "messages"] {
        let streaming = profile == "messages";
        let server = server(vec![
            wire_tool_call(
                profile,
                "blank",
                "ping",
                if profile == "messages" { "" } else { "   " },
                true,
            ),
            wire_tool_call(profile, "partial1", "edit", "{\"path\":", true),
            wire_tool_call(profile, "partial2", "edit", "{\"path\":", true),
            wire_tool_call(profile, "explicit_empty", "ping", "{}", true),
        ])
        .await;
        let model = model(&server.url, profile);
        let default_error = model
            .complete(request(json!({"stream":streaming})), &RunContext::default())
            .await
            .unwrap_err();
        assert_eq!(
            failure_code(default_error),
            "completion_length",
            "{profile}"
        );
        let exhausted = model
            .complete(
                request(json!({"stream":streaming,"completion_length_retries":1})),
                &RunContext::default(),
            )
            .await
            .unwrap_err();
        let Error::ModelFailure(exhausted) = exhausted else {
            panic!("typed model failure");
        };
        assert_eq!(exhausted.code.as_deref(), Some("completion_length"));
        assert_eq!(
            exhausted.details["_model_runtime_failure_usage"],
            json!({"input_tokens":20,"output_tokens":10,"physical_requests":2})
        );
        let complete = model
            .complete(request(json!({"stream":streaming})), &RunContext::default())
            .await
            .unwrap();
        assert_eq!(complete.tool_calls.len(), 1);
        assert_eq!(complete.tool_calls[0].id, "explicit_empty");
        assert_eq!(complete.tool_calls[0].arguments, json!({}));
        assert_eq!(server.capture.requests.lock().unwrap().len(), 4);
        for settings in [
            json!({"completion_length_retries":1,"length_policy":"complete_partial"}),
            json!({"completion_length_retries":1,"hosted_tools":[{"type":"web_search"}]}),
        ] {
            assert!(
                model
                    .request_bound(&request(settings), &RunContext::default())
                    .await
                    .is_err()
            );
        }
    }
    let Wire::Json(mut body) =
        wire_tool_call("chat_completions", "partial", "edit", "{\"path\":", true)
    else {
        unreachable!()
    };
    body.as_object_mut().unwrap().remove("usage");
    let server = server(vec![Wire::Json(body)]).await;
    let model = model(&server.url, "chat_completions");
    let err = model
        .complete(
            request(json!({"stream":false,"completion_length_retries":1})),
            &RunContext::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(failure_code(err), "completion_length");
    assert_eq!(server.capture.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn truncated_batch_discards_even_complete_sibling_and_cancel_never_completes_retry() {
    for profile in ["chat_completions", "responses"] {
        let Wire::Json(mut truncated) =
            wire_tool_call(profile, "truncated", "edit", "{\"path\":", true)
        else {
            unreachable!()
        };
        if profile == "chat_completions" {
            truncated["choices"][0]["message"]["tool_calls"].as_array_mut().unwrap().insert(0,
                json!({"id":"complete_but_discarded","type":"function","function":{"name":"edit","arguments":"{\"path\":\"other\"}"}}));
        } else {
            truncated["output"].as_array_mut().unwrap().insert(0,
                json!({"type":"function_call","call_id":"complete_but_discarded","name":"edit","arguments":"{\"path\":\"other\"}"}));
        }
        let server = server(vec![
            Wire::Json(truncated),
            wire_tool_call(profile, "fresh", "edit", "{\"path\":\"safe\"}", false),
        ])
        .await;
        let model = model(&server.url, profile);
        let response = model
            .complete(
                request(json!({"stream":false,"completion_length_retries":1})),
                &RunContext::default(),
            )
            .await
            .unwrap();
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].id, "fresh");
        assert!(
            !serde_json::to_string(&response.messages)
                .unwrap()
                .contains("complete_but_discarded")
        );
    }
    let gate = Arc::new(tokio::sync::Notify::new());
    let server = server(vec![
        wire_tool_call("chat_completions", "partial", "edit", "{\"path\":", true),
        Wire::Wait(gate.clone()),
    ])
    .await;
    let model = model(&server.url, "chat_completions");
    let ctx = RunContext::default();
    let cancel = ctx.cancel.clone();
    let task = tokio::spawn(async move {
        model
            .complete(
                request(json!({"stream":false,"completion_length_retries":1})),
                &ctx,
            )
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while server.capture.requests.lock().unwrap().len() < 2 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    cancel.cancel();
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    gate.notify_one();
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
    assert_eq!(server.capture.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn governed_length_recovery_cannot_dispatch_before_approval_or_exceed_admission() {
    use nofy_agent_runtime::{
        Admission, AgentBuilder, Components, InMemoryCheckpointer, Policy, RunInput, RunOutcome,
        RunState, Settings, StaticPrompt, ToolCall, ToolCatalog, ToolEntry, governance::*,
    };
    use nofy_tool::{
        protocol::ToolId,
        runtime::{ToolCallContext, ToolDispatch, ToolStream, TypedToolOutput, terminal_only},
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct Effect(Arc<AtomicUsize>);
    #[async_trait::async_trait]
    impl ToolDispatch for Effect {
        async fn call(
            &self,
            id: ToolId,
            args: Value,
            _: ToolCallContext,
        ) -> ToolStream<TypedToolOutput> {
            assert_eq!(args, json!({"path":"safe"}));
            self.0.fetch_add(1, Ordering::SeqCst);
            terminal_only(Ok(TypedToolOutput::from_value(
                id,
                json!({"performed":true}),
            )))
        }
    }
    struct Approve(Arc<AtomicBool>);
    #[async_trait::async_trait]
    impl Policy for Approve {
        async fn admit(
            &self,
            call: &ToolCall,
            _: &RunState,
            _: &RunContext,
        ) -> Result<Admission, Error> {
            assert_eq!(call.id, "fresh_complete");
            assert_eq!(call.arguments, json!({"path":"safe"}));
            Ok(if self.0.load(Ordering::SeqCst) {
                Admission::Allow
            } else {
                Admission::Pause(json!({"kind":"fixture_approval"}))
            })
        }
    }

    for (limit, broken) in [(1, false), (4, false), (4, true)] {
        let server = server(if limit == 1 {
            vec![]
        } else if broken {
            vec![
                wire_tool_call(
                    "chat_completions",
                    "partial_unexecuted",
                    "edit",
                    "{\"path\":",
                    true,
                ),
                Wire::Broken,
            ]
        } else {
            vec![
                wire_tool_call(
                    "chat_completions",
                    "partial_unexecuted",
                    "edit",
                    "{\"path\":",
                    true,
                ),
                wire_tool_call(
                    "chat_completions",
                    "fresh_complete",
                    "edit",
                    "{\"path\":\"safe\"}",
                    false,
                ),
                Wire::Json(chat("done")),
            ]
        })
        .await;
        let count = Arc::new(AtomicUsize::new(0));
        let approved = Arc::new(AtomicBool::new(false));
        let store = Arc::new(InMemoryBudgetStore::default());
        let budget = BudgetLimits {
            max_model_calls: Some(limit),
            ..Default::default()
        };
        let resource = InstalledBudget::install(store.clone(), budget, "length-retry", 1).unwrap();
        let profile = Arc::new(
            GovernanceProfile::new(
                Arc::new(resource),
                BudgetLimits::default(),
                ModelRetryPolicy::default(),
            )
            .unwrap(),
        );
        let mut parts = Components::default();
        parts.models.insert(
            "model".into(),
            model_with_endpoint(&server.url, "chat_completions", Some((128, 64))),
        );
        parts
            .prompts
            .insert("prompt".into(), Arc::new(StaticPrompt("test".into())));
        parts
            .policies
            .insert("approval".into(), Arc::new(Approve(approved.clone())));
        let mut tools = ToolCatalog::new();
        tools.insert(ToolEntry{
            definition:nofy_tool::types::ToolDefinition::function("edit",Some("edit"),json!({"type":"object","required":["path"],"properties":{"path":{"type":"string"}}})),
            dispatch:Arc::new(Effect(count.clone()))
        }).unwrap();
        parts.tool_packs.insert("tools".into(), tools);
        let checkpointer = Arc::new(InMemoryCheckpointer::default());
        let build = || {
            AgentBuilder::new("length-retry").model("model").prompt("prompt").tools("tools").policy("approval")
            .settings(Settings{model:json!({"stream":false,"max_output_tokens":64,"completion_length_retries":1}),..Default::default()})
            .compile(&parts).unwrap().with_governance(profile.clone()).with_checkpointer(checkpointer.clone())
        };
        let result = build()
            .invoke(RunInput::new("repair"), RunContext::new("thread", "root"))
            .await;
        assert_eq!(count.load(Ordering::SeqCst), 0);
        if broken {
            let Ok(RunOutcome::Paused { reason, .. }) = result else {
                panic!("expected uncertain transport pause: {result:?}");
            };
            assert_eq!(reason["kind"], "budget_uncertain");
            assert_eq!(reason["transport_failure"]["category"], "transport");
            assert_eq!(reason["transport_failure"]["code"], "response_transport");
            let physical = reason["physical_receipts"].as_array().unwrap();
            assert_eq!(physical.len(), 2);
            assert_eq!(
                physical[0]["observation"],
                json!({"kind":"usage","input_tokens":10,"output_tokens":5})
            );
            assert!(physical[1]["observation"].is_null());
            assert_ne!(physical[0]["request"]["id"], physical[1]["request"]["id"]);
            assert_eq!(server.capture.requests.lock().unwrap().len(), 2);
            let budget = store
                .inspect(&BudgetScope {
                    root_run_id: "root".into(),
                    identity: profile.identity().into(),
                })
                .await
                .unwrap()
                .unwrap();
            assert_eq!(budget.used, BudgetCost::default());
            assert_eq!(budget.reserved.model_calls, 2);
            assert_eq!(budget.reserved.output_tokens, 128);
            let replay = build()
                .invoke(RunInput::resume(), RunContext::new("thread", "root"))
                .await
                .unwrap();
            let RunOutcome::Paused {
                reason: replayed, ..
            } = replay
            else {
                panic!("unresolved provider request must remain paused: {replay:?}");
            };
            assert_eq!(replayed["kind"], "budget_uncertain");
            assert_eq!(replayed["physical_receipts"], reason["physical_receipts"]);
            assert_eq!(count.load(Ordering::SeqCst), 0);
            assert_eq!(server.capture.requests.lock().unwrap().len(), 2);
            let after = store
                .inspect(&BudgetScope {
                    root_run_id: "root".into(),
                    identity: profile.identity().into(),
                })
                .await
                .unwrap()
                .unwrap();
            assert_eq!(after.used, budget.used);
            assert_eq!(after.reserved, budget.reserved);
            continue;
        }
        let result = result.unwrap();
        if limit == 1 {
            assert!(
                matches!(result, RunOutcome::BudgetExceeded { .. }),
                "{result:?}"
            );
            assert!(server.capture.requests.lock().unwrap().is_empty());
        } else {
            assert!(matches!(result, RunOutcome::Paused { .. }), "{result:?}");
            assert_eq!(server.capture.requests.lock().unwrap().len(), 2);
            approved.store(true, Ordering::SeqCst);
            let resumed = build()
                .invoke(RunInput::resume(), RunContext::new("thread", "root"))
                .await
                .unwrap();
            assert!(
                matches!(resumed, RunOutcome::Completed { .. }),
                "{resumed:?}"
            );
            assert_eq!(count.load(Ordering::SeqCst), 1);
            assert_eq!(server.capture.requests.lock().unwrap().len(), 3);
            let budget = store
                .inspect(&BudgetScope {
                    root_run_id: "root".into(),
                    identity: profile.identity().into(),
                })
                .await
                .unwrap()
                .unwrap();
            assert_eq!(budget.used.model_calls, 3);
            assert_eq!(
                (budget.used.input_tokens, budget.used.output_tokens),
                (23, 12)
            );
            assert_eq!(budget.reserved, BudgetCost::default());
        }
    }
}

/// Exercise actual native protocol IO, durable SQLite receipts and the
/// ordinary Agent loop, not a mock model that claims its own usage.
#[tokio::test]
async fn confirmed_length_discard_recovers_as_new_semantic_operation() {
    use nofy_agent_runtime::{
        Admission, AgentBuilder, Checkpoint, Checkpointer, Components, Policy, RunInput,
        RunOutcome, RunState, Settings, StaticPrompt, ToolCall, ToolCatalog, ToolEntry,
        durable::SqliteStore, governance::*, model_journal::ModelJournalBinding,
    };
    use nofy_tool::runtime::{Tool, ToolCallContext, ToolError};
    use nofy_tool::types::ToolDescription;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    struct WriteOnce {
        path: std::path::PathBuf,
        writes: Arc<AtomicUsize>,
    }
    impl Tool for WriteOnce {
        type Args = Value;
        type Output = Value;
        fn id(&self) -> nofy_tool::protocol::ToolId {
            nofy_tool::protocol::ToolId::new("edit").unwrap()
        }
        fn description(&self, _: &nofy_tool::runtime::ListToolsContext) -> ToolDescription {
            let mut d = ToolDescription::new("edit", "Write the fixture exactly once");
            d.arguments_schema = Some(json!({"type":"object","required":["path"],
                "properties":{"path":{"type":"string"}}}));
            d
        }
        async fn run(&self, _: ToolCallContext, args: Value) -> Result<Value, ToolError> {
            assert_eq!(args, json!({"path":"safe"}));
            assert_eq!(self.writes.fetch_add(1, Ordering::SeqCst), 0);
            std::fs::write(&self.path, "verified").unwrap();
            Ok(json!({"written":true}))
        }
    }
    struct Approve(Arc<AtomicBool>);
    #[async_trait::async_trait]
    impl Policy for Approve {
        async fn admit(
            &self,
            call: &ToolCall,
            _: &RunState,
            _: &RunContext,
        ) -> Result<Admission, Error> {
            assert_eq!(call.arguments, json!({"path":"safe"}));
            Ok(if self.0.load(Ordering::SeqCst) {
                Admission::Allow
            } else {
                Admission::Pause(json!({"kind":"fixture_approval"}))
            })
        }
    }
    struct LostDiscardCheckpoint {
        store: Arc<SqliteStore>,
        armed: Arc<AtomicBool>,
        after_commit: bool,
    }
    #[async_trait::async_trait]
    impl Checkpointer for LostDiscardCheckpoint {
        fn is_durable(&self) -> bool {
            true
        }
        async fn load(&self, key: &str) -> Result<Option<Checkpoint>, Error> {
            self.store.load(key).await
        }
        async fn save(
            &self,
            key: &str,
            expected: Option<u64>,
            checkpoint: Checkpoint,
        ) -> Result<(), Error> {
            if checkpoint.state.last_model_discard.is_some()
                && checkpoint.state.pending_model.is_none()
                && self.armed.swap(false, Ordering::SeqCst)
            {
                if self.after_commit {
                    self.store.save(key, expected, checkpoint).await?;
                }
                return Err(Error::Checkpoint(
                    "fixture lost semantic repair commit".into(),
                ));
            }
            self.store.save(key, expected, checkpoint).await
        }
    }
    for (protocol, scenario) in [
        ("chat_completions", "recover"),
        ("responses", "recover"),
        ("messages", "recover"),
        ("chat_completions", "lost_before"),
        ("chat_completions", "lost_after"),
        ("responses", "hosted"),
        ("chat_completions", "custom"),
        ("chat_completions", "stall"),
        ("chat_completions", "budget"),
        ("chat_completions", "legacy"),
        ("chat_completions", "unknown"),
        ("chat_completions", "healthy"),
    ] {
        let partial = || {
            wire_tool_call(
                protocol,
                "partial_never_executed",
                "edit",
                r#"{"path":"#,
                true,
            )
        };
        let final_answer = || {
            if protocol == "messages" {
                frames(protocol, ordinary(protocol, "done"))
            } else {
                Wire::Json(ordinary(protocol, "done"))
            }
        };
        let plans = match scenario {
            "recover" | "lost_before" | "lost_after" => vec![
                partial(),
                wire_tool_call(
                    protocol,
                    "fresh_complete",
                    "edit",
                    r#"{"path":"safe"}"#,
                    false,
                ),
                final_answer(),
            ],
            "stall" => vec![partial(), partial()],
            "legacy" | "hosted" | "custom" | "budget" => vec![partial()],
            "unknown" => vec![Wire::Broken],
            _ => vec![final_answer()],
        };
        let server = server(plans).await;
        let (artifact, mut config) = declarations(protocol);
        if scenario != "custom" {
            config["native_codec"] = json!(match protocol {
                "chat_completions" => "chat_completions_v1",
                "responses" => "responses_v1",
                _ => "messages_v2",
            });
        }
        let artifact = ArtifactFactory.build(&artifact, &BTreeMap::new()).unwrap();
        let protocol_module = ProtocolFactory::trusted()
            .build(&config, &BTreeMap::from([("artifact".into(), artifact)]))
            .unwrap();
        let mut config = manifest()["profiles"][protocol]["connection"].clone();
        config["base_url"] = json!(server.url);
        config["allow_insecure_http"] = json!(true);
        config["allow_private_networks"] = json!(true);
        config["models"] = json!(["model"]);
        config["endpoint_limits"] =
            json!({"model":{"max_input_tokens":32768,"max_output_tokens":64}});
        let connection = ConnectionFactory::resilient(Arc::new(Credentials))
            .unwrap()
            .build(&config, &BTreeMap::new())
            .unwrap();
        let ModuleInstance::Model(model) = ProgrammedModelFactory::default()
            .build(
                &json!({"model":"model"}),
                &BTreeMap::from([
                    ("protocol".into(), protocol_module),
                    ("connection".into(), connection),
                ]),
            )
            .unwrap()
        else {
            panic!("native model");
        };
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("runtime.sqlite");
        let path = dir.path().join("safe.txt");
        let writes = Arc::new(AtomicUsize::new(0));
        let approved = Arc::new(AtomicBool::new(false));
        let lost = matches!(scenario, "lost_before" | "lost_after");
        let armed = Arc::new(AtomicBool::new(lost));
        let build = |store: Arc<SqliteStore>| {
            let profile = Arc::new(
                GovernanceProfile::new(
                    Arc::new(
                        InstalledBudget::install(
                            store.clone(),
                            BudgetLimits {
                                max_model_calls: Some(if scenario == "budget" { 1 } else { 4 }),
                                ..Default::default()
                            },
                            "discard@1",
                            1,
                        )
                        .unwrap(),
                    ),
                    Default::default(),
                    Default::default(),
                )
                .unwrap(),
            );
            let mut parts = Components::default();
            parts.models.insert("model".into(), model.clone());
            parts
                .prompts
                .insert("prompt".into(), Arc::new(StaticPrompt("test".into())));
            parts
                .policies
                .insert("approval".into(), Arc::new(Approve(approved.clone())));
            let mut tools = ToolCatalog::new();
            tools
                .insert(ToolEntry::typed(WriteOnce {
                    path: path.clone(),
                    writes: writes.clone(),
                }))
                .unwrap();
            parts.tool_packs.insert("tools".into(), tools);
            let scope = BudgetScope {
                root_run_id: "root".into(),
                identity: profile.identity().into(),
            };
            let mut model_settings = json!({"stream":protocol=="messages" || scenario=="unknown","max_output_tokens":64});
            if scenario == "hosted" {
                model_settings["hosted_tools"] = json!([{"type":"web_search"}]);
            }
            let agent = AgentBuilder::new("semantic-discard")
                .model("model")
                .prompt("prompt")
                .tools("tools")
                .policy("approval")
                .settings(Settings {
                    model: model_settings,
                    recover_confirmed_length: scenario != "legacy",
                    ..Default::default()
                })
                .compile(&parts)
                .unwrap()
                .with_governance(profile)
                .with_binding("journal", Arc::new(ModelJournalBinding))
                .with_checkpointer(Arc::new(LostDiscardCheckpoint {
                    store,
                    armed: armed.clone(),
                    after_commit: scenario == "lost_after",
                }));
            (agent, scope)
        };
        let mut store = Arc::new(SqliteStore::open(&db).unwrap());
        let (mut agent, scope) = build(store.clone());
        let mut outcome = agent
            .invoke(
                RunInput::new("write safely"),
                RunContext::new("thread", "root"),
            )
            .await;
        if lost {
            assert!(
                matches!(&outcome, Err(Error::Checkpoint(message)) if message.contains("fixture lost semantic repair commit")),
                "{outcome:?}"
            );
            assert_eq!(server.capture.requests.lock().unwrap().len(), 1);
            assert_eq!(
                store
                    .inspect(&scope)
                    .await
                    .unwrap()
                    .unwrap()
                    .used
                    .model_calls,
                1
            );
            drop(agent);
            drop(store);
            store = Arc::new(SqliteStore::open(&db).unwrap());
            let (next, reopened_scope) = build(store.clone());
            assert_eq!(scope, reopened_scope);
            agent = next;
            outcome = agent
                .invoke(RunInput::resume(), RunContext::new("thread", "root"))
                .await;
        }
        assert_eq!(writes.load(Ordering::SeqCst), 0, "{protocol} {scenario}");
        assert!(!path.exists());
        let ledger = store.inspect(&scope).await.unwrap().unwrap();
        match scenario {
            "recover" | "lost_before" | "lost_after" => {
                let Ok(RunOutcome::Paused { reason, state }) = outcome else {
                    panic!("{protocol} {outcome:?}");
                };
                assert_eq!(reason["kind"], "fixture_approval");
                assert_eq!(state.model_sequence, 2);
                assert!(state.last_model_discard.is_none());
                assert_eq!(ledger.used.model_calls, 2);
                assert_eq!(
                    (ledger.used.input_tokens, ledger.used.output_tokens),
                    (20, 10)
                );
                assert_eq!((state.input_tokens, state.output_tokens), (20, 10));
                assert!(
                    !serde_json::to_string(&state.messages)
                        .unwrap()
                        .contains("partial_never_executed")
                );
                let page = store
                    .budget_operation_page(scope.clone(), String::new(), 64)
                    .await
                    .unwrap();
                let failed = page["operations"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|op| op["accounting"] == "confirmed_failed_response")
                    .unwrap();
                assert_eq!(failed["used"]["model_calls"], 1);
                assert_eq!(failed["used"]["output_tokens"], 5);
                assert_eq!(failed["ledger_state"], "settled");
                drop(agent);
                drop(store);
                approved.store(true, Ordering::SeqCst);
                let reopened = Arc::new(SqliteStore::open(&db).unwrap());
                let (agent, scope) = build(reopened.clone());
                let RunOutcome::Completed { output, state } = agent
                    .invoke(RunInput::resume(), RunContext::new("thread", "root"))
                    .await
                    .unwrap()
                else {
                    panic!("resume {protocol}");
                };
                assert_eq!(output, "done");
                assert_eq!(state.model_sequence, 3);
                assert_eq!(writes.load(Ordering::SeqCst), 1);
                assert_eq!(std::fs::read_to_string(&path).unwrap(), "verified");
                let ledger = reopened.inspect(&scope).await.unwrap().unwrap();
                assert_eq!(ledger.used.model_calls, 3);
                assert_eq!(ledger.reserved, BudgetCost::default());
                let sent = server.capture.requests.lock().unwrap();
                assert_eq!(sent.len(), 3);
                let next = sent[1].1.to_string();
                assert_eq!(next.matches("reached its output limit").count(), 1);
                assert!(!next.contains("partial_never_executed"));
            }
            "stall" => {
                let Ok(RunOutcome::Paused { reason, state }) = outcome else {
                    panic!("{outcome:?}");
                };
                assert_eq!(reason["kind"], "model_semantic_stalled");
                assert!(state.pending_model.is_none());
                assert!(
                    agent
                        .model_retry_ticket("thread", "root")
                        .await
                        .unwrap()
                        .is_none()
                );
                assert_eq!(ledger.used.model_calls, 2);
                assert_eq!(ledger.reserved, BudgetCost::default());
                assert_eq!(server.capture.requests.lock().unwrap().len(), 2);
            }
            "budget" => {
                assert!(
                    matches!(outcome, Ok(RunOutcome::BudgetExceeded { .. })),
                    "{outcome:?}"
                );
                assert_eq!(ledger.used.model_calls, 1);
                assert_eq!(ledger.reserved, BudgetCost::default());
                assert_eq!(server.capture.requests.lock().unwrap().len(), 1);
            }
            "legacy" | "hosted" | "custom" => {
                assert!(
                    matches!(outcome, Err(Error::ModelFailure(_))),
                    "{outcome:?}"
                );
                assert_eq!(ledger.used.model_calls, 1);
                assert_eq!(server.capture.requests.lock().unwrap().len(), 1);
            }
            "unknown" => {
                let Ok(RunOutcome::Paused { reason, state }) = outcome else {
                    panic!("{outcome:?}");
                };
                assert_eq!(reason["kind"], "budget_uncertain");
                assert!(state.pending_model.is_some());
                assert!(state.last_model_discard.is_none());
                assert_eq!(server.capture.requests.lock().unwrap().len(), 1);
            }
            _ => {
                assert!(
                    matches!(outcome, Ok(RunOutcome::Completed { .. })),
                    "{outcome:?}"
                );
                assert_eq!(ledger.used.model_calls, 1);
                assert_eq!(server.capture.requests.lock().unwrap().len(), 1);
            }
        }
    }
}

#[tokio::test]
async fn tool_arguments_lexical_repair_empty_norm_and_malformed_feedback_across_protocols() {
    for profile in ["chat_completions", "responses", "messages"] {
        let streaming = profile == "messages";
        let server = server(vec![
            wire_tool_call(profile, "c_empty", "ping", "   ", false),
            wire_tool_call(
                profile,
                "c_lex",
                "echo",
                "\u{FEFF}{\"text\":\"line1\nline2\\d\"}",
                false,
            ),
            wire_tool_call(profile, "c_bad", "edit", "{\"path\":\"a", false),
            wire_tool_call(profile, "c_concat", "edit", "{\"a\":1}{\"b\":2}", false),
            wire_tool_call(profile, "c_fail", "edit", "{\"path\":\"a", false),
            wire_tool_call(profile, "c_trunc", "edit", "{\"path\":\"a", true),
        ])
        .await;
        let model = model(&server.url, profile);

        // 1. Whitespace-only arguments normalize to `{}`.
        let r1 = model
            .complete(
                request(json!({"stream": streaming})),
                &RunContext::default(),
            )
            .await
            .unwrap();
        assert_eq!(r1.tool_calls[0].arguments, json!({}), "{profile}");
        assert!(r1.malformed_tool_calls.is_empty(), "{profile}");

        // 2. BOM + bare newline + invalid backslash escape repaired lexically.
        let r2 = model
            .complete(
                request(json!({"stream": streaming})),
                &RunContext::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            r2.tool_calls[0].arguments,
            json!({"text": "line1\nline2\\d"}),
            "{profile}"
        );
        assert!(r2.malformed_tool_calls.is_empty(), "{profile}");

        // 3. Broken JSON returns explicit malformed_tool_calls entry in default feedback mode.
        let r3 = model
            .complete(
                request(json!({"stream": streaming})),
                &RunContext::default(),
            )
            .await
            .unwrap();
        assert_eq!(r3.tool_calls.len(), 1, "{profile}");
        assert_eq!(r3.tool_calls[0].arguments, json!({}), "{profile}");
        let err3 = r3
            .malformed_tool_calls
            .get("c_bad")
            .expect("malformed entry");
        assert!(err3.line.is_some() && err3.column.is_some(), "{profile}");
        assert_eq!(
            err3.raw_excerpt.as_deref(),
            Some("{\"path\":\"a"),
            "{profile}"
        );

        // 4. Concatenated JSON objects produce targeted split guidance.
        let r4 = model
            .complete(
                request(json!({"stream": streaming})),
                &RunContext::default(),
            )
            .await
            .unwrap();
        let err4 = r4
            .malformed_tool_calls
            .get("c_concat")
            .expect("concatenated entry");
        assert!(
            err4.message.contains("concatenated 2 JSON objects"),
            "{profile}: {}",
            err4.message
        );

        // 5. Explicit fail policy still rejects syntactically invalid arguments.
        let e5 = model
            .complete(
                request(json!({"stream": streaming, "malformed_tool_call_policy": "fail"})),
                &RunContext::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(failure_code(e5), "tool_arguments", "{profile}");

        // 6. Length-truncated malformed tool calls are dropped under complete_partial.
        let r6 = model
            .complete(
                request(json!({"stream": streaming, "length_policy": "complete_partial"})),
                &RunContext::default(),
            )
            .await
            .unwrap();
        assert!(r6.tool_calls.is_empty(), "{profile}");
        assert!(r6.malformed_tool_calls.is_empty(), "{profile}");
        assert_eq!(r6.output, "partial", "{profile}");
    }
}

#[tokio::test]
async fn structured_output_strips_fences_unwraps_double_encoded_and_reports_exact_paths() {
    let schema = json!({
        "type": "object",
        "required": ["ok", "count"],
        "additionalProperties": false,
        "properties": {
            "ok": {"type": "boolean"},
            "count": {"type": "integer", "minimum": 1}
        }
    });

    // Chat Completions: fenced JSON + path-level repair + schema_complete_at_cap at length.
    let mut at_cap = ordinary("chat_completions", "{\"ok\":true,\"count\":2}");
    at_cap["choices"][0]["finish_reason"] = json!("length");
    let server_chat = server(vec![
        Wire::Json(ordinary(
            "chat_completions",
            "```json\n{\"ok\":true,\"count\":1}\n```",
        )),
        Wire::Json(ordinary(
            "chat_completions",
            "{\"ok\":\"nope\",\"count\":0}",
        )),
        Wire::Json(ordinary("chat_completions", "{\"ok\":true,\"count\":3}")),
        Wire::Json(at_cap),
    ])
    .await;
    let chat = model(&server_chat.url, "chat_completions");

    let fenced = chat
        .complete(
            request(json!({"stream":false,"json_schema":schema,"structured_output_retries":0})),
            &RunContext::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        fenced.info.structured_output,
        Some(json!({"ok":true,"count":1}))
    );

    let repaired = chat
        .complete(
            request(json!({"stream":false,"json_schema":schema,"structured_output_retries":1})),
            &RunContext::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        repaired.info.structured_output,
        Some(json!({"ok":true,"count":3}))
    );
    {
        let reqs = server_chat.capture.requests.lock().unwrap();
        let repair_prompt = reqs[2].1["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|m| m["role"] == "user")
            .unwrap()["content"]
            .as_str()
            .unwrap();
        assert!(
            repair_prompt.contains("/ok:") || repair_prompt.contains("/count:"),
            "expected path-level schema violation in repair prompt, got: {repair_prompt}"
        );
    }

    let cap = chat
        .complete(
            request(json!({"stream":false,"json_schema":schema,"length_policy":"fail","structured_output_retries":0})),
            &RunContext::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        cap.info.structured_output,
        Some(json!({"ok":true,"count":2}))
    );

    // Messages StructuredOutput: double-encoded JSON string in value is unwrapped once.
    let mut double_encoded = message("");
    double_encoded["stop_reason"] = json!("tool_use");
    double_encoded["content"] = json!([{
        "type": "tool_use",
        "id": "final_de",
        "name": "StructuredOutput",
        "input": {"value": "{\"ok\":true,\"count\":4}"}
    }]);
    let server_msg = server(vec![Wire::Json(double_encoded)]).await;
    let msg = model(&server_msg.url, "messages");
    let unwrapped = msg
        .complete(
            request(json!({"stream":false,"json_schema":schema,"structured_output_retries":0})),
            &RunContext::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        unwrapped.info.structured_output,
        Some(json!({"ok":true,"count":4}))
    );
}

#[tokio::test]
async fn strict_tools_emits_strict_schema_and_falls_back_on_400_limit_error() {
    let strictable_tool = json!({
        "type": "function",
        "function": {
            "name": "lookup",
            "description": "Lookup record",
            "parameters": {
                "type": "object",
                "required": ["key"],
                "properties": {
                    "key": {"type": "string", "minLength": 1},
                    "limit": {"type": "integer", "minimum": 1}
                }
            }
        }
    });
    let non_strictable_tool = json!({
        "type": "function",
        "function": {
            "name": "open_bag",
            "parameters": {"type": "object"}
        }
    });

    for profile in ["chat_completions", "responses", "messages"] {
        let server = server(vec![
            Wire::Error(
                400,
                json!({"error":{"type":"invalid_request_error","message":"Exceeded maximum of 20 strict tools in grammar"}}),
            ),
            Wire::Json(ordinary(profile, "recovered")),
        ])
        .await;
        let model = model(&server.url, profile);

        // require mode fails fast at admit if any tool cannot be made strict.
        let mut bad_req = request(json!({"stream":false,"strict_tools":"require"}));
        bad_req.tools = serde_json::from_value(json!([non_strictable_tool])).unwrap();
        assert_eq!(
            failure_code(
                model
                    .request_bound(&bad_req, &RunContext::default())
                    .await
                    .unwrap_err()
            ),
            "strict_tool_schema",
            "{profile}"
        );

        // prefer mode reserves +1 retry budget, sends strict:true first, then downgrades on 400.
        let mut req = request(json!({"stream":false,"strict_tools":"prefer"}));
        req.tools = serde_json::from_value(json!([strictable_tool, non_strictable_tool])).unwrap();
        assert_eq!(
            model
                .request_bound(&req, &RunContext::default())
                .await
                .unwrap()
                .max_calls,
            2,
            "{profile}"
        );
        let res = model.complete(req, &RunContext::default()).await.unwrap();
        assert_eq!(res.output, "recovered", "{profile}");
        assert_eq!(
            res.info.provider["strict_tools_fallback"],
            json!(true),
            "{profile}"
        );

        let captured = server.capture.requests.lock().unwrap();
        assert_eq!(captured.len(), 2, "{profile}");
        let (first_tool_0, second_tool_0) = if profile == "chat_completions" {
            (
                &captured[0].1["tools"][0]["function"],
                &captured[1].1["tools"][0]["function"],
            )
        } else {
            (&captured[0].1["tools"][0], &captured[1].1["tools"][0])
        };
        assert_eq!(first_tool_0["strict"], json!(true), "{profile}");
        assert!(second_tool_0.get("strict").is_none(), "{profile}");
    }
}

#[tokio::test]
async fn structured_output_falls_back_from_native_format_conflict_while_keeping_tools() {
    let schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["ok", "count"],
        "properties": {
            "ok": {"type": "boolean"},
            "count": {"type": "integer"}
        }
    });
    let tool = json!({
        "type": "function",
        "function": {
            "name": "lookup",
            "description": "Lookup value",
            "parameters": {
                "type": "object",
                "required": ["key"],
                "properties": {"key": {"type": "string"}}
            }
        }
    });

    for profile in ["chat_completions", "responses"] {
        // auto (default): 400 format+tools conflict falls back cleanly, keeps tools intact, validates locally.
        let srv = server(vec![
            Wire::Error(
                400,
                json!({"error":{"type":"invalid_request_error","message":"structured response_format with tools/MCP is not supported"}}),
            ),
            Wire::Json(ordinary(profile, "```json\n{\"ok\":true,\"count\":7}\n```")),
            Wire::Json(ordinary(profile, "{\"ok\":true,\"count\":8}")),
            Wire::Error(
                400,
                json!({"error":{"type":"invalid_request_error","message":"structured response_format with tools/MCP is not supported"}}),
            ),
        ])
        .await;
        let m = model(&srv.url, profile);

        let mut req_auto =
            request(json!({"stream":false,"json_schema":schema,"structured_output_retries":0}));
        req_auto.tools = serde_json::from_value(json!([tool])).unwrap();
        assert_eq!(
            m.request_bound(&req_auto, &RunContext::default())
                .await
                .unwrap()
                .max_calls,
            2,
            "{profile} auto reserves +1 format fallback call"
        );
        let res = m.complete(req_auto, &RunContext::default()).await.unwrap();
        assert_eq!(
            res.info.structured_output,
            Some(json!({"ok":true,"count":7})),
            "{profile}"
        );
        assert_eq!(
            res.info.provider["structured_format_fallback"],
            json!(true),
            "{profile}"
        );

        // prompt: omits native response_format/text.format upfront, keeps tools, no +1 budget.
        let mut req_prompt = request(
            json!({"stream":false,"json_schema":schema,"structured_output_retries":0,"structured_output_fallback":"prompt"}),
        );
        req_prompt.tools = serde_json::from_value(json!([tool])).unwrap();
        assert_eq!(
            m.request_bound(&req_prompt, &RunContext::default())
                .await
                .unwrap()
                .max_calls,
            1,
            "{profile} prompt mode needs no fallback call"
        );
        let res_prompt = m
            .complete(req_prompt, &RunContext::default())
            .await
            .unwrap();
        assert_eq!(
            res_prompt.info.structured_output,
            Some(json!({"ok":true,"count":8})),
            "{profile}"
        );
        assert_eq!(
            res_prompt.info.provider["structured_format_fallback"],
            json!(true),
            "{profile}"
        );

        // off: does not fall back on 400.
        let mut req_off = request(
            json!({"stream":false,"json_schema":schema,"structured_output_retries":0,"structured_output_fallback":"off"}),
        );
        req_off.tools = serde_json::from_value(json!([tool])).unwrap();
        assert_eq!(
            m.request_bound(&req_off, &RunContext::default())
                .await
                .unwrap()
                .max_calls,
            1,
            "{profile} off mode reserves 1 call"
        );
        assert!(
            m.complete(req_off, &RunContext::default()).await.is_err(),
            "{profile}"
        );

        let captured = srv.capture.requests.lock().unwrap();
        assert_eq!(captured.len(), 4, "{profile}");
        assert!(
            captured[0].1["tools"]
                .as_array()
                .is_some_and(|t| t.len() == 1),
            "{profile}"
        );
        assert!(
            captured[1].1["tools"]
                .as_array()
                .is_some_and(|t| t.len() == 1),
            "{profile} tools preserved on fallback"
        );
        assert!(
            captured[2].1["tools"]
                .as_array()
                .is_some_and(|t| t.len() == 1),
            "{profile} tools preserved in prompt mode"
        );
        if profile == "chat_completions" {
            assert!(captured[0].1.get("response_format").is_some());
            assert!(captured[1].1.get("response_format").is_none());
            assert!(captured[2].1.get("response_format").is_none());
        } else {
            assert!(captured[0].1.get("text").is_some());
            assert!(captured[1].1.get("text").is_none());
            assert!(captured[2].1.get("text").is_none());
        }
    }
}

#[tokio::test]
async fn messages_http_error_does_not_retry_on_structured_format_conflict() {
    let schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["ok"],
        "properties": {"ok": {"type": "boolean"}}
    });
    let tool = json!({
        "type": "function",
        "function": {
            "name": "lookup",
            "parameters": {"type": "object", "required": ["k"], "properties": {"k": {"type": "string"}}}
        }
    });
    let srv = server(vec![Wire::Error(
        400,
        json!({"error":{"type":"invalid_request_error","message":"structured response_format with tools is not supported"}}),
    )])
    .await;
    let m = model(&srv.url, "messages");
    let mut req =
        request(json!({"stream":false,"json_schema":schema,"structured_output_retries":2}));
    req.tools = serde_json::from_value(json!([tool])).unwrap();
    let err = m.complete(req, &RunContext::default()).await.unwrap_err();
    assert_eq!(failure_code(err), "invalid_request_error");
    assert_eq!(
        srv.capture.requests.lock().unwrap().len(),
        1,
        "messages must fail immediately instead of retrying the identical request"
    );
}

#[tokio::test]
async fn chat_and_responses_lexical_repair_writes_canonical_json_back_into_opaque_history() {
    for profile in ["chat_completions", "responses"] {
        let srv = server(vec![wire_tool_call(
            profile,
            "c_lex",
            "echo",
            "\u{FEFF}{\"text\":\"line1\nline2\\d\"}",
            false,
        )])
        .await;
        let m = model(&srv.url, profile);
        let res = m
            .complete(request(json!({"stream":false})), &RunContext::default())
            .await
            .unwrap();
        assert_eq!(
            res.tool_calls[0].arguments,
            json!({"text": "line1\nline2\\d"})
        );
        let opaque_arg = match &res.messages[0] {
            Message::Opaque { value, .. } if profile == "chat_completions" => value["tool_calls"]
                [0]["function"]["arguments"]
                .as_str()
                .expect("opaque chat arguments string")
                .to_owned(),
            Message::Opaque { value, .. } => value["arguments"]
                .as_str()
                .expect("opaque responses arguments string")
                .to_owned(),
            other => panic!("expected opaque message, got {other:?}"),
        };
        let reparsed: Value = serde_json::from_str(&opaque_arg)
            .expect("repaired arguments persisted to opaque history must be valid RFC 8259 JSON");
        assert_eq!(reparsed, json!({"text": "line1\nline2\\d"}), "{profile}");
    }
}

#[tokio::test]
async fn structured_schema_wire_strictness_transforms_strictable_and_downgrades_non_strictable() {
    let strictable_optional = json!({
        "type": "object",
        "required": ["ok"],
        "properties": {
            "ok": {"type": "boolean"},
            "note": {"type": "string", "minLength": 1}
        }
    });
    let non_strictable_ref = json!({
        "$defs": {
            "answer": {
                "type": "object",
                "required": ["ok"],
                "additionalProperties": false,
                "properties": {"ok": {"type": "boolean"}}
            }
        },
        "$ref": "#/$defs/answer"
    });
    for profile in ["chat_completions", "responses"] {
        let srv = server(vec![
            Wire::Json(ordinary(profile, "{\"ok\":true}")),
            Wire::Json(ordinary(profile, "{\"ok\":true}")),
        ])
        .await;
        let m = model(&srv.url, profile);
        m.complete(
            request(json!({"stream":false,"json_schema":strictable_optional,"structured_output_retries":0})),
            &RunContext::default(),
        )
        .await
        .unwrap();
        m.complete(
            request(json!({"stream":false,"json_schema":non_strictable_ref,"structured_output_retries":0})),
            &RunContext::default(),
        )
        .await
        .unwrap();
        let captured = srv.capture.requests.lock().unwrap();
        let (fmt0, fmt1) = if profile == "chat_completions" {
            (
                &captured[0].1["response_format"]["json_schema"],
                &captured[1].1["response_format"]["json_schema"],
            )
        } else {
            (
                &captured[0].1["text"]["format"],
                &captured[1].1["text"]["format"],
            )
        };
        assert_eq!(fmt0["strict"], json!(true), "{profile}");
        assert_eq!(
            fmt0["schema"]["additionalProperties"],
            json!(false),
            "{profile}"
        );
        assert!(
            fmt0["schema"]["required"]
                .as_array()
                .unwrap()
                .contains(&json!("note")),
            "{profile}: strict transform must make optional property required+nullable"
        );
        assert_eq!(
            fmt1["strict"],
            json!(false),
            "{profile}: non-strictable $ref schema must downgrade to strict:false"
        );
    }
}

#[tokio::test]
async fn protocol_admit_handles_max_request_budget_combinations_cleanly() {
    let schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["ok"],
        "properties": {"ok": {"type": "boolean"}}
    });
    let tool = json!({
        "type": "function",
        "function": {
            "name": "lookup",
            "parameters": {"type": "object", "required": ["k"], "properties": {"k": {"type": "string"}}}
        }
    });
    let srv = server(vec![]).await;

    // Chat Completions max valid combination: 1 + 5 retries + 1 strict_fallback + 1 format_fallback = 8 <= 8.
    let chat = model(&srv.url, "chat_completions");
    let mut max_chat = request(json!({
        "stream": false,
        "json_schema": schema,
        "structured_output_retries": 5,
        "strict_tools": "prefer",
        "structured_output_fallback": "auto"
    }));
    max_chat.tools = serde_json::from_value(json!([tool])).unwrap();
    assert_eq!(
        chat.request_bound(&max_chat, &RunContext::default())
            .await
            .unwrap()
            .max_calls,
        8
    );

    // Messages impossible overflow combination (1 + 5 + 4 + 1 = 11 > 8) reports invalid_settings cleanly.
    let msg = model(&srv.url, "messages");
    let mut overflow_msg = request(json!({
        "stream": false,
        "json_schema": schema,
        "structured_output_retries": 5,
        "hosted_tools": [{"type": "web_search_20250305", "name": "web_search"}],
        "hosted_tool_rounds": 4,
        "strict_tools": "prefer"
    }));
    overflow_msg.tools = serde_json::from_value(json!([tool])).unwrap();
    assert_eq!(
        failure_code(
            msg.request_bound(&overflow_msg, &RunContext::default())
                .await
                .unwrap_err()
        ),
        "invalid_settings"
    );
}

#[tokio::test]
async fn reasoning_only_length_truncation_reports_completion_length_not_empty_response() {
    for profile in ["chat_completions", "responses", "messages"] {
        let (length_body, normal_empty_body) = match profile {
            "chat_completions" => (
                json!({
                    "id": "chat_len",
                    "model": "model",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": "",
                            "reasoning_content": "deep reasoning that exhausted max_completion_tokens"
                        },
                        "finish_reason": "length"
                    }],
                    "usage": {"prompt_tokens": 12, "completion_tokens": 1024}
                }),
                json!({
                    "id": "chat_empty",
                    "model": "model",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": "",
                            "reasoning_content": "thought without emitting output"
                        },
                        "finish_reason": "stop"
                    }],
                    "usage": {"prompt_tokens": 12, "completion_tokens": 20}
                }),
            ),
            "responses" => (
                json!({
                    "id": "resp_len",
                    "status": "incomplete",
                    "incomplete_details": {"reason": "max_output_tokens"},
                    "output": [{
                        "type": "reasoning",
                        "id": "reason_1",
                        "summary": [{"type": "summary_text", "text": "deep reasoning"}]
                    }],
                    "usage": {"input_tokens": 12, "output_tokens": 1024}
                }),
                json!({
                    "id": "resp_empty",
                    "status": "completed",
                    "output": [{
                        "type": "reasoning",
                        "id": "reason_2",
                        "summary": [{"type": "summary_text", "text": "thought without message"}]
                    }],
                    "usage": {"input_tokens": 12, "output_tokens": 20}
                }),
            ),
            "messages" => (
                json!({
                    "id": "msg_len",
                    "type": "message",
                    "role": "assistant",
                    "model": "model",
                    "content": [{
                        "type": "thinking",
                        "thinking": "deep thinking that exhausted max_tokens",
                        "signature": "sig_1"
                    }],
                    "stop_reason": "max_tokens",
                    "usage": {"input_tokens": 12, "output_tokens": 1024}
                }),
                json!({
                    "id": "msg_empty",
                    "type": "message",
                    "role": "assistant",
                    "model": "model",
                    "content": [{
                        "type": "thinking",
                        "thinking": "thought without text",
                        "signature": "sig_2"
                    }],
                    "stop_reason": "end_turn",
                    "usage": {"input_tokens": 12, "output_tokens": 20}
                }),
            ),
            _ => unreachable!(),
        };

        // Test both JSON and SSE streaming modes across every protocol.
        let sse_length = if profile == "responses" {
            Wire::Sse(vec![
                (
                    "response.created".into(),
                    json!({"type":"response.created","response":{"id":"resp_len","output":[]}})
                        .to_string(),
                ),
                (
                    "response.output_item.added".into(),
                    json!({"type":"response.output_item.added","output_index":0,"item":length_body["output"][0]})
                        .to_string(),
                ),
                (
                    "response.reasoning_summary_text.delta".into(),
                    json!({"type":"response.reasoning_summary_text.delta","delta":"deep reasoning"})
                        .to_string(),
                ),
                (
                    "response.output_item.done".into(),
                    json!({"type":"response.output_item.done","output_index":0,"item":length_body["output"][0]})
                        .to_string(),
                ),
                (
                    "response.incomplete".into(),
                    json!({"type":"response.incomplete","response":length_body}).to_string(),
                ),
            ])
        } else {
            frames(profile, length_body.clone())
        };

        let srv = server(vec![
            Wire::Json(length_body),
            sse_length,
            Wire::Json(normal_empty_body),
        ])
        .await;
        let m = model(&srv.url, profile);

        let err_json = m
            .complete(request(json!({"stream": false})), &RunContext::default())
            .await
            .unwrap_err();
        assert_eq!(
            failure_code(err_json),
            "completion_length",
            "{profile} json reasoning-only length truncation"
        );

        let err_sse = m
            .complete(request(json!({"stream": true})), &RunContext::default())
            .await
            .unwrap_err();
        assert_eq!(
            failure_code(err_sse),
            "completion_length",
            "{profile} sse reasoning-only length truncation"
        );

        let err_empty = m
            .complete(request(json!({"stream": false})), &RunContext::default())
            .await
            .unwrap_err();
        assert_eq!(
            failure_code(err_empty),
            "empty_response",
            "{profile} non-length empty response must still report empty_response"
        );
    }
}

#[cfg(feature = "rhai")]
#[tokio::test]
async fn active_tool_projection_preserves_native_reasoning_and_call_identity_on_every_wire() {
    use nofy_agent_executors::code::{ContextPolicyFactory, Trusted};
    use nofy_agent_runtime::{
        AgentBuilder, Components, InMemoryCheckpointer, RunInput, RunOutcome, Settings,
        StaticPrompt, ToolCatalog, ToolEntry, model_journal::ModelJournalBinding,
    };
    use nofy_tool::runtime::{ContentBlock, Tool, ToolCallContext, ToolError, ToolOutput};
    use nofy_tool::types::ToolDescription;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(serde::Serialize)]
    struct ResultValue {
        private: &'static str,
    }
    impl ToolOutput for ResultValue {
        fn model_output(&self) -> Vec<ContentBlock> {
            vec![ContentBlock::Text {
                text: "VISIBLE-VERIFIED-ROW ".repeat(240),
            }]
        }
    }
    struct Inspect(Arc<AtomicUsize>);
    impl Tool for Inspect {
        type Args = Value;
        type Output = ResultValue;
        fn id(&self) -> nofy_tool::protocol::ToolId {
            nofy_tool::protocol::ToolId::new("inspect").unwrap()
        }
        fn description(&self, _: &nofy_tool::runtime::ListToolsContext) -> ToolDescription {
            let mut d = ToolDescription::new("inspect", "Read verified fixture rows");
            d.arguments_schema =
                Some(json!({"type":"object","properties":{"path":{"type":"string"}}}));
            d
        }
        async fn run(&self, _: ToolCallContext, _: Value) -> Result<ResultValue, ToolError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(ResultValue {
                private: "PRIVATE-INTERNAL-NOT-TO-MODEL",
            })
        }
    }
    struct Summarize(AtomicUsize);
    #[async_trait::async_trait]
    impl Model for Summarize {
        async fn complete(
            &self,
            request: ModelRequest,
            _: &RunContext,
        ) -> Result<nofy_agent_runtime::ModelResponse, Error> {
            let data = serde_json::to_string(&request).unwrap();
            assert!(data.contains("VISIBLE-VERIFIED-ROW"));
            assert!(!data.contains("PRIVATE-INTERNAL-NOT-TO-MODEL"));
            assert!(request.tools.is_empty());
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(nofy_agent_runtime::ModelResponse {
                output: "Verified rows observed; call identity retained.".into(),
                input_tokens: 3,
                output_tokens: 2,
                ..Default::default()
            })
        }
    }
    for profile in ["chat_completions", "responses", "messages"] {
        let first = tool_answer(profile);
        let server = server(vec![
            frames(profile, first),
            frames(profile, ordinary(profile, "done")),
        ])
        .await;
        let provider = model(&server.url, profile);
        let summary = Arc::new(Summarize(AtomicUsize::new(0)));
        let source =
            include_str!("../../../modules/agent-foundation/context-compaction/compact.rhai");
        let ModuleInstance::ContextPolicy(policy)=ContextPolicyFactory::new(Arc::new(Trusted)).build(&json!({"source":source,"model":true,"active_projection":true,
            "parameters":{"mode":"tail_keep","context_window":8192,"threshold_percent":10,"keep_turns":2,"manual_prefix":"/compact","summary_prompt":"Summarize facts","model_settings":{}}}),&BTreeMap::from([("model".into(),ModuleInstance::Model(summary.clone()))])).unwrap() else {panic!("policy")};
        let counter = Arc::new(AtomicUsize::new(0));
        let mut tools = ToolCatalog::new();
        tools
            .insert(ToolEntry::typed(Inspect(counter.clone())))
            .unwrap();
        let mut components = Components::default();
        components.models.insert("provider".into(), provider);
        components
            .prompts
            .insert("prompt".into(), Arc::new(StaticPrompt("system".into())));
        components.tool_packs.insert("inspect".into(), tools);
        let agent = AgentBuilder::new("native-projection")
            .model("provider")
            .prompt("prompt")
            .tools("inspect")
            .settings(Settings {
                model: json!({"reasoning_effort":"high","stream":true}),
                ..Default::default()
            })
            .compile(&components)
            .unwrap()
            .with_context_policy("active-compact", policy)
            .unwrap()
            .with_binding("journal", Arc::new(ModelJournalBinding))
            .with_checkpointer(Arc::new(InMemoryCheckpointer::default()));
        let RunOutcome::Completed { state, .. } = agent
            .invoke(
                RunInput::new("inspect rows and report"),
                RunContext::new("wire-thread", "wire-run"),
            )
            .await
            .unwrap()
        else {
            panic!("completed {profile}")
        };
        assert_eq!(counter.load(Ordering::SeqCst), 1, "{profile}");
        assert_eq!(summary.0.load(Ordering::SeqCst), 1, "{profile}");
        assert_eq!(state.context_progress.active_projections.len(), 1);
        assert!(
            serde_json::to_string(&state.messages)
                .unwrap()
                .contains("PRIVATE-INTERNAL-NOT-TO-MODEL")
        );
        assert!(
            matches!(&state.context_progress.active_projections[0].summary, Message::Tool{call_id,is_error:false,..} if call_id=="call_1")
        );
        let captured = server.capture.requests.lock().unwrap();
        assert_eq!(captured.len(), 2);
        let body = &captured[1].1;
        let wire = body.to_string();
        assert!(
            wire.contains("Nofy compacted model view"),
            "{profile}: {wire}"
        );
        assert!(!wire.contains("VISIBLE-VERIFIED-ROW"), "{profile}");
        assert!(!wire.contains("PRIVATE-INTERNAL-NOT-TO-MODEL"), "{profile}");
        match profile {
            "chat_completions" => {
                let items = body["messages"].as_array().unwrap();
                assert!(
                    items
                        .iter()
                        .any(|item| item["reasoning_content"] == "consider"
                            && item["tool_calls"][0]["id"] == "call_1")
                );
                assert!(
                    items
                        .iter()
                        .any(|item| item["role"] == "tool" && item["tool_call_id"] == "call_1")
                );
            }
            "responses" => {
                let items = body["input"].as_array().unwrap();
                assert!(items.iter().any(
                    |item| item["type"] == "reasoning" && item["encrypted_content"] == "sealed"
                ));
                assert!(
                    items
                        .iter()
                        .any(|item| item["type"] == "function_call" && item["call_id"] == "call_1")
                );
                assert!(
                    items
                        .iter()
                        .any(|item| item["type"] == "function_call_output"
                            && item["call_id"] == "call_1")
                );
            }
            _ => {
                let blocks = body["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .flat_map(|m| m["content"].as_array().unwrap())
                    .collect::<Vec<_>>();
                assert!(
                    blocks
                        .iter()
                        .any(|b| b["type"] == "thinking" && b["signature"] == "sealed")
                );
                assert!(
                    blocks
                        .iter()
                        .any(|b| b["type"] == "tool_use" && b["id"] == "call_1")
                );
                assert!(
                    blocks
                        .iter()
                        .any(|b| b["type"] == "tool_result" && b["tool_use_id"] == "call_1")
                );
            }
        }
    }
}

#[tokio::test]
async fn native_epoch_certificate_is_explicit_pure_and_preserves_only_visible_output() {
    use nofy_agent_runtime::model::native_epoch::ClosedNativeExchange;
    let server = server(vec![Wire::Json(chat("visible answer"))]).await;
    let (artifact, mut config) = declarations("chat_completions");
    config["native_epoch"] = json!(true);
    let artifact = ArtifactFactory.build(&artifact, &BTreeMap::new()).unwrap();
    let protocol = ProtocolFactory::trusted()
        .build(&config, &BTreeMap::from([("artifact".into(), artifact)]))
        .unwrap();
    let mut config = manifest()["profiles"]["chat_completions"]["connection"].clone();
    config["base_url"] = json!(server.url);
    config["allow_insecure_http"] = json!(true);
    config["models"] = json!(["model"]);
    let connection = ConnectionFactory::new(Arc::new(Credentials))
        .unwrap()
        .build(&config, &BTreeMap::new())
        .unwrap();
    let ModuleInstance::Model(epoch_model) = ProgrammedModelFactory::default()
        .build(
            &json!({"model":"model"}),
            &BTreeMap::from([
                ("protocol".into(), protocol),
                ("connection".into(), connection),
            ]),
        )
        .unwrap()
    else {
        panic!("model")
    };
    let stamped = epoch_model
        .complete(request(json!({"stream":false})), &RunContext::default())
        .await
        .unwrap();
    assert!(epoch_model.native_epoch_identity().unwrap().is_some());
    let producer = stamped.info.provider["_model_runtime"]["native_epoch_adapter"]
        .as_str()
        .unwrap()
        .to_owned();
    let value = json!({"role":"assistant","content":"visible answer","reasoning_content":"never-summary","tool_calls":[{"id":"local-1","type":"function","function":{"name":"read","arguments":"{}"}}]});
    let mut exchange = ClosedNativeExchange {
        start: 2,
        end: 4,
        operation_id: "fixture-exchange".into(),
        source_digest: "fixture-digest".into(),
        producer_adapter_identity: Some(producer),
        native_messages: vec![Message::Opaque {
            provider: "openai.chat_completions/v1".into(),
            value,
        }],
        local_call_ids: vec!["local-1".into()],
        visible_local_results: vec![],
        stop_reason: "tool_calls".into(),
    };
    let context = RunContext::new("thread", "run");
    let cert = epoch_model
        .certify_native_epoch(&exchange, &context)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cert.source_digest, exchange.source_digest);
    assert_eq!(cert.assistant_text, "visible answer");
    assert!(
        !serde_json::to_string(&cert)
            .unwrap()
            .contains("never-summary")
    );
    assert!(
        model(&server.url, "chat_completions")
            .certify_native_epoch(&exchange, &context)
            .await
            .unwrap()
            .is_none()
    );
    exchange.local_call_ids = vec!["wrong".into()];
    assert!(
        epoch_model
            .certify_native_epoch(&exchange, &context)
            .await
            .unwrap()
            .is_none()
    );
    exchange.local_call_ids = vec!["local-1".into()];
    if let Message::Opaque { value, .. } = &mut exchange.native_messages[0] {
        value["audio"] = json!({"unknown":"retained"});
    }
    assert!(
        epoch_model
            .certify_native_epoch(&exchange, &context)
            .await
            .unwrap()
            .is_none()
    );
    if let Message::Opaque { value, .. } = &mut exchange.native_messages[0] {
        value.as_object_mut().unwrap().remove("audio");
    }
    exchange.producer_adapter_identity = Some("another-adapter".into());
    assert!(
        epoch_model
            .certify_native_epoch(&exchange, &context)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        server.capture.requests.lock().unwrap().len(),
        1,
        "pure certificate must never add a provider request"
    );
}

#[tokio::test]
async fn installed_native_route_policy_enables_exact_fresh_retry_without_fixture_authority() {
    use nofy_agent_executors::models::declarative::{
        GenerationRoutePolicy, NativeCodec, TrustedGenerationRoute,
    };
    use nofy_agent_runtime::events::RunEvent;
    use nofy_agent_runtime::{
        AgentBuilder, Components, InMemoryCheckpointer, RunInput, RunOutcome, Settings,
        StaticPrompt, governance::*,
    };
    for (trusted, partial_stream) in [(false, false), (true, false), (false, true), (true, true)] {
        let first = if partial_stream {
            Wire::BrokenAfter(format!(
                "event: message\ndata: {}\n\n",
                json!({
                    "choices":[{"index":0,"delta":{"role":"assistant","content":"discarded-native-preview",
                    "tool_calls":[{"index":0,"id":"discarded-partial-tool","type":"function",
                        "function":{"name":"write_file","arguments":"{"}}]},"finish_reason":null}]
                })
            ))
        } else {
            Wire::Error(
                500,
                json!({"error":{"message":"lost upstream answer","type":"server_error"}}),
            )
        };
        let winner = if partial_stream {
            frames("chat_completions", chat("recovered"))
        } else {
            Wire::Json(chat("recovered"))
        };
        let server = server(vec![first, winner]).await;
        let (artifact, mut config) = declarations("chat_completions");
        config["native_codec"] = json!("chat_completions_v1");
        let artifact = ArtifactFactory.build(&artifact, &BTreeMap::new()).unwrap();
        let protocol = ProtocolFactory::trusted()
            .build(&config, &BTreeMap::from([("artifact".into(), artifact)]))
            .unwrap();
        let mut config = manifest()["profiles"]["chat_completions"]["connection"].clone();
        config["base_url"] = json!(server.url);
        config["allow_insecure_http"] = json!(true);
        config["allow_private_networks"] = json!(true);
        config["models"] = json!(["model"]);
        let grant = TrustedGenerationRoute {
            base_url: server.url.clone(),
            model: "model".into(),
            codec: NativeCodec::ChatCompletionsV1,
            credential_reference: Some("MODEL_KEY".into()),
        };
        let policy = GenerationRoutePolicy::with_trusted_routes(if trusted {
            vec![grant]
        } else {
            Vec::new()
        })
        .unwrap();
        let connection = ConnectionFactory::resilient(Arc::new(Credentials))
            .unwrap()
            .with_generation_policy(policy)
            .build(&config, &BTreeMap::new())
            .unwrap();
        let ModuleInstance::Model(model) = ProgrammedModelFactory::default()
            .build(
                &json!({"model":"model"}),
                &BTreeMap::from([
                    ("protocol".into(), protocol),
                    ("connection".into(), connection),
                ]),
            )
            .unwrap()
        else {
            panic!("model")
        };
        let mut components = Components::default();
        components.models.insert("m".into(), model);
        components
            .prompts
            .insert("p".into(), Arc::new(StaticPrompt("answer".into())));
        let store = Arc::new(InMemoryBudgetStore::default());
        let profile = Arc::new(
            GovernanceProfile::new(
                Arc::new(
                    InstalledBudget::install(
                        store.clone(),
                        BudgetLimits::default(),
                        "native-effect",
                        2,
                    )
                    .unwrap(),
                ),
                BudgetLimits {
                    max_concurrent_operations: Some(1),
                    ..Default::default()
                },
                ModelRetryPolicy {
                    max_attempts: 2,
                    base_delay_ms: 0,
                    max_delay_ms: 100,
                },
            )
            .unwrap(),
        );
        let agent = AgentBuilder::new("native-effect")
            .model("m")
            .prompt("p")
            .settings(Settings {
                model: json!({"stream":partial_stream}),
                ..Default::default()
            })
            .compile(&components)
            .unwrap()
            .with_checkpointer(Arc::new(InMemoryCheckpointer::default()))
            .with_governance(profile.clone());
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let (result, observed) = tokio::join!(
            agent.stream(
                RunInput::new("question"),
                RunContext::new("thread", "run"),
                tx
            ),
            async {
                let mut events = Vec::new();
                while let Some(event) = rx.recv().await {
                    events.push(event);
                }
                events
            }
        );
        let result = result.unwrap();
        let phases: Vec<_> = observed
            .iter()
            .filter_map(|event| {
                let RunEvent::ModelDelta {
                    delta: ModelDelta::Status { name, data },
                } = event
                else {
                    return None;
                };
                if name != "nofy_model_attempt_v1" {
                    return None;
                }
                Some((
                    data["attempt"].as_u64().unwrap(),
                    data["phase"].as_str().unwrap(),
                ))
            })
            .collect();
        let expected = if trusted {
            vec![
                (0, "started"),
                (0, "stream_interrupted"),
                (1, "started"),
                (1, "stream_completed"),
                (1, "selected"),
            ]
        } else {
            vec![(0, "started"), (0, "stream_interrupted")]
        };
        assert_eq!(
            phases, expected,
            "trusted={trusted}, partial_stream={partial_stream}"
        );
        if partial_stream {
            assert!(observed.iter().any(|event| matches!(event, RunEvent::ModelDelta{delta:ModelDelta::Text{text}} if text=="discarded-native-preview")));
            assert!(observed.iter().any(|event| matches!(event, RunEvent::ModelDelta{delta:ModelDelta::ToolCall{id:Some(id),..}} if id=="discarded-partial-tool")));
        }
        assert!(
            !observed
                .iter()
                .any(|event| matches!(event, RunEvent::ToolStarted { .. }))
        );
        let commits: Vec<_> = observed
            .iter()
            .filter_map(|event| match event {
                RunEvent::ModelCompleted { output } => Some(output.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(commits, if trusted { vec!["recovered"] } else { vec![] });
        if let RunOutcome::Completed { state, .. } | RunOutcome::Paused { state, .. } = &result {
            let history = serde_json::to_string(&state.messages).unwrap();
            assert!(!history.contains("discarded-native-preview"));
            assert!(!history.contains("discarded-partial-tool"));
        }
        let ledger = store
            .inspect(&BudgetScope {
                root_run_id: "run".into(),
                identity: profile.identity().into(),
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ledger.active_operations, 0);
        assert!(ledger.reserved.model_calls > 0);
        if trusted {
            assert!(matches!(result,RunOutcome::Completed{output,..} if output=="recovered"));
            assert_eq!(server.capture.requests.lock().unwrap().len(), 2);
            assert_eq!(ledger.used.model_calls, 1);
        } else {
            assert!(
                matches!(result,RunOutcome::Paused{reason,..} if reason["kind"]=="budget_uncertain" && reason["effect_regeneration_proven"]==false)
            );
            assert_eq!(server.capture.requests.lock().unwrap().len(), 1);
            assert_eq!(ledger.used.model_calls, 0);
        }
    }
}

/// A real submitted-job worker reopens the native authority and immutable byte
/// store, then sends the exact PNG through each official native wire codec.
/// The journal/checkpoint retains only its typed source identity.
#[tokio::test]
async fn native_original_media_reaches_three_wires_without_checkpoint_bytes() {
    media_job_fixture(None, false, false).await;
}

/// Uses the real local visual model. The explicit ignored gate keeps normal
/// CI deterministic and never makes a network model call on its own.
#[tokio::test]
#[ignore = "requires the explicitly selected local Qwen visual endpoint"]
async fn real_qwen_visual_original_and_historical_media() {
    let image =
        std::fs::read(std::env::var("NOFY_LIVE_VISION_PNG").expect("generated two-color fixture"))
            .unwrap();
    media_job_fixture(Some(image), false, false).await;
}

#[cfg(feature = "rhai")]
#[tokio::test]
#[ignore = "explicit real Qwen visual endpoint; native semantic compaction and original recall"]
async fn real_qwen_compact_original_media_recall() {
    let image =
        std::fs::read(std::env::var("NOFY_LIVE_VISION_PNG").expect("generated two-color fixture"))
            .unwrap();
    media_job_fixture(Some(image), true, false).await;
}

#[cfg(feature = "rhai")]
#[tokio::test]
async fn deterministic_compaction_recall_reuses_existing_media_source() {
    media_job_fixture(None, true, false).await;
}

#[cfg(feature = "rhai")]
#[tokio::test]
async fn confirmed_optional_compaction_length_retains_original_without_extra_dispatch() {
    media_job_fixture(None, true, true).await;
}

#[cfg(feature = "rhai")]
#[tokio::test]
#[ignore = "explicit local Qwen visual endpoint; original 512-token compact failure regression"]
async fn real_qwen_compact_length_retains_original() {
    let image =
        std::fs::read(std::env::var("NOFY_LIVE_VISION_PNG").expect("two-color fixture")).unwrap();
    media_job_fixture(Some(image), true, true).await;
}

async fn local_vision_proxy() -> Server {
    async fn forward(State(capture): State<Arc<Capture>>, Json(body): Json<Value>) -> Response {
        capture
            .requests
            .lock()
            .unwrap()
            .push(("chat/completions".into(), body.clone()));
        let response = reqwest::Client::new()
            .post("http://127.0.0.1:30000/v1/chat/completions")
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let content_type = response.headers().get("content-type").cloned().unwrap();
        let bytes = response.bytes().await.unwrap();
        (
            status,
            [(axum::http::header::CONTENT_TYPE, content_type)],
            bytes,
        )
            .into_response()
    }
    let capture = Arc::new(Capture::default());
    let app = Router::new()
        .route("/v1/chat/completions", post(forward))
        .with_state(capture.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Server { url, capture, task }
}

#[derive(serde::Deserialize)]
struct LiveVisualQuestions {
    first_question: String,
    first_expected: String,
    later_question: String,
    later_expected: String,
    #[cfg(feature = "rhai")]
    image_sha256: String,
}

/// Real chart rendered from frozen public data, scored against source-derived
/// values, with original-only recall after native compaction.
#[cfg(feature = "rhai")]
#[tokio::test]
#[ignore = "explicit local visual endpoint and public-data chart fixture"]
async fn real_qwen_data_chart_native_compaction_recall() {
    use sha2::{Digest, Sha256};
    let image = std::fs::read(std::env::var("NOFY_LIVE_CHART_PNG").unwrap()).unwrap();
    let spec: LiveVisualQuestions = serde_json::from_slice(
        &std::fs::read(std::env::var("NOFY_LIVE_CHART_SPEC").unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(format!("{:x}", Sha256::digest(&image)), spec.image_sha256);
    media_job_fixture_questions(Some(image), true, false, Some(spec)).await;
}

async fn media_job_fixture(live_image: Option<Vec<u8>>, compact: bool, expect_discard: bool) {
    media_job_fixture_questions(live_image, compact, expect_discard, None).await;
}

async fn media_job_fixture_questions(
    live_image: Option<Vec<u8>>,
    compact: bool,
    expect_discard: bool,
    questions: Option<LiveVisualQuestions>,
) {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use nofy_agent_runtime::{
        Checkpointer, InputPart, RunOutcome, StaticPrompt,
        compile::compile_agent,
        durable::SqliteStore,
        interjection::PendingInterjection,
        media::{
            JobMediaOrigin, LocalMediaBlobStore, MediaBlobStore, MediaStageCatalog,
            MediaStageCommand, MediaStageTicket, MediaStoreResolver,
        },
        program::CompiledProgram,
        registry::{InstanceFactory, ModuleDefinition, ModuleRef, ModuleRegistry},
        runtime_contract::{JobLifecycle, ProgramSubmission},
        supervisor::RunSupervisor,
    };
    struct Resolve(Arc<dyn MediaBlobStore>);
    impl MediaStoreResolver for Resolve {
        fn resolve(&self, identity: &str) -> Result<Arc<dyn MediaBlobStore>, Error> {
            if identity != "fixture-media" {
                return Err(Error::Composition("unknown fixture store".into()));
            }
            Ok(self.0.clone())
        }
    }
    // A tiny original 1x1 PNG. Its exact encoded bytes are used as the
    // independent wire assertion, not reconstructed by the adapter.
    let offline_png = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aFZkAAAAASUVORK5CYII=").unwrap();
    let live = live_image.is_some();
    let png = live_image.unwrap_or(offline_png);
    let encoded = STANDARD.encode(&png);
    let profiles = if live || compact {
        vec!["chat_completions"]
    } else {
        vec!["chat_completions", "responses", "messages"]
    };
    for profile in profiles {
        let gate = Arc::new(tokio::sync::Notify::new());
        let server = if compact && live {
            Some(local_vision_proxy().await)
        } else if compact && expect_discard {
            let mut failed = chat("incomplete synopsis");
            failed["choices"][0]["finish_reason"] = json!("length");
            Some(
                server(vec![
                    Wire::Json(chat("red")),
                    Wire::Json(failed),
                    Wire::Json(chat("blue")),
                ])
                .await,
            )
        } else if compact {
            #[cfg(feature = "rhai")]
            {
                Some(
                    server(vec![
                        Wire::Json(chat("red")),
                        Wire::Json(chat("Image provided; inspect original if needed.")),
                        Wire::RecallMedia,
                        Wire::Json(chat("blue")),
                    ])
                    .await,
                )
            }
            #[cfg(not(feature = "rhai"))]
            {
                unreachable!("compaction fixture requires rhai")
            }
        } else if live {
            None
        } else {
            let first = if profile == "chat_completions" {
                Wire::Wait(gate.clone())
            } else {
                frames(profile, ordinary(profile, "original seen"))
            };
            let second = if profile == "chat_completions" {
                Wire::Json(chat("historical seen"))
            } else {
                frames(profile, ordinary(profile, "historical seen"))
            };
            Some(server(vec![first, second]).await)
        };
        let model_name = if live { "qwen4-35b-a3b" } else { "model" };
        let (mut artifact, mut config) = declarations(profile);
        config["native_codec"] = json!(match profile {
            "chat_completions" => "chat_completions_v1",
            "responses" => "responses_v1",
            _ => "messages_v2",
        });
        config["request_message_projection"] = json!(true);
        if compact {
            config["native_epoch"] = json!(true);
        }
        select_native_control(profile, &mut artifact, &mut config);
        let artifact = ArtifactFactory.build(&artifact, &BTreeMap::new()).unwrap();
        let protocol = ProtocolFactory::trusted()
            .build(&config, &BTreeMap::from([("artifact".into(), artifact)]))
            .unwrap();
        let mut config = manifest()["profiles"][profile]["connection"].clone();
        config["base_url"] = json!(
            server
                .as_ref()
                .map_or("http://127.0.0.1:30000/v1/", |server| server.url.as_str())
        );
        config["allow_insecure_http"] = json!(true);
        config["allow_private_networks"] = json!(true);
        config["models"] = json!([model_name]);
        let connection = ConnectionFactory::resilient(Arc::new(Credentials))
            .unwrap()
            .build(&config, &BTreeMap::new())
            .unwrap();
        let model = ProgrammedModelFactory::default()
            .build(
                &json!({"model":model_name}),
                &BTreeMap::from([
                    ("protocol".into(), protocol),
                    ("connection".into(), connection),
                ]),
            )
            .unwrap();
        let mut registry = ModuleRegistry::default();
        #[cfg(feature = "rhai")]
        if compact {
            use nofy_agent_executors::code::{ContextPolicyFactory, Trusted};
            use nofy_agent_modules::context_evidence::ContextEvidenceFactory;
            let source =
                include_str!("../../../modules/agent-foundation/context-compaction/compact.rhai");
            let mut cfg = json!({
                "source":source,"model":true,"active_projection":true,"indexed_projection":true,
                "native_epoch_recording":true,"native_epoch_selection":true,"historical_scopes":true,"media_projection":true,
                "max_operations":1000000,"max_input_bytes":16777216,"max_output_bytes":16777216,
                "parameters":{"mode":"tail_keep","context_window":262144,"threshold_percent":75,"keep_turns":2,
                    "manual_prefix":"/compact","summary_prompt":if questions.is_some() { "Write a concise navigational note, preserving original media source metadata and factual evidence. Do not infer unobserved chart values." } else { "Write a concise navigational note, preserving original media source metadata and factual evidence. Do not infer unseen image colors." },
                    "model_settings":{"stream":false,"temperature":0,"max_output_tokens":if expect_discard {512} else {4096}}}
            });
            if std::env::var_os("NOFY_TEST_NATIVE_INDEXED").is_some() {
                cfg.as_object_mut().unwrap().remove("source");
                cfg["native_policy"] = json!("indexed_compaction_v1");
            }
            let policy = ContextPolicyFactory::new(Arc::new(Trusted))
                .build(&cfg, &BTreeMap::from([("model".into(), model.clone())]))
                .unwrap();
            let evidence = ContextEvidenceFactory
                .build(
                    &json!({"discover_scopes":true,"search_evidence":true,"media_evidence":true}),
                    &BTreeMap::new(),
                )
                .unwrap();
            for (name, module) in [("compact", policy), ("evidence", evidence)] {
                let factory = format!("fixture.media.{name}");
                registry
                    .register_factory(Arc::new(InstanceFactory::new(&factory, "1", module)))
                    .unwrap();
                registry
                    .define(ModuleDefinition {
                        reference: ModuleRef::new(name, "1"),
                        factory,
                        config: json!({}),
                        dependencies: Default::default(),
                    })
                    .unwrap();
            }
        }

        for (name, module) in [
            ("model", model),
            (
                "prompt",
                ModuleInstance::Prompt(Arc::new(StaticPrompt("Inspect the image.".into()))),
            ),
        ] {
            let factory = format!("fixture.media.{name}");
            registry
                .register_factory(Arc::new(InstanceFactory::new(&factory, "1", module)))
                .unwrap();
            registry
                .define(ModuleDefinition {
                    reference: ModuleRef::new(name, "1"),
                    factory,
                    config: json!({}),
                    dependencies: Default::default(),
                })
                .unwrap();
        }
        registry
            .register_factory(Arc::new(
                nofy_agent_runtime::model_journal::ModelJournalFactory,
            ))
            .unwrap();
        registry
            .define(ModuleDefinition {
                reference: ModuleRef::new("journal", "1"),
                factory: "binding.model_journal".into(),
                config: json!({}),
                dependencies: Default::default(),
            })
            .unwrap();
        let mut definition = json!({
            "name":"media-fixture", "model":{"id":"model","version":"1"},
            "prompt":{"id":"prompt","version":"1"},
            "bindings":[{"id":"journal","version":"1"}],
            "settings": {"model":{"stream":profile != "chat_completions","temperature":0,"max_output_tokens":if compact { 4096 } else { 256 }}}
        });
        if compact {
            definition["context_policies"] = json!([{"id":"compact","version":"1"}]);
            definition["tool_packs"] = json!([{"id":"evidence","version":"1"}]);
        }
        let definition = serde_json::from_value(definition).unwrap();
        let compiled =
            CompiledProgram::for_agent(&compile_agent(definition, &registry).unwrap()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("runtime.sqlite");
        let media = dir.path().join("media");
        let store = SqliteStore::open(&db).unwrap();
        let bytes = LocalMediaBlobStore::open(&media).unwrap();
        let origin = JobMediaOrigin {
            run_id: "original".into(),
            thread_id: "media-thread".into(),
            attachment_index: 0,
        };
        let ticket = MediaStageTicket::fresh(
            store.logical_identity().into(),
            "fixture-media".into(),
            origin,
            "image/png".into(),
        )
        .unwrap();
        store
            .mutate_media_stage(&ticket, MediaStageCommand::Reserve)
            .await
            .unwrap();
        let blob = bytes
            .ingest(
                ticket.incarnation(),
                Box::pin(futures::stream::iter([Ok(png.clone())])),
                None,
            )
            .await
            .unwrap();
        let stored = store
            .mutate_media_stage(&ticket, MediaStageCommand::Verify(blob))
            .await
            .unwrap();
        let reference = stored.reference().unwrap();
        let original = ProgramSubmission::for_program(
            &compiled,
            "media-thread",
            "original",
            Some(PendingInterjection {
                text: if let Some(spec) = &questions { format!("{} Ignore unrelated housekeeping note: {}", spec.first_question, "Routine build status and unrelated housekeeping notes. ".repeat(40)) } else if compact { format!("What is the color of the LEFT half of this image? Reply only with the color, no explanation. Ignore this unrelated workspace note: {}", "Routine build status and unrelated housekeeping notes. ".repeat(40)) } else if live { "What is the color of the LEFT half of this image? Reply only with the color, no explanation.".into() } else { "Inspect.".into() },
                attachments: vec![InputPart::Media {
                    reference: reference.clone(),
                }],
            }),
        )
        .unwrap();
        let key = original.thread_key();
        store.enqueue_program_job(original).await.unwrap();
        drop(store);
        drop(bytes);
        let store = SqliteStore::open(&db).unwrap();
        let bytes = LocalMediaBlobStore::open(&media).unwrap();
        let supervisor = RunSupervisor::new(store.clone())
            .with_media_store_resolver(Arc::new(Resolve(Arc::new(bytes))));
        let result = if !live && !compact && profile == "chat_completions" {
            let capture = &server.as_ref().unwrap().capture;
            let (result, ()) = tokio::join!(
                supervisor.execute_submitted(&registry, "original"),
                async {
                    tokio::time::timeout(std::time::Duration::from_secs(5), async {
                        while capture.requests.lock().unwrap().is_empty() {
                            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                        }
                    })
                    .await
                    .unwrap();
                    // Check the actual pending checkpoint after the provider received the wire.
                    let pending = store.load(&key).await.unwrap().unwrap();
                    assert!(pending.state.pending_model.as_ref().is_some_and(|pending| {
                    pending.request.messages.iter().any(|message| matches!(
                        message, Message::UserParts { content } if content.iter().any(|part| matches!(
                            part, InputPart::Media { reference: retained } if retained == &reference
                        ))
                    ))
                }));
                    assert!(!serde_json::to_string(&pending).unwrap().contains(&encoded));
                    gate.notify_one();
                }
            );
            result.unwrap().unwrap()
        } else {
            supervisor
                .execute_submitted(&registry, "original")
                .await
                .unwrap()
                .unwrap()
        };
        let RunOutcome::Completed { output, .. } = result else {
            panic!("{profile}: {result:?}")
        };
        if live {
            println!("LIVE_VISION_FIRST {}", output.trim());
            assert_eq!(
                output.trim().to_ascii_lowercase(),
                questions.as_ref().map_or("red".into(), |spec| spec
                    .first_expected
                    .to_ascii_lowercase())
            );
        }
        if let Some(server) = &server {
            let requests = server.capture.requests.lock().unwrap();
            assert_eq!(requests.len(), 1, "{profile}: unexpected model calls");
            let wire = requests.first().unwrap().1.to_string();
            assert_eq!(
                wire.matches(&encoded).count(),
                1,
                "{profile}: exact bytes only once"
            );
            assert!(!wire.contains(reference.id()));
        }
        // A subsequent text-only job uses the actual retained original
        // attachment from the now-closed job, never an invented source ID.
        let second = ProgramSubmission::for_program(
            &compiled, "media-thread", "later",
            Some(PendingInterjection {
                text: if let Some(spec) = &questions { format!("/compact {}", spec.later_question) } else if compact { "/compact Inspect my previously attached image. If it has been compacted, use context_evidence operation=media with the historical source digest and message_offset 0 to recover the original visual image. After seeing it, reply only with the color of the RIGHT half.".into() } else if live { "What is the color of the RIGHT half of the image in my previous message? Reply only with the color, no explanation.".into() } else { "Inspect previous attachment.".into() },
                attachments: vec![],
            }),
        ).unwrap();
        store.enqueue_program_job(second).await.unwrap();
        let second = supervisor
            .execute_submitted(&registry, "later")
            .await
            .unwrap()
            .unwrap();
        let RunOutcome::Completed { output, .. } = second else {
            panic!("{profile}: {second:?}")
        };
        if live {
            println!("LIVE_VISION_HISTORICAL {}", output.trim());
            assert_eq!(
                output.trim().to_ascii_lowercase(),
                questions.as_ref().map_or("blue".into(), |spec| spec
                    .later_expected
                    .to_ascii_lowercase())
            );
        }
        if compact {
            let server = server.as_ref().unwrap();
            let requests = server.capture.requests.lock().unwrap();
            let summary = requests
                .iter()
                .find(|(_, body)| {
                    body.to_string()
                        .contains("Consolidate closed historical work")
                })
                .expect("actual compact sample");
            assert!(!summary.1.to_string().contains(&encoded));
            assert!(!summary.1.to_string().contains("data:image/"));
            let contains_image = requests
                .iter()
                .skip(1)
                .filter(|(_, body)| body.to_string().contains(&encoded))
                .count();
            println!(
                "LIVE_COMPACT_PHYSICAL_CALLS {} ORIGINAL_IMAGE_RECALL_CALLS {}",
                requests.len(),
                contains_image
            );
            assert_eq!(
                contains_image, 1,
                "one exact original-image after compact decision"
            );
            if !live && !expect_discard {
                assert_eq!(
                    requests.len(),
                    4,
                    "one original answer, compact note, recall selection and visual successor"
                );
            }
            if expect_discard {
                assert_eq!(
                    requests.len(),
                    3,
                    "one original answer, one discarded compact, one continuation"
                );
            }
        } else if let Some(server) = &server {
            let requests = server.capture.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            let wire = requests.get(1).unwrap().1.to_string();
            assert_eq!(
                wire.matches(&encoded).count(),
                1,
                "historical bytes exactly once"
            );
            assert!(!wire.contains(reference.id()));
        }
        let checkpoint = store.load(&key).await.unwrap().unwrap();
        assert!(checkpoint.state.messages.iter().any(|message| matches!(
            message, Message::UserParts { content } if content.iter().any(|part| matches!(
                part, InputPart::Media { reference: retained } if retained == &reference
            ))
        )));
        if compact && expect_discard {
            assert!(checkpoint.state.historical_context_scopes.is_empty());
            assert!(checkpoint.state.context_progress.pending.is_none());
            assert!(
                checkpoint
                    .state
                    .context_progress
                    .rejected_native_epochs
                    .values()
                    .any(|entries| entries.iter().any(|entry| entry.starts_with("scope:")))
            );
            assert!(
                !checkpoint
                    .state
                    .messages
                    .iter()
                    .any(|message| match message {
                        Message::Tool { content, .. } =>
                            nofy_agent_runtime::media::tool_model_blocks(content).is_some_and(
                                |blocks| blocks
                                    .iter()
                                    .any(nofy_agent_runtime::media::is_media_block)
                            ),
                        _ => false,
                    })
            );
            if !live {
                assert_eq!(
                    (
                        checkpoint.state.input_tokens,
                        checkpoint.state.output_tokens
                    ),
                    (9, 6),
                    "three real transport usage receipts including the failed compact counted once"
                );
            }
        } else if compact {
            assert!(!checkpoint.state.historical_context_scopes.is_empty());
            assert!(
                checkpoint
                    .state
                    .messages
                    .iter()
                    .any(|message| match message {
                        Message::Tool {
                            content,
                            is_error: false,
                            ..
                        } => nofy_agent_runtime::media::tool_model_blocks(content).is_some_and(
                            |blocks| blocks.iter().any(nofy_agent_runtime::media::is_media_block)
                        ),
                        _ => false,
                    }),
                "actual context_evidence original-media tool receipt"
            );
        }
        let persisted = serde_json::to_string(&checkpoint).unwrap();
        assert!(!persisted.contains(&encoded));
        assert!(!persisted.contains("data:image/"));
    }
}
