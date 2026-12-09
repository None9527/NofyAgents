//! Layer 4 `nofy-server` HTTP integration tests covering upper-layer extensions
//! (`MemoryExtension`, `AuthoringExtension`, `WorkAndSdkExtension`), loader/image
//! binary workflows, native capabilities, and runtime history binary restarts.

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
use nofy_server::ServerBuilder;
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    path::Path,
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

#[path = "support/dependencies.rs"]
mod dependencies;
#[path = "http/foundation.rs"]
mod foundation;
#[cfg(target_os = "linux")]
#[path = "http/loader.rs"]
mod loader;
#[cfg(not(target_os = "linux"))]
mod loader {
    #[test]
    fn unit_loader_cache_images_sources_and_process_artifacts() {
        nofy_test_support::skip(
            "a Linux runtime image, cache maintenance and Linux-only system calls",
            "tests/http/loader.rs is compiled for Linux only",
        );
    }
}
#[path = "http/memory.rs"]
mod memory;
#[path = "http/module_publish.rs"]
mod module_publish;
#[path = "http/native_capabilities.rs"]
mod native_capabilities;
#[path = "http/process.rs"]
mod process;
#[path = "http/runtime_history.rs"]
mod runtime_history;
#[path = "http/semantic.rs"]
mod semantic;
#[path = "http/transfers.rs"]
mod transfers;
#[path = "http/work_workflow.rs"]
mod work_workflow;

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

fn post_handler() -> axum::routing::MethodRouter<Arc<Mutex<Vec<Value>>>> {
    route_post(provider)
}

fn v2(body: Value) -> Value {
    if body.get("format").is_some() {
        body
    } else {
        json!({
            "format": "nofy.deployment/v2",
            "system": body,
            "runtime_sources": []
        })
    }
}

fn example_bytes(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../nofy-agent-host/examples")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("failed reading {}: {e}", path.display()))
}

fn example_system(name: &str) -> Value {
    let parsed: Value = serde_json::from_slice(&example_bytes(name)).unwrap();
    parsed["system"].clone()
}

fn document(url: &str) -> SystemDocument {
    let mut value = example_system("system.json");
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
    ServerBuilder::new(path, auth())
        .with_registry(native::registry(Arc::new(Credentials(reads))).unwrap())
        .build()
        .await
        .unwrap()
}

async fn host(path: &std::path::Path, reads: Arc<AtomicUsize>) -> KernelHost {
    make_test_state_dir_private(path);
    ServerBuilder::new(path, auth())
        .with_registry(native::registry(Arc::new(Credentials(reads))).unwrap())
        .with_loader_helper(nofy_sandbox::locate_daemon_binary().expect("nofy-proc-daemon"))
        .build()
        .await
        .unwrap()
}

fn worker_probe() -> &'static nofy_isolation::Probe {
    static PROBE: std::sync::OnceLock<nofy_isolation::Probe> = std::sync::OnceLock::new();
    PROBE.get_or_init(|| {
        std::thread::spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let dir = tempfile::tempdir().unwrap();
                    let host = unbound_host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
                    let server = serve(host.router()).await;
                    let (_, modules) = request(
                        &server,
                        reqwest::Method::GET,
                        "/api/v1/modules",
                        VIEW,
                        Value::Null,
                    )
                    .await;
                    nofy_test_support::probe_from_report(
                        &modules["development"]["worker_isolation"],
                    )
                    .expect("discovery reports the worker isolation probe")
                })
        })
        .join()
        .unwrap()
    })
}

const WORKER_NEEDS: [nofy_isolation::Capability; 6] = [
    nofy_isolation::Capability::Filesystem,
    nofy_isolation::Capability::NetworkDeny,
    nofy_isolation::Capability::ProcessSpawnDeny,
    nofy_isolation::Capability::DieWithParent,
    nofy_isolation::Capability::CpuLimit,
    nofy_isolation::Capability::MemoryLimit,
];

fn workers_confined() -> bool {
    nofy_test_support::capability::require_capability(worker_probe(), &WORKER_NEEDS)
}

async fn request_raw(
    server: &Serving,
    method: reqwest::Method,
    path: &str,
    token: &str,
    body: Value,
) -> (u16, Value) {
    let response = reqwest::Client::new()
        .request(method, format!("{}{path}", server.url))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = response.bytes().await.unwrap();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, value)
}

async fn request(
    server: &Serving,
    method: reqwest::Method,
    path: &str,
    token: &str,
    body: Value,
) -> (u16, Value) {
    let payload = if matches!(path, "/api/v1/validate" | "/api/v1/import")
        && body.get("format").is_none()
        && body.get("schema_version").is_some()
    {
        v2(body)
    } else {
        body
    };
    request_raw(server, method, path, token, payload).await
}

async fn post(server: &Serving, path: &str, body: Value) -> Value {
    let (status, value) = request(server, reqwest::Method::POST, path, ADMIN, body).await;
    assert!((200..300).contains(&status), "{status}: {value}");
    value
}

async fn import(server: &Serving, document: &SystemDocument) -> String {
    post(server, "/api/v1/import", v2(json!(document))).await["bundle"]["digest"]
        .as_str()
        .unwrap()
        .into()
}

fn session_origin(value: &Value) -> Value {
    let native: Value = serde_json::from_str(
        value["native_view_json"]
            .as_str()
            .expect("native session JSON"),
    )
    .unwrap();
    native["session"].clone()
}

fn session_turn_items(value: &Value) -> Value {
    Value::Array(
        value["turns_json"]
            .as_array()
            .expect("lossless turn page")
            .iter()
            .map(|v| serde_json::from_str(v.as_str().expect("native turn JSON")).unwrap())
            .collect(),
    )
}

fn run_diagnostics(value: &Value) -> Value {
    let outcome = &value["execution"]["outcome"];
    let pause = &outcome["Paused"]["reason"];
    let children = value["children"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|child| {
            json!({
                "id": child["run_id"],
                "kind": child["kind"],
                "status": child["status"],
                "node": child["node_id"],
                "error": child["error"],
            })
        })
        .collect::<Vec<_>>();
    json!({
        "queue_status": value["run"]["status"],
        "execution_status": value["execution"]["status"],
        "outcome_kind": outcome.as_object().map(|map| map.keys().collect::<Vec<_>>()),
        "pause_kind": pause["kind"],
        "event_id": pause["event_id"],
        "hook_identity_bytes": pause["hook"].as_str().map(str::len),
        "error": value["execution"]["error"],
        "children": children,
    })
}

async fn outcome(server: &Serving, id: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let (status, value) = request(
                server,
                reqwest::Method::GET,
                &format!("/api/v1/runs/{id}"),
                ADMIN,
                Value::Null,
            )
            .await;
            assert_eq!(status, 200, "{value}");
            if value["execution"]["status"] != "running" && !value["execution"].is_null() {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap()
}

fn run(release: &str, id: &str) -> Value {
    json!({"run_id":id,"thread_id":id,"system":"portable-assistant","release":release,"program":"chat","input":{"text":"hello","attachments":[]}})
}

async fn action_result(server: &Serving, id: &str) -> Value {
    action_result_within(server, id, Duration::from_secs(15)).await
}

async fn action_result_within(server: &Serving, id: &str, deadline: Duration) -> Value {
    let mut last = Value::Null;
    let settled = tokio::time::timeout(deadline, async {
        loop {
            last = request(
                server,
                reqwest::Method::GET,
                &format!("/api/v1/actions/{id}"),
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
        Err(_) => panic!("management action did not settle: receipt={last}"),
    }
}
