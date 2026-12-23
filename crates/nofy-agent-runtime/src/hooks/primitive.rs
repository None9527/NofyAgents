//! Native primitive Hook receipts share the original tool and budget boundary.
use super::EventDeclaration;
use super::{HookBus, HookDecision, HookEvent, HookRegistration};
#[cfg(any(feature = "sqlite", feature = "workflow", feature = "network-storage"))]
use crate::RunState;
use crate::{Error, RunContext, ToolCall};
use nofy_tool::runtime::{ToolDispatch, ToolError, TypedToolOutput};
use serde::{Deserialize, Serialize};
#[cfg(any(feature = "sqlite", feature = "workflow", feature = "network-storage"))]
use sha2::{Digest, Sha256};

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) mod frame;
#[cfg(feature = "sqlite")]
mod storage;
#[cfg(feature = "sqlite")]
pub(crate) use storage::{accept, accepted, target, targets};
mod scope;
pub(crate) use scope::{NativeControl, Scope};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HookRecoveryKind {
    Effect,
    Recorded,
    Gate,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HookRecoveryTicket {
    pub id: String,
    pub effect_revision: u64,
    pub hook_revision: u64,
    pub intent_digest: String,
    pub kind: HookRecoveryKind,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum HookResolution {
    Decision { decision: HookDecision },
    Error { message: String },
    Recorded,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HookReconciliation {
    pub ticket: HookRecoveryTicket,
    pub resolution: HookResolution,
}
impl HookReconciliation {
    pub(crate) fn validate(&self) -> Result<(), Error> {
        if !digest_id(&self.ticket.id)
            || !digest_id(&self.ticket.intent_digest)
            || self.ticket.effect_revision == 0
            || self.ticket.hook_revision == 0
            || matches!(&self.resolution, HookResolution::Error { message } if message.is_empty() || message.len() > 8192)
            || serde_json::to_vec(self).map_err(checkpoint)?.len() > 1024 * 1024
        {
            return Err(checkpoint("invalid Hook reconciliation ticket or result"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookRecoveryTarget {
    pub ticket: HookRecoveryTicket,
    pub event: HookEvent,
    pub tool: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookRecoveryPage {
    pub schema_version: u32,
    pub targets: Vec<HookRecoveryTarget>,
    pub next: Option<String>,
}

pub(crate) fn checkpoint(error: impl std::fmt::Display) -> Error {
    Error::Checkpoint(error.to_string())
}
pub(crate) fn digest_id(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|c| c.is_ascii_hexdigit())
}

#[cfg(any(feature = "sqlite", feature = "workflow", feature = "network-storage"))]
pub(crate) fn parent_fingerprint(state: &RunState, event: &HookEvent) -> Result<String, Error> {
    let (_, _, _, _, operation): (String, String, crate::registry::ModuleRef, String, String) =
        serde_json::from_str(&event.id).map_err(checkpoint)?;
    let mut state = state.clone();
    state.control_sequence = 0;
    state.hook_progress.facts.retain(|fact| {
        !matches!(fact.name.as_str(), "turn_error" | "turn_cancelled")
            || fact.operation == operation
    });
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&state).map_err(checkpoint)?)
    ))
}

pub(crate) fn bind(
    bus: &HookBus,
    registration: &HookRegistration,
    event: &HookEvent,
    context: &mut RunContext,
) {
    if let Some(control) = context.capabilities.get::<NativeControl>() {
        let scope = Scope::new(control, bus, registration, event, context);
        context.capabilities.insert(scope);
    }
}

pub(crate) fn bind_record(context: &mut RunContext, key: &str) {
    if let Some(scope) = context.capabilities.get::<Scope>() {
        let mut scope = scope.as_ref().clone();
        scope.journal_key = Some(key.into());
        context.capabilities.insert(scope);
    }
}

/// Native authority is installed only by a fenced Supervisor, never by JSON.
pub fn recovery_identity(context: &RunContext) -> Option<String> {
    context
        .capabilities
        .get::<Scope>()
        .map(|scope| scope.identity())
}

/// Replay a known result, or stop on a recorded unknown primitive intent.
pub async fn replay(
    context: &RunContext,
    call: &ToolCall,
    revision: &str,
    dispatch: &dyn ToolDispatch,
) -> Result<Option<Result<TypedToolOutput, ToolError>>, Error> {
    if let Some(scope) = context.capabilities.get::<Scope>() {
        return scope.replay(context, call, revision, dispatch).await;
    }
    Ok(None)
}

/// Call only after the original schema and permission admission succeeds.
pub async fn start(
    context: &RunContext,
    call: &ToolCall,
    revision: &str,
    dispatch: &dyn ToolDispatch,
) -> Result<(), Error> {
    if let Some(scope) = context.capabilities.get::<Scope>() {
        return scope.start(context, call, revision, dispatch).await;
    }
    Ok(())
}

pub async fn complete(
    context: &RunContext,
    call: &ToolCall,
    revision: &str,
    dispatch: &dyn ToolDispatch,
    result: &Result<TypedToolOutput, ToolError>,
) -> Result<(), Error> {
    if let Some(scope) = context.capabilities.get::<Scope>() {
        return scope
            .complete(context, call, revision, dispatch, result)
            .await;
    }
    Ok(())
}

pub(crate) async fn reconciled(context: &RunContext) -> Result<Option<String>, Error> {
    if let Some(scope) = context.capabilities.get::<Scope>() {
        return scope.reconciled().await;
    }
    Ok(None)
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) fn check_decision(
    declaration: &EventDeclaration,
    decision: &HookDecision,
) -> Result<(), Error> {
    declaration.check(decision)
}
