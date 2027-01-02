//! Certified source range validation and lazy candidate indexing for context compaction.
use super::sizing::{visible_model_message_size, visible_or_raw_text_size};
use super::{
    closed_groups, invalid, is_visible_source_message, projection_ranges, visible_source_message,
};
use crate::{Error, Message, RunState};
use serde::Serialize;
use std::collections::BTreeSet;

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

pub(in super::super) fn ordinary_end(messages: &[Message], start: usize) -> Option<usize> {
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
    ) -> Result<Vec<super::super::HistoricalScopeSpan>, Error> {
        if state.messages.len() != self.message_count {
            return Err(invalid("state changed after projection validation"));
        }
        super::super::scope::historical_scope_spans_from_view(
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
