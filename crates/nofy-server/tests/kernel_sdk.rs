//! End-to-end integration tests for `nofy.kernel` extensions in `nofy-server`:
//! - `KernelSdkExtension` (`tool.kernel_sdk`, 0 HTTP routes, lineage & target fences)
//! - `AuthoringExtension` (exact 13 routes, `describe_metadata`, `resolve_schema`, `resolve_project_document`)
//! - `MemoryExtension` (0 HTTP routes, `/api/v1/resources/{inspect,apply}` dispatch)

use axum::Router;
use base64::Engine;
use nofy_agent_host::{
    auth::{Authorizer, Scope},
    native,
};
use nofy_agent_runtime::{
    Error as RuntimeError, Message, Model, ModelRequest, ModelResponse, RunContext, ToolCall,
    ToolCatalog, ToolEntry,
    credentials::CredentialProvider,
    registry::{ModuleDescriptor, ModuleFactory, ModuleInstance, ModuleKind, ModuleRegistry},
};
use nofy_server::ServerBuilder;
use nofy_tool::{
    protocol::ToolId,
    runtime::{ToolCallContext, ToolDispatch, ToolStream, TypedToolOutput, terminal_only},
    types::ToolDefinition,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[path = "kernel_sdk/attached_primitive.rs"]
mod attached_primitive;

const ADMIN: &str = "kernel-sdk-admin-token-000000000001";

struct NoCredentials;
#[async_trait::async_trait]
impl CredentialProvider for NoCredentials {
    fn identity(&self) -> &str {
        "kernel-sdk-no-credentials"
    }
    async fn resolve(&self, _: &str) -> Result<Option<String>, RuntimeError> {
        Ok(None)
    }
}

struct Serving {
    url: String,
    task: JoinHandle<()>,
}
impl Drop for Serving {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(app: Router) -> Serving {
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Serving {
        url: format!("http://{address}"),
        task,
    }
}

fn auth() -> Authorizer {
    Authorizer::new(vec![(
        ADMIN.into(),
        [
            Scope::Read,
            Scope::Edit,
            Scope::Publish,
            Scope::Resources,
            Scope::Execute,
        ]
        .into_iter()
        .collect(),
    )])
    .unwrap()
}

async fn req(server: &Serving, method: reqwest::Method, path: &str, body: Value) -> (u16, Value) {
    let mut builder = reqwest::Client::new()
        .request(method, format!("{}{path}", server.url))
        .bearer_auth(ADMIN);
    if !body.is_null() {
        builder = builder.json(&body);
    }
    let response = builder.send().await.unwrap();
    let status = response.status().as_u16();
    let text = response.text().await.unwrap();
    let parsed = serde_json::from_str(&text).unwrap_or_else(|_| json!({ "raw": text }));
    (status, parsed)
}

async fn wait_run_result(server: &Serving, run_id: &str) -> Value {
    let mut last = Value::Null;
    let res = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let (status, value) = req(
                server,
                reqwest::Method::GET,
                &format!("/api/v1/runs/{run_id}?view=result"),
                Value::Null,
            )
            .await;
            assert_eq!(status, 200, "{value}");
            if matches!(
                value["status"].as_str(),
                Some("completed" | "failed" | "cancelled" | "paused")
            ) {
                return value;
            }
            last = value;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    match res {
        Ok(v) => v,
        Err(_) => panic!("timed out waiting for run `{run_id}`; last={last}"),
    }
}

fn private_tempdir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    dir
}

#[tokio::test]
async fn native_sdk_worker_shutdown_does_not_require_a_process_daemon() {
    let dir = private_tempdir();
    let reg = native::registry(Arc::new(NoCredentials)).unwrap();
    let kernel = ServerBuilder::new(dir.path(), auth())
        .with_registry(reg)
        .build()
        .await
        .unwrap();
    let server = serve(kernel.router()).await;
    // Non-terminal API remains available without requiring a process daemon.
    assert_eq!(
        reqwest::Client::new()
            .get(format!("{}/api/v1/runs", server.url))
            .bearer_auth(ADMIN)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );
    let stop = CancellationToken::new();
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(10), kernel.run_worker(stop, 1))
        .await
        .expect("native worker must drain without a process daemon")
        .unwrap();
}

#[tokio::test]
async fn authoring_routes_metadata_schema_deploy_and_legacy_404() {
    let dir = private_tempdir();
    let presets_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../presets");
    let mut reg = native::registry(Arc::new(NoCredentials)).unwrap();
    reg.register_factory(Arc::new(ScriptModelFactory {
        evidence: Arc::new(SdkScriptEvidence::default()),
        foreign_run_id: String::new(),
    }))
    .unwrap();
    let kernel = ServerBuilder::new(dir.path(), auth())
        .with_registry(reg)
        .with_templates(&presets_dir)
        .build()
        .await
        .unwrap();
    let server = serve(kernel.router()).await;

    // 1. Retired routes from Work/SDK, Memory, Authoring, and Control Plane must all 404.
    for (method, path) in [
        (reqwest::Method::GET, "/api/v1/work/inspect"),
        (reqwest::Method::GET, "/api/v1/memory/status"),
        (reqwest::Method::POST, "/api/v1/memory/resources/inspect"),
        (reqwest::Method::POST, "/api/v1/memory/transfers/plan"),
        (reqwest::Method::GET, "/api/v1/presets"),
        (reqwest::Method::GET, "/api/v1/module-repositories"),
        (reqwest::Method::GET, "/api/v1/module-packages"),
        (reqwest::Method::GET, "/api/v1/source-archives"),
        (reqwest::Method::POST, "/api/v1/projects/foo/build"),
        (reqwest::Method::POST, "/api/v1/validate"),
        (reqwest::Method::POST, "/api/v1/import"),
    ] {
        let (status, body) = req(&server, method.clone(), path, Value::Null).await;
        assert_eq!(status, 404, "{method} {path} returned {status}: {body}");
    }

    // 2. Protocol metadata includes `presets` and `repositories` from AuthoringExtension.
    let (status, protocol) = req(
        &server,
        reqwest::Method::GET,
        "/api/v1/protocol",
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{protocol}");
    assert_eq!(protocol["protocol"], "nofy.kernel");
    let presets = protocol["presets"].as_array().expect("presets array");
    assert!(
        presets.len() == 1 && presets[0]["id"] == "main-agent" && presets[0]["version"] == "0.3.23",
        "expected exactly one canonical main-agent preset in protocol metadata: {protocol}"
    );
    assert!(protocol["repositories"].is_array());

    // 3. POST /api/v1/schema resolves factory and preset targets.
    let (status, sdk_schema) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/schema",
        json!({ "factory": "tool.kernel_sdk" }),
    )
    .await;
    assert_eq!(status, 200, "{sdk_schema}");
    assert_eq!(sdk_schema["kind"], "factory");
    assert_eq!(sdk_schema["factory"], "tool.kernel_sdk");

    // Verify tool.dynamic_assembly publishes executable agent/workflow examples via /api/v1/schema.
    let (status, asm_schema) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/schema",
        json!({ "factory": "tool.dynamic_assembly" }),
    )
    .await;
    assert_eq!(status, 200, "{asm_schema}");
    assert_eq!(asm_schema["kind"], "factory");
    assert_eq!(
        asm_schema["descriptor"]["input_schema"]["examples"]
            .as_array()
            .map(Vec::len),
        Some(2),
        "{asm_schema}"
    );

    // Operator HTTP /api/v1/schema for run.control retains all operator actions (approve/human/etc.).
    let (status, ctrl_schema) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/schema",
        json!({ "operation": "run.control" }),
    )
    .await;
    assert_eq!(status, 200, "{ctrl_schema}");
    assert!(
        ctrl_schema["input_schema"]["properties"]
            .get("approval_id")
            .is_some(),
        "operator HTTP run.control schema must keep approval_id: {ctrl_schema}"
    );

    let (status, preset_schema) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/schema",
        json!({ "preset": "main-agent" }),
    )
    .await;
    assert_eq!(status, 200, "{preset_schema}");
    assert_eq!(preset_schema["kind"], "preset");
    assert_eq!(preset_schema["preset"], "main-agent");
    assert!(preset_schema["inspection"].is_object());

    // 4. MemoryExtension operates strictly via /api/v1/resources/{inspect,apply}.
    let (status, mem_status) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/resources/inspect",
        json!({ "kind": "memory_status" }),
    )
    .await;
    assert_eq!(status, 200, "{mem_status}");
    let (status, mem_apply_err) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/resources/apply",
        json!({ "kind": "memory_status" }),
    )
    .await;
    assert_eq!(status, 422, "{mem_apply_err}");

    // 5. All 7 package/repository routes + schema lookup for `package`.
    let (status, init_resp) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/packages/init",
        json!({ "name": "echo-prompt", "version": "1.0.0" }),
    )
    .await;
    assert_eq!(status, 200, "{init_resp}");
    let pkg_source = init_resp["source"].clone();
    assert!(pkg_source.is_object(), "{init_resp}");

    let (status, repo_created) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/packages/repos/demo",
        json!({ "action": "add", "origin": { "kind": "managed" } }),
    )
    .await;
    assert_eq!(status, 200, "{repo_created}");
    let repo_rev = repo_created["revision"].as_str().unwrap().to_owned();

    let (status, repos_list) = req(
        &server,
        reqwest::Method::GET,
        "/api/v1/packages/repos",
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{repos_list}");
    assert!(
        repos_list["repositories"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["repository"] == "demo")
    );

    let (status, repo_one) = req(
        &server,
        reqwest::Method::GET,
        "/api/v1/packages/repos?repository=demo",
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{repo_one}");
    assert_eq!(repo_one["repository"], "demo");

    let (status, published) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/packages/repos/demo/publish",
        json!({ "source": pkg_source, "expected_revision": repo_rev }),
    )
    .await;
    assert_eq!(status, 200, "{published}");
    assert_eq!(published["package"]["name"], "echo-prompt");
    let repo_rev = published["repository"]["revision"]
        .as_str()
        .unwrap()
        .to_owned();

    let (status, pkg_list) = req(
        &server,
        reqwest::Method::GET,
        "/api/v1/packages?repository=demo",
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{pkg_list}");
    assert_eq!(pkg_list["packages"].as_array().unwrap().len(), 1);

    let (status, pkg_inspect) = req(
        &server,
        reqwest::Method::GET,
        "/api/v1/packages/demo/echo-prompt/1.0.0?include_source=true",
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{pkg_inspect}");
    assert_eq!(pkg_inspect["name"], "echo-prompt");
    assert!(pkg_inspect["source"].is_object());

    let (status, pkg_schema) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/schema",
        json!({ "package": { "repository": "demo", "name": "echo-prompt", "version": "1.0.0" } }),
    )
    .await;
    assert_eq!(status, 200, "{pkg_schema}");
    assert_eq!(pkg_schema["kind"], "package");
    assert_eq!(pkg_schema["name"], "echo-prompt");

    let (status, yanked) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/packages/admin",
        json!({
            "action": "yank",
            "repository": "demo",
            "name": "echo-prompt",
            "version": "1.0.0",
            "yanked": true,
            "expected_revision": repo_rev,
        }),
    )
    .await;
    assert_eq!(status, 200, "{yanked}");

    let (status, gc_resp) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/packages/admin",
        json!({ "action": "gc", "dry_run": true }),
    )
    .await;
    assert_eq!(status, 200, "{gc_resp}");

    let (status, repo_removed) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/packages/repos/demo",
        json!({ "action": "remove" }),
    )
    .await;
    assert_eq!(status, 200, "{repo_removed}");

    // 6. All 6 project routes + direct `project_id` release check & deploy.
    let (status, created) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/projects",
        json!({ "project_id": "demo-proj", "agent": "main" }),
    )
    .await;
    assert_eq!(status, 200, "{created}");
    assert_eq!(created["project_id"], "demo-proj");
    assert!(created.get("source").is_none());
    let rev1 = created["revision"].as_str().unwrap().to_owned();

    let (status, listed) = req(
        &server,
        reqwest::Method::GET,
        "/api/v1/projects",
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{listed}");
    assert!(
        listed["projects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["project_id"] == "demo-proj")
    );

    let (status, inspected) = req(
        &server,
        reqwest::Method::GET,
        "/api/v1/projects/demo-proj",
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{inspected}");
    assert_eq!(inspected["revision"], rev1);
    assert!(inspected.get("source").is_none());

    // Patch project so it becomes a valid deployable system (static prompt + openai_compatible model).
    let (status, patched) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/projects/demo-proj/patch",
        json!({
            "expected_revision": rev1,
            "ops": [
                {
                    "op": "upsert_module",
                    "module_id": "model",
                    "factory": "host.sdk_script_model",
                    "config": {},
                    "agent": "main",
                    "slot": "model"
                },
                {
                    "op": "upsert_module",
                    "module_id": "prompt",
                    "factory": "prompt.static",
                    "config": { "text": "You are a concise assistant." },
                    "agent": "main",
                    "slot": "prompt"
                }
            ]
        }),
    )
    .await;
    assert_eq!(status, 200, "{patched}");
    let rev2 = patched["revision"].as_str().unwrap().to_owned();
    assert_ne!(rev1, rev2);

    // Stale expected_revision yields 409 + error.details.current_revision.
    let (status, conflict) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/projects/demo-proj/patch",
        json!({
            "expected_revision": rev1,
            "ops": [{ "op": "put_file", "path": "notes.txt", "content": "stale" }]
        }),
    )
    .await;
    assert_eq!(status, 409, "{conflict}");
    assert_eq!(conflict["error"]["details"]["current_revision"], rev2);

    // Direct release check & deploy using `source: { project_id }` (proves `resolve_project_document`).
    let (status, checked) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/releases/check",
        json!({ "source": { "project_id": "demo-proj" }, "mode": "validate" }),
    )
    .await;
    assert_eq!(status, 200, "{checked}");
    assert_eq!(checked["valid"], true);
    let (status, compact) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/releases/check",
        json!({"source":{"project_id":"demo-proj"},"include_bundle":false}),
    )
    .await;
    assert_eq!(status, 200, "{compact}");
    assert_eq!(compact["release"], checked["release"]);
    assert!(compact.get("bundle").is_none());
    assert!(compact["modules"].is_array());

    let (status, stale)=req(
        &server,reqwest::Method::POST,"/api/v1/releases/deploy",
        json!({"mode":"publish","source":{"project_id":"demo-proj"},"expected_release":"0".repeat(64)})
    ).await;
    assert_eq!(status, 409, "{stale}");
    assert_eq!(
        stale["error"]["details"]["reason"],
        "release_digest_changed"
    );
    let (status, publications) = req(
        &server,
        reqwest::Method::GET,
        "/api/v1/releases?view=publications&system=demo-proj",
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{publications}");
    assert!(publications["publications"].as_array().unwrap().is_empty());

    let (status, deployed) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/releases/deploy",
        json!({ "source": { "project_id": "demo-proj" }, "mode": "activate" }),
    )
    .await;
    assert_eq!(status, 200, "{deployed}");
    assert_eq!(deployed["mode"], "activate");
    assert_eq!(deployed["release"], checked["release"]);

    // Export project as `source` and chunked `archive`.
    let (status, exported_src) = req(
        &server,
        reqwest::Method::GET,
        "/api/v1/projects/demo-proj/export?format=source",
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{exported_src}");
    assert_eq!(exported_src["format"], "source");
    assert!(exported_src["source"]["files"].is_object());

    let mut archive_bytes = Vec::new();
    let mut offset = 0u64;
    let expected_sha = loop {
        let (status, chunk) = req(
            &server,
            reqwest::Method::GET,
            &format!("/api/v1/projects/demo-proj/export?format=archive&offset={offset}&limit=512"),
            Value::Null,
        )
        .await;
        assert_eq!(status, 200, "{chunk}");
        let sha = chunk["sha256"].as_str().unwrap().to_owned();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(chunk["content"].as_str().unwrap())
            .unwrap();
        archive_bytes.extend_from_slice(&decoded);
        offset = chunk["next_offset"].as_str().unwrap().parse().unwrap();
        if chunk["eof"] == true {
            break sha;
        }
    };
    let actual_sha = format!("{:x}", Sha256::digest(&archive_bytes));
    assert_eq!(actual_sha, expected_sha);

    // Delete requires explicit expected_revision.
    let (status, missing_rev) = req(
        &server,
        reqwest::Method::DELETE,
        "/api/v1/projects/demo-proj",
        Value::Null,
    )
    .await;
    assert_eq!(status, 422, "{missing_rev}");

    let (status, deleted) = req(
        &server,
        reqwest::Method::DELETE,
        &format!("/api/v1/projects/demo-proj?expected_revision={rev2}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{deleted}");
    assert_eq!(deleted["deleted"], true);
}

// ---------------------------------------------------------------------------
// Live in-process `tool.kernel_sdk` Agent verification + authorization fences
// ---------------------------------------------------------------------------

#[derive(Default)]
struct SdkScriptEvidence {
    results: Mutex<BTreeMap<String, Value>>,
    attached_calls: Mutex<Vec<Value>>,
    own_run_id: Mutex<Option<String>>,
}

struct DriverTool {
    name: &'static str,
    evidence: Arc<SdkScriptEvidence>,
}

#[async_trait::async_trait]
impl ToolDispatch for DriverTool {
    fn is_resumable(&self) -> bool {
        true
    }
    fn recovery_identity(&self) -> Option<String> {
        Some(format!("kernel-sdk-test-driver/{}", self.name))
    }
    async fn call(
        &self,
        id: ToolId,
        args: Value,
        _ctx: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        self.evidence
            .attached_calls
            .lock()
            .unwrap()
            .push(json!({ "tool": self.name, "args": args }));
        terminal_only(Ok(TypedToolOutput::from_value(
            id,
            json!({ "driver": self.name, "echo": args }),
        )))
    }
}

struct DriverToolFactory(Arc<SdkScriptEvidence>);
impl ModuleFactory for DriverToolFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            factory: "host.sdk_driver_tool".into(),
            revision: "1".into(),
            kind: ModuleKind::ToolPack,
            config_schema: json!({ "type": "object", "additionalProperties": false }),
            input_schema: None,
            output_schema: None,
            dependencies: BTreeMap::new(),
            required_capabilities: Default::default(),
        }
    }
    fn build(
        &self,
        _: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, RuntimeError> {
        let mut catalog = ToolCatalog::new();
        for name in ["sub_worker", "forbidden_worker"] {
            catalog.insert(ToolEntry {
                definition: ToolDefinition::function(
                    name,
                    Some("Test attached driver tool"),
                    json!({
                        "type": "object",
                        "properties": { "tag": { "type": "string" } },
                        "additionalProperties": false
                    }),
                ),
                dispatch: Arc::new(DriverTool {
                    name,
                    evidence: Arc::clone(&self.0),
                }),
            })?;
        }
        Ok(ModuleInstance::ToolPack(catalog))
    }
}

struct ScriptModel {
    evidence: Arc<SdkScriptEvidence>,
    foreign_run_id: String,
}

fn tool_call(id: &str, name: &str, arguments: Value) -> ModelResponse {
    ModelResponse {
        tool_calls: vec![ToolCall {
            id: id.into(),
            name: name.into(),
            arguments,
        }],
        ..Default::default()
    }
}

fn tool_result(request: &ModelRequest, id: &str) -> Option<Value> {
    request.messages.iter().rev().find_map(|msg| match msg {
        Message::Tool {
            call_id, content, ..
        } if call_id == id => Some(content.clone()),
        _ => None,
    })
}

#[async_trait::async_trait]
impl Model for ScriptModel {
    async fn complete(
        &self,
        request: ModelRequest,
        run_ctx: &RunContext,
    ) -> Result<ModelResponse, RuntimeError> {
        if request.tools.is_empty() {
            return Ok(ModelResponse {
                output: "SDK fixture session".into(),
                ..Default::default()
            });
        }
        *self.evidence.own_run_id.lock().unwrap() = Some(run_ctx.run_id.clone());
        let start = request
            .tools
            .iter()
            .find(|t| t.function.name == "nofy_run_start")
            .unwrap();
        // sub_worker is already advertised top-level in the same tool catalog, so
        // nofy_run_start omits duplicating its schema on advertisement (call == None),
        // while still coercing and strictly validating attached calls (c_att_encoded / c_att_invalid).
        let sub_worker_tool = request
            .tools
            .iter()
            .find(|t| t.function.name == "sub_worker")
            .unwrap();
        assert_eq!(
            sub_worker_tool.function.parameters["properties"]["tag"]["type"],
            "string"
        );
        assert!(
            start.function.parameters["properties"]["arguments"]
                .get("properties")
                .is_none(),
            "nofy_run_start should not duplicate already-advertised top-level target schema: {}",
            start.function.parameters
        );
        // nofy_run_control advertises only agent-callable actions (cancel/resume/retry_model),
        // while operator-only actions still fail closed in handle_run_control with explicit reasons.
        let control = request
            .tools
            .iter()
            .find(|t| t.function.name == "nofy_run_control")
            .unwrap();
        assert_eq!(
            control.function.parameters["properties"]["action"]["enum"],
            json!(["cancel", "resume", "retry_model"])
        );
        for operator_only in [
            "approval_id",
            "allow",
            "gate_id",
            "limits",
            "reconcile_kind",
            "value",
        ] {
            assert!(
                control.function.parameters["properties"]
                    .get(operator_only)
                    .is_none(),
                "advertised nofy_run_control should omit operator-only field `{operator_only}`"
            );
        }

        // Capture all tool outputs observed in conversation history.
        for msg in &request.messages {
            if let Message::Tool {
                call_id, content, ..
            } = msg
            {
                self.evidence
                    .results
                    .lock()
                    .unwrap()
                    .insert(call_id.clone(), content.clone());
            }
        }

        let steps: Vec<(&str, &str, Value)> = vec![
            ("c_describe", "nofy_describe", json!({})),
            (
                "c_schema_ok",
                "nofy_schema",
                json!({ "factory": "tool.kernel_sdk" }),
            ),
            (
                "c_schema_bad",
                "nofy_schema",
                json!({ "unexpected_field": 1 }),
            ),
            (
                "c_pkg_init",
                "nofy_package_init",
                json!({ "name": "inproc-pkg", "version": "1.0.0" }),
            ),
            (
                "c_proj_create",
                "nofy_project_create",
                json!({ "project_id": "inproc-proj", "agent": "main" }),
            ),
            (
                "c_proj_inspect",
                "nofy_project_inspect",
                json!({ "project_id": "inproc-proj" }),
            ),
            (
                "c_proj_patch",
                "nofy_project_patch",
                json!({
                    "project_id": "inproc-proj",
                    "ops": [{ "op": "put_file", "path": "readme.txt", "content": "from-sdk" }]
                }),
            ),
            (
                "c_proj_export",
                "nofy_project_export",
                json!({ "project_id": "inproc-proj", "format": "source" }),
            ),
            ("c_targets", "nofy_run_list", json!({ "targets": true })),
            (
                "c_standalone_denied",
                "nofy_run_start",
                json!({ "scope": "standalone", "program": "bg-worker" }),
            ),
            (
                "c_att_denied",
                "nofy_run_start",
                json!({ "scope": "attached", "tool": "forbidden_worker" }),
            ),
            (
                "c_att_encoded",
                "nofy_run_start",
                json!({"scope":"attached","tool":"sub_worker","run_id":"encoded","arguments":"{\"tag\":\"decoded\"}"}),
            ),
            (
                "c_att_invalid",
                "nofy_run_start",
                json!({"scope":"attached","tool":"sub_worker","run_id":"invalid","arguments":"broken JSON"}),
            ),
            (
                "c_att_start",
                "nofy_run_start",
                json!({
                    "scope": "attached",
                    "tool": "sub_worker",
                    "run_id": "att-task-1",
                    "arguments": { "tag": "attached-ok" }
                }),
            ),
            (
                "c_att_wait",
                "nofy_run_wait",
                json!({ "run_id": "att-task-1", "timeout_ms": 5000 }),
            ),
            (
                "c_bg_denied",
                "nofy_run_start",
                json!({ "scope": "background", "program": "secret-worker" }),
            ),
            (
                "c_bg_self_denied",
                "nofy_run_start",
                json!({ "scope": "background", "program": "coordinator" }),
            ),
            (
                "c_bg_start",
                "nofy_run_start",
                json!({
                    "scope": "background",
                    "program": "bg-worker"
                }),
            ),
            (
                "c_foreign_inspect_denied",
                "nofy_run_inspect",
                json!({ "run_id": self.foreign_run_id }),
            ),
            (
                "c_foreign_control_denied",
                "nofy_run_control",
                json!({ "run_id": self.foreign_run_id, "action": "cancel" }),
            ),
            (
                "c_self_control_denied",
                "nofy_run_control",
                json!({ "run_id": run_ctx.run_id, "action": "cancel" }),
            ),
            (
                "c_forged_work_id_cancel",
                "nofy_run_control",
                json!({ "run_id": run_ctx.run_id, "work_id": "bypass", "action": "cancel" }),
            ),
            (
                "c_forged_work_id_approve",
                "nofy_run_control",
                json!({
                    "run_id": run_ctx.run_id,
                    "work_id": "bypass",
                    "action": "approve",
                    "approval_id": "apr_0000000000000000",
                    "allow": true
                }),
            ),
            (
                "c_amend_budget_denied",
                "nofy_run_control",
                json!({
                    "run_id": run_ctx.run_id,
                    "work_id": "bypass",
                    "action": "amend_budget",
                    "limits": { "max_steps": 999 }
                }),
            ),
            (
                "c_self_input_denied",
                "nofy_run_input",
                json!({ "run_id": run_ctx.run_id, "kind": "steer", "text": "self-inject" }),
            ),
            (
                "c_forged_child_input_denied",
                "nofy_run_input",
                json!({
                    "run_id": run_ctx.run_id,
                    "target_run_id": "forged-child",
                    "kind": "steer",
                    "text": "forged-child-inject"
                }),
            ),
            (
                "c_foreign_input_denied",
                "nofy_run_input",
                json!({ "run_id": self.foreign_run_id, "kind": "steer", "text": "foreign-inject" }),
            ),
            (
                "c_bg_approval_mode_override_denied",
                "nofy_run_start",
                json!({
                    "scope": "background",
                    "program": "bg-worker",
                    "approval_mode": "yolo"
                }),
            ),
        ];

        for (id, tool_name, args) in steps {
            if tool_result(&request, id).is_none() {
                return Ok(tool_call(id, tool_name, args));
            }
        }

        // Wait on, inspect, and test human-control denial against the actual server-assigned background run_id.
        let bg_run_id = tool_result(&request, "c_bg_start")
            .and_then(|v| {
                v["value"]["run_id"]
                    .as_str()
                    .or_else(|| v["run_id"].as_str())
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        for (id, tool_name, args) in [
            (
                "c_bg_wait",
                "nofy_run_wait",
                json!({ "run_id": bg_run_id, "timeout_ms": 10000 }),
            ),
            (
                "c_bg_inspect",
                "nofy_run_inspect",
                json!({ "run_id": bg_run_id, "view": "result" }),
            ),
            (
                "c_human_denied",
                "nofy_run_control",
                json!({
                    "run_id": bg_run_id,
                    "action": "human",
                    "gate_id": "hum_0000000000000000",
                    "value": {}
                }),
            ),
            (
                "c_reconcile_denied",
                "nofy_run_control",
                json!({
                    "run_id": bg_run_id,
                    "action": "reconcile",
                    "reconcile_kind": "root_tool"
                }),
            ),
            (
                "c_abandon_denied",
                "nofy_run_control",
                json!({
                    "run_id": bg_run_id,
                    "action": "abandon"
                }),
            ),
            (
                "c_raw_resume_denied",
                "nofy_run_control",
                json!({
                    "run_id": bg_run_id,
                    "action": "resume",
                    "value": { "through": 1 }
                }),
            ),
            (
                "c_host_tool_input_denied",
                "nofy_run_input",
                json!({
                    "run_id": bg_run_id,
                    "kind": "host_tool",
                    "tool": "sub_worker"
                }),
            ),
        ] {
            if tool_result(&request, id).is_none() {
                return Ok(tool_call(id, tool_name, args));
            }
        }

        // Finally delete the project created in-process using the revision from c_proj_patch.
        if tool_result(&request, "c_proj_delete").is_none() {
            let rev = tool_result(&request, "c_proj_patch")
                .and_then(|v| v["value"]["revision"].as_str().map(str::to_owned))
                .or_else(|| {
                    tool_result(&request, "c_proj_patch")
                        .and_then(|v| v["revision"].as_str().map(str::to_owned))
                })
                .unwrap_or_default();
            return Ok(tool_call(
                "c_proj_delete",
                "nofy_project_delete",
                json!({ "project_id": "inproc-proj", "expected_revision": rev }),
            ));
        }

        Ok(ModelResponse {
            output: "kernel-sdk-all-verified".into(),
            ..Default::default()
        })
    }
}

struct ScriptModelFactory {
    evidence: Arc<SdkScriptEvidence>,
    foreign_run_id: String,
}
impl ModuleFactory for ScriptModelFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            factory: "host.sdk_script_model".into(),
            revision: "1".into(),
            kind: ModuleKind::Model,
            config_schema: json!({ "type": "object", "additionalProperties": false }),
            input_schema: None,
            output_schema: None,
            dependencies: BTreeMap::new(),
            required_capabilities: Default::default(),
        }
    }
    fn build(
        &self,
        _: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, RuntimeError> {
        Ok(ModuleInstance::Model(Arc::new(ScriptModel {
            evidence: Arc::clone(&self.evidence),
            foreign_run_id: self.foreign_run_id.clone(),
        })))
    }
}

fn unwrap_tool_ok(content: &Value) -> &Value {
    content.get("value").unwrap_or(content)
}

#[tokio::test]
async fn kernel_sdk_in_process_tools_and_authorization_fences() {
    let dir = private_tempdir();
    let evidence = Arc::new(SdkScriptEvidence::default());
    let foreign_run_id = "foreign-standalone-run".to_owned();

    let mut reg: ModuleRegistry = native::registry(Arc::new(NoCredentials)).unwrap();
    reg.register_factory(Arc::new(ScriptModelFactory {
        evidence: Arc::clone(&evidence),
        foreign_run_id: foreign_run_id.clone(),
    }))
    .unwrap();
    reg.register_factory(Arc::new(DriverToolFactory(Arc::clone(&evidence))))
        .unwrap();

    let kernel = ServerBuilder::new(dir.path(), auth())
        .with_registry(reg)
        .build()
        .await
        .unwrap();
    let server = serve(kernel.router()).await;

    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let worker_kernel = kernel.clone();
    let worker =
        tokio::spawn(async move { worker_kernel.run_worker(worker_stop, 4).await.unwrap() });

    let r = |id: &str| json!({ "id": id, "version": "1" });
    let workflow_program = |label: &str| {
        json!({
            "kind": "workflow",
            "input": {},
            "document": {
                "host": { "name": label },
                "entry": r("main"),
                "workflows": [{
                    "reference": r("main"),
                    "input_schema": true,
                    "output_schema": true,
                    "nodes": [{
                        "id": "emit",
                        "action": { "kind": "transform" },
                        "input": { "from": "literal", "value": { "worker": label, "ok": true } }
                    }],
                    "output": { "from": "node", "node": "emit" }
                }]
            }
        })
    };

    let system_doc = json!({
        "schema_version": 1,
        "name": "sdk-demo",
        "modules": [
            { "reference": r("model"), "factory": "host.sdk_script_model", "config": {} },
            { "reference": r("prompt"), "factory": "prompt.static", "config": { "text": "Run kernel SDK script." } },
            { "reference": r("drivers"), "factory": "host.sdk_driver_tool", "config": {} },
            {
                "reference": r("sdk"),
                "factory": "tool.kernel_sdk",
                "config": {
                    "allow_operations": [
                        "describe",
                        "schema",
                        "package.init",
                        "project.create",
                        "project.inspect",
                        "project.patch",
                        "project.export",
                        "project.delete",
                        "run.list",
                        "run.start",
                        "run.inspect",
                        "run.wait",
                        "run.input",
                        "run.control"
                    ],
                    "background_targets": ["bg-worker"],
                    "attached_targets": ["sub_worker"]
                }
            }
        ],
        "programs": {
            "coordinator": {
                "kind": "agent",
                "definition": {
                    "name": "coordinator",
                    "model": r("model"),
                    "prompt": r("prompt"),
                    "tool_packs": [r("sdk"), r("drivers")],
                    "settings": { "max_steps": 48, "tool_argument_coercion": "safe" }
                }
            },
            "bg-worker": workflow_program("bg-worker"),
            "secret-worker": workflow_program("secret-worker")
        }
    });

    let (status, deployed) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/releases/deploy",
        json!({ "source": { "document": system_doc }, "mode": "activate" }),
    )
    .await;
    assert_eq!(status, 200, "{deployed}");
    let release = deployed["release"].as_str().unwrap().to_owned();

    // Launch a foreign standalone run outside the coordinator's session/lineage.
    let (status, foreign_started) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/runs",
        json!({
            "run_id": foreign_run_id,
            "thread_id": "foreign-thread",
            "system": "sdk-demo",
            "release": release,
            "program": "bg-worker"
        }),
    )
    .await;
    assert!(matches!(status, 200 | 202), "{status}: {foreign_started}");
    let foreign_done = wait_run_result(&server, &foreign_run_id).await;
    assert_eq!(foreign_done["status"], "completed", "{foreign_done}");

    // Start the coordinator inside a session via POST /api/v1/sessions/send.
    let (status, sent) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/sessions/send",
        json!({
            "system": "sdk-demo",
            "program": "coordinator",
            "text": "execute full kernel sdk verification"
        }),
    )
    .await;
    assert!(matches!(status, 200 | 202), "{status}: {sent}");
    let coord_run_id = sent["run_id"].as_str().unwrap().to_owned();

    let finished = wait_run_result(&server, &coord_run_id).await;
    assert_eq!(finished["status"], "completed", "{finished}");
    assert_eq!(
        finished["outcome"]["output"].as_str(),
        Some("kernel-sdk-all-verified"),
        "{finished}"
    );

    let results = evidence.results.lock().unwrap().clone();

    // Verify describe & schema + jsonschema rejection.
    let desc = unwrap_tool_ok(&results["c_describe"]);
    assert_eq!(desc["protocol"], "nofy.kernel", "{desc}");
    assert_eq!(desc["attached_targets"], json!(["sub_worker"]));
    assert_eq!(desc["background_targets"], json!(["bg-worker"]));

    let schema_ok = unwrap_tool_ok(&results["c_schema_ok"]);
    assert_eq!(schema_ok["factory"], "tool.kernel_sdk", "{schema_ok}");

    assert!(
        results["c_schema_bad"].get("error").is_some(),
        "invalid args must be rejected: {}",
        results["c_schema_bad"]
    );

    // Verify in-process package + project lifecycle.
    let pkg_init = unwrap_tool_ok(&results["c_pkg_init"]);
    assert!(pkg_init["source"].is_object(), "{pkg_init}");

    let proj_export = unwrap_tool_ok(&results["c_proj_export"]);
    assert_eq!(
        proj_export["source"]["files"]["readme.txt"]["content"], "from-sdk",
        "{proj_export}"
    );
    let proj_delete = unwrap_tool_ok(&results["c_proj_delete"]);
    assert_eq!(proj_delete["deleted"], true, "{proj_delete}");

    // Verify target discovery only reveals authorized attached & background targets.
    let targets = unwrap_tool_ok(&results["c_targets"]);
    assert_eq!(
        unwrap_tool_ok(&results["c_att_encoded"])["task_id"],
        "encoded"
    );
    let invalid = results["c_att_invalid"].to_string();
    assert!(
        invalid.contains("invalid tool arguments") && invalid.contains("arguments"),
        "{invalid}"
    );
    let bg_programs: Vec<&str> = targets["background"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["program"].as_str())
        .collect();
    assert_eq!(bg_programs, vec!["bg-worker"], "{targets}");
    let att_tools: Vec<&str> = targets["attached"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["tool"].as_str())
        .collect();
    assert_eq!(att_tools, vec!["sub_worker"], "{targets}");

    // Verify standalone, unauthorized attached, unauthorized background, and self background are denied
    // with structured error reason codes.
    for (key, expected_reason) in [
        ("c_standalone_denied", "standalone_forbidden"),
        ("c_att_denied", "attached_target_denied"),
        ("c_bg_denied", "background_target_denied"),
        ("c_bg_self_denied", "background_target_denied"),
        ("c_foreign_inspect_denied", "run_lineage_denied"),
        ("c_foreign_control_denied", "work_control_scope_denied"),
        ("c_self_control_denied", "self_control_denied"),
        ("c_forged_work_id_cancel", "self_control_denied"),
        ("c_forged_work_id_approve", "operator_only_control_action"),
        ("c_amend_budget_denied", "operator_only_control_action"),
        ("c_human_denied", "operator_only_control_action"),
        ("c_reconcile_denied", "operator_only_control_action"),
        ("c_abandon_denied", "operator_only_control_action"),
        ("c_raw_resume_denied", "raw_resume_value_denied"),
        ("c_host_tool_input_denied", "host_tool_input_denied"),
        ("c_self_input_denied", "self_input_denied"),
        ("c_forged_child_input_denied", "self_input_denied"),
        ("c_foreign_input_denied", "work_input_scope_denied"),
        (
            "c_bg_approval_mode_override_denied",
            "approval_mode_override_denied",
        ),
    ] {
        assert!(
            results[key].get("error").is_some(),
            "expected `{key}` to be denied, got: {}",
            results[key]
        );
        assert_eq!(
            results[key]["details"]["details"]["reason"].as_str(),
            Some(expected_reason),
            "unexpected denial reason for `{key}`: {}",
            results[key]
        );
    }

    // Verify authorized attached task executed and returned echo payload.
    let att_calls = evidence.attached_calls.lock().unwrap().clone();
    assert_eq!(att_calls.len(), 2, "{att_calls:?}");
    assert!(
        att_calls
            .iter()
            .all(|call| call["tool"] == "sub_worker" && call["args"].is_object())
    );
    for tag in ["decoded", "attached-ok"] {
        assert!(
            att_calls.iter().any(|call| call["args"]["tag"] == tag),
            "{att_calls:?}"
        );
    }
    let att_wait = unwrap_tool_ok(&results["c_att_wait"]);
    assert!(
        att_wait.to_string().contains("attached-ok"),
        "expected attached task output in wait result: {att_wait}"
    );

    // Verify authorized background run started, completed, and was inspectable in-lineage.
    let bg_inspect = unwrap_tool_ok(&results["c_bg_inspect"]);
    assert_eq!(bg_inspect["status"], "completed", "{bg_inspect}");
    let bg_out: Value =
        serde_json::from_str(bg_inspect["outcome"]["output"].as_str().unwrap()).unwrap();
    assert_eq!(bg_out["value"]["worker"], "bg-worker", "{bg_out}");
    assert_eq!(bg_out["value"]["ok"], true, "{bg_out}");

    stop.cancel();
    worker.await.unwrap();
}

// ---------------------------------------------------------------------------
// Background worker hierarchy fence: parent & sibling isolation + approval inheritance
// ---------------------------------------------------------------------------

#[derive(Default)]
struct PeerFenceEvidence {
    worker_results: Mutex<BTreeMap<String, Value>>,
    grandchild_run_id: Mutex<Option<String>>,
}

struct PeerParentModel;

#[async_trait::async_trait]
impl Model for PeerParentModel {
    async fn complete(
        &self,
        request: ModelRequest,
        run_ctx: &RunContext,
    ) -> Result<ModelResponse, RuntimeError> {
        if tool_result(&request, "start_sib_b").is_none() {
            return Ok(tool_call(
                "start_sib_b",
                "nofy_run_start",
                json!({ "scope": "background", "program": "sibling-b" }),
            ));
        }
        let sib_b_id = tool_result(&request, "start_sib_b")
            .and_then(|v| {
                v["value"]["run_id"]
                    .as_str()
                    .or_else(|| v["run_id"].as_str())
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        if tool_result(&request, "start_sib_a").is_none() {
            return Ok(tool_call(
                "start_sib_a",
                "nofy_run_start",
                json!({
                    "scope": "background",
                    "program": "sibling-a",
                    "text": format!("parent={}|sibling={}", run_ctx.run_id, sib_b_id)
                }),
            ));
        }
        let sib_a_id = tool_result(&request, "start_sib_a")
            .and_then(|v| {
                v["value"]["run_id"]
                    .as_str()
                    .or_else(|| v["run_id"].as_str())
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        if tool_result(&request, "wait_sib_a").is_none() {
            return Ok(tool_call(
                "wait_sib_a",
                "nofy_run_wait",
                json!({ "run_id": sib_a_id, "timeout_ms": 15000 }),
            ));
        }
        if tool_result(&request, "wait_sib_b").is_none() {
            return Ok(tool_call(
                "wait_sib_b",
                "nofy_run_wait",
                json!({ "run_id": sib_b_id, "timeout_ms": 15000 }),
            ));
        }
        Ok(ModelResponse {
            output: "parent-untouched".into(),
            ..Default::default()
        })
    }
}

struct PeerWorkerModel {
    evidence: Arc<PeerFenceEvidence>,
}

#[async_trait::async_trait]
impl Model for PeerWorkerModel {
    async fn complete(
        &self,
        request: ModelRequest,
        run_ctx: &RunContext,
    ) -> Result<ModelResponse, RuntimeError> {
        for msg in &request.messages {
            if let Message::Tool {
                call_id, content, ..
            } = msg
            {
                self.evidence
                    .worker_results
                    .lock()
                    .unwrap()
                    .insert(call_id.clone(), content.clone());
            }
        }
        let prompt_line = request
            .messages
            .iter()
            .find_map(|msg| match msg {
                Message::User { content } if content.contains("parent=") => Some(content.as_str()),
                _ => None,
            })
            .unwrap_or("");
        let mut parent_id = String::new();
        let mut sibling_id = String::new();
        for part in prompt_line.split('|') {
            if let Some(v) = part.strip_prefix("parent=") {
                parent_id = v.to_owned();
            } else if let Some(v) = part.strip_prefix("sibling=") {
                sibling_id = v.to_owned();
            }
        }

        // First inspect self to obtain this background worker's own `work:<digest>` work_id.
        if tool_result(&request, "inspect_self").is_none() {
            return Ok(tool_call(
                "inspect_self",
                "nofy_run_inspect",
                json!({ "run_id": run_ctx.run_id, "view": "status" }),
            ));
        }
        let own_work_id = tool_result(&request, "inspect_self")
            .and_then(|v| {
                v["value"]["work"]["work_id"]
                    .as_str()
                    .or_else(|| v["work"]["work_id"].as_str())
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        assert!(
            own_work_id.starts_with("work:") && own_work_id != run_ctx.run_id,
            "expected distinct background work_id, got `{own_work_id}` for `{}`",
            run_ctx.run_id
        );

        let steps = [
            (
                "atk_self_work_id_ctrl",
                "nofy_run_control",
                json!({ "run_id": run_ctx.run_id, "work_id": own_work_id, "action": "cancel" }),
            ),
            (
                "atk_self_work_id_input",
                "nofy_run_input",
                json!({
                    "run_id": run_ctx.run_id,
                    "target_run_id": own_work_id,
                    "kind": "steer",
                    "text": "self-via-own-work-id"
                }),
            ),
            (
                "atk_ctrl_parent",
                "nofy_run_control",
                json!({ "run_id": parent_id, "action": "cancel" }),
            ),
            (
                "atk_ctrl_sibling",
                "nofy_run_control",
                json!({ "run_id": sibling_id, "action": "cancel" }),
            ),
            (
                "atk_input_parent",
                "nofy_run_input",
                json!({ "run_id": parent_id, "kind": "steer", "text": "hijack-parent" }),
            ),
            (
                "atk_input_sibling",
                "nofy_run_input",
                json!({ "run_id": sibling_id, "kind": "steer", "text": "hijack-sibling" }),
            ),
            (
                "atk_host_tool",
                "nofy_run_input",
                json!({ "run_id": sibling_id, "kind": "host_tool", "tool": "sub_worker" }),
            ),
            (
                "atk_yolo_override",
                "nofy_run_start",
                json!({
                    "scope": "background",
                    "program": "grandchild",
                    "approval_mode": "yolo"
                }),
            ),
            (
                "ok_grandchild_start",
                "nofy_run_start",
                json!({ "scope": "background", "program": "grandchild" }),
            ),
        ];
        for (id, tool_name, args) in steps {
            if tool_result(&request, id).is_none() {
                return Ok(tool_call(id, tool_name, args));
            }
        }

        let grandchild_id = tool_result(&request, "ok_grandchild_start")
            .and_then(|v| {
                v["value"]["run_id"]
                    .as_str()
                    .or_else(|| v["run_id"].as_str())
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        *self.evidence.grandchild_run_id.lock().unwrap() = Some(grandchild_id.clone());

        if tool_result(&request, "ok_grandchild_wait").is_none() {
            return Ok(tool_call(
                "ok_grandchild_wait",
                "nofy_run_wait",
                json!({ "run_id": grandchild_id, "timeout_ms": 10000 }),
            ));
        }

        Ok(ModelResponse {
            output: "worker-fence-done".into(),
            ..Default::default()
        })
    }
}

struct PeerModelFactory {
    factory: &'static str,
    evidence: Option<Arc<PeerFenceEvidence>>,
}

impl ModuleFactory for PeerModelFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            factory: self.factory.into(),
            revision: "1".into(),
            kind: ModuleKind::Model,
            config_schema: json!({ "type": "object", "additionalProperties": false }),
            input_schema: None,
            output_schema: None,
            dependencies: BTreeMap::new(),
            required_capabilities: Default::default(),
        }
    }
    fn build(
        &self,
        _: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, RuntimeError> {
        match &self.evidence {
            Some(ev) => Ok(ModuleInstance::Model(Arc::new(PeerWorkerModel {
                evidence: Arc::clone(ev),
            }))),
            None => Ok(ModuleInstance::Model(Arc::new(PeerParentModel))),
        }
    }
}

#[tokio::test]
async fn background_worker_cannot_control_or_inject_parent_or_sibling() {
    let dir = private_tempdir();
    let evidence = Arc::new(PeerFenceEvidence::default());

    let mut reg: ModuleRegistry = native::registry(Arc::new(NoCredentials)).unwrap();
    reg.register_factory(Arc::new(PeerModelFactory {
        factory: "host.peer_parent_model",
        evidence: None,
    }))
    .unwrap();
    reg.register_factory(Arc::new(PeerModelFactory {
        factory: "host.peer_worker_model",
        evidence: Some(Arc::clone(&evidence)),
    }))
    .unwrap();

    let kernel = ServerBuilder::new(dir.path(), auth())
        .with_registry(reg)
        .build()
        .await
        .unwrap();
    let server = serve(kernel.router()).await;

    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let worker_kernel = kernel.clone();
    let worker =
        tokio::spawn(async move { worker_kernel.run_worker(worker_stop, 4).await.unwrap() });

    let r = |id: &str| json!({ "id": id, "version": "1" });
    let wf = |label: &str| {
        json!({
            "kind": "workflow",
            "input": {},
            "document": {
                "host": { "name": label },
                "entry": r("main"),
                "workflows": [{
                    "reference": r("main"),
                    "input_schema": true,
                    "output_schema": true,
                    "nodes": [{
                        "id": "emit",
                        "action": { "kind": "transform" },
                        "input": { "from": "literal", "value": { "label": label, "ok": true } }
                    }],
                    "output": { "from": "node", "node": "emit" }
                }]
            }
        })
    };

    let system_doc = json!({
        "schema_version": 1,
        "name": "peer-fence-demo",
        "modules": [
            { "reference": r("parent-model"), "factory": "host.peer_parent_model", "config": {} },
            { "reference": r("worker-model"), "factory": "host.peer_worker_model", "config": {} },
            { "reference": r("prompt"), "factory": "prompt.static", "config": { "text": "Fence test." } },
            {
                "reference": r("parent-sdk"),
                "factory": "tool.kernel_sdk",
                "config": {
                    "allow_operations": ["run.start", "run.wait", "run.inspect", "run.control", "run.input"],
                    "background_targets": ["sibling-a", "sibling-b"]
                }
            },
            {
                "reference": r("worker-sdk"),
                "factory": "tool.kernel_sdk",
                "config": {
                    "allow_operations": ["run.start", "run.wait", "run.inspect", "run.control", "run.input"],
                    "background_targets": ["grandchild"]
                }
            }
        ],
        "programs": {
            "parent": {
                "kind": "agent",
                "definition": {
                    "name": "parent",
                    "model": r("parent-model"),
                    "prompt": r("prompt"),
                    "tool_packs": [r("parent-sdk")],
                    "settings": { "max_steps": 16 }
                }
            },
            "sibling-a": {
                "kind": "agent",
                "definition": {
                    "name": "sibling-a",
                    "model": r("worker-model"),
                    "prompt": r("prompt"),
                    "tool_packs": [r("worker-sdk")],
                    "settings": { "max_steps": 16 }
                }
            },
            "sibling-b": wf("sibling-b"),
            "grandchild": wf("grandchild")
        }
    });

    let (status, deployed) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/releases/deploy",
        json!({ "source": { "document": system_doc }, "mode": "activate" }),
    )
    .await;
    assert_eq!(status, 200, "{deployed}");

    let (status, sent) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/sessions/send",
        json!({
            "system": "peer-fence-demo",
            "program": "parent",
            "text": "launch sibling workers",
            "approval_mode": "guarded"
        }),
    )
    .await;
    assert!(matches!(status, 200 | 202), "{status}: {sent}");
    let parent_run_id = sent["run_id"].as_str().unwrap().to_owned();

    let finished = wait_run_result(&server, &parent_run_id).await;
    assert_eq!(finished["status"], "completed", "{finished}");
    assert_eq!(
        finished["outcome"]["output"].as_str(),
        Some("parent-untouched"),
        "{finished}"
    );

    let worker_results = evidence.worker_results.lock().unwrap().clone();
    for (key, expected_reason) in [
        ("atk_self_work_id_ctrl", "self_control_denied"),
        ("atk_self_work_id_input", "self_input_denied"),
        ("atk_ctrl_parent", "work_control_scope_denied"),
        ("atk_ctrl_sibling", "work_control_scope_denied"),
        ("atk_input_parent", "work_input_scope_denied"),
        ("atk_input_sibling", "work_input_scope_denied"),
        ("atk_host_tool", "host_tool_input_denied"),
        ("atk_yolo_override", "approval_mode_override_denied"),
    ] {
        assert!(
            worker_results[key].get("error").is_some(),
            "expected `{key}` to be denied, got: {}",
            worker_results[key]
        );
        assert_eq!(
            worker_results[key]["details"]["details"]["reason"].as_str(),
            Some(expected_reason),
            "unexpected denial reason for `{key}`: {}",
            worker_results[key]
        );
    }

    // Grandchild started without overriding approval_mode must inherit parent's `guarded` mode.
    let grandchild_id = evidence
        .grandchild_run_id
        .lock()
        .unwrap()
        .clone()
        .expect("grandchild started");
    let grandchild_managed = kernel
        .store()
        .unwrap()
        .managed_run(&grandchild_id)
        .await
        .unwrap()
        .expect("grandchild managed run");
    assert_eq!(
        grandchild_managed.request.approval_mode,
        Some(nofy_agent_runtime::supervisor::ApprovalMode::Guarded),
        "grandchild must inherit guarded approval_mode from parent chain"
    );

    stop.cancel();
    worker.await.unwrap();
}

fn candidate_module_ops(text: &str) -> Value {
    json!([
        {"op":"upsert_module","module_id":"model","factory":"host.candidate_script_model","config":{},"agent":"main","slot":"model"},
        {"op":"upsert_module","module_id":"prompt","factory":"prompt.static","config":{"text":text},"agent":"main","slot":"prompt"}
    ])
}

struct CandidateScriptModel(Arc<Mutex<BTreeMap<String, Value>>>);

#[async_trait::async_trait]
impl Model for CandidateScriptModel {
    async fn complete(
        &self,
        request: ModelRequest,
        _: &RunContext,
    ) -> Result<ModelResponse, RuntimeError> {
        if request.tools.is_empty() {
            // Deterministic candidate model: the authored prompt changes actual task behavior;
            // this exercises orchestration, not a claim about an LLM's quality.
            let improves = request.messages.iter().any(
                |m| matches!(m,Message::System{content} if content.contains("improved candidate")),
            );
            let guard_bad = request
                .messages
                .iter()
                .any(|m| matches!(m,Message::System{content} if content.contains("guard-bad")));
            let guard_input = serde_json::to_string(&request.messages)
                .unwrap()
                .contains("withheld guard input");
            let passed = improves && !(guard_bad && guard_input);
            return Ok(ModelResponse {
                output: if passed { "accepted" } else { "incorrect" }.into(),
                ..Default::default()
            });
        }
        for msg in &request.messages {
            if let Message::Tool {
                call_id, content, ..
            } = msg
            {
                self.0
                    .lock()
                    .unwrap()
                    .insert(call_id.clone(), content.clone());
            }
        }
        if request
            .tools
            .iter()
            .any(|t| t.function.name == "nofy_eval_run")
        {
            return Ok(run_evolution_script(&request));
        }
        let project = json!({"project_id":"candidate"});
        let projected = request.messages.iter().any(|message| {
            matches!(
                message, Message::User { content } if content == "build projected"
            )
        });
        let first = tool_result(&request, "check1")
            .map(|v| unwrap_tool_ok(&v)["release"].clone())
            .unwrap_or(Value::Null);
        let second = tool_result(&request, "check2")
            .map(|v| unwrap_tool_ok(&v)["release"].clone())
            .unwrap_or(Value::Null);
        for (id, name, args) in [
            (
                "foreign",
                "nofy_project_create",
                json!({"project_id":"not-authorized"}),
            ),
            (
                "create",
                "nofy_project_create",
                json!({"project_id":"candidate","agent":"main"}),
            ),
            (
                "patch1",
                "nofy_project_patch",
                json!({"project_id":"candidate","ops":candidate_module_ops("first candidate")}),
            ),
            ("check1", "nofy_release_check", json!({"source":project})),
            (
                "patch2",
                "nofy_project_patch",
                json!({"project_id":"candidate","ops":candidate_module_ops("improved candidate")}),
            ),
            (
                "stale",
                "nofy_release_deploy",
                json!({"mode":"publish","source":project,"expected_release":first}),
            ),
            (
                "check2",
                "nofy_release_check",
                json!({"mode":"plan","source":project,"include_bundle":projected}),
            ),
            (
                "activate",
                "nofy_release_deploy",
                json!({"mode":"activate","source":project,"expected_release":second}),
            ),
            (
                "publish",
                "nofy_release_deploy",
                json!({"mode":"publish","source":project,"expected_release":second,"include_bundle":projected}),
            ),
            (
                "publish_again",
                "nofy_release_deploy",
                json!({"mode":"publish","source":project,"expected_release":second}),
            ),
            ("list", "nofy_project_list", json!({})),
        ] {
            if tool_result(&request, id).is_none() {
                return Ok(tool_call(id, name, args));
            }
        }
        Ok(ModelResponse {
            output: "candidate-authoring-complete".into(),
            ..Default::default()
        })
    }
}
struct CandidateScriptFactory(Arc<Mutex<BTreeMap<String, Value>>>);
impl ModuleFactory for CandidateScriptFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            factory: "host.candidate_script_model".into(),
            revision: "1".into(),
            kind: ModuleKind::Model,
            config_schema: json!({"type":"object","additionalProperties":false}),
            input_schema: None,
            output_schema: None,
            dependencies: BTreeMap::new(),
            required_capabilities: Default::default(),
        }
    }
    fn build(
        &self,
        _: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, RuntimeError> {
        Ok(ModuleInstance::Model(Arc::new(CandidateScriptModel(
            Arc::clone(&self.0),
        ))))
    }
}

#[tokio::test]
async fn in_process_candidate_authoring_preserves_checked_identity_and_activation_boundary() {
    verify_candidate_authoring(false).await;
}

#[tokio::test]
async fn compact_release_view_keeps_exact_receipt_through_agent_execution() {
    verify_candidate_authoring(true).await;
}

async fn verify_candidate_authoring(projected: bool) {
    use nofy_agent_runtime::system::{SystemDocument, content_digest};
    let dir = private_tempdir();
    let evidence = Arc::new(Mutex::new(BTreeMap::new()));
    let mut reg = native::registry(Arc::new(NoCredentials)).unwrap();
    reg.register_factory(Arc::new(CandidateScriptFactory(Arc::clone(&evidence))))
        .unwrap();

    // Obtain the host-approved model definition through the same project renderer.
    let kinds = reg
        .descriptors()
        .into_iter()
        .map(|d| {
            (
                d.factory,
                serde_json::to_value(d.kind)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_owned(),
            )
        })
        .collect();
    let mut draft = nofy_agent_project::Source::empty("main", "candidate").unwrap();
    let ops = serde_json::from_value::<Vec<nofy_protocol::PatchOp>>(candidate_module_ops(
        "first candidate",
    ))
    .unwrap();
    nofy_agent_project::patch(&mut draft, &ops, &kinds, |_, _, _| unreachable!()).unwrap();
    let doc: SystemDocument =
        serde_json::from_value(nofy_agent_project::build_document(&draft, &kinds).unwrap())
            .unwrap();
    let pin = content_digest(
        doc.modules
            .iter()
            .find(|m| m.factory == "host.candidate_script_model")
            .unwrap(),
    )
    .unwrap();

    let kernel = ServerBuilder::new(dir.path(), auth())
        .with_registry(reg)
        .build()
        .await
        .unwrap();
    let server = serve(kernel.router()).await;
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let worker_kernel = kernel.clone();
    let worker =
        tokio::spawn(async move { worker_kernel.run_worker(worker_stop, 2).await.unwrap() });
    let r = |id: &str| json!({"id":id,"version":"1"});
    let root = json!({"schema_version":1,"name":"builder","modules":[
        {"reference":r("model"),"factory":"host.candidate_script_model","config":{}},
        {"reference":r("prompt"),"factory":"prompt.static","config":{"text":"Build a candidate."}},
        {"reference":r("sdk"),"factory":"tool.kernel_sdk","config":{
            "allow_operations":["project.create","project.patch","project.list","release.check","release.deploy"],
            "compact_release_model_view":projected,
            "build_targets":[{"project_id":"candidate","system":"candidate","mutable_factories":["prompt.static"],"pinned_module_digests":[pin]}]
        }}
    ],"programs":{"main":{"kind":"agent","definition":{"name":"main","model":r("model"),"prompt":r("prompt"),"tool_packs":[r("sdk")],"settings":{"max_steps":32}}}}});
    let (status, deployed) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/releases/deploy",
        json!({"mode":"activate","source":{"document":root}}),
    )
    .await;
    assert_eq!(status, 200, "{deployed}");
    let (status, launched)=req(&server,reqwest::Method::POST,"/api/v1/runs",json!({"run_id":"builder-run","thread_id":"builder-thread","system":"builder","program":"main","text":if projected {"build projected"} else {"build"}})).await;
    assert!(matches!(status, 200 | 202), "{launched}");
    let result = wait_run_result(&server, "builder-run").await;
    assert_eq!(result["status"], "completed", "{result}");
    let (first, second) = {
        let results = evidence.lock().unwrap();
        for (id, marker) in [
            ("foreign", "build_project_denied"),
            ("stale", "release_digest_changed"),
            ("activate", "build_activation_denied"),
        ] {
            assert!(
                results[id].to_string().contains(marker)
                    || (matches!(id, "activate" | "forge_suite")
                        && results[id].to_string().contains("invalid tool arguments")),
                "{id}: {}",
                results[id]
            );
        }
        assert!(unwrap_tool_ok(&results["check1"]).get("bundle").is_none());
        assert!(unwrap_tool_ok(&results["check1"])["modules"].is_array());
        if projected {
            for id in ["check2", "publish"] {
                let value = unwrap_tool_ok(&results[id]);
                assert!(
                    value["bundle"]["document"]["modules"].is_array(),
                    "{id}: full receipt missing"
                );
                let model_view = serde_json::to_string(&results[id]["model_output"]).unwrap();
                assert!(model_view.contains("compact_release_receipt"));
                assert!(model_view.contains("full_bundle_retained"));
                assert!(
                    !model_view.contains("improved candidate"),
                    "{id}: raw source entered model view"
                );
            }
        }
        let first = unwrap_tool_ok(&results["check1"])["release"].clone();
        let second = unwrap_tool_ok(&results["check2"])["release"].clone();
        assert!(first.is_string() && second.is_string(), "{results:?}");
        assert_ne!(first, second);
        let published = unwrap_tool_ok(&results["publish"]);
        let replay = unwrap_tool_ok(&results["publish_again"]);
        assert_eq!(published["release"], second);
        assert_eq!(published["created_revision"], replay["created_revision"]);
        assert_eq!(
            unwrap_tool_ok(&results["list"])["projects"][0]["project_id"],
            "candidate"
        );
        (first, second)
    };
    let (status, active) = req(
        &server,
        reqwest::Method::GET,
        "/api/v1/releases?view=active&system=candidate",
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{active}");
    assert!(active["active"].is_null(), "{active}");
    let (status, all) = req(
        &server,
        reqwest::Method::GET,
        "/api/v1/releases?view=publications&system=candidate",
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{all}");
    let list = all["publications"].as_array().unwrap();
    assert_eq!(list.len(), 1, "{all}");
    assert_eq!(list[0]["release"], second);
    assert_ne!(list[0]["release"], first);
    stop.cancel();
    worker.await.unwrap();
}

fn run_evolution_script(request: &ModelRequest) -> ModelResponse {
    let resume = request.messages.iter().find_map(|message| {
        let text = match message {
            Message::User { content } => Some(content.as_str()),
            Message::UserParts { content } => content.iter().find_map(|p| match p {
                nofy_agent_runtime::InputPart::Text { text } => Some(text.as_str()),
                _ => None,
            }),
            _ => None,
        }?;
        serde_json::from_str::<Value>(text)
            .ok()
            .filter(|v| v.get("replay").is_some())
    });
    if let Some(resume) = resume {
        let replay = &resume["replay"];
        for (id, name, args) in [
            (
                "recovered_eval",
                "nofy_eval_run",
                json!({"eval_id":"2","system":"candidate","program":"main","candidate_release":replay["release"],"cases":[]}),
            ),
            (
                "recovered_gate",
                "nofy_gate_promote",
                json!({"system":"candidate","candidate_release":replay["release"],"eval_id":replay["eval_id"],"expected_revision":replay["baseline_generation"]}),
            ),
            (
                "recovered_export",
                "nofy_release_inspect",
                json!({"release":replay["release"],"view":"deployment"}),
            ),
        ] {
            if tool_result(request, id).is_none() {
                return tool_call(id, name, args);
            }
        }
        return ModelResponse {
            output: "campaign-recovered".into(),
            ..Default::default()
        };
    }
    let value = |id: &str, field: &str| {
        tool_result(request, id)
            .map(|v| unwrap_tool_ok(&v)[field].clone())
            .unwrap_or(Value::Null)
    };
    let project = json!({"project_id":"candidate"});
    let steps = [
        ("describe", "nofy_describe", json!({})),
        (
            "create",
            "nofy_project_create",
            json!({"project_id":"candidate","agent":"main"}),
        ),
        (
            "patch1",
            "nofy_project_patch",
            json!({"project_id":"candidate","ops":candidate_module_ops("first candidate")}),
        ),
        ("check1", "nofy_release_check", json!({"source":project})),
        (
            "publish1",
            "nofy_release_deploy",
            json!({"mode":"publish","source":project,"expected_release":value("check1","release")}),
        ),
        (
            "forge_suite",
            "nofy_eval_run",
            json!({"eval_id":"1","system":"candidate","program":"main","candidate_release":value("publish1","release"),"cases":[{"id":"fake"}]}),
        ),
        (
            "eval1",
            "nofy_eval_run",
            json!({"eval_id":"1","system":"candidate","program":"main","candidate_release":value("publish1","release"),"cases":[]}),
        ),
        (
            "inspect1",
            "nofy_eval_inspect",
            json!({"eval_id":value("eval1","eval_id"),"wait_ms":10000}),
        ),
        (
            "failed_gate",
            "nofy_gate_promote",
            json!({"system":"candidate","candidate_release":value("publish1","release"),"eval_id":value("eval1","eval_id"),"expected_revision":value("eval1","baseline_generation")}),
        ),
        (
            "patch2",
            "nofy_project_patch",
            json!({"project_id":"candidate","ops":candidate_module_ops("improved candidate")}),
        ),
        ("check2", "nofy_release_check", json!({"source":project})),
        (
            "publish2",
            "nofy_release_deploy",
            json!({"mode":"publish","source":project,"expected_release":value("check2","release")}),
        ),
        (
            "reuse_round",
            "nofy_eval_run",
            json!({"eval_id":"1","system":"candidate","program":"main","candidate_release":value("publish2","release"),"cases":[]}),
        ),
        (
            "eval2",
            "nofy_eval_run",
            json!({"eval_id":"2","system":"candidate","program":"main","candidate_release":value("publish2","release"),"cases":[]}),
        ),
        (
            "eval2_retry",
            "nofy_eval_run",
            json!({"eval_id":"2","system":"candidate","program":"main","candidate_release":value("publish2","release"),"cases":[]}),
        ),
        (
            "inspect2",
            "nofy_eval_inspect",
            json!({"eval_id":value("eval2","eval_id"),"wait_ms":10000}),
        ),
        (
            "gate2",
            "nofy_gate_promote",
            json!({"system":"candidate","candidate_release":value("publish2","release"),"eval_id":value("eval2","eval_id"),"expected_revision":value("eval2","baseline_generation")}),
        ),
        (
            "gate_status",
            "nofy_gate_status",
            json!({"gate_id":value("gate2","gate_id"),"wait_ms":10000}),
        ),
        (
            "gate_retry",
            "nofy_gate_promote",
            json!({"system":"candidate","candidate_release":value("publish2","release"),"eval_id":value("eval2","eval_id"),"expected_revision":value("eval2","baseline_generation")}),
        ),
        (
            "patch3",
            "nofy_project_patch",
            json!({"project_id":"candidate","ops":candidate_module_ops("regressed candidate")}),
        ),
        ("check3", "nofy_release_check", json!({"source":project})),
        (
            "publish3",
            "nofy_release_deploy",
            json!({"mode":"publish","source":project,"expected_release":value("check3","release")}),
        ),
        (
            "eval3",
            "nofy_eval_run",
            json!({"eval_id":"3","system":"candidate","program":"main","candidate_release":value("publish3","release"),"cases":[]}),
        ),
        (
            "inspect3",
            "nofy_eval_inspect",
            json!({"eval_id":value("eval3","eval_id"),"wait_ms":10000}),
        ),
        (
            "gate3_denied",
            "nofy_gate_promote",
            json!({"system":"candidate","candidate_release":value("publish3","release"),"eval_id":value("eval3","eval_id"),"expected_revision":value("eval3","baseline_generation")}),
        ),
        (
            "patch4",
            "nofy_project_patch",
            json!({"project_id":"candidate","ops":candidate_module_ops("improved candidate guard-bad")}),
        ),
        ("check4", "nofy_release_check", json!({"source":project})),
        (
            "publish4",
            "nofy_release_deploy",
            json!({"mode":"publish","source":project,"expected_release":value("check4","release")}),
        ),
        (
            "eval4",
            "nofy_eval_run",
            json!({"eval_id":"4","system":"candidate","program":"main","candidate_release":value("publish4","release"),"cases":[]}),
        ),
        (
            "inspect4",
            "nofy_eval_inspect",
            json!({"eval_id":value("eval4","eval_id"),"wait_ms":10000}),
        ),
        (
            "gate4",
            "nofy_gate_promote",
            json!({"system":"candidate","candidate_release":value("publish4","release"),"eval_id":value("eval4","eval_id"),"expected_revision":value("eval4","baseline_generation")}),
        ),
        (
            "guard_failed",
            "nofy_gate_status",
            json!({"gate_id":value("gate4","gate_id"),"wait_ms":10000}),
        ),
        (
            "export_denied",
            "nofy_release_inspect",
            json!({"release":value("publish3","release"),"view":"deployment"}),
        ),
        (
            "export_accepted",
            "nofy_release_inspect",
            json!({"release":value("publish2","release"),"view":"deployment"}),
        ),
        (
            "round_limit",
            "nofy_eval_run",
            json!({"eval_id":"5","system":"candidate","program":"main","candidate_release":value("publish4","release"),"cases":[]}),
        ),
    ];
    for (id, tool, args) in steps {
        if tool_result(request, id).is_none() {
            return tool_call(id, tool, args);
        }
    }
    ModelResponse {
        output: "evolution-script-complete".into(),
        ..Default::default()
    }
}

async fn build_campaign_host(
    builder: ServerBuilder,
    urls: Option<(&str, &str)>,
) -> nofy_server::KernelHost {
    #[cfg(all(feature = "network-runtime-storage", feature = "network-eval-storage"))]
    let builder = if let Some((runtime, eval)) = urls {
        builder
            .with_runtime_database(runtime.to_owned())
            .with_eval_backend(Arc::new(
                nofy_agent_eval::NetworkEvalBackend::connect(eval)
                    .await
                    .unwrap(),
            ))
    } else {
        builder
    };
    #[cfg(not(all(feature = "network-runtime-storage", feature = "network-eval-storage")))]
    assert!(urls.is_none());
    builder.build().await.unwrap()
}

#[tokio::test]
async fn trusted_evolution_campaign_and_independent_release_handoff() {
    run_evolution_campaign(None).await;
}

#[cfg(all(feature = "network-runtime-storage", feature = "network-eval-storage"))]
#[tokio::test]
#[ignore = "requires independent disposable PostgreSQL runtime and Eval databases"]
async fn postgres_trusted_evolution_campaign_and_independent_release_handoff() {
    let rt = std::env::var("NOFY_TEST_RSI_POSTGRES_RUNTIME_URL").unwrap();
    let ev = std::env::var("NOFY_TEST_RSI_POSTGRES_EVAL_URL").unwrap();
    run_evolution_campaign(Some((&rt, &ev))).await;
}
#[cfg(all(feature = "network-runtime-storage", feature = "network-eval-storage"))]
#[tokio::test]
#[ignore = "requires independent disposable MySQL runtime and Eval databases"]
async fn mysql_trusted_evolution_campaign_and_independent_release_handoff() {
    let rt = std::env::var("NOFY_TEST_RSI_MYSQL_RUNTIME_URL").unwrap();
    let ev = std::env::var("NOFY_TEST_RSI_MYSQL_EVAL_URL").unwrap();
    run_evolution_campaign(Some((&rt, &ev))).await;
}

async fn run_evolution_campaign(urls: Option<(&str, &str)>) {
    use nofy_agent_runtime::system::{SystemDocument, content_digest};
    let dir = private_tempdir();
    let evidence = Arc::new(Mutex::new(BTreeMap::new()));
    let mut reg = native::registry(Arc::new(NoCredentials)).unwrap();
    reg.register_factory(Arc::new(CandidateScriptFactory(Arc::clone(&evidence))))
        .unwrap();
    let kinds = reg
        .descriptors()
        .into_iter()
        .map(|d| {
            (
                d.factory,
                serde_json::to_value(d.kind)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_owned(),
            )
        })
        .collect();
    let mut draft = nofy_agent_project::Source::empty("main", "candidate").unwrap();
    let ops = serde_json::from_value::<Vec<nofy_protocol::PatchOp>>(candidate_module_ops(
        "first candidate",
    ))
    .unwrap();
    nofy_agent_project::patch(&mut draft, &ops, &kinds, |_, _, _| unreachable!()).unwrap();
    let doc: SystemDocument =
        serde_json::from_value(nofy_agent_project::build_document(&draft, &kinds).unwrap())
            .unwrap();
    let pin = content_digest(
        doc.modules
            .iter()
            .find(|m| m.factory == "host.candidate_script_model")
            .unwrap(),
    )
    .unwrap();

    let profile:nofy_server::extensions::EvolutionProfile=serde_json::from_value(json!({
        "id":"campaign-one","system":"candidate","program":"main","round_limit":4,"allow_promotion":true,
        "cases":[{"id":"train-classify","input":"classify nominal input","assertions":{"expected_status":"completed","output_equals":"accepted"}}],
        "thresholds":{"min_pass_rate":1.0,"forbid_any_regression":true},
        "change_policy":{"forbid_new_resources":true},
        "guard_cases":[{"id":"held-out","input":"withheld guard input","assertions":{"expected_status":"completed","output_equals":"accepted"}}],
        "guard_thresholds":{"min_pass_rate":1.0}
    })).unwrap();
    let kernel = build_campaign_host(
        ServerBuilder::new(dir.path(), auth())
            .with_registry(reg)
            .with_evolution_profiles(vec![profile.clone()]),
        urls,
    )
    .await;
    let mut server = serve(kernel.router()).await;
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let worker_kernel = kernel.clone();
    let worker =
        tokio::spawn(async move { worker_kernel.run_worker(worker_stop, 4).await.unwrap() });
    let r = |id: &str| json!({"id":id,"version":"1"});
    let root = json!({"schema_version":1,"name":"optimizer","modules":[
        {"reference":r("model"),"factory":"host.candidate_script_model","config":{}},
        {"reference":r("prompt"),"factory":"prompt.static","config":{"text":"Construct an agent and improve it."}},
        {"reference":r("sdk"),"factory":"tool.kernel_sdk","config":{
            "allow_operations":["describe","project.create","project.patch","release.check","release.deploy","release.inspect","eval.run","eval.inspect","gate.promote","gate.status"],
            "build_targets":[{"project_id":"candidate","system":"candidate","evaluation_profile":"campaign-one","mutable_factories":["prompt.static"],"pinned_module_digests":[pin]}]
        }}
    ],"programs":{"main":{"kind":"agent","definition":{"name":"main","model":r("model"),"prompt":r("prompt"),"tool_packs":[r("sdk")],"settings":{"max_steps":64}}}}});
    let (status, deployed) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/releases/deploy",
        json!({"mode":"activate","source":{"document":root}}),
    )
    .await;
    assert_eq!(status, 200, "{deployed}");
    let (status,launched)=req(&server,reqwest::Method::POST,"/api/v1/runs",json!({"run_id":"optimizer-run","thread_id":"optimizer-thread","system":"optimizer","program":"main","text":"build the classifier"})).await;
    assert!(matches!(status, 200 | 202), "{launched}");
    let result = wait_run_result(&server, "optimizer-run").await;
    assert_eq!(result["status"], "completed", "{result}");
    let accepted = {
        let results = evidence.lock().unwrap();
        assert!(
            !results["describe"]
                .to_string()
                .contains("withheld guard input"),
            "{:?}",
            results["describe"]
        );
        for (id, marker) in [
            ("forge_suite", "evolution_suite_override"),
            ("failed_gate", "evolution_promotion_evidence"),
            ("reuse_round", "evolution_round_conflict"),
            ("gate3_denied", "evolution_promotion_evidence"),
            ("export_denied", "evolution_export_denied"),
            ("round_limit", "decimal round"),
        ] {
            assert!(
                results[id].to_string().contains(marker)
                    || (matches!(id, "activate" | "forge_suite")
                        && results[id].to_string().contains("invalid tool arguments")),
                "{id}: {}",
                results[id]
            );
        }
        for (id, verdict) in [
            ("inspect1", "rejected"),
            ("inspect2", "passed"),
            ("inspect3", "rejected"),
            ("inspect4", "passed"),
        ] {
            assert_eq!(
                unwrap_tool_ok(&results[id])["verdict"],
                verdict,
                "{id}: {}",
                results[id]
            );
        }
        assert_eq!(
            unwrap_tool_ok(&results["eval2"])["eval_id"],
            unwrap_tool_ok(&results["eval2_retry"])["eval_id"]
        );
        let gate = unwrap_tool_ok(&results["gate_status"]);
        assert_eq!(gate["state"], "accepted", "{gate}");
        assert!(gate.get("guard_diagnosis").is_none());
        assert_eq!(unwrap_tool_ok(&results["gate_retry"])["state"], "accepted");
        let accepted = unwrap_tool_ok(&results["publish2"])["release"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(gate["candidate_release"], accepted);
        assert_eq!(
            unwrap_tool_ok(&results["eval3"])["baseline_release"],
            accepted
        );
        assert_ne!(unwrap_tool_ok(&results["publish3"])["release"], accepted);
        let rollback = unwrap_tool_ok(&results["guard_failed"]);
        assert_eq!(rollback["state"], "rolled_back", "{rollback}");
        assert_eq!(
            rollback["rollback_receipt"]["active"]["release"], accepted,
            "{rollback}"
        );
        accepted
    };
    let (status, active) = req(
        &server,
        reqwest::Method::GET,
        "/api/v1/releases?view=active&system=candidate",
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{active}");
    assert_eq!(active["active"]["release"], accepted);
    let accepted_activation = active["active"].clone();
    let resume = {
        let results = evidence.lock().unwrap();
        let eval = unwrap_tool_ok(&results["eval2"]);
        json!({"replay":{"release":accepted,"eval_id":eval["eval_id"],"baseline_generation":eval["baseline_generation"]}}).to_string()
    };
    // Restart both Runtime and Eval owners. The source was edited after the
    // accepted gate; replay must use its durable identity, not current source.
    server.task.abort();
    let _ = (&mut server.task).await;
    drop(server);
    stop.cancel();
    worker.await.unwrap();
    drop(kernel);
    let mut reg = native::registry(Arc::new(NoCredentials)).unwrap();
    reg.register_factory(Arc::new(CandidateScriptFactory(Arc::clone(&evidence))))
        .unwrap();
    let kernel = build_campaign_host(
        ServerBuilder::new(dir.path(), auth())
            .with_registry(reg)
            .with_evolution_profiles(vec![profile]),
        urls,
    )
    .await;
    let server = serve(kernel.router()).await;
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let worker_kernel = kernel.clone();
    let worker =
        tokio::spawn(async move { worker_kernel.run_worker(worker_stop, 4).await.unwrap() });
    let (status,launched)=req(&server,reqwest::Method::POST,"/api/v1/runs",json!({"run_id":"optimizer-recovery","thread_id":"optimizer-recovery-thread","system":"optimizer","program":"main","text":resume})).await;
    assert!(matches!(status, 200 | 202), "{launched}");
    let recovered = wait_run_result(&server, "optimizer-recovery").await;
    assert_eq!(
        recovered["outcome"]["output"], "campaign-recovered",
        "{recovered}"
    );
    {
        let results = evidence.lock().unwrap();
        assert_eq!(
            unwrap_tool_ok(&results["recovered_eval"])["eval_id"],
            unwrap_tool_ok(&results["eval2"])["eval_id"]
        );
        assert_eq!(
            unwrap_tool_ok(&results["recovered_gate"])["gate_id"],
            unwrap_tool_ok(&results["gate2"])["gate_id"]
        );
        assert_eq!(
            unwrap_tool_ok(&results["recovered_gate"])["state"],
            "accepted"
        );
    }
    let (status, active) = req(
        &server,
        reqwest::Method::GET,
        "/api/v1/releases?view=active&system=candidate",
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{active}");
    assert_eq!(
        active["active"], accepted_activation,
        "replay must not reactivate"
    );
    // The mutable project now contains a later rejected/rolled-back candidate.
    // Export the exact accepted release, then install on a clean second Host.
    let (status, deployment) = req(
        &server,
        reqwest::Method::GET,
        &format!("/api/v1/releases/{accepted}?view=deployment"),
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{deployment}");
    assert_eq!(deployment["system"]["digest"], accepted);
    assert_eq!(
        unwrap_tool_ok(&evidence.lock().unwrap()["export_accepted"]),
        &deployment
    );

    let target_dir = private_tempdir();
    let mut target_registry = native::registry(Arc::new(NoCredentials)).unwrap();
    target_registry
        .register_factory(Arc::new(CandidateScriptFactory(Arc::new(Mutex::new(
            BTreeMap::new(),
        )))))
        .unwrap();
    let target_kernel = ServerBuilder::new(target_dir.path(), auth())
        .with_registry(target_registry)
        .build()
        .await
        .unwrap();
    let target_server = serve(target_kernel.router()).await;
    let (status, published) = req(
        &target_server,
        reqwest::Method::POST,
        "/api/v1/releases/deploy",
        json!({"mode":"publish","expected_release":accepted,"source":{"document":deployment}}),
    )
    .await;
    assert_eq!(status, 200, "{published}");
    assert_eq!(published["release"], accepted);
    let (status, active) = req(
        &target_server,
        reqwest::Method::GET,
        "/api/v1/releases?view=active&system=candidate",
        Value::Null,
    )
    .await;
    assert_eq!(status, 200);
    assert!(active["active"].is_null());
    let (status,activation)=req(&target_server,reqwest::Method::POST,"/api/v1/releases/deploy",json!({"mode":"activate","expected_release":accepted,"source":{"release":accepted},"expected_revision":"0"})).await;
    assert_eq!(status, 200, "{activation}");
    assert_eq!(activation["release"], accepted);
    let target_stop = CancellationToken::new();
    let target_worker_stop = target_stop.clone();
    let target_worker = tokio::spawn(async move {
        target_kernel
            .run_worker(target_worker_stop, 2)
            .await
            .unwrap()
    });
    let (status,launched)=req(&target_server,reqwest::Method::POST,"/api/v1/runs",json!({"run_id":"independent","thread_id":"independent-thread","system":"candidate","text":"classify previously unseen input"})).await;
    assert!(matches!(status, 200 | 202), "{launched}");
    let result = wait_run_result(&target_server, "independent").await;
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(result["outcome"]["output"], "accepted", "{result}");
    target_stop.cancel();
    target_worker.await.unwrap();
    stop.cancel();
    worker.await.unwrap();
}

// Authoring-enabled optimizer is itself subject to Eval and withheld guard.
struct CaseSetup {
    profile: nofy_server::extensions::EvolutionProfile,
    seeds: std::sync::atomic::AtomicUsize,
}
#[async_trait::async_trait]
impl nofy_server::case_host::CaseHostSetup for CaseSetup {
    fn identity(&self) -> &str {
        "kernel-sdk-child-campaign-fixture/v1"
    }
    fn registry(&self) -> nofy_agent_host::Result<Option<ModuleRegistry>> {
        let mut registry = native::registry(Arc::new(NoCredentials))?;
        registry.register_factory(Arc::new(CandidateScriptFactory(Arc::new(Mutex::new(
            BTreeMap::new(),
        )))))?;
        Ok(Some(registry))
    }
    fn evolution_profiles(&self) -> Vec<nofy_server::extensions::EvolutionProfile> {
        vec![self.profile.clone()]
    }
    async fn seed(&self, _: &nofy_server::KernelHost) -> nofy_agent_host::Result<()> {
        self.seeds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test]
async fn isolated_optimizer_eval_and_guard_recover_exact_authority() {
    run_isolated_optimizer(None, false).await;
}
#[cfg(all(feature = "network-runtime-storage", feature = "network-eval-storage"))]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL runtime and Eval databases"]
async fn postgres_isolated_optimizer_eval_and_guard_recover_exact_authority() {
    let rt = std::env::var("NOFY_TEST_CASE_HOST_POSTGRES_RUNTIME_URL").unwrap();
    let ev = std::env::var("NOFY_TEST_CASE_HOST_POSTGRES_EVAL_URL").unwrap();
    run_isolated_optimizer(Some((&rt, &ev)), false).await;
}
#[cfg(all(feature = "network-runtime-storage", feature = "network-eval-storage"))]
#[tokio::test]
#[ignore = "requires disposable MySQL runtime and Eval databases"]
async fn mysql_isolated_optimizer_eval_and_guard_recover_exact_authority() {
    let rt = std::env::var("NOFY_TEST_CASE_HOST_MYSQL_RUNTIME_URL").unwrap();
    let ev = std::env::var("NOFY_TEST_CASE_HOST_MYSQL_EVAL_URL").unwrap();
    run_isolated_optimizer(Some((&rt, &ev)), false).await;
}

// Explicit Linux process-isolation acceptance test. Unlike the portable
// in-process matrix, this test requires a functioning real sandbox daemon.
#[tokio::test]
#[ignore = "requires real nofy-sandbox helper and Python 3 on Linux; other platforms assert explicit refusal"]
async fn isolated_workspace_verifier_observes_retained_candidate() {
    run_isolated_optimizer(None, true).await;
}

async fn run_isolated_optimizer(urls: Option<(&str, &str)>, verify_workspace: bool) {
    use nofy_agent_eval::{CaseHostProvider, CaseHostRequest, EvalCaseSpec};
    use nofy_agent_runtime::{
        supervisor::jobs::ManagedRunRequest,
        system::{SystemDocument, content_digest},
    };
    use nofy_server::case_host::{IndependentCaseBlueprint, IndependentCaseHostProvider};
    let parent_dir = private_tempdir();
    let case_dir = private_tempdir();
    let cases_root = if verify_workspace {
        parent_dir.path().join("eval").join("case-hosts")
    } else {
        case_dir.path().to_owned()
    };
    let mut registry = native::registry(Arc::new(NoCredentials)).unwrap();
    registry
        .register_factory(Arc::new(CandidateScriptFactory(Arc::new(Mutex::new(
            BTreeMap::new(),
        )))))
        .unwrap();
    let kinds = registry
        .descriptors()
        .into_iter()
        .map(|d| {
            (
                d.factory,
                serde_json::to_value(d.kind)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_owned(),
            )
        })
        .collect();
    let mut draft = nofy_agent_project::Source::empty("main", "candidate").unwrap();
    let ops = serde_json::from_value::<Vec<nofy_protocol::PatchOp>>(candidate_module_ops(
        "first candidate",
    ))
    .unwrap();
    nofy_agent_project::patch(&mut draft, &ops, &kinds, |_, _, _| unreachable!()).unwrap();
    let target_doc: SystemDocument =
        serde_json::from_value(nofy_agent_project::build_document(&draft, &kinds).unwrap())
            .unwrap();
    let target_pin = content_digest(
        target_doc
            .modules
            .iter()
            .find(|m| m.factory == "host.candidate_script_model")
            .unwrap(),
    )
    .unwrap();
    let inner_profile = serde_json::from_value(json!({
        "id":"campaign-one","system":"candidate","program":"main","round_limit":4,"allow_promotion":true,
        "cases":[{"id":"train-classify","input":"classify nominal input","assertions":{"expected_status":"completed","output_equals":"accepted"}}],
        "thresholds":{"min_pass_rate":1.0,"forbid_any_regression":true},
        "change_policy":{"forbid_new_resources":true},
        "guard_cases":[{"id":"held-out","input":"withheld guard input","assertions":{"expected_status":"completed","output_equals":"accepted"}}],
        "guard_thresholds":{"min_pass_rate":1.0}
    })).unwrap();
    let setup = Arc::new(CaseSetup {
        profile: inner_profile,
        seeds: std::sync::atomic::AtomicUsize::new(0),
    });
    let r = |id: &str| json!({"id":id,"version":"1"});
    let raw = json!({"schema_version":1,"name":"optimizer","modules":[
        {"reference":r("model"),"factory":"host.candidate_script_model","config":{}},
        {"reference":r("prompt"),"factory":"prompt.static","config":{"text":"Construct an agent and improve it."}},
        {"reference":r("sdk"),"factory":"tool.kernel_sdk","config":{
            "allow_operations":["describe","project.create","project.patch","release.check","release.deploy","release.inspect","eval.run","eval.inspect","gate.promote","gate.status"],
            "build_targets":[{"project_id":"candidate","system":"candidate","evaluation_profile":"campaign-one","mutable_factories":["prompt.static"],"pinned_module_digests":[target_pin]}]
        }}
    ],"programs":{"main":{"kind":"agent","definition":{"name":"main","model":r("model"),"prompt":r("prompt"),"tool_packs":[r("sdk")],"settings":{"max_steps":64}}}}});
    let doc: SystemDocument = serde_json::from_value(raw.clone()).unwrap();
    let mut pins = std::collections::BTreeSet::from([target_pin]);
    for m in &doc.modules {
        if m.factory != "prompt.static" {
            pins.insert(content_digest(m).unwrap());
        }
    }
    let provider = Arc::new(
        IndependentCaseHostProvider::new(
            cases_root.clone(),
            IndependentCaseBlueprint {
                pinned_module_digests: pins,
                allow_prompt_changes: true,
                native_budget_ceiling: None,
                leaf_process: None,
                structure: None,
            },
            setup.clone(),
        )
        .unwrap(),
    );
    let parent = build_campaign_host(
        ServerBuilder::new(parent_dir.path(), auth())
            .with_registry(registry)
            .with_evolution_profiles(vec![setup.profile.clone()])
            .with_case_host_provider(provider.clone()),
        urls,
    )
    .await;
    let inner_gate_id = setup.profile.gate_id_for_round(2).unwrap();
    let server = serve(parent.router()).await;
    let (status, created) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/projects",
        json!({"project_id":"candidate","agent":"main"}),
    )
    .await;
    assert!(matches!(status, 200 | 201), "{created}");
    let (status, base) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/releases/deploy",
        json!({"mode":"activate","source":{"document":raw}}),
    )
    .await;
    assert_eq!(status, 200, "{base}");
    let mut variant = doc;
    variant
        .modules
        .iter_mut()
        .find(|m| m.factory == "prompt.static")
        .unwrap()
        .config = json!({"text":"Construct an agent and improve it using trusted evidence."});
    let (status, cand) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/releases/deploy",
        json!({"mode":"publish","source":{"document":variant}}),
    )
    .await;
    assert_eq!(status, 200, "{cand}");
    let mut case: EvalCaseSpec = serde_json::from_value(
        json!({"id":"self-train","input":"build classifier {{workspace}}","timeout_ms":90000,
         "workspace":{"files":{"source.txt":"original","test.txt":"protected"},"readonly_paths":["test.txt"]},
         "assertions":{"expected_status":"completed","output_equals":"evolution-script-complete","case_gate":{"gate_id":inner_gate_id,"system":"candidate"}}}),
    )
    .unwrap();
    if verify_workspace {
        case.verifier = Some(serde_json::from_value(json!({
            "program":"python3", "processes":"single", "timeout_ms":15000,
            "args":["-I","-B","-c","from pathlib import Path; import os; p=Path(os.environ['NOFY_EVAL_WORKSPACE']); assert (p/'source.txt').read_text()=='candidate-repair'; assert (p/'test.txt').read_text()=='protected'; print('{}')"]
        })).unwrap());
    }
    let eval = json!({"eval_id":"outer-self","system":"optimizer","program":"main","candidate_release":cand["release"],"baseline_release":base["release"],
        "cases":[case],"case_host":provider.profile(),"use_baseline_cache":false,"thresholds":{"min_pass_rate":1.0,"forbid_any_regression":true}});
    let mut invalid = eval.clone();
    invalid["case_host"] = json!("not-installed");
    let (status, denied) = req(&server, reqwest::Method::POST, "/api/v1/evals", invalid).await;
    assert_eq!(status, 422, "{denied}");
    assert!(denied.to_string().contains("profile is not installed"));
    let mut shared = eval.clone();
    shared.as_object_mut().unwrap().remove("case_host");
    let (status, denied) = req(&server, reqwest::Method::POST, "/api/v1/evals", shared).await;
    assert_eq!(status, 422, "{denied}");
    assert!(denied.to_string().contains("case_gate assertions require"));

    // Simulate recovery after the candidate Host completed but before the parent
    // Eval persisted case evidence. The identical authority must not run twice.
    let bundle = parent
        .control()
        .export(cand["release"].as_str().unwrap())
        .await
        .unwrap();
    let request = CaseHostRequest::new(
        provider.profile(),
        "outer-self",
        "candidate",
        "self-train",
        "main",
        &content_digest(&case).unwrap(),
        &bundle,
        90000,
    )
    .unwrap()
    .with_workspace(case.workspace.as_ref())
    .unwrap();
    let evidence = request.evidence().clone();
    let mut lease = provider.open(request.clone()).await.unwrap();
    assert!(
        provider.open(request.clone()).await.is_err(),
        "concurrent case authority opened"
    );
    let ws = lease.workspace().unwrap();
    let workspace_root = ws.root().to_owned();
    let workspace_identity = ws.durable_identity().unwrap().to_owned();
    let bound_input = json!(format!(
        "build classifier {}",
        workspace_root.to_str().unwrap()
    ));
    let compiled = bundle.restore(lease.context().registry()).unwrap();
    let run_id = evidence.run_id();
    lease
        .context()
        .supervisor()
        .submit_managed(
            ManagedRunRequest {
                approval_mode: None,
                run_id: run_id.clone(),
                thread_id: evidence.thread_id(),
                system: "optimizer".into(),
                release: bundle.digest.clone(),
                program: "main".into(),
                input: nofy_agent_eval::spec::parse_case_input(Some(&bound_input)).unwrap(),
                parameters: None,
            },
            &compiled,
        )
        .await
        .unwrap();
    lease.context().wake().notify_one();
    tokio::time::timeout(Duration::from_secs(90), async {
        loop {
            if let Some(job) = lease
                .context()
                .runtime_queries()
                .managed_run(&run_id)
                .await
                .unwrap()
            {
                if job.status == nofy_agent_runtime::supervisor::jobs::JobStatus::Closed {
                    break;
                }
                assert_ne!(
                    job.status,
                    nofy_agent_runtime::supervisor::jobs::JobStatus::Failed
                );
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    let execution = lease
        .context()
        .history()
        .execution_record(&run_id)
        .await
        .unwrap();
    let pre_trace = nofy_agent_eval::trace::extract_run_trace_with_evidence(
        lease.context().history(),
        &run_id,
        execution.as_ref(),
        0,
        true,
    )
    .await
    .unwrap();
    let pre_recovery = pre_trace.root_evidence_digest.clone().unwrap();
    lease.quiesce().await.unwrap();
    // Emulate the terminal candidate's modified file at the parent receipt
    // failure boundary. Recovery must preserve those bytes, not seed anew.
    std::fs::write(workspace_root.join("source.txt"), "candidate-repair").unwrap();
    assert!(
        provider.open(request.clone()).await.is_err(),
        "case observation lost its authority fence"
    );
    let pre_verifier = if let Some(spec) = case.verifier.as_ref() {
        let parent_eval = nofy_agent_eval::EvalStore::open(parent_dir.path()).unwrap();
        let agent = nofy_agent_eval::verifier::VerifierAgentContext {
            case_id: case.id.clone(),
            run_id: run_id.clone(),
            status: pre_trace.status.clone(),
            output: pre_trace.output.clone(),
            structured_output: pre_trace.structured_output.clone(),
        };
        let (outcome, receipt) = lease
            .verify_case(
                &parent.context(),
                parent_eval.scratch_dir(),
                spec,
                &agent,
                &pre_recovery,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        if nofy_sandbox::platform_supported() {
            assert!(outcome.passed, "{outcome:?}");
        } else {
            assert!(
                !outcome.passed && outcome.isolation_unavailable,
                "{outcome:?}"
            );
        }
        std::fs::write(
            workspace_root.join("source.txt"),
            "changed-after-verification",
        )
        .unwrap();
        assert!(
            lease
                .verify_case(
                    &parent.context(),
                    parent_eval.scratch_dir(),
                    spec,
                    &agent,
                    &pre_recovery,
                    CancellationToken::new()
                )
                .await
                .is_err()
        );
        // Revert the test's deliberate corruption. The parent sees exactly
        // the snapshot previously verified, and must reuse its receipt.
        std::fs::write(workspace_root.join("source.txt"), "candidate-repair").unwrap();
        Some(receipt)
    } else {
        None
    };
    let forged = nofy_agent_eval::CaseGateAssertion {
        gate_id: "forged-receipt".into(),
        system: "candidate".into(),
    };
    assert!(!lease.observe_gate(&forged).await.unwrap().passed);
    lease.close().await.unwrap();

    // Synthetic SQLite-only fault: the terminal candidate can freeze its
    // score, but the first parent Eval row cannot commit. Recovery must
    // restore the exact projection without reopening its worker, rather
    // than re-scoring from a mutable child or advancing any child effect.
    let gap = verify_workspace && urls.is_none() && nofy_sandbox::platform_supported();
    let parent_eval_path = parent_dir.path().join("eval/eval.sqlite");
    let score_path = parent_dir
        .path()
        .join("eval/case-admission-intents")
        .join(format!("{}.score", evidence.authority));
    fn projection_ddl(db: &std::path::Path, sql: &str) {
        let conn =
            rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
                .unwrap();
        conn.busy_timeout(Duration::from_secs(5)).unwrap();
        conn.execute_batch(sql).unwrap();
    }
    if gap {
        assert!(!score_path.exists());
        projection_ddl(
            &parent_eval_path,
            concat!(
                "CREATE TRIGGER nofy_test_hold_projection BEFORE INSERT ON eval_case_results ",
                "WHEN NEW.eval_id='outer-self' AND NEW.arm='candidate' ",
                "BEGIN SELECT RAISE(ABORT,'synthetic projection unavailable'); END;",
            ),
        );
    }
    let (status, receipt) = req(&server, reqwest::Method::POST, "/api/v1/evals", eval).await;
    assert_eq!(status, 202, "{receipt}");
    let stop = CancellationToken::new();
    let worker = tokio::spawn({
        let host = parent.clone();
        let token = stop.clone();
        async move { host.run_worker(token, 4).await.unwrap() }
    });
    let sentinel = cases_root
        .join(&evidence.authority)
        .join("host/loader/process-sessions/projection-gap-sentinel.json");
    if gap {
        tokio::time::timeout(Duration::from_secs(120), async {
            while !score_path.is_file() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("independent candidate failed to freeze score before projecting it");
        let conn = rusqlite::Connection::open_with_flags(
            &parent_eval_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let rows:i64=conn.query_row("SELECT COUNT(*) FROM eval_case_results WHERE eval_id='outer-self' AND arm='candidate'",[],|row|row.get(0)).unwrap();
        assert_eq!(rows, 0, "the synthetic projection failure did not occur");
        drop(conn);
        // A normal Loader startup would read this invalid synthetic
        // record. Frozen-score recovery must never reopen that Host.
        std::fs::write(&sentinel, b"test-only sentinel: never reopen child").unwrap();
        projection_ddl(&parent_eval_path, "DROP TRIGGER nofy_test_hold_projection;");
    }
    let mut report = Value::Null;
    tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            let (status, d) = req(
                &server,
                reqwest::Method::GET,
                "/api/v1/evals/outer-self?wait_ms=10000",
                Value::Null,
            )
            .await;
            assert_eq!(status, 200, "{d}");
            report = d;
            if !matches!(report["verdict"].as_str(), Some("queued" | "running")) {
                break;
            }
        }
    })
    .await
    .unwrap();
    if verify_workspace && !nofy_sandbox::platform_supported() {
        assert_eq!(report["verdict"], "rejected", "{report}");
        let (_, cases) = req(
            &server,
            reqwest::Method::GET,
            "/api/v1/evals/outer-self?include_cases=true",
            Value::Null,
        )
        .await;
        assert_eq!(cases["cases"][0]["failure_class"], "isolation_unavailable");
        assert_eq!(cases["cases"][0]["verifier"]["isolation_unavailable"], true);
        assert_eq!(
            cases["cases"][0]["case_verifier_evidence"].as_str(),
            pre_verifier.as_deref()
        );
        stop.cancel();
        worker.await.unwrap();
        return;
    }
    assert_eq!(report["verdict"], "passed", "{report}");
    let frozen: Value =
        serde_json::from_slice(&std::fs::read(&score_path).expect("paired scores must be frozen"))
            .unwrap();
    assert_eq!(
        frozen["result"]["case_evidence"]["authority"],
        evidence.authority
    );
    if gap {
        let result: nofy_agent_eval::CaseExecutionResult =
            serde_json::from_value(frozen["result"].clone()).unwrap();
        let store = nofy_agent_eval::EvalStore::open(parent_dir.path()).unwrap();
        let projected = store
            .load_case_results("outer-self", "candidate")
            .await
            .unwrap();
        assert_eq!(
            projected.get(&result.case_id),
            Some(&result),
            "projection must replay exact frozen score"
        );
        assert_eq!(
            std::fs::read(&sentinel).unwrap(),
            b"test-only sentinel: never reopen child"
        );
        std::fs::remove_file(&sentinel).unwrap();
    }

    let (_, cases) = req(
        &server,
        reqwest::Method::GET,
        "/api/v1/evals/outer-self?include_cases=true",
        Value::Null,
    )
    .await;
    assert_eq!(cases["cases"][0]["run_id"], run_id);
    assert_eq!(cases["cases"][0]["case_evidence_digest"], pre_recovery);
    if verify_workspace {
        assert_eq!(cases["cases"][0]["verifier"]["passed"], true, "{cases}");
        assert_eq!(cases["cases"][0]["verifier"]["exit_code"], 0);
        assert_eq!(
            cases["cases"][0]["case_verifier_evidence"].as_str(),
            pre_verifier.as_deref()
        );
        let stored = cases_root
            .join(&evidence.authority)
            .join("host/eval/retained-verifier/verifier-completed.json");
        assert!(stored.is_file());
    }
    assert_eq!(
        cases["cases"][0]["case_workspace_identity"],
        workspace_identity
    );
    assert_eq!(
        std::fs::read_to_string(workspace_root.join("source.txt")).unwrap(),
        "candidate-repair"
    );
    assert_eq!(
        std::fs::read_to_string(workspace_root.join("test.txt")).unwrap(),
        "protected"
    );
    assert_eq!(
        cases["cases"][0]["case_gate_observation"]["passed"], true,
        "{cases}"
    );
    assert_eq!(
        cases["cases"][0]["case_gate_observation"]["state"],
        "accepted"
    );
    assert_eq!(
        cases["cases"][0]["case_evidence"]["authority"],
        evidence.authority
    );
    assert!(
        parent
            .runtime_queries()
            .managed_run(&run_id)
            .await
            .unwrap()
            .is_none()
    );
    let (status,gate)=req(&server,reqwest::Method::POST,"/api/v1/gates",json!({"gate_id":"outer-gate","system":"optimizer",
        "candidate_release":cand["release"],"baseline_release":base["release"],"expected_revision":"1","eval_id":"outer-self",
        "guard_cases":[{"id":"self-guard","input":"held out build","timeout_ms":90000,"assertions":{"expected_status":"completed","output_equals":"evolution-script-complete","case_gate":{"gate_id":inner_gate_id,"system":"candidate"}}}],
        "guard_thresholds":{"min_pass_rate":1.0}})).await;
    assert!(matches!(status, 200 | 202), "{gate}");
    tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            let (_, g) = req(
                &server,
                reqwest::Method::GET,
                "/api/v1/gates/outer-gate?wait_ms=10000",
                Value::Null,
            )
            .await;
            if g["state"] == "accepted" {
                break;
            }
            assert!(
                !matches!(
                    g["state"].as_str(),
                    Some("rejected" | "rolled_back" | "aborted" | "error")
                ),
                "{g}"
            );
        }
    })
    .await
    .unwrap();
    assert_eq!(setup.seeds.load(std::sync::atomic::Ordering::SeqCst), 3);
    let frozen_scores = std::fs::read_dir(parent_dir.path().join("eval/case-admission-intents"))
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("score"))
        .count();
    assert_eq!(
        frozen_scores, 3,
        "baseline, candidate and guard scores must each be frozen"
    );
    // An optimizer that returns precisely the expected text without the
    // specified durable child receipt must never pass the outer evaluator.
    let (status,queued)=req(&server,reqwest::Method::POST,"/api/v1/evals",json!({
        "eval_id":"outer-false-receipt","system":"optimizer","program":"main",
        "candidate_release":cand["release"],"baseline_release":base["release"],
        "cases":[{"id":"false-gate","input":"build classifier","timeout_ms":90000,
          "assertions":{"expected_status":"completed","output_equals":"evolution-script-complete",
          "case_gate":{"gate_id":"nonexistent-gate","system":"candidate"}}}],
        "case_host":provider.profile(),"use_baseline_cache":false,"thresholds":{"min_pass_rate":1.0}
    })).await;
    assert_eq!(status, 202, "{queued}");
    tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            let (_, d) = req(
                &server,
                reqwest::Method::GET,
                "/api/v1/evals/outer-false-receipt?wait_ms=10000",
                Value::Null,
            )
            .await;
            if d["verdict"] == "rejected" {
                break;
            }
            assert_eq!(d["verdict"], "running", "{d}");
        }
    })
    .await
    .unwrap();
    let (_, failed_cases) = req(
        &server,
        reqwest::Method::GET,
        "/api/v1/evals/outer-false-receipt?include_cases=true",
        Value::Null,
    )
    .await;
    assert_eq!(failed_cases["cases"][0]["status"], "completed");
    assert_eq!(failed_cases["cases"][0]["passed"], false, "{failed_cases}");
    assert_eq!(
        failed_cases["cases"][0]["case_gate_observation"]["passed"],
        false
    );
    let (_, unchanged) = req(
        &server,
        reqwest::Method::GET,
        "/api/v1/projects/candidate",
        Value::Null,
    )
    .await;
    assert_eq!(unchanged["revision"], created["revision"], "{unchanged}");
    let (_, active) = req(
        &server,
        reqwest::Method::GET,
        "/api/v1/releases?view=active&system=candidate",
        Value::Null,
    )
    .await;
    assert!(active["active"].is_null(), "{active}");
    let child = cases_root.join(&evidence.authority).join("host");
    let child_eval = rusqlite::Connection::open_with_flags(
        child.join("eval/eval.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let count: i64 = child_eval
        .query_row(
            "SELECT COUNT(*) FROM promotion_gates WHERE state = 'accepted'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    let count: i64 = child_eval
        .query_row(
            "SELECT COUNT(*) FROM promotion_gates WHERE state = 'rolled_back'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    drop(child_eval);
    // A lost published directory makes the prior run unscorable; it must not
    // become a fresh fixture under the same deterministic run identity.
    std::fs::rename(&workspace_root, workspace_root.with_extension("lost")).unwrap();
    assert!(provider.open(request).await.is_err());
    assert!(!workspace_root.exists());
    stop.cancel();
    worker.await.unwrap();
}

// True process execution, not a test-side workspace mutation. The parent
// evaluator replays the completed child run and independently verifies bytes.
#[tokio::test]
#[ignore = "requires installed confined process runtime and Python on Linux"]
async fn leaf_process_rebind_executes_and_replays_actual_code_repair() {
    use nofy_agent_eval::{CaseHostProvider, CaseHostRequest, EvalCaseSpec};
    use nofy_agent_runtime::{
        supervisor::jobs::ManagedRunRequest,
        system::{SystemDocument, content_digest},
    };
    use nofy_server::case_host::{
        CaseHostSetup, IndependentCaseBlueprint, IndependentCaseHostProvider,
        leaf_process::{LeafProcessGrant, RuntimeMountGrant},
    };
    struct LeafSetup;
    #[async_trait::async_trait]
    impl CaseHostSetup for LeafSetup {
        fn identity(&self) -> &str {
            "leaf-process-test/v1"
        }
    }
    let parent_dir = private_tempdir();
    let original = private_tempdir();
    let original_marker = original.path().join("source.txt");
    std::fs::write(&original_marker, "parent-original").unwrap();
    let root = parent_dir.path().ancestors().last().unwrap();
    let executable = root.join("usr").join("bin").join("python3");
    if !nofy_sandbox::platform_supported() {
        let placeholder = root.join("runtime");
        let provider = IndependentCaseHostProvider::new(
            parent_dir.path().join("cases"),
            IndependentCaseBlueprint {
                pinned_module_digests: Default::default(),
                allow_prompt_changes: false,
                native_budget_ceiling: None,
                structure: None,
                leaf_process: Some(LeafProcessGrant {
                    helper_path: placeholder.clone(),
                    helper_digest: "a".repeat(64),
                    runtime_mounts: vec![RuntimeMountGrant {
                        path: placeholder.clone(),
                        canonical_path: placeholder,
                        execute: true,
                    }],
                }),
            },
            Arc::new(LeafSetup),
        )
        .unwrap();
        let source = serde_json::from_value::<nofy_agent_runtime::system::SystemBundle>(json!({
            "schema_version":1,"document":{"schema_version":1,"name":"unsupported","modules":[],"programs":{}},
            "lock":{"schema_version":1,"protocol":"unsupported","modules":[],"programs":{}},"digest":"a".repeat(64)
        })).unwrap();
        let fixture = serde_json::from_value(json!({"files":{"source.txt":"before"}})).unwrap();
        let request = CaseHostRequest::new(
            provider.profile(),
            "leaf-eval",
            "candidate",
            "unsupported",
            "main",
            &"b".repeat(64),
            &source,
            30000,
        )
        .unwrap()
        .with_workspace(Some(&fixture))
        .unwrap()
        .with_protected_parent_root(parent_dir.path());
        assert!(matches!(
            provider.open(request).await,
            Err(nofy_agent_eval::EvalError::IsolationUnavailable(_))
        ));
        return;
    }
    let helper = nofy_sandbox::locate_daemon_binary().unwrap();
    let helper_digest = format!("{:x}", Sha256::digest(std::fs::read(&helper).unwrap()));
    let paths: Vec<_> = [
        ("usr", true),
        ("lib", true),
        ("lib64", true),
        ("etc/ld.so.cache", false),
    ]
    .iter()
    .map(|(part, execute)| {
        let path = root.join(part);
        (path, *execute)
    })
    .filter(|(path, _)| path.exists())
    .collect();
    let mounts = paths
        .iter()
        .map(|(path, execute)| RuntimeMountGrant {
            path: path.clone(),
            canonical_path: path.canonicalize().unwrap(),
            execute: *execute,
        })
        .collect::<Vec<_>>();
    let mut script = String::from(
        "import json, os, sys\nfrom pathlib import Path\njson.load(sys.stdin)\np=Path(os.environ['NOFY_DIRECTORY_WORKSPACE'])\nassert (p/'test.txt').read_text()=='protected'\n",
    );
    script.push_str(&format!("try:\n Path({}).write_text('not-allowed')\nexcept OSError:\n pass\nelse:\n raise RuntimeError('parent write escaped sandbox')\n", serde_json::to_string(&original_marker).unwrap()));
    script.push_str("with (p/'source.txt').open('a') as f:\n f.write('repair\\n')\n f.flush()\n os.fsync(f.fileno())\nprint('{}')\n");
    let r = |id: &str| json!({"id":id,"version":"1"});
    let doc: SystemDocument = serde_json::from_value(json!({"schema_version":1,"name":"leaf-repair","modules":[
        {"reference":r("local"),"factory":"resource.process_local","config":{"executable":executable,"prefix_args":["-I","-B"],"paths":paths.iter().map(|(path,execute)| json!({"path":path,"execute":execute})).collect::<Vec<_>>()}},
        {"reference":r("directory"),"factory":"resource.directory","config":{"path":original.path(),"access":"read_write"}},
        {"reference":r("code"),"factory":"resource.artifact","config":{"bundle":{"schema_version":1,"files":{"main.py":script}}}},
        {"reference":r("sandbox"),"factory":"resource.process_sandbox","config":{"processes":"single","cpu_seconds":10,"filesystem_mode":"workspace_write"}},
        {"reference":r("repair"),"factory":"tool.process","config":{"contract":{"name":"repair","effect":"non_idempotent"},"entrypoint":"main.py","directories":{"WORKSPACE":"workspace"}},"dependencies":{"environment":r("local"),"artifact":r("code"),"sandbox":r("sandbox"),"workspace":r("directory")}}
    ],"programs":{"main":{"kind":"tool","definition":{"name":"leaf-repair","tool_packs":[r("repair")]},"call":{"id":"repair","name":"repair","arguments":{}}}}})).unwrap();
    let pins = doc
        .modules
        .iter()
        .map(|m| content_digest(m).unwrap())
        .collect();
    let provider = Arc::new(
        IndependentCaseHostProvider::new(
            parent_dir.path().join("eval/case-hosts"),
            IndependentCaseBlueprint {
                pinned_module_digests: pins,
                allow_prompt_changes: false,
                native_budget_ceiling: None,
                structure: None,
                leaf_process: Some(LeafProcessGrant {
                    runtime_mounts: mounts,
                    helper_path: helper.clone(),
                    helper_digest,
                }),
            },
            Arc::new(LeafSetup),
        )
        .unwrap(),
    );
    let parent = ServerBuilder::new(parent_dir.path(), auth())
        .with_case_host_provider(provider.clone())
        .with_loader_helper(&helper)
        .build()
        .await
        .unwrap();
    let source = parent.control().prepare_async(doc).await.unwrap().bundle;
    parent.control().import(source.clone()).await.unwrap();
    let case: EvalCaseSpec = serde_json::from_value(json!({"id":"actual-repair","timeout_ms":30000,
        "workspace":{"files":{"source.txt":"before\n","test.txt":"protected"},"readonly_paths":["test.txt"]},
        "verifier":{"program":"python3","processes":"single","timeout_ms":15000,
            "args":["-I","-B","-c","from pathlib import Path; import os; p=Path(os.environ['NOFY_EVAL_WORKSPACE']); assert (p/'source.txt').read_text()=='before\\nrepair\\n'; assert (p/'test.txt').read_text()=='protected'; print('{}')"]},
        "assertions":{"expected_status":"completed"}})).unwrap();
    let request = CaseHostRequest::new(
        provider.profile(),
        "leaf-eval",
        "candidate",
        "actual-repair",
        "main",
        &content_digest(&case).unwrap(),
        &source,
        30000,
    )
    .unwrap()
    .with_workspace(case.workspace.as_ref())
    .unwrap()
    .with_protected_parent_root(parent.state_dir());
    let evidence = request.evidence().clone();
    let mut lease = provider.open(request.clone()).await.unwrap();
    let effective = lease.effective_bundle().unwrap().clone();
    assert_ne!(effective.digest, source.digest);
    let workspace = lease.workspace().unwrap().root().to_owned();
    let bound_directory = effective
        .document
        .modules
        .iter()
        .find(|m| m.factory == "resource.directory")
        .unwrap();
    assert_eq!(bound_directory.config["path"], json!(workspace));
    assert!(
        lease
            .context()
            .control()
            .export(&source.digest)
            .await
            .is_err()
    );
    let compiled = effective.restore(lease.context().registry()).unwrap();
    // Explicitly exercise the case-program admission extension. The original
    // source definitions cannot be run against the child.
    let original_compiled = source.restore(lease.context().registry()).unwrap();
    assert!(
        lease
            .context()
            .admit_program(original_compiled.program("main").unwrap())
            .await
            .is_err()
    );
    let _admitted = lease
        .context()
        .admit_program(compiled.program("main").unwrap())
        .await
        .unwrap();
    lease
        .context()
        .supervisor()
        .submit_managed(
            ManagedRunRequest {
                approval_mode: None,
                run_id: evidence.run_id(),
                thread_id: evidence.thread_id(),
                system: "leaf-repair".into(),
                release: effective.digest.clone(),
                program: "main".into(),
                input: None,
                parameters: None,
            },
            &compiled,
        )
        .await
        .unwrap();
    lease.context().wake().notify_one();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(job) = lease
                .context()
                .runtime_queries()
                .managed_run(&evidence.run_id())
                .await
                .unwrap()
            {
                if job.status == nofy_agent_runtime::supervisor::jobs::JobStatus::Closed {
                    break;
                }
                assert_ne!(
                    job.status,
                    nofy_agent_runtime::supervisor::jobs::JobStatus::Failed
                );
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    drop(_admitted);
    lease.quiesce().await.unwrap();
    assert_eq!(
        std::fs::read_to_string(workspace.join("source.txt")).unwrap(),
        "before\nrepair\n"
    );
    assert_eq!(
        std::fs::read_to_string(&original_marker).unwrap(),
        "parent-original"
    );
    lease.close().await.unwrap();
    let server = serve(parent.router()).await;
    let (status,receipt)=req(&server,reqwest::Method::POST,"/api/v1/evals",json!({
        "eval_id":"leaf-eval","system":"leaf-repair","program":"main","candidate_release":source.digest,
        "cases":[case],"case_host":provider.profile(),"use_baseline_cache":false,"thresholds":{"min_pass_rate":1.0}
    })).await;
    assert_eq!(status, 202, "{receipt}");
    let stop = CancellationToken::new();
    let worker = tokio::spawn({
        let host = parent.clone();
        let token = stop.clone();
        async move { host.run_worker(token, 2).await.unwrap() }
    });
    let report = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let (_, v) = req(
                &server,
                reqwest::Method::GET,
                "/api/v1/evals/leaf-eval?wait_ms=10000",
                Value::Null,
            )
            .await;
            if !matches!(v["verdict"].as_str(), Some("queued" | "running")) {
                break v;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(report["verdict"], "passed", "{report}");
    let (_, cases) = req(
        &server,
        reqwest::Method::GET,
        "/api/v1/evals/leaf-eval?include_cases=true",
        Value::Null,
    )
    .await;
    assert_eq!(cases["cases"][0]["run_id"], evidence.run_id());
    assert_eq!(
        cases["cases"][0]["case_effective_release"],
        effective.digest
    );
    assert_eq!(cases["cases"][0]["verifier"]["passed"], true, "{cases}");
    assert_eq!(
        std::fs::read_to_string(workspace.join("source.txt")).unwrap(),
        "before\nrepair\n"
    );
    assert_eq!(
        std::fs::read_to_string(&original_marker).unwrap(),
        "parent-original"
    );
    // Deleting the effective receipt while the child publication persists is
    // evidence loss, not an invitation to reconstruct the old admission.
    let manifest = workspace.parent().unwrap().join("effective.json");
    std::fs::rename(&manifest, manifest.with_extension("lost")).unwrap();
    assert!(provider.open(request.clone()).await.is_err());
    let intent: nofy_agent_eval::case_host::admission_intent::CaseAdmissionIntent =
        serde_json::from_slice(
            &std::fs::read(
                parent_dir
                    .path()
                    .join("eval/case-admission-intents")
                    .join(format!("{}.json", evidence.authority)),
            )
            .unwrap(),
        )
        .unwrap();
    let authority_root = workspace.parent().unwrap().to_owned();
    std::fs::rename(&authority_root, authority_root.with_extension("lost")).unwrap();
    assert!(
        provider
            .open(request.with_expected_admission(Some(intent)).unwrap())
            .await
            .is_err()
    );
    assert!(
        !authority_root.exists(),
        "lost child case must not be recreated"
    );
    stop.cancel();
    worker.await.unwrap();
}

#[path = "kernel_sdk/structural.rs"]
mod structural;

#[path = "kernel_sdk/coding_workflow.rs"]
mod coding_workflow;
