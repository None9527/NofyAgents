//! Native request-message data plane for the Responses and Messages adapters.
use super::{
    chat_request::{image_url, list, string, tool_parts},
    value::{canonical_json_string, field, measure, measure_wire, reject},
};
use crate::models::failure;
use nofy_agent_runtime::Error;
use serde_json::{Value, json};
type Result<T> = std::result::Result<T, Error>;

fn opaque_valid(message: &Value, codec: super::NativeCodec) -> bool {
    let value = field(message, "value");
    match codec {
        super::NativeCodec::ResponsesV2 => {
            field(message, "provider").as_str() == Some("openai.responses/v1")
                && value.is_object()
                && field(value, "type").is_string()
        }
        super::NativeCodec::MessagesV3 => {
            field(message, "provider").as_str() == Some("anthropic.messages/v1")
                && value.as_object().is_some_and(|m| m.len() == 2)
                && field(value, "role").as_str() == Some("assistant")
                && field(value, "content").is_array()
        }
        _ => false,
    }
}
pub(super) fn history(input: &Value, codec: super::NativeCodec) -> Result<Value> {
    Ok(Value::Bool(list(field(input, "messages"))?.iter().all(
        |m| field(m, "role").as_str() != Some("opaque") || opaque_valid(m, codec),
    )))
}
fn response_image(url: &str) -> Result<Value> {
    Ok(json!({"type":"input_image","image_url":image_url(url)?}))
}
fn message_image(url: &str) -> Result<Value> {
    let url = image_url(url)?;
    if url.starts_with("data:") {
        let mut parts = url.split(',');
        let header = parts.next().unwrap_or("");
        let data = parts.next().unwrap_or("");
        if !header.ends_with(";base64") || data.is_empty() || parts.next().is_some() {
            return Err(reject(
                "image_input",
                "Messages image data URI requires a base64 payload",
            ));
        }
        let mime = header
            .strip_prefix("data:")
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("");
        Ok(json!({"type":"image","source":{"type":"base64","media_type":mime,"data":data}}))
    } else {
        Ok(json!({"type":"image","source":{"type":"url","url":url}}))
    }
}
fn user_parts(
    content: &Value,
    image: fn(&str) -> Result<Value>,
    text_type: &str,
) -> Result<Vec<Value>> {
    list(content)?
        .iter()
        .map(|part| match field(part, "type").as_str() {
            Some("text") => Ok(json!({"type":text_type,"text":field(part,"text")})),
            Some("image") => image(string(field(part, "url"))?),
            _ => Err(reject("input_part", "unsupported canonical input part")),
        })
        .collect()
}
pub(super) fn render(
    input: &Value,
    cap: usize,
    codec: super::NativeCodec,
    native_wire: bool,
) -> Result<Value> {
    let measure = if native_wire { measure_wire } else { measure };
    measure(input, cap)?;
    let mut result = Vec::new();
    let mut remaining = cap.saturating_sub(2);
    for message in list(field(input, "messages"))? {
        let mut push = |item: Value| -> Result<()> {
            let size = crate::models::count_encoded_size(&item, cap)?
                .saturating_add(usize::from(!result.is_empty()));
            remaining = remaining
                .checked_sub(size)
                .ok_or_else(|| failure("json_byte_limit"))?;
            if result.len() >= 16384 {
                return Err(failure("json_array_limit"));
            }
            result.push(item);
            Ok(())
        };
        let content = field(message, "content");
        let role = field(message, "role").as_str().unwrap_or("");
        if role == "opaque" && !opaque_valid(message, codec) {
            let msg = if codec == super::NativeCodec::ResponsesV2 {
                "Responses requires explicit conversion of foreign native history"
            } else {
                "Messages requires explicit conversion of foreign native history"
            };
            return Err(reject("opaque_history", msg));
        }
        if codec == super::NativeCodec::ResponsesV2 {
            match role {
                "opaque" => push(field(message, "value").clone())?,
                "system" | "user" => push(json!({"role":role,"content":content}))?,
                "user_parts" => push(
                    json!({"role":"user","content":user_parts(content,response_image,"input_text")?}),
                )?,
                "assistant" => {
                    if content.as_str() != Some("") {
                        push(json!({"role":"assistant","content":content}))?;
                    }
                    for call in list(field(message, "tool_calls"))? {
                        push(
                            json!({"type":"function_call","call_id":field(call,"id"),"name":field(call,"name"),"arguments":canonical_json_string(field(call,"arguments"),cap)?}),
                        )?;
                    }
                }
                "tool" => {
                    let (mut text, images, is_error) = tool_parts(message, cap)?;
                    if is_error {
                        text.insert_str(0, "Tool error: ");
                    }
                    push(
                        json!({"type":"function_call_output","call_id":field(message,"call_id"),"output":text}),
                    )?;
                    if !images.is_empty() {
                        let images = images
                            .iter()
                            .map(|u| response_image(u))
                            .collect::<Result<Vec<_>>>()?;
                        push(json!({"role":"user","content":images}))?;
                    }
                }
                _ => return Err(reject("message_role", "unsupported canonical message role")),
            }
        } else {
            let (role, blocks) = match role {
                "system" | "user" => (role, vec![json!({"type":"text","text":content})]),
                "user_parts" => ("user", user_parts(content, message_image, "text")?),
                "assistant" => {
                    let mut blocks = Vec::new();
                    if content.as_str() != Some("") {
                        blocks.push(json!({"type":"text","text":content}));
                    }
                    for call in list(field(message, "tool_calls"))? {
                        blocks.push(json!({"type":"tool_use","id":field(call,"id"),"name":field(call,"name"),"input":field(call,"arguments")}));
                    }
                    ("assistant", blocks)
                }
                "opaque" => (
                    "assistant",
                    list(field(field(message, "value"), "content"))?.to_vec(),
                ),
                "tool" => {
                    let (text, images, is_error) = tool_parts(message, cap)?;
                    let mut parts = vec![json!({"type":"text","text":text})];
                    for url in images {
                        parts.push(message_image(&url)?);
                    }
                    (
                        "user",
                        vec![
                            json!({"type":"tool_result","tool_use_id":field(message,"call_id"),"content":parts,"is_error":is_error}),
                        ],
                    )
                }
                _ => return Err(reject("message_role", "unsupported canonical message role")),
            };
            if !blocks.is_empty() {
                push(json!({"role":role,"content":blocks}))?;
            }
        }
    }
    let value = Value::Array(result);
    measure(&value, cap)?;
    Ok(value)
}
fn cache_blocks(blocks: &mut [Value]) -> Result<()> {
    if let Some(block) = blocks.iter_mut().rev().find(|b| {
        matches!(
            field(b, "type").as_str(),
            Some("text" | "image" | "tool_use" | "tool_result")
        )
    }) {
        block
            .as_object_mut()
            .ok_or_else(|| failure("input"))?
            .insert("cache_control".into(), json!({"type":"ephemeral"}));
    }
    Ok(())
}
/// Merge all independent batches before applying provider-specific role grouping
/// and cache markers. Cache placement must never depend on a batch boundary.
pub(crate) fn apply_messages(
    body: &mut Value,
    projected: Vec<Value>,
    settings: &Value,
    cap: usize,
    native_wire: bool,
) -> Result<()> {
    let body_map = body
        .as_object_mut()
        .ok_or_else(|| failure("request_message_projection_contract"))?;
    if body_map.contains_key("messages") {
        return Err(failure("request_message_projection_contract"));
    }
    let mut system = Vec::new();
    let mut messages: Vec<Value> = Vec::new();
    let thinking = field(settings, "reasoning_effort")
        .as_str()
        .is_some_and(|s| !matches!(s, "none" | "minimal"));
    for mut message in projected {
        let role = field(&message, "role")
            .as_str()
            .ok_or_else(|| failure("input"))?
            .to_owned();
        let Some(Value::Array(blocks)) = message.as_object_mut().and_then(|m| m.remove("content"))
        else {
            return Err(failure("input"));
        };
        if role == "system" {
            system.extend(blocks);
            continue;
        }
        if !thinking
            && role == "assistant"
            && blocks.iter().any(|b| {
                matches!(
                    field(b, "type").as_str(),
                    Some("thinking" | "redacted_thinking")
                )
            })
        {
            return Err(reject(
                "thinking_history",
                "disabling thinking requires an explicit conversion of signed native history",
            ));
        }
        if let Some(last) = messages
            .last_mut()
            .filter(|m| field(m, "role").as_str() == Some(&role))
        {
            let content = last
                .get_mut("content")
                .and_then(Value::as_array_mut)
                .ok_or_else(|| failure("input"))?;
            if content.len().saturating_add(blocks.len()) > 16384 {
                return Err(failure("json_array_limit"));
            }
            content.extend(blocks);
        } else {
            messages.push(json!({"role":role,"content":blocks}));
        }
    }
    if let Some(extra) = body_map.remove("system") {
        let Value::Array(extra) = extra else {
            return Err(failure("input"));
        };
        system.extend(extra);
    }
    if field(settings, "cache_prompt").as_bool() != Some(false) {
        cache_blocks(&mut system)?;
        if let Some((last, previous)) = messages.split_last_mut() {
            cache_blocks(
                last.get_mut("content")
                    .and_then(Value::as_array_mut)
                    .ok_or_else(|| failure("input"))?,
            )?;
            if let Some(assistant) = previous
                .iter()
                .rposition(|m| field(m, "role").as_str() == Some("assistant"))
                && let Some(user) = previous.get_mut(..assistant).and_then(|earlier| {
                    earlier
                        .iter_mut()
                        .rev()
                        .find(|m| field(m, "role").as_str() == Some("user"))
                })
            {
                cache_blocks(
                    user.get_mut("content")
                        .and_then(Value::as_array_mut)
                        .ok_or_else(|| failure("input"))?,
                )?;
            }
        }
    }
    if !system.is_empty() {
        body_map.insert("system".into(), Value::Array(system));
    }
    body_map.insert("messages".into(), Value::Array(messages));
    if native_wire {
        measure_wire(body, cap)?;
    } else {
        measure(body, cap)?;
    }
    Ok(())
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
    fn program(codec: NativeCodec) -> Compiled {
        Compiled::new(Arc::new(Protocol {
            source: String::new(),
            native_codec: Some(codec),
            capabilities: Default::default(),
            native_epoch: false,
            request_message_projection: true,
            media_navigation: false,
            native_wire_input: false,
            stream_retained_keys: vec![],
            limits: Limits::default(),
        }))
        .unwrap()
    }
    #[test]
    fn responses_and_messages_batch_projection_equals_full_native_wire_request() {
        let cap = 4 * 1024 * 1024;
        for codec in [NativeCodec::ResponsesV2, NativeCodec::MessagesV3] {
            let new = program(codec);
            let opaque = if codec == NativeCodec::ResponsesV2 {
                json!({"role":"opaque","provider":"openai.responses/v1","value":{"type":"reasoning","id":"r","encrypted_content":"sig"}})
            } else {
                json!({"role":"opaque","provider":"anthropic.messages/v1","value":{"role":"assistant","content":[{"type":"thinking","thinking":"思考","signature":"sig"}]}})
            };
            let mut messages = vec![
                json!({"role":"system","content":"rules"}),
                json!({"role":"user","content":"first"}),
                opaque,
                json!({"role":"assistant","content":"before","tool_calls":[{"id":"c","name":"read","arguments":{"z":u64::MAX,"a":i64::MIN}}]}),
                json!({"role":"tool","call_id":"c","is_error":true,"content":{"tool_id":"read","value":{"error":"no"},"model_output":[{"type":"text","text":"no"},{"type":"image","mime_type":"image/png","data":"YQ=="}]}}),
                json!({"role":"user_parts","content":[{"type":"text","text":"photo"},{"type":"image","url":"https://example.test/img"},{"type":"image","url":"data:image/png;base64,YQ=="}]}),
            ];
            messages.extend(
                (0..34).map(|i| json!({"role":"user","content":format!("batch {i} 中文")})),
            );
            messages.push(json!({"role":"system","content":"later system"}));
            messages.push(json!({"role":"assistant","content":"next","tool_calls":[]}));
            messages.push(json!({"role":"user","content":"last"}));
            for cache_prompt in [true, false] {
                let settings = json!({"reasoning_effort":"high","cache_prompt":cache_prompt,"json_schema":{"type":"object","properties":{"answer":{"type":"string"}}},"structured_output_fallback":"prompt","tool_choice":"none"});
                let cancel = CancellationToken::new();
                let full = json!({"phase":"request","model":"stub","request":{"messages":messages,"tools":[],"settings":settings},"admission":{"max_requests":1},"request_message_projection":true});
                let full_exchange = new.evaluate(full, 0, cap, cancel.clone()).unwrap().value;
                let full_projection = new.evaluate(json!({"phase":"request_messages","messages":full_exchange["project_messages"]}),0,cap,cancel.clone()).unwrap().value;
                let mut baseline = full_exchange["body"].clone();
                if codec == NativeCodec::MessagesV3 {
                    apply_messages(
                        &mut baseline,
                        full_projection.as_array().unwrap().clone(),
                        &settings,
                        cap,
                        false,
                    )
                    .unwrap();
                } else {
                    baseline
                        .as_object_mut()
                        .unwrap()
                        .insert("input".into(), full_projection);
                }
                let shell = json!({"phase":"request","model":"stub","request":{"messages":[],"tools":[],"settings":settings},"admission":{"max_requests":1},"request_message_projection":true});
                let initial = new.evaluate(shell, 0, cap, cancel.clone()).unwrap().value;
                let mut projected = Vec::new();
                for chunk in messages.chunks(32) {
                    let batch = new
                        .evaluate(
                            json!({"phase":"request_messages","messages":chunk}),
                            0,
                            cap,
                            cancel.clone(),
                        )
                        .unwrap()
                        .value;
                    projected.extend(batch.as_array().unwrap().iter().cloned());
                }
                let extra = field(&initial, "project_messages");
                let suffix = new
                    .evaluate(
                        json!({"phase":"request_messages","messages":extra}),
                        0,
                        cap,
                        cancel.clone(),
                    )
                    .unwrap()
                    .value;
                projected.extend(suffix.as_array().unwrap().iter().cloned());
                let mut body = field(&initial, "body").clone();
                if codec == NativeCodec::MessagesV3 {
                    apply_messages(&mut body, projected, &settings, cap, false).unwrap();
                } else {
                    body.as_object_mut()
                        .unwrap()
                        .insert("input".into(), Value::Array(projected));
                }
                let encoded = body.to_string();
                assert!(
                    encoded.contains("18446744073709551615")
                        && encoded.contains("sig")
                        && encoded.contains("batch 33")
                        && encoded.contains("last")
                );
                assert_eq!(body, baseline, "{codec:?} cache={cache_prompt}");
                assert_eq!(
                    serde_json::to_vec(&body).unwrap(),
                    serde_json::to_vec(&baseline).unwrap()
                );
            }
        }
    }
}
