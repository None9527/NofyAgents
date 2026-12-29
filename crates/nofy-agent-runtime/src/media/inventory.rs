//! Read-only operator diagnostics. An inventory page is not a GC permit,
//! a model tool or an authoritative absence proof.
use super::MediaIncarnation;
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
use super::{MediaBlob, MediaStage, MediaStageState};
use crate::Error;
use serde::{Deserialize, Serialize};

fn conflict(message: &str) -> Error {
    Error::Checkpoint(format!("media inventory: {message}"))
}

/// Bounded diagnostic scan of native records, not a GC or access permit.
/// Concurrent writes may change the next page; lack of an indexed hint
/// never establishes absence of roots, holds, or physical activity.
#[derive(Clone, Debug)]
pub struct MediaInventoryRequest {
    pub after: Option<MediaIncarnation>,
    pub limit: u32,
}

impl MediaInventoryRequest {
    pub(crate) fn validate(&self) -> Result<(), Error> {
        if !(1..=128).contains(&self.limit) {
            return Err(conflict("inventory page must contain 1..=128 records"));
        }
        if let Some(after) = &self.after {
            after.validate()?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaInventorySourceState {
    Reserved,
    Verified,
    Reachable,
    Abandoned,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaInventoryWriterState {
    Unknown,
    AdmittedUnclosed,
    Closed,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct MediaInventoryEntry {
    pub incarnation: MediaIncarnation,
    pub reference_id: String,
    pub store: String,
    pub source_state: MediaInventorySourceState,
    pub writer_state: MediaInventoryWriterState,
    pub verified_bytes: Option<u64>,
    /// Index observations only. False is not an authoritative absence proof.
    pub indexed_unreleased_read: bool,
    pub indexed_peer_offer: bool,
    /// Exact logical deletion acknowledgement, not a second blob length.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reclamation_confirmed: Option<bool>,
}

/// The inventory alone can retain or nominate a closed abandoned object
/// for further proof. Even NeedsRootAudit cannot authorize reclamation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaRetentionObservation {
    RetainPublished,
    RetainPublishable,
    RetainUnknownWriter,
    RetainReadOrPeer,
    RetainUnverifiedBytes,
    NeedsRootAudit,
    ReclamationPending,
    /// Historical successful adapter acknowledgement, not current
    /// filesystem absence or released disk allocation after storage recovery.
    Reclaimed,
}

impl MediaInventoryEntry {
    pub fn retention_observation(&self) -> MediaRetentionObservation {
        use MediaRetentionObservation as Observation;
        if let Some(confirmed) = self.reclamation_confirmed {
            return if confirmed {
                Observation::Reclaimed
            } else {
                Observation::ReclamationPending
            };
        }
        match self.source_state {
            MediaInventorySourceState::Reachable => return Observation::RetainPublished,
            MediaInventorySourceState::Verified => return Observation::RetainPublishable,
            MediaInventorySourceState::Reserved => return Observation::RetainUnknownWriter,
            MediaInventorySourceState::Abandoned => {}
        }
        if self.writer_state != MediaInventoryWriterState::Closed {
            Observation::RetainUnknownWriter
        } else if self.indexed_unreleased_read || self.indexed_peer_offer {
            Observation::RetainReadOrPeer
        } else if self.verified_bytes.is_none_or(|n| n == 0) {
            Observation::RetainUnverifiedBytes
        } else {
            Observation::NeedsRootAudit
        }
    }

    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn from_catalog_row(
        authority: &str,
        stage: MediaStage,
        incarnation: &str,
        reference_id: &str,
        digest: &str,
        indexed_unreleased_read: bool,
        indexed_peer_offer: bool,
    ) -> Result<Self, Error> {
        let ticket = stage.ticket();
        stage.validate_for(ticket)?;
        if ticket.authority() != authority
            || ticket.incarnation().as_str() != incarnation
            || ticket.reference_id() != reference_id
            || crate::system::content_digest(&stage)? != digest
        {
            return Err(conflict("inventory catalog record identity changed"));
        }
        let (source_state, verified_bytes) = match stage.state() {
            MediaStageState::Reserved => (MediaInventorySourceState::Reserved, None),
            MediaStageState::Verified { blob } => {
                (MediaInventorySourceState::Verified, Some(blob.byte_len()))
            }
            MediaStageState::Reachable { blob } => {
                (MediaInventorySourceState::Reachable, Some(blob.byte_len()))
            }
            MediaStageState::Abandoned { verified } => (
                MediaInventorySourceState::Abandoned,
                verified.as_ref().map(MediaBlob::byte_len),
            ),
        };
        let writer_state = if stage.writer_closed() {
            MediaInventoryWriterState::Closed
        } else if stage.writer_admitted() {
            MediaInventoryWriterState::AdmittedUnclosed
        } else {
            MediaInventoryWriterState::Unknown
        };
        Ok(Self {
            incarnation: ticket.incarnation().clone(),
            reference_id: reference_id.into(),
            store: ticket.store().into(),
            source_state,
            writer_state,
            verified_bytes,
            indexed_unreleased_read,
            indexed_peer_offer,
            reclamation_confirmed: stage.reclamation().map(|record| record.confirmed()),
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct MediaInventoryPage {
    pub entries: Vec<MediaInventoryEntry>,
    /// Resume after this exact incarnation; no snapshot spanning pages.
    pub next_after: Option<MediaIncarnation>,
}

impl MediaInventoryPage {
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn bounded(mut entries: Vec<MediaInventoryEntry>, limit: u32) -> Self {
        let more = entries.len() > limit as usize;
        entries.truncate(limit as usize);
        let next_after = if more {
            entries.last().map(|entry| entry.incarnation.clone())
        } else {
            None
        };
        Self {
            entries,
            next_after,
        }
    }
}

/// Location of a positive typed media reference in a logical checkpoint.
/// These observations neither authorize an original read nor prove that
/// other checkpoints, operations, or storage placements contain no roots.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointMediaPosition {
    History,
    CapturedInput,
    PendingModel,
    PreparedModel,
    PreparedSource,
    HookInput,
    ContextProjection,
    PendingMailbox,
    UnacknowledgedMailbox,
    UserToolDelivery,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CheckpointMediaObservation {
    pub reference: super::MediaReference,
    pub positions: std::collections::BTreeSet<CheckpointMediaPosition>,
}

/// One verified logical checkpoint, including materialized archived history.
/// Deliberately no "eligible for deletion", global completeness, or access bit.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CheckpointMediaEvidence {
    pub revision: u64,
    pub references: Vec<CheckpointMediaObservation>,
    /// Parent IDs are conservative retain hints, never read grants.
    pub derived_parent_ids: std::collections::BTreeSet<String>,
    /// There are opaque/provider/application values not interpreted as typed
    /// media positions. An absence inference is not valid.
    pub opaque_positions: bool,
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
impl CheckpointMediaEvidence {
    pub(crate) fn observe(cp: &crate::Checkpoint) -> Result<Self, Error> {
        if cp.version != 1 || !cp.state.context_progress.stored_context_sources.is_empty() {
            return Err(conflict(
                "checkpoint evidence requires restored logical history",
            ));
        }
        Self::observe_state(cp.revision, &cp.state)
    }

    // Used also for a native write plan's changed tail/metadata. No claim
    // that this partial view is the entire committed logical transcript.
    pub(crate) fn observe_state(revision: u64, state: &crate::RunState) -> Result<Self, Error> {
        use crate::{
            Message, ModelRequest,
            mailbox::{MailDelivery, MailInput},
        };
        use CheckpointMediaPosition as Position;
        use std::collections::{BTreeMap, BTreeSet};

        let mut refs: BTreeMap<String, CheckpointMediaObservation> = BTreeMap::new();
        let mut parents = BTreeSet::new();
        let mut opaque = !state.data.is_null()
            || state.in_flight.is_some()
            || !state.pending_tools.is_empty()
            || state.context_progress.pending.is_some()
            || state.recipe_progress.pending.is_some()
            || state.hook_progress.prepared_tool.is_some()
            || !state.hook_progress.facts.is_empty();

        let mut add = |reference: super::MediaReference, position| -> Result<(), Error> {
            reference.validate()?;
            if let Some(view) = reference.view() {
                parents.insert(view.parent_id.clone());
            }
            let entry = refs.entry(reference.id().to_owned()).or_insert_with(|| {
                CheckpointMediaObservation {
                    reference: reference.clone(),
                    positions: BTreeSet::new(),
                }
            });
            if entry.reference != reference {
                return Err(conflict("conflicting checkpoint media descriptors"));
            }
            entry.positions.insert(position);
            Ok(())
        };
        {
            let mut messages = |messages: &[Message], position| -> Result<(), Error> {
                for message in messages {
                    // Provider-native opaque items need a coverage contract.
                    // Ordinary closed tool exchanges use the existing typed
                    // model-output media block contract instead.
                    opaque |= matches!(message, Message::Opaque { .. });
                    for reference in super::message_media_references(message)? {
                        add(reference, position)?;
                    }
                }
                Ok(())
            };
            messages(&state.messages, Position::History)?;
            for captured in state.input_progress.capture.values() {
                messages(std::slice::from_ref(captured), Position::CapturedInput)?;
            }
            if let Some(pending) = &state.pending_model {
                messages(&pending.request.messages, Position::PendingModel)?;
            }
            if let Some(prepared) = &state.hook_progress.prepared_model {
                let request: ModelRequest = ModelRequest::deserialize(&prepared.request)
                    .map_err(|_| conflict("invalid prepared model request in checkpoint"))?;
                messages(&request.messages, Position::PreparedModel)?;
            }
            if let Some(prepared) = &state.hook_progress.prepared_sources {
                messages(&prepared.messages, Position::PreparedSource)?;
            }
            if let Some(input) = &state.hook_progress.pending_input {
                messages(std::slice::from_ref(input), Position::HookInput)?;
            }
            for projection in &state.context_progress.active_projections {
                messages(
                    std::slice::from_ref(&projection.summary),
                    Position::ContextProjection,
                )?;
            }
        }
        let mut delivery = |delivery: &MailDelivery, position| -> Result<(), Error> {
            delivery.validate()?;
            match &delivery.envelope.input {
                MailInput::PeerMedia { offer } => add(offer.reference().clone(), position)?,
                MailInput::Tool { .. } => opaque = true,
                _ => {
                    for (_, reference) in super::mailbox_media_references(&delivery.envelope)? {
                        add(reference.clone(), position)?;
                    }
                }
            }
            Ok(())
        };
        if let Some(pending) = &state.input_progress.pending {
            delivery(pending, Position::PendingMailbox)?;
        }
        if let Some(ack) = &state.input_progress.unacknowledged {
            delivery(&ack.delivery, Position::UnacknowledgedMailbox)?;
        }
        if let Some(command) = &state.input_progress.command {
            delivery(&command.delivery, Position::UserToolDelivery)?;
        }
        Ok(Self {
            revision,
            references: refs.into_values().collect(),
            derived_parent_ids: parents,
            opaque_positions: opaque,
        })
    }
}

/// Conservative media history audit, not a deletion decision. Positive
/// observations include old retained chunks even when they no longer have
/// a current logical head. Other Runtime sources and backend liveness are
/// separate obligations. Network diagnostics may race writers.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct MediaHistoryAudit {
    pub reference_id: String,
    pub logical_checkpoints: u64,
    pub legacy_companions: u64,
    pub retained_chunks: u64,
    pub matching_checkpoints: Vec<String>,
    pub matching_legacy_companions: Vec<String>,
    pub matching_chunks: Vec<String>,
    pub opaque_checkpoints: u64,
    pub opaque_chunks: u64,
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
impl MediaHistoryAudit {
    pub(crate) fn new(reference_id: &str) -> Result<Self, Error> {
        MediaIncarnation::parse(reference_id.to_owned())?;
        Ok(Self {
            reference_id: reference_id.to_owned(),
            logical_checkpoints: 0,
            legacy_companions: 0,
            retained_chunks: 0,
            matching_checkpoints: Vec::new(),
            matching_legacy_companions: Vec::new(),
            matching_chunks: Vec::new(),
            opaque_checkpoints: 0,
            opaque_chunks: 0,
        })
    }

    fn increment(n: &mut u64) -> Result<(), Error> {
        *n = n
            .checked_add(1)
            .ok_or_else(|| conflict("history audit count overflow"))?;
        Ok(())
    }

    pub(crate) fn checkpoint(&mut self, key: &str, cp: &crate::Checkpoint) -> Result<(), Error> {
        let evidence = CheckpointMediaEvidence::observe(cp)?;
        let pinned = evidence
            .references
            .iter()
            .any(|r| r.reference.id() == self.reference_id)
            || evidence.derived_parent_ids.contains(&self.reference_id);
        if key.starts_with("context-source-v1:") || key.starts_with("history-segment-v1:") {
            // These rows are retained even when detached from their old
            // root. Their typed references are observations, not proof
            // of authority or of a currently attached lineage.
            Self::increment(&mut self.legacy_companions)?;
            if pinned {
                self.matching_legacy_companions.push(key.to_owned());
            }
        } else {
            Self::increment(&mut self.logical_checkpoints)?;
            if pinned {
                self.matching_checkpoints.push(key.to_owned());
            }
        }
        if evidence.opaque_positions {
            Self::increment(&mut self.opaque_checkpoints)?;
        }
        Ok(())
    }

    pub(crate) fn chunk(&mut self, id: &str, messages: &[crate::Message]) -> Result<(), Error> {
        use crate::Message;
        let mut pinned = false;
        let mut opaque = false;
        for message in messages {
            opaque |= matches!(message, Message::Opaque { .. });
            for reference in super::message_media_references(message)? {
                pinned |= reference.id() == self.reference_id
                    || reference
                        .view()
                        .is_some_and(|view| view.parent_id == self.reference_id);
            }
        }
        Self::increment(&mut self.retained_chunks)?;
        if opaque {
            Self::increment(&mut self.opaque_chunks)?;
        }
        if pinned {
            self.matching_chunks.push(id.to_owned());
        }
        Ok(())
    }
}
