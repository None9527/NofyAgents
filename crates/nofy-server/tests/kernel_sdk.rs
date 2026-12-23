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
        presets.iter().any(|p| p["id"] == "omni"),
        "expected omni preset in protocol metadata: {protocol}"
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

    let (status, preset_schema) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/schema",
        json!({ "preset": "omni" }),
    )
    .await;
    assert_eq!(status, 200, "{preset_schema}");
    assert_eq!(preset_schema["kind"], "preset");
    assert_eq!(preset_schema["preset"], "omni");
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
        *self.evidence.own_run_id.lock().unwrap() = Some(run_ctx.run_id.clone());
        let start = request
            .tools
            .iter()
            .find(|t| t.function.name == "nofy_run_start")
            .unwrap();
        assert_eq!(
            start.function.parameters["properties"]["arguments"]["properties"]["tag"]["type"],
            "string"
        );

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
