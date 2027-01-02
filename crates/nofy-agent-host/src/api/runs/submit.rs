//! Run admission (`run.start`) and durable mailbox input delivery (`run.input`).

use super::{managed, resolve_root_id};
use crate::api::*;
use nofy_agent_runtime::{
    ToolCall,
    control::ControlError,
    mailbox::{InputAddress, MailEnvelope, MailInput, MailboxSender},
    supervisor::jobs::*,
};
use nofy_protocol::{JsonAny, RunInputKind, RunInputRequest, RunScope, RunStartInput};

pub(super) async fn start_http(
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
        RunScope::Standalone => start_standalone_run(host, input).await,
        RunScope::Background => {
            start_background_run(host, input, parent_session_id, parent_run_id, caller).await
        }
    }
}

async fn start_standalone_run(host: &KernelHost, input: RunStartInput) -> Result<Value> {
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
            releases::resolve_run_target(host, input.system, input.release, input.program).await?;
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
    let compiled =
        compiled.ok_or_else(|| HostError::Unavailable("missing prepared run target".into()))?;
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

async fn start_background_run(
    host: &KernelHost,
    input: RunStartInput,
    parent_session_id: Option<String>,
    parent_run_id: Option<String>,
    caller: Option<nofy_agent_runtime::supervisor::WorkCaller>,
) -> Result<Value> {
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
            .ok_or_else(|| HostError::Invalid("background replay ownership missing".into()))?;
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
            .ok_or_else(|| HostError::Invalid("release contains no runnable programs".into()))?,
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
    let mut value =
        serde_json::to_value(&admission).map_err(|e| HostError::Unavailable(e.to_string()))?;
    if let Some(obj) = value.as_object_mut() {
        obj.insert("created".into(), json!(!replay));
        obj.insert("scope".into(), json!("background"));
    }
    Ok(value)
}

pub(super) async fn input_http(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(wire): Json<PathBody<RunInputRequest>>,
) -> Result<Json<Value>> {
    host.auth.require(&headers, Scope::Execute)?;
    let request = wire.into_with_path_id(id)?;
    send_run_input_in_process(&host, request).await.map(Json)
}

pub(super) async fn root_input_address(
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
