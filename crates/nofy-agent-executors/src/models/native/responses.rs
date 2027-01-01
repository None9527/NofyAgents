//! Native Responses stream reduction, retaining provider-native output items.
use super::value::*;
use crate::models::failure;
use nofy_agent_runtime::{
    Error,
    bounded_json::{MAX_JSON_NODES, parse_bounded_json},
    model::ModelFailure,
};
use serde_json::{Value, json};

pub(super) fn response_error(error: &Value) -> Error {
    let code = field(error, "code").as_str().unwrap_or("response_failed");
    ModelFailure {
        category: "provider".into(),
        message: "Responses provider failed the completion".into(),
        status: None,
        retryable: matches!(code, "server_error" | "rate_limit_exceeded"),
        retry_after_ms: None,
        code: Some(code.into()),
        details: Value::Null,
    }
    .into()
}
pub(crate) struct ResponsesStream {
    state: Value,
    meter: Meter,
    native_control: bool,
}
impl ResponsesStream {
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
        let data = parse_bounded_json(text(field(frame, "data"))?, frame_cap, MAX_JSON_NODES, None)
            .map_err(|e| {
                failure(if e.is_limit {
                    "json_byte_limit"
                } else {
                    "event_json"
                })
            })?;
        let state = object(&mut self.state)?;
        let meter = &mut self.meter;
        if field(frame, "event").as_str() == Some("json") {
            if !field(&data, "error").is_null() {
                return Err(response_error(field(&data, "error")));
            }
            meter.replace(field_mut(state, "response")?, data)?;
            meter.replace(field_mut(state, "seen")?, Value::Bool(true))?;
            return Ok(json!({"deltas":[],"finished":true}));
        }
        let kind = field(&data, "type")
            .as_str()
            .or_else(|| field(frame, "event").as_str())
            .ok_or_else(|| failure("event_contract"))?;
        let mut deltas = Vec::new();
        match kind {
            "response.created" | "response.in_progress" => meter.replace(
                field_mut(state, "response")?,
                field(&data, "response").clone(),
            )?,
            "response.output_item.added" | "response.output_item.done" => {
                let index = index(field(&data, "output_index"))?;
                let items = array(field_mut(state, "items")?)?;
                meter.grow_null(items, index)?;
                meter.replace(
                    items
                        .get_mut(index)
                        .ok_or_else(|| failure("event_contract"))?,
                    field(&data, "item").clone(),
                )?;
                let completed = array(field_mut(state, "completed")?)?;
                meter.grow(completed, index, &Value::Bool(false))?;
                meter.replace(
                    completed
                        .get_mut(index)
                        .ok_or_else(|| failure("event_contract"))?,
                    Value::Bool(kind == "response.output_item.done"),
                )?;
                meter.replace(field_mut(state, "seen")?, Value::Bool(true))?;
                let item = field(&data, "item");
                if kind == "response.output_item.added"
                    && field(item, "type").as_str() == Some("function_call")
                {
                    deltas.push(json!({"kind":"tool_call","index":index,"id":field(item,"call_id"),"name":field(item,"name"),"arguments":field(item,"arguments")}));
                } else {
                    deltas.push(json!({"kind":"status","name":kind,"data":data}));
                }
            }
            "response.output_text.delta" => {
                deltas.push(json!({"kind":"text","text":field(&data,"delta")}))
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                deltas.push(json!({"kind":"reasoning","text":field(&data,"delta")}))
            }
            "response.function_call_arguments.delta" => {
                let index = index(field(&data, "output_index"))?;
                deltas.push(json!({"kind":"tool_call","index":index,"id":null,"name":null,"arguments":field(&data,"delta")}));
            }
            "response.completed" | "response.incomplete" => {
                let mut response = field(&data, "response").clone();
                if field(&response, "output").is_null() {
                    let items = nullable_array(field(&self.state, "items"))?;
                    let incomplete = items.is_empty()
                        || nullable_array(field(&self.state, "completed"))?
                            .iter()
                            .any(|v| v.as_bool() != Some(true));
                    if incomplete && !self.native_control {
                        return Err(reject(
                            "truncated_stream",
                            if items.is_empty() {
                                "Responses has no completed output items"
                            } else {
                                "Responses left an output item incomplete"
                            },
                        ));
                    }
                    if !incomplete {
                        object(&mut response)?
                            .insert("output".into(), Value::Array(items.to_vec()));
                    } else {
                        // Preserve terminal response/usage, but do not invent missing output.
                        meter.insert(
                            object(&mut self.state)?,
                            "_native_terminal_invalid_items",
                            json!(true),
                        )?;
                    }
                }
                let state = object(&mut self.state)?;
                if self.native_control {
                    meter.insert(state, "_native_terminal_event", json!(kind))?;
                }
                meter.replace(field_mut(state, "response")?, response)?;
                return Ok(json!({"deltas":[],"finished":true}));
            }
            "response.failed" | "response.cancelled"
                if self.native_control && field(&data, "response").is_object() =>
            {
                let mut response = field(&data, "response").clone();
                let event_status = if kind == "response.failed" {
                    "failed"
                } else {
                    "cancelled"
                };
                // Do not manufacture a completed status from an inconsistent provider object.
                let response_state = object(&mut response)?;
                if !response_state.contains_key("status") {
                    response_state.insert("status".into(), json!(event_status));
                }
                meter.insert(state, "_native_terminal_event", json!(kind))?;
                meter.replace(field_mut(state, "response")?, response)?;
                return Ok(json!({"deltas":[],"finished":true}));
            }
            "response.failed" => {
                return Err(response_error(field(field(&data, "response"), "error")));
            }
            "error" => {
                return Err(response_error(if field(&data, "error").is_null() {
                    &data
                } else {
                    field(&data, "error")
                }));
            }
            "response.cancelled" => {
                return Err(reject(
                    "response_cancelled",
                    "Responses provider cancelled the completion",
                ));
            }
            _ => deltas.push(json!({"kind":"status","name":kind,"data":data})),
        }
        Ok(json!({"deltas":deltas,"finished":false}))
    }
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
        let codec = NativeCodec::ResponsesV1;
        let old = Compiled::new(Arc::new(protocol(None))).unwrap();
        let new = Compiled::new(Arc::new(protocol(Some(codec)))).unwrap();
        let cap = 4 * 1024 * 1024;
        let cancel = CancellationToken::new();
        let payload =
            json!({"type":"response.failed","response":{"error":{"code":"server_error"}}});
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
            assert_eq!(failure.code.as_deref(), Some("server_error"));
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
        let wire = include_str!("../../../../../modules/models/responses/responses.rhai");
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
        json!({"model":"test","request":{"messages":[],"tools":[],"settings":{}},"trail":[],"attempt":0,"admission":{"max_requests":1},"strict_tools_disabled":false,"response":{},"items":[],"completed":[],"seen":false})
    }
    fn frame(data: Value) -> Value {
        json!({"event":field(&data,"type"),"data":data.to_string()})
    }
    #[test]
    fn responses_native_reduces_exact_state_deltas_and_terminal_fallback() {
        let reference = Compiled::new(Arc::new(protocol(None))).unwrap();
        let native = Compiled::new(Arc::new(protocol(Some(NativeCodec::ResponsesV1)))).unwrap();
        let cap = 4 * 1024 * 1024;
        let cancel = CancellationToken::new();
        let item =
            json!({"type":"function_call","call_id":"c1","name":"read","arguments":"{\"x\":1}"});
        let frames = [
            frame(json!({"type":"response.created","response":{"id":"r1"}})),
            frame(
                json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c1","name":"read","arguments":""}}),
            ),
            frame(
                json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"x\":"}),
            ),
            frame(
                json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"1}"}),
            ),
            frame(json!({"type":"response.output_item.done","output_index":0,"item":item})),
            frame(json!({"type":"response.reasoning_summary_text.delta","delta":"思考🧠"})),
            frame(json!({"type":"response.output_text.delta","delta":"答案"})),
            frame(
                json!({"type":"response.completed","response":{"id":"r1","status":"completed","usage":{"input_tokens":12,"output_tokens":8}}}),
            ),
        ];
        let mut state = start();
        let mut stream = ResponsesStream::new(state.clone(), cap).unwrap();
        for f in frames {
            let input = json!({"phase":"event","state":state,"frame":f});
            let old = reference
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
        let bad =
            frame(json!({"type":"response.output_item.added","output_index":1024,"item":item}));
        for evaluator in [&reference, &native] {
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
            assert!(evaluator.evaluate(json!({"phase":"event","state":start(),"frame":frame(json!({"type":"response.completed","response":{}}))}),0,cap,cancel.clone()).is_err());
        }
    }
}
