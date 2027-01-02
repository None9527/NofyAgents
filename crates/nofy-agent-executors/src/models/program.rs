#[cfg(feature = "rhai")]
mod rhai;

use crate::models::{count_encoded, count_encoded_size, failure, invalid};
use nofy_agent_runtime::{
    Error, ModelCapabilities,
    bounded_json::{MAX_EVAL_MEMORY_BYTES, MAX_MODEL_PROTOCOL_EVAL_MEMORY_BYTES},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Admission {
    pub max_requests: u64,
    pub max_output_tokens: Option<u64>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub max_requests: u64,
    pub max_frames: u64,
    pub max_input_bytes: usize,
    /// Optional real transport capacity, independent of the script control input.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_wire_input_bytes: Option<usize>,
    pub max_state_bytes: usize,
    pub max_frame_bytes: usize,
    pub max_response_bytes: usize,
    pub max_operations: u64,
    pub max_step_operations: u64,
    pub step_timeout_ms: u64,
    /// Adapter-declared maximum for request/finish evaluation; small requests still use the base guard.
    #[serde(skip_serializing_if = "is_default_eval_memory")]
    pub max_eval_memory_bytes: usize,
}
fn is_default_eval_memory(value: &usize) -> bool {
    *value == MAX_EVAL_MEMORY_BYTES
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_requests: 1,
            max_frames: 65536,
            max_input_bytes: 4 * 1024 * 1024,
            max_wire_input_bytes: None,
            max_state_bytes: 4 * 1024 * 1024,
            max_frame_bytes: 1024 * 1024,
            max_response_bytes: 64 * 1024 * 1024,
            max_operations: 10000000,
            max_step_operations: 500000,
            step_timeout_ms: 2000,
            max_eval_memory_bytes: MAX_EVAL_MEMORY_BYTES,
        }
    }
}
impl Limits {
    fn validate(&self) -> Result<(), Error> {
        if !(1..=8).contains(&self.max_requests)
            || !(1..=1000000).contains(&self.max_frames)
            || [
                self.max_input_bytes,
                self.max_state_bytes,
                self.max_frame_bytes,
            ]
            .iter()
            .any(|v| !(256..=16 * 1024 * 1024).contains(v))
            || self.max_wire_input_bytes.is_some_and(|v| v < 256)
            || !(256..=256 * 1024 * 1024).contains(&self.max_response_bytes)
            || !(1..=100000000).contains(&self.max_operations)
            || !(1..=10000000).contains(&self.max_step_operations)
            || !(1..=10000).contains(&self.step_timeout_ms)
            || !(MAX_EVAL_MEMORY_BYTES..=MAX_MODEL_PROTOCOL_EVAL_MEMORY_BYTES)
                .contains(&self.max_eval_memory_bytes)
        {
            return Err(invalid("invalid model protocol execution limits"));
        }
        Ok(())
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Protocol {
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_codec: Option<crate::models::native::NativeCodec>,
    pub capabilities: ModelCapabilities,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub native_epoch: bool,
    /// Opt-in lossless ordered, independent message projection. Admission and\n    /// exchange state receive only a settings/tools/append-only message shell;\n    /// the driver retains and renders the full immutable canonical prefix.\n    /// Opted-in history validation must be independently batch-validatable.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub request_message_projection: bool,
    /// Versioned opt-in: preserve the original logical input while the
    /// native stateless route sends an explicitly marked mixed projection.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub media_navigation: bool,
    /// Compatibility marker retained for frozen protocol identity. Ordered
    /// native request input is always a separate data plane, even when an
    /// older declaration omits this marker or sets it to false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub native_wire_input: bool,
    /// Explicit protocol-owned immutable fields, invisible during SSE event
    /// reduction and restored exactly once at finish. Empty preserves legacy
    /// semantics and source identity.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stream_retained_keys: Vec<String>,
    #[serde(default)]
    pub limits: Limits,
}

impl Protocol {
    /// Native ordered codecs are lossless data-plane renderers by contract.
    /// A control evaluator limit cannot become their implicit wire size.
    pub(crate) fn uses_native_wire_input(&self) -> bool {
        self.has_native_control() && self.request_message_projection
    }

    pub(crate) fn wire_input_cap(&self) -> usize {
        if self.uses_native_wire_input() {
            self.limits.max_wire_input_bytes.unwrap_or(usize::MAX)
        } else {
            self.limits.max_input_bytes
        }
    }

    pub fn validate(&self) -> Result<(), Error> {
        if self.has_native_control() {
            self.validate_declaration()
        } else {
            #[cfg(feature = "rhai")]
            {
                rhai::compile(self).map(|_| ())
            }
            #[cfg(not(feature = "rhai"))]
            {
                self.validate_declaration()?;
                Err(invalid(
                    "scripted model protocol requires enabling the rhai feature",
                ))
            }
        }
    }
    pub(crate) fn has_native_control(&self) -> bool {
        self.native_codec
            .is_some_and(|codec| codec.has_native_control())
    }
    pub(crate) fn validate_declaration(&self) -> Result<(), Error> {
        if self.native_codec.is_some_and(|codec| codec.retired())
            || crate::models::native::retired_official_source(&self.source)
        {
            return Err(crate::models::native::retired_error());
        }
        self.limits.validate()?;
        if (self.native_wire_input || self.limits.max_wire_input_bytes.is_some())
            && !self.uses_native_wire_input()
        {
            return Err(invalid(
                "explicit native wire limits require ordered native request input",
            ));
        }
        if self.media_navigation && !self.uses_native_wire_input() {
            return Err(invalid(
                "media navigation requires native ordered request projection",
            ));
        }
        if let Some(codec) = self.native_codec
            && !codec.validates_control(&self.source)
        {
            return Err(invalid(
                "native codec requires source-free versioned native control",
            ));
        }
        let unique = self
            .stream_retained_keys
            .iter()
            .collect::<std::collections::BTreeSet<_>>();
        if unique.len() != self.stream_retained_keys.len()
            || unique.len() > 16
            || unique.iter().any(|key| key.is_empty() || key.len() > 128)
        {
            return Err(invalid("invalid retained stream state keys"));
        }
        if self.has_native_control() {
            if self.native_epoch
                && self.native_codec != Some(crate::models::native::NativeCodec::ChatCompletionsV2)
            {
                return Err(invalid(
                    "this native control has no native epoch certificate contract",
                ));
            }
            if !self.source.is_empty() || !self.request_message_projection {
                return Err(invalid(
                    "native control requires no script source and ordered native projection",
                ));
            }
        } else if self.source.trim().is_empty() || self.source.len() > 65536 {
            return Err(invalid("protocol source requires 1..=65536 bytes"));
        }
        if let Some(schema) = &self.capabilities.settings_schema {
            nofy_agent_runtime::settings::validate_json_schema(schema)?;
        }
        Ok(())
    }
    pub(crate) fn evaluate_native(
        &self,
        input: Value,
        spent: u64,
        cap: usize,
        cancel: CancellationToken,
    ) -> Result<crate::models::execution::Evaluation, Error> {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if spent > self.limits.max_operations || cap == 0 || cap > 32 * 1024 * 1024 {
            return Err(failure("evaluation_limits"));
        }
        let Some(codec) = self.native_codec.filter(|codec| codec.has_native_control()) else {
            return Err(failure("native_control_unavailable"));
        };
        if !self.source.is_empty() || !self.request_message_projection {
            self.validate_declaration()?;
        }
        if input.get("phase").and_then(Value::as_str) == Some("event") {
            count_encoded(&input, cap)?;
            let mut input = input;
            let fields = input
                .as_object_mut()
                .ok_or_else(|| failure("event_contract"))?;
            let state = fields
                .remove("state")
                .ok_or_else(|| failure("event_contract"))?;
            let frame = fields
                .remove("frame")
                .ok_or_else(|| failure("event_contract"))?;
            let mut stream = self.begin_native_stream(state, cap)?;
            let mut result = self.push_native_event(&mut stream, frame, spent, cap, cancel)?;
            result
                .value
                .as_object_mut()
                .ok_or_else(|| failure("event_contract"))?
                .insert("state".into(), stream.into_state());
            count_encoded(&result.value, cap)?;
            return Ok(result);
        }
        let input_bytes = count_encoded_size(&input, cap)?;
        let work = 1u64.saturating_add(input_bytes.div_ceil(16) as u64);
        let next_spent = spent
            .checked_add(work)
            .filter(|n| *n <= self.limits.max_operations)
            .filter(|_| work <= self.limits.max_step_operations)
            .ok_or_else(|| failure("operation_limit"))?;
        let value = match input.get("phase").and_then(Value::as_str) {
            Some("history") => codec.history(&input)?,
            Some("request_messages") => codec.render(&input, cap)?,
            _ => codec.control(&input, cap)?,
        };
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        count_encoded(&value, cap)?;
        Ok(crate::models::execution::Evaluation {
            value,
            spent: next_spent,
        })
    }
    pub(crate) fn begin_native_stream(
        &self,
        state: Value,
        cap: usize,
    ) -> Result<crate::models::native::NativeStream, Error> {
        if cap == 0 || cap > 32 * 1024 * 1024 {
            return Err(failure("evaluation_limits"));
        }
        let Some(codec) = self.native_codec.filter(|codec| codec.has_native_control()) else {
            return Err(failure("native_control_unavailable"));
        };
        if !self.source.is_empty() || !self.request_message_projection {
            self.validate_declaration()?;
        }
        let state_cap = self.limits.max_state_bytes.min(cap);
        crate::models::native::NativeStream::new(codec, state, state_cap)
    }
    pub(crate) fn push_native_event(
        &self,
        native: &mut crate::models::native::NativeStream,
        frame: Value,
        spent: u64,
        cap: usize,
        cancel: CancellationToken,
    ) -> Result<crate::models::execution::Evaluation, Error> {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if spent > self.limits.max_operations || cap == 0 || cap > 32 * 1024 * 1024 {
            return Err(failure("evaluation_limits"));
        }
        let frame_cap = self.limits.max_frame_bytes.min(cap);
        let frame_bytes = count_encoded_size(&frame, frame_cap)?;
        let work = 1u64.saturating_add(frame_bytes.div_ceil(16) as u64);
        let next_spent = spent
            .checked_add(work)
            .filter(|n| *n <= self.limits.max_operations)
            .filter(|_| work <= self.limits.max_step_operations)
            .ok_or_else(|| failure("operation_limit"))?;
        let value = native.push(&frame, frame_cap)?;
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        count_encoded(&value, frame_cap)?;
        Ok(crate::models::execution::Evaluation {
            value,
            spent: next_spent,
        })
    }
    pub(crate) fn finish_native_stream(
        &self,
        native: crate::models::native::NativeStream,
        spent: u64,
        cap: usize,
        cancel: CancellationToken,
    ) -> Result<crate::models::execution::Evaluation, Error> {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if spent > self.limits.max_operations || cap == 0 || cap > 32 * 1024 * 1024 {
            return Err(failure("evaluation_limits"));
        }
        let state = native.into_state();
        count_encoded(&state, self.limits.max_state_bytes)?;
        self.evaluate_native(json!({"phase":"finish","state":state}), spent, cap, cancel)
    }
}

pub(crate) enum ResidentStreamState {
    #[cfg(feature = "rhai")]
    Rhai(rhai::RhaiStreamState),
    Native(crate::models::native::NativeStream),
}

pub(crate) struct Compiled {
    program: Arc<Protocol>,
    #[cfg(feature = "rhai")]
    pub(self) control: rhai::Control,
}

impl Compiled {
    pub(crate) fn new(program: Arc<Protocol>) -> Result<Self, Error> {
        #[cfg(feature = "rhai")]
        let control = rhai::Control::new(&program)?;
        #[cfg(not(feature = "rhai"))]
        program.validate()?;
        Ok(Self {
            program,
            #[cfg(feature = "rhai")]
            control,
        })
    }

    pub(crate) fn evaluate(
        &self,
        input: Value,
        spent: u64,
        cap: usize,
        cancel: CancellationToken,
    ) -> Result<crate::models::execution::Evaluation, Error> {
        if self.program.has_native_control() {
            return self.program.evaluate_native(input, spent, cap, cancel);
        }
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if spent > self.program.limits.max_operations || cap == 0 || cap > 32 * 1024 * 1024 {
            return Err(failure("evaluation_limits"));
        }
        #[cfg(not(feature = "rhai"))]
        {
            let _ = input;
            Err(failure("script_executor_unavailable"))
        }
        #[cfg(feature = "rhai")]
        {
            rhai::evaluate_compiled(&self.program, &self.control, input, spent, cap, cancel)
        }
    }

    pub(crate) fn begin_stream(
        &self,
        state: Value,
        cap: usize,
    ) -> Result<ResidentStreamState, Error> {
        if self.program.has_native_control() {
            return Ok(ResidentStreamState::Native(
                self.program.begin_native_stream(state, cap)?,
            ));
        }
        if cap == 0 || cap > 32 * 1024 * 1024 {
            return Err(failure("evaluation_limits"));
        }
        #[cfg(not(feature = "rhai"))]
        {
            let _ = state;
            Err(failure("script_executor_unavailable"))
        }
        #[cfg(feature = "rhai")]
        {
            Ok(ResidentStreamState::Rhai(rhai::begin_stream(
                &self.program,
                state,
                cap,
            )?))
        }
    }

    pub(crate) fn push_event(
        &self,
        state: ResidentStreamState,
        frame: Value,
        spent: u64,
        cap: usize,
        cancel: CancellationToken,
    ) -> Result<(ResidentStreamState, crate::models::execution::Evaluation), Error> {
        match state {
            ResidentStreamState::Native(mut native) => {
                let evaluation =
                    self.program
                        .push_native_event(&mut native, frame, spent, cap, cancel)?;
                Ok((ResidentStreamState::Native(native), evaluation))
            }
            #[cfg(feature = "rhai")]
            ResidentStreamState::Rhai(state) => {
                let (next, evaluation) = rhai::push_event(
                    &self.program,
                    &self.control,
                    state,
                    frame,
                    spent,
                    cap,
                    cancel,
                )?;
                Ok((ResidentStreamState::Rhai(next), evaluation))
            }
        }
    }

    pub(crate) fn finish_stream(
        &self,
        state: ResidentStreamState,
        spent: u64,
        cap: usize,
        cancel: CancellationToken,
    ) -> Result<crate::models::execution::Evaluation, Error> {
        match state {
            ResidentStreamState::Native(native) => self
                .program
                .finish_native_stream(native, spent, cap, cancel),
            #[cfg(feature = "rhai")]
            ResidentStreamState::Rhai(state) => {
                rhai::finish_stream(&self.program, &self.control, state, spent, cap, cancel)
            }
        }
    }
}

#[cfg(test)]
mod native_fast_path_tests {
    use super::*;
    use crate::models::{
        execution::{Binding, Evaluation, Executor, Session, StreamExecutor, Trusted},
        native::NativeCodec,
    };
    use nofy_agent_runtime::ModelRequest;

    struct PanicExecutor;

    #[async_trait::async_trait]
    impl Executor for PanicExecutor {
        async fn evaluate(
            &self,
            _program: Arc<Protocol>,
            _input: Value,
            _spent: u64,
            _cap: usize,
            _cancel: CancellationToken,
        ) -> Result<Evaluation, Error> {
            panic!("native-control protocol must never invoke scripted Executor::evaluate");
        }

        async fn begin_stream(
            &self,
            _program: Arc<Protocol>,
            _state: Value,
            _cap: usize,
            _cancel: CancellationToken,
        ) -> Result<Box<dyn StreamExecutor>, Error> {
            panic!("native-control protocol must never invoke scripted Executor::begin_stream");
        }
    }

    fn native_protocol(codec: NativeCodec, limits: Limits) -> Protocol {
        Protocol {
            source: String::new(),
            native_codec: Some(codec),
            capabilities: Default::default(),
            native_epoch: matches!(codec, NativeCodec::ChatCompletionsV2),
            request_message_projection: true,
            media_navigation: false,
            native_wire_input: false,
            stream_retained_keys: vec!["request".into(), "trail".into()],
            limits,
        }
    }

    fn sample_frames(codec: NativeCodec) -> Vec<Value> {
        let frame = |data: Value| json!({"event": data["type"], "data": data.to_string()});
        match codec {
            NativeCodec::ChatCompletionsV2 => [
                json!({"choices":[{"index":0,"delta":{"role":"assistant","content":"direct native"},"finish_reason":null}]}).to_string(),
                json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":4,"completion_tokens":3}}).to_string(),
                "[DONE]".to_owned(),
            ]
            .into_iter()
            .map(|data| json!({"event":"message","data":data}))
            .collect(),
            NativeCodec::ResponsesV2 => vec![
                frame(json!({"type":"response.created","response":{"id":"r1"}})),
                frame(json!({"type":"response.output_text.delta","delta":"direct native"})),
                frame(json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"direct native"}]}})),
                frame(json!({"type":"response.completed","response":{"id":"r1","status":"completed","usage":{"input_tokens":4,"output_tokens":3}}})),
            ],
            NativeCodec::MessagesV3 => vec![
                frame(json!({"type":"message_start","message":{"role":"assistant","content":[],"usage":{"input_tokens":4}}})),
                frame(json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}})),
                frame(json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"direct native"}})),
                frame(json!({"type":"content_block_stop","index":0})),
                frame(json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}})),
                frame(json!({"type":"message_stop"})),
            ],
            _ => unreachable!("test only constructs active native codecs"),
        }
    }

    #[tokio::test]
    async fn binding_and_session_execute_all_native_codecs_without_touching_executor() {
        let poison: Arc<dyn Executor> = Arc::new(PanicExecutor);
        for codec in [
            NativeCodec::ChatCompletionsV2,
            NativeCodec::ResponsesV2,
            NativeCodec::MessagesV3,
        ] {
            let program = Arc::new(native_protocol(codec, Limits::default()));
            program.validate().unwrap();
            let binding = Binding {
                program: program.clone(),
                executor: poison.clone(),
            };
            let request = ModelRequest {
                messages: vec![nofy_agent_runtime::Message::User {
                    content: "hello".into(),
                }],
                tools: vec![],
                settings: json!({}),
            };
            let admission = binding
                .admit(&request, "test-model", None, CancellationToken::new())
                .await
                .unwrap();
            assert!(admission.max_requests >= 1);
            binding.history(&request.messages).await.unwrap();

            let cancel = CancellationToken::new();
            let session = Session::start(program, poison.clone(), cancel.clone());
            let exchange = session
                .step(json!({
                    "phase": "request",
                    "model": "test-model",
                    "request": {"messages": [], "tools": [], "settings": {}},
                    "admission": admission,
                    "request_message_projection": true
                }))
                .await
                .unwrap();
            session
                .begin_stream(exchange["state"].clone())
                .await
                .unwrap();
            for frame in sample_frames(codec) {
                session.push_event(frame).await.unwrap();
            }
            let finished = session.finish_stream().await.unwrap();
            assert_eq!(finished["response"]["output"], "direct native", "{codec:?}");
            assert_eq!(finished["response"]["input_tokens"], 4, "{codec:?}");
            assert_eq!(finished["response"]["output_tokens"], 3, "{codec:?}");
            session.close().await;
            assert!(cancel.is_cancelled());
        }
    }

    #[tokio::test]
    async fn native_session_enforces_cancellation_operation_limits_and_closed_semantics() {
        let poison: Arc<dyn Executor> = Arc::new(PanicExecutor);

        // 1. Cancellation closes native session identically to scripted session.
        let program = Arc::new(native_protocol(
            NativeCodec::ChatCompletionsV2,
            Limits::default(),
        ));
        let cancel = CancellationToken::new();
        let session = Session::start(program.clone(), poison.clone(), cancel.clone());
        cancel.cancel();
        assert!(matches!(session.ensure_active(), Err(Error::Cancelled)));
        assert!(matches!(
            session
                .step(json!({"phase": "history", "messages": []}))
                .await,
            Err(Error::Cancelled)
        ));
        let closed_err = session
            .step(json!({"phase": "history", "messages": []}))
            .await
            .unwrap_err();
        assert!(
            closed_err.to_string().contains("worker_closed"),
            "{closed_err}"
        );

        // 2. Cumulative operation accounting across steps fails closed on max_operations.
        let tight = Arc::new(native_protocol(
            NativeCodec::ChatCompletionsV2,
            Limits {
                max_operations: 500,
                max_step_operations: 500,
                ..Default::default()
            },
        ));
        let session = Session::start(tight, poison.clone(), CancellationToken::new());
        let mut succeeded = 0usize;
        let mut hit_limit = false;
        let large_msg = "x".repeat(1024);
        for _ in 0..32 {
            match session
                .step(json!({
                    "phase": "history",
                    "messages": [{"role": "user", "content": large_msg}]
                }))
                .await
            {
                Ok(value) => {
                    assert_eq!(value, Value::Bool(true));
                    succeeded += 1;
                }
                Err(error) => {
                    assert!(
                        error.to_string().contains("operation_limit"),
                        "expected operation_limit, got {error}"
                    );
                    hit_limit = true;
                    break;
                }
            }
        }
        assert!(succeeded > 0, "at least one step should fit in 500 ops");
        assert!(hit_limit, "cumulative native accounting must hit limit");
        let after_err = session
            .step(json!({"phase": "history", "messages": []}))
            .await
            .unwrap_err();
        assert!(
            after_err.to_string().contains("worker_closed"),
            "{after_err}"
        );

        // 3. Invalid native declaration (non-empty source or missing projection) fails closed.
        let bad_source = Arc::new(Protocol {
            source: "true".into(),
            ..native_protocol(NativeCodec::ChatCompletionsV2, Limits::default())
        });
        assert!(
            Trusted
                .evaluate(
                    bad_source.clone(),
                    json!({"phase": "history", "messages": []}),
                    0,
                    4096,
                    CancellationToken::new(),
                )
                .await
                .is_err()
        );
        let bad_session = Session::start(bad_source, poison, CancellationToken::new());
        assert!(
            bad_session
                .step(json!({"phase": "history", "messages": []}))
                .await
                .is_err()
        );
    }
}
