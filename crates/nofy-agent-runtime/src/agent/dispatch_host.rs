use super::*;

fn negative_input_key(
    dispatch: &dyn nofy_tool::runtime::ToolDispatch,
    call: &ToolCall,
    tool_revision: &str,
) -> Result<Option<String>, Error> {
    if dispatch.approval_effect() != nofy_tool::runtime::dispatch::ApprovalEffect::ReadOnly {
        return Ok(None);
    }
    dispatch
        .recovery_identity()
        .map(|identity| {
            crate::system::content_digest(&(tool_revision, &call.name, identity, &call.arguments))
        })
        .transpose()
}

impl AgentHost<'_> {
    pub(super) async fn commit(&mut self) -> Result<(), Error> {
        self.commit_with_media(None).await
    }
    async fn commit_with_media(
        &mut self,
        media: Option<crate::media::ToolMediaCommit>,
    ) -> Result<(), Error> {
        crate::events::flush_event_sink(&self.context).await?;
        if let Some(store) = &self.agent.checkpoint {
            let next = self
                .revision
                .unwrap_or(0)
                .checked_add(1)
                .ok_or_else(|| Error::Checkpoint("checkpoint revision exhausted".into()))?;
            if let Some(media) = media {
                // Media publication uses the existing atomic whole-state
                // validation; never carry a prior receipt through this commit.
                #[cfg(any(feature = "sqlite", feature = "network-storage"))]
                self.state.install_seal(None);
                let checkpoint = Checkpoint {
                    version: 1,
                    revision: next,
                    composition: self.agent.composition.clone(),
                    state: self.state.clone(),
                };
                store
                    .save_tool_media(&self.key, self.revision, checkpoint, media)
                    .await?;
            } else {
                #[cfg(any(feature = "sqlite", feature = "network-storage"))]
                {
                    let write = self.state.prepare_write(
                        &self.key,
                        self.revision,
                        next,
                        &self.agent.composition,
                        store.fencing_epoch(),
                    )?;
                    let receipt = store.save_native(&self.key, self.revision, write).await?;
                    self.state.install_seal(receipt);
                }
                #[cfg(not(any(feature = "sqlite", feature = "network-storage")))]
                store
                    .save(
                        &self.key,
                        self.revision,
                        Checkpoint {
                            version: 1,
                            revision: next,
                            composition: self.agent.composition.clone(),
                            state: self.state.clone(),
                        },
                    )
                    .await?;
            }
            self.revision = Some(next);
        } else if media.is_some() {
            return Err(Error::Checkpoint(
                "tool media needs native checkpoint commit".into(),
            ));
        }
        Ok(())
    }
    pub(super) async fn emit(&self, event: RunEvent) -> Result<(), Error> {
        publish_event(self.agent, &self.context, self.events.as_ref(), event).await
    }
    pub(super) async fn tool(
        &mut self,
        mut call: ToolCall,
        resume: bool,
    ) -> Result<Step<RunOutcome>, Error> {
        if let Some(parse_error) = self.state.malformed_tool_calls_mut().remove(&call.id) {
            let reason = parse_error.format_for_model(&call.name);
            self.reject_hook_tool(&call, reason, "parse").await?;
            return Ok(Step::Continue);
        }
        let original_id = call.id.clone();
        if let Some(control) = self.prepare_hook_tool(&mut call, resume).await? {
            return Ok(control);
        }
        if !resume && self.agent.hooks.is_none() {
            for middleware in &self.agent.middleware {
                crate::governance::await_resource(
                    &self.context,
                    middleware.before_tool(&mut call, &self.context),
                )
                .await?;
            }
        }
        if call.id != original_id {
            return Err(Error::Tool("middleware changed tool call identity".into()));
        }
        let entry = self.tools.get(&call.name);
        let invalid = match entry {
            None => Some(format!("unregistered tool: {}", call.name)),
            Some(entry) => {
                let scoped = entry
                    .dispatch
                    .scoped_parameters(&self.context.capabilities, Some(&call.arguments));
                let schema = scoped
                    .as_ref()
                    .unwrap_or(&entry.definition.function.parameters);
                match crate::schema::validate_with_details(schema, &call.arguments)? {
                    Ok(()) => None,
                    Err(mut errors) => {
                        let mut fixed = false;
                        if !resume
                            && self.agent.settings.tool_argument_coercion
                                == crate::ToolArgumentCoercion::Safe
                            && let Some(coerced) =
                                crate::schema::coerce_tool_arguments(schema, &call.arguments)
                        {
                            match crate::schema::validate_with_details(schema, &coerced)? {
                                Ok(()) => {
                                    call.arguments = coerced;
                                    if let Some(front) = self.state.pending_tools.front_mut()
                                        && front.id == call.id
                                    {
                                        front.arguments = call.arguments.clone();
                                    }
                                    fixed = true;
                                }
                                Err(coerced_errors) => {
                                    errors = coerced_errors;
                                }
                            }
                        }
                        if fixed {
                            None
                        } else {
                            let summary = errors
                                .iter()
                                .take(5)
                                .map(|(path, msg)| format!("{path}: {msg}"))
                                .collect::<Vec<_>>()
                                .join("; ");
                            Some(format!("invalid tool arguments: {summary}"))
                        }
                    }
                }
            }
        };
        if let Some(reason) = invalid {
            self.reject_hook_tool(&call, reason, "validation").await?;
            return Ok(Step::Continue);
        }
        let dispatch = entry
            .ok_or_else(|| Error::Tool(format!("unknown tool: {}", call.name)))?
            .dispatch
            .clone();
        if let Some(control) = self
            .run_recipe(crate::recipe::Boundary::BeforeTool, Some(call.clone()))
            .await?
        {
            return Ok(control);
        }
        let resumable = dispatch.is_resumable();
        // An exact operator reconciliation is a read/settlement of an
        // original primitive, not permission to issue another operation.
        let reconciling = resume
            && !resumable
            && self
                .context
                .capabilities
                .get::<crate::reconciliation::ReconciliationInput>()
                .is_some_and(|receipt| receipt.matches(&self.context, &self.state, &call));
        let floor = self
            .context
            .capabilities
            .get::<crate::policy::PolicyFloor>();
        let mut policies: Vec<Arc<dyn Policy>> = floor
            .as_ref()
            .map(|floor| floor.0.iter().map(|(_, policy)| policy.clone()).collect())
            .unwrap_or_default();
        policies.extend(self.agent.policies.iter().cloned());
        let mut policy_context = self.context.clone();
        policy_context
            .capabilities
            .remove::<crate::policy::SelectedToolBoundary>();
        if let Some(boundary) = dispatch.confined_workspace() {
            policy_context
                .capabilities
                .insert(crate::policy::SelectedToolBoundary(
                    boundary,
                    Default::default(),
                ));
        }
        #[cfg(any(feature = "sqlite", feature = "network-storage"))]
        let policy_context = {
            let mut context = policy_context;
            if let Some(policy) = context
                .capabilities
                .get::<crate::supervisor::TurnApprovalPolicy>()
            {
                let session_control = match dispatch.recovery_identity().as_deref() {
                    Some("agent-messages/v1") => true,
                    // The paginated contract is still root-local peer
                    // coordination. Only its text/control actions bypass
                    // interactive Build approval; a native media offer
                    // preserves the existing approval and source authority.
                    Some("agent-messages/v3" | "agent-messages/v3-text") => matches!(
                        call.arguments.get("action").and_then(Value::as_str),
                        Some("send" | "read" | "wait")
                    ),
                    Some("agent-tasks/v1") => matches!(
                        call.arguments.get("action").and_then(Value::as_str),
                        Some("poll" | "list" | "wait" | "cancel")
                    ),
                    _ => false,
                };
                context
                    .capabilities
                    .insert(crate::supervisor::ToolApprovalState {
                        composition: self.agent.composition.clone(),
                        approved: Default::default(),
                        session_control,
                        effect: dispatch.approval_effect(),
                    });
                policies.push(policy);
            }
            context
        };
        for policy in policies {
            let admission = crate::governance::await_resource(
                &self.context,
                policy.admit(&call, &self.state, &policy_context),
            )
            .await?;
            if self.context.cancel.is_cancelled() {
                return Ok(Step::Complete(RunOutcome::Cancelled {
                    state: self.state.clone(),
                }));
            }
            match admission {
                Admission::Allow => {}
                Admission::Deny(_) | Admission::Pause(_) if reconciling => {}
                Admission::Deny(reason) => {
                    self.reject_hook_tool(&call, reason, "policy").await?;
                    return Ok(Step::Continue);
                }
                Admission::Pause(reason) => {
                    if self.agent.hooks.is_some() {
                        self.queue_hook(
                            "permission_requested",
                            self.hook_operation(&format!("permission:{}", call.id)),
                            json!({"call":call,"reason":reason}),
                        );
                        self.commit().await?;
                    }
                    return Ok(Step::Complete(RunOutcome::Paused {
                        reason,
                        state: self.state.clone(),
                    }));
                }
            }
        }
        // Reuse only a stable negative from the same exact read-only input,
        // after hooks/argument validation and admission policy have run.
        // A recovery of an uncertain operation always follows reconciliation.
        if !resume
            && !self.state.deterministic_tool_failures.is_empty()
            && let Some(key) =
                negative_input_key(dispatch.as_ref(), &call, &self.state.tool_revision)?
            && let Some(previous) = self
                .state
                .deterministic_tool_failures
                .iter()
                .find(|item| item.key == key)
        {
            let reason = format!(
                "identical deterministic tool input already failed: {}; use another method or change the input",
                previous.reason
            );
            self.reject_hook_tool(&call, reason, "reused_failure")
                .await?;
            return Ok(Step::Continue);
        }
        *self.state.in_flight_mut() = Some(call.clone());
        self.commit().await?;
        self.emit(if resume {
            RunEvent::ToolResumed { call: call.clone() }
        } else {
            RunEvent::ToolStarted { call: call.clone() }
        })
        .await?;
        let mut ctx = crate::tools::call_context(&call.id, &self.context)?;
        if let Some(boundary) = policy_context
            .capabilities
            .get::<crate::policy::SelectedToolBoundary>()
            && boundary.1.load(std::sync::atomic::Ordering::Relaxed)
        {
            ctx.insert(nofy_tool::runtime::dispatch::AuthorizedConfinedWorkspace(
                boundary.0.identity.clone(),
            ));
        }
        if resume
            && let Some(receipt) = self
                .context
                .capabilities
                .get::<crate::reconciliation::ReconciliationInput>()
            && receipt.matches(&self.context, &self.state, &call)
        {
            if resumable {
                receipt
                    .control
                    .reject("reconcile the primitive effect inside this resumable controller")
                    .await?;
                return Err(Error::GovernancePaused(
                    json!({"kind":"reconciliation_requires_primitive","call":call}),
                ));
            }
            ctx.insert(crate::reconciliation::ToolReconciliation(
                (*receipt).clone(),
            ));
        }
        if let Some(command) = &self.state.input_progress.command
            && command.call.id == call.id
        {
            ctx.insert(crate::mailbox::UserToolInvocation::issue(command)?);
        }
        let invocation_state = self.state.freeze_tool_state();
        ctx.insert(crate::context::ToolInvocationState(
            invocation_state.clone(),
        ));
        #[cfg(any(feature = "sqlite", feature = "network-storage"))]
        if let Some(source) = self.state.frozen_history_source() {
            ctx.insert(source);
        }
        // A read-only snapshot is authoritative only when its current
        // checkpoint revision has already been committed to durable storage.
        if crate::task_evidence::enabled(&self.context)
            && self
                .agent
                .checkpoint_store()
                .is_some_and(|store| store.is_durable())
            && let Some(revision) = self.revision
        {
            ctx.insert(crate::task_evidence::TaskEvidenceView::new(
                invocation_state.clone(),
                crate::events::EventScope::new(&self.agent.name, &self.context),
                self.agent.composition.clone(),
                revision,
            ));
        }
        // Do not hold an extra strong reference after dispatch returns.
        drop(invocation_state);
        ctx.insert(nofy_tool::runtime::ResumeInvocation(resume && resumable));
        let control = crate::composition::ChildControl::default();
        ctx.insert(control.clone());
        if let Some(store) = self.agent.checkpoint_store() {
            ctx.insert(crate::composition::ParentCheckpointer(store));
        }
        let completed_call = call.clone();
        let operation = crate::tools::operation_key(&self.state, &self.context, &call)?;
        let mut result = crate::governance::dispatch_tool(
            dispatch.as_ref(),
            &call,
            ctx,
            &operation,
            &self.state.tool_revision,
            resume,
            |progress| {
                self.emit(RunEvent::ToolProgress {
                    call_id: call.id.clone(),
                    progress,
                })
            },
        )
        .await?;
        let child = control
            .0
            .lock()
            .map_err(|_| Error::Composition("child control poisoned".into()))?
            .take();
        if let Some(child) = child {
            use crate::composition::ChildOutcome;
            return match child {
                ChildOutcome::Paused(reason) => Ok(Step::Complete(RunOutcome::Paused {
                    reason,
                    state: self.state.clone(),
                })),
                ChildOutcome::Cancelled => Ok(Step::Complete(RunOutcome::Cancelled {
                    state: self.state.clone(),
                })),
                ChildOutcome::BudgetExceeded => Ok(Step::Complete(RunOutcome::BudgetExceeded {
                    state: self.state.clone(),
                })),
                ChildOutcome::Failed(error) => {
                    Err(Error::Composition(format!("child failed: {error}")))
                }
                ChildOutcome::ModelFailure(failure) => Err(Error::ModelFailure(failure)),
                ChildOutcome::Storage(error) => Err(Error::Storage(error)),
                ChildOutcome::PolicyEvaluation {
                    message,
                    safe_to_retry,
                } => Err(Error::PolicyEvaluation {
                    message,
                    safe_to_retry,
                }),
                ChildOutcome::Checkpoint(error) => Err(Error::Checkpoint(error)),
            };
        }
        if resumable
            && let Err(error) = &result
            && !dispatch.definitive_error(error)
        {
            return Err(Error::Tool(format!("resumable dispatcher failed: {error}")));
        }
        let has_media = result.as_ref().is_ok_and(|output| {
            output
                .model_output
                .iter()
                .any(|block| matches!(block, nofy_tool::runtime::ContentBlock::Media { .. }))
        });
        if has_media && let Ok(output) = &mut result {
            // A media response needs model interpretation; a direct-result
            // proof of business JSON cannot bypass its original bytes.
            output.direct_result_proof = None;
        }
        // Compute an eligible direct result from the verified typed terminal
        // receipt, never from arbitrary content or an output-supplied flag.
        // Commit it atomically with paired tool history and cleared in-flight
        // state. If the process vanished before this boundary, the normal
        // governed receipt/reconciliation path remains the authority.
        let direct = if !has_media
            && let Some(intent) = self.state.direct_result_intent.as_ref()
            && intent.call == call
            && self.state.pending_tools.len() == 1
            && self.state.input_progress.command.is_none()
            && self.agent.model.is_some()
            && !self.context.cancel.is_cancelled()
        {
            if let (Some(contract), Ok(output)) = (dispatch.direct_result_contract(), &result) {
                if dispatch.approval_effect()
                    == nofy_tool::runtime::dispatch::ApprovalEffect::ReadOnly
                    && dispatch.recovery_identity().as_deref() == Some(&contract.identity)
                    && intent.contract_identity == contract.identity
                    && output.direct_result_proof.as_ref().is_some_and(|proof| {
                        proof.matches(
                            &contract.identity,
                            &operation,
                            &call.arguments,
                            &output.value,
                        )
                    })
                    && output.tool_id.as_str() == call.name
                    && crate::settings::validate_json_value(&contract.output_schema, &output.value)
                        .is_ok()
                {
                    use sha2::{Digest, Sha256};
                    let text = serde_json::to_string(&output.value)
                        .map_err(|e| Error::Tool(e.to_string()))?;
                    let receipt = crate::state::DirectResultReceipt {
                        call_id: call.id.clone(),
                        tool: call.name.clone(),
                        operation_id: operation.clone(),
                        contract_identity: contract.identity,
                        result_sha256: format!("{:x}", Sha256::digest(text.as_bytes())),
                    };
                    Some((text, output.value.clone(), receipt))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        if let Err(error) = &result
            && dispatch.deterministic_input_failure(error)
            && !self.context.cancel.is_cancelled()
            && let Some(key) =
                negative_input_key(dispatch.as_ref(), &call, &self.state.tool_revision)?
        {
            let reason = error
                .details
                .as_ref()
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("deterministic_input_failure")
                .chars()
                .take(128)
                .collect();
            let previous = self.state.deterministic_tool_failures_mut();
            if !previous.iter().any(|item| item.key == key) {
                // Bound only retained negative-evidence memory. Eviction
                // never blocks a new argument, a different version or a turn.
                if previous.len() >= 256 {
                    previous.pop_front();
                }
                previous.push_back(crate::state::DeterministicToolFailure { key, reason });
            }
        }
        *self.state.direct_result_intent_mut() = None;
        let (content, is_error) = match result {
            Ok(output) => (
                serde_json::to_value(output).map_err(|e| Error::Tool(e.to_string()))?,
                false,
            ),
            Err(error) => {
                let kind = error.kind.as_str();
                let code = error
                    .details
                    .as_ref()
                    .and_then(|details| details.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or(kind);
                (
                    json!({"error":error.to_string(),"details":error.details,
                    "kind":kind,"code":code,"phase":"dispatch"}),
                    true,
                )
            }
        };
        let message = Message::Tool {
            call_id: call.id.clone(),
            content: content.clone(),
            is_error,
        };
        let media = if has_media {
            let fingerprint = crate::governance::primitive_fingerprint(
                dispatch.as_ref(),
                &call,
                &self.state.tool_revision,
            )?;
            Some(
                crate::media::ToolMediaCommit::prepare(
                    &self.context,
                    &self.agent.name,
                    &call,
                    &operation,
                    &self.state.tool_revision,
                    &fingerprint,
                    &message,
                )?
                .ok_or_else(|| {
                    Error::Checkpoint("typed tool media terminal proof missing".into())
                })?,
            )
        } else {
            None
        };
        self.state.append(message);
        if crate::task_evidence::enabled(&self.context)
            && self
                .agent
                .checkpoint_store()
                .is_some_and(|store| store.is_durable())
        {
            let revision = self
                .revision
                .unwrap_or(0)
                .checked_add(1)
                .ok_or_else(|| Error::Checkpoint("checkpoint revision exhausted".into()))?;
            self.state.record_tool_evidence(
                &crate::events::EventScope::new(&self.agent.name, &self.context),
                &self.agent.composition,
                &operation,
                &call,
                revision,
            )?;
        }
        self.state.pending_tools_mut().pop_front();
        *self.state.in_flight_mut() = None;
        if let Some((text, value, receipt)) = direct {
            *self.state.output_mut() = text;
            *self.state.complete_mut() = true;
            *self.state.completion_info_mut() = crate::CompletionInfo {
                stop_reason: Some("direct_tool_result".into()),
                structured_output: Some(value),
                ..Default::default()
            };
            *self.state.direct_result_mut() = Some(receipt);
        }
        self.state.hook_progress_mut().prepared_tool = None;
        self.queue_hook(
            if is_error {
                "tool_failure"
            } else {
                "after_tool"
            },
            self.hook_operation(&format!("result:{}", call.id)),
            json!({"call":completed_call,"call_id":call.id,"result":content,"is_error":is_error}),
        );
        self.queue_recipe(
            crate::recipe::Boundary::AfterTool,
            Some(completed_call.clone()),
            Some(self.state.messages.len() - 1),
        )?;
        self.state.finish_user_command(&call.id, is_error)?;
        self.commit_with_media(media).await?;
        if has_media {
            for block in crate::media::tool_model_blocks(&content)
                .into_iter()
                .flatten()
                .filter(|b| crate::media::is_media_block(b))
            {
                crate::media::admit_committed_model_media(
                    &self.context,
                    &crate::media::media_block_reference(block)?,
                )?;
            }
        }
        self.emit(RunEvent::ToolCompleted {
            call_id: call.id,
            result: content,
            is_error,
        })
        .await?;
        Ok(Step::Continue)
    }
}
