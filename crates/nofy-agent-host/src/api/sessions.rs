//! Session lifecycle routes (`session.{send,list,inspect,branch,mutate}`) and
//! workspace invalidation SSE stream (`GET /api/v1/workspace/changes`).

use super::*;
use axum::response::sse::{Event, KeepAlive, Sse};
use nofy_agent_runtime::{
    InputPart,
    control::ControlError,
    interjection::PendingInterjection,
    registry::ModuleRef,
    session_policy::Frozen,
    supervisor::{ApprovalMode, jobs::*},
};
use nofy_protocol::{
    ExactU64, JsonAny, PinModeDto, PolicySelectionDto, SessionBranchInput, SessionInspectView,
    SessionMutateAction, SessionSendInput,
};
use std::{
    collections::BTreeMap,
    convert::Infallible,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

const MAX_WORKSPACE_STREAMS: usize = 64;
const MAX_WORKSPACE_STREAM_LIFETIME: Duration = Duration::from_secs(3600);
const WORKSPACE_COALESCE_WINDOW: Duration = Duration::from_millis(100);

struct WorkspaceStreamLimiter {
    max_streams: usize,
    active: AtomicUsize,
}

struct WorkspaceStreamPermit {
    limiter: Arc<WorkspaceStreamLimiter>,
}

impl WorkspaceStreamLimiter {
    fn new(max_streams: usize) -> Self {
        Self {
            max_streams,
            active: AtomicUsize::new(0),
        }
    }

    fn try_acquire(self: &Arc<Self>) -> Result<WorkspaceStreamPermit> {
        let mut current = self.active.load(Ordering::Acquire);
        loop {
            if current >= self.max_streams {
                return Err(HostError::Unavailable(
                    "too many concurrent workspace change streams".into(),
                ));
            }
            match self.active.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Ok(WorkspaceStreamPermit {
                        limiter: self.clone(),
                    });
                }
                Err(observed) => current = observed,
            }
        }
    }
}

impl Drop for WorkspaceStreamPermit {
    fn drop(&mut self) {
        self.limiter.active.fetch_sub(1, Ordering::Release);
    }
}

pub(super) fn router() -> Router<KernelHost> {
    let changes_limiter = Arc::new(WorkspaceStreamLimiter::new(MAX_WORKSPACE_STREAMS));
    Router::new()
        .route(
            "/api/v1/workspace/changes",
            get(changes).layer(axum::Extension(changes_limiter)),
        )
        .route("/api/v1/sessions/send", post(send))
        .route("/api/v1/sessions", get(list))
        .route("/api/v1/sessions/{id}", get(inspect))
        .route("/api/v1/sessions/branch", post(branch))
        .route("/api/v1/sessions/{id}/mutate", post(mutate))
}

async fn changes(
    State(host): State<KernelHost>,
    axum::Extension(limiter): axum::Extension<Arc<WorkspaceStreamLimiter>>,
    headers: HeaderMap,
) -> Result<Response> {
    host.auth.require(&headers, Scope::Read)?;
    let permit = limiter.try_acquire()?;
    Ok(build_workspace_stream(
        host,
        permit,
        WORKSPACE_COALESCE_WINDOW,
        MAX_WORKSPACE_STREAM_LIFETIME,
    )
    .into_response())
}

fn build_workspace_stream(
    host: KernelHost,
    permit: WorkspaceStreamPermit,
    coalesce_window: Duration,
    max_lifetime: Duration,
) -> Sse<impl futures::Stream<Item = std::result::Result<Event, Infallible>>> {
    let mut changes = host.runtime.observe_workspace();
    let frames = async_stream::stream! {
        let _permit = permit;
        let deadline = tokio::time::Instant::now() + max_lifetime;
        let mut previous = *changes.borrow_and_update();
        // This stream carries invalidations. Every connection reconciles from
        // authoritative reads, so invalidations need no independent replay log.
        yield Ok::<_, Infallible>(
            Event::default()
                .event("workspace")
                .data(r#"{"sessions":true,"runs":true}"#),
        );
        loop {
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::select! {
                biased;
                _ = host.stop.cancelled() => break,
                _ = tokio::time::sleep_until(deadline) => break,
                result = changes.changed() => {
                    if result.is_err() {
                        break;
                    }
                }
            }
            let coalesce_until = deadline.min(tokio::time::Instant::now() + coalesce_window);
            tokio::select! {
                biased;
                _ = host.stop.cancelled() => break,
                _ = tokio::time::sleep_until(coalesce_until) => {},
            }
            let current = *changes.borrow_and_update();
            let sessions = previous.sessions != current.sessions;
            let runs = previous.runs != current.runs;
            previous = current;
            if sessions || runs {
                yield Ok(
                    Event::default()
                        .event("workspace")
                        .data(json!({ "sessions": sessions, "runs": runs }).to_string()),
                );
            }
        }
    };
    Sse::new(frames).keep_alive(KeepAlive::new().interval(Duration::from_secs(10)))
}

pub(super) async fn load_system(
    host: &KernelHost,
    release: &str,
) -> Result<nofy_agent_runtime::system::CompiledSystem> {
    let bundle = host.control.export(release).await?;
    let registry = host.registry.clone();
    Ok(
        tokio::task::spawn_blocking(move || bundle.restore(&registry))
            .await
            .map_err(|e| HostError::Unavailable(e.to_string()))??,
    )
}

pub(super) async fn session_state(host: &KernelHost, id: &str) -> Result<SessionState> {
    host.runtime_queries()
        .session_state(id)
        .await?
        .ok_or(HostError::NotFound)
}

pub(super) fn same_id(route: &str, body: &str) -> Result<()> {
    if route != body {
        return Err(HostError::Invalid(
            "path and request body identity differ".into(),
        ));
    }
    Ok(())
}

pub(super) fn parse_message(
    text: Option<String>,
    attachments: Option<Vec<JsonAny>>,
) -> Result<Option<PendingInterjection<InputPart>>> {
    if text.is_none() && attachments.is_none() {
        return Ok(None);
    }
    let parts = attachments
        .unwrap_or_default()
        .into_iter()
        .map(|item| item.0)
        .collect::<Vec<_>>();
    let payload = json!({
        "text": text.unwrap_or_default(),
        "attachments": parts,
    });
    let parsed: PendingInterjection<InputPart> =
        serde_json::from_value(payload).map_err(|e| HostError::Invalid(e.to_string()))?;
    Ok(Some(parsed))
}

pub(super) fn parse_approval_mode(raw: Option<String>) -> Result<Option<ApprovalMode>> {
    match raw {
        None => Ok(None),
        Some(value) => serde_json::from_value(Value::String(value))
            .map(Some)
            .map_err(|_| HostError::Invalid("invalid approval_mode".into())),
    }
}

fn exact_u64(value: &str) -> Result<u64> {
    ExactU64::parse_canonical(value)
        .map(ExactU64::value)
        .map_err(|err| match err {
            nofy_protocol::ExactU64Error::NonCanonical => {
                HostError::Invalid("noncanonical session version/cursor".into())
            }
            _ => HostError::Invalid("invalid exact session version/cursor".into()),
        })
}

fn project_session_state(state: SessionState) -> Result<Value> {
    let native: SessionView = serde_json::from_str(&state.native_view_json)
        .map_err(|e| HostError::Unavailable(format!("invalid session view: {e}")))?;
    Ok(json!({
        "session_id": state.session_id,
        "revision": state.session_revision,
        "session_revision": state.session_revision,
        "policy_revision": state.policy_revision,
        "display_name": state.display_name,
        "labels": state.labels,
        "lifecycle": state.lifecycle,
        "archived": state.archived,
        "busy": state.busy,
        "has_queued_input": state.has_queued_input,
        "root_run_id": state.root_run_id,
        "budget_root_run_id": state.budget_root_run_id,
        "thread_id": state.thread_id,
        "system": state.system,
        "program": state.program,
        "release": state.release,
        "agent_name": native.session.agent_name,
        "pin_mode": native.session.pin_mode,
        "created_at_ms": native.session.created_at_ms,
        "active_run_id": state.active_run_id,
        "policy": state.policy,
    }))
}

fn project_session_receipt(receipt: SessionReceipt) -> Result<Value> {
    let session = receipt.session.map(project_session_state).transpose()?;
    Ok(json!({
        "session_id": receipt.session_id,
        "command_id": receipt.command_id,
        "operation": receipt.operation,
        "request_digest": receipt.request_digest,
        "phase": receipt.phase,
        "revision": receipt.session_revision,
        "session_revision": receipt.session_revision,
        "policy_revision": receipt.policy_revision,
        "session": session,
        "run_id": receipt.run_id,
        "error": receipt.error,
    }))
}

async fn send(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Json(input): Json<SessionSendInput>,
) -> Result<Json<Value>> {
    host.auth.require(&headers, Scope::Execute)?;
    let command_id = input
        .idempotency_key
        .clone()
        .unwrap_or_else(|| format!("send-{}", uuid::Uuid::now_v7()));
    let session_id = match &input.session_id {
        Some(id) => id.clone(),
        None => match &input.idempotency_key {
            Some(key) => deterministic_id("sess", "nofy.session.send.id/v1", key)?,
            None => format!("sess-{}", uuid::Uuid::now_v7()),
        },
    };

    // If this idempotency key already belongs to a prior session start, route to
    // the start path so idempotent retry replays (or detects payload conflicts)
    // instead of attempting to append a second turn.
    let prior_op = if input.idempotency_key.is_some() {
        host.runtime_queries()
            .session_command_receipt(&session_id, &command_id)
            .await?
            .map(|r| r.operation)
    } else {
        None
    };

    let existing = if prior_op.as_deref() == Some("session.start") {
        None
    } else {
        host.runtime_queries().session_state(&session_id).await?
    };

    if let Some(current) = existing {
        let message = parse_message(input.text, input.attachments)?.ok_or_else(|| {
            HostError::Invalid("continuing a session requires text or attachments".into())
        })?;
        let run_id = match input.run_id {
            Some(id) => id,
            None => match &input.idempotency_key {
                Some(key) => deterministic_id("run", "nofy.session.turn.run/v1", key)?,
                None => format!("run-{}", uuid::Uuid::now_v7()),
            },
        };
        let command = SessionTurnRequest {
            command_id: command_id.clone(),
            source_run_id: None,
            expected_source_revision: 0,
            turn: SessionTurnInput::New {
                run_id: run_id.clone(),
                input: message,
            },
        };
        if let Some(expected_rev) = input.expected_revision
            && prior_op.is_none()
        {
            let actual = exact_u64(&current.session_revision)?;
            if expected_rev.value() != actual {
                return Err(HostError::Control(ControlError::Conflict {
                    expected: Some(expected_rev.value()),
                    actual: Some(actual),
                }));
            }
        }

        let mut target_system = None;
        let mut _admitted_guard = None;
        if prior_op.is_none()
            && let Some(view) = host.runtime_queries().session(&session_id).await?
        {
            let desired_release = match &view.session.pin_mode {
                SessionPinMode::FollowActive => host
                    .control
                    .inspect()
                    .await?
                    .and_then(|catalog| catalog.data.active.get(&view.session.system).cloned())
                    .map(|active| active.release),
                SessionPinMode::Pinned { release } => Some(release.clone()),
            };
            let latest_release = host
                .runtime_queries()
                .session_latest_release(&session_id)
                .await?
                .unwrap_or_else(|| view.session.release.clone());
            if let Some(release) = desired_release
                && release != latest_release
            {
                let compiled = load_system(&host, &release).await?;
                if let Ok(program) = compiled.program(&view.session.program) {
                    _admitted_guard = Some(
                        host.admit(extension::AdmissionTarget::Program(program))
                            .await?,
                    );
                }
                target_system = Some(compiled);
            }
        }

        let receipt = host
            .supervisor
            .submit_session_turn(
                &session_id,
                command,
                input.expected_revision.map(ExactU64::value),
                target_system.as_ref(),
            )
            .await?;
        host.wake.notify_one();
        let mut out = project_session_receipt(receipt)?;
        let turn_binding = if out.get("phase").and_then(Value::as_str) == Some("rejected") {
            Value::Null
        } else {
            binding_native(&host, &session_id, &run_id).await?
        };
        if let Some(obj) = out.as_object_mut() {
            obj.insert("created".into(), json!(false));
            obj.insert("binding".into(), turn_binding);
        }
        return Ok(Json(out));
    }

    // Start a brand-new session.
    if let Some(expected_rev) = input.expected_revision
        && expected_rev.value() != 0
        && prior_op.is_none()
    {
        return Err(HostError::Control(ControlError::Conflict {
            expected: Some(expected_rev.value()),
            actual: None,
        }));
    }
    let (system_name, release, program, compiled) = if prior_op.as_deref() == Some("session.start")
    {
        let stored = host
            .runtime_queries()
            .session_command_request(&session_id, &command_id)
            .await?
            .ok_or_else(|| {
                HostError::Unavailable("original session command request missing".into())
            })?;
        let start: SessionStart = serde_json::from_value(stored).map_err(|_| {
            HostError::Unavailable("original session command request malformed".into())
        })?;
        let frozen: ManagedRunRequest = serde_json::from_str(&start.request_json)
            .map_err(|_| HostError::Unavailable("original session target malformed".into()))?;
        if input.expected_revision.is_some_and(|rev| rev.value() != 0) {
            return Err(HostError::Control(ControlError::CommandConflict));
        }
        (
            input.system.unwrap_or(frozen.system),
            input.release.unwrap_or(frozen.release),
            input.program.unwrap_or(frozen.program),
            None,
        )
    } else {
        let (system, release, program, compiled) =
            releases::resolve_run_target(&host, input.system, input.release, input.program).await?;
        (system, release, program, Some(compiled))
    };
    let run_id = match input.run_id {
        Some(id) => id,
        None => match &input.idempotency_key {
            Some(key) => deterministic_id("run", "nofy.session.start.run/v1", key)?,
            None => format!("run-{}", uuid::Uuid::now_v7()),
        },
    };
    let thread_id = input
        .thread_id
        .unwrap_or_else(|| format!("thread-{session_id}"));
    let message = parse_message(input.text, input.attachments)?;
    let approval_mode = parse_approval_mode(input.approval_mode)?;
    let root = ManagedRunRequest {
        approval_mode,
        run_id,
        thread_id,
        system: system_name,
        release,
        program: program.clone(),
        input: message,
        parameters: input.parameters.map(|v| v.0),
    };
    let request_json =
        serde_json::to_string(&root).map_err(|e| HostError::Invalid(e.to_string()))?;
    let start_req = SessionStart {
        session_id,
        command_id,
        expected_session_revision: (),
        request_json,
        labels: input.labels.unwrap_or_default(),
    };
    if let Some(receipt) = host.supervisor.replay_session_start(&start_req).await? {
        let mut out = project_session_receipt(receipt)?;
        if let Some(obj) = out.as_object_mut() {
            obj.insert("created".into(), json!(false));
        }
        return Ok(Json(out));
    }
    let compiled =
        compiled.ok_or_else(|| HostError::Unavailable("missing prepared session target".into()))?;
    let _admitted = host
        .admit(extension::AdmissionTarget::Program(
            compiled.program(&program)?,
        ))
        .await?;
    let receipt = host.supervisor.start_session(start_req, &compiled).await?;
    host.wake.notify_one();
    let mut out = project_session_receipt(receipt)?;
    if let Some(obj) = out.as_object_mut() {
        obj.insert("created".into(), json!(true));
    }
    Ok(Json(out))
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SessionListQuery {
    after: String,
    #[serde(deserialize_with = "empty_str_as_none_usize")]
    limit: Option<usize>,
    #[serde(deserialize_with = "empty_str_as_none_bool")]
    include_archived: Option<bool>,
}

async fn list(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Query(query): Query<SessionListQuery>,
) -> Result<Json<Value>> {
    host.auth.require(&headers, Scope::Read)?;
    let limit = query.limit.unwrap_or(100);
    let include_archived = query.include_archived.unwrap_or(false);
    let rows = host
        .runtime_queries()
        .session_states(&query.after, limit, include_archived)
        .await?;
    let projected = host.runtime_queries().project_session_titles(rows).await?;
    let next_cursor = (projected.len() == limit)
        .then(|| projected.last().map(|s| s.session_id.clone()))
        .flatten();
    let sessions = projected
        .into_iter()
        .map(project_session_state)
        .collect::<Result<Vec<_>>>()?;
    Ok(Json(json!({
        "sessions": sessions,
        "next_cursor": next_cursor,
    })))
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SessionInspectQuery {
    #[serde(deserialize_with = "empty_str_as_none")]
    view: Option<String>,
    #[serde(deserialize_with = "empty_str_as_none")]
    after: Option<String>,
    #[serde(deserialize_with = "empty_str_as_none_usize")]
    limit: Option<usize>,
    #[serde(deserialize_with = "empty_str_as_none")]
    run_id: Option<String>,
    #[serde(deserialize_with = "empty_str_as_none")]
    command_id: Option<String>,
}

fn parse_session_view(raw: Option<&str>) -> Result<SessionInspectView> {
    match raw {
        None => Ok(SessionInspectView::Summary),
        Some(value) => serde_json::from_value(Value::String(value.to_owned()))
            .map_err(|_| HostError::Invalid(format!("invalid session inspect view: {value}"))),
    }
}

async fn inspect(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<SessionInspectQuery>,
) -> Result<Json<Value>> {
    host.auth.require(&headers, Scope::Read)?;
    let view = parse_session_view(query.view.as_deref())?;
    match view {
        SessionInspectView::Summary => {
            let session = session_state(&host, &id).await?;
            let mut projected = host
                .runtime_queries()
                .project_session_titles(vec![session])
                .await?;
            let item = projected.pop().ok_or(HostError::NotFound)?;
            Ok(Json(project_session_state(item)?))
        }
        SessionInspectView::Turns => {
            session_state(&host, &id).await?;
            let after = match query.after.as_deref() {
                Some(raw) => exact_u64(raw)?,
                None => 0,
            };
            let limit = query.limit.unwrap_or(100);
            let turns = host
                .runtime_queries()
                .session_turns(&id, after, limit)
                .await?;
            let next_cursor = (turns.len() == limit)
                .then(|| turns.last().map(|t| ExactU64::new(t.sequence)))
                .flatten();
            Ok(Json(json!({
                "session_id": id,
                "turns": turns,
                "next_cursor": next_cursor,
            })))
        }
        SessionInspectView::Tree => {
            session_state(&host, &id).await?;
            Ok(Json(host.runtime_queries().session_tree(&id).await?))
        }
        SessionInspectView::Policy => {
            let mut view = host
                .runtime_queries()
                .session_policy_view(&id)
                .await?
                .ok_or(HostError::NotFound)?;
            if let Some(obj) = view.as_object_mut()
                && let Some(raw) = obj
                    .remove("runtime_store_json")
                    .and_then(|v| v.as_str().map(str::to_owned))
            {
                let parsed: Value = serde_json::from_str(&raw).map_err(|e| {
                    HostError::Unavailable(format!("invalid runtime store metadata: {e}"))
                })?;
                obj.insert("runtime_store".into(), parsed);
            }
            Ok(Json(view))
        }
        SessionInspectView::Binding => {
            let run_id = query.run_id.as_deref().ok_or_else(|| {
                HostError::Invalid("session.inspect view=binding requires run_id".into())
            })?;
            Ok(Json(binding_native(&host, &id, run_id).await?))
        }
        SessionInspectView::Command => {
            let command_id = query.command_id.as_deref().ok_or_else(|| {
                HostError::Invalid("session.inspect view=command requires command_id".into())
            })?;
            let receipt = host
                .runtime_queries()
                .session_command_receipt(&id, command_id)
                .await?
                .ok_or(HostError::NotFound)?;
            Ok(Json(project_session_receipt(receipt)?))
        }
    }
}

async fn binding_native(host: &KernelHost, id: &str, run: &str) -> Result<Value> {
    session_state(host, id).await?;
    let native = host
        .runtime_queries()
        .session_turn_receipt(id, run)
        .await?
        .map(project_session_receipt)
        .transpose()?;
    let admission = host
        .runtime_queries()
        .session_policy_admission(id, run)
        .await?;
    if native.is_none() && admission.is_none() {
        return Err(HostError::NotFound);
    }
    Ok(json!({
        "session_id": id,
        "run_id": run,
        "session_revision": admission
            .as_ref()
            .and_then(|a| a.get("session_revision"))
            .and_then(Value::as_str)
            .unwrap_or("0"),
        "policy_revision": admission
            .as_ref()
            .and_then(|a| a.get("policy_revision"))
            .and_then(Value::as_str)
            .unwrap_or("0"),
        "native_admission": native,
        "policy_admission": admission,
    }))
}

async fn branch(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Json(input): Json<SessionBranchInput>,
) -> Result<Json<Value>> {
    host.auth.require(&headers, Scope::Execute)?;
    let command_id = input
        .idempotency_key
        .clone()
        .unwrap_or_else(|| format!("branch-{}", uuid::Uuid::now_v7()));
    let new_session_id = match &input.session_id {
        Some(id) => id.clone(),
        None => match &input.idempotency_key {
            Some(key) => deterministic_id("sess", "nofy.session.branch.id/v1", key)?,
            None => format!("sess-{}", uuid::Uuid::now_v7()),
        },
    };
    let new_run_id = match &input.run_id {
        Some(id) => id.clone(),
        None => match &input.idempotency_key {
            Some(key) => deterministic_id("run", "nofy.session.branch.run/v1", key)?,
            None => format!("run-{}", uuid::Uuid::now_v7()),
        },
    };
    let new_thread_id = input
        .thread_id
        .unwrap_or_else(|| format!("thread-{new_session_id}"));

    let prior_receipt = if input.idempotency_key.is_some() {
        host.runtime_queries()
            .session_command_receipt(&new_session_id, &command_id)
            .await?
    } else {
        None
    };

    let prior_fork: Option<SessionFork> = if prior_receipt.is_some() {
        let stored = host
            .runtime_queries()
            .session_command_request(&new_session_id, &command_id)
            .await?
            .ok_or_else(|| {
                HostError::Unavailable("original fork command request missing".into())
            })?;
        Some(
            serde_json::from_value(stored)
                .map_err(|_| HostError::Control(ControlError::CommandConflict))?,
        )
    } else {
        None
    };
    let source_state = if prior_fork.is_none() {
        Some(session_state(&host, &input.source_session_id).await?)
    } else {
        None
    };

    let expected_source_session_revision = match input.expected_revision {
        Some(rev) => {
            if prior_receipt.is_none() {
                let actual = exact_u64(
                    &source_state
                        .as_ref()
                        .ok_or(HostError::NotFound)?
                        .session_revision,
                )?;
                if rev.value() != actual {
                    return Err(HostError::Control(ControlError::Conflict {
                        expected: Some(rev.value()),
                        actual: Some(actual),
                    }));
                }
            }
            rev.as_canonical_string()
        }
        None => prior_fork
            .as_ref()
            .map(|f| f.source.expected_source_session_revision.clone())
            .or_else(|| source_state.as_ref().map(|s| s.session_revision.clone()))
            .ok_or(HostError::NotFound)?,
    };

    let source_run_id = match (input.source_run_id, prior_fork.as_ref()) {
        (Some(id), _) => id,
        (None, Some(fork)) => fork.source.source_run_id.clone(),
        (None, None) => {
            let source_state = source_state.as_ref().ok_or(HostError::NotFound)?;
            match source_state.active_run_id.clone() {
                Some(active) => active,
                None => {
                    let turns = host
                        .runtime_queries()
                        .session_turns(&input.source_session_id, 0, 256)
                        .await?;
                    turns
                        .last()
                        .map(|t| t.run_id.clone())
                        .unwrap_or_else(|| source_state.root_run_id.clone())
                }
            }
        }
    };
    let through_message = input
        .through_message
        .map(|v| {
            usize::try_from(v)
                .map_err(|_| HostError::Invalid("through_message out of range".into()))
        })
        .transpose()?;

    let (system, release, program) = if let Some(fork) = &prior_fork {
        let frozen: ManagedRunRequest = serde_json::from_str(&fork.start.request_json)
            .map_err(|_| HostError::Unavailable("original fork target malformed".into()))?;
        (frozen.system, frozen.release, frozen.program)
    } else {
        let source = source_state.as_ref().ok_or(HostError::NotFound)?;
        (
            source.system.clone(),
            source.release.clone(),
            source.program.clone(),
        )
    };
    let target_system = input.system.unwrap_or(system);
    let target_release = input.release.unwrap_or(release);
    let target_program = input.program.unwrap_or(program);
    let message = parse_message(input.text, input.attachments)?;

    let root = ManagedRunRequest {
        approval_mode: None,
        run_id: new_run_id,
        thread_id: new_thread_id,
        system: target_system,
        release: target_release.clone(),
        program: target_program.clone(),
        input: message,
        parameters: None,
    };
    let request_json =
        serde_json::to_string(&root).map_err(|e| HostError::Invalid(e.to_string()))?;

    let fork_req = SessionFork {
        start: SessionStart {
            session_id: new_session_id,
            command_id,
            expected_session_revision: (),
            request_json,
            labels: input.labels.unwrap_or_default(),
        },
        source: ForkSource {
            source_session_id: input.source_session_id,
            expected_source_session_revision,
            source_run_id,
            expected_source_revision: 0,
            through_message,
        },
    };

    if let Some(receipt) = host.supervisor.replay_session_fork(&fork_req).await? {
        return Ok(Json(project_session_receipt(receipt)?));
    }
    let compiled = load_system(&host, &target_release).await?;
    let _admitted = host
        .admit(extension::AdmissionTarget::Program(
            compiled.program(&target_program)?,
        ))
        .await?;
    let receipt = host.supervisor.fork_session(fork_req, &compiled).await?;
    host.wake.notify_one();
    Ok(Json(project_session_receipt(receipt)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionMutateWire {
    #[serde(default)]
    session_id: Option<String>,
    action: SessionMutateAction,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    clear_display_name: Option<bool>,
    #[serde(default)]
    labels: Option<BTreeMap<String, String>>,
    #[serde(default)]
    source_run_id: Option<String>,
    #[serde(default)]
    policy: Option<PolicySelectionDto>,
    #[serde(default)]
    pin_mode: Option<PinModeDto>,
    #[serde(default)]
    dry_run: Option<bool>,
    #[serde(default)]
    expected_revision: Option<ExactU64>,
    #[serde(default)]
    idempotency_key: Option<String>,
}

async fn selected_policy(host: &KernelHost, change: &SessionChange) -> Result<Option<Frozen>> {
    match change {
        SessionChange::Reconfigure { policy, .. } => {
            let source = load_system(host, &policy.release).await?;
            Ok(Some(Frozen::select(
                &source.bundle.lock.modules,
                &policy.module,
                &policy.release,
            )?))
        }
        _ => Ok(None),
    }
}

async fn mutate(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(wire): Json<SessionMutateWire>,
) -> Result<Json<Value>> {
    host.auth.require(&headers, Scope::Execute)?;
    if let Some(body_id) = &wire.session_id {
        same_id(&id, body_id)?;
    }
    let current = session_state(&host, &id).await?;
    let change = match wire.action {
        SessionMutateAction::Metadata => {
            let display_name = if wire.clear_display_name.unwrap_or(false) {
                Some(None)
            } else {
                wire.display_name.map(Some)
            };
            SessionChange::Metadata {
                display_name,
                labels: wire.labels,
            }
        }
        SessionMutateAction::Close => SessionChange::Close,
        SessionMutateAction::Reopen => SessionChange::Reopen,
        SessionMutateAction::Archive => SessionChange::Archive,
        SessionMutateAction::Unarchive => SessionChange::Unarchive,
        SessionMutateAction::Reconfigure => {
            host.auth.require(&headers, Scope::Read)?;
            let policy = wire.policy.ok_or_else(|| {
                HostError::Invalid("session.mutate action=reconfigure requires policy".into())
            })?;
            let source_run_id = wire
                .source_run_id
                .or_else(|| current.active_run_id.clone())
                .unwrap_or_else(|| current.root_run_id.clone());
            SessionChange::Reconfigure {
                source_run_id,
                expected_source_revision: "0".into(),
                policy: SessionPolicySelection {
                    release: policy.release,
                    module: ModuleRef {
                        id: policy.module.id,
                        version: policy.module.version,
                    },
                },
            }
        }
        SessionMutateAction::PinRelease => {
            let pin_mode = match wire.pin_mode.ok_or_else(|| {
                HostError::Invalid("session.mutate action=pin_release requires pin_mode".into())
            })? {
                PinModeDto::FollowActive => SessionPinMode::FollowActive,
                PinModeDto::Pinned { release } => SessionPinMode::Pinned { release },
            };
            SessionChange::SetPinMode { pin_mode }
        }
    };

    let command_id = wire
        .idempotency_key
        .clone()
        .unwrap_or_else(|| format!("mut-{}", uuid::Uuid::now_v7()));

    let prior = if wire.idempotency_key.is_some() {
        host.runtime_queries()
            .session_command_receipt(&id, &command_id)
            .await?
    } else {
        None
    };

    if !wire.dry_run.unwrap_or(false)
        && wire.expected_revision.is_none()
        && let Some(prev) = &prior
        && let Some(prev_rev_str) = &prev.session_revision
        && let Ok(prev_rev) = exact_u64(prev_rev_str)
    {
        for candidate in [prev_rev.saturating_sub(1), prev_rev] {
            let probe = SessionCommand {
                session_id: id.clone(),
                command_id: command_id.clone(),
                expected_session_revision: candidate.to_string(),
                change: change.clone(),
            };
            if let Ok(Some(old)) = host.supervisor.replay_session_command(&probe).await {
                return Ok(Json(project_session_receipt(old)?));
            }
        }
    }

    let expected_session_revision = match wire.expected_revision {
        Some(rev) => rev.as_canonical_string(),
        None => current.session_revision.clone(),
    };

    if wire.dry_run.unwrap_or(false) {
        let frozen = selected_policy(&host, &change).await?;
        let plan = host
            .supervisor
            .plan_session(
                SessionPlan {
                    session_id: id,
                    expected_session_revision,
                    change,
                },
                frozen,
            )
            .await?;
        return serde_json::to_value(plan)
            .map(Json)
            .map_err(|e| HostError::Unavailable(e.to_string()));
    }

    let request = SessionCommand {
        session_id: id.clone(),
        command_id,
        expected_session_revision,
        change,
    };
    if let Some(old) = host.supervisor.replay_session_command(&request).await? {
        return Ok(Json(project_session_receipt(old)?));
    }
    if let Some(expected_rev) = wire.expected_revision
        && prior.is_none()
    {
        let actual = exact_u64(&current.session_revision)?;
        if expected_rev.value() != actual {
            return Err(HostError::Control(ControlError::Conflict {
                expected: Some(expected_rev.value()),
                actual: Some(actual),
            }));
        }
    }
    let frozen = selected_policy(&host, &request.change).await?;
    let receipt = host.supervisor.session_command(request, frozen).await?;
    host.wake.notify_one();
    Ok(Json(project_session_receipt(receipt)?))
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

    #[test]
    fn workspace_stream_limiter_enforces_cap_and_releases_on_drop() {
        let limiter = Arc::new(WorkspaceStreamLimiter::new(2));
        let p1 = limiter.try_acquire().unwrap();
        let p2 = limiter.try_acquire().unwrap();
        let err = limiter.try_acquire().err().unwrap();
        assert_eq!(
            err.into_response().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );

        drop(p1);
        let p3 = limiter.try_acquire().unwrap();
        drop((p2, p3));
        assert_eq!(limiter.active.load(Ordering::Acquire), 0);
    }

    async fn workspace_fixture() -> (
        tempfile::TempDir,
        KernelHost,
        nofy_agent_runtime::system::CompiledSystem,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let token = "workspace-stream-fixture-000000000001".to_string();
        let mut registry = native::registry(Arc::new(
            EnvironmentCredentials::new("sessions", "NOFY_SESSIONS_FIXTURE_").unwrap(),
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
            token,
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
            "name": "ws-test",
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
                        "name": "main",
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

        (dir, host, compiled)
    }

    async fn submit_workspace_run(
        host: &KernelHost,
        compiled: &nofy_agent_runtime::system::CompiledSystem,
        idx: usize,
    ) {
        let request = ManagedRunRequest {
            approval_mode: None,
            run_id: format!("burst-run-{idx}"),
            thread_id: format!("burst-thread-{idx}"),
            system: "ws-test".into(),
            release: compiled.bundle.digest.clone(),
            program: "main".into(),
            input: Some(
                serde_json::from_value(json!({"text": "hello", "attachments": []})).unwrap(),
            ),
            parameters: None,
        };
        host.supervisor
            .submit_managed(request, compiled)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn workspace_changes_coalesces_committed_burst() {
        let (_dir, host, compiled) = workspace_fixture().await;
        let limiter = Arc::new(WorkspaceStreamLimiter::new(1));
        let permit = limiter.try_acquire().unwrap();
        let response = build_workspace_stream(
            host.clone(),
            permit,
            Duration::from_millis(80),
            MAX_WORKSPACE_STREAM_LIFETIME,
        )
        .into_response();
        let mut body = response.into_body().into_data_stream();

        let initial = tokio::time::timeout(Duration::from_secs(2), body.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&initial).contains(r#"{"sessions":true,"runs":true}"#),
            "unexpected initial frame: {}",
            String::from_utf8_lossy(&initial)
        );

        for idx in 0..6 {
            submit_workspace_run(&host, &compiled, idx).await;
        }

        // Database commits above use real time. Only the stream timer is
        // advanced virtually, so slow Windows storage cannot consume its test
        // lifetime or accidentally determine whether coalescing succeeds.
        tokio::time::pause();
        assert!(futures::poll!(body.next()).is_pending());
        tokio::time::advance(Duration::from_millis(79)).await;
        assert!(futures::poll!(body.next()).is_pending());
        tokio::time::advance(Duration::from_millis(2)).await;
        let frame = tokio::time::timeout(Duration::from_secs(2), body.next())
            .await
            .expect("committed burst must emit a workspace frame")
            .expect("live stream must not expire")
            .unwrap();
        let text = String::from_utf8_lossy(&frame);
        assert!(text.contains("event: workspace"), "{text}");
        assert!(text.contains(r#""runs":true"#), "{text}");
        assert!(
            futures::poll!(body.next()).is_pending(),
            "six committed changes must coalesce into one frame"
        );
        drop(body);
        assert_eq!(limiter.active.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn workspace_changes_expired_unpolled_commit_reconciles_on_reconnect() {
        let (_dir, host, compiled) = workspace_fixture().await;
        let limiter = Arc::new(WorkspaceStreamLimiter::new(1));
        let mut observed = host.runtime.observe_workspace();
        let mut body = build_workspace_stream(
            host.clone(),
            limiter.try_acquire().unwrap(),
            Duration::from_millis(80),
            MAX_WORKSPACE_STREAM_LIFETIME,
        )
        .into_response()
        .into_body()
        .into_data_stream();
        let initial = body.next().await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&initial).contains(r#"{"sessions":true,"runs":true}"#));
        submit_workspace_run(&host, &compiled, 0).await;
        // Prove there is a committed invalidation pending, then reproduce the
        // old test's slow-consumer path without relying on OS I/O latency.
        assert!(observed.has_changed().unwrap());
        assert!(observed.borrow_and_update().runs > 0);
        tokio::time::pause();
        tokio::time::advance(MAX_WORKSPACE_STREAM_LIFETIME).await;
        assert!(body.next().await.is_none());
        drop(body);
        assert_eq!(limiter.active.load(Ordering::Acquire), 0);

        let mut reconnected = build_workspace_stream(
            host,
            limiter.try_acquire().unwrap(),
            Duration::from_millis(80),
            MAX_WORKSPACE_STREAM_LIFETIME,
        )
        .into_response()
        .into_body()
        .into_data_stream();
        let initial = reconnected.next().await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&initial).contains(r#"{"sessions":true,"runs":true}"#));
    }

    #[tokio::test]
    async fn workspace_changes_closes_at_max_lifetime() {
        let (_dir, host, _compiled) = workspace_fixture().await;
        let limiter = Arc::new(WorkspaceStreamLimiter::new(1));
        // No real I/O is performed while the virtual clock controls the SSE
        // lifetime. Closing an invalidation-only stream is not an event loss:
        // a new connection always starts with a full reconciliation signal.
        tokio::time::pause();
        let mut body = build_workspace_stream(
            host.clone(),
            limiter.try_acquire().unwrap(),
            Duration::from_millis(80),
            Duration::from_millis(350),
        )
        .into_response()
        .into_body()
        .into_data_stream();
        let initial = body.next().await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&initial).contains(r#"{"sessions":true,"runs":true}"#));
        assert!(futures::poll!(body.next()).is_pending());
        tokio::time::advance(Duration::from_millis(349)).await;
        assert!(futures::poll!(body.next()).is_pending());
        tokio::time::advance(Duration::from_millis(2)).await;
        assert!(body.next().await.is_none(), "expired stream must close");
        drop(body);
        assert_eq!(limiter.active.load(Ordering::Acquire), 0);
    }
}
