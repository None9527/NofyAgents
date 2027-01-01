use super::{Program, invalid};
use nofy_agent_runtime::{Error, RunContext};
use nofy_rhai_guard::{
    self as rhai_guard, MAX_CALL_LEVELS, MAX_EVAL_MEMORY_BYTES, MAX_JSON_NODES, MemoryGuard,
};
use rhai::{Dynamic, Engine, EvalAltResult, OptimizationLevel};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    rc::Rc,
    time::{Duration, Instant},
};

const MAX_ARRAY_SIZE: usize = 4096;
const MAX_MAP_SIZE: usize = 4096;

#[derive(Clone, Copy)]
enum Terminal {
    Cancelled,
    Timeout,
    MemoryLimit,
}

use rhai_guard::ast_cache::AstCache;

thread_local! {
    static AST_CACHE: AstCache<([u8; 32], u64, usize)> = const { AstCache::new() };
}

fn engine(program: &Program, context: &RunContext) -> Engine {
    // Raw engine + shared pure core whitelist (excludes sleep & ambient wall clock).
    let mut engine = Engine::new_raw();
    rhai_guard::register_pure_core(&mut engine);
    engine
        .set_optimization_level(OptimizationLevel::None)
        .set_max_operations(program.limits.max_operations)
        .set_max_call_levels(MAX_CALL_LEVELS)
        .set_max_expr_depths(64, 32)
        .set_max_variables(256)
        .set_max_functions(128)
        .set_max_modules(0);
    let guard = MemoryGuard::new(MAX_EVAL_MEMORY_BYTES);
    rhai_guard::install(
        &mut engine,
        program
            .limits
            .max_input_bytes
            .max(program.limits.max_output_bytes),
        MAX_ARRAY_SIZE,
        MAX_MAP_SIZE,
        guard.clone(),
    );
    engine.set_module_resolver(rhai::module_resolvers::DummyModuleResolver::new());
    engine.disable_symbol("eval");
    engine.on_print(|_| {});
    engine.on_debug(|_, _, _| {});
    let cancel = context.cancel.clone();
    let deadline = Instant::now() + Duration::from_millis(program.limits.timeout_ms);
    let progress_guard = guard.clone();
    engine.on_progress(move |_| {
        if cancel.is_cancelled() {
            Some(Dynamic::from(Terminal::Cancelled))
        } else if progress_guard.is_exceeded() {
            Some(Dynamic::from(Terminal::MemoryLimit))
        } else if Instant::now() >= deadline {
            Some(Dynamic::from(Terminal::Timeout))
        } else {
            None
        }
    });
    let parse_limit = program.limits.max_input_bytes;
    let parse_guard = guard.clone();
    engine.register_fn(
        "json_parse",
        move |text: &str| -> Result<Dynamic, Box<rhai::EvalAltResult>> {
            let value = rhai_guard::parse_bounded_json(
                text,
                parse_limit,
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
            super::json::dynamic(&value, parse_limit)
        },
    );
    let json_limit = program.limits.max_input_bytes;
    let string_guard = guard.clone();
    engine.register_fn(
        "json_string",
        move |value: Dynamic| -> Result<String, Box<rhai::EvalAltResult>> {
            let out = serde_json::to_string(&super::json::value(&value, json_limit)?)
                .map_err(|_| "invalid JSON value")?;
            string_guard.charge_alloc(out.len())?;
            Ok(out)
        },
    );
    engine.register_fn(
        "glob_matches",
        |pattern: &str, text: &str| -> Result<bool, Box<rhai::EvalAltResult>> {
            if pattern.len() > 1024 || text.len() > 16384 {
                return Err("glob input limit".into());
            }
            let matcher = globset::GlobBuilder::new(pattern)
                .literal_separator(true)
                .build()
                .map_err(|_| "invalid glob")?
                .compile_matcher();
            Ok(matcher.is_match(text))
        },
    );
    engine.register_fn("relative_path", |base: &str, value: &str| -> Dynamic {
        relative_path(base, value).map_or(Dynamic::UNIT, Dynamic::from)
    });
    engine
}

fn compile_cached(program: &Program, engine: &Engine) -> Result<Rc<rhai::AST>, Error> {
    let digest: [u8; 32] = Sha256::digest(program.source.as_bytes()).into();
    // Rhai's tokenizer enforces this cap at compile time, not just during evaluation.
    let key = (
        digest,
        program.limits.max_operations,
        engine.max_string_size(),
    );
    AST_CACHE.with(|cache| {
        cache.get_or_compile(key, || {
            engine
                .compile(&program.source)
                .map_err(|_| invalid("invalid scope source"))
        })
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PathRoot {
    Posix,
    WindowsDrive(u8),
}

struct LexicalPath {
    root: Option<PathRoot>,
    segments: Vec<String>,
}

fn split_windows_drive(s: &str) -> Option<(u8, &str)> {
    let [drive, b':', ..] = s.as_bytes() else {
        return None;
    };
    if !drive.is_ascii_alphabetic() {
        return None;
    }
    Some((drive.to_ascii_uppercase(), s.get(2..)?))
}

fn parse_lexical_path(raw: &str) -> Option<LexicalPath> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return None;
    }
    // Reject Windows UNC/device paths except standard verbatim drive paths (`\\?\C:\...`).
    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\") {
        if split_windows_drive(rest).is_some() {
            rest
        } else {
            return None;
        }
    } else if raw.starts_with(r"\\") || raw.starts_with("//") {
        return None;
    } else {
        raw
    };

    let (root, rest) = if let Some((drive, after)) = split_windows_drive(stripped) {
        if let Some(tail) = after.strip_prefix('/').or_else(|| after.strip_prefix('\\')) {
            (Some(PathRoot::WindowsDrive(drive)), tail)
        } else {
            // Drive-relative paths like `C:foo` depend on per-drive ambient CWD.
            return None;
        }
    } else if let Some(tail) = stripped.strip_prefix('/') {
        // POSIX absolute path: disallow backslashes so Windows separators cannot
        // smuggle alternate interpretations on POSIX hosts.
        if stripped.contains('\\') {
            return None;
        }
        (Some(PathRoot::Posix), tail)
    } else {
        (None, stripped)
    };

    let split_sep = |c: char| match root {
        Some(PathRoot::Posix) => c == '/',
        Some(PathRoot::WindowsDrive(_)) | None => c == '/' || c == '\\',
    };

    let mut segments = Vec::new();
    for part in rest.split(split_sep) {
        match part {
            "" | "." => {}
            ".." => {
                segments.push("..".to_owned());
            }
            other => segments.push(other.to_owned()),
        }
    }
    Some(LexicalPath { root, segments })
}

fn collapse_segments(base: &[String], extra: &[String]) -> Option<Vec<String>> {
    let mut out = base.to_vec();
    for seg in extra {
        if seg == ".." {
            out.pop()?;
        } else {
            out.push(seg.clone());
        }
    }
    Some(out)
}

/// Lexical only. Actual filesystem confinement must also reject symlink escapes.
fn relative_path(base: &str, value: &str) -> Option<String> {
    if base.len() > 4096 || value.len() > 16384 {
        return None;
    }
    let parsed_base = parse_lexical_path(base)?;
    let base_root = parsed_base.root?;
    if base_root == PathRoot::Posix && value.contains('\\') {
        return None;
    }
    let base_segments = collapse_segments(&[], &parsed_base.segments)?;
    let parsed_value = parse_lexical_path(value)?;
    let resolved = match parsed_value.root {
        Some(value_root) => {
            if value_root != base_root {
                return None;
            }
            collapse_segments(&[], &parsed_value.segments)?
        }
        None => collapse_segments(&base_segments, &parsed_value.segments)?,
    };
    let (prefix, suffix) = resolved.split_at_checked(base_segments.len())?;
    let matches_prefix = match base_root {
        PathRoot::Posix => prefix == base_segments.as_slice(),
        PathRoot::WindowsDrive(_) => prefix
            .iter()
            .zip(&base_segments)
            .all(|(a, b)| a.eq_ignore_ascii_case(b)),
    };
    if !matches_prefix {
        return None;
    }
    Some(suffix.join("/"))
}
pub(super) fn validate(program: &Program) -> Result<(), Error> {
    let engine = engine(program, &RunContext::default());
    let ast = compile_cached(program, &engine)?;
    if !ast
        .iter_functions()
        .any(|function| function.name == "scope" && function.params.len() == 1)
    {
        return Err(invalid("scope program requires scope(input)"));
    }
    Ok(())
}
pub(super) fn evaluate(
    program: &Program,
    input: Value,
    context: &RunContext,
) -> Result<Value, Error> {
    if context.cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    let engine = engine(program, context);
    let ast = compile_cached(program, &engine)?;
    let input = super::json::dynamic(&input, program.limits.max_input_bytes)
        .map_err(|_| invalid("scope input is not representable JSON"))?;
    let result = engine.call_fn::<Dynamic>(&mut rhai::Scope::new(), &ast, "scope", (input,));
    if context.cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    let result = result.map_err(|error| {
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
                Terminal::Cancelled => Error::Cancelled,
                Terminal::Timeout => invalid("scope program timed out"),
                Terminal::MemoryLimit => invalid("scope program exceeded 16 MiB memory limit"),
            };
        }
        if matches!(root, EvalAltResult::ErrorDataTooLarge(..)) {
            return invalid("scope program exceeded 16 MiB memory limit");
        }
        invalid("scope program failed or exceeded its limits")
    })?;
    super::json::value(&result, program.limits.max_output_bytes)
        .map_err(|_| invalid("scope result is not bounded JSON"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scope_program::Limits;
    use rhai_guard::ast_cache::AST_CACHE_CAPACITY;

    fn sample_program(source: &str) -> Program {
        Program {
            source: source.into(),
            artifact_digest: "digest".into(),
            cwd: std::env::temp_dir(),
            parameters: Value::Null,
            limits: Limits::default(),
        }
    }

    #[test]
    fn ast_cache_reuses_compiled_program_and_stays_bounded() {
        let program = sample_program("fn scope(input) { #{kind: \"admit\", allowed: true} }");
        let eng = engine(&program, &RunContext::default());
        let first = compile_cached(&program, &eng).unwrap();
        let second = compile_cached(&program, &eng).unwrap();
        assert!(Rc::ptr_eq(&first, &second));

        for index in 0..(AST_CACHE_CAPACITY + 16) {
            let distinct = sample_program(&format!(
                "fn scope(input) {{ let n = {index}; #{{kind: \"admit\", allowed: n >= 0}} }}"
            ));
            let _ = compile_cached(&distinct, &eng).unwrap();
        }
        AST_CACHE.with(|cache| {
            assert!(cache.entry_count() <= AST_CACHE_CAPACITY);
        });
    }

    #[test]
    fn tokenizer_limit_is_part_of_scope_compile_identity() {
        let cwd = tempfile::tempdir().unwrap();
        for high_first in [true, false] {
            let source = format!(
                "fn scope(input) {{ let value = \"{}\"; #{{kind: \"admit\", allowed: true}} }} // scope-cache-{high_first}",
                "a".repeat(512)
            );
            let mut low = sample_program(&source);
            low.cwd = cwd.path().to_path_buf();
            low.limits.max_input_bytes = 256;
            low.limits.max_output_bytes = 64;
            let mut high = low.clone();
            high.limits.max_input_bytes = 1024;
            low.limits.validate().unwrap();
            high.limits.validate().unwrap();

            let context = RunContext::default();
            assert!(engine(&low, &context).compile(&source).is_err());
            if !high_first {
                assert!(low.validate().is_err(), "cold low must reject literal");
            }
            high.validate().unwrap();
            let eng = engine(&high, &context);
            let first = compile_cached(&high, &eng).unwrap();
            assert!(Rc::ptr_eq(&first, &compile_cached(&high, &eng).unwrap()));
            assert!(
                low.validate().is_err(),
                "warm high AST must not bypass low scope tokenizer limit"
            );
        }
    }

    #[test]
    fn nested_container_amplification_is_rejected_before_oom() {
        let bomb = sample_program(
            "fn scope(input) { let a = [1, 2, 3, 4]; for i in 0..20 { a = [a, a]; } #{kind: \"admit\", allowed: true, extra: a} }",
        );
        let result = evaluate(&bomb, serde_json::json!({}), &RunContext::default());
        assert!(result.is_err());
    }

    #[test]
    fn wall_clock_timeout_and_compound_16_mib_memory_cap_reject_hostile_scope_programs() {
        let mut looping = sample_program(
            "fn scope(input) { try { loop {} } catch (e) { #{kind: \"admit\", allowed: true} } }",
        );
        looping.limits.max_operations = 10_000_000;
        looping.limits.timeout_ms = 25;
        let started = Instant::now();
        let err = evaluate(&looping, serde_json::json!({}), &RunContext::default()).unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(2));

        let mut multi_var =
            String::from("fn scope(input) { let seed = \"x\"; for n in 0..20 { seed += seed; }\n");
        for n in 0..24 {
            multi_var.push_str(&format!("let v{n} = seed + \"{n}\";\n"));
        }
        multi_var.push_str("#{kind: \"admit\", allowed: true} }");

        for (label, source) in [
            ("multi_var", multi_var.as_str()),
            (
                "nested_array_x_string",
                "fn scope(input) { let s = \"x\"; for i in 0..16 { s += s; } let a = []; for i in 0..1024 { a.push(s + i); } #{kind: \"admit\", allowed: true} }",
            ),
            (
                "map_key_amplification",
                "fn scope(input) { let k = \"x\"; for i in 0..16 { k += k; } let m = #{}; for i in 0..512 { m[k + i] = 1; } #{kind: \"admit\", allowed: true} }",
            ),
            (
                "replace_bomb",
                "fn scope(input) { let a = \"a\"; for i in 0..15 { a += a; } let b = \"x\"; for i in 0..15 { b += b; } a.replace(\"a\", b); #{kind: \"admit\", allowed: true} }",
            ),
            (
                "chars_stream_pad",
                "fn scope(input) { let s = \"x\"; for i in 0..20 { s += s; } let a = []; a.pad(4096, s.chars()); #{kind: \"admit\", allowed: true} }",
            ),
            (
                "json_parse_dom_node_bomb",
                "fn scope(input) { let s = \"0,\"; for i in 0..17 { s += s; } json_parse(\"[\" + s + \"0]\"); #{kind: \"admit\", allowed: true} }",
            ),
            (
                "replace_char_char_4x",
                "fn scope(input) { let s = \"a\"; for i in 0..20 { s += s; } s.replace('a', '😀'); #{kind: \"admit\", allowed: true} }",
            ),
        ] {
            let mut program = sample_program(source);
            program.limits.max_operations = 10_000_000;
            program.limits.timeout_ms = 5_000;
            let err =
                evaluate(&program, serde_json::json!({}), &RunContext::default()).unwrap_err();
            assert!(err.to_string().contains("memory limit"), "{label}: {err}");
        }
    }

    #[test]
    fn relative_path_handles_posix_and_windows_roots_and_blocks_escapes() {
        // POSIX paths
        assert_eq!(
            relative_path("/workspace/repo", "src/lib.rs").as_deref(),
            Some("src/lib.rs")
        );
        assert_eq!(
            relative_path("/workspace/repo", "/workspace/repo/src/../Cargo.toml").as_deref(),
            Some("Cargo.toml")
        );
        assert!(relative_path("/workspace/repo", "../secret").is_none());
        assert!(relative_path("/workspace/repo", r"src\lib.rs").is_none());

        // Windows drive and verbatim paths (work identically on any host OS)
        assert_eq!(
            relative_path(r"C:\Users\dev\repo", r"src\lib.rs").as_deref(),
            Some("src/lib.rs")
        );
        assert_eq!(
            relative_path(r"\\?\C:\Users\dev\repo", r"c:\users\dev\repo\a\..\b\mod.rs").as_deref(),
            Some("b/mod.rs")
        );
        assert!(relative_path(r"C:\Users\dev\repo", r"D:\Users\dev\repo\file.rs").is_none());
        assert!(relative_path(r"C:\Users\dev\repo", r"..\other\file.rs").is_none());
        assert!(relative_path(r"C:\Users\dev\repo", r"C:relative.rs").is_none());
        assert!(relative_path(r"\\server\share\repo", "a.rs").is_none());
    }
}
