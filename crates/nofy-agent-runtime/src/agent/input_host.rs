use super::*;
use crate::{
    hooks::HookDecision,
    interjection::{PendingInterjection, format_interjection},
    mailbox::*,
};

fn message(input: &PendingInterjection<crate::InputPart>, framed: bool) -> Message {
    let text = if framed {
        format_interjection(input.text.clone())
    } else {
        input.text.clone()
    };
    if input.attachments.is_empty() {
        Message::User { content: text }
    } else {
        Message::UserParts {
            content: std::iter::once(crate::InputPart::Text { text })
                .chain(input.attachments.iter().cloned())
                .collect(),
        }
    }
}
fn validate_view(
    message: &Message,
    images: bool,
    navigable_media: bool,
    attachments: &[crate::InputPart],
) -> Result<(), Error> {
    crate::media::verify_mailbox_media_view(message, attachments)?;
    match message {
        Message::User { content } if content.len() <= 1024 * 1024 => Ok(()),
        Message::UserParts { content } if !content.is_empty() && content.len() <= 9 => {
            for part in content {
                match part {
                    crate::InputPart::Text { text } if text.len() <= 65536 => {}
                    crate::InputPart::Image { url }
                        if images
                            && (url.starts_with("http://")
                                || url.starts_with("https://")
                                || url.starts_with("data:image/")) => {}
                    crate::InputPart::Media { reference }
                        if navigable_media
                            || (images && reference.declared_mime().starts_with("image/")) =>
                    {
                        reference.validate()?
                    }
                    _ => {
                        return Err(Error::Composition(
                            "unsupported mailbox message part".into(),
                        ));
                    }
                }
            }
            Ok(())
        }
        _ => Err(Error::Composition(
            "mailbox hook must retain a bounded user message".into(),
        )),
    }
}
/// A single input arbitration path for a local primary sample before its
/// tool plan crosses the transcript/dispatch boundary. A failed attempt and
/// a selected-but-not-committed response retain their own original receipts.
#[derive(Clone, Copy)]
pub(super) enum ModelReplan<'a> {
    Failed {
        ticket: &'a crate::governance::ModelRetryTicket,
        retry: Option<&'a crate::governance::ModelRetryCommand>,
    },
    Selected {
        operation_id: &'a str,
        response: &'a crate::ModelResponse,
    },
}

impl AgentHost<'_> {
    pub(super) fn start_mailbox_input(&mut self) -> Result<(), Error> {
        if self.closing && self.state.complete {
            // A new completion needs its own hook and capture identity. This
            // commits with the accepted input, retaining the root's counters.
            if self.agent.hooks.is_some() {
                self.state.hook_progress_mut().turn = self
                    .state
                    .hook_progress
                    .turn
                    .checked_add(1)
                    .ok_or_else(|| Error::Checkpoint("hook turn ordinal exhausted".into()))?;
                self.state.hook_progress_mut().stop_attempts = 0;
            }
            if self.agent.hooks.is_some()
                || !self.agent.context_policies.is_empty()
                || self.agent.recipe.is_some()
            {
                self.state.context_progress_mut().active_projections =
                    crate::context_policy::ActiveContextProjection::anchored_for_next_turn(
                        &self.state,
                    )?;
                self.state.hook_progress_mut().input_start_index = Some(self.state.messages.len());
                self.state.hook_progress_mut().synthetic_inputs.clear();
            }
        }
        *self.state.complete_mut() = false;
        self.state.output_mut().clear();
        *self.state.completion_info_mut() = Default::default();
        self.state.deterministic_tool_failures_mut().clear();
        *self.state.last_model_discard_mut() = None;
        *self.state.direct_result_intent_mut() = None;
        *self.state.direct_result_mut() = None;
        self.state.hook_progress_mut().stop_done = false;
        self.closing = false;
        Ok(())
    }
    pub(super) async fn drain_inputs(&mut self) -> Result<Option<Step<RunOutcome>>, Error> {
        self.drain_inputs_with_replan(None).await
    }

    /// A steer received before the local plan is committed can become the
    /// next model input. An already admitted tool batch is not cancelled.
    /// Use the same mailbox/hook/acknowledgement path in both cases.
    pub(super) async fn drain_inputs_with_replan(
        &mut self,
        replan: Option<ModelReplan<'_>>,
    ) -> Result<Option<Step<RunOutcome>>, Error> {
        let retry = match replan {
            Some(ModelReplan::Failed { retry, .. }) => retry,
            _ => None,
        };
        // Model-free roots watch their own cancellation channel but cannot
        // turn ordinary Agent mail into extra executable calls.
        if self.agent.model.is_none() {
            return Ok(None);
        }
        let Some(binding) = self.context.capabilities.get::<MailboxBinding>() else {
            return Ok(None);
        };
        let identity = binding.0.identity();
        if self
            .state
            .input_progress
            .backend
            .as_ref()
            .is_some_and(|backend| *backend != identity)
        {
            return Err(Error::Checkpoint(
                "mailbox backend changed during recovery".into(),
            ));
        }
        let address = InputAddress::for_run(&self.agent.name, &self.context);
        let expected_steering = if let Some(command) = retry {
            let recovery = self
                .context
                .capabilities
                .get::<crate::governance::ModelRecovery>()
                .ok_or_else(|| {
                    Error::Checkpoint("steering retry requires model recovery".into())
                })?;
            recovery.accepted_steering(command).await?
        } else {
            None
        };
        if let Some(ack) = self.state.input_progress.unacknowledged.clone() {
            if ack.delivery.envelope.address != address {
                return Err(Error::Checkpoint("mailbox ack recipient changed".into()));
            }
            binding
                .0
                .acknowledge(&ack.delivery, ack.rejection.clone())
                .await?;
            self.state.input_progress_mut().unacknowledged = None;
            self.commit().await?;
            if ack.rejection.is_none()
                && let MailInput::Interject { message } | MailInput::FollowUp { message } =
                    &ack.delivery.envelope.input
            {
                for attachment in &message.attachments {
                    if let crate::InputPart::Media { reference } = attachment {
                        crate::media::admit_committed_model_media(&self.context, reference)?;
                    }
                }
            }
            if ack.rejection.is_none()
                && let MailInput::PeerMedia { offer } = &ack.delivery.envelope.input
            {
                crate::media::admit_committed_model_media(&self.context, offer.reference())?;
            }
            self.emit(RunEvent::Input {
                input_id: ack.delivery.envelope.input_id,
                sequence: ack.delivery.sequence,
                kind: ack.delivery.envelope.input.kind(),
                status: if ack.rejection.is_some() {
                    InputStatus::Rejected
                } else {
                    InputStatus::Delivered
                },
                reason: ack.rejection,
            })
            .await?;
            return Ok(Some(Step::Continue));
        }
        // Never append into a request that is already frozen, a context plan,
        // or an unpaired tool batch. The caller drained tool results first.
        if self.state.pending_model.is_some() && replan.is_none()
            || self.state.context_progress.pending.is_some()
            || self.state.hook_progress.prepared_model.is_some() && replan.is_none()
            || !self.state.pending_tools.is_empty()
            || self.state.in_flight.is_some()
        {
            return Ok(None);
        }
        if self.state.input_progress.delivered.len() >= 8192 {
            return Err(Error::GovernancePaused(
                json!({"kind":"input_receipt_capacity"}),
            ));
        }
        let delivery = if let Some(pending) = self.state.input_progress.pending.clone() {
            pending.validate()?;
            if replan.is_some() && pending.envelope.input.kind() != InputKind::Interject {
                return Ok(None);
            }
            if pending.envelope.address != address {
                return Err(Error::Checkpoint(
                    "mailbox recipient changed during recovery".into(),
                ));
            }
            let claimed = binding
                .0
                .claim(&address, pending.envelope.input.kind())
                .await?
                .ok_or_else(|| {
                    Error::Checkpoint("checkpointed mailbox claim disappeared".into())
                })?;
            if claimed.sequence != pending.sequence || claimed.digest != pending.digest {
                return Err(Error::Checkpoint(
                    "checkpointed mailbox claim changed".into(),
                ));
            }
            pending
        } else {
            let modes = &self.agent.settings.input_delivery;
            let steering = if modes.steering == crate::settings::DeliveryMode::OneAtATime
                && self.state.input_progress.steering_sequence == Some(self.state.model_sequence)
            {
                None
            } else {
                binding.0.claim(&address, InputKind::Interject).await?
            };
            let follow_up_ready = self.state.complete
                || (modes.follow_up == crate::settings::DeliveryMode::All
                    && self.state.input_progress.follow_up_sequence
                        == Some(self.state.model_sequence));
            let delivery = match steering {
                Some(delivery) => delivery,
                None if expected_steering.is_some() => {
                    return Err(Error::Checkpoint(
                        "accepted retry steering receipt disappeared".into(),
                    ));
                }
                None if replan.is_some() => return Ok(None),
                None => {
                    let follow_up = if follow_up_ready {
                        binding.0.claim(&address, InputKind::FollowUp).await?
                    } else {
                        None
                    };
                    let next = match follow_up {
                        Some(delivery) => Some(delivery),
                        None => match binding.0.claim(&address, InputKind::PeerMedia).await? {
                            Some(peer) => Some(peer),
                            None => binding.0.claim(&address, InputKind::Tool).await?,
                        },
                    };
                    match next {
                        Some(delivery) => delivery,
                        None => return Ok(None),
                    }
                }
            };
            delivery.validate()?;
            self.state.input_progress_mut().backend = Some(identity);
            self.state.input_progress_mut().pending = Some(delivery.clone());
            self.commit().await?;
            delivery
        };
        if let Some((_, sequence, digest)) = expected_steering
            && (sequence != delivery.sequence || digest != delivery.digest)
        {
            return Err(Error::Checkpoint(
                "accepted retry steering receipt changed".into(),
            ));
        }
        if self
            .state
            .input_progress
            .delivered
            .contains_key(&delivery.sequence)
        {
            return Err(Error::Checkpoint(
                "mailbox returned a completed input as a new claim".into(),
            ));
        }
        if matches!(delivery.envelope.input, MailInput::Tool { .. }) {
            let command = UserToolCommand::from_delivery(delivery)?;
            self.start_mailbox_input()?;
            let index = self.state.messages.len();
            self.state.append(Message::Assistant {
                content: String::new(),
                tool_calls: vec![command.call.clone()],
            });
            self.state.hook_progress_mut().synthetic_inputs.push(index);
            self.state
                .pending_tools_mut()
                .push_back(command.call.clone());
            self.state.input_progress_mut().pending = None;
            self.state.input_progress_mut().command = Some(command);
            self.commit().await?;
            return Ok(Some(Step::Continue));
        }
        if let MailInput::PeerMedia { offer } = &delivery.envelope.input {
            let view = offer.message();
            let attachment = crate::InputPart::Media {
                reference: offer.reference().clone(),
            };
            // Strict legacy model routes may not be able to carry this media.
            // A navigable route can represent any native typed original.
            let images = self.agent.model_capabilities().image_input;
            let navigable = self
                .agent
                .model
                .as_ref()
                .is_some_and(|model| model.supports_media_navigation());
            // Peer notes are bounded by the envelope; the synthetic framing
            // can be longer than the ordinary user-input text limit.
            crate::media::verify_mailbox_media_view(&view, &[attachment])?;
            if !(navigable || images && offer.reference().declared_mime().starts_with("image/")) {
                return self
                    .settle_input(
                        delivery,
                        Some("recipient model cannot receive this media".into()),
                    )
                    .await;
            }
            self.start_mailbox_input()?;
            let index = self.state.messages.len();
            self.state.append(view);
            self.state.hook_progress_mut().synthetic_inputs.push(index);
            return self.settle_input_at(delivery, None, Some(index)).await;
        }
        let (MailInput::Interject { message: input } | MailInput::FollowUp { message: input }) =
            &delivery.envelope.input
        else {
            return Err(Error::Checkpoint(
                "mailbox interjection claim has a different kind".into(),
            ));
        };
        let raw = message(input, false);
        let framed = message(input, true);
        let capture_size = serde_json::to_vec(&self.state.input_progress.capture)
            .map_err(|e| Error::Checkpoint(e.to_string()))?
            .len();
        let raw_size = serde_json::to_vec(&raw)
            .map_err(|e| Error::Checkpoint(e.to_string()))?
            .len();
        if capture_size.saturating_add(raw_size) > 2 * 1024 * 1024 {
            return self
                .settle_input(
                    delivery,
                    Some("turn user-input capture exceeds 2 MiB".into()),
                )
                .await;
        }
        if let Err(error) = validate_view(
            &framed,
            self.agent.model_capabilities().image_input,
            self.agent
                .model
                .as_ref()
                .is_some_and(|model| model.supports_media_navigation()),
            &input.attachments,
        ) {
            return self.settle_input(delivery, Some(error.to_string())).await;
        }
        let operation = format!("mailbox:{}:{}", delivery.sequence, delivery.digest);
        let gate = self
            .hook("user_input", &operation, json!({"message":framed}))
            .await?;
        match gate.control {
            HookDecision::Pause { reason } => return Ok(Some(self.hook_pause(reason))),
            HookDecision::Deny { reason } => {
                return self.settle_input(delivery, Some(reason)).await;
            }
            _ => {}
        }
        let view: Message = match serde_json::from_value(
            gate.payload.get("message").cloned().unwrap_or(Value::Null),
        ) {
            Ok(view) => view,
            Err(error) => {
                return self
                    .settle_input(
                        delivery,
                        Some(format!("invalid input hook result: {error}")),
                    )
                    .await;
            }
        };
        if let Err(error) = validate_view(
            &view,
            self.agent.model_capabilities().image_input,
            self.agent
                .model
                .as_ref()
                .is_some_and(|model| model.supports_media_navigation()),
            &input.attachments,
        ) {
            return self.settle_input(delivery, Some(error.to_string())).await;
        }
        if let Some(replan) = replan {
            let pending = self.state.pending_model.as_ref().ok_or_else(|| {
                Error::Checkpoint("steering replan lost its pending model".into())
            })?;
            let operation = match replan {
                ModelReplan::Failed { ticket, .. } if ticket.operation_scope.is_none() => {
                    ticket.operation_id.as_str()
                }
                ModelReplan::Selected {
                    operation_id,
                    response,
                } if !response.tool_calls.is_empty() => operation_id,
                _ => return Err(Error::Checkpoint("invalid steering replan boundary".into())),
            };
            if operation != pending.operation_id
                || crate::model::has_hosted_tools(&pending.request)
                || delivery.envelope.input.kind() != InputKind::Interject
            {
                return Err(Error::Checkpoint("steering replan identity changed".into()));
            }
            match replan {
                ModelReplan::Failed { ticket, retry } => {
                    let recovery = self
                        .context
                        .capabilities
                        .get::<crate::governance::ModelRecovery>()
                        .ok_or_else(|| {
                            Error::Checkpoint(
                                "settled steering replan requires model recovery".into(),
                            )
                        })?;
                    // The failed attempt remains immutable, including when
                    // its retry eligibility is closed before the input CAS.
                    if let Some(command) = retry {
                        let sequence = recovery.authorize_steering(command, &delivery).await?;
                        *self.state.control_sequence_mut() = sequence
                            .checked_add(crate::controllers::epoch(&self.context).await?)
                            .ok_or_else(|| {
                                Error::Checkpoint("control sequence exhausted".into())
                            })?;
                    } else {
                        recovery
                            .completed(
                                &self.context,
                                &ticket.operation_id,
                                &ticket.request_fingerprint,
                                ticket.generation,
                            )
                            .await?;
                    }
                }
                ModelReplan::Selected { response, .. } => {
                    // The physically selected response remains in its model
                    // receipt; none of its local tools was admitted. Account
                    // the actual usage in the same checkpoint as the steer.
                    *self.state.input_tokens_mut() = self
                        .state
                        .input_tokens
                        .saturating_add(response.input_tokens);
                    *self.state.output_tokens_mut() = self
                        .state
                        .output_tokens
                        .saturating_add(response.output_tokens);
                }
            }
            *self.state.pending_model_mut() = None;
            self.state.hook_progress_mut().prepared_model = None;
        }
        self.start_mailbox_input()?;
        let index = self.state.messages.len();
        self.state.append(view);
        self.state.hook_progress_mut().synthetic_inputs.push(index);
        self.state.input_progress_mut().capture.insert(index, raw);
        let sequence = delivery.sequence;
        let result = self.settle_input(delivery, None).await?;
        if let Some(ModelReplan::Selected {
            operation_id,
            response,
        }) = replan
        {
            self.emit(RunEvent::ModelUsage {
                input_tokens: response.input_tokens,
                output_tokens: response.output_tokens,
                info: response.info.clone(),
            })
            .await?;
            self.emit(RunEvent::ModelDelta {
                delta: crate::ModelDelta::Status {
                    name: crate::events::MODEL_RESPONSE_SUPERSEDED_STATUS.into(),
                    data: json!({"operation_id":operation_id,"input_sequence":sequence,
                    "unadmitted_tool_calls":response.tool_calls.len()}),
                },
            })
            .await?;
        }
        Ok(result)
    }
    async fn settle_input(
        &mut self,
        delivery: MailDelivery,
        rejection: Option<String>,
    ) -> Result<Option<Step<RunOutcome>>, Error> {
        self.settle_input_at(delivery, rejection, None).await
    }
    async fn settle_input_at(
        &mut self,
        delivery: MailDelivery,
        rejection: Option<String>,
        peer_index: Option<usize>,
    ) -> Result<Option<Step<RunOutcome>>, Error> {
        let rejection = rejection.map(|reason| reason.chars().take(1024).collect::<String>());
        self.state
            .input_progress_mut()
            .delivered
            .insert(delivery.sequence, delivery.digest.clone());
        match delivery.envelope.input.kind() {
            InputKind::Interject => {
                self.state.input_progress_mut().steering_sequence = Some(self.state.model_sequence)
            }
            InputKind::FollowUp => {
                self.state.input_progress_mut().follow_up_sequence = Some(self.state.model_sequence)
            }
            _ => {}
        }
        self.state.input_progress_mut().pending = None;
        self.state.input_progress_mut().unacknowledged = Some(InputAcknowledgment {
            delivery,
            rejection,
            peer_index,
        });
        // The transcript, its raw provenance, and the delivery ID commit before
        // the queue is acknowledged. Recovery only acknowledges after this CAS.
        self.commit().await?;
        Ok(Some(Step::Continue))
    }
}
