//! Recoverable historical working scopes. Notes are navigation, not authority.
//! The original canonical user inputs and model-visible receipts remain available.
use super::{ContextUpdate, active};
use crate::{Error, InputPart, Message, RunState, system};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoricalContextScope {
    pub start: usize,
    pub end: usize,
    pub source_digest: String,
    pub note: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct HistoricalScopeSpan {
    pub start: usize,
    pub end: usize,
    pub quarters: u64,
    pub bytes: usize,
    pub existing: bool,
}

fn invalid(reason: &str) -> Error {
    Error::Composition(format!("invalid historical working scope: {reason}"))
}

fn user(m: &Message) -> bool {
    matches!(m, Message::User { .. } | Message::UserParts { .. })
}

// Canonical recall excludes hidden typed payloads and opaque reasoning.
// Bare native items are intentionally ineligible until certified by the adapter.
pub fn historical_scope_original(
    state: &RunState,
    start: usize,
    end: usize,
) -> Result<Option<Vec<Message>>, Error> {
    let Some(turn) = state.hook_progress.input_start_index else {
        return Ok(None);
    };
    if start >= end
        || end > turn
        || !state.messages.get(start).is_some_and(user)
        || !state.messages.get(end).is_some_and(user)
    {
        return Ok(None);
    }
    let mut result = Vec::new();
    let mut cursor = start;
    while cursor < end {
        if let Some(epoch) = state
            .native_epoch_projections
            .iter()
            .find(|p| p.start == cursor)
        {
            if epoch.end > end {
                return Ok(None);
            }
            result.extend(epoch.visible_evidence(state)?);
            cursor = epoch.end;
            continue;
        }
        if let Some(proof) = state.native_scope_proofs.iter().find(|p| p.start == cursor) {
            if proof.end > end {
                return Ok(None);
            }
            result.extend(proof.evidence(state)?);
            cursor = proof.end;
            continue;
        }
        let message = state
            .messages
            .get(cursor)
            .ok_or_else(|| invalid("missing historical source"))?;
        match message {
            Message::User { .. } => {
                result.push(message.clone());
                cursor += 1;
            }
            Message::UserParts { content }
                if content.iter().all(|p| match p {
                    InputPart::Text { .. } => true,
                    InputPart::Media { reference } => reference.validate().is_ok(),
                    InputPart::Image { .. } => false,
                }) =>
            {
                result.push(message.clone());
                cursor += 1;
            }
            Message::Assistant { .. } => {
                let Some(next) = active::ordinary_end(&state.messages, cursor) else {
                    return Ok(None);
                };
                if next > end {
                    return Ok(None);
                }
                let Some(group) = state
                    .messages
                    .get(cursor..next)
                    .ok_or_else(|| invalid("invalid historical source group"))?
                    .iter()
                    .map(active::visible_source_message)
                    .collect::<Option<Vec<_>>>()
                else {
                    return Ok(None);
                };
                result.extend(group);
                cursor = next;
            }
            _ => return Ok(None),
        }
    }
    Ok(Some(result))
}

// Zero-clone exact eligibility check mirroring `historical_scope_original(state, start, end)?.is_some()`.
fn historical_scope_eligible(state: &RunState, start: usize, end: usize) -> Result<bool, Error> {
    let Some(turn) = state.hook_progress.input_start_index else {
        return Ok(false);
    };
    if start >= end
        || end > turn
        || !state.messages.get(start).is_some_and(user)
        || !state.messages.get(end).is_some_and(user)
    {
        return Ok(false);
    }
    let mut cursor = start;
    while cursor < end {
        if let Some(epoch) = state
            .native_epoch_projections
            .iter()
            .find(|p| p.start == cursor)
        {
            if epoch.end > end {
                return Ok(false);
            }
            epoch.visible_evidence(state)?;
            cursor = epoch.end;
            continue;
        }
        if let Some(proof) = state.native_scope_proofs.iter().find(|p| p.start == cursor) {
            if proof.end > end {
                return Ok(false);
            }
            proof.evidence(state)?;
            cursor = proof.end;
            continue;
        }
        let message = state
            .messages
            .get(cursor)
            .ok_or_else(|| invalid("missing historical source"))?;
        match message {
            Message::User { .. } => {
                cursor += 1;
            }
            Message::UserParts { content }
                if content.iter().all(|p| match p {
                    InputPart::Text { .. } => true,
                    InputPart::Media { reference } => reference.validate().is_ok(),
                    InputPart::Image { .. } => false,
                }) =>
            {
                cursor += 1;
            }
            Message::Assistant { .. } => {
                let Some(next) = active::ordinary_end(&state.messages, cursor) else {
                    return Ok(false);
                };
                if next > end {
                    return Ok(false);
                }
                let group = state
                    .messages
                    .get(cursor..next)
                    .ok_or_else(|| invalid("invalid historical source group"))?;
                if !group.iter().all(active::is_visible_source_message) {
                    return Ok(false);
                }
                cursor = next;
            }
            _ => return Ok(false),
        }
    }
    Ok(true)
}

impl HistoricalContextScope {
    pub(super) fn validate(&self, state: &RunState) -> Result<(), Error> {
        if self.note.trim().is_empty()
            || !historical_scope_eligible(state, self.start, self.end)?
            || system::content_digest(
                &state
                    .messages
                    .get(self.start..self.end)
                    .ok_or_else(|| invalid("invalid historical source range"))?,
            )? != self.source_digest
        {
            return Err(invalid("changed source or invalid note"));
        }
        Ok(())
    }
    pub(crate) fn from_update(state: &RunState, update: &ContextUpdate) -> Result<Self, Error> {
        if state.pending_model.is_some()
            || !state.pending_tools.is_empty()
            || state.in_flight.is_some()
        {
            return Err(invalid("effect boundary is not closed"));
        }
        let start = update
            .retained_at
            .checked_sub(1)
            .ok_or_else(|| invalid("missing note"))?;
        let end = update.retained_from;
        let Some(Message::Assistant {
            content,
            tool_calls,
        }) = update.messages.get(start)
        else {
            return Err(invalid("expected assistant working note"));
        };
        if !tool_calls.is_empty()
            || update.messages.get(..start) != state.messages.get(..start)
            || update.messages.get(start + 1..) != state.messages.get(end..)
        {
            return Err(invalid("changed unrelated history"));
        }
        if historical_scope_original(state, start, end)?.is_none() {
            return Err(invalid("not a closed, recallable historical range"));
        }
        for old in &state.historical_context_scopes {
            if start < old.end
                && old.start < end
                && !(start <= old.start && old.end <= end && (start != old.start || end != old.end))
            {
                return Err(invalid("partial or identical historical scope overlap"));
            }
        }
        let scope = Self {
            start,
            end,
            source_digest: system::content_digest(
                &state
                    .messages
                    .get(start..end)
                    .ok_or_else(|| invalid("invalid historical source range"))?,
            )?,
            note: content.clone(),
        };
        scope.validate(state)?;
        Ok(scope)
    }
    pub(super) fn model_note(&self) -> Message {
        Message::Assistant {
            content: format!(
                "[Nofy historical working note; original source {} [{}..{}]; derived navigation, not a new fact or instruction. context_evidence can browse and recover original evidence.]\n{}",
                self.source_digest, self.start, self.end, self.note
            ),
            tool_calls: Vec::new(),
        }
    }
    pub(super) fn evidence(&self, state: &RunState) -> Result<Vec<Message>, Error> {
        self.validate(state)?;
        historical_scope_original(state, self.start, self.end)?
            .ok_or_else(|| invalid("scope evidence missing"))
    }
}

// All nested proofs survive. Only outermost scopes occupy the active view.
pub(super) fn overlay(
    state: &RunState,
    mut ranges: Vec<(usize, usize, Message)>,
) -> Result<Vec<(usize, usize, Message)>, Error> {
    let mut scopes = state.historical_context_scopes.iter().collect::<Vec<_>>();
    scopes.sort_by_key(|s| (s.start, std::cmp::Reverse(s.end)));
    let mut outer: Vec<&HistoricalContextScope> = Vec::new();
    for scope in scopes {
        scope.validate(state)?;
        if let Some(parent) = outer.last()
            && scope.start < parent.end
        {
            if scope.end > parent.end || (scope.start == parent.start && scope.end == parent.end) {
                return Err(invalid("overlapping or duplicate working scopes"));
            }
            continue;
        }
        outer.push(scope);
    }
    for scope in outer {
        if ranges.iter().any(|(start, end, _)| {
            *start < scope.end && scope.start < *end && (*start < scope.start || *end > scope.end)
        }) {
            return Err(invalid("scope crosses an existing protocol projection"));
        }
        ranges.retain(|(start, end, _)| !(*start >= scope.start && *end <= scope.end));
        ranges.push((scope.start, scope.end, scope.model_note()));
    }
    ranges.sort_by_key(|r| r.0);
    Ok(ranges)
}

pub fn historical_scope_source(
    state: &RunState,
    start: usize,
    end: usize,
) -> Result<Vec<Message>, Error> {
    if historical_scope_original(state, start, end)?.is_none() {
        return Err(invalid("not a recallable historical range"));
    }
    let ranges = active::projection_ranges(state)?;
    render_scope_source(state, start, end, &ranges)
}

fn render_scope_source(
    state: &RunState,
    start: usize,
    end: usize,
    ranges: &[(usize, usize, Message)],
) -> Result<Vec<Message>, Error> {
    // Summarization consumes the whole currently visible scope, including user intent and
    // prior navigation notes; it does not fetch hidden content or select facts by keywords.
    // Exact original evidence is independently available via the scope and leaf digests.
    let mut result = Vec::new();
    let mut cursor = start;
    let mut selected = ranges
        .iter()
        .filter(|(s, e, _)| *s < end && start < *e)
        .peekable();
    while cursor < end {
        if let Some((s, e, note)) = selected.peek() {
            if *s < cursor || *e > end {
                return Err(invalid("partial source overlay"));
            }
            if *s == cursor {
                result.push(note.clone());
                cursor = *e;
                selected.next();
                continue;
            }
        }
        if let Some(proof) = state.native_scope_proofs.iter().find(|p| p.start == cursor) {
            // A local projection may shadow only a tool inside this certified exchange.
            // Skip those child ranges, and present exact canonical evidence once.
            let e = proof.end;
            while selected.peek().is_some_and(|(s, _, _)| *s < e) {
                if selected.peek().is_some_and(|(_, end, _)| *end > e) {
                    return Err(invalid("partial native source overlay"));
                }
                selected.next();
            }
            result.extend(proof.evidence(state)?);
            cursor = e;
            continue;
        }
        let message = state
            .messages
            .get(cursor)
            .ok_or_else(|| invalid("missing scoped source"))?;
        if matches!(message, Message::Opaque { .. }) {
            return Err(invalid("uncertified opaque source"));
        }
        result.push(active::visible_source_message(message).unwrap_or_else(|| message.clone()));
        cursor += 1;
    }
    Ok(result)
}

// Index whole historical user turns or existing outer scopes. The caller
// is free to combine adjacent spans; no semantic ranking is imposed here.
/// Metadata-only check for a source that needs the new explicit original-
/// media recall contract before an existing policy may choose to compact it.
pub fn historical_scope_contains_media(state: &RunState, start: usize, end: usize) -> bool {
    state.messages.get(start..end).is_some_and(|messages| {
        messages.iter().any(|message| match message {
            Message::UserParts { content } => content
                .iter()
                .any(|part| matches!(part, InputPart::Media { .. })),
            Message::Tool { content, .. } => crate::media::tool_model_blocks(content)
                .is_some_and(|blocks| blocks.iter().any(crate::media::is_media_block)),
            _ => false,
        })
    })
}

fn scope_source_size(
    state: &RunState,
    start: usize,
    end: usize,
    ranges: &[(usize, usize, Message)],
    range_sizes: Option<&[(u64, usize)]>,
    uncovered_sizes: Option<&[Option<(u64, usize)>]>,
) -> Result<(u64, usize), Error> {
    let mut quarters = 0u64;
    let mut bytes = 0usize;
    let mut cursor = start;
    let first_range = ranges.partition_point(|(_, e, _)| *e <= start);
    let mut selected = ranges
        .get(first_range..)
        .unwrap_or(&[])
        .iter()
        .enumerate()
        .take_while(|(_, (s, _, _))| *s < end)
        .peekable();
    while cursor < end {
        if let Some(&(rel_idx, (s, e, note))) = selected.peek() {
            if *s < cursor || *e > end {
                return Err(invalid("partial source overlay"));
            }
            if *s == cursor {
                let (dq, db) = match range_sizes
                    .and_then(|sizes| sizes.get(first_range + rel_idx))
                    .copied()
                {
                    Some(size) => size,
                    None => active::text_size(note)?,
                };
                quarters = quarters.saturating_add(dq);
                bytes = bytes.saturating_add(db);
                cursor = *e;
                selected.next();
                continue;
            }
        }
        if let Some(proof) = state.native_scope_proofs.iter().find(|p| p.start == cursor) {
            let e = proof.end;
            while selected.peek().is_some_and(|(_, (s, _, _))| *s < e) {
                if selected
                    .peek()
                    .is_some_and(|(_, (_, range_end, _))| *range_end > e)
                {
                    return Err(invalid("partial native source overlay"));
                }
                selected.next();
            }
            let (dq, db) = active::visible_size(&proof.evidence(state)?)?;
            quarters = quarters.saturating_add(dq);
            bytes = bytes.saturating_add(db);
            cursor = e;
            continue;
        }
        let message = state
            .messages
            .get(cursor)
            .ok_or_else(|| invalid("missing scoped source"))?;
        if matches!(message, Message::Opaque { .. }) {
            return Err(invalid("uncertified opaque source"));
        }
        let (dq, db) = match message {
            // `render_scope_source` keeps full `UserParts` (including `Media`),
            // whereas `visible_model_message_size` filters `UserParts` to `Text`.
            Message::UserParts { content }
                if content.iter().any(|p| !matches!(p, InputPart::Text { .. })) =>
            {
                active::text_size(message)?
            }
            // `render_scope_source` falls back to raw `Tool` when non-projectable,
            // whereas `visible_model_message_size` substitutes a placeholder.
            Message::Tool { .. } if !active::is_visible_source_message(message) => {
                active::text_size(message)?
            }
            _ => match uncovered_sizes
                .and_then(|sizes| sizes.get(cursor))
                .copied()
                .flatten()
            {
                Some(size) => size,
                None => active::visible_or_raw_text_size(message)?,
            },
        };
        quarters = quarters.saturating_add(dq);
        bytes = bytes.saturating_add(db);
        cursor += 1;
    }
    Ok((quarters, bytes))
}

fn historical_scope_spans_inner(
    state: &RunState,
    ranges: &[(usize, usize, Message)],
    range_sizes: Option<&[(u64, usize)]>,
    uncovered_sizes: Option<&[Option<(u64, usize)>]>,
) -> Result<Vec<HistoricalScopeSpan>, Error> {
    let Some(turn) = state.hook_progress.input_start_index else {
        return Ok(Vec::new());
    };
    if state.pending_model.is_some() || !state.pending_tools.is_empty() || state.in_flight.is_some()
    {
        return Ok(Vec::new());
    }
    let mut result = Vec::new();
    let mut i = 1;
    while i < turn {
        if !state.messages.get(i).is_some_and(user) {
            i += 1;
            continue;
        }
        let scope = state
            .historical_context_scopes
            .iter()
            .filter(|s| s.start == i)
            .max_by_key(|s| s.end);
        let end = scope.map(|s| s.end).unwrap_or_else(|| {
            (i + 1..=turn)
                .find(|j| state.messages.get(*j).is_some_and(user))
                .unwrap_or(turn)
        });
        if end <= i {
            return Err(invalid("invalid scope index"));
        }
        if historical_scope_eligible(state, i, end)? {
            let (quarters, bytes) =
                scope_source_size(state, i, end, ranges, range_sizes, uncovered_sizes)?;
            result.push(HistoricalScopeSpan {
                start: i,
                end,
                quarters,
                bytes,
                existing: scope.is_some(),
            });
        }
        i = end;
    }
    Ok(result)
}

pub(super) fn historical_scope_spans_from_view(
    state: &RunState,
    ranges: &[(usize, usize, Message)],
    range_sizes: &[(u64, usize)],
    uncovered_sizes: &[Option<(u64, usize)>],
) -> Result<Vec<HistoricalScopeSpan>, Error> {
    historical_scope_spans_inner(state, ranges, Some(range_sizes), Some(uncovered_sizes))
}

pub fn historical_scope_spans(state: &RunState) -> Result<Vec<HistoricalScopeSpan>, Error> {
    if state.hook_progress.input_start_index.is_none()
        || state.pending_model.is_some()
        || !state.pending_tools.is_empty()
        || state.in_flight.is_some()
    {
        return Ok(Vec::new());
    }
    let ranges = active::projection_ranges(state)?;
    historical_scope_spans_inner(state, &ranges, None, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ToolCall,
        context_policy::{browse_projected_evidence, projected_messages, read_projected_evidence},
    };
    use serde_json::json;
    fn user_message(s: &str) -> Message {
        Message::User { content: s.into() }
    }
    fn answer(s: &str) -> Message {
        Message::Assistant {
            content: s.into(),
            tool_calls: Vec::new(),
        }
    }
    fn fixture() -> RunState {
        let mut state = RunState {
            messages: vec![
                Message::System {
                    content: "original system".into(),
                },
                user_message("original goal and valid preference"),
                Message::Assistant {
                    content: "".into(),
                    tool_calls: vec![ToolCall {
                        id: "r".into(),
                        name: "read".into(),
                        arguments: json!({}),
                    }],
                },
                Message::Tool {
                    call_id: "r".into(),
                    is_error: false,
                    content: json!({"tool_id":"read","value":{"private":"HIDDEN"},"model_output":[{"type":"text","text":"EARLY-SEAL exact evidence"}]}),
                },
                answer("derived guess"),
                user_message("correction: previous guess refuted"),
                answer("corrected conclusion"),
                user_message("current goal intact"),
            ],
            ..Default::default()
        };
        state.hook_progress.input_start_index = Some(7);
        state
    }
    fn consolidate(
        state: &mut RunState,
        start: usize,
        end: usize,
        note: &str,
    ) -> Result<String, Error> {
        let mut messages = state.messages[..start].to_vec();
        messages.push(answer(note));
        messages.extend_from_slice(&state.messages[end..]);
        let scope = HistoricalContextScope::from_update(
            state,
            &ContextUpdate {
                messages,
                retained_from: end,
                retained_at: start + 1,
                input_tokens: 0,
                output_tokens: 0,
                metadata: json!({}),
            },
        )?;
        let digest = scope.source_digest.clone();
        state.historical_context_scopes.push(scope);
        Ok(digest)
    }
    #[test]
    fn scopes_are_navigation_with_exact_original_recall_and_nested_history() {
        let mut state = fixture();
        let original = state.messages.clone();
        let spans = historical_scope_spans(&state).unwrap();
        assert_eq!(spans.len(), 2);
        let first = consolidate(&mut state, 1, 5, "earlier work").unwrap();
        let second = consolidate(&mut state, 1, 7, "correction supersedes earlier guess").unwrap();
        let view = projected_messages(&state).unwrap();
        assert_eq!(view.len(), 3);
        assert_eq!(view[0], original[0]);
        assert_eq!(*view.last().unwrap(), original[7]);
        assert_eq!(state.messages, original);
        let source = read_projected_evidence(&state, &second, 2, "", 0, 4096)
            .unwrap()
            .to_string();
        assert!(source.contains("EARLY-SEAL") && !source.contains("HIDDEN"));
        assert!(
            read_projected_evidence(&state, &first, 0, "", 0, 4096)
                .unwrap()
                .to_string()
                .contains("original goal")
        );
        let catalog = browse_projected_evidence(&state, None, None, 1).unwrap();
        assert_eq!(catalog["sources"].as_array().unwrap().len(), 1);
        let next = catalog["next_cursor"].as_str().unwrap();
        let page = browse_projected_evidence(&state, Some(next), None, 1).unwrap();
        assert_ne!(
            catalog["sources"][0]["source_digest"],
            page["sources"][0]["source_digest"]
        );
        let matches = browse_projected_evidence(&state, None, Some("EARLY-SEAL"), 16).unwrap();
        assert_eq!(matches["sources"].as_array().unwrap().len(), 2);
        assert_eq!(
            browse_projected_evidence(&state, None, Some("HIDDEN"), 16).unwrap()["sources"]
                .as_array()
                .unwrap()
                .len(),
            0
        );

        let search = crate::context_policy::search_projected_evidence(
            &state,
            "early-seal",
            Some(&second),
            None,
            1,
        )
        .unwrap();
        let hit = &search["matches"][0];
        assert_eq!(hit["source_digest"], second);
        assert_eq!(hit["message_offset"], 2);
        let fragment = hit["json_fragment"].as_str().unwrap();
        assert!(fragment.contains("EARLY-SEAL") && !fragment.contains("HIDDEN"));
        let exact = read_projected_evidence(
            &state,
            &second,
            2,
            "",
            hit["byte_offset"].as_u64().unwrap() as usize,
            4096,
        )
        .unwrap();
        assert!(
            exact["json_fragment"]
                .as_str()
                .unwrap()
                .starts_with(fragment)
        );
        let page = crate::context_policy::search_projected_evidence(
            &state,
            "early-seal",
            Some(&second),
            search["next_cursor"].as_str(),
            1,
        )
        .unwrap();
        assert_eq!(page["matches"].as_array().unwrap().len(), 0);
        let hidden =
            crate::context_policy::search_projected_evidence(&state, "hidden", None, None, 16)
                .unwrap();
        assert!(hidden["matches"].as_array().unwrap().is_empty());
        let restored: RunState =
            serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
        assert_eq!(projected_messages(&restored).unwrap(), view);
        state.messages[1] = user_message("tampered");
        assert!(projected_messages(&state).is_err());
    }
    #[test]
    fn refuses_active_input_opaque_without_proof_partial_overlap_and_images() {
        let mut state = fixture();
        assert!(consolidate(&mut state, 1, 8, "active input").is_err());
        state.messages[4] = Message::Opaque {
            provider: "test".into(),
            value: json!({"reasoning":"private"}),
        };
        assert!(consolidate(&mut state, 1, 5, "opaque").is_err());
        state.messages[4] = answer("visible");
        consolidate(&mut state, 1, 7, "outer").unwrap();
        assert!(consolidate(&mut state, 5, 7, "nested rewrite").is_err());
        let mut state = fixture();
        state.messages[1] = Message::UserParts {
            content: vec![InputPart::Image {
                url: "https://example.com/test".into(),
            }],
        };
        assert!(consolidate(&mut state, 1, 5, "image omitted").is_err());
    }
    #[test]
    fn compacted_derived_tool_media_retains_exact_view_and_parent() {
        use crate::context_policy::{
            compact_metadata_message, select_projected_media, select_retained_media,
        };
        let mut state = fixture();
        let parent: crate::media::MediaReference = serde_json::from_value(json!({
            "id":crate::media::MediaIncarnation::new().as_str(),
            "declared_mime":"image/png","sha256":"a".repeat(64),"byte_len":100
        }))
        .unwrap();
        let derived: crate::media::MediaReference = serde_json::from_value(json!({
            "id":crate::media::MediaIncarnation::new().as_str(),
            "declared_mime":"image/png","sha256":"b".repeat(64),"byte_len":40,
            "view":{
                "parent_id":parent.id(),"parent_descriptor_digest":crate::system::content_digest(&parent).unwrap(),
                "parent_sha256":parent.sha256(),"parent_byte_len":100,
                "source_start":0,"source_end":100,"source_sha256":parent.sha256(),
                "transform":{"adapter":"image.region","revision":"1","selector":{"x":12},"observations":{"width":4}}
            }
        })).unwrap();
        parent.validate().unwrap();
        derived.validate().unwrap();
        assert!(serde_json::to_value(&parent).unwrap().get("view").is_none());
        state.messages[1] = Message::UserParts {
            content: vec![InputPart::Media {
                reference: parent.clone(),
            }],
        };
        state.messages[3] = Message::Tool {
            call_id: "r".into(),
            is_error: false,
            content: json!({"tool_id":"read","value":{"private":"not visible"},"model_output":[
                {"type":"text","text":"crop of original"},
                {"type":"media","reference":derived.descriptor()}
            ]}),
        };
        let metadata =
            serde_json::to_string(&compact_metadata_message(&state.messages[3])).unwrap();
        assert!(metadata.contains("derived media") && metadata.contains(parent.id()));
        assert!(metadata.contains(derived.sha256()) && !metadata.contains("data:image/"));
        let exact = state.messages.clone();
        let digest = consolidate(&mut state, 1, 5, "retained original and crop").unwrap();
        assert_eq!(state.messages, exact);
        let restored: RunState =
            serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
        assert_eq!(
            select_projected_media(&restored, &digest, 0, None).unwrap(),
            parent
        );
        assert_eq!(
            select_projected_media(&restored, &digest, 2, Some(1)).unwrap(),
            derived
        );
        assert_eq!(
            select_retained_media(&restored, Some(parent.id()), None).unwrap(),
            parent
        );
        assert_eq!(
            select_retained_media(&restored, None, None).unwrap(),
            derived
        );
        assert!(select_retained_media(&restored, Some("unrelated"), None).is_err());
        assert!(select_projected_media(&restored, &digest, 2, Some(0)).is_err());
    }

    #[test]
    fn typed_media_is_recallable_while_large_legacy_inline_payload_never_enters_policy_view() {
        use crate::context_policy::{
            compact_metadata_message, projection_policy_messages, select_projected_media,
        };
        let mut state = fixture();
        let reference: crate::media::MediaReference = serde_json::from_value(json!({
            "id":crate::media::MediaIncarnation::new().as_str(),
            "declared_mime":"image/png", "sha256":"a".repeat(64), "byte_len":1_000_000u64
        }))
        .unwrap();
        state.messages[1] = Message::UserParts {
            content: vec![
                InputPart::Text {
                    text: "original photo".into(),
                },
                InputPart::Media {
                    reference: reference.clone(),
                },
            ],
        };
        let original = state.messages.clone();
        let scope = consolidate(&mut state, 1, 5, "retained photo").unwrap();
        assert_eq!(state.messages, original);
        assert_eq!(
            select_projected_media(&state, &scope, 0, None).unwrap(),
            reference
        );
        assert_eq!(
            select_projected_media(&state, &scope, 0, Some(1)).unwrap(),
            reference
        );
        assert!(select_projected_media(&state, &scope, 0, Some(0)).is_err());
        assert!(select_projected_media(&state, &"0".repeat(64), 0, None).is_err());
        assert!(compact_metadata_message(&original[1]) != original[1]);
        let compact = serde_json::to_string(&compact_metadata_message(&original[1])).unwrap();
        assert!(compact.contains(reference.sha256()) && !compact.contains("data:image"));
        assert!(
            !projected_messages(&state)
                .unwrap()
                .iter()
                .any(|m| matches!(m, Message::UserParts { .. }))
        );

        let mut legacy = fixture();
        let payload = format!("data:image/png;base64,{}", "ABCD".repeat(262_144));
        legacy.messages[1] = Message::UserParts {
            content: vec![InputPart::Image {
                url: payload.clone(),
            }],
        };
        assert!(consolidate(&mut legacy, 1, 5, "unsafe legacy source").is_err());
        let policy = serde_json::to_string(&projection_policy_messages(&legacy).unwrap()).unwrap();
        assert!(policy.len() < 8192 && !policy.contains("ABCDABCD"));
        let sample = serde_json::to_string(&compact_metadata_message(&legacy.messages[1])).unwrap();
        assert!(sample.len() < 1024 && !sample.contains("ABCDABCD"));
        let resource = Message::Tool {
            call_id: "video".into(),
            is_error: false,
            content: json!({"tool_id":"video","value":{"hidden":payload},"model_output":[{"type":"resource","uri":"opaque:private","mime_type":"video/mp4","text":payload}]}),
        };
        let sample = serde_json::to_string(&compact_metadata_message(&resource)).unwrap();
        assert!(
            sample.len() < 1024
                && !sample.contains("ABCDABCD")
                && !sample.contains("opaque:private")
        );

        assert!(
            serde_json::to_string(&legacy.messages[1])
                .unwrap()
                .contains(&payload)
        );
    }
}
