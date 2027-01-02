//! Active-run context projection. The checkpoint retains original execution
//! messages and input indices; only the model view is shortened.
use super::ContextUpdate;
use crate::{Error, Message, RunState, system};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

mod evidence;
mod indexing;
mod sizing;
#[cfg(test)]
mod tests;

pub use evidence::{
    EvidenceQueryError, browse_projected_evidence, query_projected_evidence,
    read_projected_evidence, search_projected_evidence, select_projected_media,
    select_retained_media,
};
pub(super) use indexing::ordinary_end;
pub use indexing::{
    ProjectionSourceIndex, ProjectionSourceSpan, ValidatedProjectionView,
    projection_indexed_source, projection_source_index, unobserved_result_start,
};
pub use sizing::estimate_model_request_text;
pub(super) use sizing::{text_size, visible_or_raw_text_size, visible_size};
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
