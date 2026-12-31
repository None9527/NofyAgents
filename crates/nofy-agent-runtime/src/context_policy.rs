//! Checkpointed context transformations, separate from ephemeral retrieval.
use crate::{Error, Message, ModelRequest, RunContext, RunState};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

mod active;
mod epoch;
mod scope;
pub use epoch::{
    NativeEpochCandidate, NativeEpochHandoff, NativeEpochProjection, PreparedNativeEpoch,
    native_epoch_candidates,
};
pub use scope::{
    HistoricalContextScope, HistoricalScopeSpan, historical_scope_contains_media,
    historical_scope_original, historical_scope_source, historical_scope_spans,
};
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) mod history_catalog;
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) mod history_segments;
#[cfg(any(feature = "sqlite", feature = "network-storage", test))]
pub(crate) mod storage;

/// Storage encoding only; logical checkpoints returned to the agent are restored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredContextSource {
    pub start: usize,
    pub end: usize,
    pub source_digest: String,
}
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) use active::projected_messages_sealed;
pub(crate) use active::visible_epoch_tool;
pub use active::{
    ActiveContextProjection, EvidenceQueryError, ProjectionAnchor, ProjectionSourceIndex,
    ProjectionSourceSpan, ValidatedProjectionView, browse_projected_evidence, closed_groups,
    compact_metadata_message, compact_policy_input, estimate_model_request_text,
    is_compact_binary_block, projected_messages, projection_indexed_source,
    projection_policy_messages, projection_source_index, query_projected_evidence,
    read_projected_evidence, search_projected_evidence, select_projected_media,
    select_retained_media, unobserved_result_start,
};

/// Read-only information supplied to the model-facing catalog, not a
/// permission or a transcript capability.
#[derive(Clone, Copy)]
pub struct ContextEvidenceAvailability(pub bool);

#[async_trait::async_trait]
pub trait ContextPolicy: Send + Sync {
    /// Opt into a model-only projection of closed work in the active turn.
    /// Legacy policies retain their original destructive-history boundary.
    fn allows_active_projection(&self) -> bool {
        false
    }

    /// Opt into consolidation of fully recallable historical user turns.
    fn allows_historical_scopes(&self) -> bool {
        false
    }

    /// Opt into recording exact native response boundaries for later adapter
    /// certification. Existing policies keep their original checkpoint shape.
    fn records_native_exchanges(&self) -> bool {
        false
    }

    /// Opt-in selection is separate from recording and proof. The runtime
    /// supplies only candidate identities/sizing; it owns certification.
    fn selects_native_epochs(&self) -> bool {
        false
    }

    async fn plan_with_native_candidates(
        &self,
        state: &RunState,
        context: &RunContext,
        _candidates: &[NativeEpochCandidate],
    ) -> Result<Option<Value>, Error> {
        self.plan(state, context).await
    }

    /// Plan with lazy native epoch candidate construction.
    /// Policies that check trigger thresholds before enumerating candidates can
    /// avoid calling `load_candidates` when compaction will not run.
    async fn plan_with_native_candidate_loader(
        &self,
        state: &RunState,
        context: &RunContext,
        load_candidates: &(dyn Fn() -> Result<Vec<NativeEpochCandidate>, Error> + Send + Sync),
    ) -> Result<Option<Value>, Error> {
        let candidates = load_candidates()?;
        self.plan_with_native_candidates(state, context, &candidates)
            .await
    }

    fn native_epoch_selection(&self, _plan: &Value) -> Result<Option<String>, Error> {
        Ok(None)
    }

    async fn apply_certified_native_epoch(
        &self,
        _state: &RunState,
        _plan: &Value,
        _epoch: &PreparedNativeEpoch,
        _context: &RunContext,
    ) -> Result<(ContextUpdate, Option<Value>, ContextUpdateKind), Error> {
        Err(Error::Composition(
            "policy has no native epoch implementation".into(),
        ))
    }

    /// Pure final-request advisory/validation after dynamic sources, tools,
    /// middleware and hooks. Opt-in policies may pause before dispatch when
    /// their configured context estimate cannot accommodate the request.
    fn validate_prepared_request(&self, _request: &ModelRequest) -> Result<(), Error> {
        Ok(())
    }

    /// A serializable proposal. No history is changed until its gate permits it.
    async fn plan(&self, state: &RunState, context: &RunContext) -> Result<Option<Value>, Error>;
    async fn apply(
        &self,
        state: &RunState,
        plan: &Value,
        context: &RunContext,
    ) -> Result<ContextUpdate, Error>;

    /// Classify a context update explicitly. Legacy/native implementations
    /// keep the original active-turn inference; a versioned policy may opt
    /// into projection of a closed range in earlier turns of this session.
    async fn apply_context_with_usage(
        &self,
        state: &RunState,
        plan: &Value,
        context: &RunContext,
    ) -> Result<(ContextUpdate, Option<Value>, ContextUpdateKind), Error> {
        let (update, usage) = self.apply_with_usage(state, plan, context).await?;
        let kind = if self.allows_active_projection()
            && state
                .hook_progress
                .input_start_index
                .is_some_and(|start| update.retained_from > start)
        {
            ContextUpdateKind::Projection
        } else {
            ContextUpdateKind::History
        };
        Ok((update, usage, kind))
    }

    /// Carry the native sample's budget identity through the context transformation.
    async fn apply_with_usage(
        &self,
        state: &RunState,
        plan: &Value,
        context: &RunContext,
    ) -> Result<(ContextUpdate, Option<Value>), Error> {
        Ok((self.apply(state, plan, context).await?, None))
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextUpdateKind {
    History,
    Projection,
    HistoricalScope,
}

pub struct ContextUpdate {
    pub messages: Vec<Message>,
    /// Original messages from this index must be retained byte-for-byte.
    pub retained_from: usize,
    /// Start of that exact retained range in the replacement history.
    pub retained_at: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub metadata: Value,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ContextProgress {
    pub step: usize,
    pub sequence: u64,
    pub completed: BTreeSet<String>,
    pub pending: Option<PreparedContext>,
    /// A manual compaction prefix forces a single planning pass for this input.
    /// Normal capacity/relevance policy remains available afterward.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_context_input: Option<usize>,
    /// Policy-local evidence that a certified source did not shrink during
    /// this input. Try a different closed source rather than pay to repeat it.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub rejected_native_epochs: std::collections::BTreeMap<String, BTreeSet<String>>,
    /// Reopen compaction after a failed proactive summary only when the
    /// complete request cannot fit; at most once per additional failed source.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub context_capacity_reopened: std::collections::BTreeMap<String, usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_projections: Vec<ActiveContextProjection>,
    /// References used only inside durable checkpoint encoding. The storage
    /// backend restores logical raw messages and clears these references.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stored_context_sources: Vec<StoredContextSource>,
}
impl ContextProgress {
    /// Consume the next exact rejected-source frontier for a hard capacity
    /// recovery. This does not grant another sample by itself; the normal
    /// context policy still has to select a different eligible source.
    pub(crate) fn reopen_for_capacity(&mut self, policy: &str) -> bool {
        let rejected = self
            .rejected_native_epochs
            .get(policy)
            .map_or(0, BTreeSet::len);
        let last = self
            .context_capacity_reopened
            .get(policy)
            .copied()
            .unwrap_or(0);
        if rejected <= last {
            return false;
        }
        self.context_capacity_reopened
            .insert(policy.to_owned(), rejected);
        self.completed.remove(policy);
        true
    }
    pub fn is_empty(&self) -> bool {
        self.step == 0
            && self.sequence == 0
            && self.completed.is_empty()
            && self.pending.is_none()
            && self.manual_context_input.is_none()
            && self.rejected_native_epochs.is_empty()
            && self.context_capacity_reopened.is_empty()
            && self.active_projections.is_empty()
            && self.stored_context_sources.is_empty()
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PreparedContext {
    pub policy: String,
    pub operation: String,
    pub plan: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_epoch: Option<PreparedNativeEpoch>,
}

#[cfg(test)]
mod capacity_recovery_tests {
    use super::*;

    #[test]
    fn hard_capacity_recovery_consumes_new_failed_source_frontiers_only() {
        let mut progress = ContextProgress::default();
        assert!(!progress.reopen_for_capacity("compact"));
        progress.completed.insert("compact".into());
        progress
            .rejected_native_epochs
            .entry("compact".into())
            .or_default()
            .insert("source-1".into());
        assert!(progress.reopen_for_capacity("compact"));
        assert!(!progress.completed.contains("compact"));
        progress.completed.insert("compact".into());
        assert!(!progress.reopen_for_capacity("compact"));
        assert!(progress.completed.contains("compact"));
        assert!(!progress.reopen_for_capacity("other"));
        let mut progress: ContextProgress =
            serde_json::from_value(serde_json::to_value(&progress).unwrap()).unwrap();
        assert!(!progress.reopen_for_capacity("compact"));
        progress
            .rejected_native_epochs
            .entry("compact".into())
            .or_default()
            .insert("source-2".into());
        assert!(progress.reopen_for_capacity("compact"));
        assert!(!progress.reopen_for_capacity("compact"));
    }
}
