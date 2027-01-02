//! Read-only recall, browsing, search, and media selection over certified projected evidence.
use super::{invalid, visible_source_message};
use crate::{Error, Message, RunState, system};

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
