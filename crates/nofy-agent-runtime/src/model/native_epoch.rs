//! Native model-exchange provenance. An exchange is not an epoch boundary
//! until an opted-in adapter certifies stateless continuation. No raw foreign
//! reasoning state is rewritten by this module.
use crate::{Error, Message, ModelResponse, RunState, context_policy, system::content_digest};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeExchangeBoundary {
    pub operation_id: String,
    pub start: usize,
    pub model_end: usize,
    pub response_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub producer_adapter_identity: Option<String>,
    pub local_call_ids: Vec<String>,
    pub stop_reason: Option<String>,
    pub refused: bool,
    pub malformed_calls: bool,
    pub hosted_dependencies: bool,
}

/// Raw native response goes only to its protocol adapter for certification.
/// The semantic working-view policy gets visible assistant text and previously
/// visible local results, never raw signed/opaque reasoning.
#[derive(Clone, Debug, Serialize)]
pub struct ClosedNativeExchange {
    pub start: usize,
    pub end: usize,
    pub operation_id: String,
    pub source_digest: String,
    pub producer_adapter_identity: Option<String>,
    pub native_messages: Vec<Message>,
    pub local_call_ids: Vec<String>,
    pub visible_local_results: Vec<Message>,
    pub stop_reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeEpochCertificate {
    pub source_digest: String,
    pub adapter_identity: String,
    /// Adapter-extracted, model-visible output only. Native reasoning is not
    /// copied into the semantic summary or normalized as verified evidence.
    pub assistant_text: String,
}

fn invalid(message: &str) -> Error {
    Error::Composition(format!("native exchange provenance: {message}"))
}

impl NativeExchangeBoundary {
    /// The caller invokes this only after a governed/journaled model sample
    /// completed, just before atomically committing its authoritative messages.
    pub(crate) fn record(
        start: usize,
        operation_id: &str,
        response: &ModelResponse,
        hosted_dependencies: bool,
    ) -> Result<Option<Self>, Error> {
        if response.messages.is_empty()
            || !response
                .messages
                .iter()
                .all(|m| matches!(m, Message::Opaque { .. }))
        {
            return Ok(None);
        }
        let boundary = Self {
            operation_id: operation_id.to_owned(),
            start,
            model_end: start
                .checked_add(response.messages.len())
                .ok_or_else(|| invalid("range overflow"))?,
            response_digest: content_digest(&response.messages)?,
            producer_adapter_identity: response
                .info
                .provider
                .get("_model_runtime")
                .and_then(|v| v.get("native_epoch_adapter"))
                .and_then(serde_json::Value::as_str)
                .filter(|v| !v.trim().is_empty() && v.len() <= 4096)
                .map(str::to_owned),
            local_call_ids: response
                .tool_calls
                .iter()
                .map(|call| call.id.clone())
                .collect(),
            stop_reason: response.info.stop_reason.clone(),
            refused: response.info.refusal.is_some(),
            malformed_calls: !response.malformed_tool_calls.is_empty(),
            hosted_dependencies,
        };
        if boundary.operation_id.is_empty()
            || boundary.local_call_ids.iter().any(String::is_empty)
            || boundary
                .local_call_ids
                .iter()
                .collect::<BTreeSet<_>>()
                .len()
                != boundary.local_call_ids.len()
        {
            return Err(invalid("empty or duplicate exchange identity"));
        }
        Ok(Some(boundary))
    }

    /// A conservative, exact closed-exchange query. Adjacent local results
    /// must match the original normalized call IDs one-for-one. Interleaved
    /// user inputs/opaque blocks, malformed calls and provider-hosted
    /// dependencies remain non-retirable, even if an adapter would accept a
    /// syntactically valid replacement request.
    pub fn closed(&self, state: &RunState) -> Result<Option<ClosedNativeExchange>, Error> {
        if state.pending_model.is_some()
            || !state.pending_tools.is_empty()
            || state.in_flight.is_some()
        {
            return Ok(None);
        }
        self.closed_history(state)
    }

    /// Re-check a historical closed source regardless of later in-flight work.
    /// Used to validate already committed model-view overlays, not to admit one.
    pub(crate) fn closed_history(
        &self,
        state: &RunState,
    ) -> Result<Option<ClosedNativeExchange>, Error> {
        if self.refused
            || self.malformed_calls
            || self.hosted_dependencies
            || !matches!(
                self.stop_reason.as_deref(),
                Some("stop" | "tool_calls" | "end_turn")
            )
        {
            return Ok(None);
        }
        let native = state
            .messages
            .get(self.start..self.model_end)
            .ok_or_else(|| invalid("response range absent"))?;
        if native.is_empty()
            || !native.iter().all(|m| matches!(m, Message::Opaque { .. }))
            || content_digest(&native)? != self.response_digest
        {
            return Err(invalid("response bytes differ from committed identity"));
        }
        if !state
            .messages
            .get(..self.start)
            .ok_or_else(|| invalid("invalid response anchor range"))?
            .iter()
            .any(|m| matches!(m, Message::User { .. } | Message::UserParts { .. }))
        {
            return Ok(None);
        }
        let mut expected = self
            .local_call_ids
            .iter()
            .map(String::as_str)
            .collect::<BTreeSet<_>>();
        if expected.len() != self.local_call_ids.len() || expected.contains("") {
            return Err(invalid("invalid local result identities"));
        }
        let mut end = self.model_end;
        let mut results = Vec::new();
        while !expected.is_empty() {
            let Some(message @ Message::Tool { call_id, .. }) = state.messages.get(end) else {
                return Ok(None);
            };
            if !expected.remove(call_id.as_str()) {
                return Ok(None);
            }
            let Some(visible) = context_policy::visible_epoch_tool(message) else {
                return Ok(None);
            };
            results.push(visible);
            end += 1;
        }
        if state
            .hook_progress
            .input_start_index
            .is_some_and(|i| (self.start..end).contains(&i))
            || state
                .input_progress
                .capture
                .range(self.start..end)
                .next()
                .is_some()
            || state
                .hook_progress
                .synthetic_inputs
                .iter()
                .any(|i| (self.start..end).contains(i))
            || matches!(state.messages.get(end), Some(Message::Tool { .. }))
        {
            return Ok(None);
        }
        Ok(Some(ClosedNativeExchange {
            start: self.start,
            end,
            operation_id: self.operation_id.clone(),
            source_digest: content_digest(
                &state
                    .messages
                    .get(self.start..end)
                    .ok_or_else(|| invalid("invalid response source range"))?,
            )?,
            producer_adapter_identity: self.producer_adapter_identity.clone(),
            native_messages: native.to_vec(),
            local_call_ids: self.local_call_ids.clone(),
            visible_local_results: results,
            stop_reason: self
                .stop_reason
                .clone()
                .ok_or_else(|| invalid("missing terminal reason"))?,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CompletionInfo, ToolCall};
    use serde_json::json;
    fn fixture() -> (RunState, NativeExchangeBoundary) {
        let response = ModelResponse {
            messages: vec![Message::Opaque {
                provider: "test/v1".into(),
                value: json!({"role":"assistant","content":"visible","reasoning_content":"opaque"}),
            }],
            output: "visible".into(),
            tool_calls: vec![ToolCall {
                id: "one".into(),
                name: "read".into(),
                arguments: json!({}),
            }],
            info: CompletionInfo {
                stop_reason: Some("tool_calls".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut state = RunState {
            messages: vec![
                Message::System {
                    content: "system".into(),
                },
                Message::User {
                    content: "goal".into(),
                },
            ],
            ..Default::default()
        };
        let boundary = NativeExchangeBoundary::record(2, "operation", &response, false)
            .unwrap()
            .unwrap();
        state.messages.extend(response.messages);
        state.messages.push(Message::Tool {call_id:"one".into(),is_error:false,
            content:json!({"tool_id":"read","value":{"private":"never-summary"},"model_output":[{"type":"text","text":"exact observed"}]})});
        state.hook_progress.input_start_index = Some(1);
        (state, boundary)
    }
    #[test]
    fn closed_native_exchange_is_exact_and_hidden_values_stay_out_of_visible_results() {
        let (state, boundary) = fixture();
        let closed = boundary.closed(&state).unwrap().unwrap();
        assert_eq!((closed.start, closed.end), (2, 4));
        let visible = serde_json::to_string(&closed.visible_local_results).unwrap();
        assert!(visible.contains("exact observed"));
        assert!(!visible.contains("never-summary"));
        assert_eq!(closed.native_messages, &state.messages[2..3]);
        assert_eq!(
            closed.source_digest,
            content_digest(&&state.messages[2..4]).unwrap()
        );
    }
    #[test]
    fn invalid_open_or_hosted_exchange_never_certifies() {
        let (mut state, boundary) = fixture();
        let mut hosted = boundary.clone();
        hosted.hosted_dependencies = true;
        assert!(hosted.closed(&state).unwrap().is_none());
        let mut truncated = boundary.clone();
        truncated.stop_reason = Some("length".into());
        assert!(truncated.closed(&state).unwrap().is_none());
        state.messages.insert(
            3,
            Message::User {
                content: "new constraint".into(),
            },
        );
        assert!(boundary.closed(&state).unwrap().is_none());
        state.messages.remove(3);
        state.messages[2] = Message::Opaque {
            provider: "test/v1".into(),
            value: json!({"role":"assistant","content":"forged"}),
        };
        assert!(boundary.closed(&state).is_err());
    }
}
