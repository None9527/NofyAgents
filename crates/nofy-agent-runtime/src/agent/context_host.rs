use super::*;
use crate::{context_policy::*, hooks::HookDecision};

impl Agent {
    pub fn with_context_policy(
        mut self,
        identity: impl Into<String>,
        policy: Arc<dyn ContextPolicy>,
    ) -> Result<Self, Error> {
        let identity = identity.into();
        if identity.trim().is_empty() || self.context_policies.iter().any(|(id, _)| id == &identity)
        {
            return Err(Error::Composition(
                "context policies need unique versioned identities".into(),
            ));
        }
        self.composition = crate::identity::extend(
            self.settings.scope_identity,
            serde_json::to_string(&(&self.composition, "context_policy", &identity))
                .map_err(|e| Error::Composition(e.to_string()))?,
        );
        self.context_policies.push((identity, policy));
        Ok(self)
    }
}
impl AgentHost<'_> {
    pub(super) async fn certify_completed_scope_evidence(&mut self) -> Result<(), Error> {
        if !self
            .agent
            .context_policies
            .iter()
            .any(|(_, policy)| policy.allows_historical_scopes())
        {
            return Ok(());
        }
        let model = self.agent.sampled_model()?;
        let Some(identity) = model.native_epoch_identity()? else {
            return Ok(());
        };
        let start = self.state.hook_progress.input_start_index.unwrap_or(0);
        let mut proofs = Vec::new();
        for boundary in &self.state.native_exchanges {
            if boundary.start < start
                || boundary.producer_adapter_identity.as_deref() != Some(identity.as_str())
                || self
                    .state
                    .native_scope_proofs
                    .iter()
                    .any(|p| p.operation_id == boundary.operation_id)
                || self
                    .state
                    .native_epoch_projections
                    .iter()
                    .any(|p| p.operation_id == boundary.operation_id)
            {
                continue;
            }
            if let Some(proof) =
                PreparedNativeEpoch::certify_closed(&self.state, boundary, model, &self.context)
                    .await?
            {
                proofs.push(proof);
            }
        }
        if !proofs.is_empty() {
            self.state.native_scope_proofs_mut().extend(proofs);
            self.commit().await?;
        }
        Ok(())
    }
    pub(super) async fn prepare_context(&mut self) -> Result<Option<Step<RunOutcome>>, Error> {
        self.ensure_native_epoch_adapter().await?;
        if self.agent.context_policies.is_empty() {
            return Ok(None);
        }
        if self.state.context_progress.step != self.state.steps {
            self.state.context_progress_mut().step = self.state.steps;
            self.state.context_progress_mut().completed.clear();
            self.state.context_progress_mut().pending = None;
        }
        let policies = self.agent.context_policies.clone();
        for (identity, policy) in &policies {
            if self.state.context_progress.completed.contains(identity) {
                continue;
            }
            let prepared = if let Some(pending) = self.state.context_progress.pending.clone() {
                if pending.policy != *identity {
                    return Err(Error::Checkpoint("pending context policy changed".into()));
                }
                pending
            } else {
                let mut native_epoch = None;
                let mut proposal = if policy.selects_native_epochs() {
                    let model = self.agent.sampled_model()?;
                    let adapter = model.native_epoch_identity()?;
                    policy
                        .plan_with_native_candidate_loader(&self.state, &self.context, &|| {
                            let candidates = match adapter.as_deref() {
                                Some(adapter) => native_epoch_candidates(&self.state, adapter)?,
                                None => Vec::new(),
                            };
                            Ok(candidates
                                .into_iter()
                                .filter(|candidate| {
                                    !self
                                        .state
                                        .context_progress
                                        .rejected_native_epochs
                                        .get(identity)
                                        .is_some_and(|items| {
                                            items.contains(&candidate.operation_id)
                                        })
                                })
                                .collect())
                        })
                        .await?
                } else {
                    policy.plan(&self.state, &self.context).await?
                };
                if let Some(plan) = proposal.as_ref()
                    && let Some(operation_id) = policy.native_epoch_selection(plan)?
                {
                    if !policy.selects_native_epochs() {
                        return Err(Error::Composition(
                            "native epoch selection requires explicit opt-in".into(),
                        ));
                    }
                    if self
                        .state
                        .context_progress
                        .rejected_native_epochs
                        .get(identity)
                        .is_some_and(|items| items.contains(&operation_id))
                    {
                        return Err(Error::Composition(
                            "context policy selected a rejected native source".into(),
                        ));
                    }
                    native_epoch = PreparedNativeEpoch::prepare(
                        &self.state,
                        &operation_id,
                        self.agent.sampled_model()?,
                        &self.context,
                    )
                    .await?;
                    if native_epoch.is_none() {
                        // Unsupported source: give the ordinary policy one
                        // chance to choose a locally eligible alternative.
                        proposal = policy.plan(&self.state, &self.context).await?;
                        if let Some(plan) = proposal.as_ref()
                            && policy.native_epoch_selection(plan)?.is_some()
                        {
                            return Err(Error::Composition(
                                "native epoch fallback selected an uncertified source".into(),
                            ));
                        }
                    }
                }
                let Some(plan) = proposal else {
                    self.state
                        .context_progress_mut()
                        .completed
                        .insert(identity.clone());
                    continue;
                };
                if serde_json::to_vec(&plan)
                    .map_err(|e| Error::Composition(e.to_string()))?
                    .len()
                    > 65536
                {
                    return Err(Error::Composition("context plan exceeds 64 KiB".into()));
                }
                self.state.context_progress_mut().sequence = self
                    .state
                    .context_progress
                    .sequence
                    .checked_add(1)
                    .ok_or_else(|| Error::Checkpoint("context sequence exhausted".into()))?;
                let prepared = PreparedContext {
                    policy: identity.clone(),
                    operation: self.hook_operation(&format!(
                        "compact:{}:{}:{}",
                        self.state.model_sequence,
                        self.state.steps,
                        self.state.context_progress.sequence
                    )),
                    plan,
                    native_epoch,
                };
                if policy.allows_historical_scopes()
                    && prepared.plan.get("manual").and_then(Value::as_bool) == Some(true)
                {
                    self.state.context_progress_mut().manual_context_input =
                        self.state.hook_progress.input_start_index;
                }
                self.state.context_progress_mut().pending = Some(prepared.clone());
                self.commit().await?;
                prepared
            };
            let gate = self
                .hook(
                    "before_compact",
                    &prepared.operation,
                    json!({"policy":identity,"plan":prepared.plan}),
                )
                .await?;
            match gate.control {
                HookDecision::Pause { reason } => return Ok(Some(self.hook_pause(reason))),
                HookDecision::Deny { .. } => {
                    self.state.context_progress_mut().pending = None;
                    self.state
                        .context_progress_mut()
                        .completed
                        .insert(identity.clone());
                    self.commit().await?;
                    continue;
                }
                _ => {}
            }
            let ((update, governance, kind), discard) = {
                let mut operation_context =
                    crate::governance::operation_context(&self.context, &prepared.operation);
                let observation =
                    std::sync::Arc::new(crate::governance::ContextDiscardObservation::default());
                operation_context
                    .capabilities
                    .insert_arc(observation.clone());
                let apply = async {
                    if let Some(epoch) = &prepared.native_epoch {
                        let proof = PreparedNativeEpoch::prepare(
                            &self.state,
                            &epoch.operation_id,
                            self.agent.sampled_model()?,
                            &operation_context,
                        )
                        .await?;
                        if proof.as_ref() != Some(epoch) {
                            return Err(Error::GovernancePaused(
                                json!({"kind":"native_epoch_proof_changed","operation_id":prepared.operation}),
                            ));
                        }
                        policy
                            .apply_certified_native_epoch(
                                &self.state,
                                &prepared.plan,
                                epoch,
                                &operation_context,
                            )
                            .await
                    } else {
                        policy
                            .apply_context_with_usage(
                                &self.state,
                                &prepared.plan,
                                &operation_context,
                            )
                            .await
                    }
                };
                tokio::pin!(apply);
                let result = tokio::select! {
                    biased;
                    _ = self.context.cancel.cancelled() => {
                        // Give admitted adapters a bounded opportunity to settle
                        // cancellation receipts before dropping their future.
                        let _ = tokio::time::timeout(std::time::Duration::from_millis(500), &mut apply).await;
                        return Err(crate::governance::cancellation_error(&self.context));
                    },
                    result = &mut apply => result?,
                };
                (result, observation.take()?)
            };
            if let Some(proof) = discard {
                // Only a private per-operation native observation can waive
                // another compaction attempt and avoid duplicate usage events.
                // An incomplete optional sample never changes the transcript.
                if update.messages != self.state.messages
                    || update.input_tokens != 0
                    || update.output_tokens != 0
                    || governance.is_some()
                    || kind != ContextUpdateKind::History
                {
                    return Err(Error::Checkpoint(
                        "discarded context sample changed retained state".into(),
                    ));
                }
                let mut update = update;
                update.input_tokens = proof.usage.input_tokens;
                update.output_tokens = proof.usage.output_tokens;
                update.metadata =
                    json!({"retained_original":true,"reason":"confirmed_context_length_discard"});
                if let Some(epoch) = prepared.native_epoch.as_ref() {
                    self.state
                        .context_progress
                        .rejected_native_epochs
                        .entry(identity.into())
                        .or_default()
                        .insert(epoch.operation_id.clone());
                } else if prepared
                    .plan
                    .get("historical_scope")
                    .and_then(Value::as_bool)
                    == Some(true)
                    && let (Some(start), Some(end)) = (
                        prepared.plan.get("start").and_then(Value::as_u64),
                        prepared.plan.get("keep").and_then(Value::as_u64),
                    )
                {
                    self.state
                        .context_progress
                        .rejected_native_epochs
                        .entry(identity.into())
                        .or_default()
                        .insert(format!("scope:{start}:{end}"));
                }
                let count = self.state.projected_messages()?.len();
                self.finish_context_inner(
                    identity,
                    prepared.operation,
                    count,
                    count,
                    update,
                    None,
                    false,
                    true,
                )
                .await?;
                return Ok(Some(Step::Continue));
            }
            // The new indexed policy cannot compact away a tool receipt
            // before a main model sample has actually consumed it.
            if policy.selects_native_epochs()
                && kind == ContextUpdateKind::Projection
                && unobserved_result_start(&self.state)
                    .is_some_and(|start| update.retained_from > start)
            {
                return Err(Error::Composition(
                    "context policy retired an unobserved tool result".into(),
                ));
            }
            if kind == ContextUpdateKind::HistoricalScope {
                if !policy.allows_historical_scopes() || prepared.native_epoch.is_some() {
                    return Err(Error::Composition(
                        "historical scope requires explicit opt-in".into(),
                    ));
                }
                self.commit_historical_scope(
                    identity,
                    prepared.operation,
                    &prepared.plan,
                    update,
                    governance,
                )
                .await?;
            } else if let Some(epoch) = prepared.native_epoch {
                self.commit_native_context(
                    identity,
                    prepared.operation,
                    update,
                    governance,
                    kind,
                    epoch,
                )
                .await?;
            } else {
                self.commit_context(
                    identity,
                    prepared.operation,
                    update,
                    governance,
                    policy.allows_active_projection(),
                    kind,
                )
                .await?;
            }
            return Ok(Some(Step::Continue));
        }
        Ok(None)
    }
    async fn commit_historical_scope(
        &mut self,
        identity: &str,
        operation: String,
        plan: &Value,
        mut update: ContextUpdate,
        governance: Option<Value>,
    ) -> Result<(), Error> {
        let current = self.state.projected_messages()?;
        let start = plan
            .get("start")
            .and_then(Value::as_u64)
            .ok_or_else(|| Error::Composition("missing scope start".into()))?
            as usize;
        let end = plan
            .get("keep")
            .and_then(Value::as_u64)
            .ok_or_else(|| Error::Composition("missing scope end".into()))?
            as usize;
        let reject_key = format!("scope:{start}:{end}");
        let mut projected = None;
        if update.messages != self.state.messages {
            let scope = HistoricalContextScope::from_update(&self.state, &update)?;
            if scope.start != start || scope.end != end {
                return Err(Error::Composition(
                    "historical scope changed prepared range".into(),
                ));
            }
            let mut next = self.state.clone();
            next.historical_context_scopes.push(scope);
            let view = projected_messages(&next)?;
            let estimate = |messages: &[Message]| {
                estimate_model_request_text(&ModelRequest {
                    messages: messages.to_vec(),
                    tools: Vec::new(),
                    settings: Value::Null,
                })
            };
            if estimate(&view)? < estimate(&current)?
                && serde_json::to_vec(&view)
                    .map_err(|e| Error::Composition(e.to_string()))?
                    .len()
                    < serde_json::to_vec(&current)
                        .map_err(|e| Error::Composition(e.to_string()))?
                        .len()
            {
                self.agent.validate_live_history(&view).await?;
                *self.state.historical_context_scopes_mut() = next.historical_context_scopes;
                projected = Some(view.len());
            }
        }
        if let Some(metadata) = update.metadata.as_object_mut() {
            metadata.insert(
                "historical_scope_applied".into(),
                json!(projected.is_some()),
            );
            if projected.is_none() {
                metadata.insert("retained_original".into(), json!(true));
                metadata
                    .entry("reason")
                    .or_insert(json!("historical_scope_nonshrinking"));
            }
        }
        if projected.is_none() {
            self.state
                .context_progress
                .rejected_native_epochs
                .entry(identity.into())
                .or_default()
                .insert(reject_key);
        }
        self.finish_context(
            identity,
            operation,
            current.len(),
            projected.unwrap_or(current.len()),
            update,
            governance,
            projected.is_some(),
        )
        .await
    }
    async fn commit_native_context(
        &mut self,
        identity: &str,
        operation: String,
        mut update: ContextUpdate,
        governance: Option<Value>,
        kind: ContextUpdateKind,
        epoch: PreparedNativeEpoch,
    ) -> Result<(), Error> {
        let current = self.state.projected_messages()?;
        let before = current.len();
        if kind == ContextUpdateKind::History {
            if update.messages != self.state.messages {
                return Err(Error::Composition(
                    "native epoch policy attempted destructive history replacement".into(),
                ));
            }
            if update
                .metadata
                .get("retained_original")
                .and_then(Value::as_bool)
                == Some(true)
            {
                self.state
                    .context_progress
                    .rejected_native_epochs
                    .entry(identity.into())
                    .or_default()
                    .insert(epoch.operation_id);
                if let Some(metadata) = update.metadata.as_object_mut() {
                    metadata.insert(
                        "native_epoch_source_digest".into(),
                        json!(epoch.certificate.source_digest),
                    );
                }
            }
            return self
                .finish_context(
                    identity, operation, before, before, update, governance, false,
                )
                .await;
        }
        let start = epoch.start;
        let end = epoch.end;
        if update.retained_at != start + 1
            || update.retained_from != end
            || update.messages.get(..start) != self.state.messages.get(..start)
            || update.messages.get(start + 1..) != self.state.messages.get(end..)
        {
            return Err(Error::Composition(
                "native epoch update changed the certified range".into(),
            ));
        }
        let Some(Message::Assistant {
            content,
            tool_calls,
        }) = update.messages.get(start)
        else {
            return Err(Error::Composition(
                "native epoch must return an assistant note".into(),
            ));
        };
        if !tool_calls.is_empty() || content.trim().is_empty() {
            return Err(Error::Composition("invalid native epoch note".into()));
        }
        let projection = NativeEpochProjection {
            operation_id: epoch.operation_id,
            start,
            end,
            certificate: epoch.certificate,
            working_note: content.clone(),
        };
        let bytes = |messages: &[Message]| {
            serde_json::to_vec(messages)
                .map(|v| v.len())
                .map_err(|e| Error::Composition(e.to_string()))
        };
        let estimate = |messages: &[Message]| {
            estimate_model_request_text(&ModelRequest {
                messages: messages.to_vec(),
                tools: Vec::new(),
                settings: Value::Null,
            })
        };
        let mut candidate = self.state.clone();
        // Compare the actual labeled note against raw source first, then
        // against the previous model-visible projection, not hidden values.
        // A benign nonshrinking note is a settled sample with no new overlay.
        let new_note = projection.model_note();
        let original = self
            .state
            .messages
            .get(start..end)
            .ok_or_else(|| Error::Composition("native epoch source disappeared".into()))?;
        let raw_smaller = bytes(&[new_note])? < bytes(original)?;
        let prospective = if raw_smaller {
            projection.install(&mut candidate)?;
            let view = projected_messages(&candidate)?;
            if bytes(&view)? < bytes(&current)? && estimate(&view)? < estimate(&current)? {
                Some(view)
            } else {
                None
            }
        } else {
            None
        };
        let Some(messages) = prospective else {
            if let Some(metadata) = update.metadata.as_object_mut() {
                metadata.insert("retained_original".into(), json!(true));
                metadata.insert("reason".into(), json!("native_epoch_nonshrinking"));
                if let Some(value) = metadata.get("before_tokens").cloned() {
                    metadata.insert("after_tokens".into(), value);
                }
                if let Some(value) = metadata.get("before_bytes").cloned() {
                    metadata.insert("after_bytes".into(), value);
                }
            }
            self.state
                .context_progress
                .rejected_native_epochs
                .entry(identity.into())
                .or_default()
                .insert(projection.operation_id.clone());
            if let Some(metadata) = update.metadata.as_object_mut() {
                metadata.insert(
                    "native_epoch_source_digest".into(),
                    json!(projection.certificate.source_digest),
                );
            }
            return self
                .finish_context(
                    identity, operation, before, before, update, governance, false,
                )
                .await;
        };
        if bytes(&messages)? > 16 * 1024 * 1024 {
            return Err(Error::Composition(
                "native epoch context exceeds 16 MiB".into(),
            ));
        }
        if let Some(metadata) = update.metadata.as_object_mut() {
            metadata.insert("native_epoch_applied".into(), json!(true));
            metadata.insert(
                "native_epoch_source_digest".into(),
                json!(projection.certificate.source_digest),
            );
        }
        self.agent.validate_live_history(&messages).await?;
        *self.state.native_epoch_projections_mut() = candidate.native_epoch_projections;
        self.finish_context(
            identity,
            operation,
            before,
            messages.len(),
            update,
            governance,
            true,
        )
        .await
    }
    async fn commit_context(
        &mut self,
        identity: &str,
        operation: String,
        mut update: ContextUpdate,
        governance: Option<Value>,
        allows_active_projection: bool,
        kind: ContextUpdateKind,
    ) -> Result<(), Error> {
        if kind == ContextUpdateKind::Projection {
            if !allows_active_projection {
                return Err(Error::Composition(
                    "context projection requires explicit policy permission".into(),
                ));
            }
            let before = self.state.projected_messages()?.len();
            let projection = ActiveContextProjection::from_update(&self.state, &update)?;
            // Validate the prospective view before mutating the live state.
            let mut candidate = self.state.clone();
            projection.install(&mut candidate);
            let messages = projected_messages(&candidate)?;
            self.agent.validate_live_history(&messages).await?;
            if serde_json::to_vec(&messages)
                .map_err(|e| Error::Composition(e.to_string()))?
                .len()
                > 16 * 1024 * 1024
            {
                return Err(Error::Composition(
                    "projected context exceeds 16 MiB".into(),
                ));
            }
            self.state.context_progress_mut().active_projections =
                candidate.context_progress.active_projections;
            return self
                .finish_context(
                    identity,
                    operation,
                    before,
                    messages.len(),
                    update,
                    governance,
                    true,
                )
                .await;
        }
        // An active projection refers to the original message indices. Do not
        // allow a legacy update to shift or replace those indices mid-turn.
        if !self.state.context_progress.active_projections.is_empty()
            || !self.state.native_epoch_projections.is_empty()
            || !self.state.historical_context_scopes.is_empty()
            || !self.state.native_scope_proofs.is_empty()
            || !self.state.committed_tool_evidence.is_empty()
        {
            if update.messages != self.state.messages {
                return Err(Error::Composition(
                    "historical replacement would invalidate an active context projection".into(),
                ));
            }
            let count = self.state.projected_messages()?.len();
            return self
                .finish_context(identity, operation, count, count, update, governance, false)
                .await;
        }
        let retained = self
            .state
            .messages
            .get(update.retained_from..)
            .ok_or_else(|| {
                Error::Composition("context policy returned an invalid retained range".into())
            })?;
        let end = update
            .retained_at
            .checked_add(retained.len())
            .ok_or_else(|| Error::Composition("context range overflow".into()))?;
        if update.messages.get(update.retained_at..end) != Some(retained)
            || self.state.messages.first().is_some_and(|first| {
                matches!(first, Message::System { .. }) && update.messages.first() != Some(first)
            })
            || self
                .state
                .hook_progress
                .input_start_index
                .is_some_and(|start| start < update.retained_from)
        {
            return Err(Error::Composition(
                "context policy changed the system prefix or current turn".into(),
            ));
        }
        if serde_json::to_vec(&update.messages)
            .map_err(|e| Error::Composition(e.to_string()))?
            .len()
            > 16 * 1024 * 1024
        {
            return Err(Error::Composition(
                "compacted context exceeds 16 MiB".into(),
            ));
        }
        let before = self.state.messages.len();
        self.state.hook_progress_mut().input_start_index = self
            .state
            .hook_progress
            .input_start_index
            .map(|index| index - update.retained_from + update.retained_at);
        self.state.hook_progress_mut().synthetic_inputs = self
            .state
            .hook_progress
            .synthetic_inputs
            .iter()
            .filter(|index| **index >= update.retained_from)
            .map(|index| index - update.retained_from + update.retained_at)
            .chain(
                (0..update.messages.len())
                    .filter(|index| *index < update.retained_at || *index >= end),
            )
            .collect();
        // Legacy destructive replacement invalidates raw-index exchange provenance.
        self.state.native_exchanges_mut().clear();
        self.state.native_scope_proofs_mut().clear();
        self.state.native_epoch_projections_mut().clear();
        *self.state.native_epoch_handoff_mut() = None;
        self.state
            .replace_history(std::mem::take(&mut update.messages));
        self.state.input_progress_mut().capture = self
            .state
            .input_progress
            .capture
            .iter()
            .filter(|(index, _)| **index >= update.retained_from)
            .map(|(index, message)| {
                (
                    index - update.retained_from + update.retained_at,
                    message.clone(),
                )
            })
            .collect();
        let after = self.state.messages.len();
        self.finish_context(
            identity,
            operation,
            before,
            after,
            update,
            governance,
            allows_active_projection && after < before,
        )
        .await
    }
    async fn finish_context(
        &mut self,
        identity: &str,
        operation: String,
        before: usize,
        after: usize,
        update: ContextUpdate,
        governance: Option<Value>,
        replan: bool,
    ) -> Result<(), Error> {
        self.finish_context_inner(
            identity, operation, before, after, update, governance, replan, false,
        )
        .await
    }
    async fn finish_context_inner(
        &mut self,
        identity: &str,
        operation: String,
        before: usize,
        after: usize,
        update: ContextUpdate,
        governance: Option<Value>,
        replan: bool,
        usage_already_recorded: bool,
    ) -> Result<(), Error> {
        *self.state.input_tokens_mut() =
            self.state.input_tokens.saturating_add(update.input_tokens);
        *self.state.output_tokens_mut() = self
            .state
            .output_tokens
            .saturating_add(update.output_tokens);
        self.state.hook_progress_mut().prepared_model = None;
        self.state.context_progress_mut().pending = None;
        if !replan {
            self.state
                .context_progress_mut()
                .completed
                .insert(identity.into());
        }
        let diagnostic = [
            "before_tokens",
            "after_tokens",
            "before_bytes",
            "after_bytes",
            "retained_original",
            "native_epoch_applied",
            "historical_scope_applied",
            "deterministic_projection",
            "native_epoch_source_digest",
            "reason",
        ]
        .into_iter()
        .filter_map(|key| {
            update
                .metadata
                .get(key)
                .filter(|value| {
                    value.is_number()
                        || value.is_boolean()
                        || value.as_str().is_some_and(|s| s.len() <= 128)
                })
                .map(|value| (key.to_owned(), value.clone()))
        })
        .collect::<serde_json::Map<String, Value>>();
        self.queue_hook("after_compact", operation, json!({"policy":identity,"before_messages":before,"after_messages":after,"metadata":update.metadata}));
        self.commit().await?;
        if usage_already_recorded
            || (update.input_tokens == 0
                && update.output_tokens == 0
                && governance.is_none()
                && update.metadata.get("deterministic_projection") == Some(&json!(true)))
        {
            return self
                .emit(RunEvent::ContextProjection {
                    policy: identity.into(),
                    diagnostic: Value::Object(diagnostic),
                })
                .await;
        }
        self.emit(RunEvent::ModelUsage {
            input_tokens: update.input_tokens,
            output_tokens: update.output_tokens,
            info: crate::CompletionInfo {
                provider: match governance {
                    Some(receipt) => json!({"purpose":"context_compaction","policy":identity,"governance":receipt,"diagnostic":diagnostic}),
                    None => json!({"purpose":"context_compaction","policy":identity,"diagnostic":diagnostic}),
                },
                ..Default::default()
            },
        })
        .await
    }
}
