//! Full end-to-end `nofy.kernel` integration tests driving a real `KernelHost`
//! (`nofy_server::ServerBuilder`) through `nofy-agent-client`, `nofy` CLI, and
//! `nofy mcp` (stdio + Streamable HTTP).

use nofy_agent_client::{
    CONTRACT_REVISION, Engine, EnvelopeExt, KERNEL_PROTOCOL, KernelClient, ToolsetMask,
    envelope_schema,
};
use nofy_agent_host::{
    KernelHost,
    auth::{Authorizer, Scope},
    native,
};
use nofy_agent_project::Source;
use nofy_agent_runtime::credentials::EnvironmentCredentials;
use rmcp::{
    ServiceExt,
    model::*,
    transport::{
        StreamableHttpClientTransport, TokioChildProcess,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, BufReader};

const ADMIN: &str = "development-test-admin-000000000000000000000001";
const READ: &str = "development-test-reader-00000000000000000000001";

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
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    Serving { url, task }
}

fn presets() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../presets")
        .canonicalize()
        .unwrap()
}

async fn host(path: &Path) -> KernelHost {
    let credentials = Arc::new(
        EnvironmentCredentials::new("development-test", "NOFY_DEVELOPMENT_TEST_SECRET_").unwrap(),
    );
    let auth = Authorizer::new(vec![
        (
            ADMIN.into(),
            [
                Scope::Read,
                Scope::Edit,
                Scope::Publish,
                Scope::Execute,
                Scope::Resources,
            ]
            .into(),
        ),
        (READ.into(), [Scope::Read].into()),
    ])
    .unwrap();
    let binary = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join(format!("nofy-proc-daemon{}", std::env::consts::EXE_SUFFIX));
    assert!(
        binary.is_file(),
        "these tests run the real sandbox daemon at {}; build it first with `cargo build -p nofy-sandbox`",
        binary.display()
    );
    #[cfg(unix)]
    if path.exists() {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    nofy_server::ServerBuilder::new(path, auth)
        .with_registry(native::registry(credentials).unwrap())
        .with_templates(presets())
        .with_loader_helper(binary)
        .with_session_titles(false)
        .build()
        .await
        .unwrap()
}

fn engine(url: &str, token: &str, mask: ToolsetMask) -> Engine {
    Engine::new(KernelClient::new(url, Some(token.into()), Duration::from_secs(10)).unwrap())
        .with_toolset(mask)
}

async fn cli_with_toolset(url: &str, args: &[&str], toolset: Option<&str>) -> (i32, Value) {
    let config = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(config.path(), "[profiles.local]\n").unwrap();
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_nofy"));
    cmd.env("NOFY_ACCESS_TOKEN", ADMIN)
        .env_remove("NOFY_CONFIG")
        .env_remove("NOFY_PROFILE")
        .env_remove("NOFY_TOOLSET")
        .args([
            "--endpoint",
            url,
            "--config",
            config.path().to_str().unwrap(),
            "--token-env",
            "NOFY_ACCESS_TOKEN",
            "--format",
            "json",
        ]);
    if let Some(mask) = toolset {
        cmd.args(["--toolset", mask]);
    }
    let output = cmd.args(args).output().await.unwrap();
    let value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        panic!(
            "invalid stdout: {} stderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (output.status.code().unwrap_or(-1), value)
}

async fn cli_ok(url: &str, toolset: &str, args: &[&str]) -> Value {
    let (code, value) = cli_with_toolset(url, args, Some(toolset)).await;
    assert_eq!(code, 0, "{value}");
    value
}

fn client_info() -> ClientConfig {
    ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("nofy-acceptance", "1"),
    )
    .with_protocol_version(ProtocolVersion::V_2025_11_25)
}

async fn connect_stdio_mcp(
    url: &str,
    config_path: &Path,
    toolset: Option<&str>,
) -> rmcp::service::RunningService<rmcp::RoleClient, ClientConfig> {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_nofy"));
    command
        .env("NOFY_ACCESS_TOKEN", ADMIN)
        .env_remove("NOFY_CONFIG")
        .env_remove("NOFY_PROFILE")
        .env_remove("NOFY_TOOLSET")
        .args([
            "mcp",
            "--config",
            config_path.to_str().unwrap(),
            "--endpoint",
            url,
            "--token-env",
            "NOFY_ACCESS_TOKEN",
        ]);
    if let Some(mask) = toolset {
        command.args(["--toolset", mask]);
    }
    client_info()
        .serve(TokioChildProcess::new(command).unwrap())
        .await
        .unwrap()
}

async fn mcp_call(peer: &rmcp::Peer<rmcp::RoleClient>, tool: &str, args: Value) -> Value {
    let result = peer
        .call_tool(
            CallToolRequestParams::new(tool.to_owned())
                .with_arguments(args.as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    let value = result.structured_content.unwrap();
    assert_ne!(result.is_error, Some(true), "{value}");
    value
}

fn mcp_tool_names(operations: &Value) -> BTreeSet<String> {
    operations
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|op| op["mcp_tool"].as_str().map(str::to_owned))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn toolset_masks_agree_across_sdk_cli_and_mcp_with_envelope_resource_and_byte_budgets() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("client.toml");
    std::fs::write(&cfg, "[profiles.local]\n").unwrap();
    let kernel = host(dir.path()).await;
    let server = serve(kernel.router()).await;

    for (raw_opt, expected_mask, expected_tools, max_bytes) in [
        (None, ToolsetMask::RUN, 13usize, 16 * 1024usize),
        (Some("build"), ToolsetMask::BUILD, 18usize, 24 * 1024usize),
        (Some("eval"), ToolsetMask::EVAL, 7usize, 16 * 1024usize),
        (Some("ops"), ToolsetMask::OPS, 9usize, 16 * 1024usize),
        (Some("full"), ToolsetMask::FULL, 41usize, 48 * 1024usize),
    ] {
        let client = connect_stdio_mcp(&server.url, &cfg, raw_opt).await;
        let listed = client.list_all_tools().await.unwrap();
        assert_eq!(listed.len(), expected_tools, "{expected_mask}");
        let list_bytes = serde_json::to_vec(&ListToolsResult::with_all_items(listed.clone()))
            .unwrap()
            .len();
        assert!(
            list_bytes <= max_bytes,
            "{expected_mask}: {list_bytes} bytes exceeded {max_bytes}"
        );
        for tool in &listed {
            assert!(tool.output_schema.is_none(), "{}", tool.name);
            assert_ne!(tool.name.as_ref(), "nofy_credential_put");
            assert_ne!(tool.name.as_ref(), "nofy_credential_delete");
        }

        let listed_names: BTreeSet<String> =
            listed.iter().map(|tool| tool.name.to_string()).collect();

        let described = mcp_call(&client, "nofy_describe", json!({"include_details": true})).await;
        assert_eq!(described["protocol"], KERNEL_PROTOCOL);
        assert_eq!(described["data"]["contract_revision"], CONTRACT_REVISION);
        assert_eq!(described["data"]["toolset"], expected_mask.canonical_name());
        assert_eq!(
            mcp_tool_names(&described["data"]["operations"]),
            listed_names
        );

        let sdk = engine(&server.url, ADMIN, expected_mask);
        let sdk_desc = sdk.execute("describe", json!({})).await;
        assert!(!sdk_desc.is_error(), "{sdk_desc:?}");
        assert_eq!(mcp_tool_names(&sdk_desc.data["operations"]), listed_names);

        let (code, cli_desc) = cli_with_toolset(&server.url, &["describe"], raw_opt).await;
        assert_eq!(code, 0, "{cli_desc}");
        assert_eq!(
            mcp_tool_names(&cli_desc["data"]["operations"]),
            listed_names
        );

        // Verify unified envelope schema resource is readable once via MCP resource.
        let envelope_res = client
            .read_resource(ReadResourceRequestParams::new("nofy://schemas/envelope"))
            .await
            .unwrap();
        let ResourceContents::TextResourceContents { text, .. } = &envelope_res.contents[0] else {
            panic!("expected text envelope schema resource");
        };
        let parsed_schema: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed_schema, envelope_schema());

        if expected_mask == ToolsetMask::RUN {
            assert!(
                client
                    .call_tool(CallToolRequestParams::new("nofy_project_patch"))
                    .await
                    .is_err(),
                "hidden tool must be rejected"
            );
            let denied = sdk
                .execute("schema", json!({"operation": "project.patch"}))
                .await;
            assert_eq!(denied.error_code(), Some("unsupported_operation"));
            let (exit, cli_denied) =
                cli_with_toolset(&server.url, &["call", "project.patch"], None).await;
            assert_ne!(exit, 0);
            assert_eq!(cli_denied["error"]["code"], "unsupported_operation");
        }

        client.cancel().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn project_patch_release_deploy_session_send_and_archive_export_end_to_end() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let provider = serve(axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                let frames = nofy_test_support::sse::chat_completion_events_exact(
                    "session reply",
                    "test-model",
                );
                axum::response::Sse::new(futures::stream::iter(
                    frames.into_iter().map(Ok::<_, std::convert::Infallible>),
                ))
            }
        }),
    ))
    .await;

    let dir = tempfile::tempdir().unwrap();
    let kernel = host(dir.path()).await;
    let server = serve(kernel.router()).await;

    let mut system: Value = nofy_test_support::fixture::code_system_document();
    system["name"] = json!("coder");
    for module in system["modules"].as_array_mut().unwrap() {
        match module["reference"]["id"].as_str().unwrap() {
            "provider" => {
                module["config"]["base_url"] = json!(format!("{}/v1/", provider.url));
                module["config"]["models"] = json!(["test-model"]);
                module["config"]["header_credentials"] = json!({});
            }
            "model" => module["config"]["model"] = json!("test-model"),
            _ => {}
        }
    }
    let program = system["programs"]
        .as_object_mut()
        .unwrap()
        .remove("chat")
        .unwrap();
    system["programs"]["coder"] = program;
    let mut source = Source::empty("coder", "coder").unwrap();
    source
        .put_json(
            "preset.json",
            &json!({"format": "nofy.preset/v1", "system": system}),
        )
        .unwrap();
    source.refresh_manifest().unwrap();

    // 1. project.create -> project.patch (atomic) -> conflict on stale revision.
    let sdk = engine(&server.url, ADMIN, ToolsetMask::FULL);
    let created = sdk
        .execute(
            "project.create",
            json!({"project_id": "coder", "source": source}),
        )
        .await;
    assert!(!created.is_error(), "{created:?}");
    let rev0 = created.data["revision"].as_str().unwrap().to_owned();

    let patched = sdk
        .execute(
            "project.patch",
            json!({
                "project_id": "coder",
                "expected_revision": rev0,
                "ops": [{
                    "op": "upsert_module",
                    "module_id": "prompt",
                    "factory": "prompt.static",
                    "config": {"text": "patched prompt"},
                    "agent": "coder",
                    "slot": "prompt",
                    "replace_slot": true,
                }],
            }),
        )
        .await;
    assert!(!patched.is_error(), "{patched:?}");
    let rev1 = patched.data["revision"].as_str().unwrap().to_owned();
    assert_ne!(rev0, rev1);

    let stale = sdk
        .execute(
            "project.patch",
            json!({
                "project_id": "coder",
                "expected_revision": rev0,
                "ops": [{"op": "configure", "system_name": "stale"}],
            }),
        )
        .await;
    assert!(stale.is_error());
    assert_eq!(stale.error_code(), Some("conflict"));

    // 2. release.check (validate + plan) -> release.deploy (activate from project_id).
    let checked = sdk
        .execute(
            "release.check",
            json!({"mode": "validate", "source": {"project_id": "coder"}}),
        )
        .await;
    assert!(!checked.is_error(), "{checked:?}");

    let deployed = sdk
        .execute(
            "release.deploy",
            json!({
                "mode": "activate",
                "source": {"project_id": "coder"},
                "system": "coder",
            }),
        )
        .await;
    assert!(!deployed.is_error(), "{deployed:?}");
    assert!(deployed.refs.contains_key("idempotency_key"));
    let release = deployed.refs["release"]
        .as_deref()
        .or_else(|| {
            deployed
                .data
                .pointer("/active/release")
                .and_then(Value::as_str)
        })
        .expect("activated release")
        .to_owned();

    // 3. session.send over MCP + run worker completion + session.mutate(close) + archive export via CLI.
    let cfg = dir.path().join("client.toml");
    std::fs::write(&cfg, "[profiles.local]\n").unwrap();
    let mcp = connect_stdio_mcp(&server.url, &cfg, Some("full")).await;
    let started = mcp_call(
        &mcp,
        "nofy_session_send",
        json!({
            "session_id": "conv-1",
            "system": "coder",
            "release": release,
            "program": "coder",
            "run_id": "run-1",
            "text": "hello kernel",
        }),
    )
    .await;
    let send_key = started["refs"]["idempotency_key"]
        .as_str()
        .expect("auto UUIDv7 idempotency_key")
        .to_owned();

    let stop = tokio_util::sync::CancellationToken::new();
    let worker_host = kernel.clone();
    let worker_stop = stop.clone();
    let worker = tokio::spawn(async move {
        worker_host.run_worker(worker_stop, 2).await.unwrap();
    });

    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let inspect = sdk
                .execute("run.inspect", json!({"run_id": "run-1", "view": "status"}))
                .await;
            assert!(!inspect.is_error(), "{inspect:?}");
            if inspect
                .data
                .pointer("/execution/status")
                .and_then(Value::as_str)
                == Some("completed")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Replaying session.send with the exact same idempotency_key does not re-invoke the model.
    let replayed = mcp_call(
        &mcp,
        "nofy_session_send",
        json!({
            "session_id": "conv-1",
            "system": "coder",
            "release": release,
            "program": "coder",
            "run_id": "run-1",
            "text": "hello kernel",
            "idempotency_key": send_key,
        }),
    )
    .await;
    assert_eq!(replayed["status"], started["status"]);
    assert_eq!(
        replayed["data"]["command_id"],
        started["data"]["command_id"]
    );
    assert_eq!(replayed["data"]["run_id"], started["data"]["run_id"]);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Export project archive through CLI --output.
    let exported = dir.path().join("coder.tar.gz");
    cli_ok(
        &server.url,
        "build",
        &[
            "project",
            "export",
            "coder",
            "--export-format",
            "archive",
            "--output",
            exported.to_str().unwrap(),
        ],
    )
    .await;
    assert!(exported.metadata().unwrap().len() > 0);

    mcp.cancel().await.unwrap();
    stop.cancel();
    worker.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_mcp_subprocess_forwards_bearer_identity_and_enforces_origin_and_scopes() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("client.toml");
    std::fs::write(&cfg, "[profiles.local]\n").unwrap();
    let kernel = host(dir.path()).await;
    let server = serve(kernel.router()).await;

    struct ChildGuard(tokio::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.start_kill();
        }
    }

    #[allow(clippy::disallowed_methods)]
    // Owned and terminated by `ChildGuard::drop` and explicit kill below.
    let mut guard = ChildGuard(
        tokio::process::Command::new(env!("CARGO_BIN_EXE_nofy"))
            .env_remove("NOFY_ACCESS_TOKEN")
            .env_remove("NOFY_CONFIG")
            .args([
                "mcp",
                "serve",
                "--config",
                cfg.to_str().unwrap(),
                "--toolset",
                "full",
                "--endpoint",
                &server.url,
                "--transport",
                "http",
                "--listen",
                "127.0.0.1:0",
                "--allowed-origin",
                "https://allowed.example",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap(),
    );

    let stderr = guard.0.stderr.take().unwrap();
    let mut lines = BufReader::new(stderr).lines();
    let mcp_url = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if let Some(rest) = line.split("listening at ").nth(1) {
                return rest.trim().to_owned();
            }
        }
        panic!("nofy mcp http exited without printing listening URL");
    })
    .await
    .unwrap();

    let http = reqwest::Client::new();
    assert_eq!(
        http.post(&mcp_url)
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        http.post(&mcp_url)
            .bearer_auth(ADMIN)
            .header("origin", "https://denied.example")
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );

    let read_transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(mcp_url.clone()).auth_header(READ),
    );
    let reader = client_info().serve(read_transport).await.unwrap();
    let denied = reader
        .call_tool(
            CallToolRequestParams::new("nofy_project_create").with_arguments(
                json!({"project_id": "must-not-exist"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await
        .unwrap();
    assert_eq!(denied.is_error, Some(true));
    assert_eq!(
        denied.structured_content.unwrap()["error"]["code"],
        "forbidden"
    );

    let admin_transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(mcp_url).auth_header(ADMIN),
    );
    let admin = client_info().serve(admin_transport).await.unwrap();
    let created = mcp_call(
        &admin,
        "nofy_project_create",
        json!({"project_id": "http-proj"}),
    )
    .await;
    assert_eq!(created["data"]["project_id"], "http-proj");

    let chunk_res = admin
        .read_resource(ReadResourceRequestParams::new(
            "nofy://projects/http-proj/export?format=archive&offset=0&limit=128",
        ))
        .await
        .unwrap();
    let ResourceContents::TextResourceContents { text, .. } = &chunk_res.contents[0] else {
        panic!("expected text archive chunk");
    };
    let chunk: Value = serde_json::from_str(text).unwrap();
    assert_eq!(chunk["offset"], "0");
    assert_eq!(chunk["next_offset"], "128");
    assert_eq!(chunk["eof"], false);

    assert!(
        admin
            .read_resource(ReadResourceRequestParams::new("file:///etc/passwd"))
            .await
            .is_err()
    );

    reader.cancel().await.unwrap();
    admin.cancel().await.unwrap();
    let _ = guard.0.kill().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn package_repo_init_publish_inspect_and_admin_flow() {
    let dir = tempfile::tempdir().unwrap();
    let kernel = host(dir.path()).await;
    let server = serve(kernel.router()).await;

    let added = cli_ok(
        &server.url,
        "build",
        &["package", "repo-manage", "library", "--action", "add"],
    )
    .await;
    assert_eq!(added["status"], "ok");

    let pkg_dir = dir.path().join("my-pkg");
    cli_ok(
        &server.url,
        "build",
        &[
            "package",
            "init",
            "demo-tool",
            "--version",
            "0.1.0",
            "--directory",
            pkg_dir.to_str().unwrap(),
        ],
    )
    .await;

    let published = cli_ok(
        &server.url,
        "build",
        &[
            "package",
            "publish",
            "library",
            "--directory",
            pkg_dir.to_str().unwrap(),
        ],
    )
    .await;
    assert_eq!(published["status"], "ok");

    let listed = cli_ok(
        &server.url,
        "build",
        &["package", "list", "--repository", "library"],
    )
    .await;
    assert!(!listed["data"]["packages"].as_array().unwrap().is_empty());

    let inspected = cli_ok(
        &server.url,
        "build",
        &[
            "package",
            "inspect",
            "library",
            "demo-tool",
            "--version",
            "0.1.0",
        ],
    )
    .await;
    assert_eq!(inspected["status"], "ok");

    let gc = cli_ok(
        &server.url,
        "ops",
        &["package", "admin", "--action", "gc", "--dry-run=true"],
    )
    .await;
    assert_eq!(gc["status"], "ok");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nofy_toolset_env_and_hidden_command_hints_work_end_to_end() {
    // 1. Invoking a build subcommand under default `--toolset run` emits a clear toolset hint.
    let hidden = tokio::process::Command::new(env!("CARGO_BIN_EXE_nofy"))
        .env_remove("NOFY_TOOLSET")
        .args(["project", "list"])
        .output()
        .await
        .unwrap();
    assert!(!hidden.status.success());
    let stderr = String::from_utf8_lossy(&hidden.stderr);
    assert!(
        stderr.contains("--toolset build") && stderr.contains("NOFY_TOOLSET=build"),
        "expected actionable toolset hint, got: {stderr}"
    );

    // 2. Setting `NOFY_TOOLSET=build` unlocks build commands offline without passing `--toolset`.
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("client.toml");
    std::fs::write(&cfg_path, "[profiles.local]\n").unwrap();
    let pkg_dir = dir.path().join("env-pkg");
    let unlocked = tokio::process::Command::new(env!("CARGO_BIN_EXE_nofy"))
        .env("NOFY_TOOLSET", "build")
        .env_remove("NOFY_CONFIG")
        .env_remove("NOFY_PROFILE")
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "package",
            "init",
            "env-demo",
            "--offline",
            "--kind",
            "prompt",
            "--directory",
            pkg_dir.to_str().unwrap(),
        ])
        .output()
        .await
        .unwrap();
    assert!(
        unlocked.status.success(),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&unlocked.stdout),
        String::from_utf8_lossy(&unlocked.stderr)
    );
    let parsed: Value = serde_json::from_slice(&unlocked.stdout).unwrap();
    assert_eq!(parsed["status"], "ok");
    assert_eq!(parsed["data"]["package"]["name"], "env-demo");

    // 3. Explicit CLI `--toolset` takes precedence over `NOFY_TOOLSET`.
    let overridden = tokio::process::Command::new(env!("CARGO_BIN_EXE_nofy"))
        .env("NOFY_TOOLSET", "full")
        .args(["--toolset", "run", "project", "list"])
        .output()
        .await
        .unwrap();
    assert!(!overridden.status.success());
    let override_stderr = String::from_utf8_lossy(&overridden.stderr);
    assert!(
        override_stderr.contains("--toolset build"),
        "{override_stderr}"
    );
}
