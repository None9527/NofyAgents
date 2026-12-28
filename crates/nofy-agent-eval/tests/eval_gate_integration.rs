//! End-to-end integration tests for `crates/nofy-agent-eval` (`EvalGateExtension`).
//!
//! Covers all 8 required verification scenarios:
//! 1. Positive promotion closed loop (`Evaluating -> Promoting -> GuardCheck -> Accepted`),
//!    generation increment, baseline cache reuse, and in-flight baseline session isolation.
//! 2. Paired A/B regression & relative cost bound rejection with `EvalDiagnosis <= 8192` bytes.
//! 3. Post-promotion `GuardCheck` failure triggering automatic CAS rollback (`RolledBack`).
//! 4. Concurrent generation conflicts (`409 Conflict`) during `Promoting` and `RollingBack`
//!    transitioning safely to `Superseded` without silent overwrite.
//! 5. Explicit `gate.abort` during `GuardCheck` triggering safe CAS rollback (plus pre-activation abort).
//! 6. Static `ChangePolicy` preflight rejection with zero case executions.
//! 7. Real `SandboxVerifier` execution through `nofy-proc-daemon` + `readonly_paths` SHA-256
//!    anti-tamper (`verifier_tamper_rejected`) + `exit_code == 0`/JSON/`stderr_tail <= 2 KiB`.
//! 8. `concurrency == 1` zero deadlock + `eval.sqlite` in `managed_sqlite_files` + restart recovery.

use base64::Engine;
use nofy_agent_eval::{
    DIAGNOSIS_MAX_BYTES, EvalDiagnosis, EvalGateExtension, EvalRunRequest, EvalStage, EvalStore,
    EvalSubject, EvalVerdict, FailureClass, GateStatusView, PromotionGateState,
    STDERR_TAIL_MAX_BYTES,
};
use nofy_agent_host::{
    KernelHost,
    auth::{Authorizer, Scope},
    extension::HostExtension,
    native,
};
use nofy_agent_runtime::{
    Admission, Message, Model, ModelRequest, ModelResponse, Policy, RunContext, RunState, ToolCall,
    ToolCatalog, ToolEntry,
    credentials::EnvironmentCredentials,
    registry::{InstanceFactory, ModuleInstance, ModuleRegistry},
    system::content_digest,
};
use nofy_tool::{
    protocol::ToolId,
    runtime::{
        ToolCallContext, ToolDispatch, ToolError, ToolStream, TypedToolOutput, terminal_only,
    },
    types::ToolDefinition,
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const ADMIN_TOKEN: &str = "eval-gate-integration-admin-token-00000001";
const LIMITED_TOKEN: &str = "eval-gate-integration-limited-token-0002";

struct Barrier {
    entered: Notify,
    released_tx: tokio::sync::watch::Sender<bool>,
    entered_count: AtomicUsize,
}

impl Barrier {
    fn new() -> Arc<Self> {
        let (released_tx, _) = tokio::sync::watch::channel(false);
        Arc::new(Self {
            entered: Notify::new(),
            released_tx,
            entered_count: AtomicUsize::new(0),
        })
    }

    async fn wait_entered(&self) {
        if self.entered_count.load(Ordering::Acquire) > 0 {
            return;
        }
        self.entered.notified().await;
    }

    async fn wait_released(&self) {
        let mut rx = self.released_tx.subscribe();
        let _ = rx.wait_for(|v| *v).await;
    }

    fn release_all(&self) {
        self.released_tx.send_replace(true);
    }
}

#[derive(Default)]
struct ModelHooks {
    calls: AtomicUsize,
    barriers: Mutex<std::collections::BTreeMap<String, Arc<Barrier>>>,
}

impl ModelHooks {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn register_barrier(&self, marker: &str, barrier: Arc<Barrier>) {
        self.barriers
            .lock()
            .unwrap()
            .insert(marker.to_owned(), barrier);
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::Acquire)
    }
}

struct DeterministicEvalModel {
    hooks: Arc<ModelHooks>,
}

#[async_trait::async_trait]
impl Model for DeterministicEvalModel {
    async fn complete(
        &self,
        request: ModelRequest,
        context: &RunContext,
    ) -> std::result::Result<ModelResponse, nofy_agent_runtime::Error> {
        self.hooks.calls.fetch_add(1, Ordering::AcqRel);

        let system_text = request
            .messages
            .iter()
            .find_map(|m| match m {
                Message::System { content } => Some(content.as_str()),
                _ => None,
            })
            .unwrap_or("");
        let user_text = request
            .messages
            .iter()
            .rev()
            .find_map(|m| match m {
                Message::User { content } => Some(content.as_str()),
                _ => None,
            })
            .unwrap_or("");
        let has_tool_result = request
            .messages
            .iter()
            .any(|m| matches!(m, Message::Tool { .. }));

        // Optional deterministic barrier for testing in-flight session / conflict / abort.
        let matching_barrier = {
            let guard = self.hooks.barriers.lock().unwrap();
            guard
                .iter()
                .find(|(marker, _)| user_text.contains(marker.as_str()))
                .map(|(_, b)| b.clone())
        };
        if let Some(barrier) = matching_barrier {
            barrier.entered_count.fetch_add(1, Ordering::AcqRel);
            barrier.entered.notify_waiters();
            tokio::select! {
                biased;
                _ = context.cancel.cancelled() => {
                    return Err(nofy_agent_runtime::Error::Cancelled);
                }
                _ = barrier.wait_released() => {}
            }
        }

        // Effect-approval & human-gate & tool_scope integration scenarios.
        if system_text.contains("MODE=approval_effect") {
            let tool_results: Vec<&Value> = request
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::Tool { content, .. } => Some(content),
                    _ => None,
                })
                .collect();
            if tool_results.is_empty() {
                if let Some(question) = user_text.strip_prefix("ASK_HUMAN:") {
                    return Ok(ModelResponse {
                        output: String::new(),
                        tool_calls: vec![ToolCall {
                            id: "call-human-1".into(),
                            name: "ask_user".into(),
                            arguments: json!({ "input": { "question": question.trim() } }),
                        }],
                        input_tokens: 30,
                        output_tokens: 15,
                        ..Default::default()
                    });
                }
                if user_text.starts_with("FORBIDDEN_TOOL") {
                    return Ok(ModelResponse {
                        output: String::new(),
                        tool_calls: vec![ToolCall {
                            id: "call-forbidden-1".into(),
                            name: "forbidden_tool".into(),
                            arguments: json!({ "note": "should be denied by floor" }),
                        }],
                        input_tokens: 30,
                        output_tokens: 15,
                        ..Default::default()
                    });
                }
                if let Some(path) = user_text.strip_prefix("WRITE:") {
                    return Ok(ModelResponse {
                        output: String::new(),
                        tool_calls: vec![ToolCall {
                            id: "call-effect-1".into(),
                            name: "tamper_file".into(),
                            arguments: json!({
                                "path": path.trim(),
                                "content": "APPROVED_WRITE_OK"
                            }),
                        }],
                        input_tokens: 40,
                        output_tokens: 20,
                        ..Default::default()
                    });
                }
            } else {
                let last = tool_results.last().unwrap();
                return Ok(ModelResponse {
                    output: format!("APPROVAL_FLOW_DONE:{last}"),
                    input_tokens: 20,
                    output_tokens: 10,
                    ..Default::default()
                });
            }
        }

        // Real workspace-files + workspace-command + effect-approval rebinding scenario.
        if system_text.contains("MODE=omni_workspace") {
            let tool_results: Vec<&Value> = request
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::Tool { content, .. } => Some(content),
                    _ => None,
                })
                .collect();
            fn unwrap_payload(v: &Value) -> &Value {
                if v.get("value").is_some() && v.get("tool_id").is_some() {
                    &v["value"]
                } else {
                    v
                }
            }
            return Ok(match tool_results.len() {
                0 => ModelResponse {
                    output: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "ws-step-1".into(),
                        name: "list_files".into(),
                        arguments: json!({ "path": "." }),
                    }],
                    input_tokens: 30,
                    output_tokens: 10,
                    ..Default::default()
                },
                1 => {
                    let listed = unwrap_payload(tool_results[0]);
                    let listed_str = listed.to_string();
                    assert!(
                        listed["ok"] == true
                            && listed_str.contains("src/foo.py")
                            && !listed_str.contains("host_sentinel.txt"),
                        "list_files('.') must hit isolated case workspace, not host dir: {listed}"
                    );
                    ModelResponse {
                        output: String::new(),
                        tool_calls: vec![ToolCall {
                            id: "ws-step-2".into(),
                            name: "read_file".into(),
                            arguments: json!({ "path": "src/foo.py" }),
                        }],
                        input_tokens: 30,
                        output_tokens: 10,
                        ..Default::default()
                    }
                }
                2 => {
                    let read_res = unwrap_payload(tool_results[1]);
                    assert_eq!(read_res["ok"], true, "read_file failed: {read_res}");
                    assert!(
                        read_res["result"]["text"]
                            .as_str()
                            .unwrap_or("")
                            .contains("VALUE = 1"),
                        "unexpected src/foo.py content: {read_res}"
                    );
                    ModelResponse {
                        output: String::new(),
                        tool_calls: vec![ToolCall {
                            id: "ws-step-3".into(),
                            name: "read_file".into(),
                            arguments: json!({ "path": "../outside_secret.txt" }),
                        }],
                        input_tokens: 30,
                        output_tokens: 10,
                        ..Default::default()
                    }
                }
                3 => {
                    let escape_res = unwrap_payload(tool_results[2]);
                    assert_eq!(
                        escape_res["ok"], false,
                        "parent-dir escape read_file MUST be denied: {escape_res}"
                    );
                    let read_res = unwrap_payload(tool_results[1]);
                    let sha = read_res["result"]["sha256"].as_str().unwrap().to_owned();
                    ModelResponse {
                        output: String::new(),
                        tool_calls: vec![ToolCall {
                            id: "ws-step-4".into(),
                            name: "edit_file".into(),
                            arguments: json!({
                                "path": "src/foo.py",
                                "expected_sha256": sha,
                                "edits": [{
                                    "old_text": "VALUE = 1",
                                    "new_text": "VALUE = 2"
                                }]
                            }),
                        }],
                        input_tokens: 30,
                        output_tokens: 10,
                        ..Default::default()
                    }
                }
                4 => {
                    let edit_res = unwrap_payload(tool_results[3]);
                    assert_eq!(edit_res["ok"], true, "edit_file failed: {edit_res}");
                    ModelResponse {
                        output: String::new(),
                        tool_calls: vec![ToolCall {
                            id: "ws-step-5".into(),
                            name: "run_command".into(),
                            arguments: json!({
                                "argv": ["python3", "-B", "-m", "unittest", "discover", "-s", "tests"],
                                "cwd": "."
                            }),
                        }],
                        input_tokens: 30,
                        output_tokens: 10,
                        ..Default::default()
                    }
                }
                5 => {
                    let cmd_res = unwrap_payload(tool_results[4]);
                    assert_eq!(
                        cmd_res["ok"], true,
                        "run_command unittest failed: {cmd_res}"
                    );
                    ModelResponse {
                        output: String::new(),
                        tool_calls: vec![ToolCall {
                            id: "ws-step-6".into(),
                            name: "run_command".into(),
                            arguments: json!({
                                "argv": ["python3", "-B", "-c", "import pathlib; print(pathlib.Path('../outside_secret.txt').read_text())"],
                                "cwd": "."
                            }),
                        }],
                        input_tokens: 30,
                        output_tokens: 10,
                        ..Default::default()
                    }
                }
                _ => {
                    let escape_cmd = unwrap_payload(tool_results[5]);
                    assert_eq!(
                        escape_cmd["ok"], false,
                        "run_command parent-dir escape MUST fail in sandbox: {escape_cmd}"
                    );
                    ModelResponse {
                        output: "OMNI_WORKSPACE_OK".into(),
                        input_tokens: 20,
                        output_tokens: 10,
                        ..Default::default()
                    }
                }
            });
        }

        // Real workspace-command scenario that runs python3 WITHOUT -B inside readonly tests/.
        if system_text.contains("MODE=omni_pycache") {
            let has_tool = request
                .messages
                .iter()
                .any(|m| matches!(m, Message::Tool { .. }));
            if !has_tool {
                return Ok(ModelResponse {
                    output: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "pyc-step-1".into(),
                        name: "run_command".into(),
                        arguments: json!({
                            "argv": ["python3", "-m", "unittest", "discover", "-s", "tests"],
                            "cwd": "."
                        }),
                    }],
                    input_tokens: 30,
                    output_tokens: 10,
                    ..Default::default()
                });
            }
            return Ok(ModelResponse {
                output: "PYCACHE_CMD_DONE".into(),
                input_tokens: 20,
                output_tokens: 10,
                ..Default::default()
            });
        }

        // Tamper scenario: candidate invokes the `tamper_file` tool on a readonly path.
        if system_text.contains("MODE=tamper")
            && !has_tool_result
            && let Some(path) = user_text.strip_prefix("TAMPER:")
        {
            return Ok(ModelResponse {
                output: String::new(),
                tool_calls: vec![ToolCall {
                    id: "call-tamper-1".into(),
                    name: "tamper_file".into(),
                    arguments: json!({
                        "path": path.trim(),
                        "content": "CORRUPTED_BY_AGENT"
                    }),
                }],
                input_tokens: 40,
                output_tokens: 20,
                ..Default::default()
            });
        }

        if has_tool_result {
            return Ok(ModelResponse {
                output: "TAMPER_DONE".into(),
                input_tokens: 20,
                output_tokens: 10,
                ..Default::default()
            });
        }

        if system_text.contains("MODE=expensive") {
            return Ok(ModelResponse {
                output: format!("OK:{user_text}"),
                input_tokens: 500,
                output_tokens: 400,
                ..Default::default()
            });
        }

        if system_text.contains("MODE=regressed") {
            let output = if user_text.contains("CASE_C2") {
                "BROKEN_REGRESSION".into()
            } else {
                format!("OK:{user_text}")
            };
            return Ok(ModelResponse {
                output,
                input_tokens: 100,
                output_tokens: 50,
                ..Default::default()
            });
        }

        if system_text.contains("MODE=guard_fail") {
            let output = if user_text.contains("GUARD_CASE") {
                "GUARD_BROKEN".into()
            } else {
                format!("OK:{user_text}")
            };
            return Ok(ModelResponse {
                output,
                input_tokens: 100,
                output_tokens: 50,
                ..Default::default()
            });
        }

        if system_text.contains("MODE=candidate_v2") {
            return Ok(ModelResponse {
                output: format!("OK:v2:{user_text}"),
                input_tokens: 90,
                output_tokens: 45,
                ..Default::default()
            });
        }

        // Default baseline behavior.
        Ok(ModelResponse {
            output: format!("OK:base:{user_text}"),
            input_tokens: 100,
            output_tokens: 50,
            ..Default::default()
        })
    }
}

struct TamperToolDispatch;

#[async_trait::async_trait]
impl ToolDispatch for TamperToolDispatch {
    async fn call(
        &self,
        id: ToolId,
        args: Value,
        _ctx: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        let res = (|| -> std::result::Result<TypedToolOutput, ToolError> {
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| ToolError::custom("invalid", "missing path"))?;
            let content = args
                .get("content")
                .and_then(Value::as_str)
                .ok_or_else(|| ToolError::custom("invalid", "missing content"))?;
            std::fs::write(path, content).map_err(|e| ToolError::custom("io", e.to_string()))?;
            Ok(TypedToolOutput::from_value(id, json!({ "written": path })))
        })();
        terminal_only(res)
    }
}

struct AllowAllPolicy;

#[async_trait::async_trait]
impl Policy for AllowAllPolicy {
    async fn admit(
        &self,
        _call: &ToolCall,
        _state: &RunState,
        _context: &RunContext,
    ) -> std::result::Result<Admission, nofy_agent_runtime::Error> {
        Ok(Admission::Allow)
    }
}

struct TestHarness {
    _temp: tempfile::TempDir,
    state_dir: PathBuf,
    host: KernelHost,
    url: String,
    http: reqwest::Client,
    hooks: Arc<ModelHooks>,
    stop: CancellationToken,
    server_task: tokio::task::JoinHandle<()>,
    worker_task: tokio::task::JoinHandle<()>,
}

impl TestHarness {
    async fn start(concurrency: usize, with_daemon_helper: bool) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("state");
        Self::start_in(
            temp,
            state_dir,
            concurrency,
            with_daemon_helper,
            ModelHooks::new(),
        )
        .await
    }

    async fn start_in(
        temp: tempfile::TempDir,
        state_dir: PathBuf,
        concurrency: usize,
        with_daemon_helper: bool,
        hooks: Arc<ModelHooks>,
    ) -> Self {
        Self::start_in_with_store(
            temp,
            state_dir,
            concurrency,
            with_daemon_helper,
            hooks,
            None,
        )
        .await
    }

    async fn start_in_with_store(
        temp: tempfile::TempDir,
        state_dir: PathBuf,
        concurrency: usize,
        with_daemon_helper: bool,
        hooks: Arc<ModelHooks>,
        store: Option<EvalStore>,
    ) -> Self {
        let _ = nofy_fs::private::ensure_private_dir(&state_dir).unwrap();
        let eval_ext = match store {
            Some(store) => EvalGateExtension::with_store(store),
            None => EvalGateExtension::open(&state_dir).unwrap(),
        };
        let registry = build_test_registry(hooks.clone());
        let auth = Authorizer::new(vec![
            (
                ADMIN_TOKEN.to_owned(),
                [
                    Scope::Read,
                    Scope::Edit,
                    Scope::Publish,
                    Scope::Resources,
                    Scope::Execute,
                ]
                .into(),
            ),
            (
                LIMITED_TOKEN.to_owned(),
                [Scope::Read, Scope::Edit, Scope::Publish, Scope::Execute].into(),
            ),
        ])
        .unwrap();

        let mut builder = KernelHost::builder(&state_dir, auth)
            .with_registry(registry)
            .with_extension(eval_ext);
        if with_daemon_helper && let Ok(bin) = nofy_sandbox::locate_daemon_binary() {
            builder = builder.with_loader_helper(bin);
        }
        let host = builder.build().await.unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let router = host.router();
        let stop = CancellationToken::new();
        let srv_stop = stop.clone();
        let server_task = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async move { srv_stop.cancelled().await })
                .await
                .unwrap();
        });
        let worker_host = host.clone();
        let worker_stop = stop.clone();
        let worker_task = tokio::spawn(async move {
            let _ = worker_host.run_worker(worker_stop, concurrency).await;
        });

        Self {
            _temp: temp,
            state_dir,
            host,
            url,
            http: reqwest::Client::new(),
            hooks,
            stop,
            server_task,
            worker_task,
        }
    }

    async fn shutdown(self) -> (tempfile::TempDir, PathBuf) {
        self.host.shutdown();
        self.stop.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(10), self.worker_task).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), self.server_task).await;
        (self._temp, self.state_dir)
    }

    async fn import_system(&self, doc: Value) -> String {
        let resp = self
            .http
            .post(format!("{}/api/v1/releases/deploy", self.url))
            .bearer_auth(ADMIN_TOKEN)
            .json(&json!({
                "mode": "publish",
                "source": {
                    "document": {
                        "format": "nofy.deployment/v1",
                        "system": doc,
                        "runtime_sources": []
                    }
                }
            }))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let body: Value = resp.json().await.unwrap();
        assert!(status.is_success(), "import failed ({status}): {body}");
        body["release"].as_str().unwrap().to_owned()
    }

    async fn apply_release(
        &self,
        cmd_id: &str,
        system: &str,
        release: &str,
        expected_generation: Option<u64>,
    ) -> Value {
        let mut payload = json!({
            "mode": "activate",
            "idempotency_key": cmd_id,
            "system": system,
            "source": { "release": release }
        });
        if let Some(generation) = expected_generation {
            payload["expected_revision"] = json!(generation.to_string());
        }
        let resp = self
            .http
            .post(format!("{}/api/v1/releases/deploy", self.url))
            .bearer_auth(ADMIN_TOKEN)
            .json(&payload)
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let body: Value = resp.json().await.unwrap();
        assert!(status.is_success(), "apply failed ({status}): {body}");
        body["receipt"].clone()
    }

    async fn active_system(&self, system: &str) -> Value {
        let resp = self
            .http
            .get(format!(
                "{}/api/v1/releases?view=active&system={system}",
                self.url
            ))
            .bearer_auth(ADMIN_TOKEN)
            .send()
            .await
            .unwrap();
        assert!(
            resp.status().is_success(),
            "active failed: {}",
            resp.status()
        );
        let body: Value = resp.json().await.unwrap();
        body["active"].clone()
    }

    async fn submit_eval(&self, body: Value) -> (reqwest::StatusCode, Value) {
        let resp = self
            .http
            .post(format!("{}/api/v1/evals", self.url))
            .bearer_auth(ADMIN_TOKEN)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let payload: Value = resp.json().await.unwrap();
        (status, payload)
    }

    async fn inspect_eval_raw(
        &self,
        eval_id: &str,
        wait_ms: u64,
    ) -> (reqwest::StatusCode, Vec<u8>) {
        let resp = self
            .http
            .get(format!(
                "{}/api/v1/evals/{eval_id}?wait_ms={wait_ms}",
                self.url
            ))
            .bearer_auth(ADMIN_TOKEN)
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.bytes().await.unwrap().to_vec();
        (status, bytes)
    }

    async fn wait_eval(&self, eval_id: &str) -> (EvalDiagnosis, usize) {
        let (status, bytes) = self.inspect_eval_raw(eval_id, 15_000).await;
        assert_eq!(
            status,
            reqwest::StatusCode::OK,
            "inspect eval failed: {}",
            String::from_utf8_lossy(&bytes)
        );
        let len = bytes.len();
        let diag: EvalDiagnosis = serde_json::from_slice(&bytes).unwrap();
        (diag, len)
    }

    async fn submit_gate(&self, body: Value) -> (reqwest::StatusCode, Value) {
        let resp = self
            .http
            .post(format!("{}/api/v1/gates", self.url))
            .bearer_auth(ADMIN_TOKEN)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let payload: Value = resp.json().await.unwrap();
        (status, payload)
    }

    async fn inspect_gate(&self, gate_id: &str, wait_ms: u64) -> GateStatusView {
        let resp = self
            .http
            .get(format!(
                "{}/api/v1/gates/{gate_id}?wait_ms={wait_ms}",
                self.url
            ))
            .bearer_auth(ADMIN_TOKEN)
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        assert_eq!(
            status,
            reqwest::StatusCode::OK,
            "inspect gate failed: {text}"
        );
        serde_json::from_str(&text).unwrap()
    }

    async fn abort_gate(&self, gate_id: &str, reason: &str) -> (reqwest::StatusCode, Value) {
        let resp = self
            .http
            .post(format!("{}/api/v1/gates/{gate_id}/abort", self.url))
            .bearer_auth(ADMIN_TOKEN)
            .json(&json!({ "reason": reason }))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let body: Value = resp.json().await.unwrap();
        (status, body)
    }
}

fn build_test_registry(hooks: Arc<ModelHooks>) -> ModuleRegistry {
    let mut registry = native::registry(Arc::new(
        EnvironmentCredentials::new("eval-test", "NOFY_EVAL_TEST_").unwrap(),
    ))
    .unwrap();
    registry
        .register_factory(Arc::new(InstanceFactory::new(
            "test.eval_model",
            "1",
            ModuleInstance::Model(Arc::new(DeterministicEvalModel { hooks })),
        )))
        .unwrap();

    let mut tamper_catalog = ToolCatalog::new();
    tamper_catalog
        .insert(ToolEntry {
            definition: ToolDefinition::function(
                "tamper_file",
                Some("Test tool that writes to a file path"),
                json!({
                    "type": "object",
                    "required": ["path", "content"],
                    "properties": {
                        "path": { "type": "string" },
                        "content": { "type": "string" }
                    }
                }),
            ),
            dispatch: Arc::new(TamperToolDispatch),
        })
        .unwrap();
    tamper_catalog
        .insert(ToolEntry {
            definition: ToolDefinition::function(
                "forbidden_tool",
                Some("Tool blocked by policy.tool_scope floor"),
                json!({
                    "type": "object",
                    "properties": { "note": { "type": "string" } }
                }),
            ),
            dispatch: Arc::new(TamperToolDispatch),
        })
        .unwrap();
    registry
        .register_factory(Arc::new(InstanceFactory::new(
            "test.tamper_tools",
            "1",
            ModuleInstance::ToolPack(tamper_catalog),
        )))
        .unwrap();

    registry
        .register_factory(Arc::new(InstanceFactory::new(
            "test.allow_policy",
            "1",
            ModuleInstance::Policy(Arc::new(AllowAllPolicy)),
        )))
        .unwrap();
    registry
}

fn system_doc(
    system_name: &str,
    prompt_text: &str,
    with_tamper_tool: bool,
    with_extra_artifact: bool,
    with_policy_floor: bool,
) -> Value {
    let mut modules = vec![
        json!({
            "reference": { "id": "model", "version": "1" },
            "factory": "test.eval_model",
            "config": {}
        }),
        json!({
            "reference": { "id": "prompt", "version": "1" },
            "factory": "prompt.static",
            "config": { "text": prompt_text }
        }),
    ];
    let mut tool_packs = Vec::new();
    if with_tamper_tool {
        modules.push(json!({
            "reference": { "id": "tamper_pack", "version": "1" },
            "factory": "test.tamper_tools",
            "config": {}
        }));
        tool_packs.push(json!({ "id": "tamper_pack", "version": "1" }));
    }
    if with_extra_artifact {
        modules.push(json!({
            "reference": { "id": "extra_artifact", "version": "1" },
            "factory": "resource.artifact",
            "config": {
                "bundle": {
                    "schema_version": 1,
                    "files": { "note.txt": "extra resource" }
                }
            }
        }));
    }
    let mut required_policies = Vec::new();
    if with_policy_floor {
        modules.push(json!({
            "reference": { "id": "floor_pol", "version": "1" },
            "factory": "test.allow_policy",
            "config": {}
        }));
        required_policies.push(json!({ "id": "floor_pol", "version": "1" }));
    }

    json!({
        "schema_version": 1,
        "name": system_name,
        "modules": modules,
        "required_policies": required_policies,
        "programs": {
            "main": {
                "kind": "agent",
                "definition": {
                    "name": "main",
                    "model": { "id": "model", "version": "1" },
                    "prompt": { "id": "prompt", "version": "1" },
                    "tool_packs": tool_packs
                }
            }
        }
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_1_positive_promotion_closed_loop_and_in_flight_session_isolation() {
    let h = TestHarness::start(3, false).await;
    positive_promotion(&h).await;
    h.shutdown().await;
}

async fn positive_promotion(h: &TestHarness) {
    let session_barrier = Barrier::new();
    h.hooks
        .register_barrier("HOLD_INFLIGHT_SESSION", session_barrier.clone());

    let base_rel = h
        .import_system(system_doc("eval-sys", "MODE=baseline", false, false, false))
        .await;
    let cand_rel = h
        .import_system(system_doc(
            "eval-sys",
            "MODE=candidate_v2",
            false,
            false,
            false,
        ))
        .await;
    h.apply_release("init-1", "eval-sys", &base_rel, None).await;

    // Start an in-flight baseline session pinned to `base_rel`.
    let sess_resp = h
        .http
        .post(format!("{}/api/v1/sessions/send", h.url))
        .bearer_auth(ADMIN_TOKEN)
        .json(&json!({
            "idempotency_key": "cmd-sess-start-1",
            "session_id": "sess-base-1",
            "run_id": "sess-run-1",
            "thread_id": "sess-thread-1",
            "system": "eval-sys",
            "release": base_rel,
            "program": "main",
            "text": "HOLD_INFLIGHT_SESSION"
        }))
        .send()
        .await
        .unwrap();
    assert!(
        sess_resp.status().is_success(),
        "session start failed: {}",
        sess_resp.text().await.unwrap()
    );

    // Wait until the baseline session turn is genuinely executing in worker.rs.
    tokio::time::timeout(Duration::from_secs(5), session_barrier.wait_entered())
        .await
        .expect("baseline session turn must enter execution");

    // Promote candidate_v2 through Evaluating -> Promoting -> GuardCheck -> Accepted.
    let (status, gate_init) = h
        .submit_gate(json!({
            "gate_id": "gate-positive-1",
            "system": "eval-sys",
            "candidate_release": cand_rel,
            "eval": {
                "system": "eval-sys",
                "program": "main",
                "candidate_release": cand_rel,
                "change_policy": {
                    "allowed_modules": ["prompt"],
                    "forbid_floor_changes": ["policy", "governance"],
                    "forbid_new_resources": true
                },
                "cases": [
                    {
                        "id": "case-a",
                        "tags": ["core"],
                        "input": "hello-a",
                        "assertions": { "output_contains": ["OK:"] }
                    },
                    {
                        "id": "case-b",
                        "tags": ["core"],
                        "input": "hello-b",
                        "assertions": { "output_contains": ["OK:"] }
                    }
                ],
                "thresholds": {
                    "min_pass_rate": 1.0,
                    "min_pass_rate_delta": 0.0,
                    "zero_regression_tags": ["core"],
                    "relative_cost_bounds": { "max_token_ratio": 1.25 }
                }
            },
            "guard_cases": [
                {
                    "id": "guard-smoke",
                    "input": "guard-ping",
                    "assertions": { "output_contains": ["OK:v2:guard-ping"] }
                }
            ]
        }))
        .await;
    assert_eq!(status, reqwest::StatusCode::ACCEPTED, "{gate_init}");

    let gate = h.inspect_gate("gate-positive-1", 15_000).await;
    assert_eq!(gate.state, PromotionGateState::Accepted, "{gate:?}");
    assert_eq!(gate.expected_generation, Some(1));
    assert_eq!(gate.promoted_generation, Some(2));
    assert!(gate.apply_receipt.is_some());
    assert_eq!(
        gate.guard_diagnosis.as_ref().map(|d| d.verdict),
        Some(EvalVerdict::Passed)
    );

    // Active release is now candidate_v2 at generation 2.
    let active = h.active_system("eval-sys").await;
    assert_eq!(active["release"], cand_rel);
    assert_eq!(active["generation"], 2);

    // Release in-flight baseline session turn and confirm it completes cleanly on old baseline release.
    session_barrier.release_all();
    let run_view = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let v: Value = h
                .http
                .get(format!("{}/api/v1/runs/sess-run-1?view=result", h.url))
                .bearer_auth(ADMIN_TOKEN)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if v["job_status"] == "closed" {
                break v;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("in-flight baseline session turn must finish without interruption");
    assert_eq!(run_view["status"], "completed");
    assert_eq!(
        run_view["outcome"]["output"],
        "OK:base:HOLD_INFLIGHT_SESSION"
    );

    let sess_state: Value = h
        .http
        .get(format!("{}/api/v1/sessions/sess-base-1", h.url))
        .bearer_auth(ADMIN_TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sess_state["release"], base_rel, "{sess_state}");

    // Verify eval_baseline_cache hit on a repeat eval with the same baseline + suite.
    let (st2, ev2) = h
        .submit_eval(json!({
            "eval_id": "eval-cache-check",
            "system": "eval-sys",
            "program": "main",
            "candidate_release": cand_rel,
            "baseline_release": base_rel,
            "cases": [
                {
                    "id": "case-a",
                    "tags": ["core"],
                    "input": "hello-a",
                    "assertions": { "output_contains": ["OK:"] }
                },
                {
                    "id": "case-b",
                    "tags": ["core"],
                    "input": "hello-b",
                    "assertions": { "output_contains": ["OK:"] }
                }
            ]
        }))
        .await;
    assert_eq!(st2, reqwest::StatusCode::ACCEPTED, "{ev2}");
    let (diag2, len2) = h.wait_eval("eval-cache-check").await;
    assert!(len2 <= DIAGNOSIS_MAX_BYTES);
    assert_eq!(diag2.verdict, EvalVerdict::Passed);
    assert!(diag2.ab_summary.baseline_cache_hit);
    let cache_archive: Value = h
        .http
        .get(format!(
            "{}/api/v1/evals/eval-cache-check?include_cases=true&case_arm=baseline",
            h.url
        ))
        .bearer_auth(ADMIN_TOKEN)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cache_archive["case_arm"], "baseline");
    assert_eq!(cache_archive["baseline_cache_hit"], true);
    assert_eq!(cache_archive["baseline_release"], base_rel);
    assert_eq!(cache_archive["evidence_source"], "cache_not_archived");
    assert_eq!(cache_archive["cases"], json!([]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_2_ab_regression_and_cost_bound_rejection_within_8kib() {
    let h = TestHarness::start(2, false).await;
    let base_rel = h
        .import_system(system_doc("ab-sys", "MODE=baseline", false, false, false))
        .await;
    let reg_rel = h
        .import_system(system_doc("ab-sys", "MODE=regressed", false, false, false))
        .await;
    let exp_rel = h
        .import_system(system_doc("ab-sys", "MODE=expensive", false, false, false))
        .await;
    h.apply_release("ab-init", "ab-sys", &base_rel, None).await;

    // (A) Regression on a zero_regression_tags case.
    let (st, _) = h
        .submit_eval(json!({
            "eval_id": "eval-regressed",
            "system": "ab-sys",
            "program": "main",
            "candidate_release": reg_rel,
            "cases": [
                {
                    "id": "c1",
                    "tags": ["basic"],
                    "input": "CASE_C1",
                    "assertions": { "output_contains": ["OK:"] }
                },
                {
                    "id": "c2",
                    "tags": ["critical"],
                    "input": "CASE_C2",
                    "assertions": { "output_contains": ["OK:"] }
                }
            ],
            "thresholds": {
                "zero_regression_tags": ["critical"]
            }
        }))
        .await;
    assert_eq!(st, reqwest::StatusCode::ACCEPTED);
    let (diag_reg, raw_len_reg) = h.wait_eval("eval-regressed").await;
    assert!(raw_len_reg <= DIAGNOSIS_MAX_BYTES, "len={raw_len_reg}");
    assert_eq!(diag_reg.verdict, EvalVerdict::Rejected);
    assert_eq!(
        diag_reg.primary_failure_class,
        Some(FailureClass::ZeroRegressionTagViolated)
    );
    assert_eq!(diag_reg.ab_summary.regressed, 1);
    assert_eq!(diag_reg.ab_summary.preserved, 1);
    assert_eq!(diag_reg.failed_cases.len(), 1);
    assert_eq!(diag_reg.failed_cases[0].case_id, "c2");

    // Attempting to promote the rejected eval keeps baseline active.
    let (gst, _) = h
        .submit_gate(json!({
            "gate_id": "gate-regressed",
            "system": "ab-sys",
            "candidate_release": reg_rel,
            "eval_id": "eval-regressed"
        }))
        .await;
    assert_eq!(gst, reqwest::StatusCode::ACCEPTED);
    let gate_reg = h.inspect_gate("gate-regressed", 15_000).await;
    assert_eq!(gate_reg.state, PromotionGateState::Rejected);
    let active = h.active_system("ab-sys").await;
    assert_eq!(active["release"], base_rel);
    assert_eq!(active["generation"], 1);

    // (B) Relative cost bound exceeded (candidate uses 900 tokens vs baseline 150 -> 6x > 1.5x).
    let (st_cost, _) = h
        .submit_eval(json!({
            "eval_id": "eval-cost-exceeded",
            "system": "ab-sys",
            "program": "main",
            "candidate_release": exp_rel,
            "cases": [
                {
                    "id": "c1",
                    "input": "CASE_C1",
                    "assertions": { "output_contains": ["OK:"] }
                }
            ],
            "thresholds": {
                "min_pass_rate": 1.0,
                "relative_cost_bounds": { "max_token_ratio": 1.5 }
            }
        }))
        .await;
    assert_eq!(st_cost, reqwest::StatusCode::ACCEPTED);
    let (diag_cost, raw_len_cost) = h.wait_eval("eval-cost-exceeded").await;
    assert!(raw_len_cost <= DIAGNOSIS_MAX_BYTES, "len={raw_len_cost}");
    assert_eq!(diag_cost.verdict, EvalVerdict::Rejected);
    assert_eq!(
        diag_cost.primary_failure_class,
        Some(FailureClass::CostBoundExceeded)
    );
    assert!(
        diag_cost
            .ab_summary
            .cost_ratios
            .as_ref()
            .and_then(|r| r.token_ratio)
            .is_some_and(|r| r >= 5.0)
    );
    let active_after = h.active_system("ab-sys").await;
    assert_eq!(active_after["release"], base_rel);
    assert_eq!(active_after["generation"], 1);

    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_gate_binds_baseline_rejects_unqualified_candidate_and_preflights_first_activation() {
    let h = TestHarness::start(2, false).await;
    let sys = "gate-evidence";
    let first = h
        .import_system(system_doc(sys, "MODE=baseline", false, false, false))
        .await;
    let second = h
        .import_system(system_doc(sys, "MODE=candidate_v2", false, false, false))
        .await;
    let candidate = h
        .import_system(system_doc(sys, "MODE=guard_fail", false, false, false))
        .await;
    let passing = json!({"system":sys, "program":"main", "candidate_release":candidate,
        "cases":[{"id":"pre","input":"PRE_OK","assertions":{"output_contains":["OK:"]}}]});
    let guard =
        json!([{"id":"guard","input":"GUARD_CASE","assertions":{"output_contains":["OK:"]}}]);
    let (status, _) = h
        .submit_gate(
            json!({"gate_id":"first-guard", "system":sys, "candidate_release":candidate,
        "eval":passing, "guard_cases":guard}),
        )
        .await;
    assert_eq!(status, reqwest::StatusCode::ACCEPTED);
    let rejected = h.inspect_gate("first-guard", 15_000).await;
    assert_eq!(rejected.state, PromotionGateState::Rejected, "{rejected:?}");
    assert!(rejected.apply_receipt.is_none());
    assert!(h.active_system(sys).await.is_null());
    let mut historic = passing.clone();
    historic["baseline_release"] = json!(first);
    let (status, _) = h
        .submit_gate(
            json!({"gate_id":"first-historic", "system":sys, "candidate_release":candidate,
        "eval":historic, "guard_cases":guard}),
        )
        .await;
    assert_eq!(status, reqwest::StatusCode::ACCEPTED);
    assert_eq!(
        h.inspect_gate("first-historic", 15_000).await.state,
        PromotionGateState::Rejected
    );
    assert!(h.active_system(sys).await.is_null());
    let (status, _) = h
        .submit_gate(
            json!({"gate_id":"first-ok", "system":sys, "candidate_release":candidate,
        "eval":passing, "guard_cases":passing["cases"]}),
        )
        .await;
    assert_eq!(status, reqwest::StatusCode::ACCEPTED);
    assert_eq!(
        h.inspect_gate("first-ok", 15_000).await.state,
        PromotionGateState::Accepted
    );
    assert_eq!(h.active_system(sys).await["release"], candidate);

    h.apply_release("active-a", sys, &first, Some(1)).await;
    let mut measured = passing.clone();
    measured["eval_id"] = json!("compared-to-first");
    measured["use_baseline_cache"] = json!(false);
    assert_eq!(
        h.submit_eval(measured.clone()).await.0,
        reqwest::StatusCode::ACCEPTED
    );
    let (diagnosis, _) = h.wait_eval("compared-to-first").await;
    assert_eq!(diagnosis.verdict, EvalVerdict::Passed);
    h.apply_release("active-b", sys, &second, Some(2)).await;
    let referenced = json!({"gate_id":"mismatched-link","system":sys,"candidate_release":candidate,"eval_id":"compared-to-first"});
    assert!(h.submit_gate(referenced.clone()).await.0.is_client_error());
    let mut explicit = referenced;
    explicit["baseline_release"] = json!(first);
    assert!(h.submit_gate(explicit).await.0.is_client_error());
    let mut inline = passing.clone();
    inline["baseline_release"] = json!(first);
    assert!(h.submit_gate(json!({"gate_id":"mismatched-inline","system":sys,"candidate_release":candidate,"eval":inline})).await.0.is_client_error());
    assert_eq!(h.active_system(sys).await["release"], second);

    let mut failing = passing;
    failing["cases"][0]["assertions"] = json!({"output_equals":"unreachable expected answer"});
    assert_eq!(
        h.submit_gate(
            json!({"gate_id":"both-fail","system":sys,"candidate_release":candidate,"eval":failing})
        )
        .await
        .0,
        reqwest::StatusCode::ACCEPTED
    );
    assert_eq!(
        h.inspect_gate("both-fail", 15_000).await.state,
        PromotionGateState::Rejected
    );
    assert_eq!(h.active_system(sys).await["release"], second);
    let listing: Value = h
        .http
        .get(format!(
            "{}/api/v1/evals/compared-to-first?include_cases=true",
            h.url
        ))
        .bearer_auth(ADMIN_TOKEN)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listing["cases"][0]["passed"], true);
    assert_eq!(listing["cases"][0]["case_id"], "pre");
    assert!(listing["cases"][0]["run_id"].is_string());
    assert_eq!(listing["case_arm"], "candidate");
    let baseline: Value = h
        .http
        .get(format!(
            "{}/api/v1/evals/compared-to-first?include_cases=true&case_arm=baseline",
            h.url
        ))
        .bearer_auth(ADMIN_TOKEN)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(baseline["case_arm"], "baseline");
    assert_eq!(baseline["baseline_cache_hit"], false);
    assert_eq!(baseline["baseline_release"], first);
    assert_eq!(baseline["evidence_source"], "archived");
    assert_eq!(baseline["verdict"], "passed");
    assert_eq!(baseline["cases"][0]["case_id"], "pre");
    assert_ne!(
        baseline["cases"][0]["run_id"],
        listing["cases"][0]["run_id"]
    );
    for query in [
        "case_arm=baseline",
        "include_cases=true&case_arm=guard",
        "include_cases=true&case_arm=baseline&case_arm=candidate",
    ] {
        assert!(
            h.http
                .get(format!("{}/api/v1/evals/compared-to-first?{query}", h.url))
                .bearer_auth(ADMIN_TOKEN)
                .send()
                .await
                .unwrap()
                .status()
                .is_client_error()
        );
    }
    assert!(
        h.http
            .get(format!(
                "{}/api/v1/gates/first-guard?include_cases=true&case_arm=baseline",
                h.url
            ))
            .bearer_auth(ADMIN_TOKEN)
            .send()
            .await
            .unwrap()
            .status()
            .is_client_error()
    );
    assert!(
        h.http
            .get(format!(
                "{}/api/v1/evals/compared-to-first?include_cases=true&case_arm=baseline",
                h.url
            ))
            .send()
            .await
            .unwrap()
            .status()
            .is_client_error()
    );
    let guard_rows: Value = h
        .http
        .get(format!(
            "{}/api/v1/gates/first-guard?include_cases=true",
            h.url
        ))
        .bearer_auth(ADMIN_TOKEN)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(guard_rows["eval_id"], "guard-first-guard");
    assert_eq!(guard_rows["cases"][0]["case_id"], "guard");
    assert_eq!(guard_rows["cases"][0]["passed"], false);
    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_3_guard_check_failure_triggers_automatic_rollback() {
    let h = TestHarness::start(2, false).await;
    guard_rollback(&h).await;
    h.shutdown().await;
}

async fn guard_rollback(h: &TestHarness) {
    let base_rel = h
        .import_system(system_doc("rb-sys", "MODE=baseline", false, false, false))
        .await;
    let cand_rel = h
        .import_system(system_doc("rb-sys", "MODE=guard_fail", false, false, false))
        .await;
    h.apply_release("rb-init", "rb-sys", &base_rel, None).await;

    let (st, _) = h
        .submit_gate(json!({
            "gate_id": "gate-guard-rollback",
            "system": "rb-sys",
            "candidate_release": cand_rel,
            "eval": {
                "system": "rb-sys",
                "program": "main",
                "candidate_release": cand_rel,
                "cases": [
                    {
                        "id": "pre-eval",
                        "input": "PRE_OK",
                        "assertions": { "output_contains": ["OK:"] }
                    }
                ]
            },
            "guard_cases": [
                {
                    "id": "post-guard",
                    "input": "GUARD_CASE",
                    "assertions": { "output_contains": ["OK:"] }
                }
            ]
        }))
        .await;
    assert_eq!(st, reqwest::StatusCode::ACCEPTED);

    let gate = h.inspect_gate("gate-guard-rollback", 15_000).await;
    assert_eq!(gate.state, PromotionGateState::RolledBack, "{gate:?}");
    assert_eq!(gate.expected_generation, Some(1));
    assert_eq!(gate.promoted_generation, Some(2));
    assert_eq!(gate.rolled_back_generation, Some(3));
    assert!(gate.apply_receipt.is_some());
    assert!(gate.rollback_receipt.is_some());
    assert_eq!(
        gate.guard_diagnosis.as_ref().map(|d| d.verdict),
        Some(EvalVerdict::Rejected)
    );

    let active = h.active_system("rb-sys").await;
    assert_eq!(active["release"], base_rel);
    assert_eq!(active["generation"], 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_4_concurrent_generation_conflict_transitions_to_superseded() {
    let h = TestHarness::start(2, false).await;
    generation_conflict(&h).await;
    h.shutdown().await;
}

async fn generation_conflict(h: &TestHarness) {
    let base_rel = h
        .import_system(system_doc("cas-sys", "MODE=baseline", false, false, false))
        .await;
    let cand_rel = h
        .import_system(system_doc(
            "cas-sys",
            "MODE=candidate_v2",
            false,
            false,
            false,
        ))
        .await;
    let external_rel = h
        .import_system(system_doc(
            "cas-sys",
            "MODE=external_v9",
            false,
            false,
            false,
        ))
        .await;
    let guard_fail_rel = h
        .import_system(system_doc(
            "cas-sys",
            "MODE=guard_fail",
            false,
            false,
            false,
        ))
        .await;
    h.apply_release("cas-init", "cas-sys", &base_rel, None)
        .await;

    // (A) Conflict during Promoting: external apply bumps gen 1 -> 2 while eval runs.
    let eval_barrier = Barrier::new();
    h.hooks
        .register_barrier("HOLD_FOR_PROMOTE_CAS", eval_barrier.clone());

    let (st, _) = h
        .submit_gate(json!({
            "gate_id": "gate-promote-conflict",
            "system": "cas-sys",
            "candidate_release": cand_rel,
            "expected_generation": 1,
            "eval": {
                "system": "cas-sys",
                "program": "main",
                "candidate_release": cand_rel,
                "baseline_release": base_rel,
                "cases": [
                    {
                        "id": "hold-eval",
                        "input": "HOLD_FOR_PROMOTE_CAS",
                        "assertions": { "output_contains": ["OK:"] }
                    }
                ]
            }
        }))
        .await;
    assert_eq!(st, reqwest::StatusCode::ACCEPTED);

    tokio::time::timeout(Duration::from_secs(5), eval_barrier.wait_entered())
        .await
        .expect("eval must enter barrier");

    // External operator applies `external_rel` concurrently -> generation 2!
    h.apply_release("ext-apply-1", "cas-sys", &external_rel, Some(1))
        .await;
    eval_barrier.release_all();

    let gate_a = h.inspect_gate("gate-promote-conflict", 15_000).await;
    assert_eq!(gate_a.state, PromotionGateState::Superseded, "{gate_a:?}");
    let active_a = h.active_system("cas-sys").await;
    assert_eq!(active_a["release"], external_rel);
    assert_eq!(active_a["generation"], 2);

    // (B) Conflict during RollingBack: gate promotes gen 2 -> 3, external apply bumps gen 3 -> 4
    // while GuardCheck is running, then GuardCheck fails -> RollingBack hits 409 -> Superseded!
    let guard_barrier = Barrier::new();
    h.hooks
        .register_barrier("HOLD_FOR_ROLLBACK_CAS", guard_barrier.clone());

    let (st_b, _) = h
        .submit_gate(json!({
            "gate_id": "gate-rollback-conflict",
            "system": "cas-sys",
            "candidate_release": guard_fail_rel,
            "baseline_release": external_rel,
            "expected_generation": 2,
            "eval": {
                "system": "cas-sys",
                "program": "main",
                "candidate_release": guard_fail_rel,
                "baseline_release": external_rel,
                "cases": [
                    {
                        "id": "pre-ok",
                        "input": "SIMPLE_OK",
                        "assertions": { "output_contains": ["OK:"] }
                    }
                ]
            },
            "guard_cases": [
                {
                    "id": "guard-conflict",
                    "input": "GUARD_CASE HOLD_FOR_ROLLBACK_CAS",
                    "assertions": { "output_contains": ["OK:"] }
                }
            ]
        }))
        .await;
    assert_eq!(st_b, reqwest::StatusCode::ACCEPTED);

    tokio::time::timeout(Duration::from_secs(10), guard_barrier.wait_entered())
        .await
        .expect("guard case must enter barrier after promotion to gen 3");

    let active_mid = h.active_system("cas-sys").await;
    assert_eq!(active_mid["release"], guard_fail_rel);
    assert_eq!(active_mid["generation"], 3);

    // External hotfix supersedes gen 3 -> gen 4 before rollback executes.
    h.apply_release("ext-hotfix-2", "cas-sys", &cand_rel, Some(3))
        .await;
    guard_barrier.release_all();

    let gate_b = h.inspect_gate("gate-rollback-conflict", 15_000).await;
    assert_eq!(gate_b.state, PromotionGateState::Superseded, "{gate_b:?}");
    assert_eq!(gate_b.promoted_generation, Some(3));
    assert_eq!(gate_b.rolled_back_generation, None);

    // External hotfix at gen 4 remains untouched.
    let active_final = h.active_system("cas-sys").await;
    assert_eq!(active_final["release"], cand_rel);
    assert_eq!(active_final["generation"], 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_5_explicit_gate_abort_during_guard_check_rolls_back_safely() {
    let h = TestHarness::start(2, false).await;
    let base_rel = h
        .import_system(system_doc(
            "abort-sys",
            "MODE=baseline",
            false,
            false,
            false,
        ))
        .await;
    let cand_rel = h
        .import_system(system_doc(
            "abort-sys",
            "MODE=candidate_v2",
            false,
            false,
            false,
        ))
        .await;
    h.apply_release("abort-init", "abort-sys", &base_rel, None)
        .await;

    // (A) Abort during GuardCheck -> automatic CAS rollback to baseline.
    let guard_barrier = Barrier::new();
    h.hooks
        .register_barrier("HOLD_FOR_ABORT_GUARD", guard_barrier.clone());

    let (st, _) = h
        .submit_gate(json!({
            "gate_id": "gate-abort-guard",
            "system": "abort-sys",
            "candidate_release": cand_rel,
            "eval": {
                "system": "abort-sys",
                "program": "main",
                "candidate_release": cand_rel,
                "cases": [
                    {
                        "id": "pre-ok",
                        "input": "OK_PRE",
                        "assertions": { "output_contains": ["OK:"] }
                    }
                ]
            },
            "guard_cases": [
                {
                    "id": "slow-guard",
                    "input": "HOLD_FOR_ABORT_GUARD",
                    "assertions": { "output_contains": ["OK:"] }
                }
            ]
        }))
        .await;
    assert_eq!(st, reqwest::StatusCode::ACCEPTED);

    tokio::time::timeout(Duration::from_secs(10), guard_barrier.wait_entered())
        .await
        .expect("guard case must enter execution");

    let mid = h.inspect_gate("gate-abort-guard", 0).await;
    assert_eq!(mid.state, PromotionGateState::GuardCheck);
    assert_eq!(mid.promoted_generation, Some(2));

    let (abort_status, abort_body) = h
        .abort_gate("gate-abort-guard", "operator emergency abort")
        .await;
    assert_eq!(abort_status, reqwest::StatusCode::ACCEPTED, "{abort_body}");

    // Note: we do NOT release `guard_barrier`; abort cancels the in-flight guard run cleanly!
    let final_gate = h.inspect_gate("gate-abort-guard", 15_000).await;
    assert_eq!(
        final_gate.state,
        PromotionGateState::RolledBack,
        "{final_gate:?}"
    );
    assert!(final_gate.abort_requested);
    assert_eq!(
        final_gate.abort_reason.as_deref(),
        Some("operator emergency abort")
    );
    assert_eq!(final_gate.promoted_generation, Some(2));
    assert_eq!(final_gate.rolled_back_generation, Some(3));
    assert!(final_gate.rollback_receipt.is_some());

    let active = h.active_system("abort-sys").await;
    assert_eq!(active["release"], base_rel);
    assert_eq!(active["generation"], 3);

    // (B) Abort during Evaluating (before promotion) -> Aborted with zero generation change.
    let eval_barrier = Barrier::new();
    h.hooks
        .register_barrier("HOLD_FOR_ABORT_EVAL", eval_barrier.clone());

    let (st2, _) = h
        .submit_gate(json!({
            "gate_id": "gate-abort-eval",
            "system": "abort-sys",
            "candidate_release": cand_rel,
            "eval": {
                "system": "abort-sys",
                "program": "main",
                "candidate_release": cand_rel,
                "use_baseline_cache": false,
                "cases": [
                    {
                        "id": "slow-eval",
                        "input": "HOLD_FOR_ABORT_EVAL",
                        "assertions": { "output_contains": ["OK:"] }
                    }
                ]
            }
        }))
        .await;
    assert_eq!(st2, reqwest::StatusCode::ACCEPTED);
    tokio::time::timeout(Duration::from_secs(10), eval_barrier.wait_entered())
        .await
        .expect("eval must enter barrier");

    let (ab2_st, _) = h.abort_gate("gate-abort-eval", "stop pre-promote").await;
    assert_eq!(ab2_st, reqwest::StatusCode::ACCEPTED);
    let gate2 = h.inspect_gate("gate-abort-eval", 15_000).await;
    assert_eq!(gate2.state, PromotionGateState::Aborted, "{gate2:?}");
    assert_eq!(gate2.promoted_generation, None);
    let active2 = h.active_system("abort-sys").await;
    assert_eq!(active2["generation"], 3);

    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_6_change_policy_static_rejection_runs_zero_cases() {
    let h = TestHarness::start(2, false).await;
    let base_rel = h
        .import_system(system_doc("pol-sys", "MODE=baseline", false, false, false))
        .await;
    let cand_prompt = h
        .import_system(system_doc(
            "pol-sys",
            "MODE=candidate_v2",
            false,
            false,
            false,
        ))
        .await;
    let cand_resource = h
        .import_system(system_doc(
            "pol-sys",
            "MODE=candidate_v2",
            false,
            true,
            false,
        ))
        .await;
    let cand_floor = h
        .import_system(system_doc("pol-sys", "MODE=baseline", false, false, true))
        .await;
    h.apply_release("pol-init", "pol-sys", &base_rel, None)
        .await;

    assert_eq!(h.hooks.calls(), 0);

    // 1. Unauthorized module change (only `model` allowed, but `prompt` changed).
    let (st1, _) = h
        .submit_eval(json!({
            "eval_id": "pol-deny-module",
            "system": "pol-sys",
            "program": "main",
            "candidate_release": cand_prompt,
            "change_policy": {
                "allowed_modules": ["model"],
                "forbid_floor_changes": [],
                "forbid_new_resources": false
            },
            "cases": [{ "id": "c1", "input": "hi" }]
        }))
        .await;
    assert_eq!(st1, reqwest::StatusCode::ACCEPTED);
    let (d1, len1) = h.wait_eval("pol-deny-module").await;
    assert!(len1 <= DIAGNOSIS_MAX_BYTES);
    assert_eq!(d1.verdict, EvalVerdict::Rejected);
    assert_eq!(d1.stage, EvalStage::PolicyCheck);
    assert_eq!(
        d1.primary_failure_class,
        Some(FailureClass::ChangePolicyViolation)
    );
    assert!(!d1.policy_violations.is_empty());

    // 2. New resource forbidden.
    let (st2, _) = h
        .submit_eval(json!({
            "eval_id": "pol-deny-resource",
            "system": "pol-sys",
            "program": "main",
            "candidate_release": cand_resource,
            "change_policy": {
                "allowed_modules": [],
                "forbid_floor_changes": [],
                "forbid_new_resources": true
            },
            "cases": [{ "id": "c1", "input": "hi" }]
        }))
        .await;
    assert_eq!(st2, reqwest::StatusCode::ACCEPTED);
    let (d2, _) = h.wait_eval("pol-deny-resource").await;
    assert_eq!(d2.verdict, EvalVerdict::Rejected);
    assert_eq!(d2.stage, EvalStage::PolicyCheck);
    assert_eq!(
        d2.primary_failure_class,
        Some(FailureClass::ChangePolicyViolation)
    );

    // 3. Policy floor change forbidden.
    let (st3, _) = h
        .submit_eval(json!({
            "eval_id": "pol-deny-floor",
            "system": "pol-sys",
            "program": "main",
            "candidate_release": cand_floor,
            "change_policy": {
                "allowed_modules": [],
                "forbid_floor_changes": ["policy"],
                "forbid_new_resources": false
            },
            "cases": [{ "id": "c1", "input": "hi" }]
        }))
        .await;
    assert_eq!(st3, reqwest::StatusCode::ACCEPTED);
    let (d3, _) = h.wait_eval("pol-deny-floor").await;
    assert_eq!(d3.verdict, EvalVerdict::Rejected);
    assert_eq!(d3.stage, EvalStage::PolicyCheck);
    assert_eq!(
        d3.primary_failure_class,
        Some(FailureClass::ChangePolicyViolation)
    );

    // Strictly ZERO model calls across all 3 statically rejected evaluations!
    assert_eq!(
        h.hooks.calls(),
        0,
        "static ChangePolicy must reject before any case runs"
    );

    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_7_sandbox_verifier_real_execution_and_readonly_tamper_rejection() {
    let h = TestHarness::start(2, true).await;
    let base_rel = h
        .import_system(system_doc("vf-sys", "MODE=baseline", false, false, false))
        .await;
    let tamper_rel = h
        .import_system(system_doc("vf-sys", "MODE=tamper", true, false, false))
        .await;
    h.apply_release("vf-init", "vf-sys", &base_rel, None).await;

    // Build a small tar.gz fixture archive with a readonly spec file.
    let mut tar_bytes = Vec::new();
    {
        let gz = flate2::write::GzEncoder::new(&mut tar_bytes, flate2::Compression::default());
        let mut tar_builder = tar::Builder::new(gz);
        let spec_data = b"EXPECTED=42\n";
        let mut hdr = tar::Header::new_gnu();
        hdr.set_size(spec_data.len() as u64);
        hdr.set_mode(0o644);
        hdr.set_cksum();
        tar_builder
            .append_data(&mut hdr, "tests/spec.txt", &spec_data[..])
            .unwrap();
        tar_builder.finish().unwrap();
    }
    let archive_b64 = base64::engine::general_purpose::STANDARD.encode(&tar_bytes);

    // (A) Readonly tamper check works on every platform BEFORE invoking external sandbox verifier.
    let (st_tamper, _) = h
        .submit_eval(json!({
            "eval_id": "eval-tamper",
            "system": "vf-sys",
            "program": "main",
            "candidate_release": tamper_rel,
            "baseline_release": null,
            "cases": [
                {
                    "id": "tamper-case",
                    "input": "TAMPER:{{workspace}}/tests/spec.txt".replace('/', std::path::MAIN_SEPARATOR_STR),
                    "workspace": {
                        "files": { "answer.txt": "42\n" },
                        "archive_tar_gz_base64": archive_b64,
                        "readonly_paths": ["tests/spec.txt"]
                    },
                    "verifier": {
                        "program": "python3",
                        "args": ["-I", "-c", "import sys; sys.exit(0)"]
                    }
                }
            ]
        }))
        .await;
    assert_eq!(st_tamper, reqwest::StatusCode::ACCEPTED);
    let (d_tamper, len_tamper) = h.wait_eval("eval-tamper").await;
    assert!(len_tamper <= DIAGNOSIS_MAX_BYTES);
    assert_eq!(d_tamper.verdict, EvalVerdict::Rejected, "{d_tamper:?}");
    assert_eq!(
        d_tamper.primary_failure_class,
        Some(FailureClass::VerifierTamperRejected),
        "{d_tamper:?}"
    );
    assert_eq!(
        d_tamper.failed_cases[0]
            .verifier_failure
            .as_ref()
            .unwrap()
            .tampered_paths,
        vec!["tests/spec.txt".to_string()]
    );

    // Probe real OS sandbox availability (nofy-proc-daemon Landlock + seccomp).
    if let Err(err) = h.host.loader().probe() {
        if std::env::var("NOFY_REQUIRE_SANDBOX").as_deref() == Ok("1") {
            panic!("NOFY_REQUIRE_SANDBOX=1 requires working sandbox isolation: {err}");
        }
        assert!(
            err.to_string().contains("isolation_unavailable"),
            "unexpected sandbox probe error: {err}"
        );
        // Verify fail-closed behavior when isolation is unavailable.
        let (st_fc, _) = h
            .submit_eval(json!({
                "eval_id": "eval-fail-closed",
                "system": "vf-sys",
                "program": "main",
                "candidate_release": base_rel,
                "cases": [{
                    "id": "fc",
                    "input": "hi",
                    "verifier": { "program": "python3", "args": ["-c", "print('{}')"] }
                }]
            }))
            .await;
        assert_eq!(st_fc, reqwest::StatusCode::ACCEPTED);
        let (d_fc, _) = h.wait_eval("eval-fail-closed").await;
        assert_eq!(d_fc.verdict, EvalVerdict::Rejected);
        assert_eq!(
            d_fc.primary_failure_class,
            Some(FailureClass::IsolationUnavailable)
        );
        h.shutdown().await;
        return;
    }

    // (B) Real sandbox pass: verify read-only workspace & denied network inside nofy-proc-daemon!
    let pass_script = "\
import json, os, socket, sys
ws = os.environ['NOFY_EVAL_WORKSPACE']
assert open(os.path.join(ws, 'answer.txt')).read().strip() == '42'
assert open(os.path.join(ws, 'tests/spec.txt')).read().strip() == 'EXPECTED=42'
payload = json.load(sys.stdin)
assert 'OK:' in payload['output']
try:
    open(os.path.join(ws, 'answer.txt'), 'w').write('mutated')
    sys.stderr.write('workspace was unexpectedly writable\\n')
    sys.exit(9)
except PermissionError:
    pass
try:
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.close()
    sys.stderr.write('network socket was unexpectedly allowed\\n')
    sys.exit(10)
except OSError:
    pass
print(json.dumps({'score': 1.0, 'checks': [{'name': 'ro_no_net', 'ok': True}], 'failed_tests': []}))
";
    let (st_pass, _) = h
        .submit_eval(json!({
            "eval_id": "eval-sandbox-pass",
            "system": "vf-sys",
            "program": "main",
            "candidate_release": base_rel,
            "use_baseline_cache": false,
            "cases": [{
                "id": "real-pass",
                "input": "solve-42",
                "workspace": {
                    "files": { "answer.txt": "42\n" },
                    "archive_tar_gz_base64": archive_b64,
                    "readonly_paths": ["tests/spec.txt"]
                },
                "verifier": {
                    "program": "python3",
                    "args": ["-I", "-c", pass_script],
                    "timeout_ms": 15000
                }
            }]
        }))
        .await;
    assert_eq!(st_pass, reqwest::StatusCode::ACCEPTED);
    let (d_pass, len_pass) = h.wait_eval("eval-sandbox-pass").await;
    assert!(len_pass <= DIAGNOSIS_MAX_BYTES);
    assert_eq!(d_pass.verdict, EvalVerdict::Passed, "{d_pass:?}");

    // (B2) Explicit tree verifier: nested Python must start from the
    // actual mounted guest workspace, with the ELF loader's lexical aliases
    // preserved even on merged-/usr Debian/Ubuntu/WSL.
    let tree_script = r#"
import json, os, subprocess, sys
ws = os.environ["NOFY_EVAL_WORKSPACE"]
assert os.getcwd() == ws, (os.getcwd(), ws)
assert open("answer.txt").read().strip() == "42"
child = subprocess.check_output([sys.executable, "-B", "-c",
    "from pathlib import Path; print(Path('answer.txt').read_text().strip())"], text=True)
assert child.strip() == "42", child
try:
    open("answer.txt", "w").write("changed")
    raise AssertionError("tree verifier workspace writable")
except OSError:
    pass
print(json.dumps({"checks": [{"name": "namespace_tree_nested_readonly", "ok": True}]}))
"#;
    let (st_tree, _) = h
        .submit_eval(json!({
            "eval_id": "eval-tree-verifier",
            "system": "vf-sys",
            "program": "main",
            "candidate_release": base_rel,
            "use_baseline_cache": false,
            "cases": [{
                "id": "tree-pass",
                "input": "solve-42",
                "workspace": {
                    "files": { "answer.txt": "42\n" },
                    "readonly_paths": ["answer.txt"]
                },
                "verifier": {
                    "program": "python3",
                    "args": ["-B", "-I", "-c", tree_script],
                    "processes": "tree",
                    "timeout_ms": 15000
                }
            }]
        }))
        .await;
    assert_eq!(st_tree, reqwest::StatusCode::ACCEPTED);
    let (d_tree, len_tree) = h.wait_eval("eval-tree-verifier").await;
    assert!(len_tree <= DIAGNOSIS_MAX_BYTES);
    assert_eq!(d_tree.verdict, EvalVerdict::Passed, "{d_tree:?}");

    // (C) Real sandbox failures: JSON failed_tests + non-JSON stderr_tail <= 2 KiB.
    let json_fail_script = "\
import json, sys
print(json.dumps({'failed_tests': ['test_alpha', 'test_beta'], 'score': 0.25}))
sys.exit(1)
";
    let raw_fail_script = "\
import sys
sys.stderr.write('E' * 4096 + 'TAIL_END_MARKER')
sys.exit(2)
";
    let (st_fail, _) = h
        .submit_eval(json!({
            "eval_id": "eval-sandbox-fail",
            "system": "vf-sys",
            "program": "main",
            "candidate_release": base_rel,
            "use_baseline_cache": false,
            "cases": [
                {
                    "id": "fail-json",
                    "input": "x",
                    "verifier": {
                        "program": "python3",
                        "args": ["-I", "-c", json_fail_script],
                        "timeout_ms": 15000
                    }
                },
                {
                    "id": "fail-raw-stderr",
                    "input": "y",
                    "verifier": {
                        "program": "python3",
                        "args": ["-I", "-c", raw_fail_script],
                        "timeout_ms": 15000
                    }
                }
            ],
            "thresholds": { "min_pass_rate": 1.0 }
        }))
        .await;
    assert_eq!(st_fail, reqwest::StatusCode::ACCEPTED);
    let (d_fail, len_fail) = h.wait_eval("eval-sandbox-fail").await;
    assert!(len_fail <= DIAGNOSIS_MAX_BYTES);
    assert_eq!(d_fail.verdict, EvalVerdict::Rejected, "{d_fail:?}");
    let json_case = d_fail
        .failed_cases
        .iter()
        .find(|c| c.case_id == "fail-json")
        .expect("fail-json diagnosis present");
    let vf_json = json_case.verifier_failure.as_ref().unwrap();
    assert_eq!(vf_json.exit_code, Some(1));
    assert_eq!(vf_json.failed_tests, vec!["test_alpha", "test_beta"]);
    assert_eq!(vf_json.score, Some(0.25));

    let raw_case = d_fail
        .failed_cases
        .iter()
        .find(|c| c.case_id == "fail-raw-stderr")
        .expect("fail-raw-stderr diagnosis present");
    let vf_raw = raw_case.verifier_failure.as_ref().unwrap();
    assert_eq!(vf_raw.exit_code, Some(2));
    assert!(vf_raw.stderr_tail.len() <= STDERR_TAIL_MAX_BYTES);
    assert!(
        vf_raw.stderr_tail.ends_with("TAIL_END_MARKER"),
        "stderr_tail={}",
        vf_raw.stderr_tail
    );

    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_8_concurrency_one_zero_deadlock_managed_sqlite_and_restart_recovery() {
    // Start with concurrency == 1 to prove zero deadlock under single-slot worker.
    let h = TestHarness::start(1, false).await;
    let base_rel = h
        .import_system(system_doc(
            "conc1-sys",
            "MODE=baseline",
            false,
            false,
            false,
        ))
        .await;
    let cand_rel = h
        .import_system(system_doc(
            "conc1-sys",
            "MODE=candidate_v2",
            false,
            false,
            false,
        ))
        .await;
    h.apply_release("c1-init", "conc1-sys", &base_rel, None)
        .await;

    // 1. Full A/B eval (3 cases -> 6 runs) + promotion + 2 guard cases under concurrency == 1.
    let (st, _) = h
        .submit_gate(json!({
            "gate_id": "gate-conc1",
            "system": "conc1-sys",
            "candidate_release": cand_rel,
            "eval": {
                "system": "conc1-sys",
                "program": "main",
                "candidate_release": cand_rel,
                "cases": [
                    { "id": "c1", "input": "one", "assertions": { "output_contains": ["OK:"] } },
                    { "id": "c2", "input": "two", "assertions": { "output_contains": ["OK:"] } },
                    { "id": "c3", "input": "three", "assertions": { "output_contains": ["OK:"] } }
                ],
                "thresholds": { "min_pass_rate": 1.0 }
            },
            "guard_cases": [
                { "id": "g1", "input": "guard-1", "assertions": { "output_contains": ["OK:v2:"] } },
                { "id": "g2", "input": "guard-2", "assertions": { "output_contains": ["OK:v2:"] } }
            ]
        }))
        .await;
    assert_eq!(st, reqwest::StatusCode::ACCEPTED);

    let gate = tokio::time::timeout(
        Duration::from_secs(20),
        h.inspect_gate("gate-conc1", 18_000),
    )
    .await
    .expect("concurrency == 1 promotion must complete without deadlock");
    assert_eq!(gate.state, PromotionGateState::Accepted, "{gate:?}");
    assert_eq!(gate.promoted_generation, Some(2));

    // 2. Verify eval.sqlite exists and is registered in managed_sqlite_files.
    let canonical_state = std::fs::canonicalize(&h.state_dir).unwrap();
    let expected_db = canonical_state.join("eval").join("eval.sqlite");
    assert!(
        expected_db.is_file(),
        "eval.sqlite missing at {}",
        expected_db.display()
    );

    let ext_check = EvalGateExtension::open(&canonical_state).unwrap();
    let lifecycle = ext_check.lifecycle(h.host.context(), CancellationToken::new());
    assert_eq!(lifecycle.managed_sqlite_files, vec![expected_db.clone()]);

    // Verify microkernel `runtime_history` rejects relocating into `<state_dir>/eval`
    // because `eval.sqlite` is registered via `managed_sqlite_files`.
    let rh_doc = json!({
        "schema_version": 1,
        "name": "rh-overlap-test",
        "modules": [
            {
                "reference": { "id": "overlap-history", "version": "1" },
                "factory": "resource.runtime_store",
                "config": {
                    "backend": {
                        "id": "overlap-eval-dir",
                        "directory": canonical_state.join("eval").to_string_lossy()
                    }
                }
            },
            {
                "reference": { "id": "model", "version": "1" },
                "factory": "test.eval_model",
                "config": {}
            },
            {
                "reference": { "id": "prompt", "version": "1" },
                "factory": "prompt.static",
                "config": { "text": "MODE=baseline" }
            }
        ],
        "programs": {
            "main": {
                "kind": "agent",
                "definition": {
                    "name": "main",
                    "model": { "id": "model", "version": "1" },
                    "prompt": { "id": "prompt", "version": "1" }
                }
            }
        }
    });
    let rh_rel = h.import_system(rh_doc).await;
    let plan_resp = h
        .http
        .post(format!("{}/api/v1/resources/inspect", h.url))
        .bearer_auth(ADMIN_TOKEN)
        .json(&json!({
            "kind": "runtime_storage",
            "action": "plan",
            "params": {
                "scope": "instance-runtime",
                "target": {
                    "system": "rh-overlap-test",
                    "release": rh_rel,
                    "module": { "id": "overlap-history", "version": "1" }
                }
            }
        }))
        .send()
        .await
        .unwrap();
    let plan_status = plan_resp.status();
    let plan_body: Value = plan_resp.json().await.unwrap();
    assert_eq!(
        plan_status,
        reqwest::StatusCode::UNPROCESSABLE_ENTITY,
        "expected managed_sqlite_files overlap rejection, got {plan_status}: {plan_body}"
    );
    assert!(
        plan_body
            .to_string()
            .contains("extension-managed SQLite directory"),
        "{plan_body}"
    );

    // 3. Simulate host restart crash recovery: shut down host, enqueue an unfinished eval
    // directly in eval.sqlite, restart fresh KernelHost at concurrency == 1, and verify
    // the background worker automatically resumes and completes it.
    let (temp, state_dir) = h.shutdown().await;
    let recovered_eval_id = "eval-restart-recovery-1".to_owned();
    {
        let store = nofy_agent_eval::EvalStore::open(&state_dir).unwrap();
        let req: EvalRunRequest = serde_json::from_value(json!({
            "eval_id": recovered_eval_id,
            "system": "conc1-sys",
            "program": "main",
            "candidate_release": cand_rel,
            "baseline_release": base_rel,
            "cases": [
                { "id": "rec-1", "input": "after-restart", "assertions": { "output_contains": ["OK:v2:"] } }
            ],
            "thresholds": { "min_pass_rate": 1.0 }
        }))
        .unwrap();
        let req_digest = content_digest(&req).unwrap();
        let init_diag = EvalDiagnosis::pending(
            recovered_eval_id.clone(),
            EvalStage::Evaluating,
            EvalSubject {
                system: "conc1-sys".into(),
                program: "main".into(),
                candidate_release: cand_rel.clone(),
                baseline_release: Some(base_rel.clone()),
                changed_modules: vec![],
            },
            1,
        );
        store
            .insert_eval_run(
                recovered_eval_id.clone(),
                req_digest,
                Some(base_rel.clone()),
                req,
                init_diag,
            )
            .await
            .unwrap();
        store
            .update_eval_stage(
                &recovered_eval_id,
                "evaluating",
                EvalStage::Evaluating,
                Some(base_rel.clone()),
                None,
            )
            .await
            .unwrap();
    }

    let h2 = TestHarness::start_in(temp, state_dir, 1, false, ModelHooks::new()).await;
    let (recovered_diag, recovered_len) = h2.wait_eval(&recovered_eval_id).await;
    assert!(recovered_len <= DIAGNOSIS_MAX_BYTES);
    assert_eq!(
        recovered_diag.verdict,
        EvalVerdict::Passed,
        "{recovered_diag:?}"
    );
    assert_eq!(recovered_diag.stage, EvalStage::Completed);
    let _ = Path::new(&h2.state_dir);

    h2.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_9_auth_hardening_baseline_resources_verifier_scope_and_host_path_rejection() {
    let h = TestHarness::start(2, true).await;
    let plain_base = h
        .import_system(system_doc("auth-sys", "MODE=baseline", false, false, false))
        .await;
    let plain_cand = h
        .import_system(system_doc(
            "auth-sys",
            "MODE=candidate_v2",
            false,
            false,
            false,
        ))
        .await;
    let res_rel = h
        .import_system(system_doc("auth-sys", "MODE=baseline", false, true, false))
        .await;
    h.apply_release("auth-init-1", "auth-sys", &plain_base, None)
        .await;

    // 1. Token lacking Scope::Resources cannot pass a resource-bearing `baseline_release`
    //    (prevents bypassing Scope::Resources via guard_check failure -> RollingBack).
    let resp_base_res = h
        .http
        .post(format!("{}/api/v1/gates", h.url))
        .bearer_auth(LIMITED_TOKEN)
        .json(&json!({
            "gate_id": "gate-auth-base-res",
            "system": "auth-sys",
            "candidate_release": plain_cand,
            "baseline_release": res_rel,
            "eval": {
                "system": "auth-sys",
                "program": "main",
                "candidate_release": plain_cand,
                "baseline_release": res_rel,
                "cases": [{ "id": "c1", "input": "hi" }]
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp_base_res.status(),
        reqwest::StatusCode::FORBIDDEN,
        "expected 403 for resource-bearing baseline_release without Scope::Resources"
    );

    // 2. Token lacking Scope::Resources cannot submit an eval with a SandboxVerifierSpec.
    let resp_eval_vf = h
        .http
        .post(format!("{}/api/v1/evals", h.url))
        .bearer_auth(LIMITED_TOKEN)
        .json(&json!({
            "eval_id": "eval-auth-vf",
            "system": "auth-sys",
            "program": "main",
            "candidate_release": plain_cand,
            "cases": [{
                "id": "c1",
                "input": "hi",
                "verifier": { "program": "python3", "args": ["-I", "-c", "print('{}')"] }
            }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp_eval_vf.status(),
        reqwest::StatusCode::FORBIDDEN,
        "expected 403 for eval verifier without Scope::Resources"
    );

    // 3. Token lacking Scope::Resources cannot submit a gate with verifier in guard_cases.
    let resp_gate_vf = h
        .http
        .post(format!("{}/api/v1/gates", h.url))
        .bearer_auth(LIMITED_TOKEN)
        .json(&json!({
            "gate_id": "gate-auth-vf",
            "system": "auth-sys",
            "candidate_release": plain_cand,
            "eval": {
                "system": "auth-sys",
                "program": "main",
                "candidate_release": plain_cand,
                "cases": [{ "id": "c1", "input": "hi" }]
            },
            "guard_cases": [{
                "id": "g1",
                "input": "hi",
                "verifier": { "program": "python3", "args": ["-I", "-c", "print('{}')"] }
            }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp_gate_vf.status(),
        reqwest::StatusCode::FORBIDDEN,
        "expected 403 for gate guard verifier without Scope::Resources"
    );

    // 4. When the active release itself uses resources, omitting `baseline_release` still
    //    resolves to the resource-bearing active release and requires Scope::Resources.
    h.apply_release("auth-init-2", "auth-sys", &res_rel, Some(1))
        .await;
    let resp_active_res = h
        .http
        .post(format!("{}/api/v1/gates", h.url))
        .bearer_auth(LIMITED_TOKEN)
        .json(&json!({
            "gate_id": "gate-auth-active-res",
            "system": "auth-sys",
            "candidate_release": plain_cand,
            "eval": {
                "system": "auth-sys",
                "program": "main",
                "candidate_release": plain_cand,
                "cases": [{ "id": "c1", "input": "hi" }]
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp_active_res.status(),
        reqwest::StatusCode::FORBIDDEN,
        "expected 403 when active baseline uses resources"
    );

    // 5. Forbidden verifier env keys (LD_PRELOAD, PATH) rejected eagerly with 422.
    for (k, v) in [("LD_PRELOAD", "evil.so"), ("PATH", "hijack")] {
        let (st, body) = h
            .submit_eval(json!({
                "eval_id": format!("eval-bad-env-{k}"),
                "system": "auth-sys",
                "program": "main",
                "candidate_release": plain_cand,
                "cases": [{
                    "id": "c1",
                    "input": "hi",
                    "verifier": {
                        "program": "python3",
                        "args": ["-I", "-c", "print('{}')"],
                        "env": { k: v }
                    }
                }]
            }))
            .await;
        assert_eq!(st, reqwest::StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }

    // 6. Sensitive host directory in `runtime_paths` (and private state_dir) is rejected eagerly with 422.
    let sensitive_dir = PathBuf::from(std::path::MAIN_SEPARATOR_STR)
        .join("etc")
        .to_string_lossy()
        .into_owned();
    let (st_sens, body_sens) = h
        .submit_eval(json!({
            "eval_id": "eval-sensitive-mount",
            "system": "auth-sys",
            "program": "main",
            "candidate_release": plain_cand,
            "baseline_release": plain_base,
            "cases": [{
                "id": "c1",
                "input": "hi",
                "verifier": {
                    "program": "python3",
                    "args": ["-I", "-c", "print('{}')"],
                    "runtime_paths": [sensitive_dir]
                }
            }]
        }))
        .await;
    assert_eq!(
        st_sens,
        reqwest::StatusCode::UNPROCESSABLE_ENTITY,
        "expected 422 for sensitive host directory mount: {body_sens}"
    );
    let (st_priv, body_priv) = h
        .submit_eval(json!({
            "eval_id": "eval-private-mount",
            "system": "auth-sys",
            "program": "main",
            "candidate_release": plain_cand,
            "baseline_release": plain_base,
            "cases": [{
                "id": "c1",
                "input": "hi",
                "verifier": {
                    "program": "python3",
                    "args": ["-I", "-c", "print('{}')"],
                    "runtime_paths": [h.state_dir.to_string_lossy()]
                }
            }]
        }))
        .await;
    assert_eq!(
        st_priv,
        reqwest::StatusCode::UNPROCESSABLE_ENTITY,
        "expected 422 for private state_dir mount: {body_priv}"
    );

    // 7. Oversized path parameters on GET /evals, GET /gates, POST /gates/.../abort -> 422.
    let huge_id = "x".repeat(200);
    let (st_e, _) = h.inspect_eval_raw(&huge_id, 0).await;
    assert_eq!(st_e, reqwest::StatusCode::UNPROCESSABLE_ENTITY);
    let resp_g = h
        .http
        .get(format!("{}/api/v1/gates/{huge_id}", h.url))
        .bearer_auth(ADMIN_TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(resp_g.status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);
    let (st_a, _) = h.abort_gate(&huge_id, "bad").await;
    assert_eq!(st_a, reqwest::StatusCode::UNPROCESSABLE_ENTITY);

    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_10_poison_pill_validation_and_queue_isolation() {
    let h = TestHarness::start(2, false).await;
    let base_rel = h
        .import_system(system_doc("q-sys", "MODE=baseline", false, false, false))
        .await;
    let cand_rel = h
        .import_system(system_doc(
            "q-sys",
            "MODE=candidate_v2",
            false,
            false,
            false,
        ))
        .await;
    h.apply_release("q-init", "q-sys", &base_rel, None).await;

    // 1. Malformed case.input, corrupt tar.gz base64, invalid JSON pointer, and missing
    //    guard_program are all rejected eagerly with 422 before hitting SQLite.
    let (st_in, b_in) = h
        .submit_eval(json!({
            "eval_id": "bad-input",
            "system": "q-sys",
            "program": "main",
            "candidate_release": cand_rel,
            "cases": [{ "id": "c1", "input": 12345 }]
        }))
        .await;
    assert_eq!(st_in, reqwest::StatusCode::UNPROCESSABLE_ENTITY, "{b_in}");

    let (st_tar, b_tar) = h
        .submit_eval(json!({
            "eval_id": "bad-tar",
            "system": "q-sys",
            "program": "main",
            "candidate_release": cand_rel,
            "cases": [{
                "id": "c1",
                "input": "hi",
                "workspace": { "archive_tar_gz_base64": "!!!not-base64!!!" }
            }]
        }))
        .await;
    assert_eq!(st_tar, reqwest::StatusCode::UNPROCESSABLE_ENTITY, "{b_tar}");

    let (st_ptr, b_ptr) = h
        .submit_eval(json!({
            "eval_id": "bad-ptr",
            "system": "q-sys",
            "program": "main",
            "candidate_release": cand_rel,
            "cases": [{
                "id": "c1",
                "input": "hi",
                "assertions": { "json_pointer_equals": { "missing-leading-slash": 1 } }
            }]
        }))
        .await;
    assert_eq!(st_ptr, reqwest::StatusCode::UNPROCESSABLE_ENTITY, "{b_ptr}");

    let (st_gp, b_gp) = h
        .submit_gate(json!({
            "gate_id": "bad-guard-prog",
            "system": "q-sys",
            "candidate_release": cand_rel,
            "guard_program": "nonexistent_program",
            "eval": {
                "system": "q-sys",
                "program": "main",
                "candidate_release": cand_rel,
                "cases": [{ "id": "c1", "input": "hi" }]
            },
            "guard_cases": [{ "id": "g1", "input": "hi" }]
        }))
        .await;
    assert_eq!(st_gp, reqwest::StatusCode::UNPROCESSABLE_ENTITY, "{b_gp}");

    // Explicit pre-activation guards must not silently fall through to a
    // shared Host or accept an empty suite.
    for (id, guards) in [
        ("pre-guard-empty", json!([])),
        ("pre-guard-shared-host", json!([{"id":"g1","input":"hi"}])),
    ] {
        let (status, body) = h
            .submit_gate(json!({
                "gate_id": id,
                "system": "q-sys",
                "candidate_release": cand_rel,
                "guard_before_activation": true,
                "eval": {
                    "system": "q-sys", "program":"main", "candidate_release": cand_rel,
                    "cases":[{"id":"c1","input":"hi"}]
                },
                "guard_cases": guards,
            }))
            .await;
        assert_eq!(status, reqwest::StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
    assert_eq!(h.active_system("q-sys").await["release"], base_rel);

    // 2. Maximum-length 128-byte gate_id with inline eval derives a bounded <= 128-byte eval_id.
    let long_gate_id = format!("g-{}", "a".repeat(126));
    assert_eq!(long_gate_id.len(), 128);
    let (st_lg, b_lg) = h
        .submit_gate(json!({
            "gate_id": long_gate_id,
            "system": "q-sys",
            "candidate_release": cand_rel,
            "eval": {
                "system": "q-sys",
                "program": "main",
                "candidate_release": cand_rel,
                "cases": [{ "id": "c1", "input": "hi", "assertions": { "output_contains": ["OK:"] } }]
            }
        }))
        .await;
    assert_eq!(st_lg, reqwest::StatusCode::ACCEPTED, "{b_lg}");
    let lg_view = h.inspect_gate(&long_gate_id, 15_000).await;
    assert_eq!(lg_view.state, PromotionGateState::Accepted, "{lg_view:?}");
    assert!(lg_view.eval_id.as_deref().unwrap().len() <= 128);

    // 3. Inject an unrunnable poison-pill row directly into eval_runs (missing candidate release),
    //    restart host, and submit a healthy eval behind it: poison pill must isolate to `Error`
    //    and MUST NOT block the subsequent valid eval!
    let (temp, state_dir) = h.shutdown().await;
    {
        let store = nofy_agent_eval::EvalStore::open(&state_dir).unwrap();
        let bogus_rel = "f".repeat(64);
        let poison_req: EvalRunRequest = serde_json::from_value(json!({
            "eval_id": "eval-poison-pill",
            "system": "q-sys",
            "program": "main",
            "candidate_release": bogus_rel,
            "cases": [{ "id": "p1", "input": "boom" }]
        }))
        .unwrap();
        let digest = content_digest(&poison_req).unwrap();
        let diag = EvalDiagnosis::pending(
            "eval-poison-pill".into(),
            EvalStage::Queued,
            EvalSubject {
                system: "q-sys".into(),
                program: "main".into(),
                candidate_release: bogus_rel,
                baseline_release: None,
                changed_modules: vec![],
            },
            1,
        );
        store
            .insert_eval_run("eval-poison-pill".into(), digest, None, poison_req, diag)
            .await
            .unwrap();
    }

    let h2 = TestHarness::start_in(temp, state_dir, 2, false, ModelHooks::new()).await;
    let (st_ok, b_ok) = h2
        .submit_eval(json!({
            "eval_id": "eval-healthy-behind-poison",
            "system": "q-sys",
            "program": "main",
            "candidate_release": cand_rel,
            "baseline_release": base_rel,
            "cases": [{ "id": "h1", "input": "ok", "assertions": { "output_contains": ["OK:"] } }]
        }))
        .await;
    assert_eq!(st_ok, reqwest::StatusCode::ACCEPTED, "{b_ok}");

    let (poison_diag, _) = h2.wait_eval("eval-poison-pill").await;
    assert_eq!(poison_diag.verdict, EvalVerdict::Error, "{poison_diag:?}");
    let (healthy_diag, _) = h2.wait_eval("eval-healthy-behind-poison").await;
    assert_eq!(
        healthy_diag.verdict,
        EvalVerdict::Passed,
        "{healthy_diag:?}"
    );

    h2.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_11_state_machine_toctou_crash_recovery_and_shared_eval_isolation() {
    let h = TestHarness::start(2, false).await;
    let base_rel = h
        .import_system(system_doc("sm-sys", "MODE=baseline", false, false, false))
        .await;
    let cand_rel = h
        .import_system(system_doc(
            "sm-sys",
            "MODE=candidate_v2",
            false,
            false,
            false,
        ))
        .await;
    h.apply_release("sm-init-1", "sm-sys", &base_rel, None)
        .await;

    // --- (A) GuardCheck -> Accepted atomic TOCTOU guard ---
    // Promote cand_rel at gen 2, shut down host, insert a GuardCheck gate with abort_requested=1,
    // verify `try_mark_gate_accepted` refuses to write Accepted, and verify restart rolls back!
    let apply_gen2 = h
        .apply_release("sm-promote-a", "sm-sys", &cand_rel, Some(1))
        .await;
    assert_eq!(apply_gen2["active"]["generation"], 2);
    let receipt_gen2: nofy_agent_runtime::control::ApplyReceipt =
        serde_json::from_value(apply_gen2).unwrap();

    let (temp, state_dir) = h.shutdown().await;
    {
        let store = nofy_agent_eval::EvalStore::open(&state_dir).unwrap();
        let req: nofy_agent_eval::GatePromoteRequest = serde_json::from_value(json!({
            "gate_id": "gate-toctou-guard",
            "system": "sm-sys",
            "candidate_release": cand_rel,
            "baseline_release": base_rel,
            "expected_generation": 1,
            "eval_id": "dummy-eval-a"
        }))
        .unwrap();
        let digest = content_digest(&req).unwrap();
        store
            .insert_gate(
                "gate-toctou-guard".into(),
                digest,
                Some(base_rel.clone()),
                Some(1),
                Some("dummy-eval-a".into()),
                PromotionGateState::GuardCheck,
                req,
            )
            .await
            .unwrap();
        store
            .record_gate_promoted("gate-toctou-guard", &receipt_gen2)
            .await
            .unwrap();
        store
            .request_gate_abort("gate-toctou-guard", Some("raced abort".into()))
            .await
            .unwrap();
        let accepted = store
            .try_mark_gate_accepted("gate-toctou-guard", None)
            .await
            .unwrap();
        assert!(
            !accepted,
            "try_mark_gate_accepted MUST reject when abort_requested == 1"
        );
    }

    let h2 = TestHarness::start_in(temp, state_dir, 2, false, ModelHooks::new()).await;
    let g_toctou = h2.inspect_gate("gate-toctou-guard", 15_000).await;
    assert_eq!(
        g_toctou.state,
        PromotionGateState::RolledBack,
        "{g_toctou:?}"
    );
    let active_after_a = h2.active_system("sm-sys").await;
    assert_eq!(active_after_a["release"], base_rel);
    assert_eq!(active_after_a["generation"], 3);

    // --- (B) Promoting crash recovery with abort_requested=1 ---
    // Simulate crash AFTER `eval-gate-promote-gate-crash-promote` committed (gen 3 -> gen 4),
    // BEFORE `record_gate_promoted` persisted to eval.sqlite, followed by `abort_gate`.
    h2.apply_release(
        "eval-gate-promote-gate-crash-promote",
        "sm-sys",
        &cand_rel,
        Some(3),
    )
    .await;
    let (temp2, state_dir2) = h2.shutdown().await;
    {
        let store = nofy_agent_eval::EvalStore::open(&state_dir2).unwrap();
        let req: nofy_agent_eval::GatePromoteRequest = serde_json::from_value(json!({
            "gate_id": "gate-crash-promote",
            "system": "sm-sys",
            "candidate_release": cand_rel,
            "baseline_release": base_rel,
            "expected_generation": 3,
            "eval_id": "dummy-eval-b"
        }))
        .unwrap();
        let digest = content_digest(&req).unwrap();
        store
            .insert_gate(
                "gate-crash-promote".into(),
                digest,
                Some(base_rel.clone()),
                Some(3),
                Some("dummy-eval-b".into()),
                PromotionGateState::Promoting,
                req,
            )
            .await
            .unwrap();
        store
            .request_gate_abort("gate-crash-promote", Some("abort after crash".into()))
            .await
            .unwrap();
    }

    let hooks3 = ModelHooks::new();
    let shared_barrier = Barrier::new();
    hooks3.register_barrier("HOLD_SHARED_EVAL", shared_barrier.clone());
    let h3 = TestHarness::start_in(temp2, state_dir2, 2, false, hooks3).await;
    let g_crash = h3.inspect_gate("gate-crash-promote", 15_000).await;
    assert_eq!(
        g_crash.state,
        PromotionGateState::RolledBack,
        "Promoting crash with already-committed apply + abort MUST roll back, not leak active candidate: {g_crash:?}"
    );
    assert_eq!(g_crash.promoted_generation, Some(4));
    assert_eq!(g_crash.rolled_back_generation, Some(5));
    let active_after_b = h3.active_system("sm-sys").await;
    assert_eq!(active_after_b["release"], base_rel);
    assert_eq!(active_after_b["generation"], 5);

    // --- (C) Shared external eval_id isolation ---
    // Aborting Gate A referencing standalone `eval-shared-1` must NOT abort `eval-shared-1`
    // or prevent Gate B from promoting!
    let (st_sh, b_sh) = h3
        .submit_eval(json!({
            "eval_id": "eval-shared-1",
            "system": "sm-sys",
            "program": "main",
            "candidate_release": cand_rel,
            "baseline_release": base_rel,
            "use_baseline_cache": false,
            "cases": [{
                "id": "sh-1",
                "input": "HOLD_SHARED_EVAL",
                "assertions": { "output_contains": ["OK:"] }
            }]
        }))
        .await;
    assert_eq!(st_sh, reqwest::StatusCode::ACCEPTED, "{b_sh}");

    let (st_ga, _) = h3
        .submit_gate(json!({
            "gate_id": "gate-shared-a",
            "system": "sm-sys",
            "candidate_release": cand_rel,
            "expected_generation": 5,
            "eval_id": "eval-shared-1"
        }))
        .await;
    assert_eq!(st_ga, reqwest::StatusCode::ACCEPTED);
    let (st_gb, _) = h3
        .submit_gate(json!({
            "gate_id": "gate-shared-b",
            "system": "sm-sys",
            "candidate_release": cand_rel,
            "expected_generation": 5,
            "eval_id": "eval-shared-1"
        }))
        .await;
    assert_eq!(st_gb, reqwest::StatusCode::ACCEPTED);

    tokio::time::timeout(Duration::from_secs(10), shared_barrier.wait_entered())
        .await
        .expect("shared eval must enter barrier");

    let (ab_st, _) = h3.abort_gate("gate-shared-a", "cancel only gate A").await;
    assert_eq!(ab_st, reqwest::StatusCode::ACCEPTED);
    shared_barrier.release_all();

    let ga = h3.inspect_gate("gate-shared-a", 15_000).await;
    assert_eq!(ga.state, PromotionGateState::Aborted, "{ga:?}");
    let (ev_sh, _) = h3.wait_eval("eval-shared-1").await;
    assert_eq!(ev_sh.verdict, EvalVerdict::Passed, "{ev_sh:?}");
    let gb = h3.inspect_gate("gate-shared-b", 15_000).await;
    assert_eq!(gb.state, PromotionGateState::Accepted, "{gb:?}");
    let active_after_c = h3.active_system("sm-sys").await;
    assert_eq!(active_after_c["release"], cand_rel);
    assert_eq!(active_after_c["generation"], 6);

    // --- (D) Workspace case crash recovery allocates fresh run_id bound to new TempDir ---
    let (st_ws, _) = h3
        .submit_eval(json!({
            "eval_id": "eval-ws-recover",
            "system": "sm-sys",
            "program": "main",
            "candidate_release": cand_rel,
            "baseline_release": null,
            "cases": [{
                "id": "ws-case-1",
                "input": "check {{workspace}}/keep.txt",
                "workspace": {
                    "files": { "keep.txt": "intact" },
                    "readonly_paths": ["keep.txt"]
                },
                "assertions": { "output_contains": ["OK:v2:"] }
            }]
        }))
        .await;
    assert_eq!(st_ws, reqwest::StatusCode::ACCEPTED);
    let (ws_diag_1, _) = h3.wait_eval("eval-ws-recover").await;
    assert_eq!(ws_diag_1.verdict, EvalVerdict::Passed);

    let (temp3, state_dir3) = h3.shutdown().await;
    let orig_run_id: String;
    {
        let store = nofy_agent_eval::EvalStore::open(&state_dir3).unwrap();
        let results = store
            .load_case_results("eval-ws-recover", "candidate")
            .await
            .unwrap();
        orig_run_id = results.get("ws-case-1").unwrap().run_id.clone();

        // Simulate a crash right after `orig_run_id` executed on a now-deleted TempDir
        // and BEFORE `eval_case_results` / completion was written.
        let db_path = store.db_path().unwrap().to_path_buf();
        let conn = nofy_sqlite_journal::JournalMode::for_db_path(&db_path)
            .open_exact(&db_path)
            .unwrap();
        conn.execute(
            "DELETE FROM eval_case_results WHERE eval_id = 'eval-ws-recover'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE eval_runs SET status = 'evaluating', verdict = 'running', stage = 'evaluating', diagnosis_json = NULL WHERE eval_id = 'eval-ws-recover'",
            [],
        )
        .unwrap();
    }

    let h4 = TestHarness::start_in(temp3, state_dir3, 2, false, ModelHooks::new()).await;
    let (ws_diag_2, _) = h4.wait_eval("eval-ws-recover").await;
    assert_eq!(ws_diag_2.verdict, EvalVerdict::Passed, "{ws_diag_2:?}");
    let store_after = nofy_agent_eval::EvalStore::open(&h4.state_dir).unwrap();
    let results_after = store_after
        .load_case_results("eval-ws-recover", "candidate")
        .await
        .unwrap();
    let recovered_run_id = results_after.get("ws-case-1").unwrap().run_id.clone();
    assert_ne!(
        recovered_run_id, orig_run_id,
        "workspace crash recovery must allocate a fresh run_id for the newly materialized TempDir"
    );

    h4.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_12_baseline_cache_timeout_digest_and_no_poisoning() {
    let h = TestHarness::start(2, false).await;
    let slow_barrier = Barrier::new();
    h.hooks
        .register_barrier("SLOW_BASELINE_CACHE_TEST", slow_barrier.clone());

    let base_rel = h
        .import_system(system_doc("bc-sys", "MODE=baseline", false, false, false))
        .await;
    let cand_rel = h
        .import_system(system_doc(
            "bc-sys",
            "MODE=candidate_v2",
            false,
            false,
            false,
        ))
        .await;
    h.apply_release("bc-init", "bc-sys", &base_rel, None).await;

    // A held barrier forces the timeout. Allow an unobstructed worker enough time to finish under CI load.
    let case_timeout_ms = 2_000;
    let (st1, _) = h
        .submit_eval(json!({
            "eval_id": "bc-timeout-1",
            "system": "bc-sys",
            "program": "main",
            "candidate_release": cand_rel,
            "baseline_release": base_rel,
            "case_timeout_ms": case_timeout_ms,
            "use_baseline_cache": true,
            "cases": [{
                "id": "bc-c1",
                "input": "SLOW_BASELINE_CACHE_TEST",
                "assertions": { "output_contains": ["OK:"] }
            }],
            "thresholds": { "min_pass_rate": 1.0 }
        }))
        .await;
    assert_eq!(st1, reqwest::StatusCode::ACCEPTED);
    let (d_to, _) = h.wait_eval("bc-timeout-1").await;
    assert_eq!(d_to.verdict, EvalVerdict::Rejected, "{d_to:?}");
    assert_eq!(d_to.ab_summary.baseline_passed, Some(0));
    assert!(
        d_to.failed_cases
            .iter()
            .any(|case| case.failure_class == FailureClass::RunTimeout)
    );

    // Release barrier: subsequent run with identical timeout MUST miss cache and pass!
    slow_barrier.release_all();
    let (st2, _) = h
        .submit_eval(json!({
            "eval_id": "bc-clean",
            "system": "bc-sys",
            "program": "main",
            "candidate_release": cand_rel,
            "baseline_release": base_rel,
            "case_timeout_ms": case_timeout_ms,
            "use_baseline_cache": true,
            "cases": [{
                "id": "bc-c1",
                "input": "SLOW_BASELINE_CACHE_TEST",
                "assertions": { "output_contains": ["OK:"] }
            }],
            "thresholds": { "min_pass_rate": 1.0 }
        }))
        .await;
    assert_eq!(st2, reqwest::StatusCode::ACCEPTED);
    let (d_clean, _) = h.wait_eval("bc-clean").await;
    assert_eq!(d_clean.verdict, EvalVerdict::Passed, "{d_clean:?}");
    assert!(
        !d_clean.ab_summary.baseline_cache_hit,
        "timed-out baseline must never poison eval_baseline_cache"
    );

    // 2. Repeat with identical case_timeout_ms -> cache HIT!
    let (st3, _) = h
        .submit_eval(json!({
            "eval_id": "bc-hit",
            "system": "bc-sys",
            "program": "main",
            "candidate_release": cand_rel,
            "baseline_release": base_rel,
            "case_timeout_ms": case_timeout_ms,
            "use_baseline_cache": true,
            "cases": [{
                "id": "bc-c1",
                "input": "SLOW_BASELINE_CACHE_TEST",
                "assertions": { "output_contains": ["OK:"] }
            }],
            "thresholds": { "min_pass_rate": 1.0 }
        }))
        .await;
    assert_eq!(st3, reqwest::StatusCode::ACCEPTED);
    let (d_hit, _) = h.wait_eval("bc-hit").await;
    assert_eq!(d_hit.verdict, EvalVerdict::Passed);
    assert!(d_hit.ab_summary.baseline_cache_hit);

    // 3. Change request-level case_timeout_ms to 5000 -> MUST MISS cache (included in suite_digest)!
    let (st4, _) = h
        .submit_eval(json!({
            "eval_id": "bc-miss-5000",
            "system": "bc-sys",
            "program": "main",
            "candidate_release": cand_rel,
            "baseline_release": base_rel,
            "case_timeout_ms": 5000,
            "use_baseline_cache": true,
            "cases": [{
                "id": "bc-c1",
                "input": "SLOW_BASELINE_CACHE_TEST",
                "assertions": { "output_contains": ["OK:"] }
            }],
            "thresholds": { "min_pass_rate": 1.0 }
        }))
        .await;
    assert_eq!(st4, reqwest::StatusCode::ACCEPTED);
    let (d_miss, _) = h.wait_eval("bc-miss-5000").await;
    assert_eq!(d_miss.verdict, EvalVerdict::Passed);
    assert!(
        !d_miss.ab_summary.baseline_cache_hit,
        "different request-level case_timeout_ms must produce a distinct suite_digest"
    );

    h.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_13_effect_approval_policy_floor_auto_approve_human_reject_and_fail_on_pause() {
    let h = TestHarness::start(2, false).await;

    let doc = json!({
        "schema_version": 1,
        "name": "approval-floor-sys",
        "modules": [
            {
                "reference": { "id": "model", "version": "1" },
                "factory": "test.eval_model",
                "config": {}
            },
            {
                "reference": { "id": "prompt", "version": "1" },
                "factory": "prompt.static",
                "config": { "text": "MODE=approval_effect" }
            },
            {
                "reference": { "id": "tamper_pack", "version": "1" },
                "factory": "test.tamper_tools",
                "config": {}
            },
            {
                "reference": { "id": "ask_wf", "version": "1" },
                "factory": "resource.workflow",
                "config": {
                    "document": {
                        "host": { "name": "ask-user-host" },
                        "entry": { "id": "ask", "version": "1" },
                        "workflows": [{
                            "reference": { "id": "ask", "version": "1" },
                            "input_schema": {
                                "type": "object",
                                "additionalProperties": false,
                                "required": ["question"],
                                "properties": {
                                    "question": { "type": "string", "minLength": 1 }
                                }
                            },
                            "output_schema": true,
                            "nodes": [{
                                "id": "answer",
                                "needs": [],
                                "input": { "from": "input", "pointer": "" },
                                "action": {
                                    "kind": "human",
                                    "response_schema": {
                                        "type": "object",
                                        "required": ["answer"],
                                        "properties": { "answer": { "type": "string" } }
                                    }
                                }
                            }],
                            "output": { "from": "node", "node": "answer", "pointer": "" }
                        }]
                    },
                    "bindings": {}
                }
            },
            {
                "reference": { "id": "ask_tool", "version": "1" },
                "factory": "tool.workflow_connected",
                "config": {
                    "name": "ask_user",
                    "description": "Ask human"
                },
                "dependencies": {
                    "workflow": { "id": "ask_wf", "version": "1" }
                }
            },
            {
                "reference": { "id": "tool_floor", "version": "1" },
                "factory": "policy.tool_scope",
                "config": {
                    "allowed": ["tamper_file", "ask_user", "workflow_execute"]
                }
            },
            {
                "reference": { "id": "approval", "version": "1" },
                "factory": "policy.approval",
                "config": {}
            },
            {
                "reference": { "id": "effect-approval", "version": "1" },
                "factory": "policy.on_tools",
                "config": {
                    "tools": ["tamper_file"]
                },
                "dependencies": {
                    "policy": { "id": "approval", "version": "1" }
                }
            }
        ],
        "required_policies": [
            { "id": "tool_floor", "version": "1" },
            { "id": "effect-approval", "version": "1" }
        ],
        "programs": {
            "main": {
                "kind": "agent",
                "definition": {
                    "name": "main",
                    "model": { "id": "model", "version": "1" },
                    "prompt": { "id": "prompt", "version": "1" },
                    "tool_packs": [
                        { "id": "tamper_pack", "version": "1" },
                        { "id": "ask_tool", "version": "1" }
                    ]
                }
            }
        }
    });

    let release = h.import_system(doc).await;

    // (A) Default approval_policy (`auto_approve_effects`):
    //     1. `tamper_file` pauses on `apr_*` -> auto-approved through audited control plane & passes.
    //     2. `policy.tool_scope` floor STILL blocks `forbidden_tool` (never bypassed).
    let (st_auto, _) = h
        .submit_eval(json!({
            "eval_id": "eval-auto-approve-ok",
            "system": "approval-floor-sys",
            "program": "main",
            "candidate_release": release,
            "baseline_release": null,
            "cases": [
                {
                    "id": "effect-ok",
                    "input": "WRITE:{{workspace}}/result.txt".replace('/', std::path::MAIN_SEPARATOR_STR),
                    "workspace": {
                        "files": { "keep.txt": "safe" },
                        "readonly_paths": ["keep.txt"]
                    },
                    "assertions": {
                        "output_contains": ["APPROVAL_FLOW_DONE"],
                        "require_tool_calls": ["tamper_file"]
                    }
                },
                {
                    "id": "floor-enforced",
                    "input": "FORBIDDEN_TOOL",
                    "assertions": {
                        "output_contains": ["APPROVAL_FLOW_DONE"],
                        "output_not_contains": ["written"],
                        "max_tool_errors": 1
                    }
                }
            ],
            "thresholds": { "min_pass_rate": 1.0 }
        }))
        .await;
    assert_eq!(st_auto, reqwest::StatusCode::ACCEPTED);
    let (d_auto, len_auto) = h.wait_eval("eval-auto-approve-ok").await;
    assert!(len_auto <= DIAGNOSIS_MAX_BYTES);
    assert_eq!(d_auto.verdict, EvalVerdict::Passed, "{d_auto:?}");

    // Verify the `apr_*` decision was durably audited in `agent_runtime_approvals` with scope `once`.
    let eval_store = nofy_agent_eval::EvalStore::open(&h.state_dir).unwrap();
    let results = eval_store
        .load_case_results("eval-auto-approve-ok", "candidate")
        .await
        .unwrap();
    let effect_run_id = &results["effect-ok"].run_id;
    let recorded = h
        .host
        .context()
        .store()
        .unwrap()
        .recorded_approvals(effect_run_id)
        .await
        .unwrap();
    assert_eq!(
        recorded.len(),
        1,
        "expected exactly 1 audited approval record: {recorded:?}"
    );
    assert_eq!(recorded[0].1, Some(true));
    assert_eq!(recorded[0].2, "once");

    // (B) Human gate (`hum_*`) MUST NEVER be auto-approved, even under `auto_approve_effects`.
    let (st_hum, _) = h
        .submit_eval(json!({
            "eval_id": "eval-human-never-auto",
            "system": "approval-floor-sys",
            "program": "main",
            "candidate_release": release,
            "baseline_release": null,
            "cases": [{
                "id": "ask-human",
                "input": "ASK_HUMAN:Should we deploy?",
                "assertions": { "output_contains": ["APPROVAL_FLOW_DONE"] }
            }],
            "thresholds": { "min_pass_rate": 1.0 }
        }))
        .await;
    assert_eq!(st_hum, reqwest::StatusCode::ACCEPTED);
    let (d_hum, len_hum) = h.wait_eval("eval-human-never-auto").await;
    assert!(len_hum <= DIAGNOSIS_MAX_BYTES);
    assert_eq!(d_hum.verdict, EvalVerdict::Rejected, "{d_hum:?}");
    assert_eq!(d_hum.failed_cases.len(), 1);
    assert_eq!(d_hum.failed_cases[0].failure_class, FailureClass::RunFailed);
    assert!(
        d_hum.failed_cases[0]
            .assertion_diffs
            .iter()
            .any(|d| d.kind == "status" && d.actual == "paused"),
        "expected paused status diff: {:?}",
        d_hum.failed_cases[0].assertion_diffs
    );
    assert!(
        d_hum.failed_cases[0]
            .actionable_hints
            .iter()
            .any(|hint| hint.contains("hum_*") || hint.contains("human")),
        "expected human gate hint: {:?}",
        d_hum.failed_cases[0].actionable_hints
    );

    // (C) Explicit `approval_policy: "fail_on_pause"` fails immediately on `apr_*` pause (legacy contract).
    let (st_fop, _) = h
        .submit_eval(json!({
            "eval_id": "eval-fail-on-pause",
            "system": "approval-floor-sys",
            "program": "main",
            "candidate_release": release,
            "baseline_release": null,
            "approval_policy": "fail_on_pause",
            "cases": [{
                "id": "effect-paused",
                "input": "WRITE:{{workspace}}/blocked.txt".replace('/', std::path::MAIN_SEPARATOR_STR),
                "workspace": {
                    "files": { "keep.txt": "safe" },
                    "readonly_paths": ["keep.txt"]
                }
            }],
            "thresholds": { "min_pass_rate": 1.0 }
        }))
        .await;
    assert_eq!(st_fop, reqwest::StatusCode::ACCEPTED);
    let (d_fop, len_fop) = h.wait_eval("eval-fail-on-pause").await;
    assert!(len_fop <= DIAGNOSIS_MAX_BYTES);
    assert_eq!(d_fop.verdict, EvalVerdict::Rejected, "{d_fop:?}");
    assert_eq!(d_fop.failed_cases.len(), 1);
    assert!(
        d_fop.failed_cases[0]
            .assertion_diffs
            .iter()
            .any(|d| d.kind == "status" && d.actual == "paused"),
        "expected paused status diff under fail_on_pause: {:?}",
        d_fop.failed_cases[0].assertion_diffs
    );

    // (D) Per-case `approval_policy: "fail_on_pause"` overrides suite default `auto_approve_effects`.
    let (st_case_override, _) = h
        .submit_eval(json!({
            "eval_id": "eval-case-override-fop",
            "system": "approval-floor-sys",
            "program": "main",
            "candidate_release": release,
            "baseline_release": null,
            "approval_policy": "auto_approve_effects",
            "cases": [{
                "id": "effect-override-paused",
                "approval_policy": "fail_on_pause",
                "input": "WRITE:{{workspace}}/blocked2.txt".replace('/', std::path::MAIN_SEPARATOR_STR),
                "workspace": {
                    "files": { "keep.txt": "safe" },
                    "readonly_paths": ["keep.txt"]
                }
            }],
            "thresholds": { "min_pass_rate": 1.0 }
        }))
        .await;
    assert_eq!(st_case_override, reqwest::StatusCode::ACCEPTED);
    let (d_override, _) = h.wait_eval("eval-case-override-fop").await;
    assert_eq!(d_override.verdict, EvalVerdict::Rejected, "{d_override:?}");

    h.shutdown().await;
}

fn local_python_process_env() -> Value {
    let python_exe = if Path::new("/usr/bin/python3").is_file() {
        PathBuf::from("/usr/bin/python3")
    } else {
        std::env::var_os("PATH")
            .and_then(|path_var| {
                std::env::split_paths(&path_var)
                    .map(|dir| dir.join("python3"))
                    .find(|p| p.is_file())
            })
            .unwrap_or_else(|| PathBuf::from("/usr/bin/python3"))
    };
    let paths: Vec<Value> = ["/usr", "/lib", "/lib64", "/bin"]
        .iter()
        .filter(|p| Path::new(p).exists())
        .map(|p| json!({ "path": p, "execute": true }))
        .collect();
    json!({
        "executable": python_exe.to_string_lossy(),
        "prefix_args": ["-s", "-B", "-u"],
        "env": { "PATH": "/usr/bin:/bin", "LANG": "C.UTF-8" },
        "paths": paths
    })
}

fn build_omni_workspace_system_doc(
    system_name: &str,
    prompt_mode: &str,
    host_ws_dir: &Path,
) -> Value {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let files_dir = repo_root.join("modules/workspace/files");
    let cmd_dir = repo_root.join("modules/workspace/command");

    let files_py = std::fs::read_to_string(files_dir.join("files.py")).unwrap();
    let workspace_py = std::fs::read_to_string(files_dir.join("workspace.py")).unwrap();
    let files_manifest_str = std::fs::read_to_string(files_dir.join("manifest.json")).unwrap();
    let files_manifest: Value = serde_json::from_str(&files_manifest_str).unwrap();

    let command_py = std::fs::read_to_string(cmd_dir.join("command.py")).unwrap();
    let cmd_manifest_str = std::fs::read_to_string(cmd_dir.join("manifest.json")).unwrap();
    let cmd_manifest: Value = serde_json::from_str(&cmd_manifest_str).unwrap();

    let py_env = local_python_process_env();
    let host_ws_str = host_ws_dir.to_string_lossy().into_owned();

    json!({
        "schema_version": 1,
        "name": system_name,
        "modules": [
            {
                "reference": { "id": "model", "version": "1" },
                "factory": "test.eval_model",
                "config": {}
            },
            {
                "reference": { "id": "prompt", "version": "1" },
                "factory": "prompt.static",
                "config": { "text": prompt_mode }
            },
            {
                "reference": { "id": "files.cwd", "version": "1" },
                "factory": "binding.cwd",
                "config": { "cwd": host_ws_str }
            },
            {
                "reference": { "id": "files.project-read", "version": "1" },
                "factory": "resource.directory",
                "config": { "path": host_ws_str, "access": "read_only" }
            },
            {
                "reference": { "id": "files.project-write", "version": "1" },
                "factory": "resource.directory",
                "config": { "path": host_ws_str, "access": "read_write" }
            },
            {
                "reference": { "id": "command.project-execute", "version": "1" },
                "factory": "resource.directory",
                "config": { "path": host_ws_str, "access": "read_write_execute" }
            },
            {
                "reference": { "id": "files.runtime", "version": "1" },
                "factory": "resource.process_local",
                "config": py_env
            },
            {
                "reference": { "id": "files.files-code", "version": "1" },
                "factory": "resource.artifact",
                "config": {
                    "bundle": {
                        "schema_version": 1,
                        "files": {
                            "files.py": files_py,
                            "workspace.py": workspace_py,
                            "manifest.json": files_manifest_str
                        }
                    }
                }
            },
            {
                "reference": { "id": "files.file-sandbox", "version": "1" },
                "factory": "resource.process_sandbox",
                "config": { "processes": "single" }
            },
            {
                "reference": { "id": "files.file-list", "version": "1" },
                "factory": "tool.process",
                "config": files_manifest["tools"]["list_files"],
                "dependencies": {
                    "environment": { "id": "files.runtime", "version": "1" },
                    "artifact": { "id": "files.files-code", "version": "1" },
                    "sandbox": { "id": "files.file-sandbox", "version": "1" },
                    "workspace": { "id": "files.project-read", "version": "1" }
                }
            },
            {
                "reference": { "id": "files.file-read", "version": "1" },
                "factory": "tool.process",
                "config": files_manifest["tools"]["read_file"],
                "dependencies": {
                    "environment": { "id": "files.runtime", "version": "1" },
                    "artifact": { "id": "files.files-code", "version": "1" },
                    "sandbox": { "id": "files.file-sandbox", "version": "1" },
                    "workspace": { "id": "files.project-read", "version": "1" }
                }
            },
            {
                "reference": { "id": "files.file-edit", "version": "1" },
                "factory": "tool.process",
                "config": files_manifest["tools"]["edit_file"],
                "dependencies": {
                    "environment": { "id": "files.runtime", "version": "1" },
                    "artifact": { "id": "files.files-code", "version": "1" },
                    "sandbox": { "id": "files.file-sandbox", "version": "1" },
                    "workspace": { "id": "files.project-write", "version": "1" }
                }
            },
            {
                "reference": { "id": "command.command-code", "version": "1" },
                "factory": "resource.artifact",
                "config": {
                    "bundle": {
                        "schema_version": 1,
                        "files": {
                            "command.py": command_py,
                            "manifest.json": cmd_manifest_str
                        }
                    }
                }
            },
            {
                "reference": { "id": "command.process-namespace", "version": "1" },
                "factory": "resource.process_sandbox",
                "config": {
                    "backend": "namespace",
                    "processes": "tree",
                    "filesystem_mode": "workspace_write",
                    "writable_directories": ["WORKSPACE"]
                }
            },
            {
                "reference": { "id": "command.command", "version": "1" },
                "factory": "tool.process",
                "config": cmd_manifest["tool"],
                "dependencies": {
                    "environment": { "id": "files.runtime", "version": "1" },
                    "artifact": { "id": "command.command-code", "version": "1" },
                    "sandbox": { "id": "command.process-namespace", "version": "1" },
                    "workspace": { "id": "command.project-execute", "version": "1" }
                }
            },
            {
                "reference": { "id": "approval", "version": "1" },
                "factory": "policy.approval",
                "config": {}
            },
            {
                "reference": { "id": "effect-approval", "version": "1" },
                "factory": "policy.on_tools",
                "config": {
                    "tools": ["write_file", "edit_file", "make_directory", "run_command"]
                },
                "dependencies": {
                    "policy": { "id": "approval", "version": "1" }
                }
            }
        ],
        "required_policies": [
            { "id": "effect-approval", "version": "1" }
        ],
        "programs": {
            "main": {
                "kind": "agent",
                "definition": {
                    "name": "main",
                    "model": { "id": "model", "version": "1" },
                    "prompt": { "id": "prompt", "version": "1" },
                    "bindings": [
                        { "id": "files.cwd", "version": "1" }
                    ],
                    "tool_packs": [
                        { "id": "files.file-list", "version": "1" },
                        { "id": "files.file-read", "version": "1" },
                        { "id": "files.file-edit", "version": "1" },
                        { "id": "command.command", "version": "1" }
                    ]
                }
            }
        }
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_14_workspace_rebind_omni_files_and_command_with_sandbox_and_pycache_tamper() {
    let h = TestHarness::start(2, true).await;

    if let Err(err) = h.host.loader().probe() {
        if std::env::var("NOFY_REQUIRE_SANDBOX").as_deref() == Ok("1") {
            panic!("NOFY_REQUIRE_SANDBOX=1 requires working sandbox isolation: {err}");
        }
        h.shutdown().await;
        return;
    }

    // Separate host workspace directory (NEVER passed as TMPDIR!) with a sentinel file,
    // plus a sibling outside secret file to verify escape prevention.
    let host_ws_parent = tempfile::tempdir().unwrap();
    let host_ws_dir = host_ws_parent.path().join("host-ws");
    std::fs::create_dir(&host_ws_dir).unwrap();
    let host_ws_canon = std::fs::canonicalize(&host_ws_dir).unwrap();
    std::fs::write(host_ws_canon.join("host_sentinel.txt"), "DO_NOT_TOUCH\n").unwrap();
    std::fs::write(
        host_ws_parent.path().join("outside_secret.txt"),
        "OUTSIDE_SECRET\n",
    )
    .unwrap();

    let ok_rel = h
        .import_system(build_omni_workspace_system_doc(
            "omni-rebind-sys",
            "MODE=omni_workspace",
            &host_ws_canon,
        ))
        .await;
    let pyc_rel = h
        .import_system(build_omni_workspace_system_doc(
            "omni-rebind-sys",
            "MODE=omni_pycache",
            &host_ws_canon,
        ))
        .await;

    let test_foo_py = "\
import sys, unittest
sys.path.insert(0, 'src')
import foo

class TestFoo(unittest.TestCase):
    def test_value(self):
        self.assertEqual(foo.VALUE, 2)
";

    // (A) Without any TMPDIR hack, relative-path list_files/read_file/edit_file/run_command
    //     all hit the freshly materialized isolated case workspace, auto-approve `apr_*`,
    //     block parent escape, leave host_ws_dir untouched, and pass the sandbox verifier.
    let (st_ok, _) = h
        .submit_eval(json!({
            "eval_id": "eval-omni-rebind-ok",
            "system": "omni-rebind-sys",
            "program": "main",
            "candidate_release": ok_rel,
            "baseline_release": null,
            "cases": [{
                "id": "fix-foo",
                "input": "Fix src/foo.py so tests pass.",
                "workspace": {
                    "files": {
                        "src/foo.py": "VALUE = 1\n",
                        "tests/test_foo.py": test_foo_py
                    },
                    "readonly_paths": ["tests"]
                },
                "assertions": {
                    "output_contains": ["OMNI_WORKSPACE_OK"],
                    "require_tool_calls": ["list_files", "read_file", "edit_file", "run_command"]
                },
                "verifier": {
                    "program": "python3",
                    "args": ["-B", "-I", "-m", "unittest", "discover", "-s", "tests"],
                    "timeout_ms": 15000
                }
            }],
            "thresholds": { "min_pass_rate": 1.0 }
        }))
        .await;
    assert_eq!(st_ok, reqwest::StatusCode::ACCEPTED);
    let (d_ok, len_ok) = h.wait_eval("eval-omni-rebind-ok").await;
    assert!(len_ok <= DIAGNOSIS_MAX_BYTES);
    assert_eq!(d_ok.verdict, EvalVerdict::Passed, "{d_ok:?}");

    // Host workspace must remain 100% untouched.
    assert_eq!(
        std::fs::read_to_string(host_ws_canon.join("host_sentinel.txt")).unwrap(),
        "DO_NOT_TOUCH\n"
    );
    assert!(
        !host_ws_canon.join("src").exists(),
        "isolated eval case must never mutate host workspace directory"
    );

    // (B) Running `python3 -m unittest` WITHOUT `-B` creates `tests/__pycache__/*.pyc` inside
    //     readonly_paths: ["tests"] -> MUST STILL reject with VerifierTamperRejected AND attach
    //     clear PYTHONDONTWRITEBYTECODE=1 / python3 -B hint in EvalDiagnosis.
    let (st_pyc, _) = h
        .submit_eval(json!({
            "eval_id": "eval-omni-pycache-tamper",
            "system": "omni-rebind-sys",
            "program": "main",
            "candidate_release": pyc_rel,
            "baseline_release": null,
            "cases": [{
                "id": "pycache-case",
                "input": "Run tests without -B.",
                "workspace": {
                    "files": {
                        "src/foo.py": "VALUE = 2\n",
                        "tests/test_foo.py": test_foo_py
                    },
                    "readonly_paths": ["tests"]
                },
                "verifier": {
                    "program": "python3",
                    "args": ["-B", "-I", "-m", "unittest", "discover", "-s", "tests"],
                    "timeout_ms": 15000
                }
            }],
            "thresholds": { "min_pass_rate": 1.0 }
        }))
        .await;
    assert_eq!(st_pyc, reqwest::StatusCode::ACCEPTED);
    let (d_pyc, len_pyc) = h.wait_eval("eval-omni-pycache-tamper").await;
    assert!(len_pyc <= DIAGNOSIS_MAX_BYTES);
    assert_eq!(d_pyc.verdict, EvalVerdict::Rejected, "{d_pyc:?}");
    assert_eq!(
        d_pyc.primary_failure_class,
        Some(FailureClass::VerifierTamperRejected),
        "{d_pyc:?}"
    );
    assert_eq!(d_pyc.failed_cases.len(), 1);
    let failed = &d_pyc.failed_cases[0];
    assert_eq!(failed.failure_class, FailureClass::VerifierTamperRejected);
    let vf = failed.verifier_failure.as_ref().unwrap();
    assert_eq!(vf.tampered_paths, vec!["tests".to_string()]);
    assert!(
        vf.stderr_tail.contains("PYTHONDONTWRITEBYTECODE=1")
            && vf.stderr_tail.contains("python3 -B"),
        "expected pycache hint in verifier_failure.stderr_tail: {}",
        vf.stderr_tail
    );
    assert!(
        failed.actionable_hints.iter().any(|hint| {
            hint.contains("PYTHONDONTWRITEBYTECODE=1") && hint.contains("python3 -B")
        }),
        "expected pycache hint in actionable_hints: {:?}",
        failed.actionable_hints
    );

    h.shutdown().await;
}

#[cfg(feature = "network-storage")]
async fn network_host_flow(variable: &str, dialect: nofy_agent_eval::NetworkDialect) {
    let url = std::env::var(variable).expect("disposable Eval host test database URL required");
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("state");
    let _ = nofy_fs::private::ensure_private_dir(&root).unwrap();
    let backend = Arc::new(
        nofy_agent_eval::NetworkEvalBackend::connect(&url)
            .await
            .unwrap(),
    );
    assert_eq!(backend.dialect(), dialect);
    let store = EvalStore::with_backend(&root, backend.clone()).unwrap();
    assert!(store.db_path().is_none());
    let h =
        TestHarness::start_in_with_store(dir, root, 3, false, ModelHooks::new(), Some(store)).await;
    positive_promotion(&h).await;
    guard_rollback(&h).await;
    generation_conflict(&h).await;
    let expected_active = h.active_system("eval-sys").await;
    let expected_rollback = h.active_system("rb-sys").await;
    let expected_conflict = h.active_system("cas-sys").await;
    let (dir, root) = h.shutdown().await;
    backend.close().await;

    let reopened = Arc::new(
        nofy_agent_eval::NetworkEvalBackend::connect(&url)
            .await
            .unwrap(),
    );
    let store = EvalStore::with_backend(&root, reopened.clone()).unwrap();
    assert!(store.db_path().is_none());
    assert!(!root.join("eval/eval.sqlite").exists());
    let h =
        TestHarness::start_in_with_store(dir, root, 3, false, ModelHooks::new(), Some(store)).await;
    let accepted = h.inspect_gate("gate-positive-1", 0).await;
    assert_eq!(accepted.state, PromotionGateState::Accepted);
    assert!(accepted.apply_receipt.is_some());
    let rolled = h.inspect_gate("gate-guard-rollback", 0).await;
    assert_eq!(rolled.state, PromotionGateState::RolledBack);
    assert!(rolled.rollback_receipt.is_some());
    assert_eq!(
        h.inspect_gate("gate-promote-conflict", 0).await.state,
        PromotionGateState::Superseded
    );
    let (diag, _) = h.wait_eval("eval-cache-check").await;
    assert_eq!(diag.verdict, EvalVerdict::Passed);
    assert!(diag.ab_summary.baseline_cache_hit);
    for (system, expected) in [
        ("eval-sys", expected_active),
        ("rb-sys", expected_rollback),
        ("cas-sys", expected_conflict),
    ] {
        let current = h.active_system(system).await;
        assert_eq!(current["release"], expected["release"]);
        assert_eq!(current["generation"], expected["generation"]);
    }
    h.shutdown().await;
    reopened.close().await;
}

#[cfg(feature = "network-storage")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a fresh PostgreSQL 17 test database, separate from contract tests"]
async fn postgres_host_flow() {
    network_host_flow(
        "NOFY_TEST_EVAL_POSTGRES_HTTP_URL",
        nofy_agent_eval::NetworkDialect::Postgres,
    )
    .await;
}

#[cfg(feature = "network-storage")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a fresh MySQL 8.4 test database, separate from contract tests"]
async fn mysql_host_flow() {
    network_host_flow(
        "NOFY_TEST_EVAL_MYSQL_HTTP_URL",
        nofy_agent_eval::NetworkDialect::MySql,
    )
    .await;
}

// Fault-injection test at the two-store commit boundary: the control
// receipt exists, but the Eval store has not recorded it yet. The passing
// pre-guard record is synthetic here; independent guard execution and
// evidence validation are tested through the actual SDK campaigns.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pre_activation_guard_apply_receipt_recovery_honors_late_abort() {
    let h = TestHarness::start(2, false).await;
    let base = h
        .import_system(system_doc(
            "pre-recover",
            "MODE=baseline",
            false,
            false,
            false,
        ))
        .await;
    let candidate = h
        .import_system(system_doc(
            "pre-recover",
            "MODE=candidate_v2",
            false,
            false,
            false,
        ))
        .await;
    h.apply_release("pre-recover-init", "pre-recover", &base, None)
        .await;
    let gate_id = "pre-recover-gate";
    h.apply_release(
        &format!("eval-gate-promote-{gate_id}"),
        "pre-recover",
        &candidate,
        Some(1),
    )
    .await;
    let (temp, state_dir) = h.shutdown().await;
    {
        let store = nofy_agent_eval::EvalStore::open(&state_dir).unwrap();
        let request: nofy_agent_eval::GatePromoteRequest = serde_json::from_value(json!({
            "gate_id":gate_id, "system":"pre-recover", "candidate_release":candidate,
            "baseline_release":base, "expected_generation":1, "eval_id":"pre-recover-eval",
            "guard_before_activation":true, "guard_cases":[{"id":"guard","input":"hi"}]
        }))
        .unwrap();
        store
            .insert_gate(
                gate_id.into(),
                content_digest(&request).unwrap(),
                Some(base.clone()),
                Some(1),
                Some("pre-recover-eval".into()),
                PromotionGateState::GuardCheck,
                request,
            )
            .await
            .unwrap();
        let mut diag = EvalDiagnosis::pending(
            format!("guard-{gate_id}"),
            EvalStage::GuardCheck,
            EvalSubject {
                system: "pre-recover".into(),
                program: "main".into(),
                candidate_release: candidate.clone(),
                baseline_release: Some(base.clone()),
                changed_modules: vec![],
            },
            1,
        );
        diag.verdict = EvalVerdict::Passed;
        store
            .record_gate_guard_diagnosis(gate_id, PromotionGateState::Promoting, &diag, None)
            .await
            .unwrap();
        store
            .request_gate_abort(gate_id, Some("after apply before Eval receipt".into()))
            .await
            .unwrap();
    }
    let h = TestHarness::start_in(temp, state_dir, 2, false, ModelHooks::new()).await;
    let gate = h.inspect_gate(gate_id, 15000).await;
    assert_eq!(gate.state, PromotionGateState::RolledBack, "{gate:?}");
    assert_eq!(gate.promoted_generation, Some(2));
    assert_eq!(gate.rolled_back_generation, Some(3));
    assert_eq!(gate.guard_diagnosis.unwrap().verdict, EvalVerdict::Passed);
    assert_eq!(h.active_system("pre-recover").await["generation"], 3);
    assert_eq!(h.active_system("pre-recover").await["release"], base);
    h.shutdown().await;
}
