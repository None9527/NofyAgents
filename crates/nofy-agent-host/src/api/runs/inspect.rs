//! Run listing (`run.list`) and bounded view projection (`run.inspect`:
//! `status`, `result`, `recovery`, work nodes, action records, and mailbox receipts).

use super::{
    approval_short_id, human_gate_short_id, managed, resolve_root_id, retry_ticket_short_id,
};
use crate::api::*;
use nofy_agent_runtime::{
    RunOutcome, mailbox::InputAddress, runtime_contract::RuntimeAuthority, supervisor::jobs::*,
};
use nofy_protocol::{ExactU64, RunInspectView, RunListInput};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct RunListQuery {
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

pub(super) async fn list_http(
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
pub(super) struct RunInspectQuery {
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

pub(super) async fn inspect_http(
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

    let view: RunInspectView = parse_query_enum(query.view.as_deref(), "run inspect view")?;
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
        RunInspectView::Status => project_status_view(store, &root_id, id, &run).await,
        RunInspectView::Result => project_result_view(store, &root_id).await,
        RunInspectView::Recovery => {
            project_recovery_view(store, supervisor, registry, &root_id, after, limit).await
        }
    }
}

async fn project_status_view(
    store: &dyn nofy_agent_runtime::runtime_contract::RuntimeQueries,
    root_id: &str,
    requested_id: &str,
    run: &ManagedRun,
) -> Result<Value> {
    let mut result = store.execution_status(root_id).await?;
    let work = store.work_inspect(root_id, requested_id).await?;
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

async fn project_result_view(
    store: &dyn nofy_agent_runtime::runtime_contract::RuntimeQueries,
    root_id: &str,
) -> Result<Value> {
    let snapshot = store
        .execution_result_snapshot(root_id)
        .await?
        .ok_or(HostError::NotFound)?;
    let record = snapshot.record;
    let outcome =
        record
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

async fn project_recovery_view<A: RuntimeAuthority>(
    store: &dyn nofy_agent_runtime::runtime_contract::RuntimeQueries,
    supervisor: &RunSupervisor<A>,
    registry: Option<&ModuleRegistry>,
    root_id: &str,
    after: Option<&str>,
    limit: usize,
) -> Result<Value> {
    let mut pending_approvals = store.pending_approval_options(root_id).await?;
    for child in store.children(root_id).await? {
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
        let page = supervisor.human_recovery_targets(registry, root_id).await?;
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

    let root_record = store.execution_record(root_id).await?;
    let mut recovery_issues = Vec::new();
    let model_retry = if root_record.as_ref().is_some_and(|r| r.snapshot.is_agent()) {
        match supervisor.root_model_retry_ticket(root_id).await {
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

    let root_tool = store.root_recovery_target(root_id).await?;
    let child_recovery = store.child_recovery_targets(root_id, after, limit).await?;
    let mut model_reconciliation = Vec::new();
    if root_record.as_ref().is_some_and(|r| r.snapshot.is_agent()) {
        match supervisor
            .model_reconciliation_targets(root_id, root_id)
            .await
        {
            Ok(targets) => model_reconciliation.extend(targets),
            Err(nofy_agent_runtime::Error::Checkpoint(message)) => {
                recovery_issues.push(json!({"target_run_id":root_id,"part":"model_reconciliation","code":"runtime_conflict","message":message}));
            }
            Err(err) => return Err(err.into()),
        }
    }
    for child in store.children(root_id).await? {
        if child.kind.as_deref().is_none_or(|k| k == "agent") {
            match supervisor
                .model_reconciliation_targets(root_id, &child.run_id)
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
        .hook_reconciliation_targets(root_id, after, limit)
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
