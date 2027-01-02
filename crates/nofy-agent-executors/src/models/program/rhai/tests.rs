use super::super::{Compiled, Limits, Protocol};
use super::*;
use crate::models::execution::{Session, Trusted};
use nofy_agent_runtime::bounded_json::MAX_MODEL_PROTOCOL_EVAL_MEMORY_BYTES;
use serde_json::json;

fn pure_eval(protocol: &Protocol, input: Value) -> Result<Value, Error> {
    protocol.pure(input)
}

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
        let first = compile(&high).unwrap();
        assert!(Rc::ptr_eq(&first, &compile(&high).unwrap()));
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
    let first = compile(&protocol).unwrap();
    protocol.limits.max_state_bytes = 2 * MAX_SINGLE_STRING_BYTES;
    protocol.limits.step_timeout_ms = 1000;
    protocol.limits.max_step_operations = 1000;
    protocol.limits.max_operations = 1000;
    let second = compile(&protocol).unwrap();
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
    assert!(compile(&protocol).is_err());
    let compiled = Compiled::new(Arc::new(protocol.clone())).unwrap();
    assert!(matches!(compiled.control, Control::Native));
    assert!(compiled.control.script_ast().is_err());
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
    assert_eq!(memory_for_input(&new.limits, 128), MAX_EVAL_MEMORY_BYTES);
    assert_eq!(
        memory_for_input(&new.limits, usize::MAX),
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
            pure_eval(&protocol, serde_json::json!({})).is_err(),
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
    let first = compile(&cached).unwrap();
    let second = compile(&cached).unwrap();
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
        pure_eval(
            &protocol,
            serde_json::json!({"phase":"history","messages":[]})
        )
        .is_err()
    );
    let rejected = Protocol {
        source: "false".into(),
        ..protocol
    };
    assert_eq!(
        pure_eval(
            &rejected,
            serde_json::json!({"phase":"history","messages":[]})
        )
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
    let err = pure_eval(&timeout_protocol, serde_json::json!({"phase": "request"})).unwrap_err();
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
        let err = pure_eval(&protocol, serde_json::json!({"phase": "event"})).unwrap_err();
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
