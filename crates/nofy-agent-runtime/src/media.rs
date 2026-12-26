//! Immutable byte data plane for evidence, separate from source ArtifactBundle.
//!
//! This is a trusted storage port, not a model tool or a read authorization.
//! The catalog/owner authority will issue scoped references and fence deletion;
//! a digest or physical blob record never grants access to an Agent.
mod local;
pub use local::LocalMediaBlobStore;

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

/// Exact content identity plus a non-reused physical incarnation. The chunk
/// manifest is storage metadata, never part of a prompt. MIME, ownership and
/// evidence source are intentionally not inferred from these fields.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaBlob {
    incarnation: String,
    sha256: String,
    byte_len: u64,
    chunk_sha256: Vec<String>,
}

impl MediaBlob {
    /// A trusted backend supplies metadata after verifying the actual bytes.
    /// This constructor checks shape, not ownership or source provenance.
    pub fn from_verified_parts(
        incarnation: String,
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
    pub fn incarnation(&self) -> &str {
        &self.incarnation
    }
    pub fn byte_len(&self) -> u64 {
        self.byte_len
    }

    /// Validate data loaded from a trusted catalog before using a backend.
    /// Content identity is verified against the actual bytes on ingest; this
    /// method only validates the immutable manifest's shape.
    pub fn validate(&self) -> Result<(), Error> {
        if self.incarnation.len() != 36
            || !self.incarnation.bytes().enumerate().all(|(i, b)| {
                if [8, 13, 18, 23].contains(&i) {
                    b == b'-'
                } else {
                    b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
                }
            })
            || !canonical_digest(&self.sha256)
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
#[async_trait]
pub trait MediaBlobStore: Send + Sync {
    async fn ingest(
        &self,
        source: MediaByteStream,
        max_bytes: Option<u64>,
    ) -> Result<MediaBlob, Error>;
    async fn read_range(
        &self,
        blob: &MediaBlob,
        range: Range<u64>,
    ) -> Result<MediaByteStream, Error>;
    async fn delete_incarnation(&self, blob: &MediaBlob) -> Result<(), Error>;
}
