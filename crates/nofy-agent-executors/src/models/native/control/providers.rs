use super::super::responses;
use super::super::value::{Result, field, nullable_array, reject};
use super::finish::{
    ParsedCall, chat_length_retry, finish_response, length_retry, parsed_call_entry,
    required_usage, usage_pair,
};
use super::request::exchange;
use super::{Provider, answer_provider, count, put, retry_state, strings};
use crate::models::failure;
use serde_json::{Value, json};

pub(in super::super) fn chat_finish(state: &Value, cap: usize) -> Result<Value> {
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

pub(super) fn responses_finish(state: &Value, cap: usize) -> Result<Value> {
    let response = field(state, "response");
    if !field(response, "error").is_null() || field(response, "status") == "failed" {
        return Err(responses::response_error(field(response, "error")));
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

pub(super) fn messages_finish(state: &Value, cap: usize) -> Result<Value> {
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
pub(super) fn native_terminal(state: &Value, provider: Provider) -> Result<()> {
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
                return Err(responses::response_error(field(response, "error")));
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
