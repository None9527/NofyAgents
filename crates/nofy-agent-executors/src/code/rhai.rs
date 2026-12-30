use nofy_agent_runtime::rhai_guard::{
    self, MAX_EVAL_MEMORY_BYTES, MAX_SINGLE_STRING_BYTES, MemoryGuard,
};
use nofy_tool::runtime::ToolError;
use rhai::{Dynamic, Engine, EvalAltResult, OptimizationLevel, Position};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    rc::Rc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

const MIN_STRING_LIMIT: usize = 1024 * 1024;
const MAX_STRING_LIMIT: usize = MAX_SINGLE_STRING_BYTES;
const MAX_ARRAY_SIZE: usize = 4096;
const MAX_MAP_SIZE: usize = 4096;

use rhai_guard::ast_cache::AstCache;

thread_local! {
    static AST_CACHE: AstCache<([u8; 32], u64, usize)> = const { AstCache::new() };
}

#[derive(Clone)]
enum Terminal {
    Complete(Value),
    OutputLimit,
    Cancelled,
    Timeout,
    MemoryLimit,
}

enum JsonError {
    ByteLimit,
    Invalid,
}

fn json_limits(max_bytes: usize) -> rhai_guard::json::Conversion {
    rhai_guard::json::Conversion {
        max_nodes: 65_536,
        max_bytes,
        require_lossless_float: false,
    }
}

fn json_error(error: rhai_guard::json::ConversionError) -> JsonError {
    use rhai_guard::json::ConversionError;
    match error {
        ConversionError::NodeLimit | ConversionError::ByteLimit => JsonError::ByteLimit,
        _ => JsonError::Invalid,
    }
}

fn json_to_dynamic(value: &Value, max_bytes: usize) -> Result<Dynamic, JsonError> {
    rhai_guard::json::dynamic(value, json_limits(max_bytes)).map_err(json_error)
}

fn dynamic_to_json(value: &Dynamic, max_bytes: usize) -> Result<Value, JsonError> {
    rhai_guard::json::value(value, json_limits(max_bytes)).map_err(json_error)
}

fn engine(
    operations: u64,
    timeout_ms: u64,
    max_string_bytes: usize,
    max_output_bytes: usize,
    cancel: CancellationToken,
) -> Engine {
    // Raw engine + shared pure core whitelist (excludes sleep & ambient wall clock).
    let mut engine = Engine::new_raw();
    rhai_guard::register_pure_core(&mut engine);
    engine
        .set_optimization_level(OptimizationLevel::None)
        .set_max_operations(operations)
        .set_max_call_levels(16)
        .set_max_expr_depths(64, 32)
        .set_max_variables(128)
        .set_max_functions(128)
        .set_max_modules(0);
    let guard = MemoryGuard::new(MAX_EVAL_MEMORY_BYTES);
    rhai_guard::install(
        &mut engine,
        max_string_bytes,
        MAX_ARRAY_SIZE,
        MAX_MAP_SIZE,
        guard.clone(),
    );
    engine.set_module_resolver(rhai::module_resolvers::DummyModuleResolver::new());
    engine.disable_symbol("eval");
    // Explicit refusal keeps direct and Fn("timestamp") calls diagnostic without
    // exposing BasicTimePackage.
    engine.register_fn("timestamp", || -> Result<Dynamic, Box<EvalAltResult>> {
        Err(Box::new(EvalAltResult::ErrorRuntime(
            "wall clock unavailable in pure JSON methods".into(),
            Position::NONE,
        )))
    });
    engine.on_print(|_| {});
    engine.on_debug(|_, _, _| {});
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    engine.on_progress(move |_| {
        if cancel.is_cancelled() {
            Some(Dynamic::from(Terminal::Cancelled))
        } else if guard.is_exceeded() {
            Some(Dynamic::from(Terminal::MemoryLimit))
        } else if Instant::now() >= deadline {
            Some(Dynamic::from(Terminal::Timeout))
        } else {
            None
        }
    });
    engine.register_fn(
        "complete",
        move |value: Dynamic| -> Result<(), Box<EvalAltResult>> {
            let terminal = match dynamic_to_json(&value, max_output_bytes) {
                Ok(value) => Terminal::Complete(value),
                Err(JsonError::ByteLimit) => Terminal::OutputLimit,
                Err(JsonError::Invalid) => return Err("script method must return JSON".into()),
            };
            Err(Box::new(EvalAltResult::ErrorTerminated(
                Dynamic::from(terminal),
                Position::NONE,
            )))
        },
    );
    engine
}

fn compile_cached(source: &str, operations: u64, engine: &Engine) -> Result<Rc<rhai::AST>, String> {
    let digest: [u8; 32] = Sha256::digest(source.as_bytes()).into();
    // Preserve the operation identity and include the effective parser ceiling.
    let key = (digest, operations, engine.max_string_size());
    AST_CACHE.with(|cache| {
        cache.get_or_compile(key, || {
            engine
                .compile(source)
                .map_err(|e| format!("invalid Rhai method source: {e}"))
        })
    })
}

pub(super) fn validate(source: &str, operations: u64) -> Result<(), String> {
    let engine = engine(
        operations,
        60_000,
        MIN_STRING_LIMIT,
        MIN_STRING_LIMIT,
        CancellationToken::new(),
    );
    compile_cached(source, operations, &engine).map(|_| ())
}

pub(super) fn run(
    source: &str,
    input: Value,
    operations: u64,
    timeout_ms: u64,
    max_input_bytes: usize,
    max_output_bytes: usize,
    cancel: CancellationToken,
) -> Result<Value, ToolError> {
    if cancel.is_cancelled() {
        return Err(crate::tool_error("cancelled", "script method cancelled"));
    }
    let max_string_bytes = max_input_bytes
        .max(max_output_bytes)
        .clamp(MIN_STRING_LIMIT, MAX_STRING_LIMIT);
    let engine = engine(
        operations,
        timeout_ms,
        max_string_bytes,
        max_output_bytes,
        cancel,
    );
    let ast = compile_cached(source, operations, &engine)
        .map_err(|message| crate::tool_error("script_error", message))?;
    let mut scope = rhai::Scope::new();
    let input = json_to_dynamic(&input, max_input_bytes).map_err(|error| match error {
        JsonError::ByteLimit => crate::tool_error("input_limit", "script input exceeds byte limit"),
        JsonError::Invalid => {
            crate::tool_error("invalid_arguments", "script arguments cannot be converted")
        }
    })?;
    scope.push_dynamic("args", input);
    match engine.eval_ast_with_scope::<Dynamic>(&mut scope, &ast) {
        Ok(value) => dynamic_to_json(&value, max_output_bytes).map_err(|error| match error {
            JsonError::ByteLimit => {
                crate::tool_error("output_limit", "script result exceeds byte limit")
            }
            JsonError::Invalid => {
                crate::tool_error("invalid_output", "script method must return JSON")
            }
        }),
        Err(error) => {
            let mut root = &*error;
            while let EvalAltResult::ErrorInFunctionCall(_, _, inner, _)
            | EvalAltResult::ErrorInModule(_, inner, _) = root
            {
                root = inner;
            }
            if let EvalAltResult::ErrorTerminated(value, _) = root
                && let Some(terminal) = value.clone().try_cast::<Terminal>()
            {
                return match terminal {
                    Terminal::Complete(value) => Ok(value),
                    Terminal::OutputLimit => Err(crate::tool_error(
                        "output_limit",
                        "script result exceeds byte limit",
                    )),
                    Terminal::Cancelled => {
                        Err(crate::tool_error("cancelled", "script method cancelled"))
                    }
                    Terminal::Timeout => {
                        Err(crate::tool_error("timeout", "script method timed out"))
                    }
                    Terminal::MemoryLimit => Err(crate::tool_error(
                        "memory_limit",
                        "script method exceeded 16 MiB memory limit",
                    )),
                };
            }
            let code = if matches!(root, EvalAltResult::ErrorTooManyOperations(_)) {
                "operation_limit"
            } else if matches!(root, EvalAltResult::ErrorDataTooLarge(..)) {
                "memory_limit"
            } else {
                "script_error"
            };
            Err(crate::tool_error(
                code,
                format!("Rhai method failed: {error}"),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhai_guard::ast_cache::AST_CACHE_CAPACITY;

    #[test]
    fn ast_cache_reuses_compiled_ast_and_respects_bound() {
        let eng = engine(
            10_000,
            5_000,
            MIN_STRING_LIMIT,
            MIN_STRING_LIMIT,
            CancellationToken::new(),
        );
        let first = compile_cached("#{v: args.n + 1}", 10_000, &eng).unwrap();
        let second = compile_cached("#{v: args.n + 1}", 10_000, &eng).unwrap();
        assert!(Rc::ptr_eq(&first, &second));

        for index in 0..(AST_CACHE_CAPACITY + 16) {
            let src = format!("let x = {index}; x");
            let _ = compile_cached(&src, 10_000, &eng).unwrap();
        }
        AST_CACHE.with(|cache| {
            assert!(cache.entry_count() <= AST_CACHE_CAPACITY);
        });
    }

    #[test]
    fn tool_cache_preserves_effective_compile_identity() {
        let source = "0 // tool-compile-identity";
        let low = engine(
            10_000,
            5_000,
            MIN_STRING_LIMIT,
            MIN_STRING_LIMIT,
            CancellationToken::new(),
        );
        let high = engine(
            10_000,
            5_000,
            2 * MIN_STRING_LIMIT,
            MIN_STRING_LIMIT,
            CancellationToken::new(),
        );
        let low_ast = compile_cached(source, 10_000, &low).unwrap();
        let high_ast = compile_cached(source, 10_000, &high).unwrap();
        assert!(!Rc::ptr_eq(&low_ast, &high_ast));
        assert!(Rc::ptr_eq(
            &low_ast,
            &compile_cached(source, 10_000, &low).unwrap()
        ));
        assert!(Rc::ptr_eq(
            &high_ast,
            &compile_cached(source, 10_000, &high).unwrap()
        ));
    }

    #[test]
    fn sleep_is_absent_and_nested_container_bomb_is_blocked() {
        for expr in ["sleep(0)", "sleep(0.0)", "Fn(\"sleep\").call(0)"] {
            let err = run(
                expr,
                Value::Null,
                10_000,
                5_000,
                1024,
                1024,
                CancellationToken::new(),
            )
            .unwrap_err();
            assert_eq!(err.details.as_ref().unwrap()["code"], "script_error");
        }
        let bomb = "let a = [1, 2, 3, 4]; for i in 0..20 { a = [a, a]; } a";
        assert!(
            run(
                bomb,
                Value::Null,
                100_000,
                5_000,
                1024,
                1024 * 1024,
                CancellationToken::new(),
            )
            .is_err()
        );
    }

    #[test]
    fn infinite_loop_hits_wall_clock_timeout_even_inside_try_catch() {
        let start = Instant::now();
        let err = run(
            "try { loop {} } catch (e) { 42 }",
            Value::Null,
            10_000_000,
            25,
            1024,
            1024,
            CancellationToken::new(),
        )
        .unwrap_err();
        assert_eq!(err.details.as_ref().unwrap()["code"], "timeout");
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn compound_memory_amplification_attacks_are_blocked_within_16_mib() {
        let mut multi_var = "let seed = \"x\"; for n in 0..21 { seed += seed; }\n".to_string();
        for n in 0..24 {
            multi_var.push_str(&format!("let v{n} = seed + \"{n}\";\n"));
        }
        multi_var.push_str("true");

        let cases = [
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
                "pad_utf8_bomb",
                "let s = \"a\"; s.pad(2_000_000, \"😀\"); true",
            ),
            (
                "array_pad_overflow",
                "let a = [1, 2]; a.pad(9_000_000_000, [1, 2]); true",
            ),
            (
                "split_chars_bomb",
                "let s = \"a\"; for i in 0..16 { s += s; } s.to_chars()",
            ),
            (
                "recursive_frames",
                "fn boom(n) { let s = \"x\"; for i in 0..21 { s += s; } if n > 0 { boom(n - 1); } s.len() } boom(12)",
            ),
            (
                "uncatchable_try_memory",
                "try { let s = \"x\"; for i in 0..16 { s += s; } let m = #{}; for i in 0..512 { m[s + i] = 1; } } catch (e) { 42 }",
            ),
            (
                "chars_stream_pad_bypass",
                "let s = \"x\"; for i in 0..20 { s += s; } let a = []; a.pad(4096, s.chars()); a",
            ),
            (
                "replace_char_char_4x",
                "let s = \"a\"; for i in 0..20 { s += s; } s.replace('a', '😀'); s",
            ),
            (
                "to_upper_3x_expansion",
                "let s = \"ΐ\"; for i in 0..19 { s += s; } s.to_upper()",
            ),
            (
                "to_debug_6x_expansion",
                "let s = \"\\x7f\"; for i in 0..19 { s += s; } s.to_debug()",
            ),
            (
                "arg_stack_temporaries",
                "fn big() { let s = \"x\"; for i in 0..20 { s += s; } s } fn sink(a,b,c,d,e,f,g,h,i,j,k,l,m,n,o,p,q) { 1 } sink(big(),big(),big(),big(),big(),big(),big(),big(),big(),big(),big(),big(),big(),big(),big(),big(),big())",
            ),
        ];

        for (label, source) in cases {
            let err = run(
                source,
                Value::Null,
                10_000_000,
                5_000,
                1024 * 1024,
                1024 * 1024,
                CancellationToken::new(),
            )
            .unwrap_err();
            assert_eq!(
                err.details.as_ref().unwrap()["code"],
                "memory_limit",
                "{label}: {err}"
            );
        }
    }
}
