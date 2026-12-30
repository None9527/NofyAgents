use crate::{Error, Message, ToolCall};
// Opaque native commit protocol types permit transparent Checkpointer
// decorators to forward the trusted request/receipt without acquiring
// constructors or mutable access to archived payloads.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
#[doc(hidden)]
pub use crate::context_policy::history_segments::{
    FrozenSnapshotWrite, NativeHistorySeal, NativeHistoryWrite,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Mutex,
};

pub(crate) fn checkpoint_key(name: &str, thread_id: &str) -> String {
    format!("{}:{}{}", name.len(), name, thread_id)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunState {
    /// Last run-tree report committed to this agent's transcript. Not a user
    /// input receipt, authority grant, or acknowledgement on behalf of peers.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub agent_message_cursor: u64,
    #[serde(
        default,
        skip_serializing_if = "crate::mailbox::InputProgress::is_empty"
    )]
    pub input_progress: crate::mailbox::InputProgress,
    #[serde(
        default,
        skip_serializing_if = "crate::recipe::RecipeProgress::is_empty"
    )]
    pub recipe_progress: crate::recipe::RecipeProgress,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_model: Option<crate::model::PendingModel>,
    /// No-progress evidence for a consecutive confirmed length discard.
    /// Cleared by an admissible model response or a new user task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_model_discard: Option<ModelDiscardProgress>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub model_sequence: u64,
    /// Explicit control commands distinguish new hook producers from replayed facts.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub control_sequence: u64,
    pub messages: Vec<Message>,
    /// Optional committed per-task tool provenance, not a second effect log.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub committed_tool_evidence: Vec<crate::task_evidence::CommittedToolEvidence>,
    /// Optional digest-bound native exchange receipts. Legacy policies do not
    /// populate them; raw history remains authoritative.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub native_exchanges: Vec<crate::model::native_epoch::NativeExchangeBoundary>,
    /// Adapter-certified model-only epochs; raw native history remains intact.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub native_epoch_projections: Vec<crate::context_policy::NativeEpochProjection>,
    /// Pure closed-exchange certifications acquired from their producer before release handoff.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub native_scope_proofs: Vec<crate::context_policy::PreparedNativeEpoch>,
    /// Recoverable historical working notes; immutable raw history remains authoritative.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub historical_context_scopes: Vec<crate::context_policy::HistoricalContextScope>,
    /// Explicitly approved current composition's consumption of inherited epoch projections.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_epoch_handoff: Option<crate::context_policy::NativeEpochHandoff>,
    #[serde(default)]
    pub tool_revision: String,
    pub steps: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub pending_tools: VecDeque<ToolCall>,
    /// Task-local negative evidence from explicitly deterministic, read-only
    /// dispatchers, scoped to the exact implementation and argument digest.
    /// Bounded retention is not a limit on model rounds or valid tool calls.
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    pub deterministic_tool_failures: VecDeque<DeterministicToolFailure>,
    /// The sole model-selected terminal call, never supplied by a tool or
    /// mailbox command. It survives checkpoints until that call is resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_result_intent: Option<DirectResultIntent>,
    /// Provenance for the latest direct result; not a synthetic model receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_result: Option<DirectResultReceipt>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub malformed_tool_calls: BTreeMap<String, crate::model::ToolCallParseError>,
    /// A durable intent without a committed result must be reconciled by the
    /// application, never automatically replayed after a crash.
    pub in_flight: Option<ToolCall>,
    pub data: serde_json::Value,
    pub complete: bool,
    pub output: String,
    #[serde(default)]
    pub completion_info: crate::CompletionInfo,
    #[serde(
        default,
        skip_serializing_if = "crate::hooks::progress::HookProgress::is_empty"
    )]
    pub hook_progress: crate::hooks::progress::HookProgress,
    #[serde(
        default,
        skip_serializing_if = "crate::context_policy::ContextProgress::is_empty"
    )]
    pub context_progress: crate::context_policy::ContextProgress,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelDiscardProgress {
    pub signature: String,
    pub control_sequence: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeterministicToolFailure {
    pub key: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DirectResultIntent {
    pub call: ToolCall,
    pub contract_identity: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DirectResultReceipt {
    pub call_id: String,
    pub tool: String,
    pub operation_id: String,
    pub contract_identity: String,
    pub result_sha256: String,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}
impl RunState {
    pub fn has_pending_work(&self) -> bool {
        !self.pending_tools.is_empty()
            || self.in_flight.is_some()
            || self.pending_model.is_some()
            || self.recipe_progress.pending.is_some()
            || self.hook_progress.pending_input.is_some()
            || self.hook_progress.prepared_model.is_some()
            || self.hook_progress.prepared_sources.is_some()
            || self.context_progress.pending.is_some()
            || self.input_progress.pending.is_some()
            || self.input_progress.unacknowledged.is_some()
            || self.input_progress.command.is_some()
            || !self.hook_progress.facts.is_empty()
            || (self.complete
                && self.hook_progress.run_id.is_some()
                && !self.hook_progress.stop_done)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Checkpoint {
    pub version: u32,
    pub revision: u64,
    pub composition: String,
    pub state: RunState,
}

/// An opaque observation of the lease under which writes are authorized.
/// A different or missing scope never certifies that an earlier owner stopped.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointEpoch {
    pub scope: String,
    pub generation: i64,
}

/// One checkpoint compare-and-swap in an atomic group. Every entry must
/// name a distinct logical key and advance its expected revision exactly once.
#[derive(Debug)]
pub struct CheckpointWrite {
    pub key: String,
    pub expected: Option<u64>,
    pub checkpoint: Checkpoint,
}

pub(crate) fn prepare_checkpoint_batch(
    mut writes: Vec<CheckpointWrite>,
) -> Result<Vec<CheckpointWrite>, Error> {
    // Canonical lock order across writers. A repeated key could otherwise
    // silently turn a batch into an ordered series of speculative mutations.
    writes.sort_unstable_by(|a, b| a.key.cmp(&b.key));
    if writes.is_empty()
        || writes
            .windows(2)
            .any(|pair| matches!(pair, [a, b] if a.key == b.key))
        || writes.iter().any(|entry| {
            entry.key.is_empty()
                || entry.key.starts_with("history-segment-v1:")
                || entry.expected.unwrap_or(0).checked_add(1) != Some(entry.checkpoint.revision)
        })
    {
        return Err(Error::Checkpoint("invalid atomic checkpoint batch".into()));
    }
    Ok(writes)
}

#[async_trait]
pub trait Checkpointer: Send + Sync {
    /// Only actual lease-fenced authorities should expose an epoch.
    fn fencing_epoch(&self) -> Option<CheckpointEpoch> {
        None
    }
    /// Only durable backends may certify a completed turn for automatic capture.
    fn is_durable(&self) -> bool {
        false
    }
    async fn load(&self, key: &str) -> Result<Option<Checkpoint>, Error>;
    /// Atomic groups let a logical journal publish a marker, immutable
    /// records and references together, under the same existing authority.
    /// Legacy adapters default to unsupported rather than simulating
    /// atomicity with multiple independent saves.
    fn supports_atomic_batch(&self) -> bool {
        false
    }
    /// Ordered, position-preserving committed reads. Callers may validate
    /// a journal marker/lease across the page to bind a consistent view.
    async fn load_batch(&self, keys: &[String]) -> Result<Vec<Option<Checkpoint>>, Error> {
        let mut rows = Vec::with_capacity(keys.len());
        for key in keys {
            rows.push(self.load(key).await?);
        }
        Ok(rows)
    }
    async fn save_batch(&self, _writes: Vec<CheckpointWrite>) -> Result<(), Error> {
        Err(Error::Checkpoint(
            "checkpoint store does not support atomic groups".into(),
        ))
    }
    /// Optional native operation: publish a frozen root and ordinary CAS
    /// records in one transaction. Unsupported stores retain the logical
    /// full-snapshot batch path; never emulate this with multiple saves.
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    #[doc(hidden)]
    fn supports_frozen_snapshot_batch(&self) -> bool {
        false
    }
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    #[doc(hidden)]
    async fn save_frozen_snapshot_batch(
        &self,
        _snapshot: FrozenSnapshotWrite,
        _writes: Vec<CheckpointWrite>,
    ) -> Result<(), Error> {
        Err(Error::Checkpoint(
            "checkpoint store does not support frozen snapshot groups".into(),
        ))
    }
    /// Compare-and-swap. `expected=None` creates a previously absent thread.
    async fn save(
        &self,
        key: &str,
        expected: Option<u64>,
        checkpoint: Checkpoint,
    ) -> Result<(), Error>;
    /// Internal native history commit hook. Generic SDK Checkpointer
    /// implementations still receive only the ordinary logical checkpoint.
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    #[doc(hidden)]
    async fn save_native(
        &self,
        key: &str,
        expected: Option<u64>,
        write: NativeHistoryWrite,
    ) -> Result<Option<NativeHistorySeal>, Error> {
        use crate::context_policy::history_segments::WriteMode;
        match write.into_mode() {
            WriteMode::Full(checkpoint) => {
                self.save(key, expected, *checkpoint).await?;
                Ok(None)
            }
            WriteMode::Delta { .. } => Err(Error::Checkpoint(
                "checkpoint store does not support native history append".into(),
            )),
        }
    }
    /// A media-producing tool settles its immutable source and exact paired
    /// terminal checkpoint in one native authority transaction. Stores that
    /// do not implement the source catalog must fail rather than fabricate a
    /// readable tool reference.
    async fn save_tool_media(
        &self,
        _key: &str,
        _expected: Option<u64>,
        _checkpoint: Checkpoint,
        _commit: crate::media::ToolMediaCommit,
    ) -> Result<(), Error> {
        Err(Error::Checkpoint(
            "checkpoint store does not support tool media publication".into(),
        ))
    }
}

#[derive(Default)]
pub struct InMemoryCheckpointer(Mutex<BTreeMap<String, Checkpoint>>);

#[async_trait]
impl Checkpointer for InMemoryCheckpointer {
    fn supports_atomic_batch(&self) -> bool {
        true
    }
    async fn load_batch(&self, keys: &[String]) -> Result<Vec<Option<Checkpoint>>, Error> {
        let rows = self
            .0
            .lock()
            .map_err(|_| Error::Checkpoint("store poisoned".into()))?;
        Ok(keys.iter().map(|key| rows.get(key).cloned()).collect())
    }
    async fn save_batch(&self, writes: Vec<CheckpointWrite>) -> Result<(), Error> {
        let writes = prepare_checkpoint_batch(writes)?;
        let mut rows = self
            .0
            .lock()
            .map_err(|_| Error::Checkpoint("store poisoned".into()))?;
        if writes
            .iter()
            .any(|write| rows.get(&write.key).map(|cp| cp.revision) != write.expected)
        {
            return Err(Error::Checkpoint("concurrent thread update".into()));
        }
        for write in writes {
            rows.insert(write.key, write.checkpoint);
        }
        Ok(())
    }
    async fn load(&self, key: &str) -> Result<Option<Checkpoint>, Error> {
        Ok(self
            .0
            .lock()
            .map_err(|_| Error::Checkpoint("store poisoned".into()))?
            .get(key)
            .cloned())
    }
    async fn save(
        &self,
        key: &str,
        expected: Option<u64>,
        checkpoint: Checkpoint,
    ) -> Result<(), Error> {
        let mut rows = self
            .0
            .lock()
            .map_err(|_| Error::Checkpoint("store poisoned".into()))?;
        if rows.get(key).map(|c| c.revision) != expected {
            return Err(Error::Checkpoint("concurrent thread update".into()));
        }
        rows.insert(key.to_string(), checkpoint);
        Ok(())
    }
}
