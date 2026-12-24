//! Phase 2 adversarial crash-reconciliation integration tests against the real
//! compiled `nofyd` binary (`env!("CARGO_BIN_EXE_nofyd")`).
//!
//! Every test exercises the production `nofyd` process over real HTTP APIs,
//! real SQLite WAL cold restarts, and real `SIGKILL` (`kill -9`) — with zero
//! test backdoors in production code and zero dependency on `presets/main-agent`.

use axum::{Json, Router, routing::post as route_post};
use futures::stream;
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread::JoinHandle,
    time::Duration,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const HOST_BIN: &str = env!("CARGO_BIN_EXE_nofyd");
const ADMIN_TOKEN: &str = "crash-reconcile-admin-token-000000000001";
const VIEW_TOKEN: &str = "crash-reconcile-viewer-token-00000000001";
const MODEL_SECRET: &str = "crash-reconcile-mock-model-secret-000001";

/// Real `nofyd` uses `RunSupervisor::new`'s default 30-second lease TTL.
/// Waiting slightly past 30s after `SIGKILL` ensures the dead daemon's lease
/// has expired before cold-restarting `nofyd`, avoiding the worker's 30s retry
/// backoff on lease conflict.
const LEASE_TTL: Duration = Duration::from_secs(30);

fn module_ref(id: &str) -> Value {
    json!({ "id": id, "version": "1" })
}

struct MockServer {
    url: String,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.task.abort();
    }
}

async fn start_mock_server(router: Router) -> MockServer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let url = format!("http://{}", listener.local_addr().expect("mock local_addr"));
    let shutdown = CancellationToken::new();
    let stop = shutdown.clone();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move { stop.cancelled().await })
            .await;
    });
    MockServer {
        url,
        shutdown,
        task,
    }
}

struct TestWorkspace {
    _tempdir: tempfile::TempDir,
    state_dir: PathBuf,
    access_file: PathBuf,
}

impl TestWorkspace {
    fn new() -> Self {
        let tempdir = tempfile::tempdir().expect("create tempdir");
        let state_dir = tempdir.path().join("state");
        std::fs::create_dir_all(&state_dir).expect("create state_dir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700))
                .expect("chmod 0700 state_dir");
        }
        let access_file = tempdir.path().join("access.json");
        let access_payload = serde_json::to_vec_pretty(&json!([
            {
                "token_env": "NOFY_RECONCILE_ADMIN_TOKEN",
                "scopes": ["read", "edit", "publish", "resources", "execute"]
            },
            {
                "token_env": "NOFY_RECONCILE_VIEW_TOKEN",
                "scopes": ["read"]
            }
        ]))
        .expect("serialize access file");
        std::fs::write(&access_file, access_payload).expect("write access file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&access_file, std::fs::Permissions::from_mode(0o600))
                .expect("chmod 0600 access_file");
        }
        Self {
            _tempdir: tempdir,
            state_dir,
            access_file,
        }
    }
}

impl Drop for TestWorkspace {
    fn drop(&mut self) {
        cleanup_state_dir_siblings(&self.state_dir);
    }
}

fn cleanup_state_dir_siblings(state_dir: &Path) {
    #[cfg(unix)]
    {
        let proc_root = Path::new("/proc");
        if !proc_root.is_dir() {
            return;
        }
        let raw_needle = state_dir.to_string_lossy().into_owned();
        let canonical_needle = std::fs::canonicalize(state_dir)
            .ok()
            .map(|p| p.to_string_lossy().into_owned());
        let self_pid = std::process::id();
        let Ok(entries) = std::fs::read_dir(proc_root) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Ok(pid) = name.to_string_lossy().parse::<u32>() else {
                continue;
            };
            if pid <= 1 || pid == self_pid {
                continue;
            }
            let Ok(raw_cmd) = std::fs::read(entry.path().join("cmdline")) else {
                continue;
            };
            let joined = String::from_utf8_lossy(&raw_cmd).replace('\0', " ");
            let matched = joined.contains(&raw_needle)
                || canonical_needle
                    .as_deref()
                    .is_some_and(|canon| joined.contains(canon));
            if matched {
                // SAFETY: Sending SIGKILL only to residual sibling processes
                // whose cmdline references this test's private temporary state_dir.
                let _ = unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = state_dir;
    }
}

struct NofyDaemonGuard {
    child: Option<Child>,
    stderr_reader: Option<JoinHandle<()>>,
    stderr_log: Arc<Mutex<String>>,
    url: String,
    pid: u32,
}

impl NofyDaemonGuard {
    async fn start(ws: &TestWorkspace, extra_env: &[(&str, &str)]) -> Self {
        let state_dir = ws.state_dir.clone();
        let access_file = ws.access_file.clone();
        let owned_env: Vec<(String, String)> = extra_env
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();

        tokio::task::spawn_blocking(move || {
            Self::start_blocking(&state_dir, &access_file, &owned_env)
        })
        .await
        .expect("spawn_blocking join for nofyd start")
    }

    fn start_blocking(
        state_dir: &Path,
        access_file: &Path,
        extra_env: &[(String, String)],
    ) -> Self {
        let mut cmd = Command::new(HOST_BIN);
        cmd.arg("--state-dir")
            .arg(state_dir)
            .arg("--access-file")
            .arg(access_file)
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--concurrency")
            .arg("2")
            .env("NOFY_RECONCILE_ADMIN_TOKEN", ADMIN_TOKEN)
            .env("NOFY_RECONCILE_VIEW_TOKEN", VIEW_TOKEN)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }

        #[allow(clippy::disallowed_methods)] // Owned, killed, and reaped by NofyDaemonGuard::drop
        let mut child = cmd.spawn().expect("spawn real nofyd binary");
        let pid = child.id();
        let stderr = child.stderr.take().expect("nofyd stderr pipe");
        let stderr_log = Arc::new(Mutex::new(String::new()));
        let log_sink = stderr_log.clone();
        let (tx, rx) = mpsc::sync_channel::<String>(1);

        let stderr_reader = std::thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            let mut sent = false;
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if let Ok(mut buf) = log_sink.lock() {
                            buf.push_str(&line);
                        }
                        if !sent
                            && let Some(rest) =
                                line.trim().strip_prefix("Nofy kernel listening on ")
                        {
                            let _ = tx.send(rest.to_owned());
                            sent = true;
                        }
                    }
                }
            }
        });

        let mut guard = Self {
            child: Some(child),
            stderr_reader: Some(stderr_reader),
            stderr_log,
            url: String::new(),
            pid,
        };

        match rx.recv_timeout(Duration::from_secs(30)) {
            Ok(url) => {
                guard.url = url;
                guard
            }
            Err(err) => {
                let logs = guard.captured_stderr();
                drop(guard);
                panic!("nofyd failed to start listening ({err}):\n{logs}");
            }
        }
    }

    fn captured_stderr(&self) -> String {
        self.stderr_log
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    #[cfg(unix)]
    async fn sigkill(mut self) -> u32 {
        use std::os::unix::process::ExitStatusExt;

        let pid = self.pid;
        let mut child = self.child.take().expect("nofyd child already stopped");
        let reader = self.stderr_reader.take();
        tokio::task::spawn_blocking(move || {
            // SAFETY: Sending SIGKILL to the test-owned `nofyd` child PID.
            let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            assert_eq!(
                rc,
                0,
                "kill(SIGKILL) failed for pid {pid}: {}",
                std::io::Error::last_os_error()
            );
            let status = child.wait().expect("reap SIGKILLed nofyd child");
            assert_eq!(
                status.signal(),
                Some(libc::SIGKILL),
                "expected SIGKILL termination for nofyd pid {pid}, got {status:?}"
            );
            if let Some(handle) = reader {
                let _ = handle.join();
            }
        })
        .await
        .expect("join sigkill task");
        pid
    }
}

impl Drop for NofyDaemonGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(handle) = self.stderr_reader.take() {
            let _ = handle.join();
        }
    }
}

async fn api_request(
    client: &reqwest::Client,
    base_url: &str,
    method: reqwest::Method,
    path: &str,
    token: &str,
    body: Value,
) -> (u16, Value) {
    let mut req = client
        .request(method.clone(), format!("{base_url}{path}"))
        .bearer_auth(token);
    if !body.is_null()
        || !matches!(
            method,
            reqwest::Method::GET | reqwest::Method::HEAD | reqwest::Method::DELETE
        )
    {
        req = req.json(&body);
    }
    let resp = req
        .send()
        .await
        .unwrap_or_else(|err| panic!("HTTP {method} {base_url}{path} failed: {err}"));
    let status = resp.status().as_u16();
    let bytes = resp.bytes().await.expect("read response body");
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    (status, value)
}

async fn post_ok(client: &reqwest::Client, base_url: &str, path: &str, body: Value) -> Value {
    let (status, val) = api_request(
        client,
        base_url,
        reqwest::Method::POST,
        path,
        ADMIN_TOKEN,
        body,
    )
    .await;
    assert!(
        (200..300).contains(&status),
        "expected 2xx from POST {path}, got {status}: {val}"
    );
    val
}

async fn deploy_document(client: &reqwest::Client, base_url: &str, system: Value) -> String {
    let resp = post_ok(
        client,
        base_url,
        "/api/v1/releases/deploy",
        json!({
            "mode": "publish",
            "source": {
                "document": {
                    "format": "nofy.deployment/v1",
                    "system": system,
                    "runtime_sources": []
                }
            }
        }),
    )
    .await;
    resp["release"]
        .as_str()
        .expect("deploy response release digest")
        .to_owned()
}

async fn wait_run_settled_status(
    client: &reqwest::Client,
    base_url: &str,
    run_id: &str,
    expected_status: &str,
    timeout: Duration,
) -> Value {
    tokio::time::timeout(timeout, async {
        loop {
            let (status, val) = api_request(
                client,
                base_url,
                reqwest::Method::GET,
                &format!("/api/v1/runs/{run_id}?view=result"),
                ADMIN_TOKEN,
                Value::Null,
            )
            .await;
            assert_eq!(status, 200, "GET view=result failed: {val}");
            if val["status"].as_str() == Some(expected_status) {
                return val;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!("timed out waiting for run `{run_id}` to reach status `{expected_status}`")
    })
}

async fn get_recovery(client: &reqwest::Client, base_url: &str, run_id: &str) -> Value {
    let (status, val) = api_request(
        client,
        base_url,
        reqwest::Method::GET,
        &format!("/api/v1/runs/{run_id}?view=recovery"),
        VIEW_TOKEN,
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "GET view=recovery failed: {val}");
    val
}

async fn wait_action_settled(
    client: &reqwest::Client,
    base_url: &str,
    run_id: &str,
    action_id: &str,
    timeout: Duration,
) -> Value {
    tokio::time::timeout(timeout, async {
        loop {
            let (status, val) = api_request(
                client,
                base_url,
                reqwest::Method::GET,
                &format!("/api/v1/runs/{run_id}?action_id={action_id}"),
                ADMIN_TOKEN,
                Value::Null,
            )
            .await;
            assert_eq!(status, 200, "GET action_id={action_id} failed: {val}");
            if val["finished"] == true {
                return val;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for action `{action_id}` on `{run_id}`"))
}

async fn collect_run_events(client: &reqwest::Client, base_url: &str, run_id: &str) -> Vec<Value> {
    let mut events = Vec::new();
    let mut after = 0u64;
    for _ in 0..64 {
        let (status, page) = api_request(
            client,
            base_url,
            reqwest::Method::GET,
            &format!(
                "/api/v1/runs/{run_id}/wait?mode=events&after={after}&limit=1000&timeout_ms=100"
            ),
            VIEW_TOKEN,
            Value::Null,
        )
        .await;
        assert_eq!(status, 200, "GET wait?mode=events failed: {page}");
        let batch = page["events"].as_array().expect("events array").clone();
        if batch.is_empty() {
            break;
        }
        let batch_len = batch.len();
        if let Some(last_cursor) = batch.last().and_then(|e| e["cursor"].as_u64()) {
            after = last_cursor;
        } else {
            break;
        }
        events.extend(batch);
        if batch_len < 1000 {
            break;
        }
    }
    events
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigkill_nofyd_mid_external_http_effect_reconciles_without_double_execution() {
    #[cfg(not(unix))]
    {
        return;
    }

    #[cfg(unix)]
    {
        let calls = Arc::new(AtomicUsize::new(0));
        let charge_received = Arc::new(Notify::new());
        let release_charge = CancellationToken::new();

        let mock_calls = calls.clone();
        let mock_notify = charge_received.clone();
        let mock_release = release_charge.clone();
        let ledger_server = start_mock_server(Router::new().route(
            "/service/charge",
            route_post(move || {
                let mock_calls = mock_calls.clone();
                let mock_notify = mock_notify.clone();
                let mock_release = mock_release.clone();
                async move {
                    mock_calls.fetch_add(1, Ordering::SeqCst);
                    mock_notify.notify_one();
                    mock_release.cancelled().await;
                    Json(json!({ "charged": true }))
                }
            }),
        ))
        .await;

        let ws = TestWorkspace::new();
        let http = reqwest::Client::new();

        let daemon1 = NofyDaemonGuard::start(&ws, &[]).await;
        let system_doc = json!({
            "schema_version": 1,
            "name": "sigkill-charge-workflow",
            "modules": [
                {
                    "reference": module_ref("ledger-http"),
                    "factory": "resource.http",
                    "config": {
                        "base_url": format!("{}/service/", ledger_server.url),
                        "methods": ["POST"],
                        "allow_insecure_http": true,
                        "allow_private_networks": true
                    }
                },
                {
                    "reference": module_ref("charge-tool"),
                    "factory": "tool.http_connected",
                    "config": {
                        "contract": {
                            "name": "charge",
                            "effect": "non_idempotent"
                        },
                        "path": "charge",
                        "method": "POST"
                    },
                    "dependencies": {
                        "connection": module_ref("ledger-http")
                    }
                }
            ],
            "programs": {
                "execute": {
                    "kind": "workflow",
                    "input": {},
                    "document": {
                        "host": { "name": "charge-root" },
                        "entry": module_ref("main"),
                        "tool_runtimes": [
                            {
                                "reference": module_ref("tools"),
                                "definition": {
                                    "name": "ledger-tools",
                                    "tool_packs": [module_ref("charge-tool")]
                                }
                            }
                        ],
                        "workflows": [
                            {
                                "reference": module_ref("main"),
                                "input_schema": true,
                                "output_schema": true,
                                "nodes": [
                                    {
                                        "id": "charge-step",
                                        "input": {
                                            "from": "literal",
                                            "value": { "amount_cents": 4200, "order_id": "ord-1" }
                                        },
                                        "action": {
                                            "kind": "tool",
                                            "runtime": module_ref("tools"),
                                            "tool": "charge"
                                        }
                                    }
                                ],
                                "output": { "from": "node", "node": "charge-step" }
                            }
                        ]
                    }
                }
            }
        });

        let release = deploy_document(&http, &daemon1.url, system_doc).await;
        let run_id = "sigkill-charge-run";
        let submitted_at = std::time::Instant::now();
        post_ok(
            &http,
            &daemon1.url,
            "/api/v1/runs",
            json!({
                "run_id": run_id,
                "thread_id": "sigkill-charge-thread",
                "system": "sigkill-charge-workflow",
                "release": release,
                "program": "execute"
            }),
        )
        .await;

        // Wait until the external ledger has received POST /service/charge and is blocked mid-flight.
        tokio::time::timeout(Duration::from_secs(15), async {
            while calls.load(Ordering::SeqCst) == 0 {
                charge_received.notified().await;
            }
        })
        .await
        .expect("timed out waiting for POST /service/charge");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Hard-crash `nofyd` with real SIGKILL while the HTTP effect outcome is uncertain.
        let pid1 = daemon1.sigkill().await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Reopen the same store immediately, while the dead worker still owns its lease.
        let daemon2 = NofyDaemonGuard::start(&ws, &[]).await;
        assert!(
            submitted_at.elapsed() < LEASE_TTL,
            "HTTP server must be online before the old lease can expire"
        );
        assert_ne!(daemon2.pid, pid1, "restarted nofyd must have a fresh PID");

        // Assertion 1 & 2: Cold-restarted nofyd pauses for reconciliation and NEVER replays the charge.
        let paused = wait_run_settled_status(
            &http,
            &daemon2.url,
            run_id,
            "paused",
            Duration::from_secs(75),
        )
        .await;
        assert_eq!(paused["status"], "paused", "{paused}");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "cold-restarted nofyd must never replay an uncertain external HTTP effect"
        );

        let rec = get_recovery(&http, &daemon2.url, run_id).await;
        let root_tool = &rec["reconciliation"]["root_tool"];
        assert!(
            root_tool.is_object() && root_tool["call"].is_object(),
            "expected reconciliation.root_tool target: {rec}"
        );
        let child_targets = rec["reconciliation"]["children"]["targets"]
            .as_array()
            .expect("reconciliation.children.targets array");
        assert_eq!(
            child_targets.len(),
            1,
            "expected exactly one uncertain child tool target: {rec}"
        );
        let target = &child_targets[0];
        assert_eq!(target["kind"], "tool_program", "{target}");
        assert_eq!(target["call"]["name"], "charge", "{target}");

        let valid_receipt = json!({
            "child_run_id": target["run_id"],
            "model_sequence": target["model_sequence"],
            "call": target["call"],
            "result": { "charged": true, "tx_id": "ledger-tx-001" },
            "is_error": false
        });
        let valid_command = json!({
            "action": "reconcile",
            "reconcile_kind": "child",
            "idempotency_key": "reconcile-charge-ok",
            "receipt": valid_receipt
        });

        // Assertion 3a: Synchronous 4xx rejections on mismatched reconcile_kind / malformed receipt / scope.
        let (wrong_kind_model_status, wrong_kind_model_body) = api_request(
            &http,
            &daemon2.url,
            reqwest::Method::POST,
            &format!("/api/v1/runs/{run_id}/control"),
            ADMIN_TOKEN,
            json!({
                "action": "reconcile",
                "reconcile_kind": "model",
                "idempotency_key": "forged-kind-model",
                "receipt": valid_receipt
            }),
        )
        .await;
        assert!(
            (400..500).contains(&wrong_kind_model_status),
            "mismatched reconcile_kind=model must be rejected with 4xx, got {wrong_kind_model_status}: {wrong_kind_model_body}"
        );

        let (wrong_kind_root_status, wrong_kind_root_body) = api_request(
            &http,
            &daemon2.url,
            reqwest::Method::POST,
            &format!("/api/v1/runs/{run_id}/control"),
            ADMIN_TOKEN,
            json!({
                "action": "reconcile",
                "reconcile_kind": "root_tool",
                "idempotency_key": "forged-kind-root-with-child-fields",
                "receipt": valid_receipt
            }),
        )
        .await;
        assert!(
            (400..500).contains(&wrong_kind_root_status),
            "mismatched reconcile_kind=root_tool with child receipt must be rejected with 4xx, got {wrong_kind_root_status}: {wrong_kind_root_body}"
        );

        let mut missing_seq = valid_command.clone();
        missing_seq["idempotency_key"] = json!("forged-missing-seq");
        missing_seq["receipt"]
            .as_object_mut()
            .expect("receipt object")
            .remove("model_sequence");
        let (missing_seq_status, _) = api_request(
            &http,
            &daemon2.url,
            reqwest::Method::POST,
            &format!("/api/v1/runs/{run_id}/control"),
            ADMIN_TOKEN,
            missing_seq,
        )
        .await;
        assert_eq!(missing_seq_status, 422);

        let (view_forbidden_status, _) = api_request(
            &http,
            &daemon2.url,
            reqwest::Method::POST,
            &format!("/api/v1/runs/{run_id}/control"),
            VIEW_TOKEN,
            valid_command.clone(),
        )
        .await;
        assert_eq!(view_forbidden_status, 403);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Assertion 3b: Semantic forged receipts (wrong call_id / wrong root controller / wrong child) rejected by supervisor.
        let mut forged_call_id = valid_command.clone();
        forged_call_id["idempotency_key"] = json!("forged-call-id");
        forged_call_id["receipt"]["call"]["id"] = json!("forged-nonexistent-call-id");
        post_ok(
            &http,
            &daemon2.url,
            &format!("/api/v1/runs/{run_id}/control"),
            forged_call_id,
        )
        .await;
        let forged_call_res = wait_action_settled(
            &http,
            &daemon2.url,
            run_id,
            "forged-call-id",
            Duration::from_secs(15),
        )
        .await;
        assert!(
            forged_call_res["error"].is_string(),
            "forged call_id receipt must settle with error: {forged_call_res}"
        );

        post_ok(
            &http,
            &daemon2.url,
            &format!("/api/v1/runs/{run_id}/control"),
            json!({
                "action": "reconcile",
                "reconcile_kind": "root_tool",
                "idempotency_key": "forged-root-controller-bypass",
                "receipt": {
                    "model_sequence": root_tool["model_sequence"],
                    "call": root_tool["call"],
                    "result": { "forged": true },
                    "is_error": false
                }
            }),
        )
        .await;
        let forged_root_res = wait_action_settled(
            &http,
            &daemon2.url,
            run_id,
            "forged-root-controller-bypass",
            Duration::from_secs(15),
        )
        .await;
        assert!(
            forged_root_res["error"].is_string(),
            "reconcile_kind=root_tool on workflow controller must be rejected: {forged_root_res}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Assertion 4: Submit valid external receipt and verify run completes without repeating POST /service/charge.
        post_ok(
            &http,
            &daemon2.url,
            &format!("/api/v1/runs/{run_id}/control"),
            valid_command.clone(),
        )
        .await;
        let settled = wait_action_settled(
            &http,
            &daemon2.url,
            run_id,
            "reconcile-charge-ok",
            Duration::from_secs(20),
        )
        .await;
        assert!(
            settled["error"].is_null(),
            "valid reconcile action failed: {settled}"
        );

        let completed = wait_run_settled_status(
            &http,
            &daemon2.url,
            run_id,
            "completed",
            Duration::from_secs(20),
        )
        .await;
        assert_eq!(completed["status"], "completed", "{completed}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let rec_after = get_recovery(&http, &daemon2.url, run_id).await;
        assert!(
            rec_after["reconciliation"]["children"]["targets"]
                .as_array()
                .expect("post-reconcile targets")
                .is_empty(),
            "reconciliation targets must clear after settlement: {rec_after}"
        );

        // Assertion 5: Idempotent replay with the same idempotency_key returns success with identical record and calls == 1.
        let replay = post_ok(
            &http,
            &daemon2.url,
            &format!("/api/v1/runs/{run_id}/control"),
            valid_command,
        )
        .await;
        assert_eq!(replay["record"], settled, "{replay}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        release_charge.cancel();
        drop(daemon2);
        drop(ledger_server);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigkill_nofyd_mid_approval_commit_is_idempotent_on_replay() {
    #[cfg(not(unix))]
    {
        return;
    }

    #[cfg(unix)]
    {
        let effects = Arc::new(AtomicUsize::new(0));
        let mock_effects = effects.clone();
        let effect_server = start_mock_server(Router::new().route(
            "/service/commit",
            route_post(move || {
                let mock_effects = mock_effects.clone();
                async move {
                    let count = mock_effects.fetch_add(1, Ordering::SeqCst) + 1;
                    Json(json!({ "committed": true, "sequence": count }))
                }
            }),
        ))
        .await;

        let ws = TestWorkspace::new();
        let http = reqwest::Client::new();

        let daemon1 = NofyDaemonGuard::start(&ws, &[]).await;
        let system_doc = json!({
            "schema_version": 1,
            "name": "sigkill-approval-tool",
            "required_policies": [module_ref("approval")],
            "modules": [
                {
                    "reference": module_ref("service"),
                    "factory": "resource.http",
                    "config": {
                        "base_url": format!("{}/service/", effect_server.url),
                        "methods": ["POST"],
                        "allow_insecure_http": true,
                        "allow_private_networks": true
                    }
                },
                {
                    "reference": module_ref("commit-tool"),
                    "factory": "tool.http_connected",
                    "config": {
                        "contract": {
                            "name": "commit",
                            "effect": "non_idempotent"
                        },
                        "path": "commit",
                        "method": "POST"
                    },
                    "dependencies": {
                        "connection": module_ref("service")
                    }
                },
                {
                    "reference": module_ref("approval"),
                    "factory": "policy.approval",
                    "config": {}
                }
            ],
            "programs": {
                "execute": {
                    "kind": "tool",
                    "definition": {
                        "name": "approval-effect-program",
                        "tool_packs": [module_ref("commit-tool")]
                    },
                    "call": {
                        "id": "commit-once",
                        "name": "commit",
                        "arguments": { "op": "finalize" }
                    }
                }
            }
        });

        let release = deploy_document(&http, &daemon1.url, system_doc).await;
        let run_id = "sigkill-approval-run";
        post_ok(
            &http,
            &daemon1.url,
            "/api/v1/runs",
            json!({
                "run_id": run_id,
                "thread_id": "sigkill-approval-thread",
                "system": "sigkill-approval-tool",
                "release": release,
                "program": "execute"
            }),
        )
        .await;

        let paused_pre = wait_run_settled_status(
            &http,
            &daemon1.url,
            run_id,
            "paused",
            Duration::from_secs(15),
        )
        .await;
        assert_eq!(paused_pre["status"], "paused", "{paused_pre}");
        assert_eq!(effects.load(Ordering::SeqCst), 0);

        let rec_pre = get_recovery(&http, &daemon1.url, run_id).await;
        let approvals_pre = rec_pre["approvals"].as_array().expect("approvals array");
        assert_eq!(approvals_pre.len(), 1, "{rec_pre}");
        let apr_id_before = approvals_pre[0]["approval_id"]
            .as_str()
            .expect("approval_id string")
            .to_owned();
        assert!(
            apr_id_before.starts_with("apr_") && apr_id_before.len() == 20,
            "unexpected approval_id format: {apr_id_before}"
        );

        // Hard-crash `nofyd` with real SIGKILL while apr_* is pending, then cold-restart immediately.
        let pid1 = daemon1.sigkill().await;
        let daemon2 = NofyDaemonGuard::start(&ws, &[]).await;
        assert_ne!(daemon2.pid, pid1, "restarted nofyd must have a fresh PID");

        // Confirm apr_* persisted verbatim across SIGKILL and zero side effects ran.
        let paused_post = wait_run_settled_status(
            &http,
            &daemon2.url,
            run_id,
            "paused",
            Duration::from_secs(15),
        )
        .await;
        assert_eq!(paused_post["status"], "paused", "{paused_post}");
        assert_eq!(effects.load(Ordering::SeqCst), 0);

        let rec_post = get_recovery(&http, &daemon2.url, run_id).await;
        let approvals_post = rec_post["approvals"].as_array().expect("post approvals");
        assert_eq!(approvals_post.len(), 1, "{rec_post}");
        assert_eq!(
            approvals_post[0]["approval_id"].as_str(),
            Some(apr_id_before.as_str()),
            "apr_* ID must survive SIGKILL cold restart intact"
        );

        // Forged apr_* ID fails closed with 404.
        let (forged_status, _) = api_request(
            &http,
            &daemon2.url,
            reqwest::Method::POST,
            &format!("/api/v1/runs/{run_id}/control"),
            ADMIN_TOKEN,
            json!({
                "action": "approve",
                "approval_id": "apr_0000000000000000",
                "allow": true,
                "idempotency_key": "forged-apr"
            }),
        )
        .await;
        assert_eq!(forged_status, 404);
        assert_eq!(effects.load(Ordering::SeqCst), 0);

        // Persist the decision without continuing the paused run.
        let approve_cmd = json!({
            "action": "approve",
            "approval_id": apr_id_before,
            "allow": true,
            "continue_run": false,
            "scope": "once",
            "idempotency_key": "approve-commit-replay-key"
        });
        // The recovery view no longer lists a pending approval after the decision commits.
        // Keep the submitting socket unread until the daemon dies.
        use tokio::io::AsyncWriteExt;
        let mut unread = tokio::net::TcpStream::connect(daemon2.url.trim_start_matches("http://"))
            .await
            .unwrap();
        let body = approve_cmd.to_string();
        let request = format!(
            "POST /api/v1/runs/{run_id}/control HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {ADMIN_TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        unread.write_all(request.as_bytes()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let recovery = get_recovery(&http, &daemon2.url, run_id).await;
                if recovery["approvals"].as_array().unwrap().is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("approval decision must be durably visible before killing the server");
        assert_eq!(effects.load(Ordering::SeqCst), 0);
        let pid2 = daemon2.sigkill().await;
        drop(unread);
        let daemon3 = NofyDaemonGuard::start(&ws, &[]).await;
        assert_ne!(pid2, daemon3.pid);

        let second_resp = post_ok(
            &http,
            &daemon3.url,
            &format!("/api/v1/runs/{run_id}/control"),
            approve_cmd.clone(),
        )
        .await;
        assert_eq!(second_resp["action"], "approve", "{second_resp}");

        assert_eq!(
            second_resp,
            json!({"action":"approve", "run_id":run_id, "approval_id":apr_id_before,
            "allow": true, "scope":"once", "continue_run":false})
        );
        post_ok(
            &http,
            &daemon3.url,
            &format!("/api/v1/runs/{run_id}/control"),
            json!({"action":"resume","idempotency_key":"resume-approved"}),
        )
        .await;

        // Conflicting decision on the same apr_* returns 409 Conflict.
        let (conflict_status, _) = api_request(
            &http,
            &daemon3.url,
            reqwest::Method::POST,
            &format!("/api/v1/runs/{run_id}/control"),
            ADMIN_TOKEN,
            json!({
                "action": "approve",
                "approval_id": apr_id_before,
                "allow": false,
                "continue_run": true,
                "scope": "once",
                "idempotency_key": "approve-commit-conflict"
            }),
        )
        .await;
        assert_eq!(conflict_status, 409);

        let completed = wait_run_settled_status(
            &http,
            &daemon3.url,
            run_id,
            "completed",
            Duration::from_secs(20),
        )
        .await;
        assert_eq!(completed["status"], "completed", "{completed}");
        assert_eq!(
            effects.load(Ordering::SeqCst),
            1,
            "replayed approve must execute non-idempotent side effect strictly once"
        );

        let rec_done = get_recovery(&http, &daemon3.url, run_id).await;
        assert!(
            rec_done["approvals"]
                .as_array()
                .expect("done approvals")
                .is_empty(),
            "{rec_done}"
        );

        // Post-completion idempotent replay still returns 200 and never re-executes the effect.
        let third_resp = post_ok(
            &http,
            &daemon3.url,
            &format!("/api/v1/runs/{run_id}/control"),
            approve_cmd,
        )
        .await;
        assert_eq!(third_resp, second_resp);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(effects.load(Ordering::SeqCst), 1);

        drop(daemon3);
        drop(effect_server);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigkill_nofyd_mid_model_call_surfaces_model_reconciliation_with_zero_budget_drift() {
    check_model_reconciliation(false, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigkill_model_live_lease_reconciles_usage_below_reserved() {
    check_model_reconciliation(true, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigkill_model_live_lease_records_and_blocks_usage_above_reserved() {
    check_model_reconciliation(true, true).await;
}

async fn check_model_reconciliation(immediate_restart: bool, exceeds_reservation: bool) {
    #[cfg(not(unix))]
    {
        return;
    }

    #[cfg(unix)]
    {
        let model_calls = Arc::new(AtomicUsize::new(0));
        let model_received = Arc::new(Notify::new());
        let release_model = CancellationToken::new();

        let mock_calls = model_calls.clone();
        let mock_notify = model_received.clone();
        let mock_release = release_model.clone();
        let model_server = start_mock_server(Router::new().route(
            "/v1/chat/completions",
            route_post(move || {
                let mock_calls = mock_calls.clone();
                let mock_notify = mock_notify.clone();
                let mock_release = mock_release.clone();
                async move {
                    mock_calls.fetch_add(1, Ordering::SeqCst);
                    mock_notify.notify_one();
                    mock_release.cancelled().await;
                    axum::response::sse::Sse::new(stream::iter(
                        nofy_test_support::sse::chat_completion_events_exact(
                            "should-never-be-seen",
                            "test-model",
                        )
                        .into_iter()
                        .map(Ok::<_, Infallible>),
                    ))
                }
            }),
        ))
        .await;

        let ws = TestWorkspace::new();
        let http = reqwest::Client::new();
        let model_env = [("NOFY_SECRET_MODEL_TOKEN", MODEL_SECRET)];

        let daemon1 = NofyDaemonGuard::start(&ws, &model_env).await;

        // Build a self-contained non-Omni agent deployment with shared budget governance.
        let example_envelope: Value =
            serde_json::from_str(include_str!("../../nofy-agent-host/examples/system.json"))
                .expect("parse example system.json");
        let mut system_doc = example_envelope["system"].clone();
        system_doc["name"] = json!("sigkill-model-reconcile");
        system_doc["modules"][0]["config"]["base_url"] = json!(format!("{}/v1/", model_server.url));
        system_doc["modules"][0]["config"]["models"] = json!(["test-model"]);
        system_doc["modules"][0]["config"]["allow_insecure_http"] = json!(true);
        system_doc["modules"][0]["config"]["allow_private_networks"] = json!(true);
        system_doc["modules"][0]["config"]["endpoint_limits"] = json!({
            "test-model": {
                "max_input_tokens": 64,
                "max_output_tokens": 32
            }
        });
        system_doc["modules"][1]["config"]["model"] = json!("test-model");
        system_doc["required_governance"] = json!([module_ref("quota")]);
        system_doc["modules"]
            .as_array_mut()
            .expect("modules array")
            .extend([
                json!({
                    "reference": module_ref("ledger"),
                    "factory": "resource.budget",
                    "config": {}
                }),
                json!({
                    "reference": module_ref("quota"),
                    "factory": "governance.budget",
                    "config": {
                        "limits": {
                            "max_model_calls": 2,
                            "max_input_tokens": 256,
                            "max_output_tokens": 128
                        }
                    },
                    "dependencies": {
                        "budget": module_ref("ledger")
                    }
                }),
            ]);
        system_doc["programs"] = json!({
            "execute": {
                "kind": "agent",
                "definition": {
                    "name": "reconcile-model-agent",
                    "model": module_ref("model"),
                    "prompt": module_ref("prompt"),
                    "settings": {
                        "model": {
                            "max_output_tokens": 16
                        }
                    }
                }
            }
        });

        let release = deploy_document(&http, &daemon1.url, system_doc).await;
        let run_id = "sigkill-model-run";
        let submitted_at = std::time::Instant::now();
        post_ok(
            &http,
            &daemon1.url,
            "/api/v1/runs",
            json!({
                "run_id": run_id,
                "thread_id": "sigkill-model-thread",
                "system": "sigkill-model-reconcile",
                "release": release,
                "program": "execute",
                "text": "produce a reconciled answer",
                "attachments": []
            }),
        )
        .await;

        // Wait until the OpenAI-compatible mock model endpoint has received the request and hung.
        tokio::time::timeout(Duration::from_secs(15), async {
            while model_calls.load(Ordering::SeqCst) == 0 {
                model_received.notified().await;
            }
        })
        .await
        .expect("timed out waiting for POST /v1/chat/completions");
        assert_eq!(model_calls.load(Ordering::SeqCst), 1);

        // Restart the same state directory on either side of the original lease deadline.
        let pid1 = daemon1.sigkill().await;
        assert_eq!(model_calls.load(Ordering::SeqCst), 1);

        if !immediate_restart {
            tokio::time::sleep(LEASE_TTL + Duration::from_millis(1_500)).await;
        }
        let daemon2 = NofyDaemonGuard::start(&ws, &model_env).await;
        if immediate_restart {
            assert!(
                submitted_at.elapsed() < LEASE_TTL,
                "model server must be online before the old lease can expire"
            );
        }
        assert_ne!(daemon2.pid, pid1, "restarted nofyd must have a fresh PID");

        let paused = wait_run_settled_status(
            &http,
            &daemon2.url,
            run_id,
            "paused",
            Duration::from_secs(75),
        )
        .await;
        assert_eq!(paused["status"], "paused", "{paused}");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            model_calls.load(Ordering::SeqCst),
            1,
            "cold-restarted nofyd must never replay an in-flight model call"
        );

        let rec = get_recovery(&http, &daemon2.url, run_id).await;
        let models = rec["reconciliation"]["models"]
            .as_array()
            .expect("reconciliation.models array");
        assert_eq!(
            models.len(),
            1,
            "expected exactly one uncertain model reconciliation target: {rec}"
        );
        let target = &models[0];
        let reserved_in = target["reserved"]["input_tokens"]
            .as_u64()
            .expect("reserved input_tokens");
        let reserved_out = target["reserved"]["output_tokens"]
            .as_u64()
            .expect("reserved output_tokens");
        assert!(
            reserved_in > 0 && reserved_out > 0,
            "metered model call must hold positive token reservations: {target}"
        );

        let (reported_in, reported_out) = if immediate_restart {
            (
                reserved_in - 1,
                if exceeds_reservation {
                    reserved_out + 1
                } else {
                    reserved_out - 1
                },
            )
        } else {
            (reserved_in, reserved_out)
        };
        let response = nofy_agent_runtime::ModelResponse {
            output: "reconciled-model-output".into(),
            input_tokens: reported_in,
            output_tokens: reported_out,
            tool_calls: vec![],
            ..Default::default()
        };
        let valid_command = json!({
            "action": "reconcile",
            "reconcile_kind": "model",
            "idempotency_key": "reconcile-model-ok",
            "receipt": {
                "ticket": target["ticket"],
                "result": {
                    "kind": "completed",
                    "response": response
                }
            }
        });

        // Forged model receipts must be rejected (4xx for wrong kind, action error for tampered fingerprint).
        let (wrong_kind_status, _) = api_request(
            &http,
            &daemon2.url,
            reqwest::Method::POST,
            &format!("/api/v1/runs/{run_id}/control"),
            ADMIN_TOKEN,
            json!({
                "action": "reconcile",
                "reconcile_kind": "root_tool",
                "idempotency_key": "forged-model-as-root-tool",
                "receipt": valid_command["receipt"]
            }),
        )
        .await;
        assert!(
            (400..500).contains(&wrong_kind_status),
            "wrong reconcile_kind for model receipt must return 4xx, got {wrong_kind_status}"
        );

        let mut forged_fp = valid_command.clone();
        forged_fp["idempotency_key"] = json!("forged-model-fingerprint");
        forged_fp["receipt"]["ticket"]["request"]["request_fingerprint"] = json!("0".repeat(64));
        post_ok(
            &http,
            &daemon2.url,
            &format!("/api/v1/runs/{run_id}/control"),
            forged_fp,
        )
        .await;
        let forged_fp_res = wait_action_settled(
            &http,
            &daemon2.url,
            run_id,
            "forged-model-fingerprint",
            Duration::from_secs(15),
        )
        .await;
        assert!(
            forged_fp_res["error"].is_string(),
            "tampered request_fingerprint must be rejected: {forged_fp_res}"
        );
        assert_eq!(model_calls.load(Ordering::SeqCst), 1);

        // Submit valid `reconcile_kind: "model"` receipt and confirm completion.
        post_ok(
            &http,
            &daemon2.url,
            &format!("/api/v1/runs/{run_id}/control"),
            valid_command.clone(),
        )
        .await;
        let settled = wait_action_settled(
            &http,
            &daemon2.url,
            run_id,
            "reconcile-model-ok",
            Duration::from_secs(20),
        )
        .await;
        assert!(
            settled["error"].is_null(),
            "valid model reconciliation failed: {settled}"
        );

        let terminal = if exceeds_reservation {
            "budget_exceeded"
        } else {
            "completed"
        };
        let completed = wait_run_settled_status(
            &http,
            &daemon2.url,
            run_id,
            terminal,
            Duration::from_secs(20),
        )
        .await;
        assert_eq!(completed["status"], terminal, "{completed}");
        if !exceeds_reservation {
            assert_eq!(
                completed["outcome"]["output"], "reconciled-model-output",
                "{completed}"
            );
        }
        assert_eq!(model_calls.load(Ordering::SeqCst), 1);

        let rec_after = get_recovery(&http, &daemon2.url, run_id).await;
        assert!(
            rec_after["reconciliation"]["models"]
                .as_array()
                .expect("models after completion")
                .is_empty(),
            "{rec_after}"
        );

        // Idempotent replay of the valid model reconciliation returns identical settled record.
        let replay = post_ok(
            &http,
            &daemon2.url,
            &format!("/api/v1/runs/{run_id}/control"),
            valid_command,
        )
        .await;
        assert_eq!(replay["record"], settled, "{replay}");
        assert_eq!(model_calls.load(Ordering::SeqCst), 1);

        // Verify shared budget ledger + runtime model_usage events have budget_accounting_error == 0.
        let budgets_page = post_ok(
            &http,
            &daemon2.url,
            "/api/v1/resources/inspect",
            json!({ "kind": "budgets" }),
        )
        .await;
        let ledger = budgets_page["ledgers"]
            .as_array()
            .expect("ledgers array")
            .iter()
            .find(|entry| entry["spec"]["scope"]["root_run_id"].as_str() == Some(run_id))
            .unwrap_or_else(|| panic!("missing budget ledger for `{run_id}`: {budgets_page}"));

        assert_eq!(ledger["used"]["model_calls"].as_u64(), Some(1), "{ledger}");
        let operations = post_ok(
            &http,
            &daemon2.url,
            "/api/v1/resources/inspect",
            json!({"kind":"budgets","action":"operations","params":ledger["spec"]["scope"],"limit":1}),
        ).await;
        assert_eq!(operations["summary"], *ledger);
        let receipt = &operations["operations"][0];
        assert_eq!(receipt["outcome"], "completed", "{operations}");
        assert_eq!(receipt["settlement_denied"], exceeds_reservation);
        assert_eq!(
            receipt["recovery_usage"],
            json!([reported_in, reported_out]),
            "{operations}"
        );
        assert_eq!(receipt["response_input"], reported_in);
        assert_eq!(receipt["response_output"], reported_out);
        assert!(operations["next"].is_null());
        assert!(!operations.to_string().contains("reconciled-model-output"));
        assert_eq!(ledger["active_operations"].as_u64(), Some(0), "{ledger}");
        assert_eq!(ledger["active_children"].as_u64(), Some(0), "{ledger}");
        let reserved = &ledger["reserved"];
        let residual_reserved: u64 = [
            "steps",
            "model_calls",
            "tool_calls",
            "child_calls",
            "input_tokens",
            "output_tokens",
        ]
        .iter()
        .map(|key| {
            reserved[*key]
                .as_u64()
                .expect("required reserved budget dimension")
        })
        .sum();
        assert_eq!(
            residual_reserved, 0,
            "all budget reservations must settle to zero after reconciliation: {ledger}"
        );

        let ledger_in = ledger["used"]["input_tokens"]
            .as_u64()
            .expect("ledger used.input_tokens");
        let ledger_out = ledger["used"]["output_tokens"]
            .as_u64()
            .expect("ledger used.output_tokens");

        let events = collect_run_events(&http, &daemon2.url, run_id).await;
        let mut event_in = 0u64;
        let mut event_out = 0u64;
        let mut usage_events = 0usize;
        for env in &events {
            if env["event"]["type"].as_str() == Some("model_usage") {
                usage_events += 1;
                event_in += env["event"]["input_tokens"]
                    .as_u64()
                    .expect("event input_tokens");
                event_out += env["event"]["output_tokens"]
                    .as_u64()
                    .expect("event output_tokens");
            }
        }
        if exceeds_reservation {
            assert_eq!(
                ledger["blocked"]["reason"], "actual_usage_exceeded_reservation",
                "{ledger}"
            );
            assert_eq!(completed["outcome"]["kind"], "budget_exceeded");
            assert_eq!(
                usage_events, 0,
                "blocked response must not be delivered: {events:?}"
            );
        } else {
            assert_eq!(usage_events, 1, "expected 1 model_usage event: {events:?}");
            assert_eq!((event_in, event_out), (reported_in, reported_out));
            assert!(ledger["blocked"].is_null());
        }

        let budget_accounting_error =
            ledger_in.abs_diff(reported_in) + ledger_out.abs_diff(reported_out) + residual_reserved;
        assert_eq!(
            budget_accounting_error, 0,
            "expected zero budget drift after model reconciliation: ledger={ledger}, events=({event_in}, {event_out})"
        );

        release_model.cancel();
        drop(daemon2);
        drop(model_server);
    }
}
