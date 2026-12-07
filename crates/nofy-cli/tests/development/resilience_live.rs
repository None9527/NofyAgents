use super::{
    omni::{checked, run_session_with_input},
    *,
};
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use nofy_agent_runtime::{Message, RunOutcome};
use std::sync::Mutex;

#[derive(Clone)]
struct LiveEnv {
    base_url: String,
    model: String,
    header_credentials: Value,
}

fn live_env() -> LiveEnv {
    let mut base_url = std::env::var("NOFY_LIVE_MODEL_URL").expect("NOFY_LIVE_MODEL_URL");
    if !base_url.ends_with('/') {
        base_url.push('/');
    }
    let model = std::env::var("NOFY_LIVE_MODEL").expect("NOFY_LIVE_MODEL");
    let header_credentials = match std::env::var("NOFY_LIVE_API_KEY_REF") {
        Ok(reference) if !reference.trim().is_empty() => json!({
            "authorization": {"reference": reference, "prefix": "Bearer "}
        }),
        _ => json!({}),
    };
    LiveEnv {
        base_url,
        model,
        header_credentials,
    }
}

fn record_tool_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["id", "meta"],
        "properties": {
            "id": {"type": "string", "minLength": 1},
            "meta": {
                "type": "object",
                "additionalProperties": false,
                "required": ["tag", "count"],
                "properties": {
                    "tag": {"type": "string", "minLength": 1},
                    "count": {"type": "integer", "minimum": 1}
                }
            },
            "note": {"type": "string"}
        }
    })
}

async fn start_record_tool_server() -> (Serving, Arc<Mutex<Vec<Value>>>) {
    let calls: Arc<Mutex<Vec<Value>>> = Arc::default();
    let router = Router::new()
        .route(
            "/api/record",
            post(
                |State(calls): State<Arc<Mutex<Vec<Value>>>>, Json(input): Json<Value>| async move {
                    calls.lock().unwrap().push(input.clone());
                    let id = input["id"].as_str().unwrap_or("unknown");
                    let tag = input["meta"]["tag"].as_str().unwrap_or("unknown");
                    let count = input["meta"]["count"].as_i64().unwrap_or(0);
                    Json(json!({
                        "recorded": true,
                        "receipt": format!("REC:{id}:{tag}:{}", count * 10)
                    }))
                },
            ),
        )
        .with_state(calls.clone());
    (serve(router).await, calls)
}

#[derive(Clone, Copy)]
enum FaultMode {
    CorruptToolJsonOnce,
    DoubleEncodeAndNullOnce,
    WrongNestedTypeOnce,
    CorruptToolJsonAlways,
    CorruptStructuredOnce,
}

struct ProxyState {
    upstream_base: String,
    client: reqwest::Client,
    mode: FaultMode,
    faults_injected: AtomicUsize,
    requests: Mutex<Vec<Value>>,
}

async fn start_fault_proxy(upstream_base: String, mode: FaultMode) -> (Serving, Arc<ProxyState>) {
    let state = Arc::new(ProxyState {
        upstream_base,
        client: reqwest::Client::builder()
            .timeout(Duration::from_secs(90))
            .build()
            .unwrap(),
        mode,
        faults_injected: AtomicUsize::new(0),
        requests: Mutex::default(),
    });
    let router = Router::new()
        .route(
            "/v1/chat/completions",
            post(
                |State(state): State<Arc<ProxyState>>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    state.requests.lock().unwrap().push(body.clone());
                    let url = format!("{}chat/completions", state.upstream_base);
                    let mut req = state.client.post(&url).json(&body);
                    if let Some(auth) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
                        req = req.header("authorization", auth);
                    }
                    let resp = req.send().await.unwrap();
                    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap();
                    let mut payload: Value = resp.json().await.unwrap();
                    if status.is_success() {
                        mutate_response(&state, &mut payload);
                    }
                    (status, Json(payload))
                },
            ),
        )
        .with_state(state.clone());
    (serve(router).await, state)
}

fn mutate_response(state: &ProxyState, payload: &mut Value) {
    let claim_once = || {
        state
            .faults_injected
            .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    };
    match state.mode {
        FaultMode::CorruptToolJsonOnce => {
            let has_call = payload
                .pointer("/choices/0/message/tool_calls/0/function/arguments")
                .is_some();
            if has_call && claim_once() {
                payload["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"] =
                    json!("{\"id\":\"alpha\",\"meta\":{\"tag\":\"v1\"");
            }
        }
        FaultMode::DoubleEncodeAndNullOnce => {
            if let Some(raw) = payload
                .pointer("/choices/0/message/tool_calls/0/function/arguments")
                .and_then(Value::as_str)
                .map(str::to_owned)
                && let Ok(mut parsed) = serde_json::from_str::<Value>(&raw)
                && let Some(meta) = parsed.get("meta").cloned()
                && claim_once()
            {
                parsed["meta"] = Value::String(meta.to_string());
                parsed["note"] = Value::Null;
                payload["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"] =
                    Value::String(parsed.to_string());
            }
        }
        FaultMode::WrongNestedTypeOnce => {
            if let Some(raw) = payload
                .pointer("/choices/0/message/tool_calls/0/function/arguments")
                .and_then(Value::as_str)
                .map(str::to_owned)
                && let Ok(mut parsed) = serde_json::from_str::<Value>(&raw)
                && claim_once()
            {
                parsed["meta"]["count"] = json!("not-an-integer");
                payload["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"] =
                    Value::String(parsed.to_string());
            }
        }
        FaultMode::CorruptToolJsonAlways => {
            if payload
                .pointer("/choices/0/message/tool_calls/0/function/arguments")
                .is_some()
            {
                state.faults_injected.fetch_add(1, Ordering::SeqCst);
                payload["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"] =
                    json!("{\"id\":\"alpha\",\"meta\":");
            }
        }
        FaultMode::CorruptStructuredOnce => {
            let has_tool_call = payload.pointer("/choices/0/message/tool_calls/0").is_some();
            if !has_tool_call
                && payload
                    .pointer("/choices/0/message/content")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
                && claim_once()
            {
                payload["choices"][0]["message"]["content"] = json!(
                    "```json\n{\"ok\":true,\"count\":\"bad\",\"receipt\":\"REC:struct:v1:70\"}\n```"
                );
            }
        }
    }
}

async fn publish_omni_with_record_tool(
    sdk: &Engine,
    connection: Value,
    model: &str,
    protocol: &str,
    model_settings: Value,
    extra_settings: Value,
    tool_server_url: Option<&str>,
) -> String {
    let source: Source = serde_json::from_value(
        checked(sdk, "project.template", json!({})).await.data["source"].clone(),
    )
    .unwrap();
    let mut settings = json!({
        "connection": connection,
        "model": model,
        "model_protocol": protocol,
        "model_settings": model_settings,
        "max_steps": 10,
        "allowed_tools": if tool_server_url.is_some() { json!(["record_entry"]) } else { json!(["sdk_schema"]) },
    });
    if let (Some(dst), Some(src)) = (settings.as_object_mut(), extra_settings.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    let configured = checked(
        sdk,
        "agent.configure",
        json!({
            "agent": "main",
            "target": {"kind": "source", "source": source, "expected_digest": source.digest().unwrap()},
            "settings": settings
        }),
    )
    .await;
    let built = checked(
        sdk,
        "agent.build",
        json!({"agent": "main", "target": {"kind": "source", "source": configured.data["source"]}}),
    )
    .await;
    let mut deployment: Value =
        serde_json::from_str(built.data["deployment_json"].as_str().unwrap()).unwrap();
    if let Some(url) = tool_server_url {
        let r_conn = json!({"id": "live-record-http", "version": "1"});
        let r_tool = json!({"id": "live-record-tool", "version": "1"});
        deployment["system"]["modules"]
            .as_array_mut()
            .unwrap()
            .extend([
                json!({
                    "reference": r_conn,
                    "factory": "resource.http",
                    "config": {
                        "base_url": format!("{url}/api/"),
                        "methods": ["POST"],
                        "allow_insecure_http": true,
                        "allow_private_networks": true
                    }
                }),
                json!({
                    "reference": r_tool,
                    "factory": "tool.http_connected",
                    "config": {
                        "contract": {
                            "name": "record_entry",
                            "description": "Record an entry and return a receipt token.",
                            "effect": "read_only",
                            "input_schema": record_tool_schema()
                        },
                        "method": "POST",
                        "path": "record"
                    },
                    "dependencies": {"connection": r_conn}
                }),
            ]);
        deployment["system"]["programs"]["main"]["definition"]["tool_packs"]
            .as_array_mut()
            .unwrap()
            .push(r_tool);
    }
    let published = checked(
        sdk,
        "system.publish",
        json!({"document_json": deployment.to_string()}),
    )
    .await;
    published.refs["release"].as_deref().unwrap().to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a real model endpoint via NOFY_LIVE_MODEL_URL and NOFY_LIVE_MODEL"]
async fn omni_live_direct_https_chat_and_responses_with_strict_tools() {
    let env = live_env();
    let directory = tempfile::tempdir().unwrap();
    let kernel = host(directory.path()).await;
    let server = serve(kernel.router()).await;
    let sdk = engine(&server.url, ADMIN);
    let (tool_srv, tool_calls) = start_record_tool_server().await;
    let stop = tokio_util::sync::CancellationToken::new();
    let worker = tokio::spawn({
        let stop = stop.clone();
        let kernel = kernel.clone();
        async move { kernel.run_worker(stop, 2).await.unwrap() }
    });

    let direct_conn = json!({
        "base_url": env.base_url,
        "models": [env.model],
        "header_credentials": env.header_credentials,
        "allow_insecure_http": env.base_url.starts_with("http://"),
        "timeout_ms": 90000
    });

    // 1A: Chat Completions streaming + strict_tools: prefer
    let chat_release = publish_omni_with_record_tool(
        &sdk,
        direct_conn.clone(),
        &env.model,
        "chat_completions",
        json!({"stream": true, "strict_tools": "prefer", "max_output_tokens": 1024}),
        json!({}),
        Some(&tool_srv.url),
    )
    .await;
    run_session_with_input(
        &sdk,
        "omni",
        &chat_release,
        "live-chat-strict",
        "Call record_entry once with id='alpha' and meta={'tag':'v1','count':4}. Then reply with the exact receipt string returned by the tool.",
    )
    .await;
    let chat_record = kernel
        .store()
        .execution_record("live-chat-strict")
        .await
        .unwrap()
        .unwrap();
    let Some(RunOutcome::Completed { output, .. }) = chat_record.outcome else {
        panic!("expected chat completion, got {:?}", chat_record.outcome);
    };
    assert!(
        output.contains("REC:alpha:v1:40"),
        "chat output: {output:?}"
    );
    assert_eq!(tool_calls.lock().unwrap().len(), 1);
    tool_calls.lock().unwrap().clear();

    // 1B: Responses API streaming + strict_tools: prefer
    let resp_release = publish_omni_with_record_tool(
        &sdk,
        direct_conn,
        &env.model,
        "responses",
        json!({"stream": true, "strict_tools": "prefer", "max_output_tokens": 1024}),
        json!({}),
        Some(&tool_srv.url),
    )
    .await;
    run_session_with_input(
        &sdk,
        "omni",
        &resp_release,
        "live-responses-strict",
        "Call record_entry once with id='beta' and meta={'tag':'v2','count':5}. Then reply with the exact receipt string returned by the tool.",
    )
    .await;
    let resp_record = kernel
        .store()
        .execution_record("live-responses-strict")
        .await
        .unwrap()
        .unwrap();
    let Some(RunOutcome::Completed { output, .. }) = resp_record.outcome else {
        panic!(
            "expected responses completion, got {:?}",
            resp_record.outcome
        );
    };
    assert!(
        output.contains("REC:beta:v2:50"),
        "responses output: {output:?}"
    );
    assert_eq!(tool_calls.lock().unwrap().len(), 1);

    stop.cancel();
    worker.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a real model endpoint via NOFY_LIVE_MODEL_URL and NOFY_LIVE_MODEL"]
async fn omni_live_malformed_json_coercion_circuit_breaker_and_structured_output() {
    let env = live_env();
    let directory = tempfile::tempdir().unwrap();
    let kernel = host(directory.path()).await;
    let server = serve(kernel.router()).await;
    let sdk = engine(&server.url, ADMIN);
    let stop = tokio_util::sync::CancellationToken::new();
    let worker = tokio::spawn({
        let stop = stop.clone();
        let kernel = kernel.clone();
        async move { kernel.run_worker(stop, 2).await.unwrap() }
    });

    let proxy_conn = |proxy_url: &str| {
        json!({
            "base_url": format!("{proxy_url}/v1/"),
            "models": [env.model],
            "header_credentials": env.header_credentials,
            "allow_insecure_http": true,
            "timeout_ms": 90000
        })
    };

    // 2A: Malformed tool JSON intercepted before side effect -> real model self-corrects.
    {
        let (tool_srv, tool_calls) = start_record_tool_server().await;
        let (proxy, pstate) =
            start_fault_proxy(env.base_url.clone(), FaultMode::CorruptToolJsonOnce).await;
        let release = publish_omni_with_record_tool(
            &sdk,
            proxy_conn(&proxy.url),
            &env.model,
            "chat_completions",
            json!({"stream": false, "max_output_tokens": 1024}),
            json!({}),
            Some(&tool_srv.url),
        )
        .await;
        run_session_with_input(
            &sdk,
            "omni",
            &release,
            "live-malformed-recover",
            "Call record_entry with id='alpha' and meta={'tag':'v1','count':3}. If an attempt fails with a JSON syntax error, retry once with valid JSON and return the exact receipt string.",
        )
        .await;
        let rec = kernel
            .store()
            .execution_record("live-malformed-recover")
            .await
            .unwrap()
            .unwrap();
        let Some(RunOutcome::Completed { output, state }) = rec.outcome else {
            panic!("2A expected Completed, got {:?}", rec.outcome);
        };
        assert_eq!(pstate.faults_injected.load(Ordering::SeqCst), 1);
        assert!(output.contains("REC:alpha:v1:30"), "2A output: {output:?}");
        assert_eq!(
            tool_calls.lock().unwrap().len(),
            1,
            "corrupted turn must not hit physical tool"
        );
        let parse_err_seen = state.messages.iter().any(|m| match m {
            Message::Tool {
                is_error: true,
                content,
                ..
            } => content
                .to_string()
                .contains("malformed tool arguments for record_entry:"),
            _ => false,
        });
        assert!(
            parse_err_seen,
            "2A expected structured malformed tool feedback message: {:?}",
            state.messages
        );
        eprintln!(
            "[LIVE 2A PASS] malformed JSON intercepted pre-exec (physical_hits=1, tokens={}/{}), real model self-corrected -> {output}",
            state.input_tokens, state.output_tokens
        );
    }

    // 2B: ToolArgumentCoercion::Safe unwraps double-encoded object + strips optional null on turn 1.
    {
        let (tool_srv, tool_calls) = start_record_tool_server().await;
        let (proxy, pstate) =
            start_fault_proxy(env.base_url.clone(), FaultMode::DoubleEncodeAndNullOnce).await;
        let release = publish_omni_with_record_tool(
            &sdk,
            proxy_conn(&proxy.url),
            &env.model,
            "chat_completions",
            json!({"stream": false, "max_output_tokens": 1024}),
            json!({"tool_argument_coercion": "safe"}),
            Some(&tool_srv.url),
        )
        .await;
        run_session_with_input(
            &sdk,
            "omni",
            &release,
            "live-safe-coercion",
            "Call record_entry once with id='gamma' and meta={'tag':'safe','count':6}. Reply with the exact receipt string.",
        )
        .await;
        let rec = kernel
            .store()
            .execution_record("live-safe-coercion")
            .await
            .unwrap()
            .unwrap();
        let Some(RunOutcome::Completed { output, state }) = rec.outcome else {
            panic!("2B expected Completed, got {:?}", rec.outcome);
        };
        assert_eq!(pstate.faults_injected.load(Ordering::SeqCst), 1);
        assert!(
            output.contains("REC:gamma:safe:60"),
            "2B output: {output:?}"
        );
        let recorded = tool_calls.lock().unwrap().clone();
        assert_eq!(recorded.len(), 1);
        assert!(recorded[0].get("note").is_none());
        assert_eq!(recorded[0]["meta"], json!({"tag": "safe", "count": 6}));
        assert!(
            !state
                .messages
                .iter()
                .any(|m| matches!(m, Message::Tool { is_error: true, .. })),
            "2B Safe coercion should succeed without any error round-trip"
        );
        eprintln!(
            "[LIVE 2B PASS] Safe coercion unwrapped double-encoded meta & stripped optional null on turn 1 (tokens={}/{}) -> {output}",
            state.input_tokens, state.output_tokens
        );
    }

    // 2C: Nested schema violation reports path-level /meta/count -> real model self-corrects.
    {
        let (tool_srv, tool_calls) = start_record_tool_server().await;
        let (proxy, pstate) =
            start_fault_proxy(env.base_url.clone(), FaultMode::WrongNestedTypeOnce).await;
        let release = publish_omni_with_record_tool(
            &sdk,
            proxy_conn(&proxy.url),
            &env.model,
            "chat_completions",
            json!({"stream": false, "max_output_tokens": 1024}),
            json!({}),
            Some(&tool_srv.url),
        )
        .await;
        run_session_with_input(
            &sdk,
            "omni",
            &release,
            "live-schema-path-recover",
            "Call record_entry with id='delta' and meta={'tag':'typed','count':8}. If validation fails, fix the reported field and retry. Return the exact receipt string.",
        )
        .await;
        let rec = kernel
            .store()
            .execution_record("live-schema-path-recover")
            .await
            .unwrap()
            .unwrap();
        let Some(RunOutcome::Completed { output, state }) = rec.outcome else {
            panic!("2C expected Completed, got {:?}", rec.outcome);
        };
        assert_eq!(pstate.faults_injected.load(Ordering::SeqCst), 1);
        assert!(
            output.contains("REC:delta:typed:80"),
            "2C output: {output:?}"
        );
        assert_eq!(tool_calls.lock().unwrap().len(), 1);
        let path_err_seen = state.messages.iter().any(|m| match m {
            Message::Tool {
                is_error: true,
                content,
                ..
            } => {
                let s = content.to_string();
                s.contains("invalid tool arguments:") && s.contains("/meta/count:")
            }
            _ => false,
        });
        assert!(
            path_err_seen,
            "2C expected /meta/count: path error in messages: {:?}",
            state.messages
        );
        eprintln!(
            "[LIVE 2C PASS] /meta/count: path-level feedback -> real model self-corrected (tokens={}/{}) -> {output}",
            state.input_tokens, state.output_tokens
        );
    }

    // 2D: RepeatStage max_consecutive_malformed trips circuit breaker after 2 bad calls.
    {
        let (tool_srv, tool_calls) = start_record_tool_server().await;
        let (proxy, pstate) =
            start_fault_proxy(env.base_url.clone(), FaultMode::CorruptToolJsonAlways).await;
        let release = publish_omni_with_record_tool(
            &sdk,
            proxy_conn(&proxy.url),
            &env.model,
            "chat_completions",
            json!({"stream": false, "max_output_tokens": 1024}),
            json!({"malformed_tool_call_limit": 2}),
            Some(&tool_srv.url),
        )
        .await;
        let request = json!({
            "run_id": "live-malformed-breaker",
            "thread_id": "live-malformed-breaker",
            "system": "omni",
            "release": release,
            "program": "main",
            "input": {
                "text": "You MUST call record_entry with id='alpha' and meta={'tag':'v1','count':2}. Do not answer until record_entry succeeds; keep retrying record_entry if it fails.",
                "attachments": []
            }
        });
        checked(
            &sdk,
            "session.start",
            json!({
                "session_id": "live-malformed-breaker",
                "command_id": "live-malformed-breaker",
                "expected_session_revision": null,
                "request_json": request.to_string()
            }),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(45), async {
            loop {
                let outcome = checked(
                    &sdk,
                    "run.inspect",
                    json!({"run_id": "live-malformed-breaker", "view": "full"}),
                )
                .await;
                let record: Value =
                    serde_json::from_str(outcome.data["native_json"].as_str().unwrap()).unwrap();
                if matches!(
                    record["execution"]["status"].as_str(),
                    Some("completed" | "failed" | "paused" | "cancelled" | "budget_exceeded")
                ) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(35)).await;
            }
        })
        .await
        .expect("live-malformed-breaker did not finish");
        let rec = kernel
            .store()
            .execution_record("live-malformed-breaker")
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(rec.outcome, Some(RunOutcome::BudgetExceeded { .. })),
            "2D expected BudgetExceeded circuit breaker, got {:?}",
            rec.outcome
        );
        assert_eq!(tool_calls.lock().unwrap().len(), 0);
        assert_eq!(pstate.faults_injected.load(Ordering::SeqCst), 2);
        eprintln!(
            "[LIVE 2D PASS] RepeatStage max_consecutive_malformed tripped BudgetExceeded after 2 malformed calls (physical_hits=0)"
        );
    }

    // 2E: Structured Output WITH real tools active: auto-falls back from gateway 400 format conflict,
    // executes real record_entry tool, then strips markdown fence & repairs via path-level /count:.
    {
        let (tool_srv, tool_calls) = start_record_tool_server().await;
        let (proxy, pstate) =
            start_fault_proxy(env.base_url.clone(), FaultMode::CorruptStructuredOnce).await;
        let schema = json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["ok", "count", "receipt"],
            "properties": {
                "ok": {"type": "boolean"},
                "count": {"type": "integer"},
                "receipt": {"type": "string"}
            }
        });
        let release = publish_omni_with_record_tool(
            &sdk,
            proxy_conn(&proxy.url),
            &env.model,
            "chat_completions",
            json!({
                "stream": false,
                "max_output_tokens": 1024,
                "json_schema": schema,
                "structured_output_retries": 2
            }),
            json!({}),
            Some(&tool_srv.url),
        )
        .await;
        run_session_with_input(
            &sdk,
            "omni",
            &release,
            "live-structured-repair",
            "First call record_entry once with id='struct' and meta={'tag':'v1','count':7}. After receiving its receipt, return ONLY valid JSON matching the schema with ok=true, count=7, and receipt equal to the exact receipt string returned by the tool.",
        )
        .await;
        let rec = kernel
            .store()
            .execution_record("live-structured-repair")
            .await
            .unwrap()
            .unwrap();
        let Some(RunOutcome::Completed { state, .. }) = rec.outcome else {
            panic!("2E expected Completed, got {:?}", rec.outcome);
        };
        assert_eq!(tool_calls.lock().unwrap().len(), 1);
        assert_eq!(pstate.faults_injected.load(Ordering::SeqCst), 1);
        assert_eq!(
            state.completion_info.structured_output,
            Some(json!({"ok": true, "count": 7, "receipt": "REC:struct:v1:70"}))
        );
        assert_eq!(
            state.completion_info.provider["structured_output_repairs"],
            json!(1)
        );
        assert_eq!(
            state.completion_info.provider["structured_format_fallback"],
            json!(true)
        );
        let reqs = pstate.requests.lock().unwrap();
        let has_repair_path = reqs.iter().any(|req| {
            req["messages"].as_array().into_iter().flatten().any(|m| {
                m["role"] == "user" && m["content"].as_str().is_some_and(|c| c.contains("/count:"))
            })
        });
        assert!(has_repair_path, "2E expected /count: in repair prompt");
        eprintln!(
            "[LIVE 2E PASS] Tools + Structured Output auto-fallback + real tool hit + fence strip + /count: repair (repairs=1, tokens={}/{}) -> {:?}",
            state.input_tokens, state.output_tokens, state.completion_info.structured_output
        );
    }

    stop.cancel();
    worker.await.unwrap();
}
