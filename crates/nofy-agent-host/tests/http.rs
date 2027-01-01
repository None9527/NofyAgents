use axum::{
    Json, Router,
    extract::State,
    response::{IntoResponse, sse::Sse},
    routing::post as route_post,
};
use nofy_agent_host::{
    KernelHost,
    auth::{Authorizer, Scope},
    native,
};
use nofy_agent_runtime::credentials::CredentialProvider;
use nofy_agent_runtime::{Error, system::SystemDocument};
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio_util::sync::CancellationToken;

const ADMIN: &str = "fixture-administrator-token-00000000000001";
const VIEW: &str = "fixture-viewer-token-000000000000000000001";
const EDIT: &str = "fixture-editor-token-000000000000000000001";
const PUBLISH: &str = "fixture-publisher-token-000000000000000001";
#[path = "http/abandonment.rs"]
mod abandonment;
#[path = "http/approval.rs"]
mod approval;
#[cfg(feature = "rhai-extensions")]
#[path = "http/budget.rs"]
mod budget;
#[path = "http/client_protocol.rs"]
mod client_protocol;
#[cfg(feature = "rhai-extensions")]
#[path = "http/code.rs"]
mod code;
#[path = "http/credentials.rs"]
mod credentials;
#[path = "http/deadline.rs"]
mod deadline;
#[path = "http/declarative.rs"]
mod declarative;
#[cfg(feature = "rhai-extensions")]
#[path = "http/event.rs"]
mod event;
#[path = "http/hook_recovery.rs"]
mod hook_recovery;
#[path = "http/human.rs"]
mod human;
#[path = "http/human_hook.rs"]
mod human_hook;
#[path = "http/input_receipts.rs"]
mod input_receipts;
#[path = "http/lifecycle.rs"]
mod lifecycle;
#[path = "http/mcp.rs"]
mod mcp;
#[path = "http/media_ingress.rs"]
mod media_ingress;
#[path = "http/model_program.rs"]
mod model_program;
#[path = "http/model_reconciliation.rs"]
mod model_reconciliation;
#[cfg(feature = "rhai-extensions")]
#[path = "http/parameters.rs"]
mod parameters;
#[cfg(feature = "rhai-extensions")]
#[path = "http/permissions.rs"]
mod permissions;
#[path = "http/reconciliation.rs"]
mod reconciliation;
#[path = "http/root_reconciliation.rs"]
mod root_reconciliation;
#[cfg(feature = "rhai-extensions")]
#[path = "http/run_status.rs"]
mod run_status;
#[path = "http/runtime_backends.rs"]
mod runtime_backends;
#[path = "http/session_policy.rs"]
mod session_policy;
#[path = "http/sessions.rs"]
mod sessions;
#[cfg(feature = "rhai-extensions")]
#[path = "http/workflow.rs"]
mod workflow;
struct Credentials(Arc<AtomicUsize>);
#[async_trait::async_trait]
impl CredentialProvider for Credentials {
    fn identity(&self) -> &str {
        "http-test-authority"
    }
    async fn resolve(&self, _: &str) -> Result<Option<String>, Error> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(Some("fixture-provider-token".into()))
    }
}
struct Serving {
    url: String,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Serving {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn serve(router: Router) -> Serving {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Serving { url, task }
}
async fn provider(
    State(requests): State<Arc<Mutex<Vec<Value>>>>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let text = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "system")
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_owned();
    requests.lock().unwrap().push(body);
    let events = nofy_test_support::sse::chat_completion_events_exact(&text, "test-model");
    Sse::new(futures::stream::iter(
        events.into_iter().map(Ok::<_, Infallible>),
    ))
}
fn deployment(body: Value) -> Value {
    if body.get("format").is_some() {
        body
    } else {
        json!({
            "format": "nofy.deployment/v1",
            "system": body,
            "runtime_sources": []
        })
    }
}

fn example_system(raw: &str) -> Value {
    let parsed: Value = serde_json::from_str(raw).unwrap();
    parsed["system"].clone()
}

fn document(url: &str) -> SystemDocument {
    let mut value = example_system(include_str!("../examples/system.json"));
    value["modules"][0]["config"]["base_url"] = json!(format!("{url}/v1/"));
    value["modules"][0]["config"]["models"] = json!(["test-model"]);
    value["modules"][1]["config"]["model"] = json!("test-model");
    value["modules"][2]["config"]["text"] = json!("version one");
    serde_json::from_value(value).unwrap()
}
fn auth() -> Authorizer {
    Authorizer::new(vec![
        (
            ADMIN.into(),
            [
                Scope::Read,
                Scope::Edit,
                Scope::Publish,
                Scope::Resources,
                Scope::Execute,
            ]
            .into(),
        ),
        (VIEW.into(), [Scope::Read].into()),
        (EDIT.into(), [Scope::Read, Scope::Edit].into()),
        (
            PUBLISH.into(),
            [Scope::Read, Scope::Edit, Scope::Publish, Scope::Execute].into(),
        ),
    ])
    .unwrap()
}
async fn host(path: &std::path::Path, reads: Arc<AtomicUsize>) -> KernelHost {
    make_test_state_dir_private(path);
    KernelHost::builder(path, auth())
        .with_registry(native::registry(Arc::new(Credentials(reads))).unwrap())
        .with_loader_helper(nofy_sandbox::locate_daemon_binary().expect("nofy-proc-daemon"))
        .build()
        .await
        .unwrap()
}
fn make_test_state_dir_private(path: &std::path::Path) {
    let _ = path;
    #[cfg(unix)]
    if path.exists() {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
}
async fn unbound_host(path: &std::path::Path, reads: Arc<AtomicUsize>) -> KernelHost {
    make_test_state_dir_private(path);
    KernelHost::builder(path, auth())
        .with_registry(native::registry(Arc::new(Credentials(reads))).unwrap())
        .build()
        .await
        .unwrap()
}
async fn request(
    server: &Serving,
    method: reqwest::Method,
    path: &str,
    token: &str,
    body: Value,
) -> (u16, Value) {
    let mut builder = reqwest::Client::new()
        .request(method.clone(), format!("{}{path}", server.url))
        .bearer_auth(token);
    if !body.is_null()
        || !matches!(
            method,
            reqwest::Method::GET | reqwest::Method::HEAD | reqwest::Method::DELETE
        )
    {
        builder = builder.json(&body);
    }
    let response = builder.send().await.unwrap();
    let status = response.status().as_u16();
    let bytes = response.bytes().await.unwrap();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, value)
}
async fn post(server: &Serving, path: &str, body: Value) -> Value {
    let (status, value) = request(server, reqwest::Method::POST, path, ADMIN, body).await;
    assert!((200..300).contains(&status), "{status}: {value}");
    value
}
async fn validate_doc(server: &Serving, doc: Value) -> Value {
    post(
        server,
        "/api/v1/releases/check",
        json!({"mode": "validate", "source": {"document": deployment(doc)}}),
    )
    .await
}
async fn import_value(server: &Serving, doc: Value) -> String {
    post(
        server,
        "/api/v1/releases/deploy",
        json!({"mode": "publish", "source": {"document": deployment(doc)}}),
    )
    .await["release"]
        .as_str()
        .unwrap()
        .into()
}
async fn import(server: &Serving, document: &SystemDocument) -> String {
    import_value(server, json!(document)).await
}
async fn activate(
    server: &Serving,
    system: &str,
    release: &str,
    key: &str,
    expected_revision: Option<&str>,
) -> Value {
    let mut payload = json!({
        "mode": "activate",
        "system": system,
        "source": {"release": release},
        "idempotency_key": key,
    });
    if let Some(rev) = expected_revision {
        payload["expected_revision"] = json!(rev);
    }
    post(server, "/api/v1/releases/deploy", payload).await
}
async fn recovery(server: &Serving, id: &str) -> Value {
    let (status, value) = request(
        server,
        reqwest::Method::GET,
        &format!("/api/v1/runs/{id}?view=recovery"),
        ADMIN,
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{value}");
    value
}
async fn control(server: &Serving, run_id: &str, body: Value) -> Value {
    post(server, &format!("/api/v1/runs/{run_id}/control"), body).await
}
async fn outcome(server: &Serving, id: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(15), async {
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
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap()
}
fn run(release: &str, id: &str) -> Value {
    json!({"run_id":id,"thread_id":id,"system":"portable-assistant","release":release,"program":"chat","text":"hello","attachments":[]})
}
async fn action_result(server: &Serving, run_id: &str, id: &str) -> Value {
    action_result_within(server, run_id, id, Duration::from_secs(15)).await
}
async fn action_result_within(
    server: &Serving,
    run_id: &str,
    id: &str,
    deadline: Duration,
) -> Value {
    let mut last = Value::Null;
    let settled = tokio::time::timeout(deadline, async {
        loop {
            last = request(
                server,
                reqwest::Method::GET,
                &format!("/api/v1/runs/{run_id}?action_id={id}"),
                ADMIN,
                Value::Null,
            )
            .await
            .1;
            if last["finished"] == true {
                return last.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    match settled {
        Ok(receipt) => receipt,
        Err(_) => {
            // Collect evidence after the unchanged deadline; do not turn a
            // late success into a passing assertion or leave diagnostics hung.
            let run = tokio::time::timeout(
                Duration::from_secs(2),
                request(
                    server,
                    reqwest::Method::GET,
                    &format!("/api/v1/runs/{run_id}?view=result"),
                    ADMIN,
                    Value::Null,
                ),
            )
            .await
            .ok()
            .map(|(_, value)| value);
            let diagnostic = run.as_ref().map(run_diagnostics).unwrap_or(Value::Null);
            panic!("management action did not settle: receipt={last}; run={diagnostic}")
        }
    }
}

fn run_diagnostics(value: &Value) -> Value {
    let outcome = &value["outcome"];
    let pause = &outcome["reason"];
    json!({
        "job_status": value["job_status"],
        "status": value["status"],
        "outcome_kind": outcome["kind"],
        "pause_kind": pause["kind"],
        "event_id": pause["event_id"],
        "hook_identity_bytes": pause["hook"].as_str().map(str::len),
        "error": value["error"],
        "children_summary": value["children_summary"],
    })
}

#[tokio::test]
async fn real_api_enforces_scopes_and_pure_preview_then_runs_edited_releases_in_one_process() {
    let requests = Arc::new(Mutex::new(vec![]));
    let provider = serve(
        Router::new()
            .route("/v1/chat/completions", post_handler())
            .with_state(requests.clone()),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let host = host(dir.path(), reads.clone()).await;
    let server = serve(host.router()).await;
    let document = document(&provider.url);
    let next_requests = Arc::new(Mutex::new(vec![]));
    let next_provider = serve(
        Router::new()
            .route("/v1/chat/completions", post_handler())
            .with_state(next_requests.clone()),
    )
    .await;
    assert_eq!(
        request(
            &server,
            reqwest::Method::GET,
            "/api/v1/releases",
            "wrong",
            Value::Null
        )
        .await
        .0,
        401
    );
    // Retired v1 routes are permanently gone.
    for (method, retired) in [
        (reqwest::Method::GET, "/api/v1/catalog"),
        (reqwest::Method::POST, "/api/v1/validate"),
        (reqwest::Method::POST, "/api/v1/import"),
        (reqwest::Method::POST, "/api/v1/apply"),
        (reqwest::Method::PUT, "/api/v1/drafts/draft"),
        (reqwest::Method::POST, "/api/v1/actions"),
    ] {
        assert_eq!(
            request(&server, method, retired, ADMIN, json!({})).await.0,
            404,
            "retired route {retired} must return 404"
        );
    }
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/releases/deploy",
            VIEW,
            json!({"mode":"publish","source":{"document":deployment(json!(&document))}})
        )
        .await
        .0,
        403
    );
    // Single-track deployment format: unsupported envelope format is rejected.
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/releases/check",
            ADMIN,
            json!({"mode":"validate","source":{"document":{"format":"nofy.deployment/v0","system":&document,"runtime_sources":[]}}})
        )
        .await
        .0,
        422
    );
    let preview = validate_doc(&server, json!(&document)).await;
    assert_eq!(preview["valid"], true);
    assert!(preview["release"].is_string());
    assert!(preview["bundle"]["digest"].is_string());
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    assert!(requests.lock().unwrap().is_empty());
    let first = import(&server, &document).await;
    activate(&server, "portable-assistant", &first, "apply-one", None).await;
    let stop = CancellationToken::new();
    let worker_host = host.clone();
    let worker_stop = stop.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(worker_stop, 2).await.unwrap() });
    let accepted = post(&server, "/api/v1/runs", run(&first, "first")).await;
    assert_eq!(accepted["release"], first);
    assert_eq!(
        outcome(&server, "first").await["outcome"]["output"],
        "version one"
    );
    let mut next = document.clone();
    next.modules[2].config["text"] = json!("version two");
    next.modules[0].config["base_url"] = json!(format!("{}/v1/", next_provider.url));
    let second = import(&server, &next).await;
    // Wrong expected_revision returns 409 Conflict with details.current_revision.
    let (conflict_status, conflict_body) = request(
        &server,
        reqwest::Method::POST,
        "/api/v1/releases/deploy",
        ADMIN,
        json!({
            "mode": "activate",
            "system": "portable-assistant",
            "source": {"release": second},
            "expected_revision": "99",
            "idempotency_key": "apply-two-conflict"
        }),
    )
    .await;
    assert_eq!(conflict_status, 409, "{conflict_body}");
    assert_eq!(conflict_body["error"]["details"]["current_revision"], "1");
    activate(
        &server,
        "portable-assistant",
        &second,
        "apply-two",
        Some("1"),
    )
    .await;
    post(&server, "/api/v1/runs", run(&second, "second")).await;
    assert_eq!(
        outcome(&server, "second").await["outcome"]["output"],
        "version two"
    );
    post(&server, "/api/v1/runs", run(&first, "first")).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert_eq!(next_requests.lock().unwrap().len(), 1);
    post(&server, "/api/v1/runs", run(&first, "old-again")).await;
    assert_eq!(
        outcome(&server, "old-again").await["outcome"]["output"],
        "version one"
    );
    assert_eq!(requests.lock().unwrap().len(), 2);
    let (status, events) = request(
        &server,
        reqwest::Method::GET,
        "/api/v1/runs/second/wait?mode=events&timeout_ms=50",
        VIEW,
        Value::Null,
    )
    .await;
    assert_eq!(status, 200);
    assert!(!events["events"].as_array().unwrap().is_empty());
    let last = events["next_cursor"].as_str().unwrap();
    assert!(
        request(
            &server,
            reqwest::Method::GET,
            &format!("/api/v1/runs/second/wait?mode=events&after={last}&timeout_ms=50"),
            VIEW,
            Value::Null
        )
        .await
        .1["events"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    // Rollback without explicit expected_revision is rejected with 422.
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/releases/deploy",
            ADMIN,
            json!({
                "mode": "activate",
                "rollback": true,
                "system": "portable-assistant",
                "source": {"release": first},
                "idempotency_key": "rollback-missing-rev"
            }),
        )
        .await
        .0,
        422
    );
    post(
        &server,
        "/api/v1/releases/deploy",
        json!({
            "mode": "activate",
            "rollback": true,
            "system": "portable-assistant",
            "source": {"release": first},
            "expected_revision": "2",
            "idempotency_key": "rollback"
        }),
    )
    .await;
    // Schema endpoint returns full operation and factory schemas.
    let op_schema = post(
        &server,
        "/api/v1/schema",
        json!({"operation": "run.control"}),
    )
    .await;
    assert_eq!(op_schema["kind"], "operation");
    assert_eq!(op_schema["operation"], "run.control");
    assert!(op_schema["input_schema"].is_object());
    let factory_schema = post(
        &server,
        "/api/v1/schema",
        json!({"factory": "prompt.static"}),
    )
    .await;
    assert_eq!(factory_schema["kind"], "factory");
    assert_eq!(factory_schema["factory"], "prompt.static");
    stop.cancel();
    worker.await.unwrap();
}
fn post_handler() -> axum::routing::MethodRouter<Arc<Mutex<Vec<Value>>>> {
    route_post(provider)
}

#[tokio::test]
async fn accepted_http_request_survives_server_disconnect_and_reopen_before_worker_dispatch() {
    let requests = Arc::new(Mutex::new(vec![]));
    let provider = serve(
        Router::new()
            .route("/v1/chat/completions", post_handler())
            .with_state(requests.clone()),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let initial = host(dir.path(), reads.clone()).await;
    let server = serve(initial.router()).await;
    let release = import(&server, &document(&provider.url)).await;
    let accepted = post(&server, "/api/v1/runs", run(&release, "recovered")).await;
    assert_eq!(accepted["status"], "queued");
    drop(server);
    drop(initial);
    assert!(requests.lock().unwrap().is_empty());
    let restored = host(dir.path(), reads).await;
    let server = serve(restored.router()).await;
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let worker = tokio::spawn(async move { restored.run_worker(worker_stop, 2).await.unwrap() });
    assert_eq!(outcome(&server, "recovered").await["status"], "completed");
    post(&server, "/api/v1/runs", run(&release, "recovered")).await;
    assert_eq!(requests.lock().unwrap().len(), 1);
    stop.cancel();
    worker.await.unwrap();
}
