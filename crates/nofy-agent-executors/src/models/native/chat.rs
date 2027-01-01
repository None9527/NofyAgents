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
}
impl ChatStream {
    pub(crate) fn new(state: Value, cap: usize) -> Result<Self> {
        let meter = Meter::new(&state, cap)?;
        Ok(Self { state, meter })
    }
    pub(crate) fn into_state(self) -> Value {
        self.state
    }
    pub(crate) fn push(&mut self, frame: &Value, frame_cap: usize) -> Result<Value> {
        let frame_data = text(field(frame, "data"))?;
        if frame_data == "[DONE]" {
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
    fn native_provider_failure_and_cancel_preserve_boundary() {
        let codec = crate::models::native::NativeCodec::ChatCompletionsV2;
        let new = Compiled::new(Arc::new(protocol(Some(codec)))).unwrap();
        let cap = 4 * 1024 * 1024;
        let cancel = CancellationToken::new();
        let payload = json!({"error":{"code":"upstream_failure"}});
        let event = json!({"event":"error","data":payload.to_string()});
        {
            let evaluator = &new;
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
        Protocol {
            source: String::new(),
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
        let native =
            Compiled::new(Arc::new(protocol(Some(NativeCodec::ChatCompletionsV2)))).unwrap();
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
        let history = native
            .evaluate(
                json!({"phase":"history","messages":messages}),
                0,
                cap,
                cancel.clone(),
            )
            .unwrap()
            .value;
        assert_eq!(history, json!(true));
        let actual = native
            .evaluate(
                json!({"phase":"request_messages","messages":messages}),
                0,
                cap,
                cancel.clone(),
            )
            .unwrap()
            .value;
        assert_eq!(
            actual.as_array().unwrap().len(),
            messages.as_array().unwrap().len() + 1 // tool image becomes an explicit user image turn.
        );
        assert_eq!(actual[5]["role"], "tool");
        assert_eq!(actual[5]["tool_call_id"], "c");
        assert_eq!(actual[6]["role"], "user");
        assert_eq!(
            actual[6]["content"][0]["image_url"]["url"],
            "data:image/png;base64,YQ=="
        );
        assert_eq!(actual[7]["tool_call_id"], "d");
        assert!(
            actual[7]["content"]
                .as_str()
                .unwrap()
                .starts_with("Tool error: ")
        );
        assert_eq!(
            actual[8],
            json!({"role":"tool","tool_call_id":"e","content":"ordinary output"})
        );
        assert_eq!(actual[0], messages[0]);
        assert_eq!(actual[1], messages[1]);
        assert_eq!(actual[4], messages[4]["value"]);
        let arguments: Value = serde_json::from_str(
            actual[3]["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(arguments, messages[3]["tool_calls"][0]["arguments"]);
        assert!(actual.to_string().contains("data:image/png;base64,YQ=="));
        let long = json!({"role":"user","content":"多语种\n".repeat(1200)});
        let messages = vec![long; 32];
        let actual = native
            .evaluate(
                json!({"phase":"request_messages","messages":messages}),
                0,
                cap,
                cancel.clone(),
            )
            .unwrap()
            .value;
        assert_eq!(actual, json!(messages));
        let foreign = json!([{"role":"opaque","provider":"anthropic.messages/v1","value":{"role":"assistant"}}]);
        {
            let evaluator = &native;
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
    fn chat_native_reducer_preserves_exact_state_and_ordered_deltas() {
        let cap = 4 * 1024 * 1024;
        let mut native = ChatStream::new(start(), cap).unwrap();
        let mut deltas = Vec::new();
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
        for (index, frame) in frames.into_iter().enumerate() {
            let ev = native.push(&frame, 1024 * 1024).unwrap();
            assert_eq!(ev["finished"], json!(index == 4));
            deltas.extend(ev["deltas"].as_array().unwrap().iter().cloned());
            let measured = measure(&native.state, cap).unwrap();
            assert_eq!(
                (native.meter.size.bytes, native.meter.size.nodes),
                (measured.bytes, measured.nodes)
            );
        }
        let text = deltas
            .iter()
            .filter(|d| d["kind"] == "text")
            .map(|d| d["text"].as_str().unwrap())
            .collect::<String>();
        assert_eq!(text, "A\n\"text");
        let state = native.into_state();
        assert_eq!(state["message"]["content"], text);
        assert_eq!(state["message"]["reasoning_content"], "思考🧠B");
        assert_eq!(state["calls"][0]["id"], "c1");
        assert_eq!(state["calls"][0]["function"]["arguments"], "{\"x\":1}");
        assert_eq!(
            state["usage"],
            json!({"prompt_tokens":11,"completion_tokens":7})
        );
    }
    #[test]
    fn chat_native_reducer_matches_nonstream_and_rejects_overflow() {
        let cap = 4 * 1024 * 1024;
        let frame = fixture(
            "json",
            json!({"choices":[{"message":{"role":"assistant","content":"done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":2}}),
        );
        let mut native = ChatStream::new(start(), cap).unwrap();
        assert_eq!(
            native.push(&frame, 1024 * 1024).unwrap(),
            json!({"deltas":[],"finished":true})
        );
        let state = native.into_state();
        assert_eq!(state["message"]["content"], "done");
        assert_eq!(state["stop"], "stop");
        assert_eq!(
            state["usage"],
            json!({"prompt_tokens":1,"completion_tokens":2})
        );
        let mut bounded = ChatStream::new(start(), 1024).unwrap();
        let big = fixture(
            "message",
            json!({"choices":[{"index":0,"delta":{"content":"abc".repeat(500)}}]}),
        );
        assert!(bounded.push(&big, 1024 * 1024).is_err());
    }
    #[test]
    fn native_reducer_preserves_seven_thousand_frames_and_usage() {
        use crate::models::native::NativeCodec;
        use std::time::Instant;
        let native_protocol = protocol(Some(NativeCodec::ChatCompletionsV2));
        assert!(native_protocol.validate().is_ok());
        let mut mismatched = native_protocol.clone();
        mismatched.source.push(' ');
        assert!(mismatched.validate().is_err());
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
        let (events, finished, elapsed) = run(&native);
        assert_eq!(events.len(), 7003);
        let reason = (0..7000)
            .map(|i| format!("reason-{i}:思考"))
            .collect::<String>();
        let actual = events
            .iter()
            .flat_map(|e| e["deltas"].as_array().unwrap())
            .filter(|d| d["kind"] == "reasoning")
            .map(|d| d["text"].as_str().unwrap())
            .collect::<String>();
        assert_eq!(actual, reason);
        assert_eq!(finished["response"]["output"], "final");
        assert_eq!(
            finished["response"]["messages"][0]["value"]["reasoning_content"],
            reason
        );
        assert_eq!(
            finished["observed_usage"],
            json!({"input_tokens":111,"output_tokens":222})
        );
        println!("7003 native frames + finish: {elapsed:?}");
    }
}
