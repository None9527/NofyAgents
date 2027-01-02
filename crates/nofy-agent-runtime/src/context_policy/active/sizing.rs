//! Deterministic model-visible text and JSON byte sizing for active projections.
use super::{blocks_are_projectable, invalid, tool_projection_blocks, visible_source_message};
use crate::{Error, Message};
use serde::Serialize;

struct JsonSizeCounter {
    quarters: u64,
    bytes: usize,
}

impl std::io::Write for JsonSizeCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.bytes = self.bytes.saturating_add(buf.len());
        let mut chunks = buf.chunks_exact(8);
        for chunk in &mut chunks {
            if let Ok(arr) = <[u8; 8]>::try_from(chunk)
                && (u64::from_ne_bytes(arr) & 0x8080_8080_8080_8080) == 0
            {
                self.quarters = self.quarters.saturating_add(8);
                continue;
            }
            for &b in chunk {
                if b < 0x80 {
                    self.quarters = self.quarters.saturating_add(1);
                } else if b >= 0xC0 {
                    self.quarters = self.quarters.saturating_add(6);
                }
            }
        }
        for &b in chunks.remainder() {
            if b < 0x80 {
                self.quarters = self.quarters.saturating_add(1);
            } else if b >= 0xC0 {
                self.quarters = self.quarters.saturating_add(6);
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[inline]
fn account_json_str_byte(b: u8, quarters: &mut u64, bytes: &mut usize) {
    if b < 0x80 {
        if b >= 0x20 && b != b'"' && b != b'\\' {
            *quarters = quarters.saturating_add(1);
        } else if matches!(b, b'"' | b'\\' | 0x08 | 0x09 | 0x0A | 0x0C | 0x0D) {
            *bytes = bytes.saturating_add(1);
            *quarters = quarters.saturating_add(2);
        } else {
            *bytes = bytes.saturating_add(5);
            *quarters = quarters.saturating_add(6);
        }
    } else if b >= 0xC0 {
        *quarters = quarters.saturating_add(6);
    }
}

/// Exact byte length and quarter count of `serde_json::to_string(s)` without allocating.
pub(super) fn json_string_size(s: &str) -> (u64, usize) {
    let raw = s.as_bytes();
    let mut bytes = raw.len().saturating_add(2);
    let mut quarters = 2u64;
    let mut chunks = raw.chunks_exact(8);
    for chunk in &mut chunks {
        if let Ok(arr) = <[u8; 8]>::try_from(chunk) {
            let word = u64::from_ne_bytes(arr);
            let has_non_ascii = word & 0x8080_8080_8080_8080;
            let has_ctrl = word.wrapping_sub(0x2020_2020_2020_2020) & !word & 0x8080_8080_8080_8080;
            let qx = word ^ 0x2222_2222_2222_2222;
            let has_quote = qx.wrapping_sub(0x0101_0101_0101_0101) & !qx & 0x8080_8080_8080_8080;
            let bx = word ^ 0x5C5C_5C5C_5C5C_5C5C;
            let has_backslash =
                bx.wrapping_sub(0x0101_0101_0101_0101) & !bx & 0x8080_8080_8080_8080;
            if (has_non_ascii | has_ctrl | has_quote | has_backslash) == 0 {
                quarters = quarters.saturating_add(8);
                continue;
            }
        }
        for &b in chunk {
            account_json_str_byte(b, &mut quarters, &mut bytes);
        }
    }
    for &b in chunks.remainder() {
        account_json_str_byte(b, &mut quarters, &mut bytes);
    }
    (quarters, bytes)
}

fn serialize_size<T: Serialize>(value: &T) -> Result<(u64, usize), Error> {
    let mut counter = JsonSizeCounter {
        quarters: 0,
        bytes: 0,
    };
    serde_json::to_writer(&mut counter, value).map_err(|error| invalid(&error.to_string()))?;
    Ok((counter.quarters, counter.bytes))
}

#[derive(Serialize)]
struct BorrowedToolMessage<'a, C: Serialize> {
    role: &'static str,
    call_id: &'a str,
    content: C,
    is_error: bool,
}

#[derive(Serialize)]
struct TypedModelOutput<'a> {
    model_output: &'a [serde_json::Value],
}

#[derive(Serialize)]
struct UntypedToolBlocks<'a> {
    content: &'a [serde_json::Value],
    #[serde(rename = "structuredContent")]
    structured_content: Option<&'a serde_json::Value>,
}

#[derive(Serialize)]
struct StructuredOnly<'a> {
    #[serde(rename = "structuredContent")]
    structured_content: &'a serde_json::Value,
}

#[derive(Serialize)]
struct BorrowedUserParts<'a> {
    role: &'static str,
    content: Vec<&'a crate::InputPart>,
}

pub(in super::super) fn text_size(message: &Message) -> Result<(u64, usize), Error> {
    let (quarters, bytes) = match message {
        Message::System { content } => {
            // {"role":"system","content":...} -> 28 ASCII wrapper bytes
            let (q, b) = json_string_size(content);
            (q.saturating_add(28), b.saturating_add(28))
        }
        Message::User { content } => {
            // {"role":"user","content":...} -> 26 ASCII wrapper bytes
            let (q, b) = json_string_size(content);
            (q.saturating_add(26), b.saturating_add(26))
        }
        Message::Assistant {
            content,
            tool_calls,
        } if tool_calls.is_empty() => {
            // {"role":"assistant","content":...,"tool_calls":[]} -> 47 ASCII wrapper bytes
            let (q, b) = json_string_size(content);
            (q.saturating_add(47), b.saturating_add(47))
        }
        _ => serialize_size(message)?,
    };
    // Include a conservative separator between model-visible messages.
    Ok((quarters.saturating_add(2), bytes.saturating_add(2)))
}

fn visible_tool_message_size(
    call_id: &str,
    content: &serde_json::Value,
    is_error: bool,
    use_non_text_placeholder: bool,
) -> Result<(u64, usize), Error> {
    let (quarters, bytes) = if let Some(map) = content.as_object() {
        let (typed, blocks) = tool_projection_blocks(map);
        if let Some(blocks) = blocks.filter(|blocks| !blocks.is_empty()) {
            if !blocks_are_projectable(blocks) {
                if use_non_text_placeholder {
                    serialize_size(&BorrowedToolMessage {
                        role: "tool",
                        call_id,
                        content: "[non-text media; provider-specific cost]",
                        is_error,
                    })?
                } else {
                    serialize_size(&BorrowedToolMessage {
                        role: "tool",
                        call_id,
                        content,
                        is_error,
                    })?
                }
            } else if typed {
                serialize_size(&BorrowedToolMessage {
                    role: "tool",
                    call_id,
                    content: TypedModelOutput {
                        model_output: blocks,
                    },
                    is_error,
                })?
            } else {
                serialize_size(&BorrowedToolMessage {
                    role: "tool",
                    call_id,
                    content: UntypedToolBlocks {
                        content: blocks,
                        structured_content: map.get("structuredContent"),
                    },
                    is_error,
                })?
            }
        } else if typed {
            serialize_size(&BorrowedToolMessage {
                role: "tool",
                call_id,
                content: map.get("value"),
                is_error,
            })?
        } else if let Some(structured) = map
            .get("structuredContent")
            .filter(|value| !value.is_null())
        {
            serialize_size(&BorrowedToolMessage {
                role: "tool",
                call_id,
                content: StructuredOnly {
                    structured_content: structured,
                },
                is_error,
            })?
        } else {
            serialize_size(&BorrowedToolMessage {
                role: "tool",
                call_id,
                content,
                is_error,
            })?
        }
    } else {
        serialize_size(&BorrowedToolMessage {
            role: "tool",
            call_id,
            content,
            is_error,
        })?
    };
    Ok((quarters.saturating_add(2), bytes.saturating_add(2)))
}

pub(super) fn visible_model_message_size(message: &Message) -> Result<(u64, usize), Error> {
    match message {
        Message::Tool {
            call_id,
            content,
            is_error,
        } => visible_tool_message_size(call_id, content, *is_error, true),
        Message::UserParts { content } => {
            if content
                .iter()
                .all(|p| matches!(p, crate::InputPart::Text { .. }))
            {
                text_size(message)
            } else {
                let text_only: Vec<_> = content
                    .iter()
                    .filter(|p| matches!(p, crate::InputPart::Text { .. }))
                    .collect();
                let (quarters, bytes) = serialize_size(&BorrowedUserParts {
                    role: "user_parts",
                    content: text_only,
                })?;
                Ok((quarters.saturating_add(2), bytes.saturating_add(2)))
            }
        }
        _ => text_size(message),
    }
}

pub(in super::super) fn visible_or_raw_text_size(message: &Message) -> Result<(u64, usize), Error> {
    match message {
        Message::Tool {
            call_id,
            content,
            is_error,
        } => visible_tool_message_size(call_id, content, *is_error, false),
        _ => text_size(message),
    }
}

pub(in super::super) fn visible_size(messages: &[Message]) -> Result<(u64, usize), Error> {
    messages.iter().try_fold((0u64, 0usize), |(q, b), message| {
        let (dq, db) = text_size(message)?;
        Ok((q.saturating_add(dq), b.saturating_add(db)))
    })
}

/// Estimate the textual portion of the final prepared request. Images/native
/// media may cost additional provider-specific tokens; this is not a billing
/// bound and never settles usage or creates a model quota.
pub fn estimate_model_request_text(request: &crate::ModelRequest) -> Result<u64, Error> {
    let mut messages = Vec::with_capacity(request.messages.len());
    for message in &request.messages {
        let visible = match message {
            Message::Tool {
                call_id, is_error, ..
            } => visible_source_message(message).unwrap_or_else(|| Message::Tool {
                call_id: call_id.clone(),
                is_error: *is_error,
                content: serde_json::json!("[non-text media; provider-specific cost]"),
            }),
            Message::UserParts { content } => Message::UserParts {
                content: content
                    .iter()
                    .filter_map(|part| match part {
                        crate::InputPart::Text { .. } => Some(part.clone()),
                        _ => None,
                    })
                    .collect(),
            },
            _ => message.clone(),
        };
        messages.push(visible);
    }
    let encoded =
        serde_json::to_string(&serde_json::json!({"messages":messages,"tools":request.tools}))
            .map_err(|error| invalid(&error.to_string()))?;
    let quarters = encoded.chars().fold(0u64, |total, ch| {
        total.saturating_add(if ch.is_ascii() { 1 } else { 6 })
    });
    Ok(quarters.saturating_add(3) / 4)
}
