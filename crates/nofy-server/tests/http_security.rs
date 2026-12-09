use base64::Engine;
use nofy_agent_host::{
    KernelHost,
    auth::{Authorizer, Scope},
    credentials::FileCredentials,
    native,
};
use nofy_agent_runtime::{
    credentials::{CredentialProvider, EnvironmentCredentials},
    system::SystemDocument,
};
use nofy_server::ServerBuilder;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, sync::Arc};

const ADMIN: &str = "fixture-administrator-token-00000000000001";
const VIEW: &str = "fixture-viewer-token-000000000000000000001";
const EDIT: &str = "fixture-editor-token-000000000000000000001";
const PUBLISH_NO_RES: &str = "fixture-publisher-token-000000000000000001";

struct Serving {
    url: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Serving {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(router: axum::Router) -> Serving {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Serving { url, task }
}

fn test_auth() -> Authorizer {
    Authorizer::new(vec![
        (
            ADMIN.into(),
            BTreeSet::from([
                Scope::Read,
                Scope::Edit,
                Scope::Publish,
                Scope::Resources,
                Scope::Execute,
            ]),
        ),
        (VIEW.into(), BTreeSet::from([Scope::Read])),
        (EDIT.into(), BTreeSet::from([Scope::Read, Scope::Edit])),
        (
            PUBLISH_NO_RES.into(),
            BTreeSet::from([Scope::Read, Scope::Edit, Scope::Publish, Scope::Execute]),
        ),
    ])
    .unwrap()
}

async fn open_host(state_dir: &std::path::Path) -> KernelHost {
    let credentials = Arc::new(EnvironmentCredentials::new("sec-test", "NOFY_SEC_TEST_").unwrap());
    let registry = native::registry(credentials).unwrap();
    ServerBuilder::new(state_dir, test_auth())
        .with_registry(registry)
        .build()
        .await
        .unwrap()
}

async fn send_json(
    server: &Serving,
    method: reqwest::Method,
    path: &str,
    token: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let mut req = reqwest::Client::new()
        .request(method, format!("{}{path}", server.url))
        .bearer_auth(token);
    if let Some(body) = body {
        req = req.json(&body);
    }
    let response = req.send().await.unwrap();
    let status = response.status().as_u16();
    let bytes = response.bytes().await.unwrap();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, value)
}

fn plain_document(name: &str) -> SystemDocument {
    let reference = json!({ "id": "sdk", "version": "1" });
    serde_json::from_value(json!({
        "schema_version": 1,
        "name": name,
        "modules": [
            {
                "reference": reference,
                "factory": "tool.kernel_sdk",
                "config": { "allow_operations": ["schema"] }
            }
        ],
        "programs": {
            "main": {
                "kind": "tool",
                "definition": {
                    "name": "inspect",
                    "tool_packs": [reference]
                },
                "call": {
                    "id": "inspect",
                    "name": "nofy_schema",
                    "arguments": { "operation": "describe" }
                }
            }
        }
    }))
    .unwrap()
}

fn resource_document(name: &str) -> SystemDocument {
    let raw = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../nofy-agent-host/examples/system.json"),
    )
    .unwrap();
    let parsed: Value = serde_json::from_str(&raw).unwrap();
    let mut value = parsed["system"].clone();
    value["name"] = json!(name);
    serde_json::from_value(value).unwrap()
}

#[tokio::test]
async fn deploy_enforces_resources_scope_optimistic_revisions_and_explicit_rollback_guard() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let host = open_host(&state).await;
    let server = serve(host.router()).await;

    let plain = plain_document("sys-sec");
    let privileged = resource_document("sys-sec");

    // 1. Publisher without Scope::Resources can publish & activate resource-free release.
    let (status, first) = send_json(
        &server,
        reqwest::Method::POST,
        "/api/v1/releases/deploy",
        PUBLISH_NO_RES,
        Some(json!({
            "mode": "activate",
            "source": { "document": plain },
            "idempotency_key": "deploy-plain-1"
        })),
    )
    .await;
    assert_eq!(status, 200, "{first}");
    let first_release = first["release"].as_str().unwrap().to_owned();
    assert_eq!(first["revision"], "1");

    // 2. Publisher without Scope::Resources MUST be rejected (403) for resource-bearing document.
    let (status, body) = send_json(
        &server,
        reqwest::Method::POST,
        "/api/v1/releases/deploy",
        PUBLISH_NO_RES,
        Some(json!({
            "mode": "publish",
            "source": { "document": privileged }
        })),
    )
    .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"], "forbidden");

    // 3. Admin with Scope::Resources succeeds and advances generation to 2.
    let (status, second) = send_json(
        &server,
        reqwest::Method::POST,
        "/api/v1/releases/deploy",
        ADMIN,
        Some(json!({
            "mode": "activate",
            "source": { "document": privileged },
            "expected_revision": "1",
            "idempotency_key": "deploy-priv-2"
        })),
    )
    .await;
    assert_eq!(status, 200, "{second}");
    assert_eq!(second["revision"], "2");

    // 4. Stale expected_revision MUST return 409 Conflict with details.current_revision.
    let (status, conflict) = send_json(
        &server,
        reqwest::Method::POST,
        "/api/v1/releases/deploy",
        ADMIN,
        Some(json!({
            "mode": "activate",
            "source": { "release": first_release },
            "expected_revision": "1",
            "idempotency_key": "deploy-stale"
        })),
    )
    .await;
    assert_eq!(status, 409, "{conflict}");
    assert_eq!(conflict["error"]["code"], "conflict");

    // 5. Rollback without explicit expected_revision is refused (422).
    let (status, invalid) = send_json(
        &server,
        reqwest::Method::POST,
        "/api/v1/releases/deploy",
        ADMIN,
        Some(json!({
            "mode": "activate",
            "rollback": true,
            "source": { "release": first_release },
            "idempotency_key": "rollback-missing-rev"
        })),
    )
    .await;
    assert_eq!(status, 422, "{invalid}");
    assert_eq!(invalid["error"]["code"], "invalid");

    // 6. Rollback with exact expected_revision succeeds.
    let (status, rolled) = send_json(
        &server,
        reqwest::Method::POST,
        "/api/v1/releases/deploy",
        ADMIN,
        Some(json!({
            "mode": "activate",
            "rollback": true,
            "source": { "release": first_release },
            "expected_revision": "2",
            "idempotency_key": "rollback-ok"
        })),
    )
    .await;
    assert_eq!(status, 200, "{rolled}");
    assert_eq!(rolled["revision"], "3");
    assert_eq!(rolled["release"], first_release);
}

#[tokio::test]
async fn read_scope_project_export_archives_stay_in_memory_without_writing_to_disk() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let host = open_host(&state).await;
    let server = serve(host.router()).await;

    let (status, created) = send_json(
        &server,
        reqwest::Method::POST,
        "/api/v1/projects",
        EDIT,
        Some(json!({ "project_id": "demo-proj", "agent": "helper" })),
    )
    .await;
    assert_eq!(status, 200, "{created}");
    assert_eq!(created["project_id"], "demo-proj");
    assert_eq!(created["revision"], "0");
    assert!(
        created.get("source").is_none(),
        "compact view must omit source"
    );

    // 1. Export full source JSON via GET /api/v1/projects/{id}/export?format=source
    let (status, exported_src) = send_json(
        &server,
        reqwest::Method::GET,
        "/api/v1/projects/demo-proj/export?format=source",
        VIEW,
        None,
    )
    .await;
    assert_eq!(status, 200, "{exported_src}");
    assert_eq!(exported_src["format"], "source");
    assert!(exported_src["source"]["files"].is_object());

    // 2. Reassemble archive via GET /api/v1/projects/{id}/export?format=archive&offset=...&limit=128
    let mut offset = 0u64;
    let mut assembled = Vec::new();
    let sha256 = loop {
        let (status, chunk) = send_json(
            &server,
            reqwest::Method::GET,
            &format!("/api/v1/projects/demo-proj/export?format=archive&offset={offset}&limit=128"),
            VIEW,
            None,
        )
        .await;
        assert_eq!(status, 200, "{chunk}");
        assert_eq!(chunk["format"], "archive");
        let digest = chunk["sha256"].as_str().unwrap().to_owned();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(chunk["content"].as_str().unwrap())
            .unwrap();
        assembled.extend_from_slice(&bytes);
        offset = chunk["next_offset"].as_str().unwrap().parse().unwrap();
        if chunk["eof"] == true {
            break digest;
        }
    };
    assert_eq!(format!("{:x}", Sha256::digest(&assembled)), sha256);

    // Verify no on-disk archive directory is created under state_dir/projects/archives/
    let archives_dir = state.join("projects").join("archives");
    assert!(
        !archives_dir.exists(),
        "read-only archive export must not create an on-disk archives directory: {}",
        archives_dir.display()
    );

    // 3. Delete requires explicit expected_revision; conflict returns 409 + current_revision.
    let (status, missing_rev) = send_json(
        &server,
        reqwest::Method::DELETE,
        "/api/v1/projects/demo-proj",
        EDIT,
        None,
    )
    .await;
    assert_eq!(status, 422, "{missing_rev}");

    let (status, stale) = send_json(
        &server,
        reqwest::Method::DELETE,
        "/api/v1/projects/demo-proj?expected_revision=99",
        EDIT,
        None,
    )
    .await;
    assert_eq!(status, 409, "{stale}");
    assert_eq!(stale["error"]["details"]["current_revision"], "0");

    let (status, deleted) = send_json(
        &server,
        reqwest::Method::DELETE,
        "/api/v1/projects/demo-proj?expected_revision=0",
        EDIT,
        None,
    )
    .await;
    assert_eq!(status, 200, "{deleted}");
    assert_eq!(deleted["deleted"], true);
}

#[tokio::test]
async fn credentials_shared_reads_and_no_follow_and_private_parent_enforced() {
    let dir = tempfile::tempdir().unwrap();
    let private_dir = dir.path().join("private");
    let _guard = nofy_fs::private::ensure_private_dir(&private_dir).unwrap();
    let path = private_dir.join("credentials.json");
    let store = FileCredentials::open(&path, "sec-cred", None).unwrap();
    store
        .set("API_KEY", None, Some("secret-token-value".into()))
        .await
        .unwrap();

    // Concurrent shared reads (inspect + resolve) succeed simultaneously.
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let s = store.clone();
        tasks.push(tokio::spawn(async move {
            assert_eq!(s.inspect().await.unwrap().revision, 1);
            assert_eq!(
                s.resolve("API_KEY").await.unwrap().as_deref(),
                Some("secret-token-value")
            );
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }

    // Unix-specific symlink refusal and parent directory privacy check on write.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let link_dir = tempfile::tempdir().unwrap();
        let link_path = link_dir.path().join("credentials.json");
        std::os::unix::fs::symlink(&path, &link_path).unwrap();
        let linked_store = FileCredentials::open(&link_path, "sec-cred", None).unwrap();
        assert!(linked_store.inspect().await.is_err());
        assert!(linked_store.resolve("API_KEY").await.is_err());

        let open_parent = dir.path().join("open-parent");
        std::fs::create_dir(&open_parent).unwrap();
        std::fs::set_permissions(&open_parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let open_store =
            FileCredentials::open(open_parent.join("credentials.json"), "sec-cred", None).unwrap();
        assert!(
            open_store
                .set("API_KEY", None, Some("blocked".into()))
                .await
                .is_err()
        );
    }
}

async fn publish_and_activate(server: &Serving, doc: SystemDocument, command_id: &str) -> String {
    let (status, receipt) = send_json(
        server,
        reqwest::Method::POST,
        "/api/v1/releases/deploy",
        PUBLISH_NO_RES,
        Some(json!({
            "mode": "activate",
            "source": { "document": doc },
            "idempotency_key": command_id
        })),
    )
    .await;
    assert_eq!(status, 200, "{receipt}");
    receipt["release"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn releases_endpoint_discovers_active_systems_and_selects_default_system() {
    // 1. Empty state (no active systems) and authentication check.
    let empty_dir = tempfile::tempdir().unwrap();
    let empty_host = open_host(&empty_dir.path().join("state")).await;
    let empty_server = serve(empty_host.router()).await;

    let unauth = reqwest::Client::new()
        .get(format!("{}/api/v1/releases", empty_server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status().as_u16(), 401);

    let (status, body) = send_json(
        &empty_server,
        reqwest::Method::GET,
        "/api/v1/releases",
        VIEW,
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["systems"], json!([]));
    assert!(body["default_system"].is_null());

    // Non-preferred systems pick lexicographically first active system.
    let zebra_release =
        publish_and_activate(&empty_server, plain_document("zebra"), "cmd-zebra").await;
    let alpha_release =
        publish_and_activate(&empty_server, plain_document("alpha"), "cmd-alpha").await;
    let (status, body) = send_json(
        &empty_server,
        reqwest::Method::GET,
        "/api/v1/releases",
        VIEW,
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["default_system"], "alpha");
    assert_eq!(body["systems"].as_array().unwrap().len(), 2);
    assert_eq!(body["systems"][0]["name"], "alpha");
    assert_eq!(body["systems"][0]["release"], alpha_release);
    assert_eq!(body["systems"][1]["name"], "zebra");
    assert_eq!(body["systems"][1]["release"], zebra_release);

    let _beta_release = publish_and_activate(
        &empty_server,
        plain_document("beta-agent"),
        "cmd-beta-agent",
    )
    .await;
    let (status, body) = send_json(
        &empty_server,
        reqwest::Method::GET,
        "/api/v1/releases",
        VIEW,
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["default_system"], "alpha");

    // 2. Host with a single active system selects that system regardless of name.
    let solo_dir = tempfile::tempdir().unwrap();
    let solo_host = open_host(&solo_dir.path().join("state")).await;
    let solo_server = serve(solo_host.router()).await;

    let solo_release = publish_and_activate(&solo_server, plain_document("zeta"), "cmd-zeta").await;
    let (status, body) = send_json(
        &solo_server,
        reqwest::Method::GET,
        "/api/v1/releases",
        VIEW,
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["default_system"], "zeta");
    assert_eq!(body["systems"][0]["release"], solo_release);

    // 3. Adding an alphabetically earlier system selects it deterministically.
    let earlier_release =
        publish_and_activate(&solo_server, plain_document("delta"), "cmd-delta").await;
    let (status, body) = send_json(
        &solo_server,
        reqwest::Method::GET,
        "/api/v1/releases",
        VIEW,
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["default_system"], "delta");
    assert_eq!(body["systems"][0]["name"], "delta");
    assert_eq!(body["systems"][0]["release"], earlier_release);
    assert_eq!(body["systems"][1]["name"], "zeta");
    assert_eq!(body["systems"][1]["release"], solo_release);
}

#[tokio::test]
async fn projects_endpoint_returns_409_conflict_for_case_colliding_project_ids() {
    let dir = tempfile::tempdir().unwrap();
    let host = open_host(&dir.path().join("state")).await;
    let server = serve(host.router()).await;

    let (status, created) = send_json(
        &server,
        reqwest::Method::POST,
        "/api/v1/projects",
        EDIT,
        Some(json!({ "project_id": "demo-case", "agent": "helper" })),
    )
    .await;
    assert_eq!(status, 200, "{created}");

    let (status, conflict) = send_json(
        &server,
        reqwest::Method::POST,
        "/api/v1/projects",
        EDIT,
        Some(json!({ "project_id": "Demo-Case", "agent": "helper" })),
    )
    .await;
    assert_eq!(status, 409, "{conflict}");
    assert_eq!(conflict["error"]["code"], "conflict");

    let (status, missing) = send_json(
        &server,
        reqwest::Method::GET,
        "/api/v1/projects/Demo-Case",
        VIEW,
        None,
    )
    .await;
    assert_eq!(status, 404, "{missing}");
    assert_eq!(missing["error"]["code"], "not_found");
}
