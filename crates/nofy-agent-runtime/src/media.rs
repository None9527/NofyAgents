//! Immutable byte data plane for evidence, separate from source ArtifactBundle.
//!
//! This is a trusted storage port, not a model tool or a read authorization.
//! The catalog/owner authority will issue scoped references and fence deletion;
//! a digest or physical blob record never grants access to an Agent.
mod handoff;
mod inventory;
mod local;
mod model_input;
mod read;
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) mod reclamation;
mod stage;
mod tool;
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) use handoff::{HistoricalPeerMedia, PeerMediaRecord};
pub use handoff::{PeerMediaIntent, PeerMediaOffer};
pub use inventory::{
    CheckpointMediaEvidence, CheckpointMediaObservation, CheckpointMediaPosition,
    MediaHistoryAudit, MediaInventoryEntry, MediaInventoryPage, MediaInventoryRequest,
    MediaInventorySourceState, MediaInventoryWriterState, MediaRetentionObservation,
};
pub use local::LocalMediaBlobStore;
pub(crate) use model_input::OriginalMediaReader;
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) use model_input::ResolverHandle;
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) use model_input::message_media_references;
pub(crate) use model_input::{
    OriginalMediaBinding, admit_committed_model_media, bind_child_media, bind_tool_media,
};
pub use model_input::{
    has_media_references, is_media_block, media_block_reference, media_navigation_available,
    media_view_available, model_media_references, read_original_media_range_to,
    read_original_model_media, tool_model_blocks, tool_model_blocks_mut,
    validate_original_model_media,
};
pub use nofy_tool::runtime::{MediaViewProvenance, MediaViewTransform};
pub use read::{
    HistoricalMediaReadRequest, JobMediaReadCatalog, MediaRangeObservation, MediaRangeSink,
    MediaReadAdmission, MediaReadGrant, MediaReadRecord, MediaReadRequest, MediaStoreResolver,
    read_context_media_range_to, read_historical_job_bytes, read_original_job_bytes,
    read_original_job_range_to,
};
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) use read::{PeerReadProof, verify_peer_original_source};
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) use read::{
    verify_published_job_source, verify_published_mailbox_source, verify_published_tool_source,
};
pub use stage::*;
pub(crate) use tool::ToolMediaScope;
pub use tool::{
    ToolMediaCommit, ToolMediaParentRead, offer_tool_media, read_tool_media_parent,
    stage_tool_derived_media, stage_tool_media, tool_media_available,
};

/// Optional media catalog issued by the same Runtime authority, never an independent side database.
pub trait MediaCatalog: MediaStageCatalog + JobMediaReadCatalog {}
impl<T: MediaStageCatalog + JobMediaReadCatalog> MediaCatalog for T {}

use crate::Error;
use async_trait::async_trait;
use futures::stream::BoxStream;
use serde::{Deserialize, Serialize};
use std::ops::Range;

/// Physical integrity chunk size, not a context or model input limit. Range
/// reads verify only touched chunks; even a long video is never read in full
/// just to validate a short requested interval.
pub const MEDIA_INTEGRITY_CHUNK: usize = 1024 * 1024;

pub type MediaByteStream = BoxStream<'static, Result<Vec<u8>, Error>>;

fn invalid(reason: &str) -> Error {
    Error::Checkpoint(format!("invalid media blob: {reason}"))
}

fn canonical_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A catalog reserves this identity durably before starting an ingest. The
/// same physical locator is never reused for a new object, even after deletion.
/// This is a storage identity, not an access capability.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MediaIncarnation(String);

impl MediaIncarnation {
    pub fn new() -> Self {
        Self(nofy_tool::protocol::ToolCallId::new_v7().to_string())
    }

    pub fn parse(value: String) -> Result<Self, Error> {
        let id = Self(value);
        id.validate()?;
        Ok(id)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn validate(&self) -> Result<(), Error> {
        if self.0.len() != 36
            || !self.0.bytes().enumerate().all(|(i, b)| {
                if [8, 13, 18, 23].contains(&i) {
                    b == b'-'
                } else {
                    b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
                }
            })
        {
            return Err(invalid("physical incarnation"));
        }
        Ok(())
    }
}

impl Default for MediaIncarnation {
    fn default() -> Self {
        Self::new()
    }
}

/// Exact content identity plus a non-reused physical incarnation. The chunk
/// manifest is storage metadata, never part of a prompt. MIME, ownership and
/// evidence source are intentionally not inferred from these fields.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaBlob {
    incarnation: MediaIncarnation,
    sha256: String,
    byte_len: u64,
    chunk_sha256: Vec<String>,
}

impl MediaBlob {
    /// A trusted backend supplies metadata after verifying the actual bytes.
    /// This constructor checks shape, not ownership or source provenance.
    pub fn from_verified_parts(
        incarnation: MediaIncarnation,
        sha256: String,
        byte_len: u64,
        chunk_sha256: Vec<String>,
    ) -> Result<Self, Error> {
        let blob = Self {
            incarnation,
            sha256,
            byte_len,
            chunk_sha256,
        };
        blob.validate()?;
        Ok(blob)
    }

    pub fn chunk_sha256(&self) -> &[String] {
        &self.chunk_sha256
    }
    pub fn sha256(&self) -> &str {
        &self.sha256
    }
    pub fn incarnation(&self) -> &MediaIncarnation {
        &self.incarnation
    }
    pub fn byte_len(&self) -> u64 {
        self.byte_len
    }

    /// Validate data loaded from a trusted catalog before using a backend.
    /// Content identity is verified against the actual bytes on ingest; this
    /// method only validates the immutable manifest's shape.
    pub fn validate(&self) -> Result<(), Error> {
        self.incarnation.validate()?;
        if !canonical_digest(&self.sha256)
            || self.byte_len == 0
            || self.chunk_sha256.len() as u64
                != self.byte_len.div_ceil(MEDIA_INTEGRITY_CHUNK as u64)
            || self
                .chunk_sha256
                .iter()
                .any(|digest| !canonical_digest(digest))
        {
            return Err(invalid("identity or chunk manifest"));
        }
        Ok(())
    }

    pub fn validate_range(&self, range: &Range<u64>) -> Result<(), Error> {
        self.validate()?;
        if range.start >= range.end || range.end > self.byte_len {
            return Err(invalid("byte range"));
        }
        Ok(())
    }
}

/// Plug-in data plane. A catalog must store a verified MediaBlob, commit
/// reachability and acquire the original scoped read lease before calling
/// read_range. delete_incarnation is only for a validated catalog GC ticket,
/// never for ordinary tool/model callers. A backend must not reuse locators,
/// even if identical bytes are reingested after an uncertain delete ACK.
/// A backend read must not leave detached physical readers after returning an
/// error, EOF, or yielding a completed chunk and then being dropped. An
/// abandoned in-flight read is not proof of quiescence.
/// The caller commits the incarnation as staging *before* ingest. A crash
/// between durable byte publication and receipt acceptance can thus be
/// reconciled/deleted by that exact identity without guessing paths or hashes.
#[async_trait]
pub trait MediaBlobStore: Send + Sync {
    async fn ingest(
        &self,
        incarnation: &MediaIncarnation,
        source: MediaByteStream,
        max_bytes: Option<u64>,
    ) -> Result<MediaBlob, Error>;
    /// Optional physical writer closure proof. The default preserves existing
    /// heterogeneous stores: verified content alone does not prove quiescence.
    /// An implementing backend must wait for all physical work before attesting.
    async fn ingest_with_closure(
        &self,
        ticket: &MediaStageTicket,
        source: MediaByteStream,
        max_bytes: Option<u64>,
    ) -> Result<(MediaBlob, Option<MediaWriterClosure>), Error> {
        self.ingest(ticket.incarnation(), source, max_bytes)
            .await
            .map(|blob| (blob, None))
    }
    /// Return only the requested byte interval, checking all touched
    /// immutable manifest chunks before yielding their slices. An adapter
    /// returning unverified storage bytes does not implement this contract.
    async fn read_range(
        &self,
        blob: &MediaBlob,
        range: Range<u64>,
    ) -> Result<MediaByteStream, Error>;
    /// Explicit capability for exact-incarnation, idempotent physical
    /// reclamation. Heterogeneous stores retain data until they prove this.
    fn supports_reclamation(&self) -> bool {
        false
    }
    async fn delete_incarnation(&self, incarnation: &MediaIncarnation) -> Result<(), Error>;
}
