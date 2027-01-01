use crate::transport::timing;
use crate::{
    models::{
        connection::Connection,
        count_encoded, encoded,
        execution::{Binding, Session},
        failure,
        media_projection::MediaProjection,
        program::Protocol,
        timeout_failure, transport_failure,
    },
    transport::sse::{DecodeError, Decoder, Frame},
};
use futures::{Stream, StreamExt};
use nofy_agent_runtime::model::timing::{AttemptTiming, Phase};
use nofy_agent_runtime::model::{MediaReadiness, PhysicalDispatch, physical::PhysicalObservation};
use nofy_agent_runtime::{
    Error, InputPart, Message, Model, ModelCapabilities, ModelChunk, ModelDelta, ModelRequest,
    ModelResponse, ModelStream, RunContext, model::ModelRequestBound,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Exchange {
    path: String,
    body: Value,
    mode: Mode,
    state: Value,
    #[serde(default)]
    project_messages: Option<Vec<Value>>,
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Json,
    Sse,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reduction {
    state: Value,
    deltas: Vec<ModelDelta>,
    finished: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StreamReduction {
    deltas: Vec<ModelDelta>,
    finished: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum RetryReason {
    CompletionLength,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Finished {
    response: Option<ModelResponse>,
    next: Option<Exchange>,
    failure: Option<nofy_agent_runtime::model::ModelFailure>,
    retry_reason: Option<RetryReason>,
    #[serde(default)]
    native_failure: Option<nofy_agent_runtime::model::ModelFailure>,
    #[serde(default)]
    observed_usage: Option<ObservedUsage>,
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ObservedUsage {
    input_tokens: u64,
    output_tokens: u64,
}
// Scope: one physical transport execution of this model adapter. A
// protocol can report usage, but only the driver owns dispatch indexes and
// this receipt. Never combine the partial receipt with a successful response.
#[derive(Default)]
struct DiscardedUsage {
    dispatched: u64,
    confirmed: Vec<DiscardedResponse>,
}

#[derive(serde::Serialize)]
struct DiscardedResponse {
    request: u64,
    input_tokens: u64,
    output_tokens: u64,
}

impl DiscardedUsage {
    fn annotate_failure(self, error: Error) -> Error {
        let Error::ModelFailure(mut failure) = error else {
            return error;
        };
        if self.confirmed.is_empty()
            || failure
                .details
                .get("_model_runtime_failure_usage")
                .is_some()
        {
            return failure.into();
        }
        if failure.details.is_null() {
            failure.details = json!({});
        }
        if let Some(details) = failure.details.as_object_mut() {
            details.insert("_model_runtime_partial_usage".into(), json!({
                "dispatched_requests": self.dispatched,
                "unclassified_requests": self.dispatched.saturating_sub(self.confirmed.len() as u64),
                "discarded_responses": self.confirmed,
            }));
        }
        failure.into()
    }
}
pub(crate) struct ProgrammedModel {
    pub program: Arc<Binding>,
    pub connection: Arc<Connection>,
    pub model: String,
    pub workers: Arc<Semaphore>,
}
fn native_epoch_adapter_identity(
    program: &Protocol,
    connection: &Connection,
    model: &str,
) -> Result<String, Error> {
    nofy_agent_runtime::system::content_digest(&(program, model, &connection.config))
}
struct OutputStream {
    rx: mpsc::Receiver<Result<ModelChunk, Error>>,
    cancel: CancellationToken,
}
impl Stream for OutputStream {
    type Item = Result<ModelChunk, Error>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}
impl Drop for OutputStream {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl ProgrammedModel {
    fn image_input(&self) -> bool {
        self.program.capabilities.image_input
            && self
                .connection
                .config
                .endpoint_image_input
                .get(&self.model)
                .copied()
                .unwrap_or(true)
    }

    fn navigates_media(&self, request: &ModelRequest) -> bool {
        self.program.media_navigation
            && nofy_agent_runtime::media::has_media_references(request)
            && request
                .settings
                .get("store")
                .is_none_or(|v| v.is_null() || *v == false)
            && request
                .settings
                .get("previous_response_id")
                .is_none_or(Value::is_null)
            && request.settings.get("hosted_tools").is_none_or(|v| {
                v.is_null() || *v == false || v.as_array().is_some_and(Vec::is_empty)
            })
    }

    fn media_plan(
        &self,
        request: &ModelRequest,
        context: &RunContext,
    ) -> Result<Option<MediaProjection>, Error> {
        if context.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        MediaProjection::plan(
            request,
            self.image_input(),
            self.program.wire_input_cap(),
            |reference| {
                nofy_agent_runtime::media::validate_original_model_media(context, reference)
            },
        )
    }

    fn require_media_plan(
        &self,
        request: &ModelRequest,
        context: &RunContext,
    ) -> Result<MediaProjection, Error> {
        self.media_plan(request, context)?
            .ok_or_else(|| failure("json_byte_limit"))
    }

    async fn prepare_media(
        &self,
        request: &ModelRequest,
        context: &RunContext,
    ) -> Result<Option<(MediaProjection, crate::models::program::Admission)>, Error> {
        let Some(plan) = self.media_plan(request, context)? else {
            return Ok(None);
        };
        let admission = self
            .program
            .admit(
                plan.shell(),
                &self.model,
                self.connection.config.endpoint_limits.get(&self.model),
                context.cancel.clone(),
            )
            .await?;
        // Exact pinned control program: use the same initial exchange shell
        // as transport execution, but neither materialize nor dispatch.
        let exchange: Exchange = serde_json::from_value(
            self.program
                .pure(
                    json!({
                        "phase":"request","model":self.model,
                        "request":{"messages":[],"tools":request.tools,"settings":request.settings},
                        "admission":admission,"request_message_projection":true
                    }),
                    context.cancel.clone(),
                )
                .await?,
        )
        .map_err(|_| failure("request_contract"))?;
        let cap = self.program.wire_input_cap();
        let plan = plan.fit_wire(cap, |shell| {
            if context.cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            preview_wire_size(&self.program, &exchange, shell)
        })?;
        Ok(plan.map(|plan| (plan, admission)))
    }

    // Original blobs are expanded only in this explicit wire data plane, not
    // in Runtime history, journal fingerprint, routing, admission or compact.
    async fn materialize_original_images(
        &self,
        mut request: ModelRequest,
        context: &RunContext,
    ) -> Result<ModelRequest, Error> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        if !nofy_agent_runtime::media::has_media_references(&request) {
            return Ok(request);
        }
        self.validate_media_input(&request, context)?;
        for message in &mut request.messages {
            if let Message::UserParts { content } = message {
                for part in content {
                    if let InputPart::Media { reference } = part {
                        let bytes = nofy_agent_runtime::media::read_original_model_media(
                            context,
                            reference,
                            Some(self.program.wire_input_cap() as u64),
                        )
                        .await?;
                        let mime = reference.declared_mime().to_ascii_lowercase();
                        *part = InputPart::Image {
                            url: format!("data:{mime};base64,{}", STANDARD.encode(bytes)),
                        };
                    }
                }
            } else if let Message::Tool { content, .. } = message {
                for block in nofy_agent_runtime::media::tool_model_blocks_mut(content)
                    .into_iter()
                    .flatten()
                {
                    if nofy_agent_runtime::media::is_media_block(block) {
                        let reference = nofy_agent_runtime::media::media_block_reference(block)?;
                        let bytes = nofy_agent_runtime::media::read_original_model_media(
                            context,
                            &reference,
                            Some(self.program.wire_input_cap() as u64),
                        )
                        .await?;
                        *block = serde_json::json!({"type":"image","mime_type":reference.declared_mime().to_ascii_lowercase(),"data":STANDARD.encode(bytes)});
                    }
                }
            }
        }
        Ok(request)
    }
}

#[async_trait::async_trait]
impl Model for ProgrammedModel {
    fn tracks_dispatch(&self) -> bool {
        true
    }

    fn supports_deferred_accounting(&self) -> bool {
        self.connection.resilient
    }
    fn supports_confirmed_length_discard(&self) -> bool {
        // Native program construction validates the exact versioned control
        // source. Custom artifact programs do not inherit this contract.
        self.connection.resilient && self.program.native_codec.is_some()
    }
    async fn validate_live_history(&self, messages: &[Message]) -> Result<(), Error> {
        self.program.history(messages).await
    }
    fn native_epoch_identity(&self) -> Result<Option<String>, Error> {
        if !self.program.native_epoch {
            return Ok(None);
        }
        Ok(Some(native_epoch_adapter_identity(
            &self.program,
            &self.connection,
            &self.model,
        )?))
    }
    async fn certify_native_epoch(
        &self,
        exchange: &nofy_agent_runtime::model::native_epoch::ClosedNativeExchange,
        context: &RunContext,
    ) -> Result<Option<nofy_agent_runtime::model::native_epoch::NativeEpochCertificate>, Error>
    {
        let adapter_identity =
            native_epoch_adapter_identity(&self.program, &self.connection, &self.model)?;
        if exchange.producer_adapter_identity.as_deref() != Some(adapter_identity.as_str()) {
            return Ok(None);
        }
        let Some(assistant_text) = self
            .program
            .native_epoch_view(exchange, context.cancel.child_token())
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(
            nofy_agent_runtime::model::native_epoch::NativeEpochCertificate {
                source_digest: exchange.source_digest.clone(),
                adapter_identity,
                assistant_text,
            },
        ))
    }
    fn validate_media_input(
        &self,
        request: &ModelRequest,
        context: &RunContext,
    ) -> Result<(), Error> {
        if !nofy_agent_runtime::media::has_media_references(request) {
            return Ok(());
        }
        if self.navigates_media(request) {
            self.require_media_plan(request, context)?;
            return Ok(());
        }
        if self.program.native_codec.is_none()
            || !self.program.request_message_projection
            || !self.image_input()
        {
            return Err(Error::Composition(
                "selected route cannot losslessly materialize original media".into(),
            ));
        }
        let mut encoded = 0u64;
        for reference in nofy_agent_runtime::media::model_media_references(request)? {
            if !reference
                .declared_mime()
                .to_ascii_lowercase()
                .starts_with("image/")
            {
                return Err(Error::Composition(
                    "selected route supports original images, not this media type".into(),
                ));
            }
            nofy_agent_runtime::media::validate_original_model_media(context, &reference)?;
            encoded = encoded
                .saturating_add(reference.byte_len().div_ceil(3).saturating_mul(4))
                .saturating_add(reference.declared_mime().len() as u64)
                .saturating_add(13);
        }
        if encoded > self.program.wire_input_cap() as u64 {
            return Err(Error::Composition(
                "original images exceed selected route wire capacity".into(),
            ));
        }
        Ok(())
    }
    fn supports_media_navigation(&self) -> bool {
        self.program.media_navigation
    }
    fn media_readiness(
        &self,
        request: &ModelRequest,
        context: &RunContext,
    ) -> Result<MediaReadiness, Error> {
        if self.navigates_media(request) {
            return Ok(match self.media_plan(request, context)? {
                Some(plan) if plan.full() => MediaReadiness::Full,
                Some(_) => MediaReadiness::Navigable,
                None => MediaReadiness::Unavailable,
            });
        }
        self.validate_media_input(request, context)?;
        Ok(MediaReadiness::Full)
    }
    async fn media_dispatch_readiness(
        &self,
        request: &ModelRequest,
        context: &RunContext,
    ) -> Result<MediaReadiness, Error> {
        if !self.navigates_media(request) {
            return self.media_readiness(request, context);
        }
        Ok(match self.prepare_media(request, context).await? {
            Some((plan, _)) if plan.full() => MediaReadiness::Full,
            Some(_) => MediaReadiness::Navigable,
            None => MediaReadiness::Unavailable,
        })
    }
    fn capabilities(&self) -> ModelCapabilities {
        let mut caps = self.program.capabilities.clone();
        caps.image_input = self.image_input();
        caps
    }
    fn calls_used(&self, response: &ModelResponse) -> Option<u64> {
        response
            .info
            .provider
            .get("_model_runtime")?
            .get("calls")?
            .as_u64()
    }
    async fn request_bound(
        &self,
        request: &ModelRequest,
        context: &RunContext,
    ) -> Result<ModelRequestBound, Error> {
        let limits = self.connection.config.endpoint_limits.get(&self.model);
        let admission = if self.navigates_media(request) {
            self.prepare_media(request, context)
                .await?
                .ok_or_else(|| failure("json_byte_limit"))?
                .1
        } else {
            self.validate_media_input(request, context)?;
            self.program
                .admit(request, &self.model, limits, context.cancel.clone())
                .await?
        };
        let calls = admission.max_requests;
        Ok(ModelRequestBound {
            max_calls: calls,
            // A protocol admission describes the requested output cap. It is
            // not an endpoint guarantee: an upstream may ignore or override
            // it (including reasoning tokens and protocol retries). Only the
            // trusted connection's per-request bounds may reserve tokens.
            max_input_tokens: limits.and_then(|v| v.max_input_tokens.checked_mul(calls)),
            max_output_tokens: limits.and_then(|v| v.max_output_tokens.checked_mul(calls)),
        })
    }
    async fn complete(
        &self,
        request: ModelRequest,
        context: &RunContext,
    ) -> Result<ModelResponse, Error> {
        let mut stream = self.stream(request, context).await?;
        while let Some(chunk) = stream.next().await {
            if let ModelChunk::Completed(response) = chunk? {
                return Ok(response);
            }
        }
        Err(failure("missing_completion"))
    }
    async fn stream(
        &self,
        request: ModelRequest,
        context: &RunContext,
    ) -> Result<ModelStream, Error> {
        if context.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        self.validate_settings(&request.settings)?;
        let (request, media_delivery, admission) = if self.navigates_media(&request) {
            let (plan, admission) = self
                .prepare_media(&request, context)
                .await?
                .ok_or_else(|| failure("json_byte_limit"))?;
            let delivery = plan.delivery();
            let materialized = plan
                .materialize(context, self.program.wire_input_cap())
                .await?;
            (materialized, Some(delivery), admission)
        } else {
            self.validate_media_input(&request, context)?;
            let admission = self
                .program
                .admit(
                    &request,
                    &self.model,
                    self.connection.config.endpoint_limits.get(&self.model),
                    context.cancel.clone(),
                )
                .await?;
            if nofy_agent_runtime::media::has_media_references(&request) {
                let projected = self.materialize_original_images(request, context).await?;
                encoded(&projected, self.program.wire_input_cap())?;
                (projected, None, admission)
            } else {
                (request, None, admission)
            }
        };
        let program = self.program.clone();
        let connection = self.connection.clone();
        let model = self.model.clone();
        let workers = self.workers.clone();
        let cancel = context.cancel.child_token();
        let task_cancel = cancel.clone();
        let dispatch = context
            .capabilities
            .get::<nofy_agent_runtime::model::ModelDispatch>();
        let (tx, rx) = mpsc::channel(16);
        let attempt_timing = context.capabilities.get::<AttemptTiming>();
        tokio::spawn(async move {
            let acquire = async {
                let local = connection
                    .slots
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|_| failure("closed"))?;
                let global = workers
                    .acquire_owned()
                    .await
                    .map_err(|_| failure("closed"))?;
                Ok::<_, Error>((local, global))
            };
            let permits = tokio::select! {
                biased;
                _ = task_cancel.cancelled() => {
                    let _ = tx.send(Err(Error::Cancelled)).await;
                    return;
                }
                result = acquire => match result {
                    Ok(permits) => permits,
                    Err(error) => {
                        let _ = tx.send(Err(error)).await;
                        return;
                    }
                },
            };
            let session = Session::start(
                program.program.clone(),
                program.executor.clone(),
                task_cancel.clone(),
            );
            let mut discarded = DiscardedUsage::default();
            let operation = execute(
                &session,
                &program,
                &connection,
                &model,
                request,
                admission,
                media_delivery.as_ref(),
                dispatch.as_deref(),
                &tx,
                &mut discarded,
            );
            let result = tokio::select! {
                biased;
                _ = task_cancel.cancelled() => Err(Error::Cancelled),
                result = timing::scope(attempt_timing, async {
                    if let Some(ms) = connection.lifecycle.total_ms {
                        tokio::time::timeout(Duration::from_millis(ms), operation)
                            .await.unwrap_or_else(|_| Err(timeout_failure("deadline")))
                    } else {
                        operation.await
                    }
                }) => result,
            };
            // An abandoned receiver or expired outer operation cannot release
            // admission while its blocking protocol step is still executing.
            session.close().await;
            drop(permits);
            if let Err(error) = result {
                let _ = tx.send(Err(discarded.annotate_failure(error))).await;
            }
        });
        Ok(Box::pin(OutputStream { rx, cancel }))
    }
}
async fn reduce(
    session: &Session,
    program: &Protocol,
    state: Value,
    frame: Frame,
    tx: &mpsc::Sender<Result<ModelChunk, Error>>,
) -> Result<Reduction, Error> {
    let value = session
        .step(json!({"phase":"event","state":state,"frame":frame}))
        .await?;
    let reduction: Reduction =
        serde_json::from_value(value).map_err(|_| failure("event_contract"))?;
    count_encoded(&reduction.state, program.limits.max_state_bytes)?;
    count_encoded(&reduction.deltas, program.limits.max_frame_bytes)?;
    for delta in &reduction.deltas {
        tx.send(Ok(ModelChunk::Delta(delta.clone())))
            .await
            .map_err(|_| Error::Cancelled)?;
    }
    Ok(reduction)
}
async fn reduce_stream_frame(
    session: &Session,
    program: &Protocol,
    frame: Frame,
    tx: &mpsc::Sender<Result<ModelChunk, Error>>,
) -> Result<bool, Error> {
    let frame_value = serde_json::to_value(&frame).map_err(|_| failure("event_contract"))?;
    let value = session.push_event(frame_value).await?;
    let reduction: StreamReduction =
        serde_json::from_value(value).map_err(|_| failure("event_contract"))?;
    count_encoded(&reduction.deltas, program.limits.max_frame_bytes)?;
    for delta in reduction.deltas {
        tx.send(Ok(ModelChunk::Delta(delta)))
            .await
            .map_err(|_| Error::Cancelled)?;
    }
    Ok(reduction.finished)
}
fn tokens(total: &mut u64, value: u64) -> Result<(), Error> {
    *total = total
        .checked_add(value)
        .ok_or_else(|| failure("token_overflow"))?;
    Ok(())
}
async fn observe_usage(
    dispatch: Option<&PhysicalDispatch>,
    input_tokens: u64,
    output_tokens: u64,
) -> Result<(), Error> {
    if let Some(dispatch) = dispatch {
        let observation = if input_tokens
            .checked_add(output_tokens)
            .is_some_and(|n| n > 0)
        {
            PhysicalObservation::Usage {
                input_tokens,
                output_tokens,
            }
        } else {
            PhysicalObservation::CompletedWithoutUsage
        };
        dispatch.observe(observation).await?;
    }
    Ok(())
}
/// Independent, contiguous batches preserve order and every message.
/// All evaluator operations are charged to the original logical Session.
async fn project_message_batches<T: serde::Serialize>(
    session: &Session,
    program: &Protocol,
    messages: &[T],
) -> Result<Vec<Value>, Error> {
    let mut projected = Vec::new();
    let mut bytes = 2usize;
    for chunk in messages.chunks(32) {
        let input = json!({"phase":"request_messages","messages":chunk});
        let output = if program.uses_native_wire_input() {
            session.ensure_active()?;
            let codec = program
                .native_codec
                .ok_or_else(|| failure("request_message_projection_contract"))?;
            let cap = program.wire_input_cap();
            let result = tokio::task::spawn_blocking(move || codec.render_wire(&input, cap))
                .await
                .map_err(|_| failure("native_request_render_failed"))??;
            session.ensure_active()?;
            result
        } else {
            session.step(input).await?
        };
        let Value::Array(mut batch) = output else {
            return Err(failure("request_message_projection_contract"));
        };
        let size = crate::models::count_encoded_size(&batch, program.wire_input_cap())?;
        bytes = bytes
            .saturating_add(size.saturating_sub(2))
            .saturating_add(usize::from(!projected.is_empty() && !batch.is_empty()));
        if bytes > program.wire_input_cap() || projected.len().saturating_add(batch.len()) > 16384 {
            return Err(failure("request_message_projection_limit"));
        }
        projected.append(&mut batch);
    }
    Ok(projected)
}
fn apply_projected_messages(
    program: &Protocol,
    body: &mut Value,
    projected: Vec<Value>,
    settings: &Value,
    cap: usize,
) -> Result<(), Error> {
    use crate::models::native::NativeCodec;
    let target = if matches!(
        program.native_codec,
        Some(NativeCodec::ResponsesV1 | NativeCodec::ResponsesV2)
    ) {
        "input"
    } else {
        "messages"
    };
    if !program.request_message_projection || !body.is_object() || body.get(target).is_some() {
        return Err(failure("request_message_projection_contract"));
    }
    if projected.len() > 16384 {
        return Err(failure("request_message_projection_limit"));
    }
    count_encoded(&projected, cap)?;
    if matches!(
        program.native_codec,
        Some(NativeCodec::MessagesV1 | NativeCodec::MessagesV2 | NativeCodec::MessagesV3)
    ) {
        crate::models::native::structured_request::apply_messages(
            body,
            projected,
            settings,
            cap,
            program.uses_native_wire_input(),
        )?;
    } else {
        body.as_object_mut()
            .ok_or_else(|| failure("request_message_projection_contract"))?
            .insert(target.into(), Value::Array(projected));
    }
    Ok(())
}

/// Measure the actual initial provider envelope and intermediate native
/// projected-message array. The empty-source-size difference is supplied by
/// MediaProjection::fit_wire; the identical native codec renders both.
fn preview_wire_size(
    program: &Protocol,
    exchange: &Exchange,
    shell: &ModelRequest,
) -> Result<usize, Error> {
    let codec = program
        .native_codec
        .ok_or_else(|| failure("request_message_projection_contract"))?;
    let appended = exchange
        .project_messages
        .as_ref()
        .ok_or_else(|| failure("request_message_projection_contract"))?;
    let mut projected = Vec::new();
    let mut push = |input| -> Result<(), Error> {
        let rendered = if program.uses_native_wire_input() {
            codec.render_wire(&input, usize::MAX)?
        } else {
            codec.render(&input, usize::MAX)?
        };
        let Value::Array(mut rendered) = rendered else {
            return Err(failure("request_message_projection_contract"));
        };
        projected.append(&mut rendered);
        Ok(())
    };
    for chunk in shell.messages.chunks(32) {
        push(json!({"phase":"request_messages","messages":chunk}))?;
    }
    for chunk in appended.chunks(32) {
        push(json!({"phase":"request_messages","messages":chunk}))?;
    }
    let message_size = crate::models::count_encoded_size(&projected, usize::MAX)?;
    let mut body = exchange.body.clone();
    apply_projected_messages(
        program,
        &mut body,
        projected,
        exchange
            .state
            .get("request")
            .and_then(|r| r.get("settings"))
            .unwrap_or(&Value::Null),
        usize::MAX,
    )?;
    Ok(message_size.max(crate::models::count_encoded_size(&body, usize::MAX)?))
}

async fn execute(
    session: &Session,
    program: &Protocol,
    connection: &Connection,
    model: &str,
    request: ModelRequest,
    admission: crate::models::program::Admission,
    media_delivery: Option<&Value>,
    dispatch: Option<&nofy_agent_runtime::model::ModelDispatch>,
    tx: &mpsc::Sender<Result<ModelChunk, Error>>,
    discarded: &mut DiscardedUsage,
) -> Result<(), Error> {
    // Declarative opt-in: retain immutable canonical history in the native
    // request owner, not in the repeated Rhai exchange-state tree. The protocol
    // receives only a settings/tools/append-only message shell.
    let mut request = request;
    let original_messages = if program.request_message_projection {
        std::mem::take(&mut request.messages)
    } else {
        Vec::new()
    };
    let mut cached_wire_prefix: Option<Vec<Value>> = None;
    let mut exchange: Exchange = serde_json::from_value(
        session
            .step(if program.request_message_projection {json!({"phase":"request","model":model,"request":request,"admission":admission,"request_message_projection":true})} else {json!({"phase":"request","model":model,"request":request,"admission":admission})})
            .await?,
    )
    .map_err(|_| failure("request_contract"))?;
    let (mut input_tokens, mut output_tokens, mut frames, mut total_bytes) = (0, 0, 0u64, 0usize);
    let mut confirmed_native_requests = 0u64;
    for calls in 1..=admission.max_requests {
        if let Some(messages) = exchange.project_messages.take() {
            if cached_wire_prefix.is_none() {
                cached_wire_prefix =
                    Some(project_message_batches(session, program, &original_messages).await?);
            }
            let mut projected = cached_wire_prefix
                .as_ref()
                .ok_or_else(|| failure("request_message_projection_contract"))?
                .clone();
            // The protocol owns only append-only messages for response-format
            // hints and retries. Reuse the exact already-rendered prefix.
            projected.extend(project_message_batches(session, program, &messages).await?);
            apply_projected_messages(
                program,
                &mut exchange.body,
                projected,
                exchange
                    .state
                    .get("request")
                    .and_then(|r| r.get("settings"))
                    .unwrap_or(&Value::Null),
                program.wire_input_cap(),
            )?;
        } else if program.request_message_projection {
            return Err(failure("request_message_projection_contract"));
        }
        count_encoded(&exchange.state, program.limits.max_state_bytes)?;
        let endpoint = connection.endpoint(&exchange.path)?;
        let body = encoded(&exchange.body, program.wire_input_cap())?;
        // Scope is the original logical credential authority and exact route,
        // not the API key itself. Do not infer provider account equivalence
        // from a credential reference when credentials have been rotated.
        let physical = if let Some(dispatch) = dispatch {
            let route = if connection.resilient {
                nofy_agent_runtime::system::content_digest(&(
                    program,
                    model,
                    &connection.config,
                    connection.lifecycle,
                    connection.credentials.identity(),
                    &exchange.path,
                ))?
            } else {
                nofy_agent_runtime::system::content_digest(&(
                    program,
                    model,
                    &connection.config,
                    connection.credentials.identity(),
                    &exchange.path,
                ))?
            };
            Some((dispatch, route))
        } else {
            None
        };
        let (client, headers) = connection.client().await?;
        let mut request = client
            .post(endpoint)
            .headers(headers)
            .header("content-type", "application/json")
            .header(
                "accept",
                match exchange.mode {
                    Mode::Sse => "text/event-stream",
                    Mode::Json => "application/json",
                },
            );
        let physical = match physical {
            Some((dispatch, route)) => {
                let claim = if connection.resilient {
                    let installed = crate::models::generation_effect::classify(
                        connection,
                        program,
                        model,
                        &exchange.path,
                        &exchange.body,
                        &body,
                        &route,
                    )?;
                    dispatch.before_physical_send_with_installed_authority(
                        route.clone(),&body,installed.as_ref().map(|proof|proof as &dyn nofy_agent_runtime::model::physical::GenerationEffectAuthority)
                    ).await?
                } else {
                    dispatch
                        .before_physical_send(route, format!("{:x}", Sha256::digest(&body)))
                        .await?
                };
                Some(claim)
            }
            None => None,
        };
        request = request.body(body);
        if let Some(physical) = &physical {
            let identity = physical.request();
            if let Some(authority) = &identity.receipt_authority {
                // Optional, installed and exactly route-bound trusted gateway
                // lookup; never assume arbitrary upstreams honor idempotency.
                request = request
                    .header("x-nofy-physical-request-id", &identity.id)
                    .header("x-nofy-physical-route", &identity.route)
                    .header("x-nofy-request-digest", &identity.request_digest)
                    .header("x-nofy-receipt-authority", authority);
            }
        }
        discarded.dispatched = calls;
        let response = timing::wait(Phase::Headers, async {
            let sent = if let Some(ms) = connection.lifecycle.headers_ms {
                tokio::time::timeout(Duration::from_millis(ms), request.send())
                    .await
                    .map_err(|_| timeout_failure("headers_deadline"))?
            } else {
                request.send().await
            };
            sent.map_err(|error| {
                if connection.resilient && error.is_connect() {
                    transport_failure("connect")
                } else {
                    transport_failure("transport")
                }
            })
        })
        .await?;
        timing::server_timing(response.headers());
        let status = response.status();
        if !status.is_success() {
            if let Some(physical) = &physical {
                physical
                    .observe(PhysicalObservation::HttpStatus {
                        status: status.as_u16(),
                    })
                    .await?;
            }
            match crate::models::errors::http_failure(
                response,
                session,
                exchange.state,
                program.limits.max_frame_bytes.min(
                    program
                        .limits
                        .max_response_bytes
                        .saturating_sub(total_bytes),
                ),
                connection.lifecycle.first_body_ms,
                connection.lifecycle.idle_ms,
                // A known HTTP rejection is not a live inference. Bound the optional
                // diagnostic body independently, retaining status and Retry-After.
                connection
                    .resilient
                    .then_some(connection.lifecycle.idle_ms.min(30_000)),
            )
            .await
            {
                crate::models::errors::HttpFailureOutcome::Fail(error) => return Err(error),
                crate::models::errors::HttpFailureOutcome::Next(value) => {
                    let result: Finished = serde_json::from_value(value)
                        .map_err(|_| failure("http_error_contract"))?;
                    if result.native_failure.is_some() || result.observed_usage.is_some() {
                        return Err(failure("http_error_contract"));
                    }
                    match (
                        result.response,
                        result.next,
                        result.failure,
                        result.retry_reason,
                    ) {
                        (None, Some(next), None, None) => {
                            tokens(&mut input_tokens, result.input_tokens)?;
                            tokens(&mut output_tokens, result.output_tokens)?;
                            exchange = next;
                            continue;
                        }
                        _ => return Err(failure("http_error_contract")),
                    }
                }
            }
        }
        let mut bytes = response.bytes_stream();
        let mut decoder = Decoder::bounded(program.limits.max_frame_bytes);
        let mut json_body = Vec::new();
        let mut finished = false;
        let mut stream_started = false;
        let mut body_phase = Phase::FirstBody;
        while let Some(chunk) = timing::wait(
            body_phase,
            tokio::time::timeout(
                Duration::from_millis(if matches!(body_phase, Phase::FirstBody) {
                    connection.lifecycle.first_body_ms
                } else {
                    connection.lifecycle.idle_ms
                }),
                bytes.next(),
            ),
        )
        .await
        .map_err(|_| {
            timeout_failure(
                if connection.resilient && matches!(body_phase, Phase::FirstBody) {
                    "first_body_deadline"
                } else {
                    "idle_deadline"
                },
            )
        })? {
            let chunk = chunk.map_err(|_| transport_failure("response_transport"))?;
            body_phase = Phase::Stream;
            total_bytes = total_bytes
                .checked_add(chunk.len())
                .ok_or_else(|| failure("response_limit"))?;
            if total_bytes > program.limits.max_response_bytes {
                return Err(failure("response_limit"));
            }
            match exchange.mode {
                Mode::Json => {
                    if chunk.len()
                        > program
                            .limits
                            .max_frame_bytes
                            .saturating_sub(json_body.len())
                    {
                        return Err(failure("frame_limit"));
                    }
                    json_body.extend_from_slice(&chunk);
                }
                Mode::Sse => {
                    for byte in chunk {
                        let frame = decoder.push_byte(byte).map_err(|error| match error {
                            DecodeError::FrameLimit => failure("frame_limit"),
                            DecodeError::InvalidUtf8 => failure("invalid_utf8"),
                        })?;
                        if let Some(frame) = frame {
                            frames += 1;
                            if frames > program.limits.max_frames {
                                if stream_started {
                                    session.abort_stream().await;
                                }
                                return Err(failure("frame_count"));
                            }
                            if !stream_started {
                                let initial_state = std::mem::take(&mut exchange.state);
                                session.begin_stream(initial_state).await?;
                                stream_started = true;
                            }
                            finished = reduce_stream_frame(session, program, frame, tx).await?;
                            if finished {
                                break;
                            }
                        }
                    }
                    if finished {
                        break;
                    }
                }
            }
        }
        if matches!(exchange.mode, Mode::Json) {
            frames += 1;
            if frames > program.limits.max_frames {
                return Err(failure("frame_count"));
            }
            let frame = Frame {
                event: "json".into(),
                data: String::from_utf8(json_body).map_err(|_| failure("invalid_utf8"))?,
            };
            let reduction = reduce(session, program, exchange.state, frame, tx).await?;
            exchange.state = reduction.state;
            finished = reduction.finished;
        }
        if !finished {
            if stream_started {
                session.abort_stream().await;
            }
            return Err(failure("truncated_stream"));
        }
        drop(bytes);
        let value = match exchange.mode {
            Mode::Sse => session.finish_stream().await?,
            Mode::Json => {
                session
                    .step(json!({"phase":if program.native_codec.is_some_and(|codec| codec.has_native_control()) {"finish_observed"} else {"finish"},"state":exchange.state}))
                    .await?
            }
        };
        let result: Finished =
            serde_json::from_value(value).map_err(|_| failure("finish_contract"))?;
        // A native-control usage observation is independent of semantic acceptance.
        // It can never be asserted by a legacy script or arbitrary provider failure detail.
        let native = program
            .native_codec
            .is_some_and(|codec| codec.has_native_control());
        if !native && (result.native_failure.is_some() || result.observed_usage.is_some()) {
            return Err(failure("finish_contract"));
        }
        let observed = result.observed_usage.as_ref();
        if let Some(usage) = observed {
            observe_usage(physical.as_ref(), usage.input_tokens, usage.output_tokens).await?;
            if usage
                .input_tokens
                .checked_add(usage.output_tokens)
                .is_some_and(|total| total > 0)
            {
                confirmed_native_requests = confirmed_native_requests
                    .checked_add(1)
                    .ok_or_else(|| failure("request_count"))?;
            }
        }
        if let Some(mut error) = result.native_failure {
            if result.response.is_some()
                || result.next.is_some()
                || result.failure.is_some()
                || result.retry_reason.is_some()
            {
                return Err(failure("finish_contract"));
            }
            // An explicit (0,0) is not a proof of absent external billing.
            // Keep the reported counts as diagnostics; the original unknown
            // accounting rule remains conservative until authority reconciles it.
            if let Some(usage) = observed {
                error.details = json!({"provider_reported_usage":{"input_tokens":usage.input_tokens,"output_tokens":usage.output_tokens}});
                if confirmed_native_requests == calls
                    && let Some(dispatch) = dispatch
                {
                    tokens(&mut input_tokens, usage.input_tokens)?;
                    tokens(&mut output_tokens, usage.output_tokens)?;
                    dispatch.confirm_failed_response_usage(
                        nofy_agent_runtime::model::ConfirmedFailureUsage {
                            input_tokens,
                            output_tokens,
                            physical_requests: calls,
                        },
                    );
                }
            }
            return Err(error.into());
        }
        match (
            result.response,
            result.next,
            result.failure,
            result.retry_reason,
        ) {
            (Some(mut response), None, None, None) => {
                if result.input_tokens != 0 || result.output_tokens != 0 {
                    return Err(failure("ambiguous_usage"));
                }
                let (physical_input, physical_output) =
                    (response.input_tokens, response.output_tokens);
                tokens(&mut input_tokens, response.input_tokens)?;
                tokens(&mut output_tokens, response.output_tokens)?;
                response.input_tokens = input_tokens;
                response.output_tokens = output_tokens;
                let mut provider = match std::mem::take(&mut response.info.provider) {
                    Value::Object(map) => map,
                    other => {
                        let mut map = serde_json::Map::new();
                        map.insert("native".into(), other);
                        map
                    }
                };
                let mut owned = if program.native_epoch {
                    json!({"calls":calls,"native_epoch_adapter":native_epoch_adapter_identity(program, connection, model)?})
                } else {
                    json!({"calls":calls})
                };
                if let Some(delivery) = media_delivery {
                    owned
                        .as_object_mut()
                        .ok_or_else(|| failure("media_delivery_contract"))?
                        .insert("media_delivery".into(), delivery.clone());
                }
                provider.insert("_model_runtime".into(), owned);
                response.info.provider = Value::Object(provider);
                encoded(&response, program.limits.max_state_bytes)?;
                if let Some(usage) = observed {
                    if (usage.input_tokens, usage.output_tokens)
                        != (physical_input, physical_output)
                    {
                        return Err(failure("ambiguous_usage"));
                    }
                } else {
                    observe_usage(physical.as_ref(), physical_input, physical_output).await?;
                }
                // Record only after complete protocol validation and before
                // any terminal channel delivery can be abandoned. Prior
                // retries must all be positively classified, not presumed free.
                if (discarded.confirmed.len() as u64 + 1 == calls
                    || (native && confirmed_native_requests == calls))
                    && let Some(dispatch) = dispatch
                {
                    dispatch.confirm_completed_response_usage(
                        nofy_agent_runtime::model::ConfirmedFailureUsage {
                            input_tokens,
                            output_tokens,
                            physical_requests: calls,
                        },
                    );
                }
                tx.send(Ok(ModelChunk::Completed(response)))
                    .await
                    .map_err(|_| Error::Cancelled)?;
                return Ok(());
            }
            (None, Some(next), None, retry_reason) => {
                // A classified response is durable before any internal repair
                // or hosted-tool continuation can begin.
                if let Some(usage) = observed {
                    if (usage.input_tokens, usage.output_tokens)
                        != (result.input_tokens, result.output_tokens)
                    {
                        return Err(failure("ambiguous_usage"));
                    }
                } else {
                    observe_usage(physical.as_ref(), result.input_tokens, result.output_tokens)
                        .await?;
                }
                tokens(&mut input_tokens, result.input_tokens)?;
                tokens(&mut output_tokens, result.output_tokens)?;
                if matches!(retry_reason, Some(RetryReason::CompletionLength)) {
                    if result
                        .input_tokens
                        .checked_add(result.output_tokens)
                        .is_some_and(|total| total > 0)
                    {
                        discarded.confirmed.push(DiscardedResponse {
                            request: calls,
                            input_tokens: result.input_tokens,
                            output_tokens: result.output_tokens,
                        });
                    }
                    // Previous deltas are observational only; tell consumers
                    // to discard this response before a new provider call.
                    tx.send(Ok(ModelChunk::Delta(ModelDelta::Status{
                        name:"completion_length_retry".into(),
                        data:json!({"discarded_request":calls,"confirmed_input_tokens":result.input_tokens,
                            "confirmed_output_tokens":result.output_tokens})
                    }))).await.map_err(|_|Error::Cancelled)?;
                }
                exchange = next;
            }
            (None, None, Some(mut terminal), None) => {
                // Only the known completed-response length-failure path
                // may use this contract. The narrow receipt is assembled
                // here, never copied from a provider's arbitrary details.
                if terminal.category != "protocol"
                    || terminal.code.as_deref() != Some("completion_length")
                    || terminal.retryable
                    || terminal.status.is_some()
                    || !terminal.details.is_null()
                    || terminal.message.len() > 4096
                {
                    return Err(failure("finish_contract"));
                }
                tokens(&mut input_tokens, result.input_tokens)?;
                tokens(&mut output_tokens, result.output_tokens)?;
                if let Some(usage) = observed {
                    if (usage.input_tokens, usage.output_tokens)
                        != (result.input_tokens, result.output_tokens)
                    {
                        return Err(failure("ambiguous_usage"));
                    }
                } else {
                    observe_usage(physical.as_ref(), result.input_tokens, result.output_tokens)
                        .await?;
                }
                terminal.details = json!({"_model_runtime_failure_usage":{
                    "input_tokens":input_tokens,"output_tokens":output_tokens,
                    "physical_requests":calls}});
                // Only every classified response together certifies the
                // aggregate. HTTP fallback or missing usage is not zero.
                if (discarded.confirmed.len() as u64 + 1 == calls
                    || (native && confirmed_native_requests == calls))
                    && let Some(dispatch) = dispatch
                {
                    dispatch.confirm_failed_response_usage(
                        nofy_agent_runtime::model::ConfirmedFailureUsage {
                            input_tokens,
                            output_tokens,
                            physical_requests: calls,
                        },
                    );
                }
                return Err(terminal.into());
            }
            _ => return Err(failure("finish_contract")),
        }
    }
    Err(failure("request_count"))
}

#[cfg(test)]
mod media_wire_tests {
    use super::*;
    use crate::models::native::NativeCodec;
    use nofy_agent_runtime::ToolCall;

    #[test]
    fn native_wire_placeholder_size_matches_actual_payload_for_all_protocols() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        for codec in [
            NativeCodec::ChatCompletionsV1,
            NativeCodec::ResponsesV1,
            NativeCodec::MessagesV2,
        ] {
            let program = Protocol {
                source: String::new(),
                native_codec: Some(codec),
                capabilities: Default::default(),
                native_epoch: false,
                request_message_projection: true,
                media_navigation: true,
                native_wire_input: false,
                stream_retained_keys: vec![],
                limits: Default::default(),
            };
            let exchange = Exchange {
                path: String::new(),
                body: json!({"model":"fixture","stream":false,"max_tokens":500}),
                mode: Mode::Json,
                state: json!({"request":{"settings":{}}}),
                project_messages: Some(vec![
                    json!({"role":"system","content":"extra protocol hint"}),
                ]),
            };
            let make = |payload: &str| ModelRequest {
                messages: vec![
                    Message::System {
                        content: "Observe evidence".into(),
                    },
                    Message::UserParts {
                        content: vec![
                            InputPart::Text {
                                text: "image".into(),
                            },
                            InputPart::Image {
                                url: format!("data:image/png;base64,{payload}"),
                            },
                        ],
                    },
                    Message::Assistant {
                        content: String::new(),
                        tool_calls: vec![ToolCall {
                            id: "call".into(),
                            name: "view".into(),
                            arguments: json!({}),
                        }],
                    },
                    Message::Tool {
                        call_id: "call".into(),
                        is_error: false,
                        content: json!({"tool_id":"view","value":{"metadata":"not projected as visual evidence"},"model_output":[{"type":"text","text":"view"},{"type":"image","mime_type":"image/png","data":payload}]}),
                    },
                ],
                tools: vec![],
                settings: json!({}),
            };
            let rendered = STANDARD.encode([123u8; 2047]);
            let small = preview_wire_size(&program, &exchange, &make("AA==")).unwrap();
            let full = preview_wire_size(&program, &exchange, &make(&rendered)).unwrap();
            assert_eq!(full - small, 2 * (rendered.len() - 4), "{codec:?}");
        }
    }
}
