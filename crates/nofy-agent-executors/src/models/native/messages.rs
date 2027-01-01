//! Native Messages stream reduction. Tool repair uses the same bounded pure
//! primitives as the control program; model decisions remain outside this codec.
use super::value::*;
use crate::models::{failure, json_resilience};
use nofy_agent_runtime::{
    bounded_json::{MAX_JSON_NODES, MAX_SINGLE_STRING_BYTES, parse_bounded_json},
    model::ModelFailure,
};
use serde_json::{Value, json};

pub(crate) struct MessagesStream {
    state: Value,
    meter: Meter,
    cap: usize,
    unnamed_errors: bool,
    native_control: bool,
}
impl MessagesStream {
    pub(crate) fn new(state: Value, cap: usize, unnamed_errors: bool) -> Result<Self> {
        let meter = Meter::new(&state, cap)?;
        Ok(Self {
            state,
            meter,
            cap,
            unnamed_errors,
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
        let data = parse_bounded_json(text(field(frame, "data"))?, frame_cap, MAX_JSON_NODES, None)
            .map_err(|e| {
                failure(if e.is_limit {
                    "json_byte_limit"
                } else {
                    "event_json"
                })
            })?;
        let kind = field(&data, "type")
            .as_str()
            .or_else(|| field(frame, "event").as_str())
            .ok_or_else(|| failure("event_contract"))?;
        // Some compatible gateways return an unnamed error frame after HTTP 200.
        let kind = if self.unnamed_errors && kind.is_empty() && !field(&data, "error").is_null() {
            "error"
        } else {
            kind
        };
        let meter = &mut self.meter;
        let state = object(&mut self.state)?;
        let mut deltas = Vec::new();
        let json_cap = self.cap.max(frame_cap).min(MAX_SINGLE_STRING_BYTES);
        if field(frame, "event").as_str() == Some("json") {
            if !field(&data, "error").is_null() {
                return Err(reject(
                    "provider_error",
                    "Messages provider returned an error",
                ));
            }
            let usage = field(&data, "usage");
            meter.replace(
                field_mut(state, "usage")?,
                if usage.is_null() {
                    json!({})
                } else {
                    usage.clone()
                },
            )?;
            if self.native_control {
                meter.insert(state, "_native_terminal_usage", json!(true))?;
            }
            meter.replace(field_mut(state, "message")?, data)?;
            return Ok(json!({"deltas":[],"finished":true}));
        }
        match kind {
            "message_start" => {
                let message = field(&data, "message");
                if field(message, "role").as_str() != Some("assistant") {
                    return Err(reject(
                        "message_role",
                        "Messages stream did not start an assistant turn",
                    ));
                }
                meter.replace(field_mut(state, "message")?, message.clone())?;
                let usage = field(message, "usage");
                meter.replace(
                    field_mut(state, "usage")?,
                    if usage.is_null() {
                        json!({})
                    } else {
                        usage.clone()
                    },
                )?;
            }
            "content_block_start" => {
                let i = index(field(&data, "index"))?;
                let blocks = array(field_mut(state, "blocks")?)?;
                meter.grow_null(blocks, i)?;
                let slot = blocks.get_mut(i).ok_or_else(|| failure("event_contract"))?;
                if !slot.is_null() {
                    return Err(reject(
                        "stream_index",
                        "Messages repeated a content block start",
                    ));
                }
                let block = field(&data, "content_block");
                meter.replace(slot, block.clone())?;
                meter.grow(array(field_mut(state, "arguments")?)?, i, &json!(""))?;
                meter.grow(array(field_mut(state, "stopped")?)?, i, &json!(false))?;
                match field(block, "type").as_str() {
                    Some("tool_use") => {
                        let input = field(block, "input");
                        let arguments = if input == &json!({}) {
                            Value::Null
                        } else {
                            Value::String(canonical_json_string(input, json_cap)?)
                        };
                        deltas.push(json!({"kind":"tool_call","index":i,"id":field(block,"id"),"name":field(block,"name"),"arguments":arguments}));
                    }
                    Some("text") if field(block, "text").as_str() != Some("") => {
                        deltas.push(json!({"kind":"text","text":field(block,"text")}))
                    }
                    Some("thinking") if field(block, "thinking").as_str() != Some("") => {
                        deltas.push(json!({"kind":"reasoning","text":field(block,"thinking")}))
                    }
                    _ => {}
                }
            }
            "content_block_delta" | "content_block_stop" => {
                let i = index(field(&data, "index"))?;
                let block_type = state
                    .get("blocks")
                    .and_then(|v| v.get(i))
                    .filter(|v| !v.is_null())
                    .and_then(|v| field(v, "type").as_str())
                    .ok_or_else(|| {
                        reject(
                            "stream_index",
                            "Messages delta/stop has no open content block",
                        )
                    })?
                    .to_owned();
                if state
                    .get("stopped")
                    .and_then(|v| v.get(i))
                    .and_then(Value::as_bool)
                    != Some(false)
                {
                    return Err(reject(
                        "stream_index",
                        "Messages delta/stop has no open content block",
                    ));
                }
                let tool = matches!(block_type.as_str(), "tool_use" | "server_tool_use");
                if kind == "content_block_stop" {
                    let raw = state
                        .get("arguments")
                        .and_then(|v| v.get(i))
                        .and_then(Value::as_str)
                        .ok_or_else(|| failure("event_contract"))?;
                    let empty = raw.is_empty();
                    let strict = state
                        .get("request")
                        .and_then(|v| v.get("settings"))
                        .and_then(|v| v.get("tool_json_repair"))
                        .and_then(Value::as_str)
                        == Some("strict");
                    let mut parsed_input = None;
                    let mut malformed = None;
                    if tool && !empty {
                        let mut parsed =
                            json_resilience::parse_detailed_guarded(raw, json_cap, None);
                        if parsed.as_ref().is_err_and(|e| e.is_limit) {
                            return Err(failure("json_byte_limit"));
                        }
                        if parsed.is_err() && !strict {
                            let repaired = json_resilience::repair_lexical(raw, json_cap)
                                .map_err(|_| failure("json_byte_limit"))?;
                            if repaired != raw {
                                parsed = json_resilience::parse_detailed_guarded(
                                    &repaired, json_cap, None,
                                );
                            }
                        }
                        if parsed.as_ref().is_err_and(|e| e.is_limit) {
                            return Err(failure("json_byte_limit"));
                        }
                        if let Ok(value) = parsed
                            && value.is_object()
                        {
                            parsed_input = Some(value);
                        } else if block_type == "server_tool_use" {
                            return Err(reject(
                                "tool_arguments",
                                "Messages server tool input is not complete JSON",
                            ));
                        } else {
                            parsed_input = Some(json!({}));
                            malformed = Some(raw.to_owned());
                        }
                    }
                    let block = object(block_mut(state, i)?)?;
                    if let Some(input) = parsed_input {
                        meter.insert(block, "input", input)?;
                    }
                    if let Some(raw) = malformed {
                        meter.insert(block, "_raw_arguments", json!(raw))?;
                    }
                    if block_type == "tool_use" && empty && block.get("input") == Some(&json!({})) {
                        meter.insert(block, "_empty_argument_stream", json!(true))?;
                    }
                    let stopped = array(field_mut(state, "stopped")?)?
                        .get_mut(i)
                        .ok_or_else(|| failure("event_contract"))?;
                    meter.replace(stopped, json!(true))?;
                } else {
                    let delta = field(&data, "delta");
                    let delta_type = field(delta, "type").as_str().unwrap_or("");
                    if matches!(delta_type, "text_delta" | "citations_delta")
                        && block_type != "text"
                        || matches!(delta_type, "thinking_delta" | "signature_delta")
                            && block_type != "thinking"
                        || delta_type == "input_json_delta" && !tool
                    {
                        return Err(reject(
                            "content_block_type",
                            "Messages delta does not match its open content block",
                        ));
                    }
                    match delta_type {
                        "input_json_delta" => {
                            let raw = text(field(delta, "partial_json"))?;
                            let slot = array(field_mut(state, "arguments")?)?
                                .get_mut(i)
                                .ok_or_else(|| failure("event_contract"))?;
                            meter.append(slot, raw)?;
                            if block_type == "tool_use" {
                                deltas.push(json!({"kind":"tool_call","index":i,"id":null,"name":null,"arguments":raw}));
                            } else {
                                deltas.push(json!({"kind":"status","name":"server_tool_use_delta","data":{"index":i}}));
                            }
                        }
                        "text_delta" | "thinking_delta" | "signature_delta" => {
                            let key = match delta_type {
                                "text_delta" => "text",
                                "thinking_delta" => "thinking",
                                _ => "signature",
                            };
                            let suffix = text(field(delta, key))?;
                            let block = object(block_mut(state, i)?)?;
                            if !block.contains_key(key) {
                                meter.insert(block, key, json!(""))?;
                            }
                            meter.append(field_mut(block, key)?, suffix)?;
                            if key == "text" {
                                deltas.push(json!({"kind":"text","text":suffix}));
                            } else if key == "thinking" {
                                deltas.push(json!({"kind":"reasoning","text":suffix}));
                            }
                        }
                        "citations_delta" => {
                            let block = object(block_mut(state, i)?)?;
                            if block.get("citations").is_none_or(Value::is_null) {
                                meter.insert(block, "citations", json!([]))?;
                            }
                            let citations = array(field_mut(block, "citations")?)?;
                            let n = citations.len();
                            if n >= 16384 {
                                return Err(failure("json_array_limit"));
                            }
                            meter.grow(citations, n, field(delta, "citation"))?;
                        }
                        _ => {
                            return Err(reject(
                                "unsupported_delta",
                                "Messages needs an explicit protocol update for this native delta",
                            ));
                        }
                    }
                }
            }
            "message_delta" => {
                let message = object(field_mut(state, "message")?)?;
                for (key, val) in field(&data, "delta")
                    .as_object()
                    .ok_or_else(|| failure("event_contract"))?
                {
                    meter.insert(message, key, val.clone())?;
                }
                if self.native_control && field(field(&data, "usage"), "output_tokens").is_number()
                {
                    meter.insert(state, "_native_terminal_usage", json!(true))?;
                }
                let usage = object(field_mut(state, "usage")?)?;
                if let Some(values) = field(&data, "usage").as_object() {
                    for (key, val) in values {
                        meter.insert(usage, key, val.clone())?;
                    }
                }
            }
            "message_stop" => {
                if nullable_array(state.get("stopped").unwrap_or(&Value::Null))?
                    .iter()
                    .any(|v| v.as_bool() != Some(true))
                {
                    if !self.native_control {
                        return Err(reject(
                            "truncated_stream",
                            "Messages left a content block open",
                        ));
                    }
                    meter.insert(state, "_native_terminal_open_block", json!(true))?;
                }
                let blocks = state
                    .get("blocks")
                    .ok_or_else(|| failure("event_contract"))?
                    .clone();
                meter.insert(object(field_mut(state, "message")?)?, "content", blocks)?;
                return Ok(json!({"deltas":[],"finished":true}));
            }
            "error" => {
                let code = field(field(&data, "error"), "type")
                    .as_str()
                    .unwrap_or("stream_error");
                return Err(ModelFailure {
                    category: "provider".into(),
                    message: "Messages provider stream failed".into(),
                    status: None,
                    retryable: matches!(code, "overloaded_error" | "rate_limit_error"),
                    retry_after_ms: None,
                    code: Some(code.into()),
                    details: Value::Null,
                }
                .into());
            }
            "ping" => {}
            _ => deltas.push(json!({"kind":"status","name":kind,"data":data})),
        }
        Ok(json!({"deltas":deltas,"finished":false}))
    }
}
fn block_mut(state: &mut serde_json::Map<String, Value>, i: usize) -> Result<&mut Value> {
    array(field_mut(state, "blocks")?)?
        .get_mut(i)
        .ok_or_else(|| failure("event_contract"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{
        native::NativeCodec,
        program::{Compiled, Limits, Protocol},
    };
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;
    #[test]
    fn native_provider_failure_and_cancel_preserve_boundary() {
        let codec = NativeCodec::MessagesV2;
        let frozen = protocol(None).source.replace(
            "    if kind == \"\" && data.error != () { kind = \"error\"; }\n",
            "",
        );
        assert!(NativeCodec::MessagesV1.validates_control(&frozen));
        assert!(!NativeCodec::MessagesV2.validates_control(&frozen));
        let old = Compiled::new(Arc::new(protocol(None))).unwrap();
        let new = Compiled::new(Arc::new(protocol(Some(codec)))).unwrap();
        let cap = 4 * 1024 * 1024;
        let cancel = CancellationToken::new();
        let payload = json!({"type":"error","error":{"type":"overloaded_error"}});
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
            assert_eq!(failure.code.as_deref(), Some("overloaded_error"));
            assert_eq!(failure.category, "provider");
        }
        let unnamed = json!({"event":"","data":json!({"error":{"message":"provider waiting expired"}}).to_string()});
        for evaluator in [&old, &new] {
            let result = evaluator.evaluate(
                json!({"phase":"event","state":start(),"frame":unnamed}),
                0,
                cap,
                cancel.clone(),
            );
            let Err(nofy_agent_runtime::Error::ModelFailure(failure)) = result else {
                panic!("unnamed error must be a provider failure")
            };
            assert_eq!(failure.code.as_deref(), Some("stream_error"));
            assert_eq!(failure.category, "provider");
        }
        let state = new.begin_stream(start(), cap).unwrap();
        cancel.cancel();
        assert!(matches!(
            new.push_event(state, event, 0, cap, cancel),
            Err(nofy_agent_runtime::Error::Cancelled)
        ));
        let mut unbound = protocol(None);
        unbound.request_message_projection = true;
        assert!(unbound.validate().is_err());
    }
    fn protocol(codec: Option<NativeCodec>) -> Protocol {
        let common = include_str!("../../../../../modules/models/chat-completions/common.rhai");
        let wire = include_str!("../../../../../modules/models/messages/messages.rhai");
        Protocol {
            source: format!("{common}\n{wire}\n"),
            capabilities: Default::default(),
            native_codec: codec,
            native_epoch: true,
            request_message_projection: false,
            media_navigation: false,
            native_wire_input: false,
            stream_retained_keys: vec!["request".into(), "trail".into()],
            limits: Limits {
                max_eval_memory_bytes: 128 * 1024 * 1024,
                ..Default::default()
            },
        }
    }
    fn start() -> Value {
        json!({"model":"test","request":{"messages":[],"tools":[],"settings":{}},"trail":[],"attempt":0,"admission":{"max_requests":1},"strict_tools_disabled":false,"message":{"role":"assistant","content":[]},"blocks":[],"arguments":[],"stopped":[],"usage":{}})
    }
    fn frame(data: Value) -> Value {
        json!({"event":field(&data,"type"),"data":data.to_string()})
    }
    #[test]
    fn messages_native_reduces_exact_native_blocks_and_lexical_repair() {
        let previous = Compiled::new(Arc::new(protocol(None))).unwrap();
        let native = Compiled::new(Arc::new(protocol(Some(NativeCodec::MessagesV2)))).unwrap();
        let cap = 4 * 1024 * 1024;
        let cancel = CancellationToken::new();
        let frames = [
            frame(
                json!({"type":"message_start","message":{"role":"assistant","content":[],"usage":{"input_tokens":12}}}),
            ),
            frame(
                json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
            ),
            frame(
                json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"思考🧠"}}),
            ),
            frame(
                json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}),
            ),
            frame(json!({"type":"content_block_stop","index":0})),
            frame(
                json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
            ),
            frame(
                json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"hi"}}),
            ),
            frame(
                json!({"type":"content_block_delta","index":1,"delta":{"type":"citations_delta","citation":{"type":"page_location","page":1}}}),
            ),
            frame(json!({"type":"content_block_stop","index":1})),
            frame(
                json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"c1","name":"read","input":{}}}),
            ),
            frame(
                json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"x\":\"a\n"}}),
            ),
            frame(
                json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"b\"}"}}),
            ),
            frame(json!({"type":"content_block_stop","index":2})),
            frame(
                json!({"type":"content_block_start","index":3,"content_block":{"type":"tool_use","id":"c2","name":"read","input":{}}}),
            ),
            frame(json!({"type":"content_block_stop","index":3})),
            frame(
                json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":7}}),
            ),
            frame(json!({"type":"message_stop"})),
        ];
        let mut state = start();
        let mut stream = MessagesStream::new(state.clone(), cap, true).unwrap();
        for f in frames {
            let input = json!({"phase":"event","state":state,"frame":f});
            let old = previous
                .evaluate(input.clone(), 0, cap, cancel.clone())
                .unwrap()
                .value;
            let new = native
                .evaluate(input, 0, cap, cancel.clone())
                .unwrap()
                .value;
            assert_eq!(old, new);
            let event = stream.push(&f, 1024 * 1024).unwrap();
            assert_eq!(
                event,
                json!({"deltas":field(&old,"deltas"),"finished":field(&old,"finished")})
            );
            state = field(&old, "state").clone();
            assert_eq!(stream.state, state);
            let measured = measure(&state, cap).unwrap();
            assert_eq!(
                (stream.meter.size.bytes, stream.meter.size.nodes),
                (measured.bytes, measured.nodes)
            );
        }
        for evaluator in [&previous, &native] {
            let bad = frame(
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"x"}}),
            );
            assert!(
                evaluator
                    .evaluate(
                        json!({"phase":"event","state":start(),"frame":bad}),
                        0,
                        cap,
                        cancel.clone()
                    )
                    .is_err()
            );
        }
    }
}
