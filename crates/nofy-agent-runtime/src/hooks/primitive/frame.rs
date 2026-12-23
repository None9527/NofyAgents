//! Portable checkpoint encoding and original Hook proof validation.
//! Native adapters load and commit these same immutable facts.
use super::*;
use crate::{
    Checkpoint,
    runtime_contract::{HookEffectIntent as Intent, effect_id},
};
use serde_json::Value;

#[derive(Serialize, Deserialize)]
pub(crate) struct Frame {
    pub(crate) version: u32,
    pub(crate) intent: Intent,
    pub(crate) result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reconciliation: Option<String>,
}

pub(crate) fn effect_key(id: &str) -> String {
    format!("hook-effect-v1:{id}")
}
pub(crate) fn frame_composition(intent: &Intent) -> Result<String, Error> {
    Ok(format!(
        "hook-effect/v1:{}",
        crate::system::content_digest(intent)?
    ))
}
pub(crate) fn decode(cp: &Checkpoint) -> Result<Frame, Error> {
    let frame: Frame = serde_json::from_value(cp.state.data.clone()).map_err(checkpoint)?;
    if cp.version != 1
        || frame.version != 1
        || cp.composition != frame_composition(&frame.intent)?
        || !digest_id(&frame.intent.id)
        || frame.intent.id
            != effect_id(
                &frame.intent.event_id,
                &frame.intent.hook,
                &frame.intent.journal_key,
            )
    {
        return Err(checkpoint("Hook effect intent identity changed"));
    }
    Ok(frame)
}
pub(crate) fn frame_checkpoint(frame: &Frame) -> Result<Checkpoint, Error> {
    Ok(Checkpoint {
        version: 1,
        revision: 0,
        composition: frame_composition(&frame.intent)?,
        state: RunState {
            data: serde_json::to_value(frame).map_err(checkpoint)?,
            ..Default::default()
        },
    })
}
pub(crate) fn command_key(root: &str, id: &str) -> String {
    crate::identity::key_hash("hook-resolution-v1", &[root, id])
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Resolution {
    pub(crate) root: String,
    pub(crate) command: String,
    pub(crate) receipt: HookReconciliation,
}

pub(crate) fn result_value(intent: &Intent, resolution: &HookResolution) -> Result<Value, Error> {
    let result: Result<TypedToolOutput, ToolError> = match resolution {
        HookResolution::Decision { decision } => {
            check_decision(&intent.declaration, decision)?;
            Ok(TypedToolOutput::from_value(
                nofy_tool::protocol::ToolId::new(&intent.tool).map_err(checkpoint)?,
                serde_json::to_value(decision).map_err(checkpoint)?,
            ))
        }
        HookResolution::Error { message } => {
            Err(ToolError::custom("reconciled_hook", message.clone()))
        }
        HookResolution::Recorded => {
            return Err(checkpoint("Hook receipt requires a recorded result"));
        }
    };
    serde_json::to_value(result).map_err(checkpoint)
}

pub(crate) fn finish_outer(
    cp: &mut Checkpoint,
    saved: &mut crate::hooks::journal::Saved,
    intent: &Intent,
    result: &Value,
) -> Result<(), Error> {
    let result: Result<TypedToolOutput, ToolError> =
        serde_json::from_value(result.clone()).map_err(checkpoint)?;
    let decision = match result {
        Ok(output) => serde_json::from_value::<HookDecision>(output.value)
            .map_err(|error| Error::Composition(format!("invalid hook decision: {error}")))
            .and_then(|decision| {
                check_decision(&intent.declaration, &decision)?;
                Ok(decision)
            }),
        Err(error) => Err(Error::Tool(error.to_string())),
    };
    match decision {
        Ok(decision) => {
            saved.decision = Some(decision);
            saved.error = None;
        }
        Err(error) => {
            saved.decision = Some(HookDecision::Continue);
            saved.error = Some(error.to_string());
        }
    }
    saved.resolved = false;
    cp.state.data = serde_json::to_value(saved).map_err(checkpoint)?;
    Ok(())
}

pub(crate) fn validate_outer(
    cp: &Checkpoint,
    intent: &Intent,
) -> Result<crate::hooks::journal::Saved, Error> {
    let saved: crate::hooks::journal::Saved =
        serde_json::from_value(cp.state.data.clone()).map_err(checkpoint)?;
    if cp.version != 1
        || cp.composition != intent.bus
        || saved.hook != intent.hook
        || saved.event.id != intent.event_id
        || crate::system::content_digest(&saved.event)? != intent.event_digest
        || saved.event.scope.root_run_id != intent.root
        || saved.controller.is_some()
        || saved.resume.as_deref() != Some(intent.authority.as_str())
    {
        return Err(checkpoint("original Hook effect authority changed"));
    }
    Ok(saved)
}
pub(crate) fn source_matches_checkpoint(
    cp: &Checkpoint,
    intent: &Intent,
    event: &HookEvent,
) -> Result<bool, Error> {
    let owner = if intent.source.graph {
        cp.state.data.get("run_id").and_then(Value::as_str) == Some(event.scope.run_id.as_str())
    } else {
        cp.state
            .execution_run_id
            .as_deref()
            .or(cp.state.hook_progress.run_id.as_deref())
            == Some(event.scope.run_id.as_str())
    };
    Ok(cp.version == 1
        && cp.composition == intent.source.composition
        && owner
        && parent_fingerprint(&cp.state, event)? == intent.source.fingerprint)
}
