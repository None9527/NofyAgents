//! Active-run context projection. The checkpoint retains original execution
//! messages and input indices; only the model view is shortened.
use super::ContextUpdate;
use crate::{Error, Message, RunState, system};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActiveContextProjection {
    pub start: usize,
    pub end: usize,
    pub source_digest: String,
    pub summary: Message,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_anchor: Option<ProjectionAnchor>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectionAnchor {
    pub index: usize,
    pub digest: String,
}

fn invalid(reason: &str) -> Error {
    Error::Composition(format!("invalid active context projection: {reason}"))
}

/// Only complete ordinary Assistant/Tool groups are projectable. User and
/// System inputs, opaque provider state and orphan results are hard barriers.
/// An assistant with multiple calls must have one matching result per ID.
pub fn closed_groups(messages: &[Message]) -> bool {
    if messages.is_empty() {
        return false;
    }
    let mut pending = BTreeSet::new();
    for message in messages {
        match message {
            Message::Assistant { tool_calls, .. } if pending.is_empty() => {
                for call in tool_calls {
                    if call.id.is_empty() || !pending.insert(call.id.as_str()) {
                        return false;
                    }
                }
            }
            Message::Tool { call_id, .. } if pending.remove(call_id.as_str()) => {}
            _ => return false,
        }
    }
    pending.is_empty()
}

/// Project only previously model-visible material. The full TypedToolOutput
/// value can contain business fields deliberately omitted from model_output.
fn tool_projection_blocks(
    map: &serde_json::Map<String, serde_json::Value>,
) -> (bool, Option<&Vec<serde_json::Value>>) {
    use serde_json::Value;
    let typed = map.len() == 3
        && map.get("tool_id").is_some_and(Value::is_string)
        && map.contains_key("value")
        && map.get("model_output").is_some_and(Value::is_array);
    let blocks = if typed {
        map.get("model_output").and_then(Value::as_array)
    } else {
        map.get("content").and_then(Value::as_array)
    };
    (typed, blocks)
}

fn blocks_are_projectable(blocks: &[serde_json::Value]) -> bool {
    blocks.iter().all(|block| {
        block.get("type").and_then(serde_json::Value::as_str) == Some("text")
            || crate::media::media_block_reference(block).is_ok()
    })
}
fn visible_tool_content(content: &serde_json::Value) -> Option<serde_json::Value> {
    use serde_json::json;
    let Some(map) = content.as_object() else {
        return Some(content.clone());
    };
    let (typed, blocks) = tool_projection_blocks(map);
    if let Some(blocks) = blocks.filter(|blocks| !blocks.is_empty()) {
        if !blocks_are_projectable(blocks) {
            return None;
        }
        return Some(if typed {
            json!({"model_output":blocks})
        } else {
            json!({"content":blocks,"structuredContent":map.get("structuredContent")})
        });
    }
    if typed {
        return map.get("value").cloned();
    }
    if let Some(structured) = map
        .get("structuredContent")
        .filter(|value| !value.is_null())
    {
        return Some(json!({"structuredContent":structured}));
    }
    Some(content.clone())
}

pub(super) fn is_visible_source_message(message: &Message) -> bool {
    match message {
        Message::Assistant { .. } => true,
        Message::Tool { content, .. } => content
            .as_object()
            .and_then(|map| tool_projection_blocks(map).1)
            .filter(|blocks| !blocks.is_empty())
            .is_none_or(|blocks| blocks_are_projectable(blocks)),
        _ => false,
    }
}

pub(super) fn visible_source_message(message: &Message) -> Option<Message> {
    match message {
        Message::Tool {
            call_id,
            content,
            is_error,
        } => Some(Message::Tool {
            call_id: call_id.clone(),
            content: visible_tool_content(content)?,
            is_error: *is_error,
        }),
        Message::Assistant { .. } => Some(message.clone()),
        _ => None,
    }
}

pub(crate) fn visible_epoch_tool(message: &Message) -> Option<Message> {
    if matches!(message, Message::Tool { .. }) {
        visible_source_message(message)
    } else {
        None
    }
}

fn valid_replacement(source: &[Message], summary: &Message) -> bool {
    if !source.iter().all(|message| match message {
        Message::Assistant { .. } => true,
        Message::Tool { content, .. } => content
            .as_object()
            .and_then(|map| tool_projection_blocks(map).1)
            .is_none_or(|blocks| blocks_are_projectable(blocks)),
        _ => false,
    }) {
        return false;
    }
    match (source, summary) {
        // Preserve the provider's native assistant/thinking group exactly;
        // only substitute the model-facing result for a settled local tool.
        (
            [
                Message::Tool {
                    call_id: original,
                    is_error: original_error,
                    ..
                },
            ],
            Message::Tool {
                call_id,
                is_error,
                content,
            },
        ) => {
            !original.is_empty()
                && call_id == original
                && is_error == original_error
                && content.as_str().is_some_and(|note| !note.trim().is_empty())
        }
        (
            _,
            Message::Assistant {
                content,
                tool_calls,
            },
        ) => closed_groups(source) && !content.trim().is_empty() && tool_calls.is_empty(),
        _ => false,
    }
}

impl ActiveContextProjection {
    pub(crate) fn from_update(state: &RunState, update: &ContextUpdate) -> Result<Self, Error> {
        let current_input = state
            .hook_progress
            .input_start_index
            .ok_or_else(|| invalid("missing active input"))?;
        if !matches!(
            state.messages.get(current_input),
            Some(Message::User { .. } | Message::UserParts { .. })
        ) || state.pending_model.is_some()
            || !state.pending_tools.is_empty()
            || state.in_flight.is_some()
        {
            return Err(invalid("active input or effect boundary not closed"));
        }
        // v2 output uses the existing retained suffix contract. The single
        // summary replaces exactly the preceding closed range; everything
        // outside that range must match the authoritative original bytewise.
        let start = update
            .retained_at
            .checked_sub(1)
            .ok_or_else(|| invalid("missing summary"))?;
        let end = update.retained_from;
        if start >= end || (start..end).contains(&current_input) {
            return Err(invalid("would discard current user input or empty range"));
        }
        // A range may belong to closed work from an earlier input in the
        // same checkpoint. Bind the actual preserved user boundary, rather
        // than the mutable current-turn cursor.
        let anchor_index = state
            .messages
            .get(..start)
            .and_then(|messages| {
                messages.iter().rposition(|message| {
                    matches!(message, Message::User { .. } | Message::UserParts { .. })
                })
            })
            .ok_or_else(|| invalid("projection has no preserved input boundary"))?;
        let source_anchor = Some(ProjectionAnchor {
            index: anchor_index,
            digest: system::content_digest(
                state
                    .messages
                    .get(anchor_index)
                    .ok_or_else(|| invalid("projection anchor missing"))?,
            )?,
        });
        let source = state
            .messages
            .get(start..end)
            .ok_or_else(|| invalid("source range out of bounds"))?;
        if state
            .input_progress
            .capture
            .range(start..end)
            .next()
            .is_some()
            || state
                .hook_progress
                .synthetic_inputs
                .iter()
                .any(|index| (start..end).contains(index))
        {
            return Err(invalid(
                "range crosses an input or incomplete protocol group",
            ));
        }
        if state
            .historical_context_scopes
            .iter()
            .any(|p| start < p.end && p.start < end)
            || state
                .native_epoch_projections
                .iter()
                .any(|p| start < p.end && p.start < end)
        {
            return Err(invalid("tool projection overlaps a native epoch"));
        }
        if update.messages.get(..start) != state.messages.get(..start)
            || update.messages.get(update.retained_at..) != state.messages.get(end..)
        {
            return Err(invalid("changes messages outside projected range"));
        }
        let summary = update
            .messages
            .get(start)
            .ok_or_else(|| invalid("summary missing"))?
            .clone();
        if !valid_replacement(source, &summary) {
            return Err(invalid(
                "projection must preserve native tool identity or replace a closed ordinary group",
            ));
        }
        if matches!(&summary, Message::Assistant { .. })
            && matches!(state.messages.get(end), Some(Message::Tool { .. }))
        {
            return Err(invalid("retained suffix starts inside a tool group"));
        }
        for previous in &state.context_progress.active_projections {
            previous.validate(state)?;
            if start < previous.end
                && previous.start < end
                && (start != previous.start || end <= previous.end)
            {
                return Err(invalid(
                    "projection overlaps a source range without expanding it",
                ));
            }
        }
        if serde_json::to_vec(&summary)
            .map_err(|e| invalid(&e.to_string()))?
            .len()
            >= serde_json::to_vec(source)
                .map_err(|e| invalid(&e.to_string()))?
                .len()
        {
            return Err(invalid("summary is not smaller than source"));
        }
        Ok(Self {
            start,
            end,
            source_digest: system::content_digest(&source)?,
            summary,
            source_anchor,
        })
    }

    pub(super) fn validate(&self, state: &RunState) -> Result<(), Error> {
        self.validate_shape(state)?;
        let source = state
            .messages
            .get(self.start..self.end)
            .ok_or_else(|| invalid("saved source range out of bounds"))?;
        if system::content_digest(&source)? != self.source_digest {
            return Err(invalid("saved projection source or summary changed"));
        }
        Ok(())
    }

    // Only storage restoration may use the shape check after verifying the
    // exact source digest on the restored immutable companion.
    pub(super) fn validate_shape(&self, state: &RunState) -> Result<(), Error> {
        let source = state
            .messages
            .get(self.start..self.end)
            .ok_or_else(|| invalid("saved source range out of bounds"))?;
        let input = if let Some(anchor) = &self.source_anchor {
            let message = state
                .messages
                .get(anchor.index)
                .ok_or_else(|| invalid("saved source anchor missing"))?;
            if !matches!(message, Message::User { .. } | Message::UserParts { .. })
                || system::content_digest(message)? != anchor.digest
            {
                return Err(invalid("saved source input anchor changed"));
            }
            anchor.index
        } else {
            state
                .hook_progress
                .input_start_index
                .ok_or_else(|| invalid("saved projection lacks original input"))?
        };
        if self.start <= input
            || state
                .hook_progress
                .input_start_index
                .is_some_and(|current| (self.start..self.end).contains(&current))
            || !valid_replacement(source, &self.summary)
        {
            return Err(invalid("saved projection source or summary changed"));
        }
        Ok(())
    }

    /// Carry an inline proof across a new input without re-expanding it.
    /// Pre-versioned projections acquire the old validated user boundary
    /// before the mutable turn cursor changes.
    pub(crate) fn anchored_for_next_turn(state: &RunState) -> Result<Vec<Self>, Error> {
        let mut result = Vec::new();
        for projection in &state.context_progress.active_projections {
            projection.validate(state)?;
            let mut projection = projection.clone();
            if projection.source_anchor.is_none() {
                let index = state
                    .hook_progress
                    .input_start_index
                    .ok_or_else(|| invalid("source anchor unavailable"))?;
                let message = state
                    .messages
                    .get(index)
                    .ok_or_else(|| invalid("source anchor missing"))?;
                if !matches!(message, Message::User { .. } | Message::UserParts { .. }) {
                    return Err(invalid("source anchor not a user input"));
                }
                projection.source_anchor = Some(ProjectionAnchor {
                    index,
                    digest: system::content_digest(message)?,
                });
            }
            result.push(projection);
        }
        Ok(result)
    }

    pub(crate) fn install(self, state: &mut RunState) {
        let projections = &mut state.context_progress.active_projections;
        if let Some(previous) = projections
            .iter_mut()
            .find(|previous| previous.start == self.start)
        {
            *previous = self;
        } else {
            projections.push(self);
            projections.sort_by_key(|projection| projection.start);
        }
    }
}

/// A legacy URL/data URI is not a durable authorized original reference.
/// Hide its location/payload from the pure compact-policy evaluator while
/// retaining its modality tag so it does not become an eligible text source.
pub fn compact_policy_input(message: &Message) -> Message {
    if let Message::UserParts { content } = message {
        return Message::UserParts {
            content: content
                .iter()
                .map(|part| match part {
                    crate::InputPart::Image { .. } => crate::InputPart::Image {
                        url: "[legacy image bytes retained outside compact policy]".into(),
                    },
                    _ => part.clone(),
                })
                .collect(),
        };
    }
    message.clone()
}

fn media_description(reference: &crate::media::MediaReference) -> String {
    if let Some(view) = reference.view() {
        return format!(
            "[derived media retained; media reference {}, MIME {}, {} bytes, SHA-256 {}; parent {}; transform {}; selector {}; this is metadata, not a visual observation]",
            reference.id(),
            reference.declared_mime(),
            reference.byte_len(),
            reference.sha256(),
            view.parent_id,
            view.transform.adapter,
            view.transform.selector
        );
    }
    format!(
        "[original media retained; media reference {}, MIME {}, {} bytes, SHA-256 {}; this is metadata, not a visual observation]",
        reference.id(),
        reference.declared_mime(),
        reference.byte_len(),
        reference.sha256()
    )
}

/// Compact uses explicit modality declarations, never regular-expression
/// guesses about arbitrary structured business fields.
pub fn is_compact_binary_block(block: &serde_json::Value) -> bool {
    match block.get("type").and_then(serde_json::Value::as_str) {
        Some("media" | "image") => true,
        Some("resource") => block
            .get("mime_type")
            .or_else(|| block.get("mimeType"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|mime| {
                let mime = mime.to_ascii_lowercase();
                mime.starts_with("image/")
                    || mime.starts_with("audio/")
                    || mime.starts_with("video/")
                    || matches!(
                        mime.as_str(),
                        "application/pdf" | "application/octet-stream"
                    )
            }),
        _ => false,
    }
}

/// Compact is a semantic working-note operation, not an automatic visual
/// inference over every attachment in the transcript. Expose only metadata
/// in its sample while preserving the actual typed content in the source.
pub fn compact_metadata_message(message: &Message) -> Message {
    use crate::InputPart;
    use serde_json::{Value, json};
    match message {
        Message::UserParts { content } => Message::UserParts {
            content: content.iter().map(|part| match part {
                InputPart::Text { .. } => part.clone(),
                InputPart::Media { reference } => InputPart::Text { text: media_description(reference) },
                InputPart::Image { .. } => InputPart::Text { text: "[legacy image retained outside compact sample; original image not summarized]".into() },
            }).collect(),
        },
        Message::Tool { call_id, content, is_error } => {
            let Some(map) = content.as_object() else { return message.clone() };
            let (typed, blocks) = tool_projection_blocks(map);
            let Some(blocks) = blocks.filter(|blocks| blocks.iter().any(is_compact_binary_block)) else { return message.clone() };
            let visible = blocks.iter().map(|block| {
                match block.get("type").and_then(Value::as_str) {
                    Some("media") => json!({"type":"text", "text":crate::media::media_block_reference(block)
                        .map(|reference| media_description(&reference))
                        .unwrap_or_else(|_| "[invalid media descriptor omitted from compact sample]".into())}),
                    Some("image") => json!({"type":"text","text":"[legacy tool image retained outside compact sample]"}),
                    Some("resource") if is_compact_binary_block(block) => json!({"type":"text","text":"[legacy binary resource retained outside compact sample]"}),
                    _ => block.clone(),
                }
            }).collect::<Vec<_>>();
            Message::Tool {
                call_id: call_id.clone(), is_error: *is_error,
                content: if typed {
                    json!({"tool_id":map.get("tool_id"),"value":null,"model_output":visible})
                } else {
                    json!({"content":visible})
                },
            }
        }
        _ => message.clone(),
    }
}

/// The code policy receives only model-visible source data and lightweight
/// placeholders for previously projected ranges. Original indexes survive;
/// no raw compacted transcript is copied back through the pure evaluator.
pub fn projection_policy_messages(state: &RunState) -> Result<Vec<Message>, Error> {
    use serde_json::json;
    let ranges = projection_ranges(state)?;
    let mut projections = ranges.iter().peekable();
    let mut messages = Vec::with_capacity(state.messages.len());
    for (index, message) in state.messages.iter().enumerate() {
        while projections.peek().is_some_and(|range| index >= range.1) {
            projections.next();
        }
        if let Some(range) = projections.peek()
            && index >= range.0
            && index < range.1
        {
            messages.push(Message::Assistant {
                content: "[Source retained outside policy view]".into(),
                tool_calls: Vec::new(),
            });
            continue;
        }
        let visible = match message {
            Message::Tool { call_id, is_error, .. } => visible_source_message(message)
                .unwrap_or_else(|| Message::Tool { call_id:call_id.clone(),is_error:*is_error,
                    content:json!({"tool_id":"non_text_retained","value":null,"model_output":[{"type":"image"}]})}),
            _ => compact_policy_input(message),
        };
        messages.push(visible);
    }
    if projections
        .peek()
        .is_some_and(|range| range.1 > state.messages.len())
    {
        return Err(invalid("saved projection exceeds source history"));
    }
    Ok(messages)
}

/// Read-only sizing and eligibility facts for an indexed pure context policy.
#[derive(Clone, Debug, Serialize)]
pub struct ProjectionSourceSpan {
    pub start: usize,
    pub end: usize,
    pub tool_result: bool,
    pub quarters: u64,
    pub bytes: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct ProjectionSourceIndex {
    pub message_count: usize,
    pub visible_quarters: u64,
    pub visible_bytes: usize,
    pub spans: Vec<ProjectionSourceSpan>,
}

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
fn json_string_size(s: &str) -> (u64, usize) {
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

pub(super) fn text_size(message: &Message) -> Result<(u64, usize), Error> {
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

fn visible_model_message_size(message: &Message) -> Result<(u64, usize), Error> {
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

pub(super) fn visible_or_raw_text_size(message: &Message) -> Result<(u64, usize), Error> {
    match message {
        Message::Tool {
            call_id,
            content,
            is_error,
        } => visible_tool_message_size(call_id, content, *is_error, false),
        _ => text_size(message),
    }
}

pub(super) fn visible_size(messages: &[Message]) -> Result<(u64, usize), Error> {
    messages.iter().try_fold((0u64, 0usize), |(q, b), message| {
        let (dq, db) = text_size(message)?;
        Ok((q.saturating_add(dq), b.saturating_add(db)))
    })
}

fn protected_source(state: &RunState, start: usize, end: usize) -> bool {
    state
        .input_progress
        .capture
        .range(start..end)
        .next()
        .is_some()
        || state
            .hook_progress
            .synthetic_inputs
            .iter()
            .any(|i| (start..end).contains(i))
        || state
            .context_progress
            .active_projections
            .iter()
            .any(|p| start < p.end && p.start < end)
        || state
            .native_epoch_projections
            .iter()
            .any(|p| start < p.end && p.start < end)
        || state
            .historical_context_scopes
            .iter()
            .any(|p| start < p.end && p.start < end)
}

pub(super) fn ordinary_end(messages: &[Message], start: usize) -> Option<usize> {
    let Message::Assistant { tool_calls, .. } = messages.get(start)? else {
        return None;
    };
    let mut pending = BTreeSet::new();
    for call in tool_calls {
        if call.id.is_empty() || !pending.insert(call.id.as_str()) {
            return None;
        }
    }
    let mut end = start + 1;
    while !pending.is_empty() {
        let Message::Tool { call_id, .. } = messages.get(end)? else {
            return None;
        };
        if !pending.remove(call_id.as_str()) {
            return None;
        }
        end += 1;
    }
    if matches!(messages.get(end), Some(Message::Tool { .. })) {
        return None;
    }
    Some(end)
}

/// Results produced after the most recent model response have not yet
/// been consumed by a subsequent model request. Keep that entire exchange
/// out of compaction until the next model response has been committed.
pub fn unobserved_result_start(state: &RunState) -> Option<usize> {
    let start = state
        .messages
        .iter()
        .rposition(|m| matches!(m, Message::Assistant { .. } | Message::Opaque { .. }))?;
    state
        .messages
        .get(start + 1..)?
        .iter()
        .any(|m| matches!(m, Message::Tool { .. }))
        .then_some(start)
}

/// Validated projected-view metadata for proof-preserving lazy candidate indexing.
///
/// Constructing this validates every committed active projection, native epoch
/// projection, and historical working scope (`projection_ranges`), and computes
/// exact model-visible text sizing once — without cloning the transcript or
/// enumerating atomic/historical candidates until a compaction trigger fires.
pub struct ValidatedProjectionView {
    message_count: usize,
    visible_quarters: u64,
    visible_bytes: usize,
    ranges: Vec<(usize, usize, Message)>,
    uncovered_sizes: Vec<Option<(u64, usize)>>,
    range_sizes: Vec<(u64, usize)>,
}

impl ValidatedProjectionView {
    /// Validate all committed projection/epoch/scope proofs without measuring
    /// transcript text (used when a policy exits early on `pending` or turn bounds).
    pub fn validate_only(state: &RunState) -> Result<(), Error> {
        let ranges = projection_ranges(state)?;
        let mut cursor = 0usize;
        for (start, end, _) in &ranges {
            if *start < cursor || *end > state.messages.len() {
                return Err(invalid("saved source ranges overlap"));
            }
            cursor = *end;
        }
        Ok(())
    }

    /// Validate all committed projection/epoch/scope proofs and measure exact
    /// model-visible text size in one zero-clone pass.
    pub fn measure(state: &RunState) -> Result<Self, Error> {
        let ranges = projection_ranges(state)?;
        let mut visible_quarters = 0u64;
        let mut visible_bytes = 0usize;
        let mut uncovered_sizes = vec![None; state.messages.len()];
        let mut range_sizes = Vec::with_capacity(ranges.len());
        let mut cursor = 0usize;
        for (start, end, note) in &ranges {
            if *start < cursor {
                return Err(invalid("saved source ranges overlap"));
            }
            let prefix = state
                .messages
                .get(cursor..*start)
                .ok_or_else(|| invalid("invalid saved source range"))?;
            for (offset, message) in prefix.iter().enumerate() {
                let (dq, db) = visible_model_message_size(message)?;
                visible_quarters = visible_quarters.saturating_add(dq);
                visible_bytes = visible_bytes.saturating_add(db);
                if let Some(slot) = uncovered_sizes.get_mut(cursor + offset) {
                    *slot = Some((dq, db));
                }
            }
            let (nq, nb) = visible_model_message_size(note)?;
            visible_quarters = visible_quarters.saturating_add(nq);
            visible_bytes = visible_bytes.saturating_add(nb);
            range_sizes.push((nq, nb));
            cursor = *end;
        }
        let suffix = state
            .messages
            .get(cursor..)
            .ok_or_else(|| invalid("invalid saved source suffix"))?;
        for (offset, message) in suffix.iter().enumerate() {
            let (dq, db) = visible_model_message_size(message)?;
            visible_quarters = visible_quarters.saturating_add(dq);
            visible_bytes = visible_bytes.saturating_add(db);
            if let Some(slot) = uncovered_sizes.get_mut(cursor + offset) {
                *slot = Some((dq, db));
            }
        }
        Ok(Self {
            message_count: state.messages.len(),
            visible_quarters,
            visible_bytes,
            ranges,
            uncovered_sizes,
            range_sizes,
        })
    }

    pub fn message_count(&self) -> usize {
        self.message_count
    }

    pub fn visible_quarters(&self) -> u64 {
        self.visible_quarters
    }

    pub fn visible_bytes(&self) -> usize {
        self.visible_bytes
    }

    /// Enumerate eligible atomic source spans, reusing the exact per-message
    /// sizes computed during `ValidatedProjectionView::measure`.
    pub fn atomic_source_index(&self, state: &RunState) -> Result<ProjectionSourceIndex, Error> {
        if state.messages.len() != self.message_count {
            return Err(invalid("state changed after projection validation"));
        }
        let mut spans = Vec::new();
        // Only source material anchored by an actual preserved user input.
        let Some(anchor) = state
            .messages
            .iter()
            .position(|m| matches!(m, Message::User { .. } | Message::UserParts { .. }))
        else {
            return Ok(ProjectionSourceIndex {
                message_count: self.message_count,
                visible_quarters: self.visible_quarters,
                visible_bytes: self.visible_bytes,
                spans,
            });
        };
        let mut i = anchor + 1;
        if state.pending_model.is_none()
            && state.pending_tools.is_empty()
            && state.in_flight.is_none()
        {
            while i < state.messages.len() {
                let ordinary = ordinary_end(&state.messages, i);
                let end = ordinary.unwrap_or(i + 1);
                let tool_result = ordinary.is_none()
                    && matches!(state.messages.get(i), Some(Message::Tool { call_id, .. }) if !call_id.is_empty());
                if (ordinary.is_some() || tool_result) && !protected_source(state, i, end) {
                    let slice = state
                        .messages
                        .get(i..end)
                        .ok_or_else(|| invalid("invalid source range"))?;
                    if slice.iter().all(is_visible_source_message) {
                        let mut quarters = 0u64;
                        let mut bytes = 0usize;
                        for (offset, message) in slice.iter().enumerate() {
                            let (dq, db) =
                                match self.uncovered_sizes.get(i + offset).copied().flatten() {
                                    Some(size) => size,
                                    None => visible_or_raw_text_size(message)?,
                                };
                            quarters = quarters.saturating_add(dq);
                            bytes = bytes.saturating_add(db);
                        }
                        spans.push(ProjectionSourceSpan {
                            start: i,
                            end,
                            tool_result,
                            quarters,
                            bytes,
                        });
                    } else if ordinary.is_some() {
                        // A non-text item makes the entire ordinary group ineligible.
                        i = end;
                        continue;
                    }
                }
                i = end;
            }
        }
        Ok(ProjectionSourceIndex {
            message_count: self.message_count,
            visible_quarters: self.visible_quarters,
            visible_bytes: self.visible_bytes,
            spans,
        })
    }

    /// Enumerate eligible historical scope spans, reusing the validated
    /// projection overlay and per-message sizes computed during `measure`.
    pub fn historical_scope_spans(
        &self,
        state: &RunState,
    ) -> Result<Vec<super::HistoricalScopeSpan>, Error> {
        if state.messages.len() != self.message_count {
            return Err(invalid("state changed after projection validation"));
        }
        super::scope::historical_scope_spans_from_view(
            state,
            &self.ranges,
            &self.range_sizes,
            &self.uncovered_sizes,
        )
    }
}

/// Index disjoint, eligible atomic source spans without sending transcript
/// contents to the policy planner. The policy chooses which adjacent ordinary
/// spans to combine and which candidate to compact. No runtime reasoning
/// strategy, model request, or mutation is implied by this metadata.
pub fn projection_source_index(state: &RunState) -> Result<ProjectionSourceIndex, Error> {
    ValidatedProjectionView::measure(state)?.atomic_source_index(state)
}

/// Return only the actual selected source and exact original goal anchor.
/// Invalid or stale source plans fail before any model request.
pub fn projection_indexed_source(
    state: &RunState,
    start: usize,
    end: usize,
    tool_result: bool,
) -> Result<(Vec<Message>, Message, Message), Error> {
    let turn = state
        .hook_progress
        .input_start_index
        .ok_or_else(|| invalid("missing active input"))?;
    let source = state
        .messages
        .get(start..end)
        .ok_or_else(|| invalid("source range out of bounds"))?;
    if start >= end
        || (start..end).contains(&turn)
        || protected_source(state, start, end)
        || state.pending_model.is_some()
        || !state.pending_tools.is_empty()
        || state.in_flight.is_some()
        || if tool_result {
            !matches!(source, [Message::Tool { call_id, .. }] if !call_id.is_empty())
        } else {
            !closed_groups(source) || matches!(state.messages.get(end), Some(Message::Tool { .. }))
        }
    {
        return Err(invalid("indexed source is no longer eligible"));
    }
    let anchor = state
        .messages
        .get(..start)
        .ok_or_else(|| invalid("invalid source prefix"))?
        .iter()
        .rfind(|m| matches!(m, Message::User { .. } | Message::UserParts { .. }))
        .ok_or_else(|| invalid("indexed source has no preserved input anchor"))?;
    let goal = state
        .input_progress
        .capture
        .get(&turn)
        .or_else(|| state.messages.get(turn))
        .ok_or_else(|| invalid("missing current input"))?;
    if !matches!(goal, Message::User { .. } | Message::UserParts { .. }) {
        return Err(invalid(
            "indexed current input is not a preserved user input",
        ));
    }
    let source = source
        .iter()
        .map(visible_source_message)
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| invalid("indexed source contains non-text evidence"))?;
    Ok((source, anchor.clone(), goal.clone()))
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

/// A caller selection failure is a known terminal read outcome. A corrupted
/// committed proof or serialization failure is not a recoverable selector
/// error and must not be reported as if the original evidence were absent.
#[derive(Debug)]
pub enum EvidenceQueryError {
    Selection {
        reason: &'static str,
        message_count: Option<usize>,
    },
    Integrity(Error),
}

impl From<Error> for EvidenceQueryError {
    fn from(value: Error) -> Self {
        Self::Integrity(value)
    }
}

/// Read only original model-visible evidence from a certified projection.
/// The typed boundary distinguishes invalid model selections from corruption.
pub fn query_projected_evidence(
    state: &RunState,
    digest: &str,
    message_offset: usize,
    pointer: &str,
    byte_offset: usize,
    page_bytes: usize,
) -> Result<serde_json::Value, EvidenceQueryError> {
    use serde_json::json;
    let selection = |reason, message_count| EvidenceQueryError::Selection {
        reason,
        message_count,
    };
    if digest.len() != 64
        || !digest.bytes().all(|b| b.is_ascii_hexdigit())
        || pointer.len() > 512
        || !(256..=16_384).contains(&page_bytes)
    {
        return Err(selection("invalid evidence reference or page bound", None));
    }
    let (count, message) = projected_evidence_message(state, digest, message_offset)?;
    let value = serde_json::to_value(message).map_err(|error| invalid(&error.to_string()))?;
    let selected = if pointer.is_empty() {
        &value
    } else {
        value
            .pointer(pointer)
            .ok_or_else(|| selection("JSON pointer does not exist", Some(count)))?
    };
    let encoded = serde_json::to_string(selected).map_err(|error| invalid(&error.to_string()))?;
    if byte_offset > encoded.len() || !encoded.is_char_boundary(byte_offset) {
        return Err(selection(
            "byte offset is outside UTF-8 evidence",
            Some(count),
        ));
    }
    let mut end = byte_offset.saturating_add(page_bytes).min(encoded.len());
    while !encoded.is_char_boundary(end) {
        end -= 1;
    }
    Ok(json!({
        "source_digest":digest,"message_offset":message_offset,"message_count":count,
        "pointer":pointer,"byte_offset":byte_offset,"total_bytes":encoded.len(),
        "json_fragment":&encoded[byte_offset..end],
        "next_offset":(end < encoded.len()).then_some(end)
    }))
}

fn projected_evidence_message(
    state: &RunState,
    digest: &str,
    message_offset: usize,
) -> Result<(usize, Message), EvidenceQueryError> {
    let selection = |reason, message_count| EvidenceQueryError::Selection {
        reason,
        message_count,
    };
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(selection("invalid evidence reference", None));
    }
    let result = if let Some(projection) = state
        .context_progress
        .active_projections
        .iter()
        .find(|p| p.source_digest == digest)
    {
        projection.validate(state)?;
        let count = projection.end - projection.start;
        if message_offset >= count {
            return Err(selection(
                "message offset outside certified range",
                Some(count),
            ));
        }
        let message = visible_source_message(
            state
                .messages
                .get(projection.start + message_offset)
                .ok_or_else(|| invalid("source offset missing"))?,
        )
        .ok_or_else(|| invalid("source is not eligible for model-visible recall"))?;
        (count, message)
    } else if let Some(epoch) = state
        .native_epoch_projections
        .iter()
        .find(|p| p.certificate.source_digest == digest)
    {
        let messages = epoch.visible_evidence(state)?;
        let count = messages.len();
        let message = messages.get(message_offset).cloned().ok_or_else(|| {
            selection("message offset outside certified native epoch", Some(count))
        })?;
        (count, message)
    } else if let Some(scope) = state
        .historical_context_scopes
        .iter()
        .find(|p| p.source_digest == digest)
    {
        let messages = scope.evidence(state)?;
        let count = messages.len();
        let message = messages
            .get(message_offset)
            .cloned()
            .ok_or_else(|| selection("message offset outside historical scope", Some(count)))?;
        (count, message)
    } else {
        return Err(selection(
            "source is not a projection of this active run",
            None,
        ));
    };
    Ok(result)
}

/// Recover one exact typed media part of a certified retained source. This
/// yields only its descriptor. The active native reader still checks the
/// actual earlier source and current worker before physical bytes are read.
pub fn select_projected_media(
    state: &RunState,
    digest: &str,
    message_offset: usize,
    part_index: Option<usize>,
) -> Result<crate::media::MediaReference, EvidenceQueryError> {
    let (count, message) = projected_evidence_message(state, digest, message_offset)?;
    choose_media_part(
        message_media_parts(&message, true)?,
        part_index,
        Some(count),
    )
}

/// Resolve only exact typed model-visible retained messages. A reference ID
/// is a selector, not authority; the native reader must still admit it.
/// Without an ID select the latest media message, never a guessed part.
pub fn select_retained_media(
    state: &RunState,
    reference_id: Option<&str>,
    part_index: Option<usize>,
) -> Result<crate::media::MediaReference, EvidenceQueryError> {
    let selection = |reason| EvidenceQueryError::Selection {
        reason,
        message_count: None,
    };
    if let Some(id) = reference_id {
        if part_index.is_some() {
            return Err(selection(
                "reference id and part index are alternative selectors",
            ));
        }
        let mut found = None;
        for message in &state.messages {
            for (_, reference) in message_media_parts(message, false)? {
                if reference.id() == id {
                    if found.as_ref().is_some_and(|old| old != &reference) {
                        return Err(invalid("conflicting retained media identity").into());
                    }
                    found = Some(reference);
                }
            }
        }
        return found.ok_or_else(|| selection("media reference not retained in this run"));
    }
    for message in state.messages.iter().rev() {
        let candidates = message_media_parts(message, false)?;
        if !candidates.is_empty() {
            return choose_media_part(candidates, part_index, None);
        }
    }
    Err(selection("no retained media"))
}

fn message_media_parts(
    message: &Message,
    projected: bool,
) -> Result<Vec<(usize, crate::media::MediaReference)>, Error> {
    let mut candidates = Vec::new();
    match message {
        Message::UserParts { content } => {
            for (index, part) in content.iter().enumerate() {
                if let crate::InputPart::Media { reference } = part {
                    reference.validate()?;
                    candidates.push((index, reference.clone()));
                }
            }
        }
        Message::Tool {
            content,
            is_error: false,
            ..
        } => {
            let blocks = if projected {
                // Certified visible evidence has already removed hidden typed values.
                content
                    .get("model_output")
                    .or_else(|| content.get("content"))
                    .and_then(serde_json::Value::as_array)
            } else {
                crate::media::tool_model_blocks(content)
            };
            if let Some(blocks) = blocks {
                for (index, block) in blocks
                    .iter()
                    .enumerate()
                    .filter(|(_, block)| crate::media::is_media_block(block))
                {
                    candidates.push((index, crate::media::media_block_reference(block)?));
                }
            }
        }
        _ => {}
    }
    Ok(candidates)
}

fn choose_media_part(
    mut candidates: Vec<(usize, crate::media::MediaReference)>,
    part_index: Option<usize>,
    message_count: Option<usize>,
) -> Result<crate::media::MediaReference, EvidenceQueryError> {
    let selection = |reason| EvidenceQueryError::Selection {
        reason,
        message_count,
    };
    if let Some(index) = part_index {
        return candidates
            .into_iter()
            .find_map(|(part, reference)| (part == index).then_some(reference))
            .ok_or_else(|| selection("selected part is not retained original media"));
    }
    if candidates.len() != 1 {
        return Err(selection(
            "select a media part index (exactly one part may omit index)",
        ));
    }
    candidates
        .pop()
        .map(|(_, reference)| reference)
        .ok_or_else(|| selection("media part unavailable"))
}

fn catalog_evidence<'a>(
    state: &'a RunState,
    start: usize,
    end: usize,
    digest: &str,
    kind: &str,
) -> Result<(Vec<Message>, &'a str), Error> {
    let (messages, note) = match kind {
        "local" => {
            let p = state
                .context_progress
                .active_projections
                .iter()
                .find(|p| p.start == start && p.end == end && p.source_digest == digest)
                .ok_or_else(|| invalid("catalog entry missing"))?;
            p.validate(state)?;
            let messages = state
                .messages
                .get(start..end)
                .ok_or_else(|| invalid("invalid catalog source range"))?
                .iter()
                .map(visible_source_message)
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| invalid("source not visible"))?;
            let note = match &p.summary {
                Message::Assistant { content, .. } => content.as_str(),
                Message::Tool { content, .. } => content.as_str().unwrap_or(""),
                _ => "",
            };
            (messages, note)
        }
        "native" => {
            let p = state
                .native_epoch_projections
                .iter()
                .find(|p| p.start == start && p.end == end && p.certificate.source_digest == digest)
                .ok_or_else(|| invalid("catalog entry missing"))?;
            (p.visible_evidence(state)?, p.working_note.as_str())
        }
        _ => {
            let p = state
                .historical_context_scopes
                .iter()
                .find(|p| p.start == start && p.end == end && p.source_digest == digest)
                .ok_or_else(|| invalid("catalog entry missing"))?;
            (p.evidence(state)?, p.note.as_str())
        }
    };
    Ok((messages, note))
}

/// Model-directed discovery. Browsing is chronological and exhaustive by cursor;
/// optional exact-text search is a tool selected by the model, never an implicit
/// gate for which evidence can be seen. Search does not rank relevance or hide
/// any source from a later unfiltered browse.
pub fn browse_projected_evidence(
    state: &RunState,
    after: Option<&str>,
    query: Option<&str>,
    page_items: usize,
) -> Result<serde_json::Value, EvidenceQueryError> {
    use serde_json::json;
    let selection = |reason| EvidenceQueryError::Selection {
        reason,
        message_count: None,
    };
    if !(1..=16).contains(&page_items) || query.is_some_and(|q| q.is_empty() || q.len() > 512) {
        return Err(selection("invalid catalog page or literal query"));
    }
    let mut entries = Vec::<(usize, usize, &str, &str)>::new();
    for p in &state.context_progress.active_projections {
        entries.push((p.start, p.end, &p.source_digest, "local"));
    }
    for p in &state.native_epoch_projections {
        entries.push((p.start, p.end, &p.certificate.source_digest, "native"));
    }
    for p in &state.historical_context_scopes {
        entries.push((p.start, p.end, &p.source_digest, "historical_scope"));
    }
    entries.sort_unstable();
    let cursors = entries
        .iter()
        .map(system::content_digest)
        .collect::<Result<Vec<_>, _>>()?;
    let cursor = match after {
        Some(after) => {
            cursors
                .iter()
                .position(|e| e == after)
                .ok_or_else(|| selection("catalog cursor changed; restart browse"))?
                + 1
        }
        None => 0,
    };
    let excerpt = |s: &str| s.chars().take(256).collect::<String>();
    let mut result = Vec::new();
    let mut last = None;
    for (entry_index, (start, end, digest, kind)) in
        entries.iter().copied().enumerate().skip(cursor)
    {
        let (messages, note) = catalog_evidence(state, start, end, digest, kind)?;
        let mut found = None;
        if let Some(needle) = query {
            for (offset, message) in messages.iter().enumerate() {
                let encoded =
                    serde_json::to_string(message).map_err(|e| invalid(&e.to_string()))?;
                if encoded.contains(needle) {
                    found = Some(offset);
                    break;
                }
            }
            if found.is_none() {
                continue;
            }
        }
        let anchor = state
            .messages
            .get(..=start)
            .ok_or_else(|| invalid("invalid catalog anchor range"))?
            .iter()
            .rfind(|m| matches!(m, Message::User { .. } | Message::UserParts { .. }));
        let goal = match anchor {
            Some(Message::User { content }) => excerpt(content),
            Some(Message::UserParts { content }) => excerpt(
                &content
                    .iter()
                    .filter_map(|p| match p {
                        crate::InputPart::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => String::new(),
        };
        result.push(json!({"source_digest":digest,"kind":kind,"start":start,"end":end,"message_count":messages.len(),"source_goal_preview":goal,"working_note_preview":excerpt(note),"matching_message_offset":found}));
        last = Some(
            cursors
                .get(entry_index)
                .ok_or_else(|| invalid("catalog cursor missing"))?
                .clone(),
        );
        if result.len() >= page_items {
            break;
        }
    }
    // A full page may be followed by an empty page; no results are silently
    // truncated and a user can start another query without the cursor.
    let next = (result.len() == page_items).then_some(last).flatten();
    Ok(
        json!({"sources":result,"next_cursor":next,"literal_query":query,"catalog_count":entries.len()}),
    )
}

/// Search tool-selected literal text in original model-visible evidence. Unlike
/// a source preview, every hit is an exact independently readable JSON fragment.
/// The cursor visits occurrences without semantic ranking or a global cutoff.
pub fn search_projected_evidence(
    state: &RunState,
    query: &str,
    source: Option<&str>,
    after: Option<&str>,
    page_items: usize,
) -> Result<serde_json::Value, EvidenceQueryError> {
    use serde_json::json;
    let selection = |reason| EvidenceQueryError::Selection {
        reason,
        message_count: None,
    };
    if query.trim().is_empty()
        || query.len() > 512
        || !(1..=16).contains(&page_items)
        || source.is_some_and(|d| d.len() != 64 || !d.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(selection("invalid evidence search selector"));
    }
    let mut entries = Vec::<(usize, usize, &str, &str)>::new();
    entries.extend(
        state
            .context_progress
            .active_projections
            .iter()
            .map(|p| (p.start, p.end, p.source_digest.as_str(), "local")),
    );
    entries.extend(state.native_epoch_projections.iter().map(|p| {
        (
            p.start,
            p.end,
            p.certificate.source_digest.as_str(),
            "native",
        )
    }));
    entries.extend(
        state
            .historical_context_scopes
            .iter()
            .map(|p| (p.start, p.end, p.source_digest.as_str(), "historical_scope")),
    );
    entries.sort_unstable();
    if let Some(digest) = source {
        entries.retain(|e| e.2 == digest);
        if entries.is_empty() {
            return Err(selection(
                "search source is not in the active evidence catalog",
            ));
        }
    }
    let needle = query.to_ascii_lowercase();
    let mut matches = Vec::new();
    let mut cursor_found = after.is_none();
    let mut next_cursor = None;
    'catalog: for (start, end, digest, kind) in entries {
        let (messages, _) = catalog_evidence(state, start, end, digest, kind)?;
        for (message_offset, message) in messages.iter().enumerate() {
            let canonical = serde_json::to_value(message).map_err(|e| invalid(&e.to_string()))?;
            let encoded = serde_json::to_string(&canonical).map_err(|e| invalid(&e.to_string()))?;
            let searchable = encoded.to_ascii_lowercase();
            for (hit, _) in searchable.match_indices(&needle) {
                let cursor = system::content_digest(&(
                    start,
                    end,
                    digest,
                    kind,
                    message_offset,
                    hit,
                    &needle,
                ))?;
                if !cursor_found {
                    if after == Some(cursor.as_str()) {
                        cursor_found = true;
                    }
                    continue;
                }
                let mut from = hit.saturating_sub(96);
                while !encoded.is_char_boundary(from) {
                    from += 1;
                }
                let mut to = (hit + needle.len() + 320).min(encoded.len());
                while !encoded.is_char_boundary(to) {
                    to -= 1;
                }
                matches.push(json!({"source_digest":digest,"kind":kind,"message_offset":message_offset,"message_count":messages.len(),
                    "byte_offset":from,"total_bytes":encoded.len(),"json_fragment":&encoded[from..to],
                    "match_byte_offset":hit,"next_offset":(to<encoded.len()).then_some(to)}));
                next_cursor = Some(cursor);
                if matches.len() == page_items {
                    break 'catalog;
                }
            }
        }
    }
    if !cursor_found {
        return Err(selection("search cursor changed; restart search"));
    }
    let next = (matches.len() == page_items)
        .then_some(next_cursor)
        .flatten();
    Ok(
        json!({"matches":matches,"next_cursor":next,"literal_query":query,"matching":"ASCII-case-insensitive literal; no ranking; exact original JSON fragments"}),
    )
}

/// Compatibility wrapper for callers that only need the existing Error type.
pub fn read_projected_evidence(
    state: &RunState,
    digest: &str,
    message_offset: usize,
    pointer: &str,
    byte_offset: usize,
    page_bytes: usize,
) -> Result<serde_json::Value, Error> {
    query_projected_evidence(
        state,
        digest,
        message_offset,
        pointer,
        byte_offset,
        page_bytes,
    )
    .map_err(|error| match error {
        EvidenceQueryError::Selection { reason, .. } => invalid(reason),
        EvidenceQueryError::Integrity(error) => error,
    })
}

/// Render valid non-overlapping local projections and certified native epoch
/// overlays. A fully enclosed older local source stays recallable but its note
/// is shadowed in the working model view. Partial overlaps fail closed.
pub(super) fn projection_ranges(state: &RunState) -> Result<Vec<(usize, usize, Message)>, Error> {
    projection_ranges_using(state, |_| false)
}
fn projection_ranges_using(
    state: &RunState,
    certified: impl Fn(&ActiveContextProjection) -> bool,
) -> Result<Vec<(usize, usize, Message)>, Error> {
    let mut ranges = Vec::new();
    let mut previous_end = 0;
    for epoch in &state.native_epoch_projections {
        epoch.validate(state)?;
        if epoch.start < previous_end {
            return Err(invalid("saved native epochs overlap"));
        }
        previous_end = epoch.end;
        ranges.push((epoch.start, epoch.end, epoch.model_note()));
    }
    previous_end = 0;
    for projection in &state.context_progress.active_projections {
        if certified(projection) {
            // The native commit established the exact immutable source bytes.
            // Still validate current shape/anchor and the complete overlay.
            projection.validate_shape(state)?;
        } else {
            projection.validate(state)?;
        }
        if projection.start < previous_end {
            return Err(invalid("saved local projections overlap"));
        }
        previous_end = projection.end;
        let mut shadowed = false;
        for epoch in &state.native_epoch_projections {
            if projection.start < epoch.end && epoch.start < projection.end {
                if projection.start >= epoch.start && projection.end <= epoch.end {
                    shadowed = true;
                    break;
                }
                return Err(invalid(
                    "native epoch and local projection partially overlap",
                ));
            }
        }
        if shadowed {
            continue;
        }
        let evidence = format!(
            "[Nofy compacted model view; original source {} [{}..{}]; raw range, recall message_offset starts at 0; not a new effect]\n",
            projection.source_digest, projection.start, projection.end
        );
        let note = match &projection.summary {
            Message::Assistant { content, .. } => Message::Assistant {
                content: format!("{evidence}{content}"),
                tool_calls: Vec::new(),
            },
            Message::Tool {
                call_id,
                content,
                is_error,
            } => Message::Tool {
                call_id: call_id.clone(),
                content: serde_json::Value::String(format!(
                    "{evidence}{}",
                    content
                        .as_str()
                        .ok_or_else(|| invalid("saved tool summary not a string"))?
                )),
                is_error: *is_error,
            },
            _ => return Err(invalid("saved summary is not a projectable message")),
        };
        ranges.push((projection.start, projection.end, note));
    }
    ranges.sort_by_key(|range| range.0);
    super::scope::overlay(state, ranges)
}

/// Construct the model-only view from validated, disjoint source ranges.
pub fn projected_messages(state: &RunState) -> Result<Vec<Message>, Error> {
    render_projected_messages(state, projection_ranges(state)?)
}
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) fn projected_messages_sealed(
    state: &RunState,
    seal: &super::history_segments::NativeHistorySeal,
) -> Result<Vec<Message>, Error> {
    render_projected_messages(
        state,
        projection_ranges_using(state, |projection| seal.certifies_projection(projection))?,
    )
}
fn render_projected_messages(
    state: &RunState,
    ranges: Vec<(usize, usize, Message)>,
) -> Result<Vec<Message>, Error> {
    let mut messages = Vec::new();
    let mut cursor = 0;
    for (start, end, note) in ranges {
        if start < cursor {
            return Err(invalid("saved source ranges overlap"));
        }
        messages.extend_from_slice(
            state
                .messages
                .get(cursor..start)
                .ok_or_else(|| invalid("invalid saved source range"))?,
        );
        messages.push(note);
        cursor = end;
    }
    messages.extend_from_slice(
        state
            .messages
            .get(cursor..)
            .ok_or_else(|| invalid("invalid saved source suffix"))?,
    );
    Ok(messages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolCall;
    use serde_json::json;

    fn assistant(ids: &[&str]) -> Message {
        Message::Assistant {
            content: "working decision and exact evidence ".repeat(32),
            tool_calls: ids
                .iter()
                .map(|id| ToolCall {
                    id: (*id).into(),
                    name: "work".into(),
                    arguments: json!({}),
                })
                .collect(),
        }
    }
    fn tool(id: &str) -> Message {
        Message::Tool {
            call_id: id.into(),
            content: json!({"value":"source proof".repeat(32)}),
            is_error: false,
        }
    }
    fn original() -> RunState {
        let mut state = RunState {
            messages: vec![
                Message::System {
                    content: "system".into(),
                },
                Message::User {
                    content: "goal".into(),
                },
                assistant(&["a", "b"]),
                tool("b"),
                tool("a"),
                Message::User {
                    content: "new constraint".into(),
                },
                assistant(&["c"]),
                tool("c"),
            ],
            ..Default::default()
        };
        state.hook_progress.input_start_index = Some(1);
        state
    }
    #[test]
    fn native_index_selects_only_closed_visible_sources_without_hidden_values() {
        let mut state = original();
        state.messages[3] = Message::Tool {
            call_id: "b".into(),
            content: json!({"tool_id":"work","value":{"private":"hidden-authoritative-data"},
                "model_output":[{"type":"text","text":"visible result"}]}),
            is_error: false,
        };
        let index = projection_source_index(&state).unwrap();
        assert_eq!(
            index
                .spans
                .iter()
                .map(|s| (s.start, s.end, s.tool_result))
                .collect::<Vec<_>>(),
            vec![(2, 5, false), (6, 8, false)]
        );
        let (source, anchor, goal) = projection_indexed_source(&state, 2, 5, false).unwrap();
        let encoded = serde_json::to_string(&source).unwrap();
        assert!(encoded.contains("visible result"));
        assert!(!encoded.contains("hidden-authoritative-data"));
        assert_eq!(anchor, state.messages[1]);
        assert_eq!(goal, state.messages[1]);
        assert!(projection_indexed_source(&state, 2, 4, false).is_err());
        let projection =
            ActiveContextProjection::from_update(&state, &update(&state, 2, 5)).unwrap();
        projection.install(&mut state);
        assert_eq!(projection_source_index(&state).unwrap().spans.len(), 1);
        assert!(projection_indexed_source(&state, 2, 5, false).is_err());
    }

    fn update(state: &RunState, start: usize, end: usize) -> ContextUpdate {
        let mut messages = state.messages[..start].to_vec();
        messages.push(Message::Assistant {
            content: "verified working note".into(),
            tool_calls: vec![],
        });
        messages.extend_from_slice(&state.messages[end..]);
        ContextUpdate {
            messages,
            retained_from: end,
            retained_at: start + 1,
            input_tokens: 0,
            output_tokens: 0,
            metadata: json!({}),
        }
    }
    #[test]
    fn closed_ranges_are_lossless_and_preserve_corrections_across_reopen() {
        let mut state = original();
        let raw = state.messages.clone();
        let first = ActiveContextProjection::from_update(&state, &update(&state, 2, 5)).unwrap();
        first.install(&mut state);
        let next = ActiveContextProjection::from_update(&state, &update(&state, 6, 8)).unwrap();
        next.install(&mut state);
        assert_eq!(state.messages, raw);
        let state: RunState = serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
        let view = projected_messages(&state).unwrap();
        assert_eq!(view.len(), 5);
        assert_eq!(view[0], raw[0]);
        assert_eq!(view[1], raw[1]);
        assert_eq!(view[3], raw[5]);
        assert_eq!(state.messages, raw);
        assert_eq!(state.hook_progress.input_start_index, Some(1));
        let mut corrupt = state;
        corrupt.messages[3] = tool("other");
        assert!(projected_messages(&corrupt).is_err());
    }
    #[test]
    fn unsafe_cut_and_forged_prefix_fail_closed() {
        let mut state = original();
        for (start, end) in [(1, 5), (2, 4), (3, 5), (2, 6), (4, 5)] {
            assert!(
                ActiveContextProjection::from_update(&state, &update(&state, start, end)).is_err(),
                "{start}:{end}"
            );
        }
        let mut changed = update(&state, 2, 5);
        changed.messages[1] = Message::User {
            content: "forged goal".into(),
        };
        assert!(ActiveContextProjection::from_update(&state, &changed).is_err());
        state.messages[3] = Message::Opaque {
            provider: "native".into(),
            value: json!({"x":1}),
        };
        assert!(ActiveContextProjection::from_update(&state, &update(&state, 2, 5)).is_err());
        state = original();
        state.pending_tools.push_back(ToolCall {
            id: "pending".into(),
            name: "work".into(),
            arguments: json!({}),
        });
        assert!(ActiveContextProjection::from_update(&state, &update(&state, 2, 5)).is_err());
    }
    #[test]
    fn native_tool_receipt_projection_recall_is_scoped_bounded_and_never_reads_hidden_value() {
        let mut state = original();
        state.messages[2] = Message::Opaque {
            provider: "native".into(),
            value: json!({"reasoning":"keep exact"}),
        };
        state.messages[3] = Message::Tool {
            call_id: "b".into(),
            is_error: true,
            content: json!({"tool_id":"work","value":{"secret":"PRIVATE-VALUE"},"model_output":[{"type":"text","text":"证据".repeat(500)}]}),
        };
        let mut proposed = update(&state, 3, 4);
        proposed.messages[3] = Message::Tool {
            call_id: "b".into(),
            is_error: true,
            content: json!("concise original error"),
        };
        let projection = ActiveContextProjection::from_update(&state, &proposed).unwrap();
        let digest = projection.source_digest.clone();
        projection.install(&mut state);
        let view = projected_messages(&state).unwrap();
        assert_eq!(view[2], state.messages[2]);
        assert_eq!(view[4], state.messages[4]);
        assert!(matches!(&view[3],Message::Tool{call_id,is_error:true,..} if call_id=="b"));
        let first =
            read_projected_evidence(&state, &digest, 0, "/content/model_output/0/text", 0, 257)
                .unwrap();
        assert!(first["json_fragment"].as_str().unwrap().contains("证据"));
        assert!(!first.to_string().contains("PRIVATE-VALUE"));
        let next = first["next_offset"].as_u64().unwrap() as usize;
        let second = read_projected_evidence(
            &state,
            &digest,
            0,
            "/content/model_output/0/text",
            next,
            257,
        )
        .unwrap();
        assert_eq!(second["byte_offset"], next);
        assert!(read_projected_evidence(&state, &digest, 0, "/content/value", 0, 256).is_err());
        assert!(read_projected_evidence(&state, &"0".repeat(64), 0, "", 0, 256).is_err());
        assert!(read_projected_evidence(&state, &digest, 1, "", 0, 256).is_err());
        let mut forged = proposed;
        forged.messages[3] = Message::Tool {
            call_id: "a".into(),
            is_error: false,
            content: json!("forged"),
        };
        let mut unprojected = state.clone();
        unprojected.context_progress.active_projections.clear();
        assert!(ActiveContextProjection::from_update(&unprojected, &forged).is_err());
    }
    #[test]
    fn earlier_closed_group_projects_after_new_input_without_dropping_user_authority() {
        let mut state = original();
        let current = state.messages.len();
        state.messages.push(Message::User {
            content: "new corrective constraint".into(),
        });
        state.hook_progress.input_start_index = Some(current);
        let proposal = update(&state, 2, 5);
        let projection = ActiveContextProjection::from_update(&state, &proposal).unwrap();
        assert_eq!(projection.source_anchor.as_ref().unwrap().index, 1);
        projection.install(&mut state);
        let view = projected_messages(&state).unwrap();
        assert!(
            view.iter().any(
                |m| matches!(m,Message::User{content} if content=="new corrective constraint")
            )
        );
        let carry = ActiveContextProjection::anchored_for_next_turn(&state).unwrap();
        state.context_progress.active_projections = carry;
        state.hook_progress.input_start_index = Some(state.messages.len());
        state.messages.push(Message::User {
            content: "next".into(),
        });
        assert!(projected_messages(&state).is_ok());
        state.messages[1] = Message::User {
            content: "changed original authority".into(),
        };
        assert!(projected_messages(&state).is_err());
    }

    #[test]
    fn fast_json_sizing_matches_serde_to_string_bit_for_bit_across_all_bytes_and_variants() {
        fn ref_text_size(message: &Message) -> (u64, usize) {
            let encoded = serde_json::to_string(message).unwrap();
            let quarters = encoded.chars().fold(0u64, |n, ch| {
                n.saturating_add(if ch.is_ascii() { 1 } else { 6 })
            });
            (quarters.saturating_add(2), encoded.len().saturating_add(2))
        }
        fn ref_visible_model_size(message: &Message) -> (u64, usize) {
            let visible = match message {
                Message::Tool {
                    call_id, is_error, ..
                } => visible_source_message(message).unwrap_or_else(|| Message::Tool {
                    call_id: call_id.clone(),
                    is_error: *is_error,
                    content: json!("[non-text media; provider-specific cost]"),
                }),
                Message::UserParts { content } => Message::UserParts {
                    content: content
                        .iter()
                        .filter(|p| matches!(p, crate::InputPart::Text { .. }))
                        .cloned()
                        .collect(),
                },
                _ => message.clone(),
            };
            ref_text_size(&visible)
        }
        fn ref_visible_or_raw_size(message: &Message) -> (u64, usize) {
            let visible = visible_source_message(message).unwrap_or_else(|| message.clone());
            ref_text_size(&visible)
        }

        // Test every ASCII byte 0x00..=0x7F and representative UTF-8 sequences at
        // every alignment offset 0..=15 relative to the 8-byte SWAR chunk boundary.
        let specials = [
            "\u{0000}", "\u{0008}", "\u{0009}", "\u{000A}", "\u{000C}", "\u{000D}", "\u{001F}",
            " ", "\"", "\\", "\u{007F}", "é", "中文", "\u{2028}", "\u{2029}", "🚀",
        ];
        for align in 0..=15 {
            let prefix = "a".repeat(align);
            for byte in 0u8..=0x7F {
                let mut s = prefix.clone();
                s.push(byte as char);
                s.push_str("tail");
                let encoded = serde_json::to_string(&s).unwrap();
                let expected_q = encoded.chars().fold(0u64, |n, ch| {
                    n.saturating_add(if ch.is_ascii() { 1 } else { 6 })
                });
                assert_eq!(
                    json_string_size(&s),
                    (expected_q, encoded.len()),
                    "ascii byte 0x{byte:02x} align {align}"
                );
            }
            for token in specials {
                let s = format!("{prefix}{token}end");
                let encoded = serde_json::to_string(&s).unwrap();
                let expected_q = encoded.chars().fold(0u64, |n, ch| {
                    n.saturating_add(if ch.is_ascii() { 1 } else { 6 })
                });
                assert_eq!(
                    json_string_size(&s),
                    (expected_q, encoded.len()),
                    "special {token:?} align {align}"
                );
            }
        }

        let media_ref: crate::media::MediaReference = serde_json::from_value(json!({
            "id": crate::media::MediaIncarnation::new().as_str(),
            "declared_mime": "image/png",
            "sha256": "a".repeat(64),
            "byte_len": 1234
        }))
        .unwrap();
        let samples = vec![
            Message::System {
                content: "sys \"quote\" \\ \n 中文 🚀".into(),
            },
            Message::User {
                content: "plain user text over 32 bytes long without escapes 1234567890".into(),
            },
            Message::User {
                content: "\x00\x07\x08\t\n\x0c\r\x1f\"\\\x7f日本語\u{2028}✨".into(),
            },
            Message::UserParts {
                content: vec![crate::InputPart::Text {
                    text: "only text part 中文".into(),
                }],
            },
            Message::UserParts {
                content: vec![
                    crate::InputPart::Text {
                        text: "with media".into(),
                    },
                    crate::InputPart::Media {
                        reference: media_ref.clone(),
                    },
                    crate::InputPart::Image {
                        url: "data:image/png;base64,AAAA".into(),
                    },
                ],
            },
            Message::Assistant {
                content: "assistant no tools 中文 \"escaped\"".into(),
                tool_calls: Vec::new(),
            },
            assistant(&["call-1", "call-2"]),
            Message::Tool {
                call_id: "t1".into(),
                content: json!("plain tool string"),
                is_error: false,
            },
            Message::Tool {
                call_id: "t2".into(),
                content: json!({"tool_id":"read","value":{"secret":"hidden"},"model_output":[{"type":"text","text":"visible 中文"}]}),
                is_error: false,
            },
            Message::Tool {
                call_id: "t3".into(),
                content: json!({"tool_id":"read","value":{"only":"value"},"model_output":[]}),
                is_error: true,
            },
            Message::Tool {
                call_id: "t4".into(),
                content: json!({"tool_id":"read","value":{},"model_output":[{"type":"image","data":"AAAA"}]}),
                is_error: false,
            },
            Message::Tool {
                call_id: "t5".into(),
                content: json!({"content":[{"type":"text","text":"untyped"}],"structuredContent":{"k":1}}),
                is_error: false,
            },
            Message::Tool {
                call_id: "t6".into(),
                content: json!({"content":[{"type":"text","text":"untyped-no-sc"}]}),
                is_error: false,
            },
            Message::Tool {
                call_id: "t7".into(),
                content: json!({"structuredContent":{"only":"sc"}}),
                is_error: false,
            },
            Message::Tool {
                call_id: "t8".into(),
                content: json!({"content":[{"type":"image","data":"BBBB"}]}),
                is_error: false,
            },
            Message::Tool {
                call_id: "t9".into(),
                content: json!({"tool_id":"read","value":{},"model_output":[{"type":"media","reference":media_ref.descriptor()}]}),
                is_error: false,
            },
            Message::Opaque {
                provider: "fixture/v1".into(),
                value: json!({"role":"assistant","reasoning":"中文 🚀"}),
            },
        ];
        for (idx, msg) in samples.iter().enumerate() {
            assert_eq!(
                text_size(msg).unwrap(),
                ref_text_size(msg),
                "text_size mismatch at sample {idx}"
            );
            assert_eq!(
                visible_model_message_size(msg).unwrap(),
                ref_visible_model_size(msg),
                "visible_model_message_size mismatch at sample {idx}"
            );
            assert_eq!(
                visible_or_raw_text_size(msg).unwrap(),
                ref_visible_or_raw_size(msg),
                "visible_or_raw_text_size mismatch at sample {idx}"
            );
        }
    }
}
