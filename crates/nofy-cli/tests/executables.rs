//! Offline CLI contract export, executable-declaration, profile login/logout,
//! and SSE streaming tests running the real `nofy` binary (no `nofy-sandbox` needed).

use nofy_agent_project::{
    EXECUTABLE_DECLARATION, File, Source, repository::load_package_directory, write_directory,
};
use serde_json::{Value, json};
use std::{
    path::Path,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
};

const TOKEN: &str = "executables-test-token-0000000000000000000001";
const OFFLINE: &str = "http://127.0.0.1:1";

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

fn nofy(endpoint: &str, toolset: &str, args: &[&str]) -> Run {
    let config = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(config.path(), "[profiles.local]\n").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_nofy"))
        .env("NOFY_TOKEN_FOR_TEST", TOKEN)
        .env_remove("NOFY_CONFIG")
        .env_remove("NOFY_PROFILE")
        .args([
            "--endpoint",
            endpoint,
            "--config",
            config.path().to_str().unwrap(),
            "--token-env",
            "NOFY_TOKEN_FOR_TEST",
            "--format",
            "json",
            "--toolset",
            toolset,
        ])
        .args(args)
        .output()
        .unwrap();
    Run {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn ok(endpoint: &str, toolset: &str, args: &[&str]) -> Run {
    let run = nofy(endpoint, toolset, args);
    assert_eq!(
        run.code, 0,
        "stdout: {}\nstderr: {}",
        run.stdout, run.stderr
    );
    run
}

/// A local project directory with one `#!` script and one text file, undeclared.
fn sample_project(root: &Path) -> String {
    let mut source = Source::empty("coder", "coder").unwrap();
    source.files.insert(
        "scripts/run.sh".into(),
        File::bytes(b"#!/bin/sh\necho run\n", false),
    );
    source
        .files
        .insert("scripts/note.txt".into(), File::text("note\n"));
    source.refresh_manifest().unwrap();
    let path = root.join("project");
    write_directory(&path, &source, None).unwrap();
    set_mode(&path.join("scripts/run.sh"), 0o755);
    path.to_str().unwrap().to_owned()
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(not(unix))]
fn set_mode(_: &Path, _: u32) {}

#[test]
fn contract_export_runs_offline_and_meets_counts_and_mcp_budgets() {
    let output = Command::new(env!("CARGO_BIN_EXE_nofy"))
        .env_remove("NOFY_CONFIG")
        .env_remove("NOFY_ACCESS_TOKEN")
        .args(["contract", "export"])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(doc["protocol"], "nofy.kernel");
    assert_eq!(doc["contract_revision"], "1.0");
    assert_eq!(doc["counts"]["sdk_operations"], 43);
    assert_eq!(doc["counts"]["mcp_tools"], 41);
    assert_eq!(doc["counts"]["sse_streams"], 2);
    assert_eq!(doc["counts"]["error_codes"], 22);
    assert_eq!(doc["sse_streams"].as_array().unwrap().len(), 2);

    let metrics = &doc["mcp_metrics"];
    assert!(metrics["run"]["tools"].as_u64().unwrap() <= 15);
    assert!(metrics["run"]["bytes"].as_u64().unwrap() <= 16 * 1024);
    assert!(metrics["build"]["tools"].as_u64().unwrap() <= 20);
    assert!(metrics["build"]["bytes"].as_u64().unwrap() <= 24 * 1024);
    assert!(metrics["full"]["tools"].as_u64().unwrap() <= 42);
    assert!(metrics["full"]["bytes"].as_u64().unwrap() <= 48 * 1024);
    assert!(metrics["eval"]["tools"].as_u64().unwrap() > 0);
    assert!(metrics["ops"]["tools"].as_u64().unwrap() > 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn executable_flag_declares_complete_set_independently_of_host_modes() {
    let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
    let log = captured.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let app = axum::Router::new().route(
            "/api/v1/projects",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let log = log.clone();
                async move {
                    log.lock().unwrap().push(body.clone());
                    axum::Json(json!({
                        "project_id": body["project_id"],
                        "revision": "0",
                        "source_digest": "abc",
                    }))
                }
            }),
        );
        axum::serve(listener, app).await.unwrap();
    });

    let dir = tempfile::tempdir().unwrap();
    let project = sample_project(dir.path());
    for (run_mode, note_mode) in [(0o755, 0o644), (0o600, 0o777)] {
        set_mode(&Path::new(&project).join("scripts/run.sh"), run_mode);
        set_mode(&Path::new(&project).join("scripts/note.txt"), note_mode);
        let run = ok(
            &url,
            "build",
            &[
                "project",
                "create",
                "demo",
                "--directory",
                &project,
                "--executable",
                "scripts/run.sh",
            ],
        );
        assert!(run.stderr.is_empty(), "{}", run.stderr);
    }

    let seen = captured.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0]["source"], seen[1]["source"]);
    let source: Source = serde_json::from_value(seen[0]["source"].clone()).unwrap();
    assert_eq!(source.executable_files(), ["scripts/run.sh"]);
    assert!(source.files.contains_key(EXECUTABLE_DECLARATION));
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_executable_flag_nothing_is_executable_and_no_executable_writes_empty_manifest() {
    let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
    let log = captured.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let app = axum::Router::new().route(
            "/api/v1/projects",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let log = log.clone();
                async move {
                    log.lock().unwrap().push(body.clone());
                    axum::Json(json!({"project_id": body["project_id"], "revision": "0"}))
                }
            }),
        );
        axum::serve(listener, app).await.unwrap();
    });

    let dir = tempfile::tempdir().unwrap();
    let project = sample_project(dir.path());

    let plain = ok(
        &url,
        "build",
        &["project", "create", "plain", "--directory", &project],
    );
    assert!(
        plain.stderr.contains(EXECUTABLE_DECLARATION) && plain.stderr.contains("scripts/run.sh"),
        "expected note in stderr: {}",
        plain.stderr
    );

    let none = ok(
        &url,
        "build",
        &[
            "project",
            "create",
            "none",
            "--directory",
            &project,
            "--no-executable",
        ],
    );
    assert!(none.stderr.is_empty(), "{}", none.stderr);

    let seen = captured.lock().unwrap();
    let s0: Source = serde_json::from_value(seen[0]["source"].clone()).unwrap();
    assert!(!s0.files.contains_key(EXECUTABLE_DECLARATION));
    assert!(s0.executable_files().is_empty());

    let s1: Source = serde_json::from_value(seen[1]["source"].clone()).unwrap();
    assert!(s1.files.contains_key(EXECUTABLE_DECLARATION));
    assert!(s1.executable_files().is_empty());
    server.abort();
}

#[test]
fn invalid_or_dangling_executable_flags_and_package_init_offline_work_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let project = sample_project(dir.path());

    for (args, expect) in [
        (
            vec!["project", "list", "--executable", "scripts/run.sh"],
            "--directory",
        ),
        (
            vec![
                "project",
                "create",
                "bad",
                "--directory",
                &project,
                "--executable",
                "scripts/missing.sh",
            ],
            "scripts/missing.sh",
        ),
    ] {
        let run = nofy(OFFLINE, "build", &args);
        assert_ne!(run.code, 0, "{args:?}");
        assert!(run.stdout.contains(expect), "{args:?}: {}", run.stdout);
    }

    let conflict = nofy(
        OFFLINE,
        "build",
        &[
            "project",
            "create",
            "bad",
            "--directory",
            &project,
            "--executable",
            "scripts/run.sh",
            "--no-executable",
        ],
    );
    assert_ne!(conflict.code, 0);

    // Offline `package init --directory` writes a publishable starter package.
    let pkg_dir = dir.path().join("starter-pkg");
    let init = ok(
        OFFLINE,
        "run,build",
        &[
            "package",
            "init",
            "starter-tool",
            "--offline",
            "--directory",
            pkg_dir.to_str().unwrap(),
        ],
    );
    let parsed: Value = serde_json::from_str(&init.stdout).unwrap();
    assert_eq!(parsed["status"], "ok");
    assert_eq!(parsed["data"]["package"]["name"], "starter-tool");
    let loaded = load_package_directory(&pkg_dir).unwrap();
    assert!(loaded.files.contains_key("module.json"));
    assert!(loaded.files.contains_key("source-files.json"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn login_status_logout_and_sse_stream_commands_work_end_to_end() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let app = axum::Router::new()
            .route(
                "/api/v1/protocol",
                axum::routing::get(|headers: axum::http::HeaderMap| async move {
                    let auth = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok());
                    if auth != Some(&format!("Bearer {TOKEN}")) {
                        return (
                            axum::http::StatusCode::UNAUTHORIZED,
                            axum::Json(json!({"error":{"code":"unauthorized","message":"authentication required"}})),
                        );
                    }
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(json!({
                            "protocol": "nofy.kernel",
                            "contract_revision": "1.0",
                            "scopes": ["read", "execute"],
                        })),
                    )
                }),
            )
            .route(
                "/api/v1/runs/{id}/stream",
                axum::routing::get(|| async {
                    (
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        "id: 7\nevent: runtime\ndata: {\"cursor\":\"7\",\"kind\":\"completed\"}\n\n",
                    )
                }),
            );
        axum::serve(listener, app).await.unwrap();
    });

    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("nofy").join("config.toml");

    // 1. Login storing private token via stdin and verifying against GET /api/v1/protocol.
    #[allow(clippy::disallowed_methods)] // Reaped immediately by `wait_with_output()` below.
    let mut child = Command::new(env!("CARGO_BIN_EXE_nofy"))
        .env_remove("NOFY_ACCESS_TOKEN")
        .args([
            "--config",
            cfg.to_str().unwrap(),
            "--profile",
            "dev",
            "--endpoint",
            &url,
            "login",
            "--token-stdin",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(format!("{TOKEN}\n").as_bytes())
            .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let login_env: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(login_env["data"]["verified"], true);
    assert_eq!(login_env["data"]["protocol"], "nofy.kernel");

    // 2. Status reuses saved profile + private token without env var.
    let status_out = Command::new(env!("CARGO_BIN_EXE_nofy"))
        .env_remove("NOFY_ACCESS_TOKEN")
        .args([
            "--config",
            cfg.to_str().unwrap(),
            "--profile",
            "dev",
            "status",
        ])
        .output()
        .unwrap();
    assert_eq!(status_out.status.code(), Some(0));
    let status_env: Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(status_env["data"]["connected"], true);

    // 3. Live SSE stream command emits decoded JSON frame.
    let stream_out = Command::new(env!("CARGO_BIN_EXE_nofy"))
        .env_remove("NOFY_ACCESS_TOKEN")
        .args([
            "--config",
            cfg.to_str().unwrap(),
            "--profile",
            "dev",
            "stream",
            "run",
            "r-1",
        ])
        .output()
        .unwrap();
    assert_eq!(stream_out.status.code(), Some(0));
    let frame: Value = serde_json::from_slice(&stream_out.stdout).unwrap();
    assert_eq!(frame["id"], "7");
    assert_eq!(frame["event"], "runtime");
    assert_eq!(frame["data"]["kind"], "completed");

    // 4. Logout removes profile and managed token file.
    let logout_out = Command::new(env!("CARGO_BIN_EXE_nofy"))
        .env_remove("NOFY_ACCESS_TOKEN")
        .args([
            "--config",
            cfg.to_str().unwrap(),
            "--profile",
            "dev",
            "logout",
        ])
        .output()
        .unwrap();
    assert_eq!(logout_out.status.code(), Some(0));
    let logout_env: Value = serde_json::from_slice(&logout_out.stdout).unwrap();
    assert_eq!(logout_env["data"]["removed"], true);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observer_stream_error_exits_nonzero_with_last_cursor() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let app = axum::Router::new().route("/api/v1/runs/{id}/stream", axum::routing::get(|| async {
            ([(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                "id: 7\nevent: runtime\ndata: {\"cursor\":\"7\"}\n\nevent: error\ndata: {\"error\":{\"code\":\"unavailable\",\"message\":\"history unavailable\"}}\n\n")
        }));
        axum::serve(listener, app).await.unwrap();
    });
    let run = tokio::task::spawn_blocking(move || nofy(&url, "run", &["stream", "run", "test"]))
        .await
        .unwrap();
    assert_eq!(run.code, 6, "{}", run.stdout);
    let frames: Vec<Value> = run
        .stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0]["id"], "7");
    assert_eq!(frames[1]["error"]["code"], "unavailable");
    assert_eq!(frames[1]["error"]["details"]["last_cursor"], "7");
    server.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_cli_write_returns_the_key_actually_received_by_host() {
    let seen = Arc::new(Mutex::new(None::<Value>));
    let log = seen.clone();
    let received = Arc::new(tokio::sync::Notify::new());
    let notify = received.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let app = axum::Router::new().route(
            "/api/v1/runs",
            axum::routing::post(move |axum::Json(input): axum::Json<Value>| {
                let log = log.clone();
                let notify = notify.clone();
                async move {
                    *log.lock().unwrap() = Some(input);
                    notify.notify_one();
                    tokio::time::sleep(std::time::Duration::from_secs(20)).await;
                    axum::Json(json!({"run_id":"fixture"}))
                }
            }),
        );
        axum::serve(listener, app).await.unwrap();
    });
    let cfg = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(cfg.path(), "[profiles.local]\n").unwrap();
    #[allow(clippy::disallowed_methods)] // Reaped by wait_with_output (including error path).
    let mut child = Command::new(env!("CARGO_BIN_EXE_nofy"))
        .args([
            "--config",
            cfg.path().to_str().unwrap(),
            "--endpoint",
            &url,
            "run",
            "start",
            "--system",
            "coder",
            "--program",
            "main",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if tokio::time::timeout(std::time::Duration::from_secs(5), received.notified())
        .await
        .is_err()
    {
        let _ = child.kill();
        let result = child.wait_with_output().unwrap();
        panic!(
            "host did not receive the request: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    let status = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let output = tokio::task::spawn_blocking(move || child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output.status.code(), Some(130));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["status"], "unconfirmed");
    assert_eq!(value["error"]["code"], "result_unconfirmed");
    let original = seen.lock().unwrap().clone().unwrap();
    assert_eq!(
        value["refs"]["idempotency_key"],
        original["idempotency_key"]
    );
    assert!(original["idempotency_key"].is_string());
    server.abort();
}
