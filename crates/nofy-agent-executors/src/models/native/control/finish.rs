use super::super::value::{Result, field, nullable_array, reject};
use super::providers::{chat_finish, messages_finish, native_terminal, responses_finish};
use super::request::exchange;
use super::{Provider, count, put, retry_state, setting, strings};
use crate::models::{count_encoded, failure, json_resilience};
use serde_json::{Value, json};

pub(super) fn required_usage(usage: &Value, key: &str) -> Result<u64> {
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
pub(super) fn length_stop(stop: &Value) -> bool {
    matches!(
        stop.as_str(),
        Some("length" | "max_tokens" | "max_output_tokens")
    )
}
pub(super) fn length_retry_counted(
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
pub(super) fn usage_pair(usage: &Value, provider: Provider) -> Result<(u64, u64)> {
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

pub(super) fn length_retry(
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
pub(super) fn chat_length_retry(state: &Value, message: &str, cap: usize) -> Result<Value> {
    length_retry(state, field(state, "usage"), message, cap, Provider::Chat)
}

pub(super) enum ParsedCall {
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
pub(super) fn parsed_call_entry(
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
pub(super) fn finish_response(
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

pub(super) fn finish_observed(state: &Value, cap: usize, provider: Provider) -> Result<Value> {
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
