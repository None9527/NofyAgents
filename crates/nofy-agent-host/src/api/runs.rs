//! Run lifecycle routes (`run.{start,list,inspect,wait,input,control}`),
//! SSE event stream (`GET /api/v1/runs/{id}/stream`), short-ID recovery projection,
//! and in-process control functions shared with [`crate::extension::KernelContext`].

mod control;
mod inspect;
mod stream;
mod submit;
#[cfg(test)]
mod tests;

use super::*;
use nofy_agent_runtime::{
    governance::ModelRetryTicket,
    supervisor::{ApprovalRequest, jobs::*},
};
use std::sync::Arc;

pub(crate) use control::control_run_in_process;
pub(crate) use inspect::{inspect_run, inspect_run_with_host, list_runs_in_process};
pub(crate) use stream::wait_run_in_process;
pub(crate) use submit::{send_run_input_in_process, start_run_in_process};

pub(super) fn router() -> Router<KernelHost> {
    let stream_limiter = Arc::new(stream::RunStreamLimiter::new(
        stream::MAX_GLOBAL_RUN_STREAMS,
        stream::MAX_STREAMS_PER_RUN,
    ));
    Router::new()
        .route(
            "/api/v1/runs",
            post(submit::start_http).get(inspect::list_http),
        )
        .route("/api/v1/runs/{id}", get(inspect::inspect_http))
        .route("/api/v1/runs/{id}/wait", get(stream::wait_http))
        .route("/api/v1/runs/{id}/inputs", post(submit::input_http))
        .route("/api/v1/runs/{id}/control", post(control::control_http))
        .route(
            "/api/v1/runs/{id}/stream",
            get(stream::stream_http).layer(axum::Extension(stream_limiter)),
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
