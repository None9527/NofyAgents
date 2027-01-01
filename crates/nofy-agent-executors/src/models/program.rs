use crate::models::{count_encoded, count_encoded_size, failure, invalid};
use nofy_agent_runtime::{
    Error, ModelCapabilities,
    bounded_json::{MAX_EVAL_MEMORY_BYTES, MAX_MODEL_PROTOCOL_EVAL_MEMORY_BYTES},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[cfg(feature = "rhai")]
use crate::models::encoded;
#[cfg(feature = "rhai")]
use nofy_agent_runtime::{model::ModelFailure, system::content_digest};
#[cfg(feature = "rhai")]
use nofy_rhai_guard::{
    self as rhai_guard, MAX_CALL_LEVELS, MAX_JSON_NODES, MAX_SINGLE_STRING_BYTES, MemoryGuard,
};
#[cfg(feature = "rhai")]
use rhai::{Dynamic, Engine, OptimizationLevel};
#[cfg(feature = "rhai")]
use std::{
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

#[cfg(feature = "rhai")]
const MAX_ARRAY_SIZE: usize = 16384;
#[cfg(feature = "rhai")]
const MAX_MAP_SIZE: usize = 4096;

#[cfg(feature = "rhai")]
#[derive(Clone, Copy)]
enum Terminal {
    Cancelled,
    Timeout,
    OperationLimit,
    MemoryLimit,
}

#[cfg(feature = "rhai")]
thread_local! {
    static AST_CACHE: rhai_guard::ast_cache::AstCache<(String, usize)> = const { rhai_guard::ast_cache::AstCache::new() };
}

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
    /// The effective tokenizer ceiling must agree between the engine and AST identity.
    #[cfg(feature = "rhai")]
    fn script_string_limit(&self) -> usize {
        self.max_state_bytes.min(MAX_SINGLE_STRING_BYTES)
    }

    /// Actual bounded input size drives only the adapter evaluation resource.
    /// A generous compound-allocation factor covers canonical/wire trees, function
    /// frames and guarded transformations without consuming provider context.
    #[cfg(feature = "rhai")]
    fn memory_for_input(&self, bytes: usize) -> usize {
        MAX_EVAL_MEMORY_BYTES
            .max(bytes.saturating_mul(64))
            .min(self.max_eval_memory_bytes)
    }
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

#[cfg(feature = "rhai")]
fn engine(limits: &Limits, spent: Arc<AtomicU64>, cancel: CancellationToken) -> Engine {
    engine_with_resident(limits, spent, cancel, 0, MAX_EVAL_MEMORY_BYTES)
}
#[cfg(feature = "rhai")]
fn engine_with_resident(
    limits: &Limits,
    spent: Arc<AtomicU64>,
    cancel: CancellationToken,
    resident: usize,
    memory_budget: usize,
) -> Engine {
    // Raw engine + shared pure core whitelist (excludes sleep & ambient wall clock).
    let mut engine = Engine::new_raw();
    rhai_guard::register_pure_core(&mut engine);
    engine
        .set_optimization_level(OptimizationLevel::None)
        .set_max_operations(limits.max_step_operations)
        .set_max_call_levels(MAX_CALL_LEVELS)
        .set_max_expr_depths(64, 32)
        .set_max_variables(256)
        .set_max_functions(128)
        .set_max_modules(0);
    let guard = MemoryGuard::for_model_protocol(memory_budget.saturating_sub(resident));
    rhai_guard::install(
        &mut engine,
        limits.script_string_limit(),
        MAX_ARRAY_SIZE,
        MAX_MAP_SIZE,
        guard.clone(),
    );
    engine.set_module_resolver(rhai::module_resolvers::DummyModuleResolver::new());
    engine.disable_symbol("eval");
    engine.on_print(|_| {});
    engine.on_debug(|_, _, _| {});
    let previous = AtomicU64::new(0);
    let cap = limits.max_operations;
    let deadline = Instant::now() + Duration::from_millis(limits.step_timeout_ms);
    let progress_guard = guard.clone();
    engine.on_progress(move |operations| {
        let last = previous.swap(operations, Ordering::Relaxed);
        let delta = operations.saturating_sub(last);
        let total = spent
            .fetch_add(delta, Ordering::Relaxed)
            .saturating_add(delta);
        if cancel.is_cancelled() {
            Some(Dynamic::from(Terminal::Cancelled))
        } else if progress_guard.is_exceeded() {
            Some(Dynamic::from(Terminal::MemoryLimit))
        } else if total > cap {
            Some(Dynamic::from(Terminal::OperationLimit))
        } else if Instant::now() >= deadline {
            Some(Dynamic::from(Terminal::Timeout))
        } else {
            None
        }
    });
    let max_json_bytes = limits
        .max_state_bytes
        .max(limits.max_frame_bytes)
        .min(MAX_SINGLE_STRING_BYTES);
    let parse_guard = guard.clone();
    engine.register_fn(
        "json_parse",
        move |text: &str| -> Result<Dynamic, Box<rhai::EvalAltResult>> {
            let value = rhai_guard::parse_bounded_json(
                text,
                max_json_bytes,
                MAX_JSON_NODES,
                Some(&parse_guard),
            )
            .map_err(|err| {
                if err.is_limit {
                    parse_guard.trip()
                } else {
                    "invalid JSON".into()
                }
            })?;
            crate::models::json::dynamic(&value, max_json_bytes)
        },
    );
    let detailed_guard = guard.clone();
    engine.register_fn(
        "json_parse_detailed",
        move |text: &str| -> Result<Dynamic, Box<rhai::EvalAltResult>> {
            let outcome = match rhai_guard::parse_bounded_json(
                text,
                max_json_bytes,
                MAX_JSON_NODES,
                Some(detailed_guard.as_ref()),
            ) {
                Ok(value) => json!({"ok": true, "value": value}),
                Err(detail) if detail.is_limit => return Err(detailed_guard.trip()),
                Err(detail) => json!({
                    "ok": false,
                    "error": detail.message,
                    "line": detail.line,
                    "column": detail.column
                }),
            };
            crate::models::json::dynamic(&outcome, max_json_bytes.saturating_add(4096))
        },
    );
    let repair_guard = guard.clone();
    engine.register_fn(
        "json_repair_lexical",
        move |text: &str| -> Result<String, Box<rhai::EvalAltResult>> {
            let repaired = crate::models::json_resilience::repair_lexical(text, max_json_bytes)
                .map_err(Into::<Box<rhai::EvalAltResult>>::into)?;
            repair_guard.charge_alloc(repaired.len())?;
            Ok(repaired)
        },
    );
    let split_guard = guard.clone();
    engine.register_fn(
        "json_split_concatenated",
        move |text: &str| -> Result<Dynamic, Box<rhai::EvalAltResult>> {
            let items = rhai_guard::parse_bounded_json_objects(
                text,
                max_json_bytes,
                MAX_JSON_NODES,
                16,
                Some(split_guard.as_ref()),
            );
            if split_guard.is_exceeded() {
                return Err(split_guard.trip());
            }
            let ok = items.len() >= 2;
            crate::models::json::dynamic(
                &json!({"ok": ok, "items": items}),
                max_json_bytes.saturating_add(4096),
            )
        },
    );
    let fence_guard = guard.clone();
    engine.register_fn(
        "json_strip_fence",
        move |text: &str| -> Result<String, Box<rhai::EvalAltResult>> {
            let stripped = crate::models::json_resilience::strip_fence(text);
            fence_guard.charge_alloc(stripped.len())?;
            Ok(stripped.to_string())
        },
    );
    let stringify_guard = guard.clone();
    engine.register_fn(
        "json_stringify",
        move |value: Dynamic| -> Result<String, Box<rhai::EvalAltResult>> {
            let value = crate::models::json::value(&value, max_json_bytes)?;
            let bytes = encoded(&value, max_json_bytes).map_err(|_| "JSON byte limit")?;
            stringify_guard.charge_alloc(bytes.len())?;
            String::from_utf8(bytes).map_err(|_| "invalid JSON".into())
        },
    );
    engine.register_fn(
        "fail",
        |value: Dynamic| -> Result<Dynamic, Box<rhai::EvalAltResult>> {
            Err(Box::new(rhai::EvalAltResult::ErrorRuntime(
                value,
                rhai::Position::NONE,
            )))
        },
    );
    engine.register_fn(
        "json_schema_valid",
        |schema: Dynamic, value: Dynamic| -> Result<bool, Box<rhai::EvalAltResult>> {
            let schema = crate::models::json::value(&schema, 65536)?;
            let value = crate::models::json::value(&value, 16 * 1024 * 1024)?;
            count_encoded(&schema, 65536).map_err(|_| "JSON Schema byte limit")?;
            count_encoded(&value, 16 * 1024 * 1024).map_err(|_| "JSON value byte limit")?;
            nofy_agent_runtime::settings::validate_json_schema(&schema)
                .map_err(|_| "invalid local JSON Schema")?;
            Ok(nofy_agent_runtime::settings::validate_json_value(&schema, &value).is_ok())
        },
    );
    engine.register_fn(
        "json_schema_validate",
        |schema: Dynamic, value: Dynamic| -> Result<Dynamic, Box<rhai::EvalAltResult>> {
            let schema = crate::models::json::value(&schema, 65536)?;
            let value = crate::models::json::value(&value, 16 * 1024 * 1024)?;
            count_encoded(&schema, 65536).map_err(|_| "JSON Schema byte limit")?;
            count_encoded(&value, 16 * 1024 * 1024).map_err(|_| "JSON value byte limit")?;
            let result =
                nofy_agent_runtime::settings::validate_json_value_detailed(&schema, &value)
                    .map_err(|_| "invalid local JSON Schema")?;
            let payload = match result {
                Ok(()) => json!({"ok": true, "errors": [], "summary": ""}),
                Err(errors) => {
                    let summary = errors
                        .iter()
                        .take(5)
                        .map(|(path, msg)| format!("{path}: {msg}"))
                        .collect::<Vec<_>>()
                        .join("; ");
                    let list: Vec<Value> = errors
                        .into_iter()
                        .map(|(path, message)| json!({"path": path, "message": message}))
                        .collect();
                    json!({"ok": false, "errors": list, "summary": summary})
                }
            };
            crate::models::json::dynamic(&payload, 65536)
        },
    );
    engine.register_fn(
        "json_schema_make_strict",
        |schema: Dynamic| -> Result<Dynamic, Box<rhai::EvalAltResult>> {
            let schema = crate::models::json::value(&schema, 65536)?;
            count_encoded(&schema, 65536).map_err(|_| "JSON Schema byte limit")?;
            match crate::models::json_resilience::make_strict_schema(&schema, 65536) {
                Some(strict) => crate::models::json::dynamic(&strict, 65536),
                None => Ok(Dynamic::UNIT),
            }
        },
    );
    engine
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
    #[cfg(all(test, feature = "rhai"))]
    fn pure(&self, input: Value) -> Result<Value, Error> {
        let ast = self.compile()?;
        let input_bytes = count_encoded_size(&input, self.limits.max_input_bytes)?;
        let budget = self.limits.memory_for_input(input_bytes);
        let engine = engine_with_resident(
            &self.limits,
            Arc::default(),
            CancellationToken::new(),
            0,
            budget,
        );
        evaluate(&engine, &ast, input, self.limits.max_input_bytes, budget)
    }
    pub fn validate(&self) -> Result<(), Error> {
        if self.has_native_control() {
            self.validate_declaration()
        } else {
            #[cfg(feature = "rhai")]
            {
                self.compile().map(|_| ())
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
    #[cfg(feature = "rhai")]
    fn compile(&self) -> Result<Rc<rhai::AST>, Error> {
        self.validate_declaration()?;
        if self.has_native_control() {
            return Err(invalid("native control cannot compile Rhai"));
        }
        // The parser uses the engine's effective string limit; a warm AST cannot
        // bypass it. Other compile-time limits are fixed within this executor.
        // Evaluation time and operation budgets remain per invocation.
        let key = (
            content_digest(&self.source)?,
            self.limits.script_string_limit(),
        );
        // No constant folding executes user expressions during pure build.
        AST_CACHE.with(|cache| {
            cache.get_or_compile(key, || {
                engine(&self.limits, Arc::default(), CancellationToken::new())
                    .compile(&self.source)
                    .map_err(|error| {
                        invalid(format!("invalid model protocol Rhai source: {error}"))
                    })
            })
        })
    }
}
#[cfg(feature = "rhai")]
fn typed_failure(value: Value) -> Result<Error, Error> {
    count_encoded(&value, 65536)?;
    let mut failure: ModelFailure =
        serde_json::from_value(value).map_err(|_| failure("failure_contract"))?;
    failure.strip_runtime_usage_claims();
    if failure.category.is_empty()
        || failure.category == nofy_agent_runtime::model::MODEL_EVALUATOR_FAILURE_CATEGORY
        || failure.category.len() > 128
        || failure.message.len() > 4096
        || failure.code.as_ref().is_some_and(|c| c.len() > 256)
    {
        return Err(crate::models::failure("failure_contract"));
    }
    Ok(failure.into())
}

#[cfg(feature = "rhai")]
fn map_eval_error(error: &rhai::EvalAltResult, phase: &str, memory_budget: usize) -> Error {
    let mut root = error;
    while let rhai::EvalAltResult::ErrorInFunctionCall(_, _, inner, _)
    | rhai::EvalAltResult::ErrorInModule(_, inner, _) = root
    {
        root = inner;
    }
    if let rhai::EvalAltResult::ErrorTerminated(value, _) = root
        && let Some(terminal) = value.clone().try_cast::<Terminal>()
    {
        return match terminal {
            Terminal::Cancelled => Error::Cancelled,
            Terminal::Timeout => ModelFailure {
                category: "model_protocol".into(),
                message: "model protocol step timed out".into(),
                status: None,
                retryable: false,
                retry_after_ms: None,
                code: Some("timeout".into()),
                details: serde_json::json!({"phase": phase}),
            }
            .into(),
            Terminal::MemoryLimit => ModelFailure {
                category: "model_protocol".into(),
                message: format!("model protocol evaluation exceeded {} MiB memory limit", memory_budget.div_ceil(1024*1024)),
                status: None,
                retryable: false,
                retry_after_ms: None,
                code: Some("memory_limit".into()),
                details: serde_json::json!({"phase": phase,"memory_budget_bytes":memory_budget}),
            }
            .into(),
            Terminal::OperationLimit => ModelFailure {
                category: "model_protocol".into(),
                message: "model protocol operation failed: program".into(),
                status: None,
                retryable: false,
                retry_after_ms: None,
                code: Some("program".into()),
                details: serde_json::json!({"phase": phase, "position": root.position().to_string()}),
            }
            .into(),
        };
    }
    if matches!(root, rhai::EvalAltResult::ErrorDataTooLarge(..)) {
        return ModelFailure {
            category: "model_protocol".into(),
            message: format!(
                "model protocol evaluation exceeded {} MiB memory limit",
                memory_budget.div_ceil(1024 * 1024)
            ),
            status: None,
            retryable: false,
            retry_after_ms: None,
            code: Some("memory_limit".into()),
            details: serde_json::json!({"phase": phase}),
        }
        .into();
    }
    if let rhai::EvalAltResult::ErrorRuntime(value, _) = root
        && let Ok(value) = crate::models::json::value(value, 65536)
        && value.is_object()
    {
        return typed_failure(value).unwrap_or_else(|error| error);
    }
    ModelFailure {
        category: "model_protocol".into(),
        message: "model protocol operation failed: program".into(),
        status: None,
        retryable: false,
        retry_after_ms: None,
        code: Some("program".into()),
        details: serde_json::json!({"phase": phase, "position": root.position().to_string()}),
    }
    .into()
}

#[cfg(feature = "rhai")]
fn map_json_error(error: &rhai::EvalAltResult, fallback: &str) -> Error {
    let text = error.to_string();
    if text.contains("byte limit") {
        failure("json_byte_limit")
    } else if text.contains("losslessly") {
        failure("input_precision")
    } else {
        failure(fallback)
    }
}

#[cfg(feature = "rhai")]
fn evaluate(
    engine: &Engine,
    ast: &rhai::AST,
    input: Value,
    cap: usize,
    memory_budget: usize,
) -> Result<Value, Error> {
    let phase = input
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .chars()
        .take(32)
        .collect::<String>();
    let mut scope = rhai::Scope::new();
    let dynamic = crate::models::json::dynamic(&input, cap)
        .map_err(|error| map_json_error(&error, "input"))?;
    scope.push_dynamic("args", dynamic);
    let output = engine
        .eval_ast_with_scope::<Dynamic>(&mut scope, ast)
        .map_err(|error| map_eval_error(&error, &phase, memory_budget))?;
    let value = crate::models::json::value(&output, cap)
        .map_err(|error| map_json_error(&error, "output"))?;
    if let Some(object) = value.as_object()
        && object.len() == 1
        && let Some(failure) = object.get("failure")
    {
        return Err(typed_failure(failure.clone())?);
    }
    Ok(value)
}

pub(crate) enum ResidentStreamState {
    #[cfg(feature = "rhai")]
    Rhai(RhaiStreamState),
    Native(crate::models::native::NativeStream),
}

#[cfg(feature = "rhai")]
pub(crate) struct RhaiStreamState {
    active: Dynamic,
    retained: rhai::Map,
    active_cap: usize,
    retained_nodes: usize,
    retained_memory_bytes: usize,
}

#[cfg(feature = "rhai")]
enum Control {
    Native,
    Script(Rc<rhai::AST>),
}
pub(crate) struct Compiled {
    program: Arc<Protocol>,
    #[cfg(feature = "rhai")]
    control: Control,
}
impl Compiled {
    pub(crate) fn new(program: Arc<Protocol>) -> Result<Self, Error> {
        #[cfg(feature = "rhai")]
        let control = if program.has_native_control() {
            program.validate_declaration()?;
            Control::Native
        } else {
            Control::Script(program.compile()?)
        };
        #[cfg(not(feature = "rhai"))]
        program.validate()?;
        Ok(Self {
            program,
            #[cfg(feature = "rhai")]
            control,
        })
    }
    #[cfg(feature = "rhai")]
    fn script_ast(&self) -> Result<&rhai::AST, Error> {
        match &self.control {
            Control::Script(ast) => Ok(ast),
            Control::Native => Err(failure("native_control_cannot_evaluate_rhai")),
        }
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
            let spent = Arc::new(AtomicU64::new(spent));
            let input_bytes = count_encoded_size(&input, cap)?;
            let budget = self.program.limits.memory_for_input(input_bytes);
            let engine =
                engine_with_resident(&self.program.limits, spent.clone(), cancel, 0, budget);
            let value = evaluate(&engine, self.script_ast()?, input, cap, budget)?;
            Ok(crate::models::execution::Evaluation {
                value,
                spent: spent.load(Ordering::Relaxed),
            })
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
            let state_cap = self.program.limits.max_state_bytes.min(cap);
            let mut state = state;
            count_encoded(&state, state_cap)?;
            let mut retained = serde_json::Map::new();
            if !self.program.stream_retained_keys.is_empty() {
                let active = state
                    .as_object_mut()
                    .ok_or_else(|| failure("retained_stream_state"))?;
                for key in &self.program.stream_retained_keys {
                    let value = active
                        .remove(key)
                        .ok_or_else(|| failure("retained_stream_state"))?;
                    retained.insert(key.clone(), value);
                }
            }
            // Reserve the bytes for immutable fields throughout the entire stream.
            // Retained data cannot be read or modified by the reducer and never
            // becomes part of the repeated Rhai scope/clone/memory-budget walk.
            let retained = Value::Object(retained);
            let reserved = if self.program.stream_retained_keys.is_empty() {
                0
            } else {
                encoded(&retained, state_cap)?.len()
            };
            let active_cap = state_cap
                .checked_sub(reserved)
                .filter(|cap| *cap >= 2)
                .ok_or_else(|| failure("json_byte_limit"))?;
            let active = crate::models::json::dynamic(&state, active_cap)
                .map_err(|error| map_json_error(&error, "input"))?;
            // Validate the detached subtree with the same node/type/depth
            // constraints before it can remain resident.
            let retained = crate::models::json::dynamic(&retained, state_cap)
                .map_err(|error| map_json_error(&error, "input"))?;
            let retained_nodes =
                crate::models::json::check_dynamic_budget_reserving(&retained, state_cap, 0)
                    .map_err(|error| map_json_error(&error, "input"))?
                    .saturating_sub(1); // separate map root is rejoined, not an extra node
            crate::models::json::check_dynamic_budget_reserving(
                &active,
                active_cap,
                retained_nodes,
            )
            .map_err(|error| map_json_error(&error, "input"))?;
            let retained_memory_bytes = if self.program.stream_retained_keys.is_empty() {
                0
            } else {
                rhai_guard::resident_dynamic_bytes(&retained)
                    .map_err(|error| map_eval_error(&error, "event", MAX_EVAL_MEMORY_BYTES))?
            };
            Ok(ResidentStreamState::Rhai(RhaiStreamState {
                active,
                retained: retained.cast::<rhai::Map>(),
                active_cap,
                retained_nodes,
                retained_memory_bytes,
            }))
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
                if cancel.is_cancelled() {
                    return Err(Error::Cancelled);
                }
                if spent > self.program.limits.max_operations || cap == 0 || cap > 32 * 1024 * 1024
                {
                    return Err(failure("evaluation_limits"));
                }
                let frame_cap = self.program.limits.max_frame_bytes.min(cap);
                let _ = count_encoded_size(&frame, frame_cap)?;
                let frame_dynamic = crate::models::json::dynamic(&frame, frame_cap)
                    .map_err(|error| map_json_error(&error, "input"))?;
                let mut args = rhai::Map::new();
                args.insert("phase".into(), Dynamic::from("event"));
                let RhaiStreamState {
                    active,
                    retained,
                    active_cap,
                    retained_nodes,
                    retained_memory_bytes,
                } = state;
                args.insert("state".into(), active);
                args.insert("frame".into(), frame_dynamic);
                let spent = Arc::new(AtomicU64::new(spent));
                let engine = engine_with_resident(
                    &self.program.limits,
                    spent.clone(),
                    cancel,
                    retained_memory_bytes,
                    MAX_EVAL_MEMORY_BYTES,
                );
                let mut scope = rhai::Scope::new();
                scope.push_dynamic("args", Dynamic::from_map(args));
                let output = engine
                    .eval_ast_with_scope::<Dynamic>(&mut scope, self.script_ast()?)
                    .map_err(|error| map_eval_error(&error, "event", MAX_EVAL_MEMORY_BYTES))?;
                let mut map = output
                    .try_cast::<rhai::Map>()
                    .ok_or_else(|| failure("event_contract"))?;
                if map.len() == 1
                    && let Some(failure_value) = map.remove("failure")
                {
                    let value = crate::models::json::value(&failure_value, 65536)
                        .map_err(|error| map_json_error(&error, "output"))?;
                    return Err(typed_failure(value)?);
                }
                let Some(new_state) = map.remove("state") else {
                    return Err(failure("event_contract"));
                };
                let Some(deltas_dyn) = map.remove("deltas") else {
                    return Err(failure("event_contract"));
                };
                let Some(finished_dyn) = map.remove("finished") else {
                    return Err(failure("event_contract"));
                };
                if !map.is_empty() {
                    return Err(failure("event_contract"));
                }
                let finished = finished_dyn
                    .as_bool()
                    .map_err(|_| failure("event_contract"))?;
                let deltas =
                    crate::models::json::value(&deltas_dyn, self.program.limits.max_frame_bytes)
                        .map_err(|error| map_json_error(&error, "output"))?;
                if !deltas.is_array() {
                    return Err(failure("event_contract"));
                }
                if !retained.is_empty() {
                    let active = new_state
                        .read_lock::<rhai::Map>()
                        .ok_or_else(|| failure("retained_stream_state"))?;
                    if retained.keys().any(|key| active.contains_key(key.as_str()))
                        || active.len().saturating_add(retained.len()) > MAX_MAP_SIZE
                    {
                        return Err(failure("retained_stream_state"));
                    }
                }
                crate::models::json::check_dynamic_budget_reserving(
                    &new_state,
                    active_cap,
                    retained_nodes,
                )
                .map_err(|error| map_json_error(&error, "output"))?;
                Ok((
                    ResidentStreamState::Rhai(RhaiStreamState {
                        active: new_state,
                        retained,
                        active_cap,
                        retained_nodes,
                        retained_memory_bytes,
                    }),
                    crate::models::execution::Evaluation {
                        value: serde_json::json!({"deltas": deltas, "finished": finished}),
                        spent: spent.load(Ordering::Relaxed),
                    },
                ))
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
                if cancel.is_cancelled() {
                    return Err(Error::Cancelled);
                }
                if spent > self.program.limits.max_operations || cap == 0 || cap > 32 * 1024 * 1024
                {
                    return Err(failure("evaluation_limits"));
                }
                let RhaiStreamState {
                    active, retained, ..
                } = state;
                let state = if retained.is_empty() {
                    active
                } else {
                    let mut map = active
                        .try_cast::<rhai::Map>()
                        .ok_or_else(|| failure("retained_stream_state"))?;
                    for (key, value) in retained {
                        if map.insert(key, value).is_some() {
                            return Err(failure("retained_stream_state"));
                        }
                    }
                    Dynamic::from_map(map)
                };
                // The recombined tree remains inside the original final-state limit;
                // retained data cannot bypass the final evaluator's ordinary guard.
                crate::models::json::check_dynamic_budget(
                    &state,
                    self.program.limits.max_state_bytes,
                )
                .map_err(|error| map_json_error(&error, "output"))?;
                let resident = rhai_guard::resident_dynamic_bytes(&state)
                    .map_err(|error| map_eval_error(&error, "finish", MAX_EVAL_MEMORY_BYTES))?;
                let budget = self.program.limits.memory_for_input(resident);
                let mut args = rhai::Map::new();
                args.insert("phase".into(), Dynamic::from("finish"));
                args.insert("state".into(), state);
                let spent = Arc::new(AtomicU64::new(spent));
                let engine =
                    engine_with_resident(&self.program.limits, spent.clone(), cancel, 0, budget);
                let mut scope = rhai::Scope::new();
                scope.push_dynamic("args", Dynamic::from_map(args));
                let output = engine
                    .eval_ast_with_scope::<Dynamic>(&mut scope, self.script_ast()?)
                    .map_err(|error| map_eval_error(&error, "finish", budget))?;
                let value = crate::models::json::value(&output, cap)
                    .map_err(|error| map_json_error(&error, "output"))?;
                if let Some(object) = value.as_object()
                    && object.len() == 1
                    && let Some(failure) = object.get("failure")
                {
                    return Err(typed_failure(failure.clone())?);
                }
                Ok(crate::models::execution::Evaluation {
                    value,
                    spent: spent.load(Ordering::Relaxed),
                })
            }
        }
    }
}

#[cfg(all(test, feature = "rhai"))]
mod tests {
    use super::*;
    use crate::models::execution::{Session, Trusted};

    #[test]
    fn tokenizer_limit_is_part_of_protocol_compile_identity() {
        // Both limits are legal protocol declarations. Use distinct source text
        // to isolate each order from the thread-local cache.
        for high_first in [true, false] {
            let source = format!(
                "let value = \"{}\"; 0 // protocol-cache-{high_first}",
                "a".repeat(512)
            );
            let low = Protocol {
                source,
                native_codec: None,
                capabilities: Default::default(),
                native_epoch: false,
                request_message_projection: false,
                media_navigation: false,
                native_wire_input: false,
                stream_retained_keys: Vec::new(),
                limits: Limits {
                    max_state_bytes: 256,
                    ..Default::default()
                },
            };
            let mut high = low.clone();
            high.limits.max_state_bytes = 1024;
            low.validate_declaration().unwrap();
            high.validate_declaration().unwrap();

            // The cold compiler is the oracle, independent of cache state.
            assert!(
                engine(&low.limits, Arc::default(), CancellationToken::new())
                    .compile(&low.source)
                    .is_err()
            );
            if !high_first {
                assert!(low.validate().is_err(), "cold low must reject literal");
            }
            high.validate().unwrap();
            let first = high.compile().unwrap();
            assert!(Rc::ptr_eq(&first, &high.compile().unwrap()));
            assert!(
                low.validate().is_err(),
                "warm high AST must not bypass low protocol tokenizer limit"
            );
        }
    }

    #[test]
    fn protocol_cache_reuses_equal_effective_compile_identity() {
        let mut protocol = Protocol {
            source: "let value = \"effective cap reuse\"; 0".into(),
            native_codec: None,
            capabilities: Default::default(),
            native_epoch: false,
            request_message_projection: false,
            media_navigation: false,
            native_wire_input: false,
            stream_retained_keys: Vec::new(),
            limits: Limits {
                max_state_bytes: MAX_SINGLE_STRING_BYTES,
                ..Default::default()
            },
        };
        let first = protocol.compile().unwrap();
        protocol.limits.max_state_bytes = 2 * MAX_SINGLE_STRING_BYTES;
        protocol.limits.step_timeout_ms = 1000;
        protocol.limits.max_step_operations = 1000;
        protocol.limits.max_operations = 1000;
        let second = protocol.compile().unwrap();
        assert!(Rc::ptr_eq(&first, &second));
    }

    #[test]
    fn full_native_control_has_no_script_ast_or_fallback() {
        use crate::models::native::NativeCodec;
        let protocol = Protocol {
            source: String::new(),
            native_codec: Some(NativeCodec::ChatCompletionsV2),
            capabilities: Default::default(),
            native_epoch: true,
            request_message_projection: true,
            media_navigation: true,
            native_wire_input: true,
            stream_retained_keys: Vec::new(),
            limits: Limits::default(),
        };
        protocol.validate().unwrap();
        assert!(protocol.compile().is_err());
        let compiled = Compiled::new(Arc::new(protocol.clone())).unwrap();
        assert!(matches!(compiled.control, Control::Native));
        assert!(compiled.script_ast().is_err());
        assert!(
            Compiled::new(Arc::new(Protocol {
                native_codec: Some(NativeCodec::ChatCompletionsV1),
                ..protocol.clone()
            }))
            .is_err()
        );
        assert!(
            Compiled::new(Arc::new(Protocol {
                request_message_projection: false,
                ..protocol
            }))
            .is_err()
        );
    }

    #[test]
    fn native_ordered_wire_capacity_is_not_a_script_or_opt_in_setting() {
        use crate::models::native::NativeCodec;
        let mut protocol = Protocol {
            source: String::new(),
            native_codec: None,
            capabilities: Default::default(),
            native_epoch: false,
            request_message_projection: true,
            media_navigation: true,
            native_wire_input: false,
            stream_retained_keys: Vec::new(),
            limits: Limits {
                max_input_bytes: 1024 * 1024,
                ..Default::default()
            },
        };
        assert_eq!(protocol.wire_input_cap(), 1024 * 1024);
        for codec in [
            NativeCodec::ChatCompletionsV2,
            NativeCodec::ResponsesV2,
            NativeCodec::MessagesV3,
        ] {
            protocol.native_codec = Some(codec);
            protocol.native_wire_input = false;
            protocol.limits.max_wire_input_bytes = None;
            assert!(protocol.uses_native_wire_input());
            assert_eq!(protocol.wire_input_cap(), usize::MAX);
            protocol.native_wire_input = true;
            assert_eq!(protocol.wire_input_cap(), usize::MAX);
            protocol.native_wire_input = false;
            protocol.limits.max_wire_input_bytes = Some(2 * 1024 * 1024);
            assert_eq!(protocol.wire_input_cap(), 2 * 1024 * 1024);
        }
    }

    #[test]
    fn chat_request_uses_bounded_input_scaled_protocol_memory_and_preserves_wire() {
        let new = Protocol {
            source: String::new(),
            capabilities: Default::default(),
            native_codec: Some(crate::models::native::NativeCodec::ChatCompletionsV2),
            native_epoch: true,
            request_message_projection: true,
            media_navigation: false,
            native_wire_input: false,
            stream_retained_keys: vec![],
            limits: Limits {
                max_requests: 8,
                max_eval_memory_bytes: MAX_MODEL_PROTOCOL_EVAL_MEMORY_BYTES,
                ..Default::default()
            },
        };
        let render = |protocol: &Protocol, mut input: Value| -> Result<Value, Error> {
            let original = std::mem::replace(&mut input["request"]["messages"], json!([]));
            input["request_message_projection"] = json!(true);
            let compiled = Compiled::new(Arc::new(protocol.clone()))?;
            let cancel = CancellationToken::new();
            let cap = protocol.limits.max_input_bytes;
            let mut exchange = compiled.evaluate(input, 0, cap, cancel.clone())?.value;
            let suffix = exchange
                .as_object_mut()
                .unwrap()
                .remove("project_messages")
                .unwrap();
            let mut wire = Vec::new();
            for list in [&original, &suffix] {
                for batch in list.as_array().unwrap().chunks(32) {
                    let projected = protocol.native_codec.unwrap().render_wire(
                        &json!({"phase":"request_messages","messages":batch}),
                        protocol.wire_input_cap(),
                    )?;
                    wire.extend(projected.as_array().unwrap().iter().cloned());
                }
            }
            exchange["body"]["messages"] = json!(wire);
            Ok(exchange)
        };
        assert_eq!(new.limits.memory_for_input(128), MAX_EVAL_MEMORY_BYTES);
        assert_eq!(
            new.limits.memory_for_input(usize::MAX),
            MAX_MODEL_PROTOCOL_EVAL_MEMORY_BYTES
        );
        let mut messages = vec![json!({"role":"system","content":"system"})];
        for i in 0..138 {
            let id = format!("call-{i}");
            messages.push(json!({"role":"user","content":format!("source {i}")}));
            messages.push(json!({"role":"opaque","provider":"openai.chat_completions/v1","value":{"role":"assistant","content":"","reasoning_content":"native protocol detail ".repeat(180),"tool_calls":[{"id":id,"type":"function","function":{"name":"read","arguments":"{}"}}]}}));
            messages.push(json!({"role":"tool","call_id":id,"content":{"tool_id":"read","value":{"internal":"hidden business"},"model_output":[{"type":"text","text":"source record ".repeat(120)}]},"is_error":false}));
            messages.push(json!({"role":"opaque","provider":"openai.chat_completions/v1","value":{"role":"assistant","content":format!("verified {i}"),"reasoning_content":"completed task ".repeat(40)}}));
        }
        let req = json!({"messages":messages,"tools":[],"settings":{"max_output_tokens":12288}});
        let input = json!({"phase":"request","model":"test","request":req,"admission":{"max_requests":1,"max_output_tokens":12288}});
        let result = render(&new, input.clone())
            .expect("large canonical chat must render under bounded adapter allocation");
        assert_eq!(result["state"]["request"]["messages"], json!([]));
        assert_eq!(
            result["state"]["request"]["settings"],
            input["request"]["settings"]
        );
        let wire = result["body"]["messages"].as_array().unwrap();
        assert_eq!(wire.len(), 553);
        assert_eq!(
            wire[2]["reasoning_content"],
            messages[2]["value"]["reasoning_content"]
        );
        assert!(
            !serde_json::to_string(&wire[3])
                .unwrap()
                .contains("hidden business")
        );
        // Optional exact real failed synthetic fixture. No provider calls, no
        // private trace included in the repository.
        if let Ok(path) = std::env::var("NOFY_PROTOCOL_REQUEST_FIXTURE") {
            let req: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            let input = json!({"phase":"request","model":"test","request":req,"admission":{"max_requests":8,"max_output_tokens":12288}});
            let real = render(&new, input.clone()).expect("exact previously rejected request");
            assert_eq!(real["state"]["request"]["messages"], json!([]));
            assert_eq!(
                real["state"]["request"]["settings"],
                input["request"]["settings"]
            );
            assert_eq!(
                real["body"]["messages"].as_array().unwrap().len(),
                req["messages"].as_array().unwrap().len()
            );
            let full = new
                .native_codec
                .unwrap()
                .render_wire(
                    &json!({"phase":"request_messages","messages":req["messages"]}),
                    new.wire_input_cap(),
                )
                .unwrap();
            assert_eq!(
                real["body"]["messages"], full,
                "lossless exact large wire parity"
            );
            eprintln!(
                "exact long request offline rendered, {} input bytes, {} messages",
                serde_json::to_vec(&req).unwrap().len(),
                req["messages"].as_array().unwrap().len()
            );
        }
    }
    #[test]
    fn retained_stream_fields_are_isolated_restored_and_fenced() {
        let token = CancellationToken::new();
        let make = |event: &str| {
            Compiled::new(Arc::new(Protocol {
                source: format!(
                    r#"switch args.phase {{
                    "event" => {{ let state = args.state; {event} }},
                    "finish" => #{{retained:args.state.request, count:args.state.count}},
                    _ => ()
                }}"#
                ),
                capabilities: Default::default(),
                native_codec: None,
                native_epoch: false,
                request_message_projection: false,
                media_navigation: false,
                native_wire_input: false,
                stream_retained_keys: vec!["request".into()],
                limits: Default::default(),
            }))
            .unwrap()
        };
        let good = make(
            r#"if state.request != () { throw "retained context was visible"; }
            state.count += 1;
            #{state:state,deltas:[],finished:false}"#,
        );
        let raw = json!({"request":{"messages":["original","second"]},"count":0});
        let mut state = good.begin_stream(raw.clone(), 1 << 20).unwrap();
        let mut spent = 0;
        for _ in 0..10 {
            let (next, result) = good
                .push_event(state, json!({}), spent, 1 << 20, token.clone())
                .unwrap();
            state = next;
            spent = result.spent;
        }
        let result = good
            .finish_stream(state, spent, 1 << 20, token.clone())
            .unwrap();
        assert_eq!(result.value, json!({"retained":raw["request"],"count":10}));
        assert!(good.begin_stream(json!({"count":0}), 1 << 20).is_err());
        let collision = make(
            r#"state.request = #{injected:true};
            #{state:state,deltas:[],finished:false}"#,
        );
        let state = collision.begin_stream(raw, 1 << 20).unwrap();
        assert!(
            collision
                .push_event(state, json!({}), 0, 1 << 20, token.clone())
                .is_err()
        );
    }

    #[test]
    fn retained_stream_state_cannot_evade_total_byte_limit() {
        let protocol = Protocol {
            source: format!(
                r#"let state=args.state; state.data = "{}";
            #{{state:state,deltas:[],finished:false}}"#,
                "b".repeat(400)
            ),
            capabilities: Default::default(),
            native_codec: None,
            native_epoch: false,
            request_message_projection: false,
            media_navigation: false,
            native_wire_input: false,
            stream_retained_keys: vec!["request".into()],
            limits: Limits {
                max_state_bytes: 1024,
                ..Default::default()
            },
        };
        let compiled = Compiled::new(Arc::new(protocol)).unwrap();
        let state = compiled
            .begin_stream(json!({"request":"a".repeat(800),"data":""}), 1024)
            .unwrap();
        assert!(
            compiled
                .push_event(state, json!({}), 0, 1024, CancellationToken::new())
                .is_err()
        );
    }

    #[test]
    fn protocol_failure_cannot_claim_reserved_adapter_usage() {
        let error = typed_failure(serde_json::json!({
            "category":"transport","message":"fixture","status":null,"retryable":false,
            "retry_after_ms":null,"code":"response_transport",
            "details":{"_model_runtime_failure_usage":{"input_tokens":9},
                "_model_runtime_partial_usage":{"dispatched_requests":2},"native":"keep"}
        }))
        .unwrap();
        let Error::ModelFailure(failure) = error else {
            panic!("typed error");
        };
        assert_eq!(failure.details, serde_json::json!({"native":"keep"}));
    }

    #[test]
    fn full_unsigned_json_values_survive_input_parse_stringify_and_native_output() {
        let value = serde_json::json!({"id":u64::MAX,"signed":i64::MIN,"nested":[9007199254740993u64,1.25,true,null]});
        let protocol = Protocol {
            source: "#{value: args.value, parsed: json_parse(args.text), encoded: json_stringify(args.value)}"
                .into(),
            capabilities: Default::default(),
            native_codec: None,
            native_epoch: false,
            request_message_projection: false,
            media_navigation: false,
            native_wire_input: false,
            stream_retained_keys: vec![],
            limits: Default::default(),
        };
        let result = protocol
            .pure(serde_json::json!({"value":value,"text":value.to_string()}))
            .unwrap();
        assert_eq!(result["value"], value);
        assert_eq!(result["parsed"], value);
        assert_eq!(
            serde_json::from_str::<Value>(result["encoded"].as_str().unwrap()).unwrap(),
            value
        );
    }

    #[test]
    fn raw_whitelist_forbids_timestamp_sleep_and_indirect_calls_and_caches_ast() {
        for expr in [
            "timestamp()",
            "Fn(\"timestamp\").call()",
            "sleep(0)",
            "sleep(0.0)",
            "Fn(\"sleep\").call(0)",
        ] {
            let protocol = Protocol {
                source: expr.into(),
                capabilities: Default::default(),
                native_codec: None,
                native_epoch: false,
                request_message_projection: false,
                media_navigation: false,
                native_wire_input: false,
                stream_retained_keys: vec![],
                limits: Default::default(),
            };
            assert!(
                protocol.pure(serde_json::json!({})).is_err(),
                "{expr} must fail"
            );
        }
        let cached = Protocol {
            source: "#{ok: args.n + 1}".into(),
            capabilities: Default::default(),
            native_codec: None,
            native_epoch: false,
            request_message_projection: false,
            media_navigation: false,
            native_wire_input: false,
            stream_retained_keys: vec![],
            limits: Default::default(),
        };
        let first = cached.compile().unwrap();
        let second = cached.compile().unwrap();
        assert!(Rc::ptr_eq(&first, &second));
    }

    #[tokio::test]
    async fn operation_accounting_spans_steps_and_cancellation_waits_for_worker_exit() {
        let protocol = Arc::new(Protocol {
            source: "#{value: args.value}".into(),
            capabilities: Default::default(),
            native_codec: None,
            native_epoch: false,
            request_message_projection: false,
            media_navigation: false,
            native_wire_input: false,
            stream_retained_keys: vec![],
            limits: Limits {
                max_operations: 200,
                ..Default::default()
            },
        });
        let cancel = CancellationToken::new();
        let session = Session::start(protocol, Arc::new(Trusted), cancel.clone());
        let mut success = 0;
        let mut stopped = false;
        for _ in 0..100 {
            match session.step(serde_json::json!({"value":1})).await {
                Ok(value) => {
                    assert_eq!(value, serde_json::json!({"value":1}));
                    success += 1;
                }
                Err(_) => {
                    stopped = true;
                    break;
                }
            }
        }
        assert!(success > 0 && success < 100);
        assert!(stopped);
        tokio::time::timeout(Duration::from_secs(1), session.close())
            .await
            .unwrap();
        assert!(cancel.is_cancelled());
    }

    #[test]
    fn compilation_does_not_evaluate_constant_expressions_and_history_is_explicit() {
        let protocol = Protocol {
            source: "let x = 1 / 0; false".into(),
            capabilities: Default::default(),
            native_codec: None,
            native_epoch: false,
            request_message_projection: false,
            media_navigation: false,
            native_wire_input: false,
            stream_retained_keys: vec![],
            limits: Default::default(),
        };
        protocol.validate().unwrap();
        assert!(
            protocol
                .pure(serde_json::json!({"phase":"history","messages":[]}))
                .is_err()
        );
        let rejected = Protocol {
            source: "false".into(),
            ..protocol
        };
        assert_eq!(
            rejected
                .pure(serde_json::json!({"phase":"history","messages":[]}))
                .unwrap(),
            Value::Bool(false)
        );
        let invalid = Protocol {
            source: "[".into(),
            ..rejected
        };
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn wall_clock_timeout_and_compound_16_mib_memory_cap_reject_hostile_protocols() {
        let timeout_protocol = Protocol {
            source: "try { loop {} } catch (e) { true }".into(),
            capabilities: Default::default(),
            native_codec: None,
            native_epoch: false,
            request_message_projection: false,
            media_navigation: false,
            native_wire_input: false,
            stream_retained_keys: vec![],
            limits: Limits {
                max_operations: 100_000_000,
                max_step_operations: 10_000_000,
                step_timeout_ms: 25,
                ..Default::default()
            },
        };
        let started = Instant::now();
        let err = timeout_protocol
            .pure(serde_json::json!({"phase": "request"}))
            .unwrap_err();
        let Error::ModelFailure(failure) = err else {
            panic!("expected model failure timeout: {err}");
        };
        assert_eq!(failure.code.as_deref(), Some("timeout"));
        assert!(started.elapsed() < Duration::from_secs(2));

        let mut multi_var = "let seed = \"x\"; for n in 0..21 { seed += seed; }\n".to_string();
        for n in 0..24 {
            multi_var.push_str(&format!("let v{n} = seed + \"{n}\";\n"));
        }
        multi_var.push_str("true");

        for (label, source) in [
            ("multi_var", multi_var.as_str()),
            (
                "nested_array_x_string",
                "let s = \"x\"; for i in 0..16 { s += s; } let a = []; for i in 0..1024 { a.push(s + i); } a",
            ),
            (
                "map_key_amplification",
                "let k = \"x\"; for i in 0..16 { k += k; } let m = #{}; for i in 0..512 { m[k + i] = 1; } m",
            ),
            (
                "replace_bomb",
                "let a = \"a\"; for i in 0..15 { a += a; } let b = \"x\"; for i in 0..15 { b += b; } a.replace(\"a\", b); true",
            ),
            (
                "chars_stream_pad",
                "let s = \"x\"; for i in 0..20 { s += s; } let a = []; a.pad(4096, s.chars()); true",
            ),
            (
                "json_parse_dom_node_bomb",
                "let s = \"0,\"; for i in 0..17 { s += s; } json_parse(\"[\" + s + \"0]\")",
            ),
        ] {
            let protocol = Protocol {
                source: source.into(),
                capabilities: Default::default(),
                native_codec: None,
                native_epoch: false,
                request_message_projection: false,
                media_navigation: false,
                native_wire_input: false,
                stream_retained_keys: vec![],
                limits: Limits {
                    max_state_bytes: 16 * 1024 * 1024,
                    max_operations: 100_000_000,
                    max_step_operations: 10_000_000,
                    step_timeout_ms: 5_000,
                    ..Default::default()
                },
            };
            let err = protocol
                .pure(serde_json::json!({"phase": "event"}))
                .unwrap_err();
            let Error::ModelFailure(failure) = err else {
                panic!("{label}: expected model failure memory_limit: {err}");
            };
            assert_eq!(
                failure.code.as_deref(),
                Some("memory_limit"),
                "{label}: {failure:?}"
            );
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
