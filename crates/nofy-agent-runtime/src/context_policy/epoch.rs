//! Model-view overlay for a provably closed native exchange. Raw history and
//! prior individual tool projections remain independent evidence.
use crate::{
    Error, Message, Model, RunContext, RunState,
    model::native_epoch::{ClosedNativeExchange, NativeEpochCertificate, NativeExchangeBoundary},
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeEpochProjection {
    pub operation_id: String,
    pub start: usize,
    pub end: usize,
    pub certificate: NativeEpochCertificate,
    pub working_note: String,
}

/// A durable, turn-boundary consumer admission. The original adapter's
/// certificate is immutable; adoption binds exactly the existing semantic
/// projections to a new composition and subsequently to its concrete model.
/// Only the Session supervisor may establish this admission when adopting an
/// authorized release. A different model on an ordinary run/resume still
/// cannot silently consume another adapter's projection.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeEpochHandoff {
    pub(crate) run_id: String,
    pub(crate) composition: String,
    pub(crate) inherited: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) consumer_adapter: Option<String>,
}

impl NativeEpochHandoff {
    pub(crate) fn prepare(
        state: &RunState,
        run_id: &str,
        composition: &str,
    ) -> Result<Option<Self>, Error> {
        if state.native_epoch_projections.is_empty() && state.native_scope_proofs.is_empty() {
            return Ok(None);
        }
        if state.has_pending_work()
            || run_id.is_empty()
            || composition.is_empty()
            || state.execution_run_id.as_deref() == Some(run_id)
        {
            return Err(invalid("handoff requires a clean new session turn"));
        }
        // Validate the complete stored overlay (including overlapping ranges)
        // with its original certificates before authorizing another consumer.
        super::projected_messages(state)?;
        let mut inherited = std::collections::BTreeMap::new();
        for projection in &state.native_epoch_projections {
            if inherited
                .insert(
                    projection.operation_id.clone(),
                    crate::system::content_digest(projection)?,
                )
                .is_some()
            {
                return Err(invalid("duplicate inherited native epoch"));
            }
        }
        for proof in &state.native_scope_proofs {
            proof.evidence(state)?;
            if inherited
                .insert(
                    format!("proof:{}", proof.operation_id),
                    crate::system::content_digest(proof)?,
                )
                .is_some()
            {
                return Err(invalid("duplicate inherited scope proof"));
            }
        }
        for scope in &state.historical_context_scopes {
            let key = format!(
                "scope:{}:{}:{}",
                scope.start, scope.end, scope.source_digest
            );
            if inherited
                .insert(key, crate::system::content_digest(scope)?)
                .is_some()
            {
                return Err(invalid("duplicate inherited historical scope"));
            }
        }
        Ok(Some(Self {
            run_id: run_id.to_owned(),
            composition: composition.to_owned(),
            inherited,
            consumer_adapter: None,
        }))
    }

    pub(crate) fn permits(&self, state: &RunState, adapter: &str) -> Result<bool, Error> {
        let mut remaining = self.inherited.clone();
        for projection in &state.native_epoch_projections {
            let digest = crate::system::content_digest(projection)?;
            if let Some(expected) = remaining.remove(&projection.operation_id) {
                if expected != digest {
                    return Ok(false);
                }
            } else if projection.certificate.adapter_identity != adapter {
                return Ok(false);
            }
            // Current adapter can certify new projections itself. Every foreign
            // projection must be one exact pre-adoption, source-bound overlay.
        }
        for proof in &state.native_scope_proofs {
            let digest = crate::system::content_digest(proof)?;
            if let Some(expected) = remaining.remove(&format!("proof:{}", proof.operation_id)) {
                if expected != digest {
                    return Ok(false);
                }
            } else if proof.certificate.adapter_identity != adapter {
                return Ok(false);
            }
        }
        for scope in &state.historical_context_scopes {
            let key = format!(
                "scope:{}:{}:{}",
                scope.start, scope.end, scope.source_digest
            );
            if let Some(expected) = remaining.remove(&key)
                && expected != crate::system::content_digest(scope)?
            {
                return Ok(false);
            }
        }
        Ok(remaining.is_empty())
    }
}

/// Compact numeric and identity-only index; no native contents are exposed.
#[derive(Clone, Debug, Serialize)]
pub struct NativeEpochCandidate {
    pub operation_id: String,
    pub start: usize,
    pub end: usize,
    pub quarters: u64,
    pub sample_quarters: u64,
    pub bytes: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedNativeEpoch {
    pub operation_id: String,
    pub start: usize,
    pub end: usize,
    pub certificate: NativeEpochCertificate,
}

impl PreparedNativeEpoch {
    pub async fn prepare(
        state: &RunState,
        operation_id: &str,
        model: &dyn Model,
        context: &RunContext,
    ) -> Result<Option<Self>, Error> {
        let Some(boundary) = state
            .native_exchanges
            .iter()
            .find(|b| b.operation_id == operation_id)
        else {
            return Ok(None);
        };
        let Some(exchange) = boundary.closed(state)? else {
            return Ok(None);
        };
        if !eligible(state, &exchange) {
            return Ok(None);
        }
        let Some(certificate) = model.certify_native_epoch(&exchange, context).await? else {
            return Ok(None);
        };
        if certificate.source_digest != exchange.source_digest
            || exchange.producer_adapter_identity.as_deref()
                != Some(certificate.adapter_identity.as_str())
            || model.native_epoch_identity()?.as_deref()
                != Some(certificate.adapter_identity.as_str())
        {
            return Ok(None);
        }
        Ok(Some(Self {
            operation_id: exchange.operation_id,
            start: exchange.start,
            end: exchange.end,
            certificate,
        }))
    }

    /// Acquire visibility proof at the original producer before any model switch.
    /// This does not alter the working view or retire an active exchange.
    pub(crate) async fn certify_closed(
        state: &RunState,
        boundary: &NativeExchangeBoundary,
        model: &dyn Model,
        context: &RunContext,
    ) -> Result<Option<Self>, Error> {
        let Some(exchange) = boundary.closed(state)? else {
            return Ok(None);
        };
        let Some(certificate) = model.certify_native_epoch(&exchange, context).await? else {
            return Ok(None);
        };
        if certificate.source_digest != exchange.source_digest
            || exchange.producer_adapter_identity.as_deref()
                != Some(certificate.adapter_identity.as_str())
            || model.native_epoch_identity()?.as_deref()
                != Some(certificate.adapter_identity.as_str())
        {
            return Ok(None);
        }
        Ok(Some(Self {
            operation_id: exchange.operation_id,
            start: exchange.start,
            end: exchange.end,
            certificate,
        }))
    }
    pub(super) fn evidence(&self, state: &RunState) -> Result<Vec<Message>, Error> {
        let boundary = state
            .native_exchanges
            .iter()
            .find(|b| b.operation_id == self.operation_id)
            .ok_or_else(|| invalid("scope proof boundary missing"))?;
        let exchange = boundary
            .closed_history(state)?
            .ok_or_else(|| invalid("scope proof exchange not closed"))?;
        if self.start != exchange.start
            || self.end != exchange.end
            || self.certificate.source_digest != exchange.source_digest
            || exchange.producer_adapter_identity.as_deref()
                != Some(self.certificate.adapter_identity.as_str())
        {
            return Err(invalid("scope proof source changed"));
        }
        let mut result = vec![Message::Assistant {
            content: self.certificate.assistant_text.clone(),
            tool_calls: Vec::new(),
        }];
        result.extend(exchange.visible_local_results);
        Ok(result)
    }
    pub fn visible_source(
        &self,
        state: &RunState,
    ) -> Result<(Vec<Message>, Message, Message), Error> {
        let boundary = state
            .native_exchanges
            .iter()
            .find(|b| b.operation_id == self.operation_id)
            .ok_or_else(|| invalid("source boundary missing"))?;
        let exchange = boundary
            .closed(state)?
            .ok_or_else(|| invalid("source no longer closed"))?;
        if exchange.start != self.start
            || exchange.end != self.end
            || exchange.source_digest != self.certificate.source_digest
            || !eligible(state, &exchange)
        {
            return Err(invalid("prepared source changed"));
        }
        let mut source = vec![Message::Assistant {
            content: self.certificate.assistant_text.clone(),
            tool_calls: Vec::new(),
        }];
        source.extend(exchange.visible_local_results);
        let anchor = state
            .messages
            .get(..self.start)
            .ok_or_else(|| invalid("invalid epoch anchor"))?
            .iter()
            .rfind(|m| matches!(m, Message::User { .. } | Message::UserParts { .. }))
            .ok_or_else(|| invalid("source goal absent"))?;
        let turn = state
            .hook_progress
            .input_start_index
            .ok_or_else(|| invalid("active input absent"))?;
        let goal = state
            .input_progress
            .capture
            .get(&turn)
            .or_else(|| state.messages.get(turn))
            .ok_or_else(|| invalid("active goal absent"))?;
        if !matches!(goal, Message::User { .. } | Message::UserParts { .. }) {
            return Err(invalid("active goal is not a user input"));
        }
        Ok((source, anchor.clone(), goal.clone()))
    }
}

fn eligible(state: &RunState, exchange: &ClosedNativeExchange) -> bool {
    // A new accepted user input closes the prior native reasoning turn.
    // A locally closed tool pair alone does not prove provider reasoning
    // obligations are over within the current multi-step turn.
    state
        .hook_progress
        .input_start_index
        .is_some_and(|turn| exchange.end <= turn)
        && super::unobserved_result_start(state).is_none_or(|start| exchange.end <= start)
        && !state
            .historical_context_scopes
            .iter()
            .any(|p| exchange.start < p.end && p.start < exchange.end)
        && !state
            .native_epoch_projections
            .iter()
            .any(|p| exchange.start < p.end && p.start < exchange.end)
        && !state.context_progress.active_projections.iter().any(|p| {
            exchange.start < p.end
                && p.start < exchange.end
                && (p.start < exchange.start || p.end > exchange.end)
        })
}

pub fn native_epoch_candidates(
    state: &RunState,
    adapter: &str,
) -> Result<Vec<NativeEpochCandidate>, Error> {
    let mut result = Vec::new();
    for boundary in &state.native_exchanges {
        if boundary.producer_adapter_identity.as_deref() != Some(adapter)
            || state
                .native_epoch_projections
                .iter()
                .any(|p| p.operation_id == boundary.operation_id)
        {
            continue;
        }
        let Some(exchange) = boundary.closed(state)? else {
            continue;
        };
        if !eligible(state, &exchange) {
            continue;
        }
        // Use current projected size, not the original raw tool size if a
        // local tool projection has already been installed under this epoch.
        let mut current = Vec::new();
        let mut cursor = exchange.start;
        while cursor < exchange.end {
            if let Some(projection) = state
                .context_progress
                .active_projections
                .iter()
                .find(|p| p.start == cursor)
            {
                current.push(projection.summary.clone());
                cursor = projection.end;
            } else {
                let raw = state
                    .messages
                    .get(cursor)
                    .ok_or_else(|| invalid("missing epoch source"))?;
                current.push(super::visible_epoch_tool(raw).unwrap_or_else(|| raw.clone()));
                cursor += 1;
            }
        }
        let (quarters, bytes) = current.iter().try_fold((0u64, 0usize), |(q, b), m| {
            let encoded = serde_json::to_string(m).map_err(|e| invalid(&e.to_string()))?;
            let size = encoded
                .chars()
                .map(|c| if c.is_ascii() { 1u64 } else { 6 })
                .sum::<u64>();
            Ok::<_, Error>((
                q.saturating_add(size + 2),
                b.saturating_add(encoded.len() + 2),
            ))
        })?;
        // Conservative upper bound on the summary input independent of
        // prior local projections. Native reasoning is not actually passed
        // to this model, but unknown adapter lengths must not admit an
        // oversized summary request.
        let sample_quarters = exchange
            .native_messages
            .iter()
            .chain(&exchange.visible_local_results)
            .try_fold(0u64, |q, m| {
                let encoded = serde_json::to_string(m).map_err(|e| invalid(&e.to_string()))?;
                Ok::<_, Error>(
                    q.saturating_add(
                        encoded
                            .chars()
                            .map(|c| if c.is_ascii() { 1u64 } else { 6 })
                            .sum::<u64>()
                            + 2,
                    ),
                )
            })?;
        result.push(NativeEpochCandidate {
            operation_id: exchange.operation_id,
            start: exchange.start,
            end: exchange.end,
            quarters,
            sample_quarters,
            bytes,
        });
    }
    Ok(result)
}

fn invalid(reason: &str) -> Error {
    Error::Composition(format!("invalid native context epoch: {reason}"))
}

impl NativeEpochProjection {
    /// Build a candidate only from an opted-in model's pure certification of
    /// exact closed exchange evidence. The working note is not a fact receipt
    /// and must not grant authority. A caller still must validate the composed
    /// live history and commit atomically at a safe model boundary.
    pub async fn certify(
        state: &RunState,
        boundary: &NativeExchangeBoundary,
        model: &dyn Model,
        context: &RunContext,
        working_note: String,
    ) -> Result<Option<Self>, Error> {
        let Some(exchange) = boundary.closed(state)? else {
            return Ok(None);
        };
        let Some(certificate) = model.certify_native_epoch(&exchange, context).await? else {
            return Ok(None);
        };
        let candidate = Self {
            operation_id: exchange.operation_id.clone(),
            start: exchange.start,
            end: exchange.end,
            certificate,
            working_note,
        };
        candidate.validate(state)?;
        let mut next = state.clone();
        candidate.install(&mut next)?;
        model
            .validate_live_history(&super::projected_messages(&next)?)
            .await?;
        Ok(Some(candidate))
    }

    pub(crate) fn validate(&self, state: &RunState) -> Result<ClosedNativeExchange, Error> {
        let boundary = state
            .native_exchanges
            .iter()
            .find(|b| b.operation_id == self.operation_id)
            .ok_or_else(|| invalid("original native exchange receipt missing"))?;
        let exchange = boundary
            .closed_history(state)?
            .ok_or_else(|| invalid("original exchange not closed"))?;
        if exchange.start != self.start
            || exchange.end != self.end
            || exchange.source_digest != self.certificate.source_digest
            || exchange.producer_adapter_identity.as_deref()
                != Some(self.certificate.adapter_identity.as_str())
            || self.certificate.adapter_identity.trim().is_empty()
            || self.certificate.adapter_identity.len() > 4096
            || self.working_note.trim().is_empty()
        {
            return Err(invalid("certificate, source identity or note changed"));
        }
        let original = state
            .messages
            .get(self.start..self.end)
            .ok_or_else(|| invalid("source range absent"))?;
        if serde_json::to_vec(&self.model_note())
            .map_err(|e| invalid(&e.to_string()))?
            .len()
            >= serde_json::to_vec(original)
                .map_err(|e| invalid(&e.to_string()))?
                .len()
        {
            return Err(invalid(
                "epoch is not smaller than original native exchange",
            ));
        }
        Ok(exchange)
    }

    pub(crate) fn model_note(&self) -> Message {
        Message::Assistant {
            content: format!(
                "[Nofy native epoch model view; original source {} [{}..{}]; raw range, recall message_offset is relative (0 = assistant, then tool results); not a new effect]\n{}",
                self.certificate.source_digest, self.start, self.end, self.working_note
            ),
            tool_calls: Vec::new(),
        }
    }

    pub(crate) fn install(&self, state: &mut RunState) -> Result<(), Error> {
        self.validate(state)?;
        if state
            .native_epoch_projections
            .iter()
            .any(|p| self.start < p.end && p.start < self.end)
        {
            return Err(invalid("native epochs overlap"));
        }
        if state.context_progress.active_projections.iter().any(|p| {
            self.start < p.end && p.start < self.end && (p.start < self.start || p.end > self.end)
        }) {
            return Err(invalid(
                "native epoch crosses an existing source projection",
            ));
        }
        state.native_epoch_projections.push(self.clone());
        state.native_epoch_projections.sort_by_key(|p| p.start);
        Ok(())
    }

    /// Model-visible canonical evidence only; opaque reasoning is not
    /// exposed as a recall source. The raw native exchange remains stored.
    pub(crate) fn visible_evidence(&self, state: &RunState) -> Result<Vec<Message>, Error> {
        let exchange = self.validate(state)?;
        let mut messages = vec![Message::Assistant {
            content: self.certificate.assistant_text.clone(),
            tool_calls: Vec::new(),
        }];
        messages.extend(exchange.visible_local_results);
        Ok(messages)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CompletionInfo, ModelRequest, ModelResponse, ToolCall,
        context_policy::{
            ActiveContextProjection, ContextUpdate, projected_messages, projection_source_index,
            read_projected_evidence,
        },
        model::native_epoch::NativeExchangeBoundary,
    };
    use serde_json::json;

    struct PureAdapter {
        wrong: bool,
    }
    #[async_trait::async_trait]
    impl Model for PureAdapter {
        async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
            panic!("certification cannot invoke a model")
        }
        async fn validate_live_history(&self, messages: &[Message]) -> Result<(), Error> {
            assert!(!messages.iter().any(|m| matches!(m, Message::Opaque { .. })));
            Ok(())
        }
        async fn certify_native_epoch(
            &self,
            e: &ClosedNativeExchange,
            _: &RunContext,
        ) -> Result<Option<NativeEpochCertificate>, Error> {
            assert_eq!(e.local_call_ids, vec!["call-one"]);
            Ok(Some(NativeEpochCertificate {
                source_digest: if self.wrong {
                    "wrong".into()
                } else {
                    e.source_digest.clone()
                },
                adapter_identity: "fixture-adapter".into(),
                assistant_text: "visible native answer".into(),
            }))
        }
    }
    struct Conservative;
    #[async_trait::async_trait]
    impl Model for Conservative {
        async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
            panic!("not a provider request")
        }
    }
    fn fixture() -> RunState {
        let response = ModelResponse {
            messages: vec![Message::Opaque {
                provider: "fixture-native/v1".into(),
                value: json!({"role":"assistant","content":"visible native answer","reasoning_content":"SIGNED-NATIVE-RAW ".repeat(200)}),
            }],
            output: "visible native answer".into(),
            tool_calls: vec![ToolCall {
                id: "call-one".into(),
                name: "read".into(),
                arguments: json!({}),
            }],
            info: CompletionInfo {
                stop_reason: Some("tool_calls".into()),
                provider: json!({"_model_runtime":{"native_epoch_adapter":"fixture-adapter"}}),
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
                    content: "original goal".into(),
                },
            ],
            ..Default::default()
        };
        state.native_exchanges.push(
            NativeExchangeBoundary::record(2, "exchange-one", &response, false)
                .unwrap()
                .unwrap(),
        );
        state.messages.extend(response.messages);
        state.messages.push(Message::Tool {call_id:"call-one".into(),is_error:false,content:json!({
            "tool_id":"read","value":{"secret":"HIDDEN-BUSINESS"},"model_output":[{"type":"text","text":"EXACT-VISIBLE-ROW ".repeat(300)}]
        })});
        state.messages.push(Message::User {
            content: "latest correction wins".into(),
        });
        state.hook_progress.input_start_index = Some(4);
        let mut replacement = state.messages.clone();
        replacement[3] = Message::Tool {
            call_id: "call-one".into(),
            is_error: false,
            content: json!("visible result note"),
        };
        let update = ContextUpdate {
            messages: replacement,
            retained_from: 4,
            retained_at: 4,
            input_tokens: 0,
            output_tokens: 0,
            metadata: json!({}),
        };
        let projected = ActiveContextProjection::from_update(&state, &update).unwrap();
        projected.install(&mut state);
        state
    }

    #[tokio::test]
    async fn explicit_session_handoff_preserves_producer_and_rejects_changed_or_unapproved_epochs()
    {
        let mut state = fixture();
        let boundary = state.native_exchanges[0].clone();
        let projection = NativeEpochProjection::certify(
            &state,
            &boundary,
            &PureAdapter { wrong: false },
            &RunContext::new("thread", "old-run"),
            "visible portable note".into(),
        )
        .await
        .unwrap()
        .unwrap();
        projection.install(&mut state).unwrap();
        state.execution_run_id = Some("old-run".into());
        assert!(NativeEpochHandoff::prepare(&state, "old-run", "other-release").is_err());
        state.pending_tools.push_back(ToolCall {
            id: "pending".into(),
            name: "read".into(),
            arguments: json!({}),
        });
        assert!(NativeEpochHandoff::prepare(&state, "new-run", "other-release").is_err());
        state.pending_tools.clear();
        let handoff = NativeEpochHandoff::prepare(&state, "new-run", "other-release")
            .unwrap()
            .unwrap();
        assert!(handoff.consumer_adapter.is_none());
        assert!(handoff.permits(&state, "new-adapter").unwrap());
        assert_eq!(
            state.native_epoch_projections[0].certificate,
            projection.certificate
        );
        let serialized = serde_json::to_value(&handoff).unwrap();
        let restored: NativeEpochHandoff = serde_json::from_value(serialized).unwrap();
        assert!(restored.permits(&state, "new-adapter").unwrap());
        state.native_epoch_projections[0]
            .working_note
            .push_str(" changed");
        assert!(!restored.permits(&state, "new-adapter").unwrap());
        state.native_epoch_projections[0] = projection.clone();
        state.native_epoch_projections.clear();
        assert!(!restored.permits(&state, "new-adapter").unwrap());
        state.native_epoch_projections.push(projection.clone());
        let mut foreign = projection;
        foreign.operation_id = "not-admitted".into();
        state.native_epoch_projections.push(foreign);
        assert!(!restored.permits(&state, "new-adapter").unwrap());
    }

    #[tokio::test]
    async fn certified_epoch_shadows_local_note_but_retains_both_exact_scoped_sources() {
        let mut state = fixture();
        let boundary = state.native_exchanges[0].clone();
        let original = state.messages.clone();
        let local_digest = state.context_progress.active_projections[0]
            .source_digest
            .clone();
        let context = RunContext::new("thread", "run");
        assert!(
            NativeEpochProjection::certify(
                &state,
                &boundary,
                &Conservative,
                &context,
                "note".into()
            )
            .await
            .unwrap()
            .is_none()
        );
        assert!(
            NativeEpochProjection::certify(
                &state,
                &boundary,
                &PureAdapter { wrong: true },
                &context,
                "note".into()
            )
            .await
            .is_err()
        );
        let projection = NativeEpochProjection::certify(
            &state,
            &boundary,
            &PureAdapter { wrong: false },
            &context,
            "verified working evidence; latest correction preserved".into(),
        )
        .await
        .unwrap()
        .unwrap();
        projection.install(&mut state).unwrap();
        assert_eq!(state.messages, original);
        assert!(projection.install(&mut state).is_err());
        assert!(projection_source_index(&state).unwrap().spans.is_empty());
        let view = projected_messages(&state).unwrap();
        assert_eq!(view.len(), 4);
        assert_eq!(view.last(), original.last());
        let encoded = serde_json::to_string(&view).unwrap();
        assert!(!encoded.contains("SIGNED-NATIVE-RAW"));
        assert!(!encoded.contains("visible result note"));
        assert!(!encoded.contains("HIDDEN-BUSINESS"));
        let digest = projection.certificate.source_digest.clone();
        let native = read_projected_evidence(&state, &digest, 0, "/content", 0, 256).unwrap();
        assert!(
            native["json_fragment"]
                .as_str()
                .unwrap()
                .contains("visible native answer")
        );
        let original_tool = read_projected_evidence(
            &state,
            &local_digest,
            0,
            "/content/model_output/0/text",
            0,
            256,
        )
        .unwrap();
        let epoch_tool =
            read_projected_evidence(&state, &digest, 1, "/content/model_output/0/text", 0, 256)
                .unwrap();
        assert_eq!(original_tool["json_fragment"], epoch_tool["json_fragment"]);
        assert!(
            !serde_json::to_string(&epoch_tool)
                .unwrap()
                .contains("HIDDEN-BUSINESS")
        );
        assert!(read_projected_evidence(&state, &digest, 2, "", 0, 256).is_err());

        // A newer model may be in flight; historical epoch evidence is still
        // valid, but a new retirement cannot be certified mid-operation.
        state.pending_tools.push_back(ToolCall {
            id: "new-call".into(),
            name: "future".into(),
            arguments: json!({}),
        });
        assert!(boundary.closed(&state).unwrap().is_none());
        assert_eq!(projected_messages(&state).unwrap(), view);
        state.pending_tools.clear();

        #[cfg(feature = "sqlite")]
        {
            use crate::{Checkpoint, Checkpointer, durable::SqliteStore};
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("epoch.sqlite");
            let store = SqliteStore::open(&path).unwrap();
            store
                .save(
                    "thread",
                    None,
                    Checkpoint {
                        version: 1,
                        revision: 1,
                        composition: "epoch-fixture".into(),
                        state: state.clone(),
                    },
                )
                .await
                .unwrap();
            drop(store);
            let store = SqliteStore::open(&path).unwrap();
            let loaded = store.load("thread").await.unwrap().unwrap().state;
            assert_eq!(loaded.messages, original);
            assert_eq!(projected_messages(&loaded).unwrap(), view);
            assert_eq!(
                read_projected_evidence(
                    &loaded,
                    &digest,
                    1,
                    "/content/model_output/0/text",
                    0,
                    256
                )
                .unwrap()["json_fragment"],
                epoch_tool["json_fragment"]
            );
        }
    }
}
