//! Original submitted-job media read authority. This is a trusted storage
//! port, never an Agent tool or a lookup by digest. History/branch grants
//! deliberately remain unavailable until their lineage is independently proven.
use super::{
    JobMediaOrigin, MediaBlob, MediaIncarnation, MediaReference, MediaStage, MediaStageState,
};
use crate::{
    Error,
    lease::Lease,
    runtime_contract::{JobStatus, ProgramJobRecord},
};
use serde::{Deserialize, Serialize};
use std::ops::Range;

fn invalid(reason: &str) -> Error {
    Error::Checkpoint(format!("media read: {reason}"))
}

/// A fresh reader identity is allocated *before* the acquisition transaction.
/// Replaying it after lost ACK is valid only with identical original binding.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaReadRequest {
    id: MediaIncarnation,
    origin: JobMediaOrigin,
    reference: MediaReference,
    start: u64,
    end: u64,
}
impl MediaReadRequest {
    pub fn fresh(
        origin: JobMediaOrigin,
        reference: MediaReference,
        range: Range<u64>,
    ) -> Result<Self, Error> {
        let request = Self {
            id: MediaIncarnation::new(),
            origin,
            reference,
            start: range.start,
            end: range.end,
        };
        request.validate()?;
        Ok(request)
    }
    pub fn id(&self) -> &MediaIncarnation {
        &self.id
    }
    pub fn origin(&self) -> &JobMediaOrigin {
        &self.origin
    }
    pub fn reference(&self) -> &MediaReference {
        &self.reference
    }
    pub fn range(&self) -> Range<u64> {
        self.start..self.end
    }
    pub fn validate(&self) -> Result<(), Error> {
        self.id.validate()?;
        self.origin.validate()?;
        self.reference.validate()?;
        if self.start >= self.end || self.end > self.reference.byte_len() {
            return Err(invalid("raw range outside original bytes"));
        }
        Ok(())
    }
}

/// Small immutable durable binding; no chunk manifest or raw content is
/// duplicated into the hold table. Released identities are tombstones,
/// preventing a lost release ACK from reviving a read.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaReadRecord {
    request: MediaReadRequest,
    job_digest: String,
    authority: String,
    lease_key: String,
    lease_owner: String,
    lease_fence: i64,
    store: String,
    incarnation: MediaIncarnation,
    released: bool,
}
impl MediaReadRecord {
    pub fn id(&self) -> &str {
        self.request.id.as_str()
    }
    pub fn incarnation(&self) -> &str {
        self.incarnation.as_str()
    }
    pub fn released(&self) -> bool {
        self.released
    }
    pub fn authority(&self) -> &str {
        &self.authority
    }
    pub fn validate(&self) -> Result<(), Error> {
        self.request.validate()?;
        self.incarnation.validate()?;
        if !super::canonical_digest(&self.job_digest)
            || self.authority.is_empty()
            || self.authority.len() > 16384
            || self.lease_key.is_empty()
            || self.lease_owner.is_empty()
            || self.lease_fence <= 0
            || self.store.is_empty()
            || self.store.len() > 1024
        {
            return Err(invalid("invalid durable hold identity"));
        }
        Ok(())
    }
    /// The release proves only that the original caller ended its own read.
    /// A new worker or elapsed lease TTL never releases another reader.
    pub fn finish(&self, original: &Self) -> Result<Self, Error> {
        self.validate()?;
        original.validate()?;
        let mut expected = original.clone();
        expected.released = self.released;
        if *self != expected || original.released {
            return Err(invalid("release differs from original reader"));
        }
        let mut result = self.clone();
        result.released = true;
        Ok(result)
    }
}

/// Non-serializable trusted grant, constructed only from the native transaction.
/// Transport/storage code must hold it until its actual byte stream is closed.
/// Future reader retirement must independently prove worker quiescence.
#[derive(Debug)]
pub struct MediaReadGrant {
    record: MediaReadRecord,
    blob: MediaBlob,
}
impl MediaReadGrant {
    pub fn blob(&self) -> &MediaBlob {
        &self.blob
    }
    pub fn store_identity(&self) -> &str {
        &self.record.store
    }
    pub fn range(&self) -> Range<u64> {
        self.record.request.range()
    }
    pub fn reference(&self) -> &MediaReference {
        &self.record.request.reference
    }
    pub fn record(&self) -> &MediaReadRecord {
        &self.record
    }
    /// Prepare a candidate from exact native records. Implementations must
    /// verify the real live lease and active job and commit this hold in their
    /// own transaction before returning it. This constructor alone has no
    /// authority or persistence and is not a model-facing read operation.
    pub fn authorize(
        lease: &Lease,
        job: &ProgramJobRecord,
        stage: &MediaStage,
        request: &MediaReadRequest,
    ) -> Result<Self, Error> {
        request.validate()?;
        stage.validate_for(stage.ticket())?;
        job.submission.validate()?;
        let submission = &job.submission;
        let origin = request.origin();
        let actual = submission.input.as_ref().and_then(|input| {
            usize::try_from(origin.attachment_index)
                .ok()
                .and_then(|i| input.attachments.get(i))
        });
        if job.status != JobStatus::Running
            || submission.run_id != origin.run_id
            || submission.thread_id != origin.thread_id
            || submission.thread_key() != lease.key()
            || stage.ticket().authority() != lease.authority()
            || stage.ticket().origin() != origin
            || &stage.reference()? != request.reference()
            || !matches!(actual, Some(crate::InputPart::Media { reference }) if reference == request.reference())
        {
            return Err(invalid(
                "reader is not the active original admitted job/source",
            ));
        }
        let MediaStageState::Reachable { blob } = stage.state() else {
            return Err(invalid("original media has not been published"));
        };
        let record = MediaReadRecord {
            request: request.clone(),
            job_digest: job.digest.clone(),
            authority: lease.authority().into(),
            lease_key: lease.key().into(),
            lease_owner: lease.owner().into(),
            lease_fence: lease.fence(),
            store: stage.ticket().store().into(),
            incarnation: blob.incarnation().clone(),
            released: false,
        };
        record.validate()?;
        Ok(Self {
            record,
            blob: blob.clone(),
        })
    }
    pub fn verify_replay(&self, prior: &MediaReadRecord) -> Result<(), Error> {
        prior.validate()?;
        if prior != &self.record || prior.released {
            return Err(invalid("read identity reused or already released"));
        }
        Ok(())
    }
}

/// An exact acquisition replay observes the existing hold without minting a
/// second physical reader. A caller that lost the original grant must allocate
/// a fresh reader ID; the old hold remains pinned until positively retired.
#[derive(Debug)]
pub enum MediaReadAdmission {
    Granted(Box<MediaReadGrant>),
    AlreadyHeld,
}

#[async_trait::async_trait]
pub trait JobMediaReadCatalog: Send + Sync {
    /// Check live lease, real running job, immutable job digest and exact
    /// original reference within the same transaction as the read hold.
    async fn hold_job_media(
        &self,
        lease: &Lease,
        request: &MediaReadRequest,
    ) -> Result<MediaReadAdmission, Error>;
    /// Completed physical read, including an exact replay after release ACK
    /// loss. It cannot extend a lease or acquire a new read.
    async fn finish_media_read(&self, grant: &MediaReadGrant) -> Result<(), Error>;
}

/// Resolve only a trusted, catalog-issued store identity. Implementations are
/// installed by the Host/SDK; the Agent never supplies a file path or URL.
/// Returning a backend is not a read permission.
pub trait MediaStoreResolver: Send + Sync {
    fn resolve(&self, identity: &str) -> Result<std::sync::Arc<dyn super::MediaBlobStore>, Error>;
}

/// Transient original-byte materialization for native wire encoders. Only a
/// live original-job grant authorizes the read. No bytes enter a checkpoint or
/// the catalog. This path is for representations requiring the complete input;
/// large range/derived-view streaming has its own adapter contract.
///
/// The optional capacity is a real route/materialization constraint, not an
/// Agent context preference. An explicit cancellation is observed between
/// completed backend reads; an aborted worker leaves the hold pinned.
pub async fn read_original_job_bytes(
    catalog: &dyn JobMediaReadCatalog,
    resolver: &dyn MediaStoreResolver,
    lease: &Lease,
    request: &MediaReadRequest,
    max_bytes: Option<u64>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Vec<u8>, Error> {
    request.validate()?;
    let len = request.reference().byte_len();
    if request.range() != (0..len) {
        return Err(invalid(
            "whole original materialization requires the full range",
        ));
    }
    if max_bytes.is_some_and(|max| len > max) || usize::try_from(len).is_err() {
        return Err(invalid("original exceeds materialization capacity"));
    }
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    let MediaReadAdmission::Granted(grant) = catalog.hold_job_media(lease, request).await? else {
        return Err(invalid("original read grant was not newly issued"));
    };
    // The stream exists only in this future, never as an escaped caller-owned
    // value. Finish after EOF/error or at an observed quiescent chunk boundary.
    let result = collect_original(resolver, &grant, cancel).await;
    catalog.finish_media_read(&grant).await?;
    result
}

async fn collect_original(
    resolver: &dyn MediaStoreResolver,
    grant: &MediaReadGrant,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Vec<u8>, Error> {
    use futures::StreamExt;
    use sha2::{Digest, Sha256};
    let store = resolver.resolve(grant.store_identity())?;
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    let mut stream = store.read_range(grant.blob(), grant.range()).await?;
    let expected = grant.reference().byte_len();
    let mut bytes = Vec::new();
    let mut hash = Sha256::new();
    let mut total = 0u64;
    loop {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        // Do not race cancellation against a pending backend chunk read.
        // If the supervisor aborts the future, the durable hold is retained.
        let Some(chunk) = stream.next().await else {
            break;
        };
        let chunk = chunk?;
        total = total
            .checked_add(chunk.len() as u64)
            .ok_or_else(|| invalid("original byte length overflow"))?;
        if chunk.is_empty() || total > expected {
            return Err(invalid("backend returned an invalid original byte stream"));
        }
        bytes
            .try_reserve(chunk.len())
            .map_err(|_| invalid("original materialization allocation failed"))?;
        hash.update(&chunk);
        bytes.extend_from_slice(&chunk);
    }
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    if total != expected || format!("{:x}", hash.finalize()) != grant.reference().sha256() {
        return Err(invalid(
            "materialized original bytes differ from immutable identity",
        ));
    }
    Ok(bytes)
}
