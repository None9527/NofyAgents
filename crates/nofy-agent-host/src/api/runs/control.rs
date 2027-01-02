//! Canonical 8-action run control plane (`run.control`:
//! `cancel`, `resume`, `approve`, `human`, `retry_model`, `reconcile`, `amend_budget`, `abandon`).

use super::{
    approval_short_id, human_gate_short_id, human_gate_short_id_from_command, managed,
    resolve_root_id, retry_ticket_short_id, valid_short_id,
};
use crate::api::*;
use nofy_agent_runtime::{
    control::ControlError,
    governance::{BudgetLimits, ModelRetryCommand},
    mailbox::{InputAddress, MailboxSender},
    runtime_contract::{ApprovalLifecycle, WorkLifecycle},
    supervisor::{
        ApprovalScope, ChildCancelResumeCommand, RunControlCommand, WorkAction, WorkCaller,
        WorkCommand, jobs::*,
    },
};
use nofy_protocol::{
    ApprovalScopeDto, ExactU64, JsonAny, ReconcileKind, RunControlAction, RunControlInput,
};

fn map_approval_scope(scope: ApprovalScopeDto) -> ApprovalScope {
    match scope {
        ApprovalScopeDto::Once => ApprovalScope::Once,
        ApprovalScopeDto::Root => ApprovalScope::Root,
        ApprovalScopeDto::Session => ApprovalScope::Session,
        ApprovalScopeDto::Workspace => ApprovalScope::Thread,
    }
}

pub(super) async fn control_http(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(wire): Json<PathBody<RunControlInput>>,
) -> Result<Json<Value>> {
    host.auth.require(&headers, Scope::Execute)?;
    let input = wire.into_with_path_id(id)?;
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

async fn apply_work_control_action(
    host: &KernelHost,
    root_id: &str,
    work_id: Option<&str>,
    expected_revision: Option<ExactU64>,
    command_id: String,
    action: WorkAction,
    caller: Option<WorkCaller>,
) -> Result<Value> {
    let target_work_id = work_id.unwrap_or(root_id);
    let node = host
        .runtime_queries()
        .work_inspect(root_id, target_work_id)
        .await?
        .ok_or(HostError::NotFound)?;
    let expected_revision = match expected_revision {
        Some(rev) => rev.as_canonical_string(),
        None => node.revision,
    };
    let receipt = host
        .runtime
        .apply_work_control(
            root_id,
            root_id,
            WorkCommand {
                work_id: target_work_id.to_owned(),
                command_id,
                expected_revision,
                action,
            },
            caller.map(WorkCaller::into_proof),
        )
        .await?;
    host.wake.notify_one();
    Ok(receipt)
}

/// Execute one of the 8 canonical `nofy.kernel` run control actions in-process.
pub(crate) async fn control_run_in_process(
    host: &KernelHost,
    input: RunControlInput,
    caller: Option<WorkCaller>,
) -> Result<Value> {
    let root_id = resolve_root_id(host.runtime_queries(), &input.run_id).await?;
    managed(host.runtime_queries(), &root_id).await?;
    let command_id = input
        .idempotency_key
        .clone()
        .unwrap_or_else(|| format!("ctl-{}", uuid::Uuid::now_v7()));

    match input.action {
        RunControlAction::Cancel => control_cancel(host, &root_id, input, command_id, caller).await,
        RunControlAction::Resume => control_resume(host, &root_id, input, command_id, caller).await,
        RunControlAction::Approve => control_approve(host, &root_id, input).await,
        RunControlAction::Human => control_human(host, &root_id, input, command_id).await,
        RunControlAction::RetryModel => {
            control_retry_model(host, &root_id, input, command_id, caller).await
        }
        RunControlAction::Reconcile => control_reconcile(host, &root_id, input, command_id).await,
        RunControlAction::AmendBudget => {
            control_amend_budget(host, &root_id, input, command_id).await
        }
        RunControlAction::Abandon => control_abandon(host, &root_id, input, command_id).await,
    }
}

async fn control_cancel(
    host: &KernelHost,
    root_id: &str,
    input: RunControlInput,
    command_id: String,
    caller: Option<WorkCaller>,
) -> Result<Value> {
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
        return apply_work_control_action(
            host,
            root_id,
            input.work_id.as_deref(),
            input.expected_revision,
            command_id,
            WorkAction::Cancel,
            caller,
        )
        .await;
    }
    check_optional_work_revision(
        host.runtime_queries(),
        root_id,
        input.work_id.as_deref(),
        input.expected_revision,
    )
    .await?;
    let Some(record) = host.runtime_queries().execution_record(root_id).await? else {
        host.supervisor.cancel_submitted(root_id).await?;
        host.wake.notify_one();
        return Ok(json!({
            "action": "cancel",
            "run_id": root_id,
            "command_id": command_id,
            "queued_cancelled": true,
        }));
    };
    let address = InputAddress {
        root_run_id: root_id.to_owned(),
        run_id: root_id.to_owned(),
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

async fn control_resume(
    host: &KernelHost,
    root_id: &str,
    input: RunControlInput,
    command_id: String,
    caller: Option<WorkCaller>,
) -> Result<Value> {
    let use_work_control = input.value.is_none()
        && (caller.is_some()
            || input
                .work_id
                .as_deref()
                .is_some_and(|work_id| work_id != root_id));
    if use_work_control {
        return apply_work_control_action(
            host,
            root_id,
            input.work_id.as_deref(),
            input.expected_revision,
            command_id,
            WorkAction::Resume,
            caller,
        )
        .await;
    }
    check_optional_work_revision(
        host.runtime_queries(),
        root_id,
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
                let through = val.get("through").and_then(Value::as_u64).ok_or_else(|| {
                    HostError::Invalid("child cancel resume requires through".into())
                })?;
                let address: InputAddress =
                    serde_json::from_value(val.get("address").cloned().unwrap_or(Value::Null))
                        .map_err(|e| HostError::Invalid(e.to_string()))?;
                RunCommand::Control {
                    control: RunControlCommand::ResumeChildCancel(ChildCancelResumeCommand {
                        command_id: command_id.clone(),
                        address,
                        through,
                    }),
                }
            } else if let Some(through) = val.get("through").and_then(Value::as_u64) {
                RunCommand::ResumeAfterCancel { through }
            } else {
                return Err(HostError::Invalid(
                    "resume value must be empty, a cancel cursor, or {through, address?}".into(),
                ));
            }
        }
    };
    let record = host
        .runtime
        .enqueue_work_action(ManagedAction {
            command_id,
            run_id: root_id.to_owned(),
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

async fn control_approve(
    host: &KernelHost,
    root_id: &str,
    input: RunControlInput,
) -> Result<Value> {
    let approval_id = input.approval_id.as_deref().ok_or_else(|| {
        HostError::Invalid("run.control action=approve requires approval_id".into())
    })?;
    let allow = input
        .allow
        .ok_or_else(|| HostError::Invalid("run.control action=approve requires allow".into()))?;
    if !valid_short_id(approval_id, "apr") {
        return Err(HostError::NotFound);
    }
    check_optional_work_revision(
        host.runtime_queries(),
        root_id,
        input.work_id.as_deref(),
        input.expected_revision,
    )
    .await?;
    let continue_run = input.continue_run.unwrap_or(true);
    let scope_dto = input.scope.unwrap_or_default();
    let scope = map_approval_scope(scope_dto);

    let mut pending = host
        .runtime_queries()
        .pending_approval_options(root_id)
        .await?;
    let children = host.runtime_queries().children(root_id).await?;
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
                .decide_approval(&target_req, allow, scope, Some(root_id))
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
        let mut recorded = host.runtime_queries().recorded_approvals(root_id).await?;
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
                        .decide_approval(&req, allow, scope, Some(root_id))
                        .await?;
                    host.wake.notify_one();
                }
            }
            None => {
                if continue_run {
                    host.runtime
                        .decide_approval(&req, allow, scope, Some(root_id))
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

async fn control_human(
    host: &KernelHost,
    root_id: &str,
    input: RunControlInput,
    command_id: String,
) -> Result<Value> {
    let gate_id = input
        .gate_id
        .as_deref()
        .ok_or_else(|| HostError::Invalid("run.control action=human requires gate_id".into()))?;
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
        root_id,
        input.work_id.as_deref(),
        input.expected_revision,
    )
    .await?;
    let page = host
        .supervisor
        .human_recovery_targets(&host.registry, root_id)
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
            run_id: root_id.to_owned(),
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

async fn control_retry_model(
    host: &KernelHost,
    root_id: &str,
    input: RunControlInput,
    command_id: String,
    caller: Option<WorkCaller>,
) -> Result<Value> {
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
        root_id,
        input.work_id.as_deref(),
        input.expected_revision,
    )
    .await?;
    let ticket = match host.supervisor.root_model_retry_ticket(root_id).await {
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
        return apply_work_control_action(
            host,
            root_id,
            input.work_id.as_deref(),
            input.expected_revision,
            command_id.clone(),
            WorkAction::RetryModel {
                ticket: RunControlCommand::RetryModel(ModelRetryCommand { command_id, ticket }),
            },
            caller,
        )
        .await;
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
            run_id: root_id.to_owned(),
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

async fn control_reconcile(
    host: &KernelHost,
    root_id: &str,
    input: RunControlInput,
    command_id: String,
) -> Result<Value> {
    let kind = input.reconcile_kind.ok_or_else(|| {
        HostError::Invalid("run.control action=reconcile requires reconcile_kind".into())
    })?;
    let receipt_obj = input.receipt.ok_or_else(|| {
        HostError::Invalid("run.control action=reconcile requires receipt".into())
    })?;
    check_optional_work_revision(
        host.runtime_queries(),
        root_id,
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
            run_id: root_id.to_owned(),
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

async fn control_amend_budget(
    host: &KernelHost,
    root_id: &str,
    input: RunControlInput,
    command_id: String,
) -> Result<Value> {
    let limits_obj = input.limits.ok_or_else(|| {
        HostError::Invalid("run.control action=amend_budget requires limits".into())
    })?;
    check_optional_work_revision(
        host.runtime_queries(),
        root_id,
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
            run_id: root_id.to_owned(),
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

async fn control_abandon(
    host: &KernelHost,
    root_id: &str,
    input: RunControlInput,
    command_id: String,
) -> Result<Value> {
    let reason = input
        .reason
        .ok_or_else(|| HostError::Invalid("run.control action=abandon requires reason".into()))?;
    check_optional_work_revision(
        host.runtime_queries(),
        root_id,
        input.work_id.as_deref(),
        input.expected_revision,
    )
    .await?;
    let record = host
        .runtime
        .enqueue_work_action(ManagedAction {
            command_id,
            run_id: root_id.to_owned(),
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
