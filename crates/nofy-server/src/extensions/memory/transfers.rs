use super::{MemoryRouteState, ResourceSelector, backend};
use crate::assembly::memory_error;
use axum::{
    Json, Router,
    extract::{Path, State},
    http::HeaderMap,
    routing::{get, post},
};
use nofy_agent_host::{HostError, Result, auth::Scope};
use nofy_memory::managed::transfer::{TransferPlan, TransferReceipt};
use serde::Deserialize;
use serde_json::Value;

pub(super) fn router() -> Router<MemoryRouteState> {
    Router::new()
        .route("/api/v1/memory/transfers/plan", post(plan))
        .route("/api/v1/memory/transfers/prepare", post(prepare))
        .route("/api/v1/memory/transfers/apply", post(apply))
        .route("/api/v1/memory/transfers/abort", post(abort))
        .route("/api/v1/memory/transfers/{command}", get(status))
}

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

async fn plan(
    State(state): State<MemoryRouteState>,
    headers: HeaderMap,
    Json(selection): Json<Selection>,
) -> Result<Json<TransferPlan>> {
    state.ctx.auth().require(&headers, Scope::Read)?;
    state.ctx.auth().require(&headers, Scope::Resources)?;
    scope(&selection.scope)?;
    let source = backend(&state.ctx, selection.source).await?;
    let target = backend(&state.ctx, selection.target).await?;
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
    let provider = state.managed.provider.clone();
    provider
        .ensure_quiescent(state.ctx.store(), &names)
        .await
        .map_err(memory_error)?;
    let permit = state
        .ctx
        .acquire_management_permit("memory management")
        .await?;
    Ok(Json(
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            provider
                .plan_transfer(&source, &target)
                .map_err(memory_error)
        })
        .await
        .map_err(|_| HostError::Unavailable("memory transfer planner failed".into()))??,
    ))
}

async fn prepare(
    State(state): State<MemoryRouteState>,
    headers: HeaderMap,
    Json(command): Json<Prepare>,
) -> Result<Json<TransferReceipt>> {
    state.ctx.auth().require(&headers, Scope::Resources)?;
    scope(&command.scope)?;
    let source = backend(&state.ctx, command.source).await?;
    let target = backend(&state.ctx, command.target).await?;
    let provider = state.managed.provider.clone();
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
                state.ctx.store(),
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
    let permit = state
        .ctx
        .acquire_management_permit("memory management")
        .await?;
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
    let provider = state.managed.provider.clone();
    Ok(Json(
        tokio::task::spawn_blocking(move || {
            provider
                .transfer(&command.command_id)
                .map_err(memory_error)?
                .ok_or(HostError::NotFound)
        })
        .await
        .map_err(|_| HostError::Unavailable("memory transfer read failed".into()))??,
    ))
}

async fn apply(
    State(state): State<MemoryRouteState>,
    headers: HeaderMap,
    Json(command): Json<Command>,
) -> Result<Json<TransferReceipt>> {
    state.ctx.auth().require(&headers, Scope::Resources)?;
    let provider = state.managed.provider.clone();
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
            .ensure_quiescent(state.ctx.store(), &names)
            .await
            .map_err(memory_error)?;
    }
    let permit = state
        .ctx
        .acquire_management_permit("memory management")
        .await?;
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
            .ensure_quiescent(state.ctx.store(), &names)
            .await
            .map_err(memory_error)?;
    }
    Ok(Json(
        tokio::task::spawn_blocking(move || {
            provider.publish_transfer(prepared).map_err(memory_error)
        })
        .await
        .map_err(|_| HostError::Unavailable("memory transfer commit failed".into()))??,
    ))
}

async fn abort(
    State(state): State<MemoryRouteState>,
    headers: HeaderMap,
    Json(command): Json<Command>,
) -> Result<Json<TransferReceipt>> {
    state.ctx.auth().require(&headers, Scope::Resources)?;
    let permit = state
        .ctx
        .acquire_management_permit("memory management")
        .await?;
    let provider = state.managed.provider.clone();
    Ok(Json(
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            provider
                .abort_transfer(&command.command_id, &command.fingerprint)
                .map_err(memory_error)
        })
        .await
        .map_err(|_| HostError::Unavailable("memory transfer abort failed".into()))??,
    ))
}

async fn status(
    State(state): State<MemoryRouteState>,
    headers: HeaderMap,
    Path(command): Path<String>,
) -> Result<Json<TransferReceipt>> {
    state.ctx.auth().require(&headers, Scope::Read)?;
    state.ctx.auth().require(&headers, Scope::Resources)?;
    let provider = state.managed.provider.clone();
    Ok(Json(
        tokio::task::spawn_blocking(move || {
            provider
                .transfer(&command)
                .map_err(memory_error)?
                .ok_or(HostError::NotFound)
        })
        .await
        .map_err(|_| HostError::Unavailable("memory transfer read failed".into()))??,
    ))
}
