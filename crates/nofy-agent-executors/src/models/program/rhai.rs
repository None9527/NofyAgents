//! Optional Rhai script engine, AST cache, and stateful Rhai stream reducer
//! for custom third-party model protocols. Official native codecs bypass this
//! module completely.
use super::{Limits, Protocol};
use crate::models::{count_encoded, count_encoded_size, encoded, failure, invalid};
use nofy_agent_runtime::{
    Error, bounded_json::MAX_EVAL_MEMORY_BYTES, model::ModelFailure, system::content_digest,
};
use nofy_rhai_guard::{
    self as rhai_guard, MAX_CALL_LEVELS, MAX_JSON_NODES, MAX_SINGLE_STRING_BYTES, MemoryGuard,
};
use rhai::{Dynamic, Engine, OptimizationLevel};
use serde_json::{Value, json};
use std::{
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

const MAX_ARRAY_SIZE: usize = 16384;
const MAX_MAP_SIZE: usize = 4096;

#[derive(Clone, Copy)]
enum Terminal {
    Cancelled,
    Timeout,
    OperationLimit,
    MemoryLimit,
}

thread_local! {
    static AST_CACHE: rhai_guard::ast_cache::AstCache<(String, usize)> = const { rhai_guard::ast_cache::AstCache::new() };
}

/// The effective tokenizer ceiling must agree between the engine and AST identity.
fn script_string_limit(limits: &Limits) -> usize {
    limits.max_state_bytes.min(MAX_SINGLE_STRING_BYTES)
}

/// Actual bounded input size drives only the adapter evaluation resource.
/// A generous compound-allocation factor covers canonical/wire trees, function
/// frames and guarded transformations without consuming provider context.
fn memory_for_input(limits: &Limits, bytes: usize) -> usize {
    MAX_EVAL_MEMORY_BYTES
        .max(bytes.saturating_mul(64))
        .min(limits.max_eval_memory_bytes)
}

fn engine(limits: &Limits, spent: Arc<AtomicU64>, cancel: CancellationToken) -> Engine {
    engine_with_resident(limits, spent, cancel, 0, MAX_EVAL_MEMORY_BYTES)
}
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
        script_string_limit(limits),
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

pub(super) fn compile(protocol: &Protocol) -> Result<Rc<rhai::AST>, Error> {
    protocol.validate_declaration()?;
    if protocol.has_native_control() {
        return Err(invalid("native control cannot compile Rhai"));
    }
    // The parser uses the engine's effective string limit; a warm AST cannot
    // bypass it. Other compile-time limits are fixed within this executor.
    // Evaluation time and operation budgets remain per invocation.
    let key = (
        content_digest(&protocol.source)?,
        script_string_limit(&protocol.limits),
    );
    // No constant folding executes user expressions during pure build.
    AST_CACHE.with(|cache| {
        cache.get_or_compile(key, || {
            engine(&protocol.limits, Arc::default(), CancellationToken::new())
                .compile(&protocol.source)
                .map_err(|error| invalid(format!("invalid model protocol Rhai source: {error}")))
        })
    })
}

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

pub(crate) struct RhaiStreamState {
    active: Dynamic,
    retained: rhai::Map,
    active_cap: usize,
    retained_nodes: usize,
    retained_memory_bytes: usize,
}

pub(super) enum Control {
    Native,
    Script(Rc<rhai::AST>),
}

impl Control {
    pub(super) fn new(program: &Protocol) -> Result<Self, Error> {
        if program.has_native_control() {
            program.validate_declaration()?;
            Ok(Self::Native)
        } else {
            Ok(Self::Script(compile(program)?))
        }
    }

    pub(super) fn script_ast(&self) -> Result<&rhai::AST, Error> {
        match self {
            Self::Script(ast) => Ok(ast),
            Self::Native => Err(failure("native_control_cannot_evaluate_rhai")),
        }
    }
}

pub(super) fn evaluate_compiled(
    program: &Protocol,
    control: &Control,
    input: Value,
    spent: u64,
    cap: usize,
    cancel: CancellationToken,
) -> Result<crate::models::execution::Evaluation, Error> {
    let spent = Arc::new(AtomicU64::new(spent));
    let input_bytes = count_encoded_size(&input, cap)?;
    let budget = memory_for_input(&program.limits, input_bytes);
    let engine = engine_with_resident(&program.limits, spent.clone(), cancel, 0, budget);
    let value = evaluate(&engine, control.script_ast()?, input, cap, budget)?;
    Ok(crate::models::execution::Evaluation {
        value,
        spent: spent.load(Ordering::Relaxed),
    })
}

pub(super) fn begin_stream(
    program: &Protocol,
    state: Value,
    cap: usize,
) -> Result<RhaiStreamState, Error> {
    let state_cap = program.limits.max_state_bytes.min(cap);
    let mut state = state;
    count_encoded(&state, state_cap)?;
    let mut retained = serde_json::Map::new();
    if !program.stream_retained_keys.is_empty() {
        let active = state
            .as_object_mut()
            .ok_or_else(|| failure("retained_stream_state"))?;
        for key in &program.stream_retained_keys {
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
    let reserved = if program.stream_retained_keys.is_empty() {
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
    crate::models::json::check_dynamic_budget_reserving(&active, active_cap, retained_nodes)
        .map_err(|error| map_json_error(&error, "input"))?;
    let retained_memory_bytes = if program.stream_retained_keys.is_empty() {
        0
    } else {
        rhai_guard::resident_dynamic_bytes(&retained)
            .map_err(|error| map_eval_error(&error, "event", MAX_EVAL_MEMORY_BYTES))?
    };
    Ok(RhaiStreamState {
        active,
        retained: retained.cast::<rhai::Map>(),
        active_cap,
        retained_nodes,
        retained_memory_bytes,
    })
}

pub(super) fn push_event(
    program: &Protocol,
    control: &Control,
    state: RhaiStreamState,
    frame: Value,
    spent: u64,
    cap: usize,
    cancel: CancellationToken,
) -> Result<(RhaiStreamState, crate::models::execution::Evaluation), Error> {
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    if spent > program.limits.max_operations || cap == 0 || cap > 32 * 1024 * 1024 {
        return Err(failure("evaluation_limits"));
    }
    let frame_cap = program.limits.max_frame_bytes.min(cap);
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
        &program.limits,
        spent.clone(),
        cancel,
        retained_memory_bytes,
        MAX_EVAL_MEMORY_BYTES,
    );
    let mut scope = rhai::Scope::new();
    scope.push_dynamic("args", Dynamic::from_map(args));
    let output = engine
        .eval_ast_with_scope::<Dynamic>(&mut scope, control.script_ast()?)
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
    let deltas = crate::models::json::value(&deltas_dyn, program.limits.max_frame_bytes)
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
    crate::models::json::check_dynamic_budget_reserving(&new_state, active_cap, retained_nodes)
        .map_err(|error| map_json_error(&error, "output"))?;
    Ok((
        RhaiStreamState {
            active: new_state,
            retained,
            active_cap,
            retained_nodes,
            retained_memory_bytes,
        },
        crate::models::execution::Evaluation {
            value: serde_json::json!({"deltas": deltas, "finished": finished}),
            spent: spent.load(Ordering::Relaxed),
        },
    ))
}

pub(super) fn finish_stream(
    program: &Protocol,
    control: &Control,
    state: RhaiStreamState,
    spent: u64,
    cap: usize,
    cancel: CancellationToken,
) -> Result<crate::models::execution::Evaluation, Error> {
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    if spent > program.limits.max_operations || cap == 0 || cap > 32 * 1024 * 1024 {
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
    crate::models::json::check_dynamic_budget(&state, program.limits.max_state_bytes)
        .map_err(|error| map_json_error(&error, "output"))?;
    let resident = rhai_guard::resident_dynamic_bytes(&state)
        .map_err(|error| map_eval_error(&error, "finish", MAX_EVAL_MEMORY_BYTES))?;
    let budget = memory_for_input(&program.limits, resident);
    let mut args = rhai::Map::new();
    args.insert("phase".into(), Dynamic::from("finish"));
    args.insert("state".into(), state);
    let spent = Arc::new(AtomicU64::new(spent));
    let engine = engine_with_resident(&program.limits, spent.clone(), cancel, 0, budget);
    let mut scope = rhai::Scope::new();
    scope.push_dynamic("args", Dynamic::from_map(args));
    let output = engine
        .eval_ast_with_scope::<Dynamic>(&mut scope, control.script_ast()?)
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

#[cfg(test)]
impl Protocol {
    fn pure(&self, input: Value) -> Result<Value, Error> {
        let ast = compile(self)?;
        let input_bytes = count_encoded_size(&input, self.limits.max_input_bytes)?;
        let budget = memory_for_input(&self.limits, input_bytes);
        let engine = engine_with_resident(
            &self.limits,
            Arc::default(),
            CancellationToken::new(),
            0,
            budget,
        );
        evaluate(&engine, &ast, input, self.limits.max_input_bytes, budget)
    }
}

#[cfg(test)]
mod tests;
