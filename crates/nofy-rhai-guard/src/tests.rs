use super::*;
use rhai::{Array, Dynamic, Engine, EvalAltResult, Map, OptimizationLevel};
use std::sync::Arc;

fn guarded_engine() -> (Engine, Arc<MemoryGuard>) {
    let mut engine = Engine::new_raw();
    register_pure_core(&mut engine);
    engine
        .set_optimization_level(OptimizationLevel::None)
        .set_max_operations(5_000_000)
        .set_max_call_levels(MAX_CALL_LEVELS)
        .set_max_expr_depths(64, 32)
        .set_max_variables(256)
        .set_max_functions(128)
        .set_max_modules(0);
    let guard = MemoryGuard::new(MAX_EVAL_MEMORY_BYTES);
    install(
        &mut engine,
        MAX_SINGLE_STRING_BYTES,
        4096,
        4096,
        guard.clone(),
    );
    let progress_guard = guard.clone();
    engine.on_progress(move |_| {
        if progress_guard.is_exceeded() {
            Some(Dynamic::from("memory_limit"))
        } else {
            None
        }
    });
    (engine, guard)
}

fn assert_memory_blocked(label: &str, script: &str) {
    let (engine, guard) = guarded_engine();
    let err = engine.eval::<Dynamic>(script).unwrap_err();
    let is_mem = guard.is_exceeded()
        || matches!(
            *err,
            EvalAltResult::ErrorDataTooLarge(..) | EvalAltResult::ErrorTerminated(..)
        );
    assert!(is_mem, "{label}: expected memory limit, got: {err}");
}

#[test]
fn chars_stream_bypass_pocs_are_shadowed_and_blocked() {
    // Legitimate bounded `.chars()` and `.chars` property still iterate cleanly.
    let (engine, _) = guarded_engine();
    let out: String = engine
        .eval(r#"let out = ""; for ch in "abc".chars() { out += ch; } out"#)
        .unwrap();
    assert_eq!(out, "abc");
    let prop: Array = engine.eval(r#""xy".chars"#).unwrap();
    assert_eq!(prop.len(), 2);
    let sliced: Array = engine.eval(r#""abcdef".chars(1..4)"#).unwrap();
    assert_eq!(sliced.len(), 3);

    // PoC 1: `a.pad(4096, s.chars())` on a 1 MiB string.
    assert_memory_blocked(
        "chars_stream_pad",
        r#"let s = "x"; for i in 0..20 { s += s; } let a = []; a.pad(4096, s.chars()); a"#,
    );
    // PoC 2: `for i in 0..4000 { a.push(s.chars()); }`.
    assert_memory_blocked(
        "chars_stream_push_loop",
        r#"let s = "x"; for i in 0..20 { s += s; } let a = []; for i in 0..4000 { a.push(s.chars()); } a"#,
    );
    // PoC 3: property getter `s.chars` on >4096-char string.
    assert_memory_blocked(
        "chars_property_getter",
        r#"let s = "x"; for i in 0..14 { s += s; } s.chars"#,
    );
}

#[test]
fn chained_frames_arg_stack_and_write_locked_shared_cannot_bypass_16_mib() {
    // PoC 2(a): chained frames `let a = big(); f2()` never reading `a` via `on_var`.
    let mut frames =
        String::from("fn big() { let s = \"x\"; for i in 0..21 { s += s; } s }\nfn f0() { 1 }\n");
    for i in 1..=12 {
        frames.push_str(&format!("fn f{i}() {{ let a = big(); f{}() }}\n", i - 1));
    }
    frames.push_str("f12()");
    assert_memory_blocked("chained_unreferenced_frames", &frames);

    // PoC 2(b): argument-stack temporaries `sink(big(), big(), ...)` never entering Scope.
    assert_memory_blocked(
        "arg_stack_temporaries",
        r#"
        fn big() { let s = "x"; for i in 0..21 { s += s; } s }
        fn sink(a, b, c, d, e, f, g, h, i) { 1 }
        sink(big(), big(), big(), big(), big(), big(), big(), big(), big())
        "#,
    );

    // PoC 2(b2): large Map with huge SmartString keys passed repeatedly by value.
    assert_memory_blocked(
        "large_map_clone_args",
        r#"
        let k = "x"; for i in 0..16 { k += k; }
        let m = #{};
        for i in 0..120 { m[k + i] = 1; }
        fn sink(a, b, c, d) { 1 }
        sink(m, m, m, m)
        "#,
    );

    // PoC 2(c): write-locked Shared closure variable during `for_each` fails closed.
    assert_memory_blocked(
        "write_locked_shared_closure_capture",
        r#"
        let a = [1, 2, 3, 4, 5, 6, 7, 8];
        a.for_each(|x| {
            if false { let _unused = a; }
            let t = x;
            let u = t;
            let v = u;
            let w = v;
        });
        a
        "#,
    );
    // PoC 2(c2): in-place element mutation inside `for_each` hits cumulative 16 MiB cap.
    assert_memory_blocked(
        "write_locked_shared_inplace_alloc",
        r#"
        fn big() { let s = "x"; for i in 0..21 { s += s; } s }
        let a = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
        a.for_each(|| { this = big(); });
        a
        "#,
    );

    // Normal closure capturing an accumulator (NOT the receiver of `for_each`) still works!
    let (engine, _) = guarded_engine();
    let sum: i64 = engine
        .eval(
            r#"
            let total = 0;
            let items = [1, 2, 3, 4];
            items.for_each(|| { total += this; });
            total
            "#,
        )
        .unwrap();
    assert_eq!(sum, 10);
}

#[test]
fn stdlib_amplifiers_replace_char_case_format_json_keys_and_pad_are_bounded() {
    // 6(a): `replace(char, char)` 4x UTF-8 expansion (`'a'` -> `'😀'`).
    assert_memory_blocked(
        "replace_char_char_4x",
        r#"let s = "a"; for i in 0..21 { s += s; } s.replace('a', '😀'); s"#,
    );

    // 6(b): `to_debug` on 4 MiB `'\x7f'` string (6x escape expansion -> 24 MiB).
    assert_memory_blocked(
        "string_to_debug_6x",
        "let s = \"\\x7f\"; for i in 0..20 { s += s; } s.to_debug()",
    );

    // 6(b): `map.to_json()` / `map.to_debug()` / `map.keys()` on large keys.
    assert_memory_blocked(
        "map_to_json_large_keys",
        "let k = \"\\x7f\"; for i in 0..15 { k += k; } let m = #{}; for i in 0..100 { m[k + i] = 1; } m.to_json()",
    );
    assert_memory_blocked(
        "map_keys_peak",
        "let k = \"x\"; for i in 0..16 { k += k; } let m = #{}; for i in 0..160 { m[k + i] = 1; } m.keys()",
    );

    // 6(c): `to_upper` / `make_upper` 3x Unicode expansion (`'ΐ'` 2B -> 6B).
    assert_memory_blocked(
        "to_upper_3x_expansion",
        r#"let s = "ΐ"; for i in 0..20 { s += s; } s.to_upper()"#,
    );
    assert_memory_blocked(
        "make_upper_3x_expansion",
        r#"let s = "ΐ"; for i in 0..20 { s += s; } s.make_upper(); s"#,
    );

    // 6(d): `array.pad` respects cumulative budget alongside existing variables.
    assert_memory_blocked(
        "array_pad_compound_budget",
        r#"
        let s = "x"; for i in 0..21 { s += s; }
        let t = s + "1";
        let u = s + "2";
        let v = s + "3";
        let a = [];
        a.pad(4096, s);
        a
        "#,
    );
}

#[test]
fn recovered_objects_share_remaining_invocation_allocation_budget() {
    let one = r#"{"payload":"some data"}"#;
    let probe = MemoryGuard::new(4096);
    parse_bounded_json(one, 4096, MAX_JSON_NODES, Some(&probe)).unwrap();
    let cost = 4096 - probe.remaining_alloc();
    let pair = format!("{one}{one}");
    let shared = MemoryGuard::new(cost * 2 - 1);
    assert!(!shared.is_exceeded());
    let result = parse_bounded_json_objects(&pair, 4096, MAX_JSON_NODES, 2, Some(&shared));
    assert!(result.is_empty());
    assert!(shared.is_exceeded());
    let sufficient = MemoryGuard::new(cost * 2);
    assert_eq!(
        parse_bounded_json_objects(&pair, 4096, MAX_JSON_NODES, 2, Some(&sufficient)).len(),
        2
    );
    assert_eq!(sufficient.remaining_alloc(), 0);
    assert!(!sufficient.is_exceeded());
}

#[test]
fn bounded_json_parser_stops_before_unbounded_dom_allocation() {
    // 200,000-element `[0,0,...]` JSON array is only ~400 KiB of text but would allocate
    // 200,000 Value nodes (~4.8 MiB+); bounded parser stops at MAX_JSON_NODES = 65,536.
    let mut payload = String::with_capacity(450_000);
    payload.push('[');
    for i in 0..200_000 {
        if i > 0 {
            payload.push(',');
        }
        payload.push('0');
    }
    payload.push(']');
    let guard = MemoryGuard::new(MAX_EVAL_MEMORY_BYTES);
    let err =
        parse_bounded_json(&payload, 16 * 1024 * 1024, MAX_JSON_NODES, Some(&guard)).unwrap_err();
    assert!(err.is_limit, "{err:?}");
    assert!(guard.is_exceeded());

    // Deep nesting (> 64) stops mid-stream.
    let nested = format!("{}{}", "[".repeat(100), "]".repeat(100));
    let err = parse_bounded_json(&nested, 1024 * 1024, MAX_JSON_NODES, None).unwrap_err();
    assert!(err.is_limit, "{err:?}");

    // Valid JSON parses losslessly.
    let ok = parse_bounded_json(r#"{"a":[1,true,"hi",null]}"#, 1024, 1024, None).unwrap();
    assert_eq!(ok["a"][2], "hi");
}

#[test]
fn interpolated_string_bypass_pocs_are_charged_and_blocked() {
    // Round-2 PoC 1(a): recursive arg-stack temporaries built with `${s}${s}`.
    assert_memory_blocked(
        "interpolated_string_arg_stack_recursion",
        r#"
        fn big() { let s = "x"; for i in 0..22 { s = `${s}${s}`; } s }
        fn sink(a, b, c, d, e, f, g, h, i) { 1 }
        fn r(n) {
            if n == 0 { 0 }
            else { sink(big(), big(), big(), big(), big(), big(), big(), big(), r(n - 1)) }
        }
        r(20)
        "#,
    );

    // Round-2 PoC 1(b): chained frames `let a = big(); f2()` using `${s}${s}`.
    let mut frames = String::from(
        "fn big() { let s = \"x\"; for i in 0..22 { s = `${s}${s}`; } s }\nfn f0() { 1 }\n",
    );
    for i in 1..=12 {
        frames.push_str(&format!("fn f{i}() {{ let a = big(); f{}() }}\n", i - 1));
    }
    frames.push_str("f12()");
    assert_memory_blocked("interpolated_string_chained_frames", &frames);
}

#[test]
fn large_legitimate_array_index_loop_does_not_false_positive_and_map_keys_stay_bounded() {
    let mut engine = Engine::new_raw();
    register_pure_core(&mut engine);
    engine
        .set_optimization_level(OptimizationLevel::None)
        .set_max_operations(5_000_000)
        .set_max_call_levels(MAX_CALL_LEVELS)
        .set_max_expr_depths(64, 32)
        .set_max_variables(256)
        .set_max_functions(128)
        .set_max_modules(0);
    let guard = MemoryGuard::new(MAX_EVAL_MEMORY_BYTES);
    install(
        &mut engine,
        MAX_SINGLE_STRING_BYTES,
        16_384,
        4096,
        guard.clone(),
    );
    let progress_guard = guard.clone();
    engine.on_progress(move |_| {
        if progress_guard.is_exceeded() {
            Some(Dynamic::from("memory_limit"))
        } else {
            None
        }
    });

    let items: Array = (0..5000_i64).map(Dynamic::from_int).collect();
    let mut args = Map::new();
    args.insert("items".into(), Dynamic::from_array(items));
    let mut scope = rhai::Scope::new();
    scope.push_dynamic("args", Dynamic::from_map(args));

    let sum: i64 = engine
        .eval_with_scope(
            &mut scope,
            "let total = 0; for i in 0..500 { total += args.items[i]; } total",
        )
        .unwrap();
    assert_eq!(sum, (0..500_i64).sum::<i64>());

    // Single Map exceeding `max_string_bytes` (4 MiB) of keys is rejected cleanly.
    assert_memory_blocked(
        "single_map_key_cap",
        r#"
        let k = "x"; for i in 0..16 { k += k; }
        let m = #{};
        for i in 0..80 { m[k + i] = 1; }
        m
        "#,
    );
}
