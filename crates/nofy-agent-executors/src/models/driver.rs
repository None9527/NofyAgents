use crate::transport::timing;
use crate::{
    models::{
        connection::Connection,
        count_encoded, encoded,
        execution::{Binding, Session},
        failure,
        program::Protocol,
        timeout_failure, transport_failure,
    },
    transport::sse::{DecodeError, Decoder, Frame},
};
use futures::{Stream, StreamExt};
use nofy_agent_runtime::model::timing::{AttemptTiming, Phase};
use nofy_agent_runtime::{
    Error, Message, Model, ModelCapabilities, ModelChunk, ModelDelta, ModelRequest, ModelResponse,
    ModelStream, RunContext, model::ModelRequestBound,
};
use serde::Deserialize;
use serde_json::{Value, json};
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
    input_tokens: u64,
    #[serde(default)]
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

#[async_trait::async_trait]
impl Model for ProgrammedModel {
    fn tracks_dispatch(&self) -> bool {
        true
    }

    async fn validate_live_history(&self, messages: &[Message]) -> Result<(), Error> {
        self.program.history(messages).await
    }
    fn capabilities(&self) -> ModelCapabilities {
        self.program.capabilities.clone()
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
        let admission = self
            .program
            .admit(request, &self.model, limits, context.cancel.clone())
            .await?;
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
        encoded(&request, self.program.limits.max_input_bytes)?;
        let admission = self
            .program
            .admit(
                &request,
                &self.model,
                self.connection.config.endpoint_limits.get(&self.model),
                context.cancel.clone(),
            )
            .await?;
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
                dispatch.as_deref(),
                &tx,
                &mut discarded,
            );
            let result = tokio::select! {
                biased;
                _ = task_cancel.cancelled() => Err(Error::Cancelled),
                result = tokio::time::timeout(
                    Duration::from_millis(connection.config.timeout_ms),
                    timing::scope(attempt_timing, operation),
                ) => result.unwrap_or_else(|_| Err(timeout_failure("deadline"))),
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
async fn execute(
    session: &Session,
    program: &Protocol,
    connection: &Connection,
    model: &str,
    request: ModelRequest,
    admission: crate::models::program::Admission,
    dispatch: Option<&nofy_agent_runtime::model::ModelDispatch>,
    tx: &mpsc::Sender<Result<ModelChunk, Error>>,
    discarded: &mut DiscardedUsage,
) -> Result<(), Error> {
    let mut exchange: Exchange = serde_json::from_value(
        session
            .step(json!({"phase":"request","model":model,"request":request,"admission":admission}))
            .await?,
    )
    .map_err(|_| failure("request_contract"))?;
    let (mut input_tokens, mut output_tokens, mut frames, mut total_bytes) = (0, 0, 0u64, 0usize);
    for calls in 1..=admission.max_requests {
        count_encoded(&exchange.state, program.limits.max_state_bytes)?;
        let endpoint = connection.endpoint(&exchange.path)?;
        let body = encoded(&exchange.body, program.limits.max_input_bytes)?;
        let (client, headers) = connection.client().await?;
        let request = client
            .post(endpoint)
            .headers(headers)
            .header("content-type", "application/json")
            .header(
                "accept",
                match exchange.mode {
                    Mode::Sse => "text/event-stream",
                    Mode::Json => "application/json",
                },
            )
            .body(body);
        if let Some(dispatch) = dispatch {
            dispatch.before_send()?;
        }
        discarded.dispatched = calls;
        let response = timing::wait(Phase::Headers, request.send())
            .await
            .map_err(|_| transport_failure("transport"))?;
        timing::server_timing(response.headers());
        let status = response.status();
        if !status.is_success() {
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
                connection.config.idle_timeout_ms,
            )
            .await
            {
                crate::models::errors::HttpFailureOutcome::Fail(error) => return Err(error),
                crate::models::errors::HttpFailureOutcome::Next(value) => {
                    let result: Finished = serde_json::from_value(value)
                        .map_err(|_| failure("http_error_contract"))?;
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
                Duration::from_millis(connection.config.idle_timeout_ms),
                bytes.next(),
            ),
        )
        .await
        .map_err(|_| timeout_failure("idle_deadline"))?
        {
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
                    .step(json!({"phase":"finish","state":exchange.state}))
                    .await?
            }
        };
        let result: Finished =
            serde_json::from_value(value).map_err(|_| failure("finish_contract"))?;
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
                provider.insert("_model_runtime".into(), json!({"calls":calls}));
                response.info.provider = Value::Object(provider);
                encoded(&response, program.limits.max_state_bytes)?;
                tx.send(Ok(ModelChunk::Completed(response)))
                    .await
                    .map_err(|_| Error::Cancelled)?;
                return Ok(());
            }
            (None, Some(next), None, retry_reason) => {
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
                terminal.details = json!({"_model_runtime_failure_usage":{
                    "input_tokens":input_tokens,"output_tokens":output_tokens,
                    "physical_requests":calls}});
                return Err(terminal.into());
            }
            _ => return Err(failure("finish_contract")),
        }
    }
    Err(failure("request_count"))
}
