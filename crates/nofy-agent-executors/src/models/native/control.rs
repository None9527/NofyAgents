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
    if messages.len() != 1 {
        return Value::Null;
    }
    let message = &messages[0];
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

pub(super) fn chat_request(input: &Value, cap: usize) -> Result<Value> {
    if field(input, "request_message_projection").as_bool() != Some(true) {
        return Err(failure("request_message_projection_contract"));
    }
    chat_exchange(
        json!({
            "model":field(input,"model"),"request":field(input,"request"),
            "trail":[],"attempt":0,"admission":field(input,"admission"),
            "strict_tools_disabled":false,"structured_format_disabled":false,"deferred_messages":true,
        }),
        cap,
    )
}

fn strings(value: &Value, cap: usize) -> Result<String> {
    String::from_utf8(crate::models::encoded(value, cap)?).map_err(|_| failure("invalid_utf8"))
}

fn chat_exchange(mut state: Value, cap: usize) -> Result<Value> {
    let request = field(&state, "request");
    let s = field(request, "settings");
    let tools = nullable_array(field(request, "tools"))?;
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
    let mut messages = nullable_array(field(request, "messages"))?.to_vec();
    let mut body = json!({"model":field(&state,"model"),"stream":streaming});
    if streaming {
        body["stream_options"] = json!({"include_usage":true});
    }
    if !tools.is_empty() {
        let mode = setting(s, "strict_tools", "off");
        if mode == "off" || strict_disabled {
            body["tools"] = json!(tools);
        } else {
            let mut wire_tools = Vec::with_capacity(tools.len());
            for tool in tools {
                let f = field(tool, "function");
                let schema = field(f, "parameters");
                let strict = schema_strict(schema)?;
                if strict.is_none() && mode == "require" {
                    return Err(reject(
                        "strict_tool_schema",
                        &format!(
                            "tool schema cannot be expressed in strict mode: {}",
                            field(f, "name").as_str().unwrap_or("")
                        ),
                    ));
                }
                let is_strict = strict.is_some();
                let mut func = json!({"name":field(f,"name"),"parameters":strict.unwrap_or_else(||schema.clone())});
                if !field(f, "description").is_null() {
                    func["description"] = field(f, "description").clone();
                }
                if is_strict {
                    func["strict"] = json!(true);
                }
                wire_tools.push(json!({"type":"function","function":func}));
            }
            body["tools"] = json!(wire_tools);
        }
    }
    let output = field(s, "max_output_tokens");
    let output = if output.is_null() {
        field(field(&state, "admission"), "max_output_tokens")
    } else {
        output
    };
    if !output.is_null() {
        body["max_completion_tokens"] = output.clone();
    }
    for key in ["temperature", "top_p", "reasoning_effort"] {
        if !field(s, key).is_null() {
            body[key] = field(s, key).clone();
        }
    }
    let choice = field(s, "tool_choice");
    if !choice.is_null() {
        body["tool_choice"] = if choice.is_object() {
            json!({"type":"function","function":{"name":field(choice,"function")}})
        } else {
            choice.clone()
        };
    }
    let schema = field(s, "json_schema");
    if !schema.is_null() {
        if format_disabled {
            let prompt = if schema == true {
                "Return the final answer as valid JSON.".into()
            } else {
                format!(
                    "Return the final answer as valid JSON matching this JSON Schema (no surrounding prose): {}",
                    strings(schema, cap)?
                )
            };
            messages.push(json!({"role":"system","content":prompt}));
        } else {
            messages.push(json!({"role":"system","content":"Return the final answer as JSON matching its declared schema."}));
            body["response_format"] = if schema == true {
                json!({"type":"json_object"})
            } else {
                let strict = schema_strict(schema)?;
                json!({"type":"json_schema","json_schema":{"name":"answer","strict":strict.is_some(),"schema":strict.unwrap_or_else(||schema.clone())}})
            };
        }
    }
    state["strict_tools_disabled"] = json!(strict_disabled);
    state["structured_format_disabled"] = json!(format_disabled);
    state["message"] = json!({"role":"assistant","content":""});
    state["calls"] = json!([]);
    state["usage"] = json!({});
    state["metadata"] = json!({});
    state["stop"] = Value::Null;
    state["seen"] = json!(false);
    Ok(
        json!({"path":"chat/completions","body":body,"mode":if streaming{"sse"}else{"json"},"state":state,"project_messages":messages}),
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

pub(super) fn chat_http_error(input: &Value, cap: usize) -> Result<Value> {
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
        if !field(s, "json_schema").is_null()
            && has_tools(request)?
            && setting(s, "structured_output_fallback", "auto") == "auto"
            && !format_off
            && matches!(status, 400 | 422)
            && mentions_format
            && mentions_conflict
        {
            let mut next = retry_state(state)?;
            next["structured_format_disabled"] = json!(true);
            return Ok(json!({"next":chat_exchange(next,cap)?,"input_tokens":0,"output_tokens":0}));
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
            next["strict_tools_disabled"] = json!(true);
            return Ok(json!({"next":chat_exchange(next,cap)?,"input_tokens":0,"output_tokens":0}));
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
    next["request"]["messages"].as_array_mut().ok_or_else(||failure("request_contract"))?.push(json!({
        "role":"user","content":"The previous response exceeded the output limit and was discarded before any local tool call executed. Produce a shorter complete response. If tools are needed, emit only one complete small local tool call at a time; do not batch large edits or repeat reasoning."
    }));
    next["length_retries_used"] = json!(
        used.checked_add(1)
            .ok_or_else(|| failure("operation_limit"))?
    );
    Ok(
        json!({"next":chat_exchange(next,cap)?,"input_tokens":input,"output_tokens":output,"retry_reason":"completion_length"}),
    )
}
fn chat_length_retry(state: &Value, message: &str, cap: usize) -> Result<Value> {
    let usage = field(state, "usage");
    let (Ok(input), Ok(output)) = (
        required_usage(usage, "prompt_tokens"),
        required_usage(usage, "completion_tokens"),
    ) else {
        return Err(reject(
            "completion_length",
            "provider response truncated without confirmed usage; not retried",
        ));
    };
    length_retry_counted(state, input, output, message, cap)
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
fn finish_chat(state: &Value, mut response: Value, cap: usize) -> Result<Value> {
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
                    response["output"] = json!(strings(&value, cap)?);
                    response["info"]["structured_output"] = value.clone();
                    response["tool_calls"] = json!([]);
                    response
                        .as_object_mut()
                        .ok_or_else(|| failure("finish_contract"))?
                        .remove("malformed_tool_calls");
                    if let Some(id) = final_id {
                        response["messages"].as_array_mut().ok_or_else(||failure("finish_contract"))?.push(json!({"role":"tool","call_id":id,"content":{"structured_output":value},"is_error":false}));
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
        let mut repair = response["messages"]
            .as_array()
            .ok_or_else(|| failure("finish_contract"))?
            .clone();
        for call in nullable_array(field(&response, "tool_calls"))? {
            repair.push(json!({"role":"tool","call_id":field(call,"id"),"content":format!("Not executed: invalid structured finalization. {error}"),"is_error":true}));
        }
        repair.push(json!({"role":"user","content":format!("Correct the final answer to match the declared JSON Schema. {error}. No tool in an invalid finalization batch was executed.")}));
        let mut next = retry_state(state)?;
        next["trail"]
            .as_array_mut()
            .ok_or_else(|| failure("finish_contract"))?
            .extend(repair.iter().cloned());
        next["request"]["messages"]
            .as_array_mut()
            .ok_or_else(|| failure("finish_contract"))?
            .extend(repair);
        next["attempt"] = json!(
            attempt
                .checked_add(1)
                .ok_or_else(|| failure("operation_limit"))?
        );
        return Ok(
            json!({"next":chat_exchange(next,cap)?,"input_tokens":in_tokens,"output_tokens":out_tokens}),
        );
    }
    let mut messages = nullable_array(field(state, "trail"))?.to_vec();
    messages.append(
        response["messages"]
            .as_array_mut()
            .ok_or_else(|| failure("finish_contract"))?,
    );
    response["messages"] = json!(messages);
    let used = count(state, "length_retries_used", 0)?;
    if used > 0 {
        response["info"]["provider"]["completion_length_retries_used"] = json!(used);
    }
    Ok(json!({"response":response}))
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
        message["tool_calls"] = json!(stream_calls);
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
                    sanitized["function"]["arguments"] = json!("{}");
                } else {
                    sanitized["function"]["arguments"] =
                        json!(strings(field(&invocation, "arguments"), cap)?);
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
            message["tool_calls"] = json!(kept);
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
    metadata["usage"] = usage.clone();
    let mut provider =
        json!({"native":metadata,"structured_output_repairs":field(state,"attempt")});
    if field(state, "strict_tools_disabled").as_bool() == Some(true) {
        provider["strict_tools_fallback"] = json!(true);
    }
    if field(state, "structured_format_disabled").as_bool() == Some(true) {
        provider["structured_format_fallback"] = json!(true);
    }
    let mut response = json!({
        "output":output,"tool_calls":calls,"messages":[{"role":"opaque","provider":"openai.chat_completions/v1","value":message}],
        "input_tokens":required_usage(usage,"prompt_tokens")?,"output_tokens":required_usage(usage,"completion_tokens")?,
        "info":{"stop_reason":stop,"refusal":refusal,"structured_output":null,"provider":provider}
    });
    if !malformed.is_empty() {
        response["malformed_tool_calls"] = json!(malformed);
    }
    finish_chat(state, response, cap)
}

pub(super) fn evaluate_chat(input: &Value, cap: usize) -> Result<Value> {
    match field(input, "phase").as_str() {
        Some("admit") => admit(input, Provider::Chat),
        Some("request") => chat_request(input, cap),
        Some("http_error") => chat_http_error(input, cap),
        Some("finish") => chat_finish(field(input, "state"), cap),
        Some("native_epoch") => Ok(chat_native_epoch(input)),
        _ => Err(reject("phase", "unknown model protocol phase")),
    }
}
