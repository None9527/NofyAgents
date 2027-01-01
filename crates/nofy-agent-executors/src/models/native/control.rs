//! Versioned native control for the official Chat Completions protocol.
//! The existing native reducer owns provider frames; transport and governance
//! retain all effect/usage authority. No script VM or host I/O here.
use super::value::{Result, field, nullable_array, reject};
use crate::models::{count_encoded, failure, json_resilience};
use nofy_agent_runtime::model::ModelFailure;
use serde_json::{Value, json};
use std::collections::BTreeSet;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Provider {
    Chat,
    Responses,
    Messages,
}

fn put(value: &mut Value, key: &str, entry: Value) -> Result<()> {
    value
        .as_object_mut()
        .ok_or_else(|| failure("control_state_contract"))?
        .insert(key.to_owned(), entry);
    Ok(())
}

fn setting<'a>(s: &'a Value, key: &str, default: &'a str) -> &'a str {
    field(s, key).as_str().unwrap_or(default)
}
fn count(s: &Value, key: &str, default: u64) -> Result<u64> {
    if field(s, key).is_null() {
        Ok(default)
    } else {
        field(s, key)
            .as_u64()
            .ok_or_else(|| failure("admission_contract"))
    }
}
fn schema_strict(schema: &Value) -> Result<Option<Value>> {
    count_encoded(schema, 65536)?;
    Ok(json_resilience::make_strict_schema(schema, 65536))
}
fn has_tools(request: &Value) -> Result<bool> {
    Ok(!nullable_array(field(request, "tools"))?.is_empty()
        || !nullable_array(field(field(request, "settings"), "hosted_tools"))?.is_empty())
}

/// The provider-specific admission decisions are common to the official
/// protocols; the real transport still enforces the returned admission.
pub(super) fn admit(input: &Value, provider: Provider) -> Result<Value> {
    let request = field(input, "request");
    let s = field(request, "settings");
    let tools = nullable_array(field(request, "tools"))?;
    let hosted = nullable_array(field(s, "hosted_tools"))?;
    let schema = field(s, "json_schema");
    if !hosted.is_empty() && provider == Provider::Chat {
        return Err(reject(
            "hosted_tools",
            "This Chat Completions preset has no provider-native hosted tool contract; select an explicit Responses or Messages protocol.",
        ));
    }
    for tool in hosted {
        if field(tool, "type").is_null()
            || matches!(field(tool, "type").as_str(), Some("function" | "custom"))
        {
            return Err(reject(
                "hosted_tools",
                "hosted_tools requires provider-native server tools, not local function definitions",
            ));
        }
    }
    if provider != Provider::Responses
        && (!field(s, "reasoning_summary").is_null() || !field(s, "prompt_cache_key").is_null())
    {
        return Err(reject(
            "invalid_settings",
            "reasoning_summary and prompt_cache_key require the Responses protocol",
        ));
    }
    if provider != Provider::Messages && !field(s, "cache_prompt").is_null() {
        return Err(reject(
            "invalid_settings",
            "cache_prompt is a Messages protocol policy",
        ));
    }
    if provider == Provider::Messages && field(s, "temperature").as_f64().is_some_and(|t| t > 1.0) {
        return Err(reject(
            "invalid_settings",
            "Messages temperature must be between zero and one",
        ));
    }
    if !field(s, "structured_output_retries").is_null() && schema.is_null() {
        return Err(reject(
            "invalid_settings",
            "structured_output_retries requires json_schema",
        ));
    }
    if !schema.is_null()
        && (count_encoded(schema, 65536).is_err()
            || nofy_agent_runtime::settings::validate_json_schema(schema).is_err())
    {
        return Err(reject(
            "invalid_schema",
            "structured output requires a valid local JSON Schema",
        ));
    }
    let strict = setting(s, "strict_tools", "off");
    let mut names = BTreeSet::new();
    for tool in tools {
        let function = field(tool, "function");
        let name = field(function, "name")
            .as_str()
            .ok_or_else(|| failure("admission_contract"))?;
        if !names.insert(name) {
            return Err(reject("duplicate_tool", "tool names must be unique"));
        }
        if !schema.is_null() && name == "StructuredOutput" {
            return Err(reject(
                "structured_tool_collision",
                "StructuredOutput is reserved while a final answer schema is active",
            ));
        }
        if strict == "require" && schema_strict(field(function, "parameters"))?.is_none() {
            return Err(reject(
                "strict_tool_schema",
                &format!("tool schema cannot be expressed in strict mode: {name}"),
            ));
        }
    }
    let choice = field(s, "tool_choice");
    if provider == Provider::Messages && !schema.is_null() && choice.as_str() != Some("none") {
        names.insert("StructuredOutput");
    }
    if choice.is_object()
        && !field(choice, "function")
            .as_str()
            .is_some_and(|n| names.contains(n))
    {
        return Err(reject(
            "tool_choice",
            "selected tool is not available in this request",
        ));
    }
    if choice.as_str() == Some("required") && names.is_empty() && hosted.is_empty() {
        return Err(reject(
            "tool_choice",
            "required tool choice has no available tool",
        ));
    }
    let length_retries = count(s, "completion_length_retries", 0)?;
    if length_retries > 0
        && (!hosted.is_empty()
            || setting(s, "length_policy", "complete_tool_calls") == "complete_partial")
    {
        return Err(reject(
            "invalid_settings",
            "completion length recovery requires local tools and cannot combine with complete_partial",
        ));
    }
    let strict_fallback = u64::from(strict == "prefer" && !tools.is_empty());
    let format_fallback = u64::from(
        provider != Provider::Messages
            && !schema.is_null()
            && has_tools(request)?
            && setting(s, "structured_output_fallback", "auto") == "auto",
    );
    let schema_retries = if schema.is_null() {
        0
    } else {
        count(s, "structured_output_retries", 2)?
    };
    let hosted_rounds = if provider == Provider::Messages && !hosted.is_empty() {
        count(s, "hosted_tool_rounds", 2)?
    } else {
        0
    };
    let calls = 1u64
        .checked_add(schema_retries)
        .and_then(|n| n.checked_add(hosted_rounds))
        .and_then(|n| n.checked_add(strict_fallback))
        .and_then(|n| n.checked_add(format_fallback))
        .and_then(|n| n.checked_add(length_retries))
        .ok_or_else(|| failure("admission_limit"))?;
    if let Some(max) = field(input, "max_requests").as_u64()
        && calls > max
    {
        return Err(reject(
            "invalid_settings",
            &format!(
                "combined retries, hosted tool rounds, and fallbacks require {calls} requests, exceeding protocol limit {max}"
            ),
        ));
    }
    let mut output = field(s, "max_output_tokens").clone();
    if output.is_null() {
        output = field(field(input, "endpoint_limits"), "max_output_tokens").clone();
    }
    if output.is_null() && provider == Provider::Messages {
        output = json!(4096);
    }
    Ok(json!({"max_requests":calls,"max_output_tokens":output}))
}

/// Only certified stateless Chat Completions assistant exchanges can yield a
/// text/context certificate. New/unknown native fields fail eligibility,
/// not access to their original committed evidence.
pub(super) fn chat_native_epoch(input: &Value) -> Value {
    let Some(messages) = field(input, "native_messages").as_array() else {
        return Value::Null;
    };
    let [message] = messages.as_slice() else {
        return Value::Null;
    };
    if field(message, "role") != "opaque"
        || field(message, "provider") != "openai.chat_completions/v1"
    {
        return Value::Null;
    }
    let Some(body) = field(message, "value").as_object() else {
        return Value::Null;
    };
    let body_value = field(message, "value");
    if field(body_value, "role") != "assistant"
        || !field(body_value, "refusal").is_null()
        || body.keys().any(|key| {
            ![
                "role",
                "content",
                "reasoning_content",
                "reasoning",
                "tool_calls",
                "refusal",
            ]
            .contains(&key.as_str())
        })
    {
        return Value::Null;
    }
    let output = field(body_value, "content");
    let output = if output.is_null() {
        ""
    } else if let Some(text) = output.as_str() {
        text
    } else {
        return Value::Null;
    };
    for key in ["reasoning_content", "reasoning"] {
        let value = field(body_value, key);
        if !value.is_null() && !value.is_string() {
            return Value::Null;
        }
    }
    let Ok(calls) = nullable_array(field(body_value, "tool_calls")) else {
        return Value::Null;
    };
    let Some(local_ids) = field(input, "local_call_ids").as_array() else {
        return Value::Null;
    };
    if calls.len() != local_ids.len()
        || (calls.is_empty() && field(input, "stop_reason") != "stop")
        || (!calls.is_empty() && field(input, "stop_reason") != "tool_calls")
    {
        return Value::Null;
    }
    let mut ids = BTreeSet::new();
    for call in calls {
        let Some(map) = call.as_object() else {
            return Value::Null;
        };
        let Some(id) = field(call, "id").as_str() else {
            return Value::Null;
        };
        if id.is_empty()
            || !ids.insert(id)
            || field(call, "type") != "function"
            || map
                .keys()
                .any(|k| !["id", "type", "function"].contains(&k.as_str()))
        {
            return Value::Null;
        }
        let func = field(call, "function");
        let Some(map) = func.as_object() else {
            return Value::Null;
        };
        if !field(func, "name").is_string()
            || !field(func, "arguments").is_string()
            || map
                .keys()
                .any(|k| !["name", "arguments"].contains(&k.as_str()))
        {
            return Value::Null;
        }
    }
    if local_ids
        .iter()
        .any(|id| !id.as_str().is_some_and(|id| ids.contains(id)))
    {
        return Value::Null;
    }
    json!({"assistant_text":output})
}

fn request(input: &Value, cap: usize, provider: Provider) -> Result<Value> {
    if field(input, "request_message_projection").as_bool() != Some(true) {
        return Err(failure("request_message_projection_contract"));
    }
    exchange(
        json!({
            "model":field(input,"model"),"request":field(input,"request"),
            "trail":[],"attempt":0,"admission":field(input,"admission"),
            "strict_tools_disabled":false,"structured_format_disabled":false,"deferred_messages":true,
        }),
        cap,
        provider,
    )
}

fn strings(value: &Value, cap: usize) -> Result<String> {
    String::from_utf8(crate::models::encoded(value, cap)?).map_err(|_| failure("invalid_utf8"))
}

fn exchange(mut state: Value, cap: usize, provider: Provider) -> Result<Value> {
    let request = field(&state, "request");
    let s = field(request, "settings");
    let tools = nullable_array(field(request, "tools"))?;
    let hosted = nullable_array(field(s, "hosted_tools"))?;
    let strict_disabled = field(&state, "strict_tools_disabled")
        .as_bool()
        .unwrap_or(false);
    let format_disabled = field(&state, "structured_format_disabled")
        .as_bool()
        .unwrap_or(false)
        || (setting(s, "structured_output_fallback", "auto") == "prompt" && has_tools(request)?);
    let streaming = field(s, "stream").as_bool().unwrap_or(true);
    if field(&state, "deferred_messages").as_bool() != Some(true) {
        return Err(failure("request_message_projection_contract"));
    }
    let mut projected = nullable_array(field(request, "messages"))?.to_vec();
    let mut body = json!({"model":field(&state,"model"),"stream":streaming});
    match provider {
        Provider::Chat if streaming => {
            put(&mut body, "stream_options", json!({"include_usage":true}))?
        }
        Provider::Responses => put(&mut body, "store", json!(false))?,
        _ => {}
    }
    let choice = field(s, "tool_choice");
    let mode = setting(s, "strict_tools", "off");
    let mut mapped = Vec::new();
    if provider != Provider::Messages || choice != "none" {
        if provider == Provider::Chat && (mode == "off" || strict_disabled) {
            mapped.extend(tools.iter().cloned());
        } else {
            for tool in tools {
                let f = field(tool, "function");
                let schema = field(f, "parameters");
                let strict = if mode == "off" || strict_disabled {
                    None
                } else {
                    schema_strict(schema)?
                };
                if strict.is_none() && mode == "require" && !strict_disabled {
                    return Err(reject(
                        "strict_tool_schema",
                        &format!(
                            "tool schema cannot be expressed in strict mode: {}",
                            field(f, "name").as_str().unwrap_or("")
                        ),
                    ));
                }
                let is_strict = strict.is_some();
                let parameters = strict.unwrap_or_else(|| schema.clone());
                let mut func = match provider {
                    Provider::Chat | Provider::Responses => {
                        json!({"name":field(f,"name"),"parameters":parameters})
                    }
                    Provider::Messages => json!({"name":field(f,"name"),"input_schema":parameters}),
                };
                if !field(f, "description").is_null() {
                    put(&mut func, "description", field(f, "description").clone())?;
                }
                if is_strict {
                    put(&mut func, "strict", json!(true))?;
                }
                let wire = match provider {
                    Provider::Chat => json!({"type":"function","function":func}),
                    Provider::Responses => {
                        put(&mut func, "type", json!("function"))?;
                        func
                    }
                    Provider::Messages => func,
                };
                mapped.push(wire);
            }
        }
        if provider != Provider::Chat {
            mapped.extend(hosted.iter().cloned());
        }
    }
    let output = field(s, "max_output_tokens");
    let output = if output.is_null() {
        field(field(&state, "admission"), "max_output_tokens")
    } else {
        output
    };
    match provider {
        Provider::Chat if !output.is_null() => {
            put(&mut body, "max_completion_tokens", output.clone())?
        }
        Provider::Responses if !output.is_null() => {
            put(&mut body, "max_output_tokens", output.clone())?
        }
        Provider::Messages => {
            put(
                &mut body,
                "max_tokens",
                if output.is_null() {
                    json!(4096)
                } else {
                    output.clone()
                },
            )?;
        }
        _ => {}
    }
    for key in ["temperature", "top_p"] {
        if !field(s, key).is_null() {
            put(&mut body, key, field(s, key).clone())?;
        }
    }
    let effort = field(s, "reasoning_effort");
    match provider {
        Provider::Chat if !effort.is_null() => put(&mut body, "reasoning_effort", effort.clone())?,
        Provider::Responses => {
            let mut reasoning = serde_json::Map::new();
            if !effort.is_null() {
                reasoning.insert("effort".into(), effort.clone());
            }
            let summary = field(s, "reasoning_summary");
            if !summary.is_null() && summary != "none" {
                reasoning.insert("summary".into(), summary.clone());
            }
            if !reasoning.is_empty() {
                put(&mut body, "reasoning", Value::Object(reasoning))?;
            }
            if !field(s, "prompt_cache_key").is_null() {
                put(
                    &mut body,
                    "prompt_cache_key",
                    field(s, "prompt_cache_key").clone(),
                )?;
            }
        }
        Provider::Messages if !effort.is_null() && effort != "none" && effort != "minimal" => {
            put(
                &mut body,
                "thinking",
                json!({"type":"adaptive","display":"summarized"}),
            )?;
            put(
                &mut body,
                "output_config",
                json!({"effort":if effort=="xhigh"{json!("high")}else{effort.clone()}}),
            )?;
        }
        _ => {}
    }
    if !choice.is_null() && (provider != Provider::Messages || choice != "none") {
        put(
            &mut body,
            "tool_choice",
            match provider {
                Provider::Chat if choice.is_object() => {
                    json!({"type":"function","function":{"name":field(choice,"function")}})
                }
                Provider::Responses if choice.is_object() => {
                    json!({"type":"function","name":field(choice,"function")})
                }
                Provider::Messages if choice.is_object() => {
                    json!({"type":"tool","name":field(choice,"function")})
                }
                Provider::Messages if choice == "required" => json!({"type":"any"}),
                Provider::Messages => json!({"type":"auto"}),
                _ => choice.clone(),
            },
        )?;
    }
    let schema = field(s, "json_schema");
    if !schema.is_null() {
        if provider == Provider::Messages {
            let schema_text = strings(schema, cap)?;
            let prompt = if choice != "none" {
                mapped.push(json!({"name":"StructuredOutput","description":"Submit only the final structured answer in value, without other tool calls.","input_schema":{"type":"object","required":["value"],"additionalProperties":false,"properties":{"value":{"description":format!("The value must satisfy this JSON Schema: {schema_text}")}}}}));
                format!(
                    "For the final answer call StructuredOutput with {{value: your_answer}}. Its value must satisfy {schema_text}. Do not combine finalization with other tools."
                )
            } else {
                format!("Return the final answer as JSON satisfying {schema_text}")
            };
            put(&mut body, "system", json!([{"type":"text","text":prompt}]))?;
        } else if format_disabled {
            let prompt = if schema == true {
                "Return the final answer as valid JSON.".into()
            } else {
                format!(
                    "Return the final answer as valid JSON matching this JSON Schema (no surrounding prose): {}",
                    strings(schema, cap)?
                )
            };
            projected.push(json!({"role":"system","content":prompt}));
        } else {
            projected.push(json!({"role":"system","content":"Return the final answer as JSON matching its declared schema."}));
            let format = if schema == true {
                json!({"type":"json_object"})
            } else {
                let strict = schema_strict(schema)?;
                let is_strict = strict.is_some();
                let wire_schema = strict.unwrap_or_else(|| schema.clone());
                if provider == Provider::Chat {
                    json!({"type":"json_schema","json_schema":{"name":"answer","strict":is_strict,"schema":wire_schema}})
                } else {
                    json!({"type":"json_schema","name":"answer","strict":is_strict,"schema":wire_schema})
                }
            };
            if provider == Provider::Chat {
                put(&mut body, "response_format", format)?;
            } else {
                put(&mut body, "text", json!({"format":format}))?;
            }
        }
    }
    if !mapped.is_empty() {
        put(&mut body, "tools", json!(mapped))?;
    }
    put(&mut state, "strict_tools_disabled", json!(strict_disabled))?;
    let path = match provider {
        Provider::Chat => {
            put(
                &mut state,
                "structured_format_disabled",
                json!(format_disabled),
            )?;
            put(
                &mut state,
                "message",
                json!({"role":"assistant","content":""}),
            )?;
            put(&mut state, "calls", json!([]))?;
            put(&mut state, "usage", json!({}))?;
            put(&mut state, "metadata", json!({}))?;
            put(&mut state, "stop", Value::Null)?;
            put(&mut state, "seen", json!(false))?;
            "chat/completions"
        }
        Provider::Responses => {
            put(
                &mut state,
                "structured_format_disabled",
                json!(format_disabled),
            )?;
            put(&mut state, "response", json!({}))?;
            put(&mut state, "items", json!([]))?;
            put(&mut state, "completed", json!([]))?;
            put(&mut state, "seen", json!(false))?;
            "responses"
        }
        Provider::Messages => {
            state
                .as_object_mut()
                .ok_or_else(|| failure("request_contract"))?
                .remove("structured_format_disabled");
            put(
                &mut state,
                "message",
                json!({"role":"assistant","content":[]}),
            )?;
            put(&mut state, "blocks", json!([]))?;
            put(&mut state, "arguments", json!([]))?;
            put(&mut state, "stopped", json!([]))?;
            put(&mut state, "usage", json!({}))?;
            "messages"
        }
    };
    Ok(
        json!({"path":path,"body":body,"mode":if streaming{"sse"}else{"json"},"state":state,"project_messages":projected}),
    )
}

fn retry_state(state: &Value) -> Result<Value> {
    // All retries are fresh requests. Preserve only control data and
    // immutable/append-only request history; discard incomplete response.
    let next = json!({
        "model":field(state,"model"),"request":field(state,"request"),"trail":field(state,"trail"),
        "attempt":field(state,"attempt"),"admission":field(state,"admission"),
        "strict_tools_disabled":field(state,"strict_tools_disabled").as_bool().unwrap_or(false),
        "structured_format_disabled":field(state,"structured_format_disabled").as_bool().unwrap_or(false),
        "deferred_messages":field(state,"deferred_messages").as_bool().unwrap_or(false),
        "hosted_rounds":count(state,"hosted_rounds",0)?,
        "length_retries_used":count(state,"length_retries_used",0)?,
    });
    // state is only constructed by the selected vendor control.
    if field(&next, "request").is_null() {
        return Err(failure("request_contract"));
    }
    Ok(next)
}

fn http_error(input: &Value, cap: usize, provider: Provider) -> Result<Value> {
    let status = field(input, "status")
        .as_u64()
        .and_then(|n| u16::try_from(n).ok())
        .ok_or_else(|| failure("http_error_contract"))?;
    let body = field(input, "body").as_str().unwrap_or("");
    let state = field(input, "state");
    if state.is_object() && !field(state, "request").is_null() {
        let request = field(state, "request");
        let s = field(request, "settings");
        let lower = body.to_lowercase();
        let strict_off = field(state, "strict_tools_disabled")
            .as_bool()
            .unwrap_or(false);
        let format_off = field(state, "structured_format_disabled")
            .as_bool()
            .unwrap_or(false);
        let mentions_format = [
            "response_format",
            "json_schema",
            "text.format",
            "structured",
        ]
        .iter()
        .any(|v| lower.contains(*v));
        let mentions_conflict = [
            "not supported",
            "unsupported",
            "cannot be used",
            "with tools",
            "conflict",
            "not allowed",
        ]
        .iter()
        .any(|v| lower.contains(*v));
        if provider != Provider::Messages
            && !field(s, "json_schema").is_null()
            && has_tools(request)?
            && setting(s, "structured_output_fallback", "auto") == "auto"
            && !format_off
            && matches!(status, 400 | 422)
            && mentions_format
            && mentions_conflict
        {
            let mut next = retry_state(state)?;
            put(&mut next, "structured_format_disabled", json!(true))?;
            return Ok(
                json!({"next":exchange(next,cap,provider)?,"input_tokens":0,"output_tokens":0}),
            );
        }
        if setting(s, "strict_tools", "off") == "prefer"
            && !strict_off
            && status == 400
            && (lower.contains("strict")
                || (lower.contains("grammar")
                    && ["tool", "schema", "limit"]
                        .iter()
                        .any(|v| lower.contains(*v)))
                || lower.contains("maximum of 20 strict"))
        {
            let mut next = retry_state(state)?;
            put(&mut next, "strict_tools_disabled", json!(true))?;
            return Ok(
                json!({"next":exchange(next,cap,provider)?,"input_tokens":0,"output_tokens":0}),
            );
        }
    }
    let mut code = format!("http_{status}");
    if let Ok(val) = json_resilience::parse_detailed_guarded(body, cap, None) {
        let inner = if val.is_object() && !field(&val, "error").is_null() {
            field(&val, "error")
        } else {
            &val
        };
        if inner.is_object() {
            let raw = if !field(inner, "code").is_null() {
                field(inner, "code")
            } else {
                field(inner, "type")
            };
            if !raw.is_null() {
                code = if let Some(v) = raw.as_str() {
                    v.to_owned()
                } else {
                    strings(raw, cap)?
                };
            }
        }
    }
    if code.len() > 256 {
        return Err(failure("failure_contract"));
    }
    Err(ModelFailure {
        category: if matches!(status, 401 | 403) {
            "authentication"
        } else if status == 429 {
            "rate_limit"
        } else {
            "http"
        }
        .into(),
        message: "provider rejected request".into(),
        status: Some(status),
        retryable: status == 429 || (500..=599).contains(&status),
        retry_after_ms: field(input, "retry_after_ms").as_u64(),
        code: Some(code),
        details: Value::Null,
    }
    .into())
}

fn required_usage(usage: &Value, key: &str) -> Result<u64> {
    let val = usage.get(key).ok_or_else(|| {
        reject(
            "usage_unavailable",
            "provider completion is missing token usage",
        )
    })?;
    val.as_i64()
        .filter(|n| *n >= 0)
        .map(|n| n as u64)
        .ok_or_else(|| {
            reject(
                "usage_invalid",
                "provider token usage must be a nonnegative integer",
            )
        })
}
fn length_stop(stop: &Value) -> bool {
    matches!(
        stop.as_str(),
        Some("length" | "max_tokens" | "max_output_tokens")
    )
}
fn length_retry_counted(
    state: &Value,
    input: u64,
    output: u64,
    message: &str,
    cap: usize,
    provider: Provider,
) -> Result<Value> {
    if input == 0 && output == 0 {
        return Err(reject(
            "completion_length",
            "provider response truncated without positive confirmed usage; not retried",
        ));
    }
    let used = count(state, "length_retries_used", 0)?;
    let s = field(field(state, "request"), "settings");
    if used >= count(s, "completion_length_retries", 0)? {
        return Ok(
            json!({"failure":{"category":"protocol","message":message,"status":null,"retryable":false,"retry_after_ms":null,"code":"completion_length","details":null},"input_tokens":input,"output_tokens":output}),
        );
    }
    let mut next = retry_state(state)?;
    next.get_mut("request").and_then(|v| v.get_mut("messages")).and_then(Value::as_array_mut).ok_or_else(||failure("request_contract"))?.push(json!({
        "role":"user","content":"The previous response exceeded the output limit and was discarded before any local tool call executed. Produce a shorter complete response. If tools are needed, emit only one complete small local tool call at a time; do not batch large edits or repeat reasoning."
    }));
    put(
        &mut next,
        "length_retries_used",
        json!(
            used.checked_add(1)
                .ok_or_else(|| failure("operation_limit"))?
        ),
    )?;
    Ok(
        json!({"next":exchange(next,cap,provider)?,"input_tokens":input,"output_tokens":output,"retry_reason":"completion_length"}),
    )
}
fn usage_pair(usage: &Value, provider: Provider) -> Result<(u64, u64)> {
    let input_key = if provider == Provider::Chat {
        "prompt_tokens"
    } else {
        "input_tokens"
    };
    let output_key = if provider == Provider::Chat {
        "completion_tokens"
    } else {
        "output_tokens"
    };
    let mut input = required_usage(usage, input_key)?;
    if provider == Provider::Messages {
        for key in ["cache_creation_input_tokens", "cache_read_input_tokens"] {
            if usage.get(key).is_some() {
                input = input
                    .checked_add(required_usage(usage, key)?)
                    .ok_or_else(|| {
                        reject(
                            "usage_invalid",
                            "provider token usage must be a nonnegative integer",
                        )
                    })?;
            }
        }
    }
    Ok((input, required_usage(usage, output_key)?))
}

fn length_retry(
    state: &Value,
    usage: &Value,
    message: &str,
    cap: usize,
    provider: Provider,
) -> Result<Value> {
    let (input_key, output_key) = if provider == Provider::Chat {
        ("prompt_tokens", "completion_tokens")
    } else {
        ("input_tokens", "output_tokens")
    };
    if required_usage(usage, input_key).is_err() || required_usage(usage, output_key).is_err() {
        return Err(reject(
            "completion_length",
            "provider response truncated without confirmed usage; not retried",
        ));
    }
    let (input, output) = usage_pair(usage, provider)?;
    length_retry_counted(state, input, output, message, cap, provider)
}
fn chat_length_retry(state: &Value, message: &str, cap: usize) -> Result<Value> {
    length_retry(state, field(state, "usage"), message, cap, Provider::Chat)
}

enum ParsedCall {
    Drop,
    Truncated,
    Call {
        invocation: Value,
        malformed: Option<Value>,
    },
}
fn truncated_entry(s: &Value) -> ParsedCall {
    if setting(s, "length_policy", "complete_tool_calls") == "complete_partial" {
        ParsedCall::Drop
    } else {
        ParsedCall::Truncated
    }
}
fn parse(
    text: &str,
    cap: usize,
) -> Result<std::result::Result<Value, json_resilience::ParseDetail>> {
    let parsed = json_resilience::parse_detailed_guarded(text, cap, None);
    if parsed.as_ref().is_err_and(|e| e.is_limit) {
        return Err(failure("json_byte_limit"));
    }
    Ok(parsed)
}
fn parsed_call_entry(
    invocation: &Value,
    request: &Value,
    stop: &Value,
    cap: usize,
) -> Result<ParsedCall> {
    let id = field(invocation, "id").as_str().filter(|s| !s.is_empty());
    let name = field(field(invocation, "function"), "name")
        .as_str()
        .filter(|s| !s.is_empty());
    let (Some(id), Some(name)) = (id, name) else {
        return Err(reject(
            "tool_call",
            "provider tool call requires a nonempty id and name",
        ));
    };
    let arguments = field(field(invocation, "function"), "arguments");
    let raw = if let Some(text) = arguments.as_str() {
        text.to_owned()
    } else {
        strings(arguments, cap)?
    };
    let s = field(request, "settings");
    let repair = setting(s, "tool_json_repair", "lexical") != "strict";
    if repair && raw.trim().is_empty() {
        if length_stop(stop) {
            return Ok(truncated_entry(s));
        }
        return Ok(ParsedCall::Call {
            invocation: json!({"id":id,"name":name,"arguments":{}}),
            malformed: None,
        });
    }
    let mut parsed = parse(&raw, cap)?;
    if parsed.is_err() && repair {
        let repaired =
            json_resilience::repair_lexical(&raw, cap).map_err(|_| failure("json_byte_limit"))?;
        if repaired != raw {
            parsed = parse(&repaired, cap)?;
        }
    }
    let excerpt = || raw.chars().take(2048).collect::<String>();
    let err = match parsed {
        Ok(value) if value.is_object() => {
            return Ok(ParsedCall::Call {
                invocation: json!({"id":id,"name":name,"arguments":value}),
                malformed: None,
            });
        }
        Ok(_) => {
            json!({"message":"tool arguments must be a JSON object","line":null,"column":null,"raw_excerpt":excerpt()})
        }
        Err(detail) => {
            let mut message = detail.message;
            if repair {
                let split = json_resilience::split_concatenated_guarded(&raw, cap, 16, None);
                if split.len() >= 2 {
                    message = format!(
                        "provider concatenated {} JSON objects into one tool call; emit separate tool calls",
                        split.len()
                    );
                }
            }
            json!({"message":message,"line":detail.line,"column":detail.column,"raw_excerpt":excerpt()})
        }
    };
    if length_stop(stop) {
        return Ok(truncated_entry(s));
    }
    if setting(s, "malformed_tool_call_policy", "feedback") == "fail" {
        return Err(reject(
            "tool_arguments",
            &format!(
                "provider tool arguments are not complete JSON: {}",
                field(&err, "message").as_str().unwrap_or("")
            ),
        ));
    }
    Ok(ParsedCall::Call {
        invocation: json!({"id":id,"name":name,"arguments":{}}),
        malformed: Some(err),
    })
}
fn schema_check(schema: &Value, value: &Value) -> Result<Option<String>> {
    count_encoded(schema, 65536)?;
    count_encoded(value, 16 * 1024 * 1024)?;
    let result = nofy_agent_runtime::settings::validate_json_value_detailed(schema, value)
        .map_err(|_| {
            reject(
                "invalid_schema",
                "structured output requires a valid local JSON Schema",
            )
        })?;
    Ok(match result {
        Ok(()) => None,
        Err(errors) => Some(
            errors
                .iter()
                .take(5)
                .map(|(path, msg)| format!("{path}: {msg}"))
                .collect::<Vec<_>>()
                .join("; "),
        ),
    })
}
fn validate_candidate(
    schema: &Value,
    value: Value,
    cap: usize,
) -> Result<std::result::Result<Value, String>> {
    if let Some(mut summary) = schema_check(schema, &value)? {
        if let Some(text) = value.as_str()
            && let Ok(unwrapped) = parse(json_resilience::strip_fence(text), cap)?
        {
            if let Some(summary2) = schema_check(schema, &unwrapped)? {
                summary = summary2
            } else {
                return Ok(Ok(unwrapped));
            }
        }
        Ok(Err(format!(
            "final answer does not satisfy its schema: {summary}"
        )))
    } else {
        Ok(Ok(value))
    }
}
fn parse_structured(output: &str, cap: usize) -> Result<std::result::Result<Value, String>> {
    Ok(
        parse(json_resilience::strip_fence(output), cap)?.map_err(|e| {
            format!(
                "final answer is not valid JSON: {} (line {}, column {})",
                e.message, e.line, e.column
            )
        }),
    )
}
fn finish_response(
    state: &Value,
    mut response: Value,
    cap: usize,
    provider: Provider,
) -> Result<Value> {
    let s = field(field(state, "request"), "settings");
    let schema = field(s, "json_schema");
    let policy = setting(s, "length_policy", "complete_tool_calls");
    let stop = field(field(&response, "info"), "stop_reason");
    let refused = !field(field(&response, "info"), "refusal").is_null();
    let calls = nullable_array(field(&response, "tool_calls"))?;
    let output = field(&response, "output")
        .as_str()
        .ok_or_else(|| failure("finish_contract"))?;
    let in_tokens = field(&response, "input_tokens")
        .as_u64()
        .ok_or_else(|| failure("finish_contract"))?;
    let out_tokens = field(&response, "output_tokens")
        .as_u64()
        .ok_or_else(|| failure("finish_contract"))?;
    let mut complete = false;
    if stop == "length"
        && !schema.is_null()
        && !refused
        && calls.is_empty()
        && let Ok(value) = parse_structured(output, cap)?
    {
        complete = validate_candidate(schema, value, cap)?.is_ok();
    }
    if stop == "length"
        && !complete
        && policy != "complete_partial"
        && (policy != "complete_tool_calls" || calls.is_empty())
    {
        return length_retry_counted(
            state,
            in_tokens,
            out_tokens,
            "provider stopped before completing an admissible answer",
            cap,
            provider,
        );
    }
    let mut failure_message = None;
    let mut final_id = None;
    let mut candidate = None;
    if !schema.is_null() && !refused {
        let finals = calls
            .iter()
            .filter(|call| field(call, "name") == "StructuredOutput")
            .collect::<Vec<_>>();
        if let Some(first) = finals.first() {
            if finals.len() != 1 || calls.len() != 1 {
                failure_message =
                    Some("structured finalization must be the only tool call".to_owned());
            } else {
                let id = field(first, "id")
                    .as_str()
                    .ok_or_else(|| failure("finish_contract"))?;
                if let Some(malformed) = field(&response, "malformed_tool_calls").get(id) {
                    failure_message = Some(format!(
                        "structured finalization arguments are not valid JSON: {}",
                        field(malformed, "message").as_str().unwrap_or("")
                    ));
                } else {
                    let args = field(first, "arguments");
                    if !args
                        .as_object()
                        .is_some_and(|m| m.len() == 1 && m.contains_key("value"))
                    {
                        failure_message =
                            Some("structured finalization requires only its value field".into());
                    } else {
                        candidate = Some(field(args, "value").clone());
                        final_id = Some(id.to_owned());
                    }
                }
            }
        } else if calls.is_empty() {
            match parse_structured(output, cap)? {
                Ok(value) => candidate = Some(value),
                Err(error) => failure_message = Some(error),
            }
        }
        if let Some(value) = candidate {
            match validate_candidate(schema, value, cap)? {
                Err(error) => failure_message = Some(error),
                Ok(value) => {
                    put(&mut response, "output", json!(strings(&value, cap)?))?;
                    put(
                        response
                            .get_mut("info")
                            .ok_or_else(|| failure("control_state_contract"))?,
                        "structured_output",
                        value.clone(),
                    )?;
                    put(&mut response, "tool_calls", json!([]))?;
                    response
                        .as_object_mut()
                        .ok_or_else(|| failure("finish_contract"))?
                        .remove("malformed_tool_calls");
                    if let Some(id) = final_id {
                        response.get_mut("messages").and_then(Value::as_array_mut).ok_or_else(||failure("finish_contract"))?.push(json!({"role":"tool","call_id":id,"content":{"structured_output":value},"is_error":false}));
                    }
                }
            }
        }
    }
    if let Some(error) = failure_message {
        let attempt = count(state, "attempt", 0)?;
        if attempt >= count(s, "structured_output_retries", 2)? {
            return Err(reject("structured_output_invalid", &error));
        }
        let mut repair = response
            .get("messages")
            .and_then(Value::as_array)
            .ok_or_else(|| failure("finish_contract"))?
            .clone();
        for call in nullable_array(field(&response, "tool_calls"))? {
            repair.push(json!({"role":"tool","call_id":field(call,"id"),"content":format!("Not executed: invalid structured finalization. {error}"),"is_error":true}));
        }
        repair.push(json!({"role":"user","content":format!("Correct the final answer to match the declared JSON Schema. {error}. No tool in an invalid finalization batch was executed.")}));
        let mut next = retry_state(state)?;
        next.get_mut("trail")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| failure("finish_contract"))?
            .extend(repair.iter().cloned());
        next.get_mut("request")
            .and_then(|v| v.get_mut("messages"))
            .and_then(Value::as_array_mut)
            .ok_or_else(|| failure("finish_contract"))?
            .extend(repair);
        put(
            &mut next,
            "attempt",
            json!(
                attempt
                    .checked_add(1)
                    .ok_or_else(|| failure("operation_limit"))?
            ),
        )?;
        return Ok(
            json!({"next":exchange(next,cap,provider)?,"input_tokens":in_tokens,"output_tokens":out_tokens}),
        );
    }
    let mut messages = nullable_array(field(state, "trail"))?.to_vec();
    messages.append(
        response
            .get_mut("messages")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| failure("finish_contract"))?,
    );
    put(&mut response, "messages", json!(messages))?;
    let used = count(state, "length_retries_used", 0)?;
    if used > 0 {
        put(
            response
                .get_mut("info")
                .ok_or_else(|| failure("control_state_contract"))?
                .get_mut("provider")
                .ok_or_else(|| failure("control_state_contract"))?,
            "completion_length_retries_used",
            json!(used),
        )?;
    }
    Ok(json!({"response":response}))
}

fn answer_provider(state: &Value, metadata: Value) -> Value {
    let mut provider = serde_json::Map::new();
    provider.insert("native".into(), metadata);
    provider.insert(
        "structured_output_repairs".into(),
        field(state, "attempt").clone(),
    );
    if field(state, "strict_tools_disabled").as_bool() == Some(true) {
        provider.insert("strict_tools_fallback".into(), json!(true));
    }
    if field(state, "structured_format_disabled").as_bool() == Some(true) {
        provider.insert("structured_format_fallback".into(), json!(true));
    }
    Value::Object(provider)
}

pub(super) fn chat_finish(state: &Value, cap: usize) -> Result<Value> {
    let mut message = field(state, "message").clone();
    let stream_calls = nullable_array(field(state, "calls"))?;
    if !stream_calls.is_empty() {
        if stream_calls.iter().any(Value::is_null) {
            return Err(reject(
                "tool_call",
                "provider left a gap in tool call indices",
            ));
        }
        put(&mut message, "tool_calls", json!(stream_calls))?;
    }
    let stop = field(state, "stop");
    let mut calls = Vec::new();
    let mut malformed = serde_json::Map::new();
    let mut kept = Vec::new();
    for raw in nullable_array(field(&message, "tool_calls"))? {
        match parsed_call_entry(raw, field(state, "request"), stop, cap)? {
            ParsedCall::Drop => continue,
            ParsedCall::Truncated => {
                return chat_length_retry(
                    state,
                    "provider truncated tool call arguments at token limit",
                    cap,
                );
            }
            ParsedCall::Call {
                invocation,
                malformed: bad,
            } => {
                let mut sanitized = raw.clone();
                if let Some(bad) = bad {
                    let id = field(&invocation, "id")
                        .as_str()
                        .ok_or_else(|| failure("finish_contract"))?;
                    malformed.insert(id.into(), bad);
                    put(
                        sanitized
                            .get_mut("function")
                            .ok_or_else(|| failure("control_state_contract"))?,
                        "arguments",
                        json!("{}"),
                    )?;
                } else {
                    put(
                        sanitized
                            .get_mut("function")
                            .ok_or_else(|| failure("control_state_contract"))?,
                        "arguments",
                        json!(strings(field(&invocation, "arguments"), cap)?),
                    )?;
                }
                kept.push(sanitized);
                calls.push(invocation);
            }
        }
    }
    if message.get("tool_calls").is_some() {
        if kept.is_empty() {
            message
                .as_object_mut()
                .ok_or_else(|| failure("finish_contract"))?
                .remove("tool_calls");
        } else {
            put(&mut message, "tool_calls", json!(kept))?;
        }
    }
    let output = field(&message, "content");
    let output = if output.is_null() {
        ""
    } else {
        output.as_str().ok_or_else(|| {
            reject(
                "completion_content",
                "assistant content must be text or null",
            )
        })?
    };
    let mut refusal = field(&message, "refusal").clone();
    if refusal.is_null() && stop == "content_filter" {
        refusal = json!("provider refused the response")
    }
    if output.is_empty() && calls.is_empty() && refusal.is_null() {
        if stop == "length" {
            return chat_length_retry(
                state,
                "provider stopped before completing an admissible answer",
                cap,
            );
        }
        return Err(reject(
            "empty_response",
            "Chat Completions returned no text or tool call",
        ));
    }
    let usage = field(state, "usage");
    let mut metadata = field(state, "metadata").clone();
    put(&mut metadata, "usage", usage.clone())?;
    let provider = answer_provider(state, metadata);
    let mut response = json!({
        "output":output,"tool_calls":calls,"messages":[{"role":"opaque","provider":"openai.chat_completions/v1","value":message}],
        "input_tokens":required_usage(usage,"prompt_tokens")?,"output_tokens":required_usage(usage,"completion_tokens")?,
        "info":{"stop_reason":stop,"refusal":refusal,"structured_output":null,"provider":provider}
    });
    if !malformed.is_empty() {
        put(&mut response, "malformed_tool_calls", json!(malformed))?;
    }
    finish_response(state, response, cap, Provider::Chat)
}

fn responses_finish(state: &Value, cap: usize) -> Result<Value> {
    let response = field(state, "response");
    if !field(response, "error").is_null() || field(response, "status") == "failed" {
        return Err(super::responses::response_error(field(response, "error")));
    }
    let reason = field(field(response, "incomplete_details"), "reason");
    let prelim_stop = if reason == "max_output_tokens" {
        json!("length")
    } else {
        json!("stop")
    };
    let mut output = String::new();
    let mut refusal = Value::Null;
    let mut messages = Vec::new();
    let mut calls = Vec::new();
    let mut malformed = serde_json::Map::new();
    let mut assistant = false;
    let usage = field(response, "usage");
    for item in nullable_array(field(response, "output"))? {
        let mut retained = item.clone();
        match field(item, "type").as_str() {
            Some("message") => {
                if field(item, "role") != "assistant" {
                    return Err(reject(
                        "message_role",
                        "Responses output message is not an assistant turn",
                    ));
                }
                assistant = true;
                for part in nullable_array(field(item, "content"))? {
                    match field(part, "type").as_str() {
                        Some("output_text") => output.push_str(
                            field(part, "text")
                                .as_str()
                                .ok_or_else(|| failure("finish_contract"))?,
                        ),
                        Some("refusal") => {
                            refusal = json!(format!(
                                "{}{}",
                                refusal.as_str().unwrap_or(""),
                                field(part, "refusal")
                                    .as_str()
                                    .ok_or_else(|| failure("finish_contract"))?
                            ));
                        }
                        _ => {}
                    }
                }
            }
            Some("function_call") => {
                let raw = json!({"id":field(item,"call_id"),"function":{"name":field(item,"name"),"arguments":field(item,"arguments")}});
                match parsed_call_entry(&raw, field(state, "request"), &prelim_stop, cap)? {
                    ParsedCall::Drop => continue,
                    ParsedCall::Truncated => {
                        return length_retry(
                            state,
                            usage,
                            "provider truncated tool call arguments at token limit",
                            cap,
                            Provider::Responses,
                        );
                    }
                    ParsedCall::Call {
                        invocation,
                        malformed: bad,
                    } => {
                        if let Some(bad) = bad {
                            put(&mut retained, "arguments", json!("{}"))?;
                            malformed.insert(
                                field(&invocation, "id")
                                    .as_str()
                                    .ok_or_else(|| failure("finish_contract"))?
                                    .to_owned(),
                                bad,
                            );
                        } else {
                            put(
                                &mut retained,
                                "arguments",
                                json!(strings(field(&invocation, "arguments"), cap)?),
                            )?;
                        }
                        calls.push(invocation);
                    }
                }
            }
            _ => {}
        }
        messages.push(json!({"role":"opaque","provider":"openai.responses/v1","value":retained}));
    }
    if reason == "content_filter" && refusal.is_null() {
        refusal = json!("provider refused the response");
    }
    let stop = if reason == "max_output_tokens" {
        "length"
    } else if !refusal.is_null() || reason == "content_filter" {
        "content_filter"
    } else if !calls.is_empty() {
        "tool_calls"
    } else {
        "stop"
    };
    if stop == "length" && output.is_empty() && calls.is_empty() && refusal.is_null() {
        return length_retry(
            state,
            usage,
            "provider stopped before completing an admissible answer",
            cap,
            Provider::Responses,
        );
    }
    if !assistant && calls.is_empty() {
        return Err(reject(
            "empty_response",
            "Responses has neither an assistant message nor a local tool call",
        ));
    }
    if output.is_empty() && calls.is_empty() && refusal.is_null() {
        return Err(reject(
            "empty_response",
            "Responses returned no text or tool call",
        ));
    }
    let (input, generated) = usage_pair(usage, Provider::Responses)?;
    let mut answer = json!({"output":output,"tool_calls":calls,"messages":messages,"input_tokens":input,"output_tokens":generated,
         "info":{"stop_reason":stop,"refusal":refusal,"structured_output":null,"provider":answer_provider(state,response.clone())}});
    if !malformed.is_empty() {
        put(&mut answer, "malformed_tool_calls", json!(malformed))?;
    }
    finish_response(state, answer, cap, Provider::Responses)
}

fn messages_finish(state: &Value, cap: usize) -> Result<Value> {
    let message = field(state, "message");
    let s = field(field(state, "request"), "settings");
    let reason = field(message, "stop_reason");
    let usage = field(state, "usage");
    if reason == "pause_turn" && !nullable_array(field(s, "hosted_tools"))?.is_empty() {
        let rounds = count(state, "hosted_rounds", 0)?;
        if rounds >= count(s, "hosted_tool_rounds", 2)? {
            return Err(reject(
                "hosted_round_limit",
                "Messages hosted tool continuation reached its declared round limit",
            ));
        }
        let native = json!({"role":"opaque","provider":"anthropic.messages/v1","value":{"role":"assistant","content":field(message,"content")}});
        let mut next = retry_state(state)?;
        next.get_mut("trail")
            .and_then(Value::as_array_mut)
            .ok_or_else(|| failure("finish_contract"))?
            .push(native.clone());
        next.get_mut("request")
            .and_then(|v| v.get_mut("messages"))
            .and_then(Value::as_array_mut)
            .ok_or_else(|| failure("finish_contract"))?
            .push(native);
        put(
            &mut next,
            "hosted_rounds",
            json!(
                rounds
                    .checked_add(1)
                    .ok_or_else(|| failure("operation_limit"))?
            ),
        )?;
        next.as_object_mut()
            .ok_or_else(|| failure("finish_contract"))?
            .remove("length_retries_used");
        let (input, output) = usage_pair(usage, Provider::Messages)?;
        return Ok(
            json!({"next":exchange(next,cap,Provider::Messages)?,"input_tokens":input,"output_tokens":output}),
        );
    }
    let stop = match reason.as_str() {
        Some("max_tokens") => json!("length"),
        Some("tool_use") => json!("tool_calls"),
        Some("refusal") => json!("content_filter"),
        _ => reason.clone(),
    };
    let mut output = String::new();
    let mut calls = Vec::new();
    let mut malformed = serde_json::Map::new();
    let mut clean = Vec::new();
    for block in nullable_array(field(message, "content"))? {
        match field(block, "type").as_str() {
            Some("text") => {
                output.push_str(
                    field(block, "text")
                        .as_str()
                        .ok_or_else(|| failure("finish_contract"))?,
                );
                clean.push(block.clone());
            }
            Some("tool_use") => {
                let args = if let Some(raw) = block.get("_raw_arguments") {
                    raw.clone()
                } else if stop == "length"
                    && field(block, "_empty_argument_stream").as_bool() == Some(true)
                {
                    json!("")
                } else {
                    json!(strings(field(block, "input"), cap)?)
                };
                let raw = json!({"id":field(block,"id"),"function":{"name":field(block,"name"),"arguments":args}});
                match parsed_call_entry(&raw, field(state, "request"), &stop, cap)? {
                    ParsedCall::Drop => continue,
                    ParsedCall::Truncated => {
                        return length_retry(
                            state,
                            usage,
                            "provider truncated tool call arguments at token limit",
                            cap,
                            Provider::Messages,
                        );
                    }
                    ParsedCall::Call {
                        invocation,
                        malformed: bad,
                    } => {
                        let mut item = block.clone();
                        let map = item
                            .as_object_mut()
                            .ok_or_else(|| failure("finish_contract"))?;
                        map.remove("_raw_arguments");
                        map.remove("_empty_argument_stream");
                        put(&mut item, "input", field(&invocation, "arguments").clone())?;
                        clean.push(item);
                        if let Some(bad) = bad {
                            malformed.insert(
                                field(&invocation, "id")
                                    .as_str()
                                    .ok_or_else(|| failure("finish_contract"))?
                                    .to_owned(),
                                bad,
                            );
                        }
                        calls.push(invocation);
                    }
                }
            }
            _ => clean.push(block.clone()),
        }
    }
    let refusal = if reason == "refusal" {
        json!("provider refused the response")
    } else {
        Value::Null
    };
    if output.is_empty() && calls.is_empty() && refusal.is_null() {
        if stop == "length" {
            return length_retry(
                state,
                usage,
                "provider stopped before completing an admissible answer",
                cap,
                Provider::Messages,
            );
        }
        return Err(reject(
            "empty_response",
            "Messages returned no text or tool call",
        ));
    }
    let mut metadata = message.clone();
    put(&mut metadata, "content", json!(clean))?;
    put(&mut metadata, "usage", usage.clone())?;
    let (input, generated) = usage_pair(usage, Provider::Messages)?;
    let mut answer = json!({"output":output,"tool_calls":calls,"messages":[{"role":"opaque","provider":"anthropic.messages/v1","value":{"role":"assistant","content":clean}}],
        "input_tokens":input,"output_tokens":generated,"info":{"stop_reason":stop,"refusal":refusal,"structured_output":null,"provider":answer_provider(state,metadata)}});
    if !malformed.is_empty() {
        put(&mut answer, "malformed_tool_calls", json!(malformed))?;
    }
    finish_response(state, answer, cap, Provider::Messages)
}

// Only the installed native control reaches this envelope. Separately preserve
// a validated, explicit provider usage observation if semantic acceptance fails.
// A provider's arbitrary failure details never grant ledger authority.
fn native_terminal(state: &Value, provider: Provider) -> Result<()> {
    let invalid = || {
        reject(
            "completion_terminal",
            "provider response has a missing, invalid or conflicting completion terminal state",
        )
    };
    let conflict = || {
        reject(
            "refusal_tool_conflict",
            "provider refusal cannot authorize local tool dispatch",
        )
    };
    match provider {
        Provider::Chat => {
            let stop = field(state, "stop");
            if !matches!(
                stop.as_str(),
                Some("stop" | "tool_calls" | "length" | "content_filter")
            ) {
                return Err(invalid());
            }
            let message = field(state, "message");
            let calls = !nullable_array(field(state, "calls"))?.is_empty()
                || !nullable_array(field(message, "tool_calls"))?.is_empty();
            if calls && (stop == "content_filter" || !field(message, "refusal").is_null()) {
                return Err(conflict());
            }
        }
        Provider::Responses => {
            let response = field(state, "response");
            if field(state, "_native_terminal_invalid_items") == true {
                return Err(reject(
                    "truncated_stream",
                    "Responses has incomplete or missing output items",
                ));
            }
            if field(response, "status") == "failed" || !field(response, "error").is_null() {
                return Err(super::responses::response_error(field(response, "error")));
            }
            let status = field(response, "status");
            if status == "cancelled" {
                return Err(reject(
                    "response_cancelled",
                    "Responses provider cancelled the completion",
                ));
            }
            let reason = field(field(response, "incomplete_details"), "reason");
            let event = field(state, "_native_terminal_event").as_str();
            if !matches!(
                (status.as_str(), reason.as_str()),
                (Some("completed"), None)
                    | (
                        Some("incomplete"),
                        Some("max_output_tokens" | "content_filter")
                    )
            ) || event.is_some_and(|e| {
                !matches!(
                    (e, status.as_str()),
                    ("response.completed", Some("completed"))
                        | ("response.incomplete", Some("incomplete"))
                )
            }) {
                return Err(invalid());
            }
            let items = nullable_array(field(response, "output"))?;
            let refused = reason == "content_filter"
                || items.iter().any(|item| {
                    field(item, "content").as_array().is_some_and(|parts| {
                        parts.iter().any(|part| field(part, "type") == "refusal")
                    })
                });
            if refused
                && items
                    .iter()
                    .any(|item| field(item, "type") == "function_call")
            {
                return Err(conflict());
            }
        }
        Provider::Messages => {
            let message = field(state, "message");
            if field(state, "_native_terminal_open_block") == true {
                return Err(reject(
                    "truncated_stream",
                    "Messages left a content block open",
                ));
            }
            let stop = field(message, "stop_reason");
            if !matches!(
                stop.as_str(),
                Some(
                    "end_turn"
                        | "max_tokens"
                        | "stop_sequence"
                        | "tool_use"
                        | "pause_turn"
                        | "refusal"
                )
            ) {
                return Err(invalid());
            }
            if stop == "pause_turn"
                && nullable_array(field(
                    field(field(state, "request"), "settings"),
                    "hosted_tools",
                ))?
                .is_empty()
            {
                return Err(invalid());
            }
            if stop == "refusal"
                && nullable_array(field(message, "content"))?
                    .iter()
                    .any(|part| field(part, "type") == "tool_use")
            {
                return Err(conflict());
            }
        }
    }
    Ok(())
}

fn finish_observed(state: &Value, cap: usize, provider: Provider) -> Result<Value> {
    let usage = match provider {
        Provider::Responses => {
            let response = field(state, "response");
            // Nonterminal snapshots may contain provisional usage, not a final receipt.
            matches!(
                field(response, "status").as_str(),
                Some("completed" | "incomplete" | "failed" | "cancelled")
            )
            .then(|| field(response, "usage"))
        }
        Provider::Messages => {
            // message_start usage is not terminal output usage. JSON responses
            // and final usage-bearing message_delta mark this independently.
            (field(state, "_native_terminal_usage") == true).then(|| field(state, "usage"))
        }
        Provider::Chat => Some(field(state, "usage")),
    }
    .and_then(|usage| usage_pair(usage, provider).ok())
    .filter(|(input, output)| input.checked_add(*output).is_some());
    let result = native_terminal(state, provider).and_then(|()| {
        if provider == Provider::Messages && usage.is_none() {
            return Err(reject(
                "usage_unavailable",
                "Messages completion is missing final token usage",
            ));
        }
        match provider {
            Provider::Chat => chat_finish(state, cap),
            Provider::Responses => responses_finish(state, cap),
            Provider::Messages => messages_finish(state, cap),
        }
    });
    let mut result = match result {
        Ok(value) => value,
        Err(nofy_agent_runtime::Error::ModelFailure(failure)) => json!({"native_failure":failure}),
        Err(error) => return Err(error),
    };
    if let Some((input_tokens, output_tokens)) = usage {
        put(
            &mut result,
            "observed_usage",
            json!({"input_tokens":input_tokens,"output_tokens":output_tokens}),
        )?;
    }
    Ok(result)
}

pub(super) fn evaluate(input: &Value, cap: usize, provider: Provider) -> Result<Value> {
    match field(input, "phase").as_str() {
        Some("admit") => admit(input, provider),
        Some("request") => request(input, cap, provider),
        Some("http_error") => http_error(input, cap, provider),
        Some("finish_observed") => finish_observed(field(input, "state"), cap, provider),
        Some("finish") => {
            let state = field(input, "state");
            match provider {
                Provider::Chat => chat_finish(state, cap),
                Provider::Responses => responses_finish(state, cap),
                Provider::Messages => messages_finish(state, cap),
            }
        }
        Some("native_epoch") if provider == Provider::Chat => Ok(chat_native_epoch(input)),
        _ => Err(reject("phase", "unknown model protocol phase")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{
        native::NativeCodec,
        program::{Compiled, Limits, Protocol},
    };
    use nofy_agent_runtime::Error;
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn malformed_native_control_state_returns_error_instead_of_panicking() {
        // IndexMut used to panic on a scalar metadata or assistant message.
        let state = json!({
            "request":{"settings":{}},
            "message":{"role":"assistant","content":"valid output"},
            "calls":[],
            "metadata":42,
            "usage":{"prompt_tokens":1,"completion_tokens":1},
            "stop":"stop",
            "trail":[]
        });
        for bad in [
            state,
            json!({"message":false,"calls":[{"id":"call","function":{"name":"read","arguments":"{}"}}]}),
        ] {
            let error = chat_finish(&bad, 65536).unwrap_err();
            assert!(
                matches!(error, Error::ModelFailure(ref f) if f.code.as_deref() == Some("control_state_contract")),
                "{error:?}"
            );
        }
        let wrong_request = json!({"request":{"settings":{"completion_length_retries":1},"messages":false},
            "trail":[],"attempt":0,"admission":{}});
        assert!(
            length_retry_counted(&wrong_request, 1, 1, "length", 65536, Provider::Chat).is_err()
        );
    }

    #[test]
    fn full_native_structured_providers_match_legacy_control() {
        let common = include_str!("../../../../../modules/models/chat-completions/common.rhai");
        for (old_codec, new_codec, source, provider) in [
            (
                NativeCodec::ResponsesV1,
                NativeCodec::ResponsesV2,
                include_str!("../../../../../modules/models/responses/responses.rhai"),
                Provider::Responses,
            ),
            (
                NativeCodec::MessagesV2,
                NativeCodec::MessagesV3,
                include_str!("../../../../../modules/models/messages/messages.rhai"),
                Provider::Messages,
            ),
        ] {
            let protocol = Protocol {
                source: format!("{common}\n{source}\n"),
                native_codec: Some(old_codec),
                capabilities: Default::default(),
                native_epoch: false,
                request_message_projection: true,
                media_navigation: true,
                native_wire_input: true,
                stream_retained_keys: vec!["request".into(), "trail".into()],
                limits: Limits {
                    max_requests: 8,
                    ..Default::default()
                },
            };
            let old = Compiled::new(Arc::new(protocol.clone())).unwrap();
            let new = Compiled::new(Arc::new(Protocol {
                source: String::new(),
                native_codec: Some(new_codec),
                ..protocol
            }))
            .unwrap();
            let cap = 4 * 1024 * 1024;
            let eval = |c: &Compiled, input: Value| {
                c.evaluate(input, 0, cap, CancellationToken::new())
                    .map(|x| x.value)
            };
            let compare = |input: Value| {
                let a = eval(&old, input.clone());
                let b = eval(&new, input.clone());
                match (a, b) {
                    (Ok(a), Ok(b)) => assert_eq!(a, b, "{new_codec:?} {} {input}", input["phase"]),
                    (Err(Error::ModelFailure(a)), Err(Error::ModelFailure(b))) => assert_eq!(
                        serde_json::to_value(a).unwrap(),
                        serde_json::to_value(b).unwrap(),
                        "{new_codec:?} {} {input}",
                        input["phase"]
                    ),
                    (a, b) => panic!("{new_codec:?} {} differs: {a:?} {b:?}", input["phase"]),
                }
            };
            let tool = json!({"type":"function","function":{"name":"inspect","description":"check","parameters":{"type":"object","properties":{"path":{"type":"string"}}}}});
            let schema = json!({"type":"object","properties":{"answer":{"type":"string"}},"required":["answer"],"additionalProperties":false});
            let hosted = if provider == Provider::Responses {
                json!([{"type":"web_search"}])
            } else {
                json!([{"type":"web_search_20250305","name":"web_search"}])
            };
            let base = |settings: Value| json!({"messages":[],"tools":[tool],"settings":settings});
            for settings in [
                json!({}),
                json!({"stream":false,"temperature":0.7,"top_p":0.8,"reasoning_effort":"xhigh","max_output_tokens":100}),
                json!({"strict_tools":"prefer","json_schema":schema,"structured_output_retries":2,"completion_length_retries":1}),
                json!({"json_schema":true,"structured_output_fallback":"prompt","tool_choice":"none"}),
                json!({"json_schema":schema,"tool_choice":{"function":"inspect"}}),
                json!({"hosted_tools":hosted,"tool_choice":"required","hosted_tool_rounds":2}),
                json!({"reasoning_summary":"auto","prompt_cache_key":"cache"}),
                json!({"cache_prompt":true}),
                json!({"structured_output_retries":1}),
                json!({"tool_choice":{"function":"unknown"}}),
            ] {
                let req = base(settings);
                let input = json!({"phase":"admit","model":"m","request":req,"endpoint_limits":{"max_output_tokens":200},"max_requests":8});
                compare(input.clone());
                if let Ok(admission) = eval(&old, input) {
                    let request = json!({"phase":"request","model":"m","request":req,"admission":admission,"request_message_projection":true});
                    compare(request.clone());
                    let exchange = eval(&old, request).unwrap();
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
            let state = |settings: Value, body: Value, stop: &str| {
                let mut st=eval(&old,json!({"phase":"request","model":"m","request":base(settings),"admission":{"max_requests":8,"max_output_tokens":100},"request_message_projection":true})).unwrap()["state"].clone();
                if provider == Provider::Responses {
                    st["response"] = json!({"output":body,"status":"completed","usage":{"input_tokens":12,"output_tokens":4}});
                    if stop == "length" {
                        st["response"]["incomplete_details"] =
                            json!({"reason":"max_output_tokens"});
                    }
                    if stop == "failed" {
                        st["response"]["status"] = json!("failed");
                        st["response"]["error"] = json!({"code":"server_error"});
                    }
                } else {
                    st["message"] = json!({"role":"assistant","content":body,"stop_reason":stop});
                    st["usage"] = json!({"input_tokens":12,"output_tokens":4,"cache_creation_input_tokens":2,"cache_read_input_tokens":3});
                }
                st
            };
            let text = |text: &str| {
                if provider == Provider::Responses {
                    json!([{"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}])
                } else {
                    json!([{"type":"text","text":text}])
                }
            };
            let tool_result = |raw: &str| {
                if provider == Provider::Responses {
                    json!([{"type":"function_call","call_id":"c","name":"inspect","arguments":raw}])
                } else {
                    json!([{"type":"tool_use","id":"c","name":"inspect","input":{},"_raw_arguments":raw}])
                }
            };
            let normal_stop = if provider == Provider::Responses {
                "stop"
            } else {
                "end_turn"
            };
            let length_stop = if provider == Provider::Responses {
                "length"
            } else {
                "max_tokens"
            };
            let call_stop = if provider == Provider::Responses {
                "tool_calls"
            } else {
                "tool_use"
            };
            for terminal in [
                state(json!({}), text("ok"), normal_stop),
                state(
                    json!({"json_schema":schema}),
                    text(r#"{"answer":"ok"}"#),
                    length_stop,
                ),
                state(json!({"json_schema":schema}), text("bad"), normal_stop),
                state(
                    json!({"completion_length_retries":1}),
                    text("partial"),
                    length_stop,
                ),
                state(
                    json!({}),
                    tool_result(r#"{"n":18446744073709551615}"#),
                    call_stop,
                ),
                state(json!({}), tool_result(r#"{"n":"#), call_stop),
                state(
                    json!({"completion_length_retries":1}),
                    tool_result(r#"{"n":"#),
                    length_stop,
                ),
            ] {
                compare(json!({"phase":"finish","state":terminal}));
            }
            if provider == Provider::Responses {
                compare(json!({"phase":"finish","state":state(json!({}),json!([]),"failed")}));
                compare(
                    json!({"phase":"finish","state":state(json!({}),json!([{"type":"message","role":"assistant","content":[{"type":"refusal","refusal":"no"}]}]),"stop")}),
                );
            } else {
                compare(
                    json!({"phase":"finish","state":state(json!({"hosted_tools":hosted,"hosted_tool_rounds":2}),json!([{"type":"server_tool_use","id":"s","name":"web_search","input":{}}]),"pause_turn")}),
                );
                compare(json!({"phase":"finish","state":state(json!({}),json!([]),"refusal")}));
            }
            compare(json!({"phase":"unrecognized"}));
        }
    }
}
