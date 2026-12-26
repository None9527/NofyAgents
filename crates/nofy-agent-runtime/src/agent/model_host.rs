use super::*;

impl AgentHost<'_> {
    pub(super) async fn ensure_native_epoch_adapter(&mut self) -> Result<(), Error> {
        if self.state.native_epoch_projections.is_empty()
            && self.state.native_scope_proofs.is_empty()
        {
            return Ok(());
        }
        let model = self.agent.sampled_model()?;
        let adapter = model.native_epoch_identity()?;
        let paused = || Error::GovernancePaused(json!({"kind":"native_epoch_adapter_changed"}));
        let Some(adapter) = adapter
            .as_deref()
            .filter(|value| !value.is_empty() && value.len() <= 4096)
        else {
            return Err(paused());
        };
        let foreign = self
            .state
            .native_epoch_projections
            .iter()
            .any(|p| p.certificate.adapter_identity != adapter)
            || self
                .state
                .native_scope_proofs
                .iter()
                .any(|p| p.certificate.adapter_identity != adapter);
        let Some(handoff) = self
            .state
            .native_epoch_handoff
            .as_ref()
            .filter(|handoff| handoff.composition == self.agent.composition)
        else {
            // Unapproved adapter drift, including ordinary SDK runs and
            // same-release restores, continues to fail closed.
            return if foreign { Err(paused()) } else { Ok(()) };
        };
        if !handoff.permits(&self.state, adapter)? {
            return Err(paused());
        }
        if let Some(consumer) = &handoff.consumer_adapter {
            return if consumer == adapter {
                Ok(())
            } else {
                Err(paused())
            };
        }
        if handoff.run_id != self.context.run_id
            || self.state.execution_run_id.as_deref() != Some(self.context.run_id.as_str())
            || self.state.has_pending_work()
        {
            return Err(paused());
        }
        // The original producer certificate is kept verbatim. Before the
        // first new sample, the newly authorized consumer must accept the
        // exact ordinary working view, not a reinterpreted opaque block.
        let projected = crate::context_policy::projected_messages(&self.state)?;
        model.validate_live_history(&projected).await?;
        self.state
            .native_epoch_handoff
            .as_mut()
            .expect("handoff checked above")
            .consumer_adapter = Some(adapter.to_owned());
        self.commit().await?;
        Ok(())
    }
    pub(super) async fn model_step(&mut self) -> Result<Step<RunOutcome>, Error> {
        if self.state.pending_model.is_none() {
            if let Some(control) = self
                .run_recipe(crate::recipe::Boundary::BeforeModel, None)
                .await?
            {
                return Ok(control);
            }
            self.flush_recipe_feedback().await?;
        }
        let persistent_model = crate::model_journal::enabled(&self.context)
            || self
                .context
                .capabilities
                .get::<crate::governance::BudgetControl>()
                .is_some();
        let pending = if let Some(pending) = self.state.pending_model.clone() {
            if self.context_revisions().await? != pending.context_revisions {
                return Err(Error::GovernancePaused(
                    json!({"kind":"model_context_changed","operation_id":pending.operation_id}),
                ));
            }
            pending
        } else {
            let request = match self.model_hook_request().await? {
                Ok(request) => request,
                Err(control) => return Ok(control),
            };
            self.state.steps += 1;
            self.state.model_sequence = self
                .state
                .model_sequence
                .checked_add(1)
                .ok_or_else(|| Error::Checkpoint("model sequence exhausted".into()))?;
            let pending = crate::model::PendingModel {
                operation_id: serde_json::to_string(&(
                    "model",
                    &self.context.thread_id,
                    &self.context.run_id,
                    self.state.model_sequence,
                ))
                .map_err(|e| Error::Checkpoint(e.to_string()))?,
                request,
                context_revisions: self.context_revisions().await?,
            };
            if persistent_model {
                self.state.pending_model = Some(pending.clone());
            }
            self.state.hook_progress.prepared_sources = None;
            self.commit().await?;
            pending
        };
        self.ensure_native_epoch_adapter().await?;
        self.emit(RunEvent::ModelStarted {
            step: self.state.steps,
        })
        .await?;
        let hosted_dependencies = crate::model::has_hosted_tools(&pending.request);
        let direct_names: std::collections::BTreeMap<String, String> = if pending
            .request
            .settings
            .get("json_schema")
            .is_some_and(|schema| !schema.is_null())
            || pending
                .request
                .settings
                .get("response_format")
                .is_some_and(|schema| !schema.is_null())
        {
            Default::default()
        } else {
            pending
                .request
                .tools
                .iter()
                .filter_map(|tool| {
                    self.tools.get(&tool.function.name).and_then(|entry| {
                        entry
                            .dispatch
                            .direct_result_contract()
                            .map(|contract| (tool.function.name.clone(), contract.identity))
                    })
                })
                .collect()
        };
        let result = crate::governance::sample_model(
            self.agent.sampled_model()?,
            pending.request,
            &self.context,
            &pending.operation_id,
            true,
            |delta| self.emit(RunEvent::ModelDelta { delta }),
        )
        .await;
        // A known cancellation is settled by the shared boundary. Explicitly
        // continuing starts another logical request; an abruptly lost worker
        // retains its pending identity and must reconcile the claimed intent.
        if matches!(result, Err(Error::Cancelled)) && persistent_model {
            self.state.pending_model = None;
            self.state.hook_progress.prepared_model = None;
            self.commit().await?;
        }
        let response = result?;

        let mut ids = std::collections::HashSet::new();
        if response
            .tool_calls
            .iter()
            .any(|call| call.id.is_empty() || !ids.insert(&call.id))
        {
            return Err(Error::Model("empty or duplicate tool call id".into()));
        }
        for (call_id, parse_error) in &response.malformed_tool_calls {
            if !ids.contains(call_id) {
                return Err(Error::Model(
                    "malformed tool call error does not match any tool call id".into(),
                ));
            }
            if parse_error.message.len() > 4096
                || parse_error
                    .raw_excerpt
                    .as_ref()
                    .is_some_and(|raw| raw.len() > 8192)
            {
                return Err(Error::Model(
                    "malformed tool call error exceeds metadata bounds".into(),
                ));
            }
        }
        self.state.input_tokens = self
            .state
            .input_tokens
            .saturating_add(response.input_tokens);
        self.state.output_tokens = self
            .state
            .output_tokens
            .saturating_add(response.output_tokens);
        if persistent_model
            && self
                .agent
                .context_policies
                .iter()
                .any(|(_, policy)| policy.records_native_exchanges())
            && let Some(boundary) = crate::model::native_epoch::NativeExchangeBoundary::record(
                self.state.messages.len(),
                &pending.operation_id,
                &response,
                hosted_dependencies,
            )?
        {
            self.state.native_exchanges.push(boundary);
        }
        if response.messages.is_empty() {
            self.state.messages.push(Message::Assistant {
                content: response.output.clone(),
                tool_calls: response.tool_calls.clone(),
            });
        } else {
            self.state.messages.extend(response.messages);
        }
        // Only an explicitly advertised, single final-result call is eligible;
        // a parallel batch, a normal tool, malformed input or a refusal never
        // turns into a terminal answer. Persist the original call, including
        // arguments, so later hooks/middleware cannot silently change intent.
        self.state.direct_result = None;
        self.state.direct_result_intent = if response.tool_calls.len() == 1
            && response.malformed_tool_calls.is_empty()
            && response.info.refusal.is_none()
            && response.info.structured_output.is_none()
            && direct_names.contains_key(&response.tool_calls[0].name)
            && self
                .tools
                .get(&response.tool_calls[0].name)
                .is_some_and(|entry| {
                    entry.dispatch.direct_result_contract().is_some()
                        && entry.dispatch.should_advertise(&self.context.capabilities)
                }) {
            let call = response.tool_calls[0].clone();
            Some(crate::state::DirectResultIntent {
                contract_identity: direct_names[&call.name].clone(),
                call,
            })
        } else {
            None
        };
        self.state.pending_tools = response.tool_calls.into();
        self.state.malformed_tool_calls = response.malformed_tool_calls;
        self.state.complete = self.state.pending_tools.is_empty();
        self.state.output = response.output.clone();
        self.state.completion_info = response.info.clone();
        self.state.hook_progress.prepared_model = None;
        self.state.pending_model = None;
        self.queue_hook("after_model",self.hook_operation(&format!("model-result:{}",self.state.steps)),json!({"output":self.state.output,"info":self.state.completion_info,"tool_calls":self.state.pending_tools}));
        self.queue_recipe(crate::recipe::Boundary::AfterModel, None, None)?;
        self.commit().await?;
        self.emit(RunEvent::ModelUsage {
            input_tokens: response.input_tokens,
            output_tokens: response.output_tokens,
            info: response.info,
        })
        .await?;
        self.emit(RunEvent::ModelCompleted {
            output: response.output,
        })
        .await?;
        Ok(Step::Continue)
    }
}
