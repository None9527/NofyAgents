//! Native versioned Chat Completions data-plane reducer. Pure, no transport.
//! Retains the original control-program state; only changed nodes are metered.
use crate::models::failure;
use nofy_agent_runtime::{
    bounded_json::{MAX_JSON_NODES, parse_bounded_json},
    model::ModelFailure,
};
use serde_json::{Value, json};

use super::value::*;
pub(crate) struct ChatStream {
    state: Value,
    meter: Meter,
    native_control: bool,
}
impl ChatStream {
    pub(crate) fn new(state: Value, cap: usize) -> Result<Self> {
        let meter = Meter::new(&state, cap)?;
        Ok(Self {
            state,
            meter,
            native_control: false,
        })
    }
    pub(crate) fn with_native_control(mut self, enabled: bool) -> Self {
        self.native_control = enabled;
        self
    }
    pub(crate) fn into_state(self) -> Value {
        self.state
    }
    pub(crate) fn push(&mut self, frame: &Value, frame_cap: usize) -> Result<Value> {
        let frame_data = text(field(frame, "data"))?;
        if frame_data == "[DONE]" {
            if !self.native_control && field(&self.state, "seen").as_bool() != Some(true) {
                return Err(reject(
                    "empty_response",
                    "Chat Completions stream has no assistant response",
                ));
            }
            return Ok(json!({"deltas":[],"finished":true}));
        }
        let data =
            parse_bounded_json(frame_data, frame_cap, MAX_JSON_NODES, None).map_err(|e| {
                if e.is_limit {
                    failure("json_byte_limit")
                } else {
                    failure("event_json")
                }
            })?;
        let err = field(&data, "error");
        if !err.is_null() {
            let code = err
                .get("code")
                .filter(|v| !v.is_null())
                .or_else(|| err.get("type").filter(|v| !v.is_null()))
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| v.to_string())
                })
                .unwrap_or_else(|| "stream_error".into());
            return Err(ModelFailure {
                category: "provider".into(),
                message: "provider stream failed".into(),
                status: None,
                retryable: false,
                retry_after_ms: None,
                code: Some(code),
                details: Value::Null,
            }
            .into());
        }
        let state = object(&mut self.state)?;
        let meter = &mut self.meter;
        let data_map = data.as_object().ok_or_else(|| failure("event_contract"))?;
        for (key, value) in data_map {
            if key != "choices" && key != "usage" {
                meter.insert(object(field_mut(state, "metadata")?)?, key, value.clone())?;
            }
        }
        if let Some(usage) = data.get("usage").filter(|v| !v.is_null()) {
            meter.replace(field_mut(state, "usage")?, usage.clone())?;
        }
        let choices = nullable_array(field(&data, "choices"))?;
        if field(frame, "event").as_str() == Some("json") {
            let [choice] = choices else {
                return Err(reject(
                    "completion_choices",
                    "one assistant completion is required",
                ));
            };
            if field(field(choice, "message"), "role").as_str() != Some("assistant") {
                return Err(reject(
                    "completion_choices",
                    "one assistant completion is required",
                ));
            }
            meter.replace(
                field_mut(state, "message")?,
                field(choice, "message").clone(),
            )?;
            meter.replace(
                field_mut(state, "stop")?,
                field(choice, "finish_reason").clone(),
            )?;
            meter.replace(field_mut(state, "seen")?, Value::Bool(true))?;
            return Ok(json!({"deltas":[],"finished":true}));
        }
        let mut deltas = Vec::new();
        for choice in choices {
            if field(choice, "index").as_i64() != Some(0) {
                return Err(reject(
                    "completion_choices",
                    "multiple completion choices are not admitted",
                ));
            }
            meter.replace(field_mut(state, "seen")?, Value::Bool(true))?;
            if let Some(stop) = choice.get("finish_reason").filter(|v| !v.is_null()) {
                meter.replace(field_mut(state, "stop")?, stop.clone())?;
            }
            let delta = field(choice, "delta");
            if let Some(map) = delta.as_object() {
                let message = object(field_mut(state, "message")?)?;
                let mut fields = map.iter().collect::<Vec<_>>();
                fields.sort_by(|(a, _), (b, _)| a.cmp(b));
                for (key, value) in fields {
                    if value.is_null() || key == "tool_calls" {
                        continue;
                    }
                    if key == "role" {
                        if value.as_str() != Some("assistant") {
                            return Err(reject(
                                "message_role",
                                "provider changed the assistant role",
                            ));
                        }
                    } else if let Some(s) = value.as_str() {
                        if !message.contains_key(key) {
                            meter.insert(message, key, Value::String(String::new()))?;
                        }
                        meter.append(field_mut(message, key)?, s)?;
                        if key == "content" {
                            deltas.push(json!({"kind":"text","text":s}));
                        } else if key == "reasoning_content" || key == "reasoning" {
                            deltas.push(json!({"kind":"reasoning","text":s}));
                        }
                    } else {
                        meter.insert(message, key, value.clone())?;
                    }
                }
            } else if !delta.is_null() {
                return Err(failure("event_contract"));
            }
            for invocation in nullable_array(field(delta, "tool_calls"))? {
                let index = field(invocation, "index")
                    .as_u64()
                    .and_then(|v| usize::try_from(v).ok())
                    .filter(|i| *i < 1024)
                    .ok_or_else(|| {
                        reject(
                            "stream_index",
                            "provider content/tool index is outside the bounded range",
                        )
                    })?;
                let calls = array(field_mut(state, "calls")?)?;
                meter.grow_null(calls, index)?;
                let call = calls
                    .get_mut(index)
                    .ok_or_else(|| failure("event_contract"))?;
                if call.is_null() {
                    meter.replace(
                        call,
                        json!({"id":"","type":"function","function":{"name":"","arguments":""}}),
                    )?;
                }
                let function_delta = field(invocation, "function");
                let stored = object(call)?;
                let incoming_id = field(invocation, "id");
                if !incoming_id.is_null() {
                    let previous = field_mut(stored, "id")?;
                    if previous.as_str() != Some("") && previous != incoming_id {
                        return Err(reject(
                            "tool_identity",
                            "provider changed a streamed tool call id",
                        ));
                    }
                    meter.replace(previous, incoming_id.clone())?;
                }
                let function = object(field_mut(stored, "function")?)?;
                let name = field(function_delta, "name");
                if !name.is_null() {
                    let stored = field_mut(function, "name")?;
                    if stored != name {
                        meter.append(stored, text(name)?)?;
                    }
                }
                let arguments = field(function_delta, "arguments");
                if !arguments.is_null() {
                    meter.append(field_mut(function, "arguments")?, text(arguments)?)?;
                }
                deltas.push(json!({"kind":"tool_call","index":index,"id":incoming_id,"name":name,"arguments":arguments}));
            }
        }
        Ok(json!({"deltas":deltas,"finished":false}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::program::{Compiled, Limits, Protocol};
    use nofy_agent_runtime::Error;
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn full_native_control_matches_legacy_chat_phases() {
        use crate::models::native::NativeCodec;
        let old = Compiled::new(Arc::new(protocol(Some(NativeCodec::ChatCompletionsV1)))).unwrap();
        let mut declaration = protocol(Some(NativeCodec::ChatCompletionsV2));
        declaration.source.clear();
        let native = Compiled::new(Arc::new(declaration.clone())).unwrap();
        declaration.source = r#"throw "must not compile";"#.into();
        assert!(Compiled::new(Arc::new(declaration)).is_err());
        let cap = 4 * 1024 * 1024;
        let cancel = CancellationToken::new();
        let evaluate =
            |evaluator: &Compiled, input: Value| evaluator.evaluate(input, 0, cap, cancel.clone());
        let compare = |input: Value| {
            let old_result = evaluate(&old, input.clone());
            let new_result = evaluate(&native, input.clone());
            match (old_result, new_result) {
                (Ok(a), Ok(b)) => {
                    assert_eq!(a.value, b.value, "phase {} input {}", input["phase"], input)
                }
                (Err(Error::ModelFailure(a)), Err(Error::ModelFailure(b))) => assert_eq!(
                    serde_json::to_value(a).unwrap(),
                    serde_json::to_value(b).unwrap(),
                    "phase {} input {}",
                    input["phase"],
                    input
                ),
                (a, b) => panic!(
                    "phase {} results disagree: old={:?}, new={:?}",
                    input["phase"],
                    a.map(|v| v.value),
                    b.map(|v| v.value)
                ),
            }
        };
        let tool = json!({"type":"function","function":{"name":"inspect","description":"check","parameters":{"type":"object","properties":{"path":{"type":"string"}}}}});
        let schema = json!({"type":"object","properties":{"answer":{"type":"string"}},"required":["answer"],"additionalProperties":false});
        for settings in [
            json!({}),
            json!({"stream":false,"temperature":0.2,"top_p":0.8,"reasoning_effort":"high","max_output_tokens":23}),
            json!({"strict_tools":"prefer","json_schema":schema,"structured_output_retries":2,"completion_length_retries":1}),
            json!({"json_schema":true,"structured_output_fallback":"prompt","tool_choice":{"function":"inspect"}}),
            json!({"hosted_tools":[{"type":"web_search"}]}),
            json!({"reasoning_summary":"auto"}),
            json!({"structured_output_retries":1}),
            json!({"tool_choice":{"function":"unknown"}}),
            json!({"stream":false,"strict_tools":"require","completion_length_retries":1,"length_policy":"complete_partial"}),
        ] {
            let req = json!({"messages":[],"tools":[tool],"settings":settings});
            let admit = json!({"phase":"admit","request":req,"model":"m","endpoint_limits":{"max_output_tokens":100},"max_requests":8});
            compare(admit.clone());
            if let Ok(admission) = evaluate(&old, admit) {
                let request = json!({"phase":"request","model":"m","request":req,"admission":admission.value,"request_message_projection":true});
                compare(request.clone());
                let exchange = evaluate(&old, request).unwrap().value;
                for (status, body) in [
                    (400, "strict tool limit"),
                    (400, "response_format not supported with tools"),
                    (429, r#"{"error":{"code":"rate"}}"#),
                    (503, "unavailable"),
                ] {
                    compare(
                        json!({"phase":"http_error","state":exchange["state"],"status":status,"body":body,"retry_after_ms":23}),
                    );
                }
            }
        }
        let terminal = |settings: Value, message: Value, stop: &str| {
            let mut state = start();
            state["request"]["settings"] = settings;
            state["deferred_messages"] = json!(true);
            state["message"] = message;
            state["usage"] = json!({"prompt_tokens":3,"completion_tokens":2});
            state["stop"] = json!(stop);
            state
        };
        for state in [
            terminal(
                json!({}),
                json!({"role":"assistant","content":"ok","reasoning_content":"opaque"}),
                "stop",
            ),
            terminal(
                json!({}),
                json!({"role":"assistant","content":"","refusal":"no"}),
                "content_filter",
            ),
            terminal(
                json!({}),
                json!({"role":"assistant","content":""}),
                "length",
            ),
            terminal(
                json!({"completion_length_retries":1}),
                json!({"role":"assistant","content":"partial"}),
                "length",
            ),
            terminal(
                json!({"json_schema":schema}),
                json!({"role":"assistant","content":r#"{"answer":"ok"}"#}),
                "length",
            ),
            terminal(
                json!({"json_schema":schema}),
                json!({"role":"assistant","content":"not JSON"}),
                "stop",
            ),
            terminal(
                json!({"json_schema":schema}),
                json!({"role":"assistant","content":r#"{"wrong":3}"#}),
                "stop",
            ),
            terminal(
                json!({}),
                json!({"role":"assistant","content":"","tool_calls":[{"id":"x","type":"function","function":{"name":"inspect","arguments":r#"{"n":18446744073709551615}"#}}]}),
                "tool_calls",
            ),
            terminal(
                json!({}),
                json!({"role":"assistant","content":"","tool_calls":[{"id":"x","type":"function","function":{"name":"inspect","arguments":r#"{"n":"#}}]}),
                "tool_calls",
            ),
            terminal(
                json!({"completion_length_retries":1}),
                json!({"role":"assistant","content":"","tool_calls":[{"id":"x","type":"function","function":{"name":"inspect","arguments":r#"{"n":"#}}]}),
                "length",
            ),
        ] {
            compare(json!({"phase":"finish","state":state}));
        }
        for value in [
            json!({"role":"assistant","content":"hello"}),
            json!({"role":"assistant","content":"hello","refusal":"no"}),
            json!({"role":"assistant","content":"hello","audio":{}}),
        ] {
            compare(
                json!({"phase":"native_epoch","local_call_ids":[],"stop_reason":"stop","native_messages":[{"role":"opaque","provider":"openai.chat_completions/v1","value":value}]}),
            );
        }
        compare(json!({"phase":"unrecognized"}));
    }

    #[test]
    fn native_provider_failure_and_cancel_preserve_boundary() {
        let codec = crate::models::native::NativeCodec::ChatCompletionsV1;
        let old = Compiled::new(Arc::new(protocol(None))).unwrap();
        let new = Compiled::new(Arc::new(protocol(Some(codec)))).unwrap();
        let cap = 4 * 1024 * 1024;
        let cancel = CancellationToken::new();
        let payload = json!({"error":{"code":"upstream_failure"}});
        let event = json!({"event":"error","data":payload.to_string()});
        for evaluator in [&old, &new] {
            let result = evaluator.evaluate(
                json!({"phase":"event","state":start(),"frame":event}),
                0,
                cap,
                cancel.clone(),
            );
            let Err(nofy_agent_runtime::Error::ModelFailure(failure)) = result else {
                panic!("expected structured model failure")
            };
            assert_eq!(failure.code.as_deref(), Some("upstream_failure"));
            assert_eq!(failure.category, "provider");
        }
        let state = new.begin_stream(start(), cap).unwrap();
        cancel.cancel();
        assert!(matches!(
            new.push_event(state, event, 0, cap, cancel),
            Err(nofy_agent_runtime::Error::Cancelled)
        ));
    }
    fn protocol(native_codec: Option<crate::models::native::NativeCodec>) -> Protocol {
        let common = include_str!("../../../../../modules/models/chat-completions/common.rhai");
        let wire =
            include_str!("../../../../../modules/models/chat-completions/chat_completions.rhai");
        Protocol {
            source: format!("{common}\n{wire}\n"),
            capabilities: Default::default(),
            native_codec,
            native_epoch: true,
            request_message_projection: true,
            media_navigation: false,
            native_wire_input: false,
            stream_retained_keys: vec!["request".into(), "trail".into()],
            limits: Limits {
                max_requests: 8,
                max_eval_memory_bytes: 128 * 1024 * 1024,
                ..Default::default()
            },
        }
    }
    fn legacy() -> Compiled {
        Compiled::new(Arc::new(protocol(None))).unwrap()
    }
    fn start() -> Value {
        json!({"model":"test","request":{"messages":[],"tools":[],"settings":{}},"trail":[],"attempt":0,
             "admission":{"max_requests":1},"strict_tools_disabled":false,"structured_format_disabled":false,
             "message":{"role":"assistant","content":""},"calls":[],"usage":{},"metadata":{},"stop":null,"seen":false})
    }
    fn fixture(event: &str, data: Value) -> Value {
        json!({"event":event,"data":data.to_string()})
    }
    #[test]
    fn chat_native_request_projection_preserves_wire_and_rejects_foreign_history() {
        use crate::models::native::NativeCodec;
        let reference = legacy();
        let native =
            Compiled::new(Arc::new(protocol(Some(NativeCodec::ChatCompletionsV1)))).unwrap();
        let cancel = CancellationToken::new();
        let cap = 4 * 1024 * 1024;
        let messages = json!([
            {"role":"system","content":"基础规则"},
            {"role":"user","content":"测试 \"\n"},
            {"role":"user_parts","content":[{"type":"text","text":"photo"},{"type":"image","url":"https://example.test/i.png"}]},
            {"role":"assistant","content":"","tool_calls":[{"name":"check","id":"c","arguments":{"z":u64::MAX,"a":i64::MIN,"nested":{"z":3,"a":true}}}]},
            {"role":"opaque","provider":"openai.chat_completions/v1","value":{"role":"assistant","content":null,"reasoning_content":"签名历史","tool_calls":[]}},
            {"role":"tool","call_id":"c","is_error":false,"content":{"tool_id":"check","value":{"a":1},"model_output":[{"type":"text","text":"result"},{"type":"image","mime_type":"image/png","data":"YQ=="},{"type":"resource","uri":"local"}]}},
            {"role":"tool","call_id":"d","is_error":true,"content":{"structuredContent":{"z":1,"a":2},"content":[{"type":"text","text":"failed"}]}},
            {"role":"tool","call_id":"e","is_error":false,"content":"ordinary output"}
        ]);
        for phase in ["history", "request_messages"] {
            let input = json!({"phase":phase, "messages":messages});
            let expected = reference
                .evaluate(input.clone(), 0, cap, cancel.clone())
                .unwrap()
                .value;
            let actual = native
                .evaluate(input, 0, cap, cancel.clone())
                .unwrap()
                .value;
            assert_eq!(actual, expected);
            assert_eq!(
                serde_json::to_vec(&actual).unwrap(),
                serde_json::to_vec(&expected).unwrap()
            );
        }
        let long_message = json!({"role":"user","content":"多语种\n".repeat(1200)});
        let messages = vec![long_message; 32];
        let input = json!({"phase":"request_messages","messages":messages});
        let expected = reference
            .evaluate(input.clone(), 0, cap, cancel.clone())
            .unwrap()
            .value;
        let actual = native
            .evaluate(input, 0, cap, cancel.clone())
            .unwrap()
            .value;
        assert_eq!(actual, expected);
        let foreign = json!([{"role":"opaque","provider":"anthropic.messages/v1","value":{"role":"assistant"}}]);
        for evaluator in [&reference, &native] {
            assert_eq!(
                evaluator
                    .evaluate(
                        json!({"phase":"history","messages":foreign}),
                        0,
                        cap,
                        cancel.clone()
                    )
                    .unwrap()
                    .value,
                json!(false)
            );
            assert!(
                evaluator
                    .evaluate(
                        json!({"phase":"request_messages","messages":foreign}),
                        0,
                        cap,
                        cancel.clone()
                    )
                    .is_err()
            );
        }
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(matches!(
            native.evaluate(json!({"phase":"history","messages":[]}), 0, cap, cancelled),
            Err(Error::Cancelled)
        ));
    }
    #[test]
    fn chat_native_reducer_matches_rhai_state_and_ordered_deltas() {
        let legacy = legacy();
        let cancel = CancellationToken::new();
        let cap = 4 * 1024 * 1024;
        let mut reference = start();
        let mut native = ChatStream::new(reference.clone(), cap).unwrap();
        let mut spent = 0;
        let mut frames = vec![
            fixture(
                "message",
                json!({"id":"r1","choices":[{"index":0,"delta":{"role":"assistant","reasoning_content":"思考🧠","content":"A\n\""},"finish_reason":null}]}),
            ),
            fixture(
                "message",
                json!({"id":"r1","choices":[{"index":0,"delta":{"reasoning_content":"B","content":"text","tool_calls":[{"index":0,"id":"c1","function":{"name":"read","arguments":"{\"x\":"}}]}}]}),
            ),
            fixture(
                "message",
                json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"name":"read","arguments":"1}"}}]},"finish_reason":"tool_calls"}]}),
            ),
            fixture(
                "message",
                json!({"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":7}}),
            ),
        ];
        frames.push(json!({"event":"message","data":"[DONE]"}));
        for frame in frames {
            let eval = legacy
                .evaluate(
                    json!({"phase":"event","state":reference,"frame":frame}),
                    spent,
                    cap,
                    cancel.clone(),
                )
                .unwrap();
            spent = eval.spent;
            reference = eval.value.get("state").unwrap().clone();
            let actual = native.push(&frame, 1024 * 1024).unwrap();
            assert_eq!(
                actual,
                json!({"deltas":eval.value.get("deltas").unwrap(),"finished":eval.value.get("finished").unwrap()})
            );
            assert_eq!(native.state, reference);
            let measured = measure(&native.state, cap).unwrap();
            assert_eq!(
                (native.meter.size.bytes, native.meter.size.nodes),
                (measured.bytes, measured.nodes)
            );
        }
        assert_eq!(native.into_state(), reference);
    }
    #[test]
    fn chat_native_reducer_matches_nonstream_and_rejects_overflow() {
        let legacy = legacy();
        let cancel = CancellationToken::new();
        let cap = 4 * 1024 * 1024;
        let frame = fixture(
            "json",
            json!({"choices":[{"message":{"role":"assistant","content":"done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":2}}),
        );
        let reference = legacy
            .evaluate(
                json!({"phase":"event","state":start(),"frame":frame}),
                0,
                cap,
                cancel,
            )
            .unwrap()
            .value;
        let mut native = ChatStream::new(start(), cap).unwrap();
        assert_eq!(
            native.push(&frame, 1024 * 1024).unwrap(),
            json!({"deltas":[],"finished":true})
        );
        assert_eq!(native.into_state(), reference.get("state").unwrap().clone());
        let mut bounded = ChatStream::new(start(), 1024).unwrap();
        let big = fixture(
            "message",
            json!({"choices":[{"index":0,"delta":{"content":"abc".repeat(500)}}]}),
        );
        assert!(bounded.push(&big, 1024 * 1024).is_err());
    }
    #[test]
    fn explicitly_bound_native_and_rhai_reducers_match_at_seven_thousand_frames() {
        use crate::models::native::NativeCodec;
        use std::time::Instant;
        let native_protocol = protocol(Some(NativeCodec::ChatCompletionsV1));
        assert!(native_protocol.validate().is_ok());
        let mut mismatched = native_protocol.clone();
        mismatched.source.push(' ');
        assert!(mismatched.validate().is_err());
        let reference = legacy();
        let native = Compiled::new(Arc::new(native_protocol)).unwrap();
        let cap = 4 * 1024 * 1024;
        let cancel = CancellationToken::new();
        let frames=(0..7000).map(|i|fixture("message",json!({"id":"completion","choices":[{"index":0,"delta":{"reasoning_content":format!("reason-{i}:思考")}}]}))).chain([
            fixture("message",json!({"choices":[{"index":0,"delta":{"content":"final"},"finish_reason":"stop"}]})),
            fixture("message",json!({"choices":[],"usage":{"prompt_tokens":111,"completion_tokens":222}})),
            json!({"event":"message","data":"[DONE]"}),
        ]).collect::<Vec<_>>();
        let run = |compiled: &Compiled| {
            let initial = start();
            let mut state = compiled.begin_stream(initial, cap).unwrap();
            let mut spent = 0;
            let mut results = Vec::new();
            let time = Instant::now();
            for frame in &frames {
                let (next, ev) = compiled
                    .push_event(state, frame.clone(), spent, cap, cancel.clone())
                    .unwrap();
                state = next;
                spent = ev.spent;
                results.push(ev.value);
            }
            let finished = compiled
                .finish_stream(state, spent, cap, cancel.clone())
                .unwrap();
            (results, finished.value, time.elapsed())
        };
        let (a, finished_a, elapsed_a) = run(&reference);
        let (b, finished_b, elapsed_b) = run(&native);
        assert_eq!(a, b);
        assert_eq!(finished_a, finished_b);
        println!(
            "7003 frames + finish: Rhai {:?}, native {:?}",
            elapsed_a, elapsed_b
        );
    }
}
