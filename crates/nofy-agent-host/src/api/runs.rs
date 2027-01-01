//! Run lifecycle routes (`run.{start,list,inspect,wait,input,control}`),
//! SSE event stream (`GET /api/v1/runs/{id}/stream`), short-ID recovery projection,
//! and in-process control functions shared with [`crate::extension::KernelContext`].

use super::protocol::EventPage;
use super::*;
use axum::response::sse::{Event, KeepAlive, Sse};
use nofy_agent_runtime::runtime_contract::{ApprovalLifecycle, RuntimeAuthority, WorkLifecycle};
use nofy_agent_runtime::{
    RunOutcome, ToolCall,
    control::ControlError,
    governance::{BudgetLimits, ModelRetryCommand, ModelRetryTicket},
    mailbox::{InputAddress, MailEnvelope, MailInput, MailboxSender},
    supervisor::{
        ApprovalRequest, ApprovalScope, ChildCancelResumeCommand, RunControlCommand, WorkAction,
        WorkCommand, jobs::*,
    },
};
use nofy_protocol::{
    ApprovalScopeDto, ExactU64, JsonAny, JsonObject, ReconcileKind, RunControlAction,
    RunControlInput, RunInputKind, RunInputRequest, RunInspectView, RunListInput, RunScope,
    RunStartInput, RunWaitInput, RunWaitMode,
};
use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{Arc, Mutex},
    time::Duration,
};

const MAX_GLOBAL_RUN_STREAMS: usize = 128;
const MAX_STREAMS_PER_RUN: usize = 16;
const MAX_RUN_STREAM_LIFETIME: Duration = Duration::from_secs(3600);
const MAX_WAIT_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_WAIT_TIMEOUT_MS: u64 = 15_000;

#[derive(Default)]
struct RunStreamCounts {
    total: usize,
    per_run: HashMap<String, usize>,
}

struct RunStreamLimiter {
    max_global: usize,
    max_per_run: usize,
    state: Mutex<RunStreamCounts>,
}

struct RunStreamPermit {
    limiter: Arc<RunStreamLimiter>,
    run_id: String,
}

impl RunStreamLimiter {
    fn new(max_global: usize, max_per_run: usize) -> Self {
        Self {
            max_global,
            max_per_run,
            state: Mutex::new(RunStreamCounts::default()),
        }
    }

    fn try_acquire(self: &Arc<Self>, run_id: &str) -> Result<RunStreamPermit> {
        let mut counts = self
            .state
            .lock()
            .map_err(|_| HostError::Unavailable("run stream limiter lock poisoned".into()))?;
        if counts.total >= self.max_global {
            return Err(HostError::Unavailable(
                "too many concurrent run event streams".into(),
            ));
        }
        let current_run = counts.per_run.get(run_id).copied().unwrap_or(0);
        if current_run >= self.max_per_run {
            return Err(HostError::Unavailable(
                "too many concurrent event streams for this run".into(),
            ));
        }
        counts.total += 1;
        *counts.per_run.entry(run_id.to_owned()).or_insert(0) += 1;
        Ok(RunStreamPermit {
            limiter: self.clone(),
            run_id: run_id.to_owned(),
        })
    }
}

impl Drop for RunStreamPermit {
    fn drop(&mut self) {
        if let Ok(mut counts) = self.limiter.state.lock() {
            counts.total = counts.total.saturating_sub(1);
            if let Some(count) = counts.per_run.get_mut(&self.run_id) {
                if *count <= 1 {
                    counts.per_run.remove(&self.run_id);
                } else {
                    *count -= 1;
                }
            }
        }
    }
}

pub(super) fn router() -> Router<KernelHost> {
    let stream_limiter = Arc::new(RunStreamLimiter::new(
        MAX_GLOBAL_RUN_STREAMS,
        MAX_STREAMS_PER_RUN,
    ));
    Router::new()
        .route("/api/v1/runs", post(start_http).get(list_http))
        .route("/api/v1/runs/{id}", get(inspect_http))
        .route("/api/v1/runs/{id}/wait", get(wait_http))
        .route("/api/v1/runs/{id}/inputs", post(input_http))
        .route("/api/v1/runs/{id}/control", post(control_http))
        .route(
            "/api/v1/runs/{id}/stream",
            get(stream_http).layer(axum::Extension(stream_limiter)),
        )
}

async fn managed(
    store: &dyn nofy_agent_runtime::runtime_contract::RuntimeQueries,
    id: &str,
) -> Result<ManagedRun> {
    store.managed_run(id).await?.ok_or(HostError::NotFound)
}

async fn resolve_root_id(
    store: &dyn nofy_agent_runtime::runtime_contract::RuntimeQueries,
    id: &str,
) -> Result<String> {
    Ok(store.work_root_run(id).await?)
}

fn short_id(prefix: &str, domain: &str, value: &impl Serialize) -> Result<String> {
    let digest = content_digest(&(domain, value))?;
    let hex = digest
        .get(..16)
        .ok_or_else(|| HostError::Unavailable("short id digest truncated".into()))?;
    Ok(format!("{prefix}_{hex}"))
}

fn valid_short_id(raw: &str, prefix: &str) -> bool {
    let Some(hex) = raw
        .strip_prefix(prefix)
        .and_then(|rest| rest.strip_prefix('_'))
    else {
        return false;
    };
    hex.len() == 16
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn approval_short_id(request: &ApprovalRequest) -> Result<String> {
    short_id("apr", "nofy.short-id.approval/v1", request)
}

fn human_gate_short_id_from_command(root_run_id: &str, command: &RunCommand) -> Result<String> {
    let RunCommand::Human {
        target_run_id,
        workflow_path,
        expected_request,
        ..
    } = command
    else {
        return Err(HostError::Invalid(
            "expected RunCommand::Human for human gate short ID".into(),
        ));
    };
    short_id(
        "hum",
        "nofy.short-id.human/v1",
        &(root_run_id, target_run_id, workflow_path, expected_request),
    )
}

fn human_gate_short_id(target: &HumanRecoveryTarget) -> Result<String> {
    human_gate_short_id_from_command(&target.root_run_id, &target.command)
}

fn retry_ticket_short_id(ticket: &ModelRetryTicket) -> Result<String> {
    short_id("rtk", "nofy.short-id.retry-model/v1", ticket)
}

fn map_approval_scope(scope: ApprovalScopeDto) -> ApprovalScope {
    match scope {
        ApprovalScopeDto::Once => ApprovalScope::Once,
        ApprovalScopeDto::Root => ApprovalScope::Root,
        ApprovalScopeDto::Session => ApprovalScope::Session,
        ApprovalScopeDto::Workspace => ApprovalScope::Thread,
    }
}

async fn start_http(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Json(raw): Json<Value>,
) -> Result<(StatusCode, Json<Value>)> {
    host.auth.require(&headers, Scope::Execute)?;
    let explicit_null_parameters = raw
        .as_object()
        .and_then(|obj| obj.get("parameters"))
        .is_some_and(Value::is_null);
    let mut input: RunStartInput =
        serde_json::from_value(raw).map_err(|e| HostError::Invalid(e.to_string()))?;
    if explicit_null_parameters && input.parameters.is_none() {
        input.parameters = Some(JsonAny(Value::Null));
    }
    let out = start_run_in_process(&host, input, None, None, None).await?;
    let status = if out.get("created").and_then(Value::as_bool) == Some(false) {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    Ok((status, Json(out)))
}

/// Start a standalone or session-scoped background run in-process.
pub(crate) async fn start_run_in_process(
    host: &KernelHost,
    input: RunStartInput,
    parent_session_id: Option<String>,
    parent_run_id: Option<String>,
    caller: Option<nofy_agent_runtime::supervisor::WorkCaller>,
) -> Result<Value> {
    let scope = input.scope.unwrap_or(RunScope::Standalone);
    match scope {
        RunScope::Attached => Err(HostError::Invalid(
            "scope=attached is only supported in-process inside a parent run tree".into(),
        )),
        RunScope::Standalone => {
            let run_id = match input.run_id {
                Some(id) => id,
                None => match &input.idempotency_key {
                    Some(key) => deterministic_id("run", "nofy.run.start.id/v1", key)?,
                    None => format!("run-{}", uuid::Uuid::now_v7()),
                },
            };
            // Resolve omitted selectors against the original durable request,
            // not whichever release is active during an acknowledged replay.
            let prior = host.runtime_queries().managed_run(&run_id).await?;
            let (system_name, release, program, compiled) = if let Some(old) = &prior {
                (
                    input.system.unwrap_or_else(|| old.request.system.clone()),
                    input.release.unwrap_or_else(|| old.request.release.clone()),
                    input.program.unwrap_or_else(|| old.request.program.clone()),
                    None,
                )
            } else {
                let (system, release, program, compiled) =
                    releases::resolve_run_target(host, input.system, input.release, input.program)
                        .await?;
                (system, release, program, Some(compiled))
            };
            let thread_id = input
                .thread_id
                .unwrap_or_else(|| format!("thread-{run_id}"));
            let message = sessions::parse_message(input.text, input.attachments)?;
            let approval_mode = sessions::parse_approval_mode(input.approval_mode)?;
            let parameters = input.parameters.or(input.arguments).map(|v| v.0);
            let request = ManagedRunRequest {
                approval_mode,
                run_id,
                thread_id,
                system: system_name,
                release,
                program: program.clone(),
                input: message,
                parameters,
            };
            if let Some(old) = prior {
                if content_digest(&old.request)? != content_digest(&request)? {
                    return Err(HostError::Control(ControlError::CommandConflict));
                }
                host.wake.notify_one();
                return Ok(json!({
                    "created": false,
                    "scope": "standalone",
                    "run_id": old.request.run_id,
                    "thread_id": old.request.thread_id,
                    "system": old.request.system,
                    "release": old.request.release,
                    "program": old.request.program,
                    "sequence": old.sequence,
                    "status": old.status,
                    "run": old,
                }));
            }
            let compiled = compiled
                .ok_or_else(|| HostError::Unavailable("missing prepared run target".into()))?;
            let _admitted = host
                .admit(extension::AdmissionTarget::Program(
                    compiled.program(&program)?,
                ))
                .await?;
            let result = host.supervisor.submit_managed(request, &compiled).await?;
            host.wake.notify_one();
            Ok(json!({
                "created": true,
                "scope": "standalone",
                "run_id": result.request.run_id,
                "thread_id": result.request.thread_id,
                "system": result.request.system,
                "release": result.request.release,
                "program": result.request.program,
                "sequence": result.sequence,
                "status": result.status,
                "run": result,
            }))
        }
        RunScope::Background => {
            let session_id = input
                .session_id
                .or(parent_session_id)
                .ok_or_else(|| HostError::Invalid("scope=background requires session_id".into()))?;
            let sess = sessions::session_state(host, &session_id).await?;
            let command_id = input
                .idempotency_key
                .clone()
                .unwrap_or_else(|| format!("bg-{}", uuid::Uuid::now_v7()));
            let known_run = format!(
                "work-run:{}",
                content_digest(&("nofy.background/v1", &session_id, &command_id))?
            );
            let replay = host
                .runtime_queries()
                .managed_run(&known_run)
                .await?
                .is_some();
            let stored_origin = if replay && parent_run_id.is_none() {
                let node = host
                    .runtime_queries()
                    .work_inspect(&known_run, &known_run)
                    .await?
                    .ok_or_else(|| {
                        HostError::Invalid("background replay ownership missing".into())
                    })?;
                let parent = node
                    .parent_work_id
                    .ok_or_else(|| HostError::Invalid("background replay origin missing".into()))?;
                Some(host.runtime_queries().work_root_run(&parent).await?)
            } else {
                None
            };
            // An external replay must not adopt whichever later user task
            // is active. In-process callers retain their exact fenced parent.
            let origin_run_id = parent_run_id
                .or(stored_origin)
                .or_else(|| sess.active_run_id.clone())
                .unwrap_or_else(|| sess.root_run_id.clone());
            let origin_managed = managed(host.runtime_queries(), &origin_run_id).await?;
            let system_name = input
                .system
                .unwrap_or_else(|| origin_managed.request.system.clone());
            let release = input
                .release
                .unwrap_or_else(|| origin_managed.request.release.clone());
            let compiled = sessions::load_system(host, &release).await?;
            let program = match input.program {
                Some(p) => p,
                None => releases::default_program_name(&compiled.bundle.document.programs)
                    .ok_or_else(|| {
                        HostError::Invalid("release contains no runnable programs".into())
                    })?,
            };
            let message = sessions::parse_message(input.text, input.attachments)?;
            let approval_mode = sessions::parse_approval_mode(input.approval_mode)?;
            let parameters = input.parameters.or(input.arguments).map(|v| v.0);
            let request = ManagedRunRequest {
                approval_mode,
                run_id: String::new(),
                thread_id: String::new(),
                system: system_name,
                release,
                program: program.clone(),
                input: message,
                parameters,
            };
            let _admitted = host
                .admit(extension::AdmissionTarget::Program(
                    compiled.program(&program)?,
                ))
                .await?;
            let admission = host
                .supervisor
                .start_work(
                    &session_id,
                    &origin_run_id,
                    &command_id,
                    request,
                    &compiled,
                    caller,
                )
                .await?;
            host.wake.notify_one();
            let mut value = serde_json::to_value(&admission)
                .map_err(|e| HostError::Unavailable(e.to_string()))?;
            if let Some(obj) = value.as_object_mut() {
                obj.insert("created".into(), json!(!replay));
                obj.insert("scope".into(), json!("background"));
            }
            Ok(value)
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RunListQuery {
    #[serde(deserialize_with = "empty_str_as_none")]
    after: Option<String>,
    #[serde(deserialize_with = "empty_str_as_none_u64")]
    limit: Option<u64>,
    #[serde(deserialize_with = "empty_str_as_none")]
    session_id: Option<String>,
    #[serde(deserialize_with = "empty_str_as_none")]
    run_id: Option<String>,
    #[serde(deserialize_with = "empty_str_as_none_bool")]
    targets: Option<bool>,
}

async fn list_http(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Query(query): Query<RunListQuery>,
) -> Result<Json<Value>> {
    host.auth.require(&headers, Scope::Read)?;
    let input = RunListInput {
        after: query.after,
        limit: query.limit,
        session_id: query.session_id,
        run_id: query.run_id,
        targets: query.targets,
    };
    list_runs_in_process(&host, input).await.map(Json)
}

/// List managed runs, work-tree nodes, or available targets in-process.
pub(crate) async fn list_runs_in_process(host: &KernelHost, input: RunListInput) -> Result<Value> {
    if input.targets == Some(true) {
        if let Some(session_id) = &input.session_id {
            let sess = sessions::session_state(host, session_id).await?;
            let bundle = host.control.export(&sess.release).await?;
            let targets: Vec<Value> = bundle
                .document
                .programs
                .keys()
                .map(|program| {
                    json!({
                        "system": sess.system,
                        "release": sess.release,
                        "program": program,
                    })
                })
                .collect();
            return Ok(json!({
                "session_id": session_id,
                "targets": targets,
            }));
        }
        let summaries = releases::active_summaries(host).await?;
        let mut targets = Vec::new();
        for sys in summaries {
            for program in sys.programs {
                targets.push(json!({
                    "system": sys.name,
                    "release": sys.release,
                    "program": program,
                }));
            }
        }
        return Ok(json!({ "targets": targets }));
    }

    if let Some(run_id) = &input.run_id {
        let root_id = resolve_root_id(host.runtime_queries(), run_id).await?;
        let limit = usize::try_from(input.limit.unwrap_or(64))
            .map_err(|_| HostError::Invalid("invalid limit".into()))?;
        let page = host
            .runtime_queries()
            .work_list(&root_id, input.after, limit)
            .await?
            .ok_or(HostError::NotFound)?;
        return serde_json::to_value(page).map_err(|e| HostError::Unavailable(e.to_string()));
    }

    if let Some(session_id) = &input.session_id {
        sessions::session_state(host, session_id).await?;
        let limit = usize::try_from(input.limit.unwrap_or(64))
            .map_err(|_| HostError::Invalid("invalid limit".into()))?;
        let page = host
            .runtime_queries()
            .session_work_list(session_id, input.after, limit)
            .await?;
        return serde_json::to_value(page).map_err(|e| HostError::Unavailable(e.to_string()));
    }

    let after = match input.after.as_deref() {
        None | Some("") => 0,
        Some(raw) => ExactU64::parse_canonical(raw)
            .map(ExactU64::value)
            .map_err(|_| HostError::Invalid("invalid run list cursor".into()))?,
    };
    let limit = usize::try_from(input.limit.unwrap_or(100))
        .map_err(|_| HostError::Invalid("invalid limit".into()))?;
    let runs = host.runtime_queries().managed_runs(after, limit).await?;
    let next_cursor = (runs.len() == limit)
        .then(|| runs.last().map(|r| ExactU64::new(r.sequence)))
        .flatten();
    Ok(json!({
        "runs": runs,
        "next_cursor": next_cursor,
    }))
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RunInspectQuery {
    #[serde(deserialize_with = "empty_str_as_none")]
    view: Option<String>,
    #[serde(deserialize_with = "empty_str_as_none")]
    work_id: Option<String>,
    #[serde(deserialize_with = "empty_str_as_none")]
    action_id: Option<String>,
    #[serde(deserialize_with = "empty_str_as_none")]
    input_id: Option<String>,
    #[serde(deserialize_with = "empty_str_as_none")]
    after: Option<String>,
    #[serde(deserialize_with = "empty_str_as_none_usize")]
    limit: Option<usize>,
}

fn parse_run_view(raw: Option<&str>) -> Result<RunInspectView> {
    match raw {
        None => Ok(RunInspectView::Status),
        Some(value) => serde_json::from_value(Value::String(value.to_owned()))
            .map_err(|_| HostError::Invalid(format!("invalid run inspect view: {value}"))),
    }
}

async fn inspect_http(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<RunInspectQuery>,
) -> Result<Response> {
    host.auth.require(&headers, Scope::Read)?;
    let root_id = resolve_root_id(host.runtime_queries(), &id).await?;

    if let Some(action_id) = &query.action_id {
        let record = host
            .runtime_queries()
            .managed_action(action_id)
            .await?
            .ok_or(HostError::NotFound)?;
        if record.action.run_id != root_id {
            return Err(HostError::NotFound);
        }
        return Ok(Json(record).into_response());
    }

    if let Some(work_id) = &query.work_id {
        let node = host
            .runtime_queries()
            .work_inspect(&root_id, work_id)
            .await?
            .ok_or(HostError::NotFound)?;
        return Ok(Json(node).into_response());
    }

    if let Some(input_id) = &query.input_id {
        let receipt = inspect_input_receipt(host.runtime_queries(), &root_id, input_id).await?;
        let mut resp_headers = HeaderMap::new();
        resp_headers.insert(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-store"),
        );
        return Ok((resp_headers, Json(receipt)).into_response());
    }

    let view = parse_run_view(query.view.as_deref())?;
    let projected = inspect_run_inner(
        host.runtime_queries(),
        &host.supervisor,
        Some(&host.registry),
        &id,
        view,
        query.after.as_deref(),
        query.limit.unwrap_or(100),
    )
    .await?;
    Ok(Json(projected).into_response())
}

async fn inspect_input_receipt(
    store: &dyn nofy_agent_runtime::runtime_contract::RuntimeQueries,
    root_id: &str,
    input_id: &str,
) -> Result<nofy_agent_runtime::mailbox::MailDelivery> {
    if input_id.trim().is_empty() || input_id.len() > 256 {
        return Err(HostError::Invalid(
            "mailbox input ID must be 1..=256 bytes".into(),
        ));
    }
    managed(store, root_id).await?;
    let root = store
        .execution_record(root_id)
        .await?
        .ok_or(HostError::NotFound)?;
    let root_addr = InputAddress {
        root_run_id: root_id.to_owned(),
        run_id: root_id.to_owned(),
        thread_id: root.thread_id,
        agent: root.snapshot.name().into(),
    };
    if let Some(receipt) = store.input_status(&root_addr, input_id).await? {
        if receipt.envelope.address != root_addr || receipt.envelope.input_id != input_id {
            return Err(HostError::Unavailable(
                "input receipt identity mismatch".into(),
            ));
        }
        return Ok(receipt);
    }
    for child in store.children(root_id).await? {
        if child.kind.as_deref().is_some_and(|k| k != "agent") {
            continue;
        }
        let child_addr = InputAddress {
            root_run_id: root_id.to_owned(),
            run_id: child.run_id,
            thread_id: child.thread_id,
            agent: child.agent_name,
        };
        if let Some(receipt) = store.input_status(&child_addr, input_id).await? {
            if receipt.envelope.address != child_addr || receipt.envelope.input_id != input_id {
                return Err(HostError::Unavailable(
                    "input receipt identity mismatch".into(),
                ));
            }
            return Ok(receipt);
        }
    }
    Err(HostError::NotFound)
}

/// Inspect a managed run using the kernel's canonical bounded view projection
/// (`status`, `result`, or `recovery`; `full` tree dump is permanently retired).
pub(crate) async fn inspect_run<A: RuntimeAuthority>(
    store: &A,
    id: &str,
    view: RunInspectView,
) -> Result<Value> {
    let fallback = RunSupervisor::new(store.clone());
    inspect_run_inner(store, &fallback, None, id, view, None, 100).await
}

/// Inspect a managed run with full host handles so `RunInspectView::Recovery`
/// populates `human_gates` identically to HTTP `GET /api/v1/runs/{id}?view=recovery`.
pub(crate) async fn inspect_run_with_host(
    host: &KernelHost,
    id: &str,
    view: RunInspectView,
) -> Result<Value> {
    inspect_run_inner(
        host.runtime_queries(),
        &host.supervisor,
        Some(&host.registry),
        id,
        view,
        None,
        100,
    )
    .await
}

async fn inspect_run_inner<A: RuntimeAuthority>(
    store: &dyn nofy_agent_runtime::runtime_contract::RuntimeQueries,
    supervisor: &RunSupervisor<A>,
    registry: Option<&ModuleRegistry>,
    id: &str,
    view: RunInspectView,
    after: Option<&str>,
    limit: usize,
) -> Result<Value> {
    let root_id = resolve_root_id(store, id).await?;
    let run = managed(store, &root_id).await?;
    match view {
        RunInspectView::Status => {
            let mut result = store.execution_status(&root_id).await?;
            let work = store.work_inspect(&root_id, id).await?;
            if let Some(obj) = result.as_object_mut() {
                obj.insert("format".into(), json!("nofy.run-status/v1"));
                obj.insert(
                    "run".into(),
                    json!({
                        "sequence": run.sequence,
                        "status": run.status,
                        "request": {
                            "run_id": run.request.run_id,
                            "thread_id": run.request.thread_id,
                            "system": run.request.system,
                            "release": run.request.release,
                            "program": run.request.program,
                        },
                    }),
                );
                if let Some(node) = work {
                    obj.insert("work".into(), json!(node));
                }
            }
            Ok(result)
        }
        RunInspectView::Result => {
            let snapshot = store
                .execution_result_snapshot(&root_id)
                .await?
                .ok_or(HostError::NotFound)?;
            let record = snapshot.record;
            let outcome = record
                .as_ref()
                .and_then(|rec| rec.outcome.as_ref())
                .map(|outcome| match outcome {
                    RunOutcome::Completed { output, state } => json!({
                        "kind": "completed",
                        "status": outcome.status(),
                        "stop_reason": state.completion_info.stop_reason,
                        "refusal": state.completion_info.refusal,
                        "output": output,
                        "message_count": state.messages.len(),
                        "has_pending_work": state.has_pending_work(),
                    }),
                    RunOutcome::Paused { reason, state } => json!({
                        "kind": "paused",
                        "reason": reason,
                        "message_count": state.messages.len(),
                        "has_pending_work": state.has_pending_work(),
                    }),
                    RunOutcome::Cancelled { state } => json!({
                        "kind": "cancelled",
                        "message_count": state.messages.len(),
                        "has_pending_work": state.has_pending_work(),
                    }),
                    RunOutcome::BudgetExceeded { state } => json!({
                        "kind": "budget_exceeded",
                        "message_count": state.messages.len(),
                        "has_pending_work": state.has_pending_work(),
                    }),
                });
            Ok(json!({
                "format": "nofy.run-result/v1",
                "run_id": root_id,
                "job_status": snapshot.job_status,
                "status": record.as_ref().map(|r| r.status.as_str()),
                "outcome": outcome,
                "error": record.as_ref().and_then(|r| r.error.as_deref()),
                "model_failure": record.as_ref().and_then(|r| r.model_failure.as_ref()),
                "children_summary": {"by_status": snapshot.children_by_status},
            }))
        }
        RunInspectView::Recovery => {
            let mut pending_approvals = store.pending_approval_options(&root_id).await?;
            for child in store.children(&root_id).await? {
                pending_approvals.extend(store.pending_approval_options(&child.run_id).await?);
            }
            let approvals = pending_approvals
                .into_iter()
                .map(|pending| {
                    let approval_id = approval_short_id(&pending.request)?;
                    Ok(json!({
                        "approval_id": approval_id,
                        "run_id": pending.request.run_id,
                        "thread_id": pending.request.thread_id,
                        "step": pending.request.step,
                        "call": pending.request.call,
                        "policy_id": pending.request.policy_id,
                        "can_allow_for_session": pending.can_allow_for_session,
                        "scope_offer": pending.scope_offer,
                    }))
                })
                .collect::<Result<Vec<_>>>()?;

            let human_gates = if let Some(registry) = registry {
                let page = supervisor
                    .human_recovery_targets(registry, &root_id)
                    .await?;
                page.targets
                    .into_iter()
                    .map(|target| {
                        let gate_id = human_gate_short_id(&target)?;
                        let expected_request = match &target.command {
                            RunCommand::Human {
                                expected_request, ..
                            } => expected_request.clone(),
                            _ => Value::Null,
                        };
                        Ok(json!({
                            "gate_id": gate_id,
                            "root_run_id": target.root_run_id,
                            "target_run_id": target.target_run_id,
                            "node_id": target.node_id,
                            "response_schema": target.response_schema,
                            "expected_request": expected_request,
                        }))
                    })
                    .collect::<Result<Vec<_>>>()?
            } else {
                Vec::new()
            };

            let root_record = store.execution_record(&root_id).await?;
            let mut recovery_issues = Vec::new();
            let model_retry = if root_record.as_ref().is_some_and(|r| r.snapshot.is_agent()) {
                match supervisor.root_model_retry_ticket(&root_id).await {
                    Ok(Some(ticket)) => {
                        let ticket_id = retry_ticket_short_id(&ticket)?;
                        Some(json!({
                            "ticket_id": ticket_id,
                            "ticket": ticket,
                        }))
                    }
                    Ok(None) => None,
                    Err(nofy_agent_runtime::Error::Checkpoint(message)) => {
                        recovery_issues.push(json!({"target_run_id":root_id,"part":"model_retry","code":"runtime_conflict","message":message}));
                        None
                    }
                    Err(err) => return Err(err.into()),
                }
            } else {
                None
            };

            let root_tool = store.root_recovery_target(&root_id).await?;
            let child_recovery = store.child_recovery_targets(&root_id, after, limit).await?;
            let mut model_reconciliation = Vec::new();
            if root_record.as_ref().is_some_and(|r| r.snapshot.is_agent()) {
                match supervisor
                    .model_reconciliation_targets(&root_id, &root_id)
                    .await
                {
                    Ok(targets) => model_reconciliation.extend(targets),
                    Err(nofy_agent_runtime::Error::Checkpoint(message)) => {
                        recovery_issues.push(json!({"target_run_id":root_id,"part":"model_reconciliation","code":"runtime_conflict","message":message}));
                    }
                    Err(err) => return Err(err.into()),
                }
            }
            for child in store.children(&root_id).await? {
                if child.kind.as_deref().is_none_or(|k| k == "agent") {
                    match supervisor
                        .model_reconciliation_targets(&root_id, &child.run_id)
                        .await
                    {
                        Ok(targets) => model_reconciliation.extend(targets),
                        Err(nofy_agent_runtime::Error::Checkpoint(message)) => {
                            recovery_issues.push(json!({"target_run_id":child.run_id,"part":"model_reconciliation","code":"runtime_conflict","message":message}));
                        }
                        Err(err) => return Err(err.into()),
                    }
                }
            }
            let hook_reconciliation = supervisor
                .hook_reconciliation_targets(&root_id, after, limit)
                .await?;

            Ok(json!({
                "format": "nofy.run-recovery/v1",
                "run_id": root_id,
                "approvals": approvals,
                "human_gates": human_gates,
                "model_retry": model_retry,
                // Keep valid approval/tool/other target evidence. An absent
                // or stale checkpoint is not proof of zero recovery debt.
                "complete": recovery_issues.is_empty(),
                "issues": recovery_issues,
                "reconciliation": {
                    "root_tool": root_tool,
                    "children": child_recovery,
                    "models": model_reconciliation,
                    "hooks": hook_reconciliation,
                },
            }))
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RunWaitQuery {
    #[serde(deserialize_with = "empty_str_as_none")]
    session_id: Option<String>,
    #[serde(deserialize_with = "empty_str_as_none")]
    mode: Option<String>,
    #[serde(deserialize_with = "empty_str_as_none")]
    after: Option<String>,
    #[serde(deserialize_with = "empty_str_as_none_u64")]
    limit: Option<u64>,
    #[serde(deserialize_with = "empty_str_as_none_u64")]
    timeout_ms: Option<u64>,
    #[serde(deserialize_with = "empty_str_as_none")]
    work_ids: Option<String>,
}

fn parse_wait_mode(raw: Option<&str>) -> Result<RunWaitMode> {
    match raw {
        None => Ok(RunWaitMode::Settled),
        Some(value) => serde_json::from_value(Value::String(value.to_owned()))
            .map_err(|_| HostError::Invalid(format!("invalid run wait mode: {value}"))),
    }
}

async fn wait_http(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<RunWaitQuery>,
) -> Result<Json<Value>> {
    host.auth.require(&headers, Scope::Read)?;
    let run_id = (id != "_").then_some(id);
    let mode = parse_wait_mode(query.mode.as_deref())?;
    let work_ids = query.work_ids.map(|raw| {
        raw.split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>()
    });
    let input = RunWaitInput {
        run_id,
        session_id: query.session_id,
        mode: Some(mode),
        after: query.after,
        limit: query.limit,
        timeout_ms: query.timeout_ms,
        work_ids,
    };
    wait_run_in_process(&host, input).await.map(Json)
}

async fn run_is_settled(
    store: &dyn nofy_agent_runtime::runtime_contract::RuntimeQueries,
    root_id: &str,
) -> Result<bool> {
    let run = managed(store, root_id).await?;
    if matches!(run.status, JobStatus::Queued | JobStatus::Running) {
        return Ok(false);
    }
    let pending_actions = store.pending_managed_actions(256).await?;
    if pending_actions
        .iter()
        .any(|rec| rec.action.run_id == root_id && !rec.finished)
    {
        return Ok(false);
    }
    if let Some(rec) = store.execution_record(root_id).await?
        && rec.status == "running"
    {
        return Ok(false);
    }
    Ok(true)
}

/// Wait for run events, work-tree changes, or terminal settlement in-process.
pub(crate) async fn wait_run_in_process(host: &KernelHost, input: RunWaitInput) -> Result<Value> {
    let mode = input.mode.unwrap_or(RunWaitMode::Settled);
    let timeout_ms = input.timeout_ms.unwrap_or(DEFAULT_WAIT_TIMEOUT_MS);
    if timeout_ms > MAX_WAIT_TIMEOUT_MS {
        return Err(HostError::Invalid(format!(
            "timeout_ms must be <= {MAX_WAIT_TIMEOUT_MS}"
        )));
    }
    let timeout = Duration::from_millis(timeout_ms);
    let deadline = tokio::time::Instant::now() + timeout;

    match mode {
        RunWaitMode::Events => {
            let run_id = input
                .run_id
                .as_deref()
                .ok_or_else(|| HostError::Invalid("run.wait mode=events requires run_id".into()))?;
            let root_id = resolve_root_id(host.runtime_queries(), run_id).await?;
            managed(host.runtime_queries(), &root_id).await?;
            let after = match input.after.as_deref() {
                None | Some("") => 0,
                Some(raw) => ExactU64::parse_cursor(raw)
                    .map(ExactU64::value)
                    .map_err(|_| HostError::Invalid("invalid event cursor".into()))?,
            };
            let limit = usize::try_from(input.limit.unwrap_or(100))
                .map_err(|_| HostError::Invalid("invalid event limit".into()))?;
            if !(1..=1000).contains(&limit) {
                return Err(HostError::Invalid(
                    "event page limit must be 1..=1000".into(),
                ));
            }
            let mut changes = host.runtime.watch_run(&root_id)?;
            loop {
                let observed = *changes.borrow_and_update();
                let events = nofy_agent_runtime::events::read_history_page(
                    &host.runtime,
                    &root_id,
                    after,
                    limit,
                )
                .await?;
                if !events.is_empty() || tokio::time::Instant::now() >= deadline {
                    let next_cursor = ExactU64::new(events.last().map_or(after, |e| e.cursor));
                    return Ok(json!({
                        "mode": "events",
                        "run_id": root_id,
                        "events": events,
                        "next_cursor": next_cursor,
                    }));
                }
                if *changes.borrow_and_update() != observed {
                    continue;
                }
                tokio::select! {
                    biased;
                    _ = host.stop.cancelled() => {
                        return Ok(json!({
                            "mode": "events",
                            "run_id": root_id,
                            "events": [],
                            "next_cursor": ExactU64::new(after),
                        }));
                    }
                    _ = tokio::time::sleep_until(deadline) => {}
                    res = changes.changed() => {
                        if res.is_err() {
                            return Ok(json!({
                                "mode": "events",
                                "run_id": root_id,
                                "events": [],
                                "next_cursor": ExactU64::new(after),
                            }));
                        }
                    }
                }
            }
        }
        RunWaitMode::Changes => {
            let limit = usize::try_from(input.limit.unwrap_or(64))
                .map_err(|_| HostError::Invalid("invalid changes limit".into()))?;
            let work_ids = input.work_ids.unwrap_or_default();
            if let Some(run_id) = &input.run_id {
                let root_id = resolve_root_id(host.runtime_queries(), run_id).await?;
                managed(host.runtime_queries(), &root_id).await?;
                let changes = host
                    .runtime_queries()
                    .wait_work(false, &root_id, input.after, work_ids, limit, timeout)
                    .await?;
                return serde_json::to_value(changes)
                    .map_err(|e| HostError::Unavailable(e.to_string()));
            }
            if let Some(session_id) = &input.session_id {
                sessions::session_state(host, session_id).await?;
                let changes = host
                    .runtime_queries()
                    .wait_work(true, session_id, input.after, work_ids, limit, timeout)
                    .await?;
                return serde_json::to_value(changes)
                    .map_err(|e| HostError::Unavailable(e.to_string()));
            }
            Err(HostError::Invalid(
                "run.wait mode=changes requires run_id or session_id".into(),
            ))
        }
        RunWaitMode::Settled => {
            let run_id = input.run_id.as_deref().ok_or_else(|| {
                HostError::Invalid("run.wait mode=settled requires run_id".into())
            })?;
            let root_id = resolve_root_id(host.runtime_queries(), run_id).await?;
            managed(host.runtime_queries(), &root_id).await?;
            let mut workspace = host.runtime.observe_workspace();
            let mut run_watch = host.runtime.watch_run(&root_id)?;
            loop {
                let obs_ws = *workspace.borrow_and_update();
                let obs_run = *run_watch.borrow_and_update();
                let settled = run_is_settled(host.runtime_queries(), &root_id).await?;
                if settled || tokio::time::Instant::now() >= deadline {
                    let status =
                        inspect_run(&host.runtime, &root_id, RunInspectView::Status).await?;
                    return Ok(json!({
                        "mode": "settled",
                        "settled": settled,
                        "run_id": root_id,
                        "status": status,
                    }));
                }
                if *workspace.borrow_and_update() != obs_ws
                    || *run_watch.borrow_and_update() != obs_run
                {
                    continue;
                }
                let next_poll =
                    deadline.min(tokio::time::Instant::now() + Duration::from_millis(200));
                tokio::select! {
                    biased;
                    _ = host.stop.cancelled() => {
                        let status = inspect_run(&host.runtime, &root_id, RunInspectView::Status).await?;
                        return Ok(json!({
                            "mode": "settled",
                            "settled": false,
                            "run_id": root_id,
                            "status": status,
                        }));
                    }
                    _ = tokio::time::sleep_until(next_poll) => {}
                    _ = workspace.changed() => {}
                    _ = run_watch.changed() => {}
                }
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunInputWire {
    #[serde(default)]
    run_id: Option<String>,
    kind: RunInputKind,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    attachments: Option<Vec<JsonAny>>,
    #[serde(default)]
    call_id: Option<String>,
    #[serde(default)]
    tool: Option<String>,
    #[serde(default)]
    arguments: Option<JsonAny>,
    #[serde(default)]
    target_run_id: Option<String>,
    #[serde(default)]
    thread_id: Option<String>,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    idempotency_key: Option<String>,
}

async fn input_http(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(wire): Json<RunInputWire>,
) -> Result<Json<Value>> {
    host.auth.require(&headers, Scope::Execute)?;
    if let Some(body_id) = &wire.run_id {
        sessions::same_id(&id, body_id)?;
    }
    let request = RunInputRequest {
        run_id: id,
        kind: wire.kind,
        text: wire.text,
        attachments: wire.attachments,
        call_id: wire.call_id,
        tool: wire.tool,
        arguments: wire.arguments,
        target_run_id: wire.target_run_id,
        thread_id: wire.thread_id,
        agent: wire.agent,
        idempotency_key: wire.idempotency_key,
    };
    send_run_input_in_process(&host, request).await.map(Json)
}

async fn root_input_address(
    store: &dyn nofy_agent_runtime::runtime_contract::RuntimeQueries,
    root_id: &str,
    requested_thread: Option<String>,
    requested_agent: Option<String>,
) -> Result<InputAddress> {
    // ExecutionRecord can appear between this lookup and mailbox admission.
    // Use the immutable accepted job's concrete Agent identity, never the
    // public program alias (e.g. main != main-agent), even before execution.
    let (thread_id, agent) = if let Some(job) = store.execution_job(root_id).await? {
        (
            job.submission.thread_id,
            job.submission.snapshot.name().to_owned(),
        )
    } else {
        let record = store.execution_record(root_id).await?.ok_or_else(|| {
            nofy_agent_runtime::Error::Checkpoint("mailbox root run does not exist".into())
        })?;
        (record.thread_id, record.snapshot.name().to_owned())
    };
    Ok(InputAddress {
        root_run_id: root_id.to_owned(),
        run_id: root_id.to_owned(),
        thread_id: requested_thread.unwrap_or(thread_id),
        agent: requested_agent.unwrap_or(agent),
    })
}

/// Deliver durable steer, follow-up, or host-tool input to an active run in-process.
pub(crate) async fn send_run_input_in_process(
    host: &KernelHost,
    input: RunInputRequest,
) -> Result<Value> {
    let root_id = resolve_root_id(host.runtime_queries(), &input.run_id).await?;
    managed(host.runtime_queries(), &root_id).await?;

    let target = input.target_run_id.as_deref().unwrap_or(&root_id);
    let address = if target == root_id {
        root_input_address(
            host.runtime_queries(),
            &root_id,
            input.thread_id,
            input.agent,
        )
        .await?
    } else {
        let child = host
            .runtime_queries()
            .children(&root_id)
            .await?
            .into_iter()
            .find(|c| c.run_id == target)
            .ok_or_else(|| HostError::Invalid("target_run_id is outside this run tree".into()))?;
        InputAddress {
            root_run_id: root_id.clone(),
            run_id: child.run_id,
            thread_id: input.thread_id.unwrap_or(child.thread_id),
            agent: input.agent.unwrap_or(child.agent_name),
        }
    };

    let input_id = input
        .idempotency_key
        .unwrap_or_else(|| format!("inp-{}", uuid::Uuid::now_v7()));
    let mail_input = match input.kind {
        RunInputKind::Steer => {
            let message =
                sessions::parse_message(input.text, input.attachments)?.ok_or_else(|| {
                    HostError::Invalid("steer input requires text or attachments".into())
                })?;
            MailInput::Interject { message }
        }
        RunInputKind::FollowUp => {
            let message =
                sessions::parse_message(input.text, input.attachments)?.ok_or_else(|| {
                    HostError::Invalid("follow_up input requires text or attachments".into())
                })?;
            MailInput::FollowUp { message }
        }
        RunInputKind::HostTool => {
            let tool = input
                .tool
                .ok_or_else(|| HostError::Invalid("host_tool input requires tool".into()))?;
            let call = ToolCall {
                id: input.call_id.unwrap_or_default(),
                name: tool,
                arguments: input.arguments.map_or_else(|| json!({}), |a| a.0),
            };
            MailInput::Tool { call }
        }
    };

    let envelope = MailEnvelope {
        address,
        input_id,
        input: mail_input,
    };
    let receipt = host.runtime.submit(envelope).await?;
    host.wake.notify_one();
    serde_json::to_value(receipt).map_err(|e| HostError::Unavailable(e.to_string()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunControlWire {
    #[serde(default)]
    run_id: Option<String>,
    action: RunControlAction,
    #[serde(default)]
    work_id: Option<String>,
    #[serde(default)]
    approval_id: Option<String>,
    #[serde(default)]
    allow: Option<bool>,
    #[serde(default)]
    continue_run: Option<bool>,
    #[serde(default)]
    scope: Option<ApprovalScopeDto>,
    #[serde(default)]
    gate_id: Option<String>,
    #[serde(default)]
    ticket_id: Option<String>,
    #[serde(default)]
    value: Option<JsonAny>,
    #[serde(default)]
    reconcile_kind: Option<ReconcileKind>,
    #[serde(default)]
    receipt: Option<JsonObject>,
    #[serde(default)]
    limits: Option<JsonObject>,
    #[serde(default)]
    profile_identity: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    acknowledge_unresolved: Option<bool>,
    #[serde(default)]
    expected_revision: Option<ExactU64>,
    #[serde(default)]
    idempotency_key: Option<String>,
}

async fn control_http(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(wire): Json<RunControlWire>,
) -> Result<Json<Value>> {
    host.auth.require(&headers, Scope::Execute)?;
    if let Some(body_id) = &wire.run_id {
        sessions::same_id(&id, body_id)?;
    }
    let input = RunControlInput {
        run_id: id,
        action: wire.action,
        work_id: wire.work_id,
        approval_id: wire.approval_id,
        allow: wire.allow,
        continue_run: wire.continue_run,
        scope: wire.scope,
        gate_id: wire.gate_id,
        ticket_id: wire.ticket_id,
        value: wire.value,
        reconcile_kind: wire.reconcile_kind,
        receipt: wire.receipt,
        limits: wire.limits,
        profile_identity: wire.profile_identity,
        reason: wire.reason,
        acknowledge_unresolved: wire.acknowledge_unresolved,
        expected_revision: wire.expected_revision,
        idempotency_key: wire.idempotency_key,
    };
    control_run_in_process(&host, input, None).await.map(Json)
}

async fn check_optional_work_revision(
    store: &dyn nofy_agent_runtime::runtime_contract::RuntimeQueries,
    root_id: &str,
    work_id: Option<&str>,
    expected_revision: Option<ExactU64>,
) -> Result<()> {
    let Some(expected) = expected_revision else {
        return Ok(());
    };
    let target = work_id.unwrap_or(root_id);
    if let Some(node) = store.work_inspect(root_id, target).await? {
        let actual = node.revision.parse::<u64>().ok();
        if node.revision != expected.as_canonical_string() {
            return Err(HostError::Control(ControlError::Conflict {
                expected: Some(expected.value()),
                actual,
            }));
        }
    }
    Ok(())
}

/// Execute one of the 8 canonical `nofy.kernel` run control actions in-process.
pub(crate) async fn control_run_in_process(
    host: &KernelHost,
    input: RunControlInput,
    caller: Option<nofy_agent_runtime::supervisor::WorkCaller>,
) -> Result<Value> {
    let root_id = resolve_root_id(host.runtime_queries(), &input.run_id).await?;
    managed(host.runtime_queries(), &root_id).await?;
    let command_id = input
        .idempotency_key
        .clone()
        .unwrap_or_else(|| format!("ctl-{}", uuid::Uuid::now_v7()));

    match input.action {
        RunControlAction::Cancel => {
            if command_id.trim().is_empty() || command_id.len() > 256 {
                return Err(HostError::Invalid(
                    "cancel ID requires 1..=256 bytes".into(),
                ));
            }
            let use_work_control = caller.is_some()
                || input
                    .work_id
                    .as_deref()
                    .is_some_and(|work_id| work_id != root_id);
            if use_work_control {
                let target_work_id = input.work_id.as_deref().unwrap_or(&root_id);
                let node = host
                    .runtime_queries()
                    .work_inspect(&root_id, target_work_id)
                    .await?
                    .ok_or(HostError::NotFound)?;
                let expected_revision = match input.expected_revision {
                    Some(rev) => rev.as_canonical_string(),
                    None => node.revision,
                };
                let receipt = host
                    .runtime
                    .apply_work_control(
                        &root_id,
                        &root_id,
                        WorkCommand {
                            work_id: target_work_id.to_owned(),
                            command_id,
                            expected_revision,
                            action: WorkAction::Cancel,
                        },
                        caller.map(|caller| caller.into_proof()),
                    )
                    .await?;
                host.wake.notify_one();
                return Ok(receipt);
            }
            check_optional_work_revision(
                host.runtime_queries(),
                &root_id,
                input.work_id.as_deref(),
                input.expected_revision,
            )
            .await?;
            let Some(record) = host.runtime_queries().execution_record(&root_id).await? else {
                host.supervisor.cancel_submitted(&root_id).await?;
                host.wake.notify_one();
                return Ok(json!({
                    "action": "cancel",
                    "run_id": root_id,
                    "command_id": command_id,
                    "queued_cancelled": true,
                }));
            };
            let address = InputAddress {
                root_run_id: root_id.clone(),
                run_id: root_id.clone(),
                thread_id: record.thread_id,
                agent: record.snapshot.name().into(),
            };
            let cursor = host.runtime.cancel(&address, &command_id).await?;
            host.wake.notify_one();
            Ok(json!({
                "action": "cancel",
                "run_id": root_id,
                "command_id": command_id,
                "cursor": cursor,
            }))
        }
        RunControlAction::Resume => {
            let use_work_control = input.value.is_none()
                && (caller.is_some()
                    || input
                        .work_id
                        .as_deref()
                        .is_some_and(|work_id| work_id != root_id));
            if use_work_control {
                let target_work_id = input.work_id.as_deref().unwrap_or(&root_id);
                let node = host
                    .runtime_queries()
                    .work_inspect(&root_id, target_work_id)
                    .await?
                    .ok_or(HostError::NotFound)?;
                let expected_revision = match input.expected_revision {
                    Some(rev) => rev.as_canonical_string(),
                    None => node.revision,
                };
                let receipt = host
                    .runtime
                    .apply_work_control(
                        &root_id,
                        &root_id,
                        WorkCommand {
                            work_id: target_work_id.to_owned(),
                            command_id,
                            expected_revision,
                            action: WorkAction::Resume,
                        },
                        caller.map(|caller| caller.into_proof()),
                    )
                    .await?;
                host.wake.notify_one();
                return Ok(receipt);
            }
            check_optional_work_revision(
                host.runtime_queries(),
                &root_id,
                input.work_id.as_deref(),
                input.expected_revision,
            )
            .await?;
            let command = match input.value {
                None => RunCommand::Resume,
                Some(JsonAny(val)) => {
                    if let Some(through) = val.as_u64() {
                        RunCommand::ResumeAfterCancel { through }
                    } else if val.get("address").is_some() {
                        let through =
                            val.get("through").and_then(Value::as_u64).ok_or_else(|| {
                                HostError::Invalid("child cancel resume requires through".into())
                            })?;
                        let address: InputAddress = serde_json::from_value(
                            val.get("address").cloned().unwrap_or(Value::Null),
                        )
                        .map_err(|e| HostError::Invalid(e.to_string()))?;
                        RunCommand::Control {
                            control: RunControlCommand::ResumeChildCancel(
                                ChildCancelResumeCommand {
                                    command_id: command_id.clone(),
                                    address,
                                    through,
                                },
                            ),
                        }
                    } else if let Some(through) = val.get("through").and_then(Value::as_u64) {
                        RunCommand::ResumeAfterCancel { through }
                    } else {
                        return Err(HostError::Invalid(
                            "resume value must be empty, a cancel cursor, or {through, address?}"
                                .into(),
                        ));
                    }
                }
            };
            let record = host
                .runtime
                .enqueue_work_action(ManagedAction {
                    command_id,
                    run_id: root_id.clone(),
                    command,
                })
                .await?;
            host.wake.notify_one();
            Ok(json!({
                "action": "resume",
                "run_id": root_id,
                "command_id": record.action.command_id,
                "record": record,
            }))
        }
        RunControlAction::Approve => {
            let approval_id = input.approval_id.as_deref().ok_or_else(|| {
                HostError::Invalid("run.control action=approve requires approval_id".into())
            })?;
            let allow = input.allow.ok_or_else(|| {
                HostError::Invalid("run.control action=approve requires allow".into())
            })?;
            if !valid_short_id(approval_id, "apr") {
                return Err(HostError::NotFound);
            }
            check_optional_work_revision(
                host.runtime_queries(),
                &root_id,
                input.work_id.as_deref(),
                input.expected_revision,
            )
            .await?;
            let continue_run = input.continue_run.unwrap_or(true);
            let scope_dto = input.scope.unwrap_or_default();
            let scope = map_approval_scope(scope_dto);

            let mut pending = host
                .runtime_queries()
                .pending_approval_options(&root_id)
                .await?;
            let children = host.runtime_queries().children(&root_id).await?;
            for child in &children {
                pending.extend(
                    host.runtime_queries()
                        .pending_approval_options(&child.run_id)
                        .await?,
                );
            }
            let mut matched = None;
            for item in pending {
                if approval_short_id(&item.request)? == approval_id {
                    matched = Some(item.request);
                    break;
                }
            }
            if let Some(target_req) = matched {
                if continue_run {
                    host.runtime
                        .decide_approval(&target_req, allow, scope, Some(&root_id))
                        .await?;
                    host.wake.notify_one();
                } else {
                    host.runtime
                        .decide_approval(&target_req, allow, scope, None)
                        .await?;
                }
            } else {
                // Check already-recorded approvals in this run tree so identical retries
                // succeed idempotently (200) and conflicting retries return 409 Conflict,
                // while forged or cross-run short IDs still fail closed with 404.
                let mut recorded = host.runtime_queries().recorded_approvals(&root_id).await?;
                for child in &children {
                    recorded.extend(
                        host.runtime_queries()
                            .recorded_approvals(&child.run_id)
                            .await?,
                    );
                }
                let mut found = None;
                for entry in recorded {
                    if approval_short_id(&entry.0)? == approval_id {
                        found = Some(entry);
                        break;
                    }
                }
                let (req, prev_decision, prev_scope, prev_continue_root) =
                    found.ok_or(HostError::NotFound)?;
                match prev_decision {
                    Some(prev_allow) => {
                        if prev_allow != allow || prev_scope != scope.name() {
                            return Err(HostError::Control(ControlError::CommandConflict));
                        }
                        if continue_run && prev_continue_root.is_none() {
                            host.runtime
                                .decide_approval(&req, allow, scope, Some(&root_id))
                                .await?;
                            host.wake.notify_one();
                        }
                    }
                    None => {
                        if continue_run {
                            host.runtime
                                .decide_approval(&req, allow, scope, Some(&root_id))
                                .await?;
                            host.wake.notify_one();
                        } else {
                            host.runtime
                                .decide_approval(&req, allow, scope, None)
                                .await?;
                        }
                    }
                }
            }
            Ok(json!({
                "action": "approve",
                "run_id": root_id,
                "approval_id": approval_id,
                "allow": allow,
                "continue_run": continue_run,
                "scope": scope_dto,
            }))
        }
        RunControlAction::Human => {
            let gate_id = input.gate_id.as_deref().ok_or_else(|| {
                HostError::Invalid("run.control action=human requires gate_id".into())
            })?;
            if !valid_short_id(gate_id, "hum") {
                return Err(HostError::NotFound);
            }
            let value = input.value.map_or(Value::Null, |v| v.0);
            if input.idempotency_key.is_some()
                && let Some(existing) = host.runtime_queries().managed_action(&command_id).await?
            {
                if existing.action.run_id != root_id {
                    return Err(HostError::Control(ControlError::CommandConflict));
                }
                if let RunCommand::Human {
                    value: existing_val,
                    ..
                } = &existing.action.command
                {
                    let existing_gate_id = human_gate_short_id_from_command(
                        &existing.action.run_id,
                        &existing.action.command,
                    )?;
                    if existing_gate_id != gate_id || *existing_val != value {
                        return Err(HostError::Control(ControlError::CommandConflict));
                    }
                    return Ok(json!({
                        "action": "human",
                        "run_id": root_id,
                        "gate_id": gate_id,
                        "command_id": existing.action.command_id,
                        "record": existing,
                    }));
                }
                return Err(HostError::Control(ControlError::CommandConflict));
            }
            check_optional_work_revision(
                host.runtime_queries(),
                &root_id,
                input.work_id.as_deref(),
                input.expected_revision,
            )
            .await?;
            let page = host
                .supervisor
                .human_recovery_targets(&host.registry, &root_id)
                .await?;
            let mut matched = None;
            for target in page.targets {
                if human_gate_short_id(&target)? == gate_id {
                    matched = Some(target);
                    break;
                }
            }
            let target = matched.ok_or(HostError::NotFound)?;
            let mut command = target.command;
            if let RunCommand::Human {
                value: ref mut slot,
                ..
            } = command
            {
                *slot = value;
            }
            let record = host
                .runtime
                .enqueue_work_action(ManagedAction {
                    command_id,
                    run_id: root_id.clone(),
                    command,
                })
                .await?;
            host.wake.notify_one();
            Ok(json!({
                "action": "human",
                "run_id": root_id,
                "gate_id": gate_id,
                "command_id": record.action.command_id,
                "record": record,
            }))
        }
        RunControlAction::RetryModel => {
            let ticket_id = input.ticket_id.as_deref().ok_or_else(|| {
                HostError::Invalid("run.control action=retry_model requires ticket_id".into())
            })?;
            if !valid_short_id(ticket_id, "rtk") {
                return Err(HostError::NotFound);
            }
            if input.idempotency_key.is_some()
                && let Some(existing) = host.runtime_queries().managed_action(&command_id).await?
            {
                if existing.action.run_id != root_id {
                    return Err(HostError::Control(ControlError::CommandConflict));
                }
                if let RunCommand::Control {
                    control: RunControlCommand::RetryModel(cmd),
                } = &existing.action.command
                {
                    if retry_ticket_short_id(&cmd.ticket)? != ticket_id {
                        return Err(HostError::Control(ControlError::CommandConflict));
                    }
                    return Ok(json!({
                        "action": "retry_model",
                        "run_id": root_id,
                        "ticket_id": ticket_id,
                        "command_id": existing.action.command_id,
                        "record": existing,
                    }));
                }
                return Err(HostError::Control(ControlError::CommandConflict));
            }
            check_optional_work_revision(
                host.runtime_queries(),
                &root_id,
                input.work_id.as_deref(),
                input.expected_revision,
            )
            .await?;
            let ticket = match host.supervisor.root_model_retry_ticket(&root_id).await {
                Ok(Some(ticket)) => ticket,
                Ok(None) | Err(nofy_agent_runtime::Error::Checkpoint(_)) => {
                    return Err(HostError::NotFound);
                }
                Err(err) => return Err(err.into()),
            };
            if retry_ticket_short_id(&ticket)? != ticket_id {
                return Err(HostError::NotFound);
            }
            if caller.is_some() {
                let target_work_id = input.work_id.as_deref().unwrap_or(&root_id);
                let node = host
                    .runtime_queries()
                    .work_inspect(&root_id, target_work_id)
                    .await?
                    .ok_or(HostError::NotFound)?;
                let expected_revision = match input.expected_revision {
                    Some(rev) => rev.as_canonical_string(),
                    None => node.revision,
                };
                let receipt = host
                    .runtime
                    .apply_work_control(
                        &root_id,
                        &root_id,
                        WorkCommand {
                            work_id: target_work_id.to_owned(),
                            command_id: command_id.clone(),
                            expected_revision,
                            action: WorkAction::RetryModel {
                                ticket: RunControlCommand::RetryModel(ModelRetryCommand {
                                    command_id,
                                    ticket,
                                }),
                            },
                        },
                        caller.map(|caller| caller.into_proof()),
                    )
                    .await?;
                host.wake.notify_one();
                return Ok(receipt);
            }
            let command = RunCommand::Control {
                control: RunControlCommand::RetryModel(ModelRetryCommand {
                    command_id: command_id.clone(),
                    ticket,
                }),
            };
            let record = host
                .runtime
                .enqueue_work_action(ManagedAction {
                    command_id,
                    run_id: root_id.clone(),
                    command,
                })
                .await?;
            host.wake.notify_one();
            Ok(json!({
                "action": "retry_model",
                "run_id": root_id,
                "ticket_id": ticket_id,
                "command_id": record.action.command_id,
                "record": record,
            }))
        }
        RunControlAction::Reconcile => {
            let kind = input.reconcile_kind.ok_or_else(|| {
                HostError::Invalid("run.control action=reconcile requires reconcile_kind".into())
            })?;
            let receipt_obj = input.receipt.ok_or_else(|| {
                HostError::Invalid("run.control action=reconcile requires receipt".into())
            })?;
            check_optional_work_revision(
                host.runtime_queries(),
                &root_id,
                input.work_id.as_deref(),
                input.expected_revision,
            )
            .await?;
            let receipt_val = Value::Object(receipt_obj.0);
            let command = match kind {
                ReconcileKind::Model => RunCommand::ReconcileModel {
                    receipt: Box::new(
                        serde_json::from_value(receipt_val)
                            .map_err(|e| HostError::Invalid(e.to_string()))?,
                    ),
                },
                ReconcileKind::Hook => RunCommand::ReconcileHook {
                    receipt: serde_json::from_value(receipt_val)
                        .map_err(|e| HostError::Invalid(e.to_string()))?,
                },
                ReconcileKind::RootTool => RunCommand::ReconcileRootTool {
                    receipt: serde_json::from_value(receipt_val)
                        .map_err(|e| HostError::Invalid(e.to_string()))?,
                },
                ReconcileKind::Child => RunCommand::ReconcileChild {
                    receipt: serde_json::from_value(receipt_val)
                        .map_err(|e| HostError::Invalid(e.to_string()))?,
                },
            };
            let record = host
                .runtime
                .enqueue_work_action(ManagedAction {
                    command_id,
                    run_id: root_id.clone(),
                    command,
                })
                .await?;
            host.wake.notify_one();
            Ok(json!({
                "action": "reconcile",
                "reconcile_kind": kind,
                "run_id": root_id,
                "command_id": record.action.command_id,
                "record": record,
            }))
        }
        RunControlAction::AmendBudget => {
            let limits_obj = input.limits.ok_or_else(|| {
                HostError::Invalid("run.control action=amend_budget requires limits".into())
            })?;
            check_optional_work_revision(
                host.runtime_queries(),
                &root_id,
                input.work_id.as_deref(),
                input.expected_revision,
            )
            .await?;
            let limits: BudgetLimits = serde_json::from_value(Value::Object(limits_obj.0))
                .map_err(|e| HostError::Invalid(e.to_string()))?;
            let record = host
                .runtime
                .enqueue_work_action(ManagedAction {
                    command_id,
                    run_id: root_id.clone(),
                    command: RunCommand::AmendBudget {
                        limits,
                        profile_identity: input.profile_identity,
                    },
                })
                .await?;
            host.wake.notify_one();
            Ok(json!({
                "action": "amend_budget",
                "run_id": root_id,
                "command_id": record.action.command_id,
                "record": record,
            }))
        }
        RunControlAction::Abandon => {
            let reason = input.reason.ok_or_else(|| {
                HostError::Invalid("run.control action=abandon requires reason".into())
            })?;
            check_optional_work_revision(
                host.runtime_queries(),
                &root_id,
                input.work_id.as_deref(),
                input.expected_revision,
            )
            .await?;
            let record = host
                .runtime
                .enqueue_work_action(ManagedAction {
                    command_id,
                    run_id: root_id.clone(),
                    command: RunCommand::Abandon {
                        reason,
                        acknowledge_unresolved: input.acknowledge_unresolved.unwrap_or(false),
                    },
                })
                .await?;
            host.wake.notify_one();
            Ok(json!({
                "action": "abandon",
                "run_id": root_id,
                "command_id": record.action.command_id,
                "record": record,
            }))
        }
    }
}

async fn stream_http(
    State(host): State<KernelHost>,
    axum::Extension(limiter): axum::Extension<Arc<RunStreamLimiter>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(page): Query<EventPage>,
) -> Result<Response> {
    host.auth.require(&headers, Scope::Read)?;
    let root_id = resolve_root_id(host.runtime_queries(), &id).await?;
    managed(host.runtime_queries(), &root_id).await?;
    let after = page.resume_after(&headers)?;
    let permit = limiter.try_acquire(&root_id)?;
    Ok(
        build_run_stream(host, root_id, page, after, permit, MAX_RUN_STREAM_LIFETIME)?
            .into_response(),
    )
}

fn build_run_stream(
    host: KernelHost,
    id: String,
    page: EventPage,
    after: u64,
    permit: RunStreamPermit,
    max_lifetime: Duration,
) -> Result<Sse<impl futures::Stream<Item = std::result::Result<Event, Infallible>>>> {
    let mut changes = host.runtime.watch_run(&id)?;
    let frames = async_stream::stream! {
        let _permit = permit;
        let deadline = tokio::time::Instant::now() + max_lifetime;
        let mut after = after;
        loop {
            if tokio::time::Instant::now() >= deadline {
                return;
            }
            let observed = *changes.borrow_and_update();
            let events = tokio::select! {
                biased;
                _ = host.stop.cancelled() => return,
                _ = tokio::time::sleep_until(deadline) => return,
                result = nofy_agent_runtime::events::read_history_page(&host.runtime, &id, after, page.limit) => result,
            };
            match events {
                Ok(events) => {
                    if events.is_empty() {
                        if *changes.borrow_and_update() == observed {
                            loop {
                                tokio::select! {
                                    biased;
                                    _ = host.stop.cancelled() => return,
                                    _ = tokio::time::sleep_until(deadline) => return,
                                    result = changes.changed() => {
                                        if result.is_err() {
                                            return;
                                        }
                                    }
                                }
                                if *changes.borrow_and_update() != observed {
                                    break;
                                }
                            }
                        }
                        let batch_until = deadline
                            .min(tokio::time::Instant::now() + Duration::from_millis(100));
                        tokio::select! {
                            biased;
                            _ = host.stop.cancelled() => return,
                            _ = tokio::time::sleep_until(batch_until) => {},
                        }
                        continue;
                    }
                    for event in events {
                        match serde_json::to_string(&event) {
                            Ok(data) => {
                                after = event.cursor;
                                yield Ok::<_, Infallible>(
                                    Event::default()
                                        .id(after.to_string())
                                        .event("runtime")
                                        .data(data),
                                );
                            }
                            Err(_) => {
                                yield Ok(Event::default().event("error").data(json!({
                                    "error":{"code":"unavailable","message":"committed event could not be serialized","details":{"origin":"observer_stream","reason":"history_encoding","last_cursor":after.to_string()}}
                                }).to_string()));
                                return;
                            }
                        }
                    }
                }
                Err(error) => {
                    // Reuse the canonical Host error projection (typed storage,
                    // conflicts etc.) without confusing observation with run execution.
                    let response = HostError::from(error).into_response();
                    let mut diagnostic = match axum::body::to_bytes(response.into_body(), 64 * 1024).await {
                        Ok(bytes) => serde_json::from_slice::<Value>(&bytes).ok(),
                        Err(_) => None,
                    }.unwrap_or_else(|| json!({"error":{"code":"unavailable","message":"committed event history could not be read"}}));
                    if let Some(err) = diagnostic.get_mut("error").and_then(Value::as_object_mut) {
                        let detail = err.entry("details").or_insert_with(|| json!({}));
                        if let Some(detail) = detail.as_object_mut() {
                            detail.insert("origin".into(), json!("observer_stream"));
                            detail.insert("last_cursor".into(), json!(after.to_string()));
                        }
                    }
                    yield Ok(Event::default().event("error").data(diagnostic.to_string()));
                    return;
                }
            }
        }
    };
    Ok(Sse::new(frames).keep_alive(KeepAlive::new().interval(Duration::from_secs(10))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{auth::Authorizer, native};
    use axum::response::IntoResponse;
    use futures::StreamExt;
    use nofy_agent_runtime::{
        Model, ModelRequest, ModelResponse, RunContext,
        credentials::EnvironmentCredentials,
        registry::{InstanceFactory, ModuleInstance},
    };

    struct DummyModel;

    #[async_trait::async_trait]
    impl Model for DummyModel {
        async fn complete(
            &self,
            _: ModelRequest,
            _: &RunContext,
        ) -> std::result::Result<ModelResponse, nofy_agent_runtime::Error> {
            Ok(ModelResponse {
                output: "ok".into(),
                ..Default::default()
            })
        }
    }

    async fn test_host_with_run(run_id: &str) -> (tempfile::TempDir, KernelHost, String) {
        let dir = tempfile::tempdir().unwrap();
        let token = "run-stream-fixture-000000000000000001".to_string();
        let mut registry = native::registry(Arc::new(
            EnvironmentCredentials::new("runs", "NOFY_RUNS_FIXTURE_").unwrap(),
        ))
        .unwrap();
        registry
            .register_factory(Arc::new(InstanceFactory::new(
                "test.dummy_model",
                "1",
                ModuleInstance::Model(Arc::new(DummyModel)),
            )))
            .unwrap();
        let auth = Authorizer::new(vec![(
            token.clone(),
            [Scope::Read, Scope::Execute, Scope::Publish].into(),
        )])
        .unwrap();
        let host = KernelHost::builder(dir.path().join("state"), auth)
            .with_registry(registry)
            .build()
            .await
            .unwrap();
        let document: SystemDocument = serde_json::from_value(json!({
            "schema_version": 1,
            "name": "sse-test",
            "modules": [
                {
                    "reference": { "id": "model", "version": "1" },
                    "factory": "test.dummy_model",
                    "config": {}
                },
                {
                    "reference": { "id": "prompt", "version": "1" },
                    "factory": "prompt.static",
                    "config": { "text": "hello" }
                }
            ],
            "programs": {
                "main": {
                    "kind": "agent",
                    "definition": {
                        "name": "runtime-main",
                        "model": { "id": "model", "version": "1" },
                        "prompt": { "id": "prompt", "version": "1" }
                    }
                }
            }
        }))
        .unwrap();
        let compiled = SystemFile::Source(document)
            .prepare(&host.registry)
            .unwrap();
        let request = ManagedRunRequest {
            approval_mode: None,
            run_id: run_id.into(),
            thread_id: format!("thread-{run_id}"),
            system: "sse-test".into(),
            release: compiled.bundle.digest.clone(),
            program: "main".into(),
            input: Some(
                serde_json::from_value(json!({"text": "hello", "attachments": []})).unwrap(),
            ),
            parameters: None,
        };
        host.supervisor
            .submit_managed(request, &compiled)
            .await
            .unwrap();
        (dir, host, token)
    }

    #[tokio::test]
    async fn queued_mailbox_uses_accepted_agent_identity_not_program_alias() {
        let (_dir, host, _) = test_host_with_run("mail-before-worker").await;
        let store = host.runtime_queries();
        assert!(
            store
                .execution_record("mail-before-worker")
                .await
                .unwrap()
                .is_none()
        );
        let managed = managed(store, "mail-before-worker").await.unwrap();
        assert_eq!(managed.request.program, "main");
        let address = root_input_address(store, "mail-before-worker", None, None)
            .await
            .unwrap();
        assert_eq!(address.agent, "runtime-main");
        assert_eq!(address.thread_id, "thread-mail-before-worker");
        assert_eq!(address.root_run_id, "mail-before-worker");
        assert_eq!(address.run_id, address.root_run_id);
    }

    #[test]
    fn short_id_validation_and_determinism() {
        let req = ApprovalRequest {
            run_id: "r1".into(),
            thread_id: "t1".into(),
            step: 1,
            call: ToolCall {
                id: "c1".into(),
                name: "read".into(),
                arguments: json!({"x": 1}),
            },
            policy_id: None,
        };
        let id1 = approval_short_id(&req).unwrap();
        let id2 = approval_short_id(&req).unwrap();
        assert_eq!(id1, id2);
        assert!(valid_short_id(&id1, "apr"));
        assert!(!valid_short_id(&id1, "hum"));
        assert!(!valid_short_id("apr_ZZZZZZZZZZZZZZZZ", "apr"));
        assert!(!valid_short_id("apr_1234", "apr"));
    }

    #[test]
    fn run_stream_limiter_enforces_per_run_and_global_limits_and_cleans_up() {
        let limiter = Arc::new(RunStreamLimiter::new(5, 2));
        let p1 = limiter.try_acquire("run-a").unwrap();
        let p2 = limiter.try_acquire("run-a").unwrap();
        let err = limiter.try_acquire("run-a").err().unwrap();
        assert_eq!(
            err.into_response().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );

        let p3 = limiter.try_acquire("run-b").unwrap();
        let p4 = limiter.try_acquire("run-b").unwrap();
        let p5 = limiter.try_acquire("run-c").unwrap();
        let global_err = limiter.try_acquire("run-d").err().unwrap();
        assert_eq!(
            global_err.into_response().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );

        drop(p1);
        let p6 = limiter.try_acquire("run-a").unwrap();
        drop((p2, p3, p4, p5, p6));

        let counts = limiter.state.lock().unwrap();
        assert_eq!(counts.total, 0);
        assert!(counts.per_run.is_empty());
    }

    #[tokio::test]
    async fn run_stream_http_rejects_excess_connections_and_respects_max_lifetime() {
        let (_dir, host, token) = test_host_with_run("sse-cap-run").await;

        let limiter = Arc::new(RunStreamLimiter::new(4, 1));
        let permit = limiter.try_acquire("sse-cap-run").unwrap();
        assert!(limiter.try_acquire("sse-cap-run").is_err());
        let page: EventPage = serde_json::from_value(json!({})).unwrap();
        let response = build_run_stream(
            host.clone(),
            "sse-cap-run".into(),
            page,
            0,
            permit,
            Duration::from_millis(80),
        )
        .unwrap()
        .into_response();
        let mut body = response.into_body().into_data_stream();
        let ended = tokio::time::timeout(Duration::from_secs(2), body.next())
            .await
            .expect("stream must close after max_lifetime");
        assert!(ended.is_none());
        drop(body);
        assert!(
            limiter.try_acquire("sse-cap-run").is_ok(),
            "permit must be released after max_lifetime expiry"
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let stop = tokio_util::sync::CancellationToken::new();
        let shutdown = stop.clone();
        let router = host.router();
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async move { shutdown.cancelled().await })
                .await
                .unwrap();
        });

        let client = reqwest::Client::new();
        let mut open_streams = Vec::new();
        for _ in 0..MAX_STREAMS_PER_RUN {
            let resp = client
                .get(format!("{url}/api/v1/runs/sse-cap-run/stream"))
                .bearer_auth(&token)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            open_streams.push(resp);
        }

        let rejected = client
            .get(format!("{url}/api/v1/runs/sse-cap-run/stream"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::SERVICE_UNAVAILABLE);

        open_streams.pop();
        let reopened = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let resp = client
                    .get(format!("{url}/api/v1/runs/sse-cap-run/stream"))
                    .bearer_auth(&token)
                    .send()
                    .await
                    .unwrap();
                if resp.status() == StatusCode::OK {
                    break resp;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("dropping a stream must release a run SSE slot");
        assert_eq!(reopened.status(), StatusCode::OK);

        drop(reopened);
        drop(open_streams);
        host.shutdown();
        stop.cancel();
        server.await.unwrap();
    }

    #[test]
    fn human_gate_short_id_distinguishes_parallel_targets_with_identical_requests() {
        let cmd_a = RunCommand::Human {
            target_run_id: "child-branch-a".into(),
            workflow_path: vec![],
            expected_request: json!({ "question": "proceed?" }),
            value: Value::Null,
        };
        let cmd_a_answered = RunCommand::Human {
            target_run_id: "child-branch-a".into(),
            workflow_path: vec![],
            expected_request: json!({ "question": "proceed?" }),
            value: json!(true),
        };
        let cmd_b = RunCommand::Human {
            target_run_id: "child-branch-b".into(),
            workflow_path: vec![],
            expected_request: json!({ "question": "proceed?" }),
            value: Value::Null,
        };

        let id_a = human_gate_short_id_from_command("root-run", &cmd_a).unwrap();
        let id_a_answered = human_gate_short_id_from_command("root-run", &cmd_a_answered).unwrap();
        let id_b = human_gate_short_id_from_command("root-run", &cmd_b).unwrap();

        assert!(valid_short_id(&id_a, "hum"), "{id_a}");
        assert!(valid_short_id(&id_b, "hum"), "{id_b}");
        assert_eq!(
            id_a, id_a_answered,
            "answered replay command must hash to the same hum_* short ID"
        );
        assert_ne!(
            id_a, id_b,
            "distinct target_run_id branches with identical request must produce distinct hum_* IDs"
        );
    }
}
