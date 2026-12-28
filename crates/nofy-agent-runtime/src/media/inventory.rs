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
}

impl MediaInventoryEntry {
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
