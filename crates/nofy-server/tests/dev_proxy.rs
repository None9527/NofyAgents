//! Integration tests for `nofy_server::dev_proxy` as an independent BFF reverse proxy
//! targeting a live `nofyd` server with a scoped Bearer token (no `Authorizer` internals).

use futures::StreamExt;
use nofy_agent_host::{
    auth::{Authorizer, Scope},
    native,
};
use nofy_agent_runtime::{
    control::ApplyCommand,
    credentials::EnvironmentCredentials,
    system::{SystemDocument, SystemFile},
};
use nofy_server::{ServerBuilder, dev_proxy};
use serde_json::{Value, json};
use std::{collections::BTreeSet, net::SocketAddr, sync::Arc, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

const TOKEN_DEFAULT: &str = "fixture-dev-proxy-default-token-000000001";
const TOKEN_ELEVATED: &str = "fixture-dev-proxy-elevated-token-00000001";

struct RunningProxy {
    origin: String,
    ticket: String,
    upstream_url: String,
    shutdown: CancellationToken,
    proxy_task: tokio::task::JoinHandle<()>,
    upstream_task: tokio::task::JoinHandle<()>,
}

impl Drop for RunningProxy {
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.proxy_task.abort();
        self.upstream_task.abort();
    }
}

async fn start_server_and_proxy(
    state_dir: &std::path::Path,
    dist_dir: &std::path::Path,
    upstream_token: &str,
    activate_doc: Option<SystemDocument>,
) -> (RunningProxy, nofy_agent_host::KernelHost, Option<String>) {
    let credentials =
        Arc::new(EnvironmentCredentials::new("dev-proxy-test", "NOFY_DEV_PROXY_TEST_").unwrap());
    let registry = native::registry(credentials).unwrap();
    let auth = Authorizer::new(vec![
        (
            TOKEN_DEFAULT.into(),
            BTreeSet::from([Scope::Read, Scope::Execute]),
        ),
        (
            TOKEN_ELEVATED.into(),
            BTreeSet::from([Scope::Read, Scope::Execute, Scope::Edit, Scope::Publish]),
        ),
    ])
    .unwrap();
    let host = ServerBuilder::new(state_dir, auth)
        .with_registry(registry)
        .build()
        .await
        .unwrap();

    let mut release = None;
    if let Some(doc) = activate_doc {
        let name = doc.name.clone();
        let publication = host
            .control()
            .install_file(SystemFile::Source(doc))
            .await
            .unwrap();
        let digest = publication.bundle.digest.clone();
        host.control()
            .apply(ApplyCommand {
                command_id: format!("cmd-activate-{name}"),
                system: name,
                release: digest.clone(),
                expected_generation: None,
            })
            .await
            .unwrap();
        release = Some(digest);
    }

    let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_url = format!("http://{}", upstream_listener.local_addr().unwrap());
    let router = host.router();
    let upstream_task = tokio::spawn(async move {
        let _ = axum::serve(upstream_listener, router).await;
    });

    let address: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let proxy = dev_proxy::bind(
        &upstream_url,
        Zeroizing::new(upstream_token.to_owned()),
        dist_dir,
        address,
        None,
    )
    .await
    .unwrap();
    let bound = proxy.local_addr().unwrap();
    let ticket = proxy.launch_ticket().to_owned();
    let shutdown = CancellationToken::new();
    let stop = shutdown.clone();
    let proxy_task = tokio::spawn(async move {
        let _ = proxy.serve(stop).await;
    });

    (
        RunningProxy {
            origin: format!("http://{bound}"),
            ticket,
            upstream_url,
            shutdown,
            proxy_task,
            upstream_task,
        },
        host,
        release,
    )
}

fn write_dist(dir: &std::path::Path) {
    std::fs::write(
        dir.join("index.html"),
        "<!doctype html><html><head><title>Nofy</title></head><body>ok</body></html>",
    )
    .unwrap();
}

#[tokio::test]
async fn dev_proxy_requires_one_time_ticket_cookie_csrf_and_respects_upstream_token_scopes() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let dist = dir.path().join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    write_dist(&dist);

    let (server, _host, _) = start_server_and_proxy(&state, &dist, TOKEN_DEFAULT, None).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // Local /healthz probe succeeds without session cookie.
    let health = client
        .get(format!("{}/healthz", server.origin))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status().as_u16(), 200);
    assert_eq!(health.json::<Value>().await.unwrap()["status"], "ok");

    // Index page must NOT inject any removed direct-development meta tag.
    let index = client
        .get(format!("{}/", server.origin))
        .send()
        .await
        .unwrap();
    assert_eq!(index.status().as_u16(), 200);
    let html = index.text().await.unwrap();
    assert!(!html.contains("nofy-dev-web"));

    // Unauthenticated API and session checks return 401.
    let unauth_api = client
        .get(format!("{}/api/v1/protocol", server.origin))
        .header("Sec-Fetch-Site", "same-origin")
        .send()
        .await
        .unwrap();
    assert_eq!(unauth_api.status().as_u16(), 401);

    let unauth_session = client
        .get(format!("{}/local/session", server.origin))
        .header("Sec-Fetch-Site", "same-origin")
        .send()
        .await
        .unwrap();
    assert_eq!(unauth_session.status().as_u16(), 401);

    // Invalid ticket returns 401; foreign Origin returns 403.
    let bad_origin = client
        .post(format!("{}/local/bootstrap", server.origin))
        .header("Origin", "http://evil.example:5173")
        .header("Sec-Fetch-Site", "cross-site")
        .json(&json!({ "ticket": server.ticket }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_origin.status().as_u16(), 403);

    let bad_ticket = client
        .post(format!("{}/local/bootstrap", server.origin))
        .header("Origin", &server.origin)
        .header("Sec-Fetch-Site", "same-origin")
        .json(&json!({ "ticket": "wrong-ticket" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_ticket.status().as_u16(), 401);

    // Valid one-time ticket establishes HttpOnly SameSite=Strict cookie + CSRF token.
    let bootstrap = client
        .post(format!("{}/local/bootstrap", server.origin))
        .header("Origin", &server.origin)
        .header("Sec-Fetch-Site", "same-origin")
        .json(&json!({ "ticket": server.ticket }))
        .send()
        .await
        .unwrap();
    assert_eq!(bootstrap.status().as_u16(), 200);
    let set_cookie = bootstrap
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(set_cookie.starts_with("nofy_session="));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Strict"));
    assert!(set_cookie.contains("Path=/"));
    let cookie = set_cookie.split(';').next().unwrap().to_owned();
    let body: Value = bootstrap.json().await.unwrap();
    let csrf = body["csrfToken"].as_str().unwrap().to_owned();
    assert!(!csrf.is_empty());

    // Replaying the single-use ticket MUST return 401.
    let replay = client
        .post(format!("{}/local/bootstrap", server.origin))
        .header("Origin", &server.origin)
        .header("Sec-Fetch-Site", "same-origin")
        .json(&json!({ "ticket": server.ticket }))
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status().as_u16(), 401);

    // GET /local/session restores the CSRF token for the active cookie.
    let session = client
        .get(format!("{}/local/session", server.origin))
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(session.status().as_u16(), 200);
    let session_body: Value = session.json().await.unwrap();
    assert_eq!(session_body["csrfToken"], csrf);

    // GET /api/v1/protocol reflects upstream token scopes (read + execute).
    let protocol = client
        .get(format!("{}/api/v1/protocol", server.origin))
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(protocol.status().as_u16(), 200);
    let protocol_body: Value = protocol.json().await.unwrap();
    assert_eq!(protocol_body["protocol"], "nofy.kernel/v2");
    let scopes: BTreeSet<String> = protocol_body["scopes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        scopes,
        BTreeSet::from(["read".to_owned(), "execute".to_owned()])
    );

    // Write endpoints without X-Nofy-CSRF or with wrong X-Nofy-CSRF return 403.
    let missing_csrf = client
        .post(format!("{}/api/v1/sessions/send", server.origin))
        .header("Origin", &server.origin)
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &cookie)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_csrf.status().as_u16(), 403);

    let wrong_csrf = client
        .post(format!("{}/api/v1/sessions/send", server.origin))
        .header("Origin", &server.origin)
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &cookie)
        .header("X-Nofy-CSRF", "not-the-right-csrf")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_csrf.status().as_u16(), 403);

    // Default read+execute upstream token denies edit/publish/sync routes on upstream nofyd.
    let denied_edit = client
        .post(format!("{}/api/v1/packages/repos/demo", server.origin))
        .header("Origin", &server.origin)
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &cookie)
        .header("X-Nofy-CSRF", &csrf)
        .json(&json!({
            "action": "add",
            "origin": { "kind": "managed" }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(denied_edit.status().as_u16(), 403);

    let denied_publish = client
        .post(format!(
            "{}/api/v1/packages/repos/demo/publish",
            server.origin
        ))
        .header("Origin", &server.origin)
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &cookie)
        .header("X-Nofy-CSRF", &csrf)
        .json(&json!({
            "expected_revision": "0",
            "source": { "files": {}, "declaration": "module.json" }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(denied_publish.status().as_u16(), 403);

    let denied_sync = client
        .post(format!("{}/api/v1/packages/repos/demo", server.origin))
        .header("Origin", &server.origin)
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &cookie)
        .header("X-Nofy-CSRF", &csrf)
        .json(&json!({ "action": "sync", "expected_revision": "0" }))
        .send()
        .await
        .unwrap();
    assert_eq!(denied_sync.status().as_u16(), 403);

    // Logout requires valid CSRF and destroys the session.
    let logout_no_csrf = client
        .post(format!("{}/local/logout", server.origin))
        .header("Origin", &server.origin)
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(logout_no_csrf.status().as_u16(), 403);

    let logout_ok = client
        .post(format!("{}/local/logout", server.origin))
        .header("Origin", &server.origin)
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &cookie)
        .header("X-Nofy-CSRF", &csrf)
        .send()
        .await
        .unwrap();
    assert_eq!(logout_ok.status().as_u16(), 204);

    let after_logout = client
        .get(format!("{}/api/v1/protocol", server.origin))
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(after_logout.status().as_u16(), 401);
}

#[tokio::test]
async fn dev_proxy_elevated_upstream_token_unlocks_edit_publish_without_authorizer_bypass() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let dist = dir.path().join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    write_dist(&dist);

    let (server, _host, _) = start_server_and_proxy(&state, &dist, TOKEN_ELEVATED, None).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let bootstrap = client
        .post(format!("{}/local/bootstrap", server.origin))
        .header("Origin", &server.origin)
        .header("Sec-Fetch-Site", "same-origin")
        .json(&json!({ "ticket": server.ticket }))
        .send()
        .await
        .unwrap();
    assert_eq!(bootstrap.status().as_u16(), 200);
    let cookie = bootstrap
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let csrf = bootstrap.json::<Value>().await.unwrap()["csrfToken"]
        .as_str()
        .unwrap()
        .to_owned();

    let protocol = client
        .get(format!("{}/api/v1/protocol", server.origin))
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(protocol.status().as_u16(), 200);
    let granted: BTreeSet<String> = protocol.json::<Value>().await.unwrap()["scopes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        granted,
        BTreeSet::from([
            "read".to_owned(),
            "execute".to_owned(),
            "edit".to_owned(),
            "publish".to_owned(),
        ])
    );

    let created = client
        .post(format!("{}/api/v1/packages/repos/demo", server.origin))
        .header("Origin", &server.origin)
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &cookie)
        .header("X-Nofy-CSRF", &csrf)
        .json(&json!({
            "action": "add",
            "origin": { "kind": "managed" }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status().as_u16(), 200);

    // Sync route reaches upstream handler and rejects missing resources scope (403), not 404.
    let sync = client
        .post(format!("{}/api/v1/packages/repos/missing", server.origin))
        .header("Origin", &server.origin)
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &cookie)
        .header("X-Nofy-CSRF", &csrf)
        .json(&json!({ "action": "sync", "expected_revision": "0" }))
        .send()
        .await
        .unwrap();
    assert_eq!(sync.status().as_u16(), 403);
}

#[tokio::test]
async fn dev_proxy_refuses_non_loopback_without_origin_and_empty_token() {
    let dir = tempfile::tempdir().unwrap();
    let dist = dir.path().join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    write_dist(&dist);

    let non_loopback: SocketAddr = "0.0.0.0:0".parse().unwrap();
    assert!(
        dev_proxy::bind(
            "http://127.0.0.1:7331",
            Zeroizing::new(TOKEN_DEFAULT.into()),
            &dist,
            non_loopback,
            None,
        )
        .await
        .is_err()
    );

    let loopback: SocketAddr = "127.0.0.1:0".parse().unwrap();
    assert!(
        dev_proxy::bind(
            "http://127.0.0.1:7331",
            Zeroizing::new(String::new()),
            &dist,
            loopback,
            None,
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn dev_proxy_forwards_v2_releases_runs_sessions_and_live_sse_while_blocking_privileged_routes()
 {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let dist = dir.path().join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    write_dist(&dist);

    let demo_doc: SystemDocument = serde_json::from_value(json!({
        "schema_version": 1,
        "name": "demo",
        "modules": [
            {
                "reference": { "id": "sdk", "version": "1" },
                "factory": "tool.kernel_sdk",
                "config": { "allow_operations": ["schema"] }
            }
        ],
        "programs": {
            "main": {
                "kind": "tool",
                "definition": {
                    "name": "inspect",
                    "tool_packs": [{ "id": "sdk", "version": "1" }]
                },
                "call": {
                    "id": "inspect",
                    "name": "nofy_schema",
                    "arguments": { "operation": "describe" }
                }
            }
        }
    }))
    .unwrap();

    let (server, host, release) =
        start_server_and_proxy(&state, &dist, TOKEN_DEFAULT, Some(demo_doc)).await;
    let release = release.unwrap();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // Unauthenticated requests to allowed v2 routes must be rejected with 401.
    for (method, path) in [
        (reqwest::Method::GET, "/api/v1/releases"),
        (reqwest::Method::GET, "/api/v1/runs"),
        (reqwest::Method::POST, "/api/v1/runs"),
        (reqwest::Method::POST, "/api/v1/sessions/branch"),
        (reqwest::Method::GET, "/api/v1/sessions/s1"),
    ] {
        let mut req = client
            .request(method.clone(), format!("{}{path}", server.origin))
            .header("Sec-Fetch-Site", "same-origin");
        if method == reqwest::Method::POST {
            req = req.header("Origin", &server.origin).json(&json!({}));
        }
        let resp = req.send().await.unwrap();
        assert_eq!(
            resp.status().as_u16(),
            401,
            "unauthenticated {method} {path} must return 401"
        );
    }

    // Bootstrap session cookie + CSRF token.
    let bootstrap = client
        .post(format!("{}/local/bootstrap", server.origin))
        .header("Origin", &server.origin)
        .header("Sec-Fetch-Site", "same-origin")
        .json(&json!({ "ticket": server.ticket }))
        .send()
        .await
        .unwrap();
    assert_eq!(bootstrap.status().as_u16(), 200);
    let cookie = bootstrap
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let csrf = bootstrap.json::<Value>().await.unwrap()["csrfToken"]
        .as_str()
        .unwrap()
        .to_owned();

    // GET /api/v1/releases discovers `demo` as default_system.
    let releases_resp = client
        .get(format!("{}/api/v1/releases", server.origin))
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(releases_resp.status().as_u16(), 200);
    let releases_body: Value = releases_resp.json().await.unwrap();
    assert_eq!(releases_body["default_system"], "demo");
    assert_eq!(releases_body["systems"][0]["name"], "demo");
    assert_eq!(releases_body["systems"][0]["release"], release);

    let active_resp = client
        .get(format!("{}/api/v1/releases?system=demo", server.origin))
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(active_resp.status().as_u16(), 200);
    let active_body: Value = active_resp.json().await.unwrap();
    assert_eq!(active_body["active"]["release"], release);
    assert_eq!(active_body["active"]["generation"], 1);

    // Mutating v2 routes enforce CSRF and reach upstream validation (422).
    for path in [
        "/api/v1/schema",
        "/api/v1/sessions/branch",
        "/api/v1/runs/missing/inputs",
        "/api/v1/runs/missing/control",
    ] {
        let no_csrf = client
            .post(format!("{}{path}", server.origin))
            .header("Origin", &server.origin)
            .header("Sec-Fetch-Site", "same-origin")
            .header("Cookie", &cookie)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(no_csrf.status().as_u16(), 403, "{path}");

        let with_csrf = client
            .post(format!("{}{path}", server.origin))
            .header("Origin", &server.origin)
            .header("Sec-Fetch-Site", "same-origin")
            .header("Cookie", &cookie)
            .header("X-Nofy-CSRF", &csrf)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(with_csrf.status().as_u16(), 422, "{path}");
        let body: Value = with_csrf.json().await.unwrap();
        assert_eq!(body["error"]["code"], "invalid");
    }

    // Retired v1 routes and privileged v2 control routes stay blocked (404).
    for (method, path) in [
        (reqwest::Method::GET, "/api/v1/composer/models"),
        (reqwest::Method::POST, "/api/v1/composer/model"),
        (reqwest::Method::GET, "/api/v1/catalog"),
        (reqwest::Method::POST, "/api/v1/import"),
        (reqwest::Method::POST, "/api/v1/releases/deploy"),
        (reqwest::Method::POST, "/api/v1/releases/check"),
        (reqwest::Method::GET, "/api/v1/projects"),
        (reqwest::Method::POST, "/api/v1/resources/inspect"),
        (reqwest::Method::POST, "/api/v1/packages/admin"),
        (reqwest::Method::GET, "/api/v1/credentials"),
        (reqwest::Method::POST, "/api/v1/policy/inspect"),
    ] {
        let mut req = client
            .request(method.clone(), format!("{}{path}", server.origin))
            .header("Sec-Fetch-Site", "same-origin")
            .header("Cookie", &cookie);
        if method == reqwest::Method::POST {
            req = req
                .header("Origin", &server.origin)
                .header("X-Nofy-CSRF", &csrf)
                .json(&json!({}));
        }
        let resp = req.send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 404, "{method} {path}");
    }

    // Raw HTTP/1.1 wire test (no client-side URL normalization): verify percent-encoded
    // dot-segments and path separators cannot traverse to forbidden upstream routes.
    let authority = server
        .origin
        .strip_prefix("http://")
        .expect("loopback http origin");
    let send_raw_get = |raw_path: &str| {
        let authority = authority.to_owned();
        let cookie = cookie.clone();
        let raw_path = raw_path.to_owned();
        async move {
            let mut stream = tokio::net::TcpStream::connect(&authority).await.unwrap();
            let req = format!(
                "GET {raw_path} HTTP/1.1\r\nHost: {authority}\r\nCookie: {cookie}\r\nSec-Fetch-Site: same-origin\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(req.as_bytes()).await.unwrap();
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).await.unwrap();
            let text = String::from_utf8_lossy(&buf);
            let status_line = text.lines().next().unwrap_or("");
            status_line
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse::<u16>().ok())
                .unwrap_or(0)
        }
    };
    assert_eq!(send_raw_get("/api/v1/releases").await, 200);
    for traversal_path in [
        "/api/v1/packages/%2e%2e/demo/%2e%2e",
        "/api/v1/packages/%2E%2e/demo/%2e%2E",
        "/api/v1/packages/.%2e/demo/%2e.",
        "/api/v1/releases/%2e%2e",
        "/api/v1/sessions/s1%2f..%2fprojects",
        "/api/v1/sessions/s1%5c..%5cprojects",
        "/api/v1/sessions/s1%00",
        "/api/v1/runs/r1%2e%2e/wait",
    ] {
        assert_eq!(
            send_raw_get(traversal_path).await,
            404,
            "percent-encoded traversal must return 404: {traversal_path}"
        );
    }

    // Live SSE proxy verification: start a run directly on upstream, run worker, stream events through dev-proxy.
    let worker_stop = CancellationToken::new();
    let stop_clone = worker_stop.clone();
    let worker_host = host.clone();
    let worker = tokio::spawn(async move { worker_host.run_worker(stop_clone, 1).await.unwrap() });
    let submitted = client
        .post(format!("{}/api/v1/runs", server.upstream_url))
        .bearer_auth(TOKEN_DEFAULT)
        .json(&json!({
            "run_id": "sse-proxy-run",
            "thread_id": "sse-proxy-run",
            "system": "demo",
            "release": release,
            "program": "main"
        }))
        .send()
        .await
        .unwrap();
    assert!(submitted.status().is_success());

    let sse_resp = client
        .get(format!(
            "{}/api/v1/runs/sse-proxy-run/stream?after=0&limit=1",
            server.origin
        ))
        .header("Sec-Fetch-Site", "same-origin")
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(sse_resp.status().as_u16(), 200);
    assert!(
        sse_resp
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let mut stream = sse_resp.bytes_stream();
    let first_event = tokio::time::timeout(Duration::from_secs(10), async {
        let mut buf = String::new();
        while !buf.contains("\n\n") {
            let chunk = stream.next().await.unwrap().unwrap();
            buf.push_str(std::str::from_utf8(&chunk).unwrap());
        }
        buf
    })
    .await
    .unwrap();
    assert!(first_event.contains("data: "), "{first_event}");

    worker_stop.cancel();
    worker.await.unwrap();
}
