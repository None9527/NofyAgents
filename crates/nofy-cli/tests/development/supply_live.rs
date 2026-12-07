use super::{
    omni::{checked, publish_release, run_session_with_input},
    *,
};
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode, header::CONTENT_TYPE},
    response::IntoResponse,
    routing::post,
};
use nofy_agent_runtime::RunOutcome;
use std::sync::Mutex;

struct LiveSupplyEnv {
    base_url: String,
    primary_model: String,
    backup_model: String,
    compaction_model: String,
    structured_model: String,
    api_key_ref: Option<String>,
}

fn live_supply_env() -> LiveSupplyEnv {
    let mut base_url = std::env::var("NOFY_LIVE_MODEL_URL").expect("NOFY_LIVE_MODEL_URL");
    if !base_url.ends_with('/') {
        base_url.push('/');
    }
    let primary_model = std::env::var("NOFY_LIVE_MODEL").expect("NOFY_LIVE_MODEL");
    let backup_model =
        std::env::var("NOFY_LIVE_BACKUP_MODEL").unwrap_or_else(|_| primary_model.clone());
    let compaction_model =
        std::env::var("NOFY_LIVE_COMPACTION_MODEL").unwrap_or_else(|_| backup_model.clone());
    let structured_model =
        std::env::var("NOFY_LIVE_STRUCTURED_MODEL").unwrap_or_else(|_| backup_model.clone());
    let api_key_ref = std::env::var("NOFY_LIVE_API_KEY_REF")
        .ok()
        .filter(|v| !v.trim().is_empty());
    LiveSupplyEnv {
        base_url,
        primary_model,
        backup_model,
        compaction_model,
        structured_model,
        api_key_ref,
    }
}

struct GatewayProxy {
    upstream_base: String,
    client: reqwest::Client,
    fail_model_once: Mutex<Option<String>>,
    observed_models: Mutex<Vec<String>>,
}

async fn start_gateway_proxy(
    upstream_base: String,
    fail_model_once: Option<String>,
) -> (Serving, Arc<GatewayProxy>) {
    let state = Arc::new(GatewayProxy {
        upstream_base,
        client: reqwest::Client::builder()
            .timeout(Duration::from_secs(90))
            .build()
            .unwrap(),
        fail_model_once: Mutex::new(fail_model_once),
        observed_models: Mutex::default(),
    });
    let router = Router::new()
        .route(
            "/v1/chat/completions",
            post(
                |State(state): State<Arc<GatewayProxy>>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    let model = body["model"].as_str().unwrap_or("").to_owned();
                    state.observed_models.lock().unwrap().push(model.clone());
                    let should_fail = {
                        let mut guard = state.fail_model_once.lock().unwrap();
                        if guard.as_deref() == Some(model.as_str()) {
                            *guard = None;
                            true
                        } else {
                            false
                        }
                    };
                    if should_fail {
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({
                                "error": {
                                    "type": "server_error",
                                    "code": "overloaded",
                                    "message": "simulated primary outage for live failover test"
                                }
                            })),
                        )
                            .into_response();
                    }
                    let url = format!("{}chat/completions", state.upstream_base);
                    let mut req = state.client.post(&url).json(&body);
                    if let Some(auth) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
                        req = req.header("authorization", auth);
                    }
                    let resp = req.send().await.unwrap();
                    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap();
                    let content_type = resp
                        .headers()
                        .get("content-type")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("application/json")
                        .to_owned();
                    let bytes = resp.bytes().await.unwrap();
                    (status, [(CONTENT_TYPE, content_type)], bytes).into_response()
                },
            ),
        )
        .with_state(state.clone());
    (serve(router).await, state)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a real multi-model endpoint via NOFY_LIVE_MODEL_URL and NOFY_LIVE_MODEL"]
async fn omni_live_multi_model_supply_failover_and_role_routing() {
    let env = live_supply_env();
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

    let mut models = vec![
        env.primary_model.clone(),
        env.backup_model.clone(),
        env.compaction_model.clone(),
        env.structured_model.clone(),
    ];
    models.sort();
    models.dedup();

    // S1: Real primary outage (503) fails over transparently to live backup model via api_key_ref.
    {
        let (proxy, pstate) =
            start_gateway_proxy(env.base_url.clone(), Some(env.primary_model.clone())).await;
        let base: Source = serde_json::from_value(
            checked(&sdk, "project.template", json!({})).await.data["source"].clone(),
        )
        .unwrap();
        let mut conn = json!({
            "base_url": format!("{}/v1/", proxy.url),
            "models": models,
            "allow_insecure_http": true,
            "timeout_ms": 90000
        });
        if let Some(ref_name) = &env.api_key_ref {
            conn["api_key_ref"] = json!(ref_name);
        }
        let configured = checked(
            &sdk,
            "agent.configure",
            json!({
                "agent": "main",
                "target": {"kind": "source", "source": base, "expected_digest": base.digest().unwrap()},
                "include_source": true,
                "settings": {
                    "connection": conn,
                    "model": env.primary_model,
                    "model_settings": {"stream": false, "max_output_tokens": 1024},
                    "model_supply": {
                        "enabled": true,
                        "backup_enabled": true,
                        "backup_model": env.backup_model,
                        "compaction_enabled": true,
                        "compaction_model": env.compaction_model,
                        "structured_enabled": true,
                        "structured_model": env.structured_model,
                        "context_fallback_enabled": true
                    }
                }
            }),
        )
        .await;
        let release = publish_release(&sdk, &configured.data["source"]).await;

        // Turn 1: primary injected 503 -> real failover to backup_model.
        let started = checked(
            &sdk,
            "session.start",
            json!({
                "session_id": "live-supply-session",
                "command_id": "live-supply-1",
                "expected_session_revision": null,
                "request_json": json!({
                    "run_id": "live-supply-1",
                    "thread_id": "live-supply-session",
                    "system": "omni",
                    "release": release,
                    "program": "main",
                    "input": {"text": "Remember the code word ORBIT-99 and reply with exactly OK.", "attachments": []}
                }).to_string()
            }),
        )
        .await;
        let turn1 = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let outcome = checked(
                    &sdk,
                    "run.inspect",
                    json!({"run_id": "live-supply-1", "view": "full"}),
                )
                .await;
                let record: Value =
                    serde_json::from_str(outcome.data["native_json"].as_str().unwrap()).unwrap();
                match record["execution"]["status"].as_str() {
                    Some("completed") => return record,
                    Some("failed" | "paused" | "cancelled" | "budget_exceeded") => {
                        panic!("live-supply-1 failed: {}", record["execution"]["error"])
                    }
                    _ => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
        })
        .await
        .unwrap();
        let p1 = turn1
            .pointer("/execution/outcome/Completed/state/completion_info/provider")
            .unwrap();
        assert_eq!(p1["_model_fallback"]["selected"], "backup");
        assert_eq!(p1["_model_fallback"]["attempts"], 2);
        eprintln!(
            "[LIVE SUPPLY S1 PASS] primary ({}) 503 -> live backup ({}) failover ok, output={:?}",
            env.primary_model,
            env.backup_model,
            turn1.pointer("/execution/outcome/Completed/output")
        );

        // Turn 2: /compact routes to dedicated live compaction_model, then main replies using primary.
        checked(
            &sdk,
            "session.turn",
            json!({
                "session_id": "live-supply-session",
                "expected_session_revision": started.data["session_revision"],
                "request_json": json!({
                    "command_id": "live-supply-2",
                    "source_run_id": "live-supply-1",
                    "expected_source_revision": 0,
                    "turn": {
                        "kind": "new",
                        "run_id": "live-supply-2",
                        "input": {"text": "/compact preserve the code word ORBIT-99", "attachments": []}
                    }
                }).to_string()
            }),
        )
        .await;
        let turn2 = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let outcome = checked(
                    &sdk,
                    "run.inspect",
                    json!({"run_id": "live-supply-2", "view": "full"}),
                )
                .await;
                let record: Value =
                    serde_json::from_str(outcome.data["native_json"].as_str().unwrap()).unwrap();
                match record["execution"]["status"].as_str() {
                    Some("completed") => return record,
                    Some("failed" | "paused" | "cancelled" | "budget_exceeded") => {
                        panic!("live-supply-2 failed: {}", record["execution"]["error"])
                    }
                    _ => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            }
        })
        .await
        .unwrap();
        let observed = pstate.observed_models.lock().unwrap().clone();
        assert!(
            observed.contains(&env.primary_model)
                && observed.contains(&env.backup_model)
                && observed.contains(&env.compaction_model),
            "expected primary/backup/compaction live models in traffic: {observed:?}"
        );
        eprintln!(
            "[LIVE SUPPLY S2 PASS] /compact routed to dedicated live model ({}), traffic={observed:?}, output={:?}",
            env.compaction_model,
            turn2.pointer("/execution/outcome/Completed/output")
        );
    }

    // S3: Structured Output turn WITH Omni's full toolset intact routes directly to dedicated live structured_model.
    {
        let (proxy, pstate) = start_gateway_proxy(env.base_url.clone(), None).await;
        let base: Source = serde_json::from_value(
            checked(&sdk, "project.template", json!({})).await.data["source"].clone(),
        )
        .unwrap();
        let mut conn = json!({
            "base_url": format!("{}/v1/", proxy.url),
            "models": models,
            "allow_insecure_http": true,
            "timeout_ms": 90000
        });
        if let Some(ref_name) = &env.api_key_ref {
            conn["api_key_ref"] = json!(ref_name);
        }
        let schema = json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["ok", "tag"],
            "properties": {
                "ok": {"type": "boolean"},
                "tag": {"type": "string"}
            }
        });
        let configured = checked(
            &sdk,
            "agent.configure",
            json!({
                "agent": "main",
                "target": {"kind": "source", "source": base, "expected_digest": base.digest().unwrap()},
                "include_source": true,
                "settings": {
                    "connection": conn,
                    "model": env.primary_model,
                    "model_settings": {
                        "stream": false,
                        "max_output_tokens": 1024,
                        "json_schema": schema,
                        "structured_output_retries": 2
                    },
                    "model_supply": {
                        "enabled": true,
                        "structured_enabled": true,
                        "structured_model": env.structured_model
                    }
                }
            }),
        )
        .await;
        let release = publish_release(&sdk, &configured.data["source"]).await;
        run_session_with_input(
            &sdk,
            "omni",
            &release,
            "live-supply-structured",
            "Do not call any tools; return ONLY JSON matching the schema with ok=true and tag='routed'.",
        )
        .await;
        let rec = kernel
            .store()
            .execution_record("live-supply-structured")
            .await
            .unwrap()
            .unwrap();
        let Some(RunOutcome::Completed { state, .. }) = rec.outcome else {
            panic!("S3 expected Completed, got {:?}", rec.outcome);
        };
        assert_eq!(
            state.completion_info.structured_output,
            Some(json!({"ok": true, "tag": "routed"}))
        );
        assert_eq!(
            state.completion_info.provider["_model_router"]["target"],
            "structured"
        );
        let fallback_used = state.completion_info.provider["structured_format_fallback"]
            .as_bool()
            .unwrap_or(false);
        let observed = pstate.observed_models.lock().unwrap().clone();
        assert_eq!(
            observed.first().map(String::as_str),
            Some(env.structured_model.as_str())
        );
        eprintln!(
            "[LIVE SUPPLY S3 PASS] Tools + json_schema routed to dedicated live structured_model ({}, format_fallback={fallback_used}) -> {:?}",
            env.structured_model, state.completion_info.structured_output
        );
    }

    stop.cancel();
    worker.await.unwrap();
}
