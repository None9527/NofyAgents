//! Versioned native control for the official Chat Completions protocol.
//! The existing native reducer owns provider frames; transport and governance
//! retain all effect/usage authority. No script VM or host I/O here.
use super::value::{Result, field, nullable_array, reject};
use crate::models::{count_encoded, failure, json_resilience};
use serde_json::{Value, json};
mod admit;
mod finish;
mod providers;
mod request;

pub(super) use admit::{admit, chat_native_epoch};
use finish::finish_observed;
#[cfg(test)]
use finish::length_retry_counted;
#[cfg(test)]
use providers::chat_finish;
use request::{http_error, request};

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

fn strings(value: &Value, cap: usize) -> Result<String> {
    String::from_utf8(crate::models::encoded(value, cap)?).map_err(|_| failure("invalid_utf8"))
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

pub(super) fn evaluate(input: &Value, cap: usize, provider: Provider) -> Result<Value> {
    match field(input, "phase").as_str() {
        Some("admit") => admit(input, provider),
        Some("request") => request(input, cap, provider),
        Some("http_error") => http_error(input, cap, provider),
        Some("finish") => finish_observed(field(input, "state"), cap, provider),
        Some("native_epoch") if provider == Provider::Chat => Ok(chat_native_epoch(input)),
        _ => Err(reject("phase", "unknown model protocol phase")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nofy_agent_runtime::Error;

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
    fn native_structured_terminal_validates_usage_and_refusal() {
        for (provider, state) in [
            (
                Provider::Responses,
                json!({"request":{"settings":{}},"response":{"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}],"usage":{"input_tokens":12,"output_tokens":4}},"trail":[],"attempt":0}),
            ),
            (
                Provider::Messages,
                json!({"request":{"settings":{}},"message":{"role":"assistant","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn"},"usage":{"input_tokens":12,"output_tokens":4},"_native_terminal_usage":true,"trail":[],"attempt":0}),
            ),
        ] {
            let actual = finish_observed(&state, 65536, provider).unwrap();
            assert_eq!(actual["response"]["output"], "ok");
            assert_eq!(
                actual["observed_usage"],
                json!({"input_tokens":12,"output_tokens":4})
            );
            assert!(actual.get("native_failure").is_none());
        }
    }
}
