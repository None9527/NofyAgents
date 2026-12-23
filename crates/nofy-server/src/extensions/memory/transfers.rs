use super::{ResourceSelector, backend};
use crate::assembly::memory_error;
use axum::http::HeaderMap;
use nofy_agent_host::{HostError, Result, auth::Scope, extension::KernelContext};
use nofy_memory::managed::{
    ManagedMemory,
    transfer::{TransferPlan, TransferReceipt},
};
use serde::Deserialize;
use serde_json::{Map, Value};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    source: ResourceSelector,
    target: ResourceSelector,
    scope: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Prepare {
    source: ResourceSelector,
    target: ResourceSelector,
    scope: String,
    command_id: String,
    fingerprint: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    command_id: String,
    fingerprint: String,
}

fn scope(value: &str) -> Result<()> {
    if value == "namespace" {
        Ok(())
    } else {
        Err(HostError::Invalid(
            "memory transfers require the explicit namespace scope".into(),
        ))
    }
}

fn merge_fields(base: Option<&Value>, extra: Option<&Value>) -> Map<String, Value> {
    let mut merged = Map::new();
    if let Some(obj) = base.and_then(Value::as_object) {
        for (k, v) in obj {
            merged.insert(k.clone(), v.clone());
        }
    }
    if let Some(obj) = extra.and_then(Value::as_object) {
        for (k, v) in obj {
            merged.insert(k.clone(), v.clone());
        }
    }
    merged
}

pub(super) async fn handle_transfer(
    ctx: &KernelContext,
    managed: &ManagedMemory,
    headers: &HeaderMap,
    apply: bool,
    request: &Value,
) -> Result<Value> {
    let action = request.get("action").and_then(Value::as_str);
    if !apply {
        ctx.auth().require(headers, Scope::Read)?;
        ctx.auth().require(headers, Scope::Resources)?;
        match action {
            Some("plan") => {
                let fields = merge_fields(request.get("selector"), request.get("params"));
                let selection: Selection = serde_json::from_value(Value::Object(fields))
                    .map_err(|err| HostError::Invalid(format!("invalid transfer plan: {err}")))?;
                let planned = plan(ctx, managed, selection).await?;
                serde_json::to_value(planned)
                    .map_err(|_| HostError::Unavailable("transfer plan cannot encode".into()))
            }
            Some("status") | None => {
                let command_id = request
                    .get("id")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        request
                            .get("params")
                            .and_then(|p| p.get("command_id"))
                            .and_then(Value::as_str)
                    })
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| HostError::Invalid("memory_transfer status requires id".into()))?
                    .to_owned();
                let receipt = status(managed, command_id).await?;
                serde_json::to_value(receipt)
                    .map_err(|_| HostError::Unavailable("transfer status cannot encode".into()))
            }
            Some(other) => Err(HostError::Invalid(format!(
                "unsupported memory_transfer inspect action `{other}`"
            ))),
        }
    } else {
        ctx.auth().require(headers, Scope::Resources)?;
        match action {
            Some("prepare") => {
                let mut fields = merge_fields(request.get("selector"), request.get("payload"));
                if !fields.contains_key("command_id")
                    && let Some(id) = request
                        .get("id")
                        .or_else(|| request.get("idempotency_key"))
                        .and_then(Value::as_str)
                {
                    fields.insert("command_id".into(), Value::String(id.to_owned()));
                }
                let cmd: Prepare =
                    serde_json::from_value(Value::Object(fields)).map_err(|err| {
                        HostError::Invalid(format!("invalid transfer prepare payload: {err}"))
                    })?;
                let receipt = prepare(ctx, managed, cmd).await?;
                serde_json::to_value(receipt)
                    .map_err(|_| HostError::Unavailable("transfer receipt cannot encode".into()))
            }
            Some("apply") => {
                let mut fields = merge_fields(request.get("selector"), request.get("payload"));
                if !fields.contains_key("command_id")
                    && let Some(id) = request
                        .get("id")
                        .or_else(|| request.get("idempotency_key"))
                        .and_then(Value::as_str)
                {
                    fields.insert("command_id".into(), Value::String(id.to_owned()));
                }
                let cmd: Command =
                    serde_json::from_value(Value::Object(fields)).map_err(|err| {
                        HostError::Invalid(format!("invalid transfer apply payload: {err}"))
                    })?;
                let receipt = apply_transfer(ctx, managed, cmd).await?;
                serde_json::to_value(receipt)
                    .map_err(|_| HostError::Unavailable("transfer receipt cannot encode".into()))
            }
            Some("abort") => {
                let mut fields = merge_fields(request.get("selector"), request.get("payload"));
                if !fields.contains_key("command_id")
                    && let Some(id) = request
                        .get("id")
                        .or_else(|| request.get("idempotency_key"))
                        .and_then(Value::as_str)
                {
                    fields.insert("command_id".into(), Value::String(id.to_owned()));
                }
                let cmd: Command =
                    serde_json::from_value(Value::Object(fields)).map_err(|err| {
                        HostError::Invalid(format!("invalid transfer abort payload: {err}"))
                    })?;
                let receipt = abort(ctx, managed, cmd).await?;
                serde_json::to_value(receipt)
                    .map_err(|_| HostError::Unavailable("transfer receipt cannot encode".into()))
            }
            _ => Err(HostError::Invalid(
                "memory_transfer apply requires action: prepare, apply, or abort".into(),
            )),
        }
    }
}

async fn plan(
    ctx: &KernelContext,
    managed: &ManagedMemory,
    selection: Selection,
) -> Result<TransferPlan> {
    scope(&selection.scope)?;
    let source = backend(ctx, selection.source).await?;
    let target = backend(ctx, selection.target).await?;
    let names = [
        source
            .get("namespace")
            .and_then(Value::as_str)
            .ok_or(HostError::NotFound)?
            .into(),
        target
            .get("namespace")
            .and_then(Value::as_str)
            .ok_or(HostError::NotFound)?
            .into(),
    ];
    let provider = managed.provider.clone();
    provider
        .ensure_quiescent(ctx.runtime(), &names)
        .await
        .map_err(memory_error)?;
    let permit = ctx.acquire_management_permit("memory management").await?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        provider
            .plan_transfer(&source, &target)
            .map_err(memory_error)
    })
    .await
    .map_err(|_| HostError::Unavailable("memory transfer planner failed".into()))?
}

async fn prepare(
    ctx: &KernelContext,
    managed: &ManagedMemory,
    command: Prepare,
) -> Result<TransferReceipt> {
    scope(&command.scope)?;
    let source = backend(ctx, command.source).await?;
    let target = backend(ctx, command.target).await?;
    let provider = managed.provider.clone();
    let id = command.command_id.clone();
    let read = provider.clone();
    let lookup = id.clone();
    let previous =
        tokio::task::spawn_blocking(move || read.transfer(&lookup).map_err(memory_error))
            .await
            .map_err(|_| HostError::Unavailable("memory transfer read failed".into()))??;
    if previous
        .as_ref()
        .is_none_or(|v| !matches!(v.phase.as_str(), "completed" | "aborted"))
    {
        provider
            .ensure_quiescent(
                ctx.runtime(),
                &[
                    source
                        .get("namespace")
                        .and_then(Value::as_str)
                        .ok_or(HostError::NotFound)?
                        .into(),
                    target
                        .get("namespace")
                        .and_then(Value::as_str)
                        .ok_or(HostError::NotFound)?
                        .into(),
                ],
            )
            .await
            .map_err(memory_error)?;
    }
    let permit = ctx.acquire_management_permit("memory management").await?;
    let prepared = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        provider
            .prepare_transfer(&id, &source, &target, &command.fingerprint)
            .map_err(memory_error)
    })
    .await
    .map_err(|_| HostError::Unavailable("memory transfer preparation failed".into()))??;
    // Keep physical leases through the final observed boundary. Dropping an
    // HTTP caller keeps the durable preparing fence, never reopens a source.
    drop(prepared);
    let provider = managed.provider.clone();
    tokio::task::spawn_blocking(move || {
        provider
            .transfer(&command.command_id)
            .map_err(memory_error)?
            .ok_or(HostError::NotFound)
    })
    .await
    .map_err(|_| HostError::Unavailable("memory transfer read failed".into()))?
}

async fn apply_transfer(
    ctx: &KernelContext,
    managed: &ManagedMemory,
    command: Command,
) -> Result<TransferReceipt> {
    let provider = managed.provider.clone();
    let read = provider.clone();
    let id = command.command_id.clone();
    let status = tokio::task::spawn_blocking(move || {
        read.transfer(&id)
            .map_err(memory_error)?
            .ok_or(HostError::NotFound)
    })
    .await
    .map_err(|_| HostError::Unavailable("memory transfer read failed".into()))??;
    let terminal = matches!(status.phase.as_str(), "completed" | "aborted");
    let names = [status.plan.source.clone(), status.plan.target.clone()];
    if !terminal {
        provider
            .ensure_quiescent(ctx.runtime(), &names)
            .await
            .map_err(memory_error)?;
    }
    let permit = ctx.acquire_management_permit("memory management").await?;
    let resume = provider.clone();
    let prepared = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        resume
            .resume_transfer(&command.command_id, &command.fingerprint)
            .map_err(memory_error)
    })
    .await
    .map_err(|_| HostError::Unavailable("memory transfer recovery failed".into()))??;
    if !terminal {
        provider
            .ensure_quiescent(ctx.runtime(), &names)
            .await
            .map_err(memory_error)?;
    }
    tokio::task::spawn_blocking(move || provider.publish_transfer(prepared).map_err(memory_error))
        .await
        .map_err(|_| HostError::Unavailable("memory transfer commit failed".into()))?
}

async fn abort(
    ctx: &KernelContext,
    managed: &ManagedMemory,
    command: Command,
) -> Result<TransferReceipt> {
    let permit = ctx.acquire_management_permit("memory management").await?;
    let provider = managed.provider.clone();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        provider
            .abort_transfer(&command.command_id, &command.fingerprint)
            .map_err(memory_error)
    })
    .await
    .map_err(|_| HostError::Unavailable("memory transfer abort failed".into()))?
}

async fn status(managed: &ManagedMemory, command: String) -> Result<TransferReceipt> {
    let provider = managed.provider.clone();
    tokio::task::spawn_blocking(move || {
        provider
            .transfer(&command)
            .map_err(memory_error)?
            .ok_or(HostError::NotFound)
    })
    .await
    .map_err(|_| HostError::Unavailable("memory transfer read failed".into()))?
}
