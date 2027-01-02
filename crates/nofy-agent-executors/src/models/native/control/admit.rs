use super::super::value::{Result, field, nullable_array, reject};
use super::{Provider, count, has_tools, schema_strict, setting};
use crate::models::{count_encoded, failure};
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// The provider-specific admission decisions are common to the official
/// protocols; the real transport still enforces the returned admission.
pub(in super::super) fn admit(input: &Value, provider: Provider) -> Result<Value> {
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
pub(in super::super) fn chat_native_epoch(input: &Value) -> Value {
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
