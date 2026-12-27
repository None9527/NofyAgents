use super::value::{canonical_json_string, field, measure, measure_wire, reject};
use crate::models::failure;
use nofy_agent_runtime::Error;
use serde_json::{Value, json};

type Result<T> = std::result::Result<T, Error>;

const PROVIDER: &str = "openai.chat_completions/v1";
fn opaque_valid(message: &Value) -> bool {
    field(message, "provider").as_str() == Some(PROVIDER)
        && field(message, "value").is_object()
        && field(field(message, "value"), "role").as_str() == Some("assistant")
}
pub(super) fn list(value: &Value) -> Result<&[Value]> {
    value
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| failure("input"))
}
pub(super) fn string(value: &Value) -> Result<&str> {
    value.as_str().ok_or_else(|| failure("input"))
}
pub(super) fn image_url(url: &str) -> Result<&str> {
    if url.starts_with("https://") || url.starts_with("http://") || url.starts_with("data:image/") {
        Ok(url)
    } else {
        Err(reject(
            "image_input",
            "image input requires an HTTP(S) URL or image data URI",
        ))
    }
}
fn image_part(url: &str) -> Result<Value> {
    Ok(json!({"type":"image_url","image_url":{"url":image_url(url)?}}))
}
pub(super) fn tool_parts(message: &Value, cap: usize) -> Result<(String, Vec<String>, bool)> {
    let content = field(message, "content");
    let typed = content.as_object().is_some_and(|m| {
        m.len() == 3
            && field(content, "tool_id").is_string()
            && m.contains_key("value")
            && field(content, "model_output").is_array()
    });
    let payload = if typed {
        field(content, "value")
    } else {
        content
    };
    let blocks = if typed {
        field(content, "model_output")
    } else {
        field(payload, "content")
    };
    let mut text = String::new();
    let mut images = Vec::new();
    if !typed && !field(payload, "structuredContent").is_null() {
        text = canonical_json_string(field(payload, "structuredContent"), cap)?;
    }
    for block in blocks.as_array().into_iter().flatten() {
        match field(block, "type").as_str() {
            Some("text") => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(string(field(block, "text"))?);
            }
            Some("image") if !field(block, "data").is_null() => {
                let mime = if field(block, "mime_type").is_null() {
                    field(block, "mimeType")
                } else {
                    field(block, "mime_type")
                };
                if mime.is_null() {
                    return Err(reject(
                        "image_input",
                        "image tool output is missing its media type",
                    ));
                }
                let url = format!(
                    "data:{};base64,{}",
                    string(mime)?,
                    string(field(block, "data"))?
                );
                images.push(image_url(&url)?.to_owned());
            }
            _ => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&canonical_json_string(block, cap)?);
            }
        }
        if text.len() > cap {
            return Err(failure("json_byte_limit"));
        }
    }
    if text.is_empty() {
        text = match payload.as_str() {
            Some(s) => s.to_owned(),
            None => canonical_json_string(payload, cap)?,
        };
    }
    Ok((
        text,
        images,
        field(message, "is_error").as_bool() == Some(true),
    ))
}
pub(crate) fn history(input: &Value) -> Result<Value> {
    Ok(Value::Bool(list(field(input, "messages"))?.iter().all(
        |message| field(message, "role").as_str() != Some("opaque") || opaque_valid(message),
    )))
}
pub(crate) fn render(input: &Value, cap: usize, native_wire: bool) -> Result<Value> {
    let measure = if native_wire { measure_wire } else { measure };
    measure(input, cap)?;
    let mut result = Vec::new();
    let mut remaining = cap.saturating_sub(2);
    for message in list(field(input, "messages"))? {
        let content = field(message, "content");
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
        match field(message, "role").as_str() {
            Some("opaque") => {
                if !opaque_valid(message) {
                    return Err(reject(
                        "opaque_history",
                        "Chat Completions requires an explicit conversion of foreign native history",
                    ));
                }
                push(field(message, "value").clone())?;
            }
            Some(role @ ("system" | "user")) => push(json!({"role":role,"content":content}))?,
            Some("user_parts") => {
                let parts = list(content)?
                    .iter()
                    .map(|part| match field(part, "type").as_str() {
                        Some("text") => Ok(json!({"type":"text","text":field(part,"text")})),
                        Some("image") => image_part(string(field(part, "url"))?),
                        _ => Err(reject("input_part", "unsupported canonical input part")),
                    })
                    .collect::<Result<Vec<_>>>()?;
                push(json!({"role":"user","content":parts}))?;
            }
            Some("assistant") => {
                let calls = list(field(message,"tool_calls"))?.iter().map(|invocation| {
                    Ok(json!({"id":field(invocation,"id"),"type":"function","function":{
                        "name":field(invocation,"name"),"arguments":canonical_json_string(field(invocation,"arguments"),cap)?}}))
                }).collect::<Result<Vec<_>>>()?;
                let mut item = json!({"role":"assistant","content":content});
                if !calls.is_empty() {
                    item.as_object_mut()
                        .ok_or_else(|| failure("input"))?
                        .insert("tool_calls".into(), json!(calls));
                }
                push(item)?;
            }
            Some("tool") => {
                let (mut text, images, is_error) = tool_parts(message, cap)?;
                if is_error {
                    text.insert_str(0, "Tool error: ");
                }
                let images = images
                    .iter()
                    .map(|url| image_part(url))
                    .collect::<Result<Vec<_>>>()?;
                push(
                    json!({"role":"tool","tool_call_id":field(message,"call_id"),"content":text}),
                )?;
                if !images.is_empty() {
                    push(json!({"role":"user","content":images}))?;
                }
            }
            _ => return Err(reject("message_role", "unsupported canonical message role")),
        }
    }
    let value = Value::Array(result);
    measure(&value, cap)?;
    Ok(value)
}
