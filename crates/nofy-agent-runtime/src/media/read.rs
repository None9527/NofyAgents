//! Original submitted-job media read authority. This is a trusted storage
//! port, never an Agent tool or a lookup by digest. Historical reads separately
//! prove the exact earlier source and current same-thread reader.
use super::{
    JobMediaOrigin, MediaBlob, MediaIncarnation, MediaReference, MediaSourceOrigin, MediaStage,
    MediaStageState,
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
    origin: MediaSourceOrigin,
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
            origin: origin.into(),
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
    pub fn origin(&self) -> &MediaSourceOrigin {
        &self.origin
    }
    pub fn job_origin(&self) -> Result<&JobMediaOrigin, Error> {
        self.origin.job()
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

/// Request a previously committed attachment through an active later job.
/// Its original source is resolved from the authoritative catalog, not from
/// caller-supplied origin metadata.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoricalMediaReadRequest {
    id: MediaIncarnation,
    reader_run_id: String,
    thread_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    child_address: Option<crate::mailbox::InputAddress>,
    reference: MediaReference,
    start: u64,
    end: u64,
}
impl HistoricalMediaReadRequest {
    pub fn fresh(
        reader_run_id: String,
        thread_id: String,
        reference: MediaReference,
        range: Range<u64>,
    ) -> Result<Self, Error> {
        let request = Self {
            id: MediaIncarnation::new(),
            reader_run_id,
            thread_id,
            child_address: None,
            reference,
            start: range.start,
            end: range.end,
        };
        request.validate()?;
        Ok(request)
    }
    /// An attached recipient is not the root reader. Its own address is
    /// verified against the native child record under the root worker lease.
    pub fn fresh_child(
        address: crate::mailbox::InputAddress,
        reference: MediaReference,
        range: Range<u64>,
    ) -> Result<Self, Error> {
        let request = Self {
            id: MediaIncarnation::new(),
            reader_run_id: address.root_run_id.clone(),
            thread_id: address.thread_id.clone(),
            child_address: Some(address),
            reference,
            start: range.start,
            end: range.end,
        };
        request.validate()?;
        Ok(request)
    }
    pub fn child_address(&self) -> Option<&crate::mailbox::InputAddress> {
        self.child_address.as_ref()
    }
    pub fn reader_run_id(&self) -> &str {
        &self.reader_run_id
    }
    pub fn reference(&self) -> &MediaReference {
        &self.reference
    }
    pub fn range(&self) -> Range<u64> {
        self.start..self.end
    }
    pub fn validate(&self) -> Result<(), Error> {
        self.id.validate()?;
        JobMediaOrigin {
            run_id: self.reader_run_id.clone(),
            thread_id: self.thread_id.clone(),
            attachment_index: 0,
        }
        .validate()?;
        if let Some(address) = &self.child_address {
            address.key()?;
            if address.root_run_id != self.reader_run_id
                || address.run_id == address.root_run_id
                || address.thread_id != self.thread_id
            {
                return Err(invalid("invalid attached media reader address"));
            }
        }
        self.reference.validate()?;
        if self.start >= self.end || self.end > self.reference.byte_len() {
            return Err(invalid("historical range outside original bytes"));
        }
        Ok(())
    }
}

/// Separate proof of the later job that actually owns the reader lease.
/// Omitted on existing v3 records, preserving their exact canonical digest.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoricalReader {
    run_id: String,
    job_digest: String,
}

/// Small immutable durable binding; no chunk manifest or raw content is
/// duplicated into the hold table. Released identities are tombstones,
/// preventing a lost release ACK from reviving a read.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaReadRecord {
    request: MediaReadRequest,
    job_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    historical_reader: Option<HistoricalReader>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_receipt_digest: Option<String>,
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
        if let Some(reader) = &self.historical_reader
            && (reader.run_id == self.request.origin.root_run_id()
                || !super::canonical_digest(&reader.job_digest)
                || (JobMediaOrigin {
                    run_id: reader.run_id.clone(),
                    thread_id: self.request.origin.thread_id().to_owned(),
                    attachment_index: 0,
                })
                .validate()
                .is_err())
        {
            return Err(invalid("invalid historical reader identity"));
        }
        if !super::canonical_digest(&self.job_digest)
            || match &self.request.origin {
                MediaSourceOrigin::Job(_) => self.source_receipt_digest.is_some(),
                MediaSourceOrigin::Mailbox(_) | MediaSourceOrigin::Tool(_) => self
                    .source_receipt_digest
                    .as_ref()
                    .is_none_or(|s| !super::canonical_digest(s)),
            }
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
        if job.status != JobStatus::Running {
            return Err(invalid("original job is not running"));
        }
        Self::authorize_source(lease, job, stage, request, None)
    }

    /// The native transaction must independently verify the current reader
    /// is the active Running job under this live lease, and load the original
    /// source from the catalog ticket. A closed source is never itself a reader.
    pub fn authorize_historical(
        lease: &Lease,
        reader: &ProgramJobRecord,
        source: &ProgramJobRecord,
        stage: &MediaStage,
        request: &HistoricalMediaReadRequest,
    ) -> Result<Self, Error> {
        Self::authorize_historical_inner(lease, reader, source, stage, request, false)
    }

    /// The caller must first prove exact inheritance in the same native
    /// session/lease transaction. The cross-thread path is not an SDK grant.
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn authorize_inherited(
        lease: &Lease,
        reader: &ProgramJobRecord,
        source: &ProgramJobRecord,
        stage: &MediaStage,
        request: &HistoricalMediaReadRequest,
    ) -> Result<Self, Error> {
        Self::authorize_historical_inner(lease, reader, source, stage, request, true)
    }

    fn authorize_historical_inner(
        lease: &Lease,
        reader: &ProgramJobRecord,
        source: &ProgramJobRecord,
        stage: &MediaStage,
        request: &HistoricalMediaReadRequest,
        inherited: bool,
    ) -> Result<Self, Error> {
        request.validate()?;
        reader.submission.validate()?;
        if request.child_address().is_some()
            || reader.status != JobStatus::Running
            || reader.submission.run_id != request.reader_run_id
            || reader.submission.thread_id != request.thread_id
            || reader.submission.thread_key() != lease.key()
            || source.status != JobStatus::Closed
            || source.submission.run_id == reader.submission.run_id
            || if inherited {
                source.submission.thread_key() == reader.submission.thread_key()
            } else {
                source.sequence >= reader.sequence
                    || source.submission.thread_id != reader.submission.thread_id
                    || source.submission.thread_key() != reader.submission.thread_key()
            }
        {
            return Err(invalid(
                "historical source is not an earlier closed job in this active thread",
            ));
        }
        let resolved = MediaReadRequest {
            id: request.id.clone(),
            origin: stage.ticket().origin().clone(),
            reference: request.reference.clone(),
            start: request.start,
            end: request.end,
        };
        Self::authorize_source(
            lease,
            source,
            stage,
            &resolved,
            Some(HistoricalReader {
                run_id: reader.submission.run_id.clone(),
                job_digest: reader.digest.clone(),
            }),
        )
    }

    fn authorize_source(
        lease: &Lease,
        job: &ProgramJobRecord,
        stage: &MediaStage,
        request: &MediaReadRequest,
        historical_reader: Option<HistoricalReader>,
    ) -> Result<Self, Error> {
        request.validate()?;
        let blob = verify_published_job_source(lease.authority(), job, stage, request.reference())?;
        if stage.ticket().origin() != request.origin()
            || (historical_reader.is_none() && job.submission.thread_key() != lease.key())
        {
            return Err(invalid(
                "reader is not the active original admitted job/source",
            ));
        }
        Self::from_verified_source(
            lease,
            job,
            stage,
            request.clone(),
            historical_reader,
            None,
            blob,
        )
    }

    /// One physical hold shape and lifetime for every independently verified
    /// source. Only source admission and lineage proof vary.
    fn from_verified_source(
        lease: &Lease,
        source: &ProgramJobRecord,
        stage: &MediaStage,
        request: MediaReadRequest,
        historical_reader: Option<HistoricalReader>,
        source_receipt_digest: Option<String>,
        blob: &MediaBlob,
    ) -> Result<Self, Error> {
        let record = MediaReadRecord {
            request,
            job_digest: source.digest.clone(),
            historical_reader,
            source_receipt_digest,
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

    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn authorize_mailbox(
        lease: &Lease,
        reader: &ProgramJobRecord,
        source: &ProgramJobRecord,
        stage: &MediaStage,
        delivery: &crate::mailbox::MailDelivery,
        request: &HistoricalMediaReadRequest,
        inherited: bool,
    ) -> Result<Self, Error> {
        request.validate()?;
        reader.submission.validate()?;
        let same_run = source.submission.run_id == reader.submission.run_id;
        if request.child_address().is_some()
            || reader.status != JobStatus::Running
            || reader.submission.run_id != request.reader_run_id
            || reader.submission.thread_id != request.thread_id
            || reader.submission.thread_key() != lease.key()
            || if same_run {
                inherited || source.status != JobStatus::Running
            } else {
                source.status != JobStatus::Closed
                    || if inherited {
                        source.submission.thread_key() == reader.submission.thread_key()
                    } else {
                        source.sequence >= reader.sequence
                            || source.submission.thread_key() != reader.submission.thread_key()
                    }
            }
        {
            return Err(invalid(
                "mailbox media is outside the active reader lineage",
            ));
        }
        let (blob, receipt_digest) = verify_published_mailbox_source(
            lease.authority(),
            source,
            stage,
            delivery,
            request.reference(),
        )?;
        Self::from_verified_source(
            lease,
            source,
            stage,
            MediaReadRequest {
                id: request.id.clone(),
                origin: stage.ticket().origin().clone(),
                reference: request.reference.clone(),
                start: request.start,
                end: request.end,
            },
            (!same_run).then(|| HistoricalReader {
                run_id: reader.submission.run_id.clone(),
                job_digest: reader.digest.clone(),
            }),
            Some(receipt_digest),
            blob,
        )
    }

    /// The native transaction must have already proved the exact running
    /// attached child under this root lease. No parent/peer media scope is
    /// inherited, even when the child knows a valid opaque reference.
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn authorize_child_mailbox(
        lease: &Lease,
        root: &ProgramJobRecord,
        stage: &MediaStage,
        delivery: &crate::mailbox::MailDelivery,
        request: &HistoricalMediaReadRequest,
    ) -> Result<Self, Error> {
        request.validate()?;
        let address = request
            .child_address()
            .ok_or_else(|| invalid("missing attached media reader address"))?;
        if root.status != JobStatus::Running
            || root.submission.run_id != address.root_run_id
            || root.submission.thread_key() != lease.key()
        {
            return Err(invalid("attached media reader root is not active"));
        }
        let (blob, receipt_digest) = verify_published_mailbox_source_inner(
            lease.authority(),
            root,
            stage,
            delivery,
            request.reference(),
            Some(address),
        )?;
        Self::from_verified_source(
            lease,
            root,
            stage,
            MediaReadRequest {
                id: request.id.clone(),
                origin: stage.ticket().origin().clone(),
                reference: request.reference.clone(),
                start: request.start,
                end: request.end,
            },
            None,
            Some(receipt_digest),
            blob,
        )
    }

    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn authorize_tool(
        lease: &Lease,
        reader: &ProgramJobRecord,
        source: &ProgramJobRecord,
        stage: &MediaStage,
        request: &HistoricalMediaReadRequest,
        inherited: bool,
    ) -> Result<Self, Error> {
        request.validate()?;
        let same_run = source.submission.run_id == reader.submission.run_id;
        let child = request.child_address();
        if reader.status != JobStatus::Running
            || reader.submission.run_id != request.reader_run_id
            || reader.submission.thread_key() != lease.key()
            || if child.is_some() {
                !same_run || inherited || source.status != JobStatus::Running
            } else {
                reader.submission.thread_id != request.thread_id
                    || if same_run {
                        inherited || source.status != JobStatus::Running
                    } else {
                        source.status != JobStatus::Closed
                            || if inherited {
                                source.submission.thread_key() == reader.submission.thread_key()
                            } else {
                                source.sequence >= reader.sequence
                                    || source.submission.thread_key()
                                        != reader.submission.thread_key()
                            }
                    }
            }
        {
            return Err(invalid("tool media is outside the active reader lineage"));
        }
        let (blob, receipt_digest) = verify_published_tool_source_inner(
            lease.authority(),
            source,
            stage,
            request.reference(),
            child,
        )?;
        Self::from_verified_source(
            lease,
            source,
            stage,
            MediaReadRequest {
                id: request.id.clone(),
                origin: stage.ticket().origin().clone(),
                reference: request.reference.clone(),
                start: request.start,
                end: request.end,
            },
            (!same_run).then(|| HistoricalReader {
                run_id: reader.submission.run_id.clone(),
                job_digest: reader.digest.clone(),
            }),
            Some(receipt_digest),
            blob,
        )
    }

    pub fn verify_replay(&self, prior: &MediaReadRecord) -> Result<(), Error> {
        prior.validate()?;
        if prior != &self.record || prior.released {
            return Err(invalid("read identity reused or already released"));
        }
        Ok(())
    }
}

/// Validate the published source independently of the current reader. The
/// branch admission transaction uses this same invariant without creating a
/// physical read hold. An exact source is not a reader authorization.
pub(crate) fn verify_published_job_source<'a>(
    authority: &str,
    job: &ProgramJobRecord,
    stage: &'a MediaStage,
    reference: &MediaReference,
) -> Result<&'a MediaBlob, Error> {
    stage.validate_for(stage.ticket())?;
    job.submission.validate()?;
    let submission = &job.submission;
    let origin = stage.ticket().job_origin()?;
    let actual = submission.input.as_ref().and_then(|input| {
        usize::try_from(origin.attachment_index)
            .ok()
            .and_then(|i| input.attachments.get(i))
    });
    if submission.run_id != origin.run_id
        || submission.thread_id != origin.thread_id
        || stage.ticket().authority() != authority
        || &stage.reference()? != reference
        || !matches!(actual, Some(crate::InputPart::Media { reference: actual }) if actual == reference)
    {
        return Err(invalid(
            "reader is not the active original admitted job/source",
        ));
    }
    let MediaStageState::Reachable { blob } = stage.state() else {
        return Err(invalid("original media has not been published"));
    };
    Ok(blob)
}

/// Independently check native Delivered, exact admitted slot, and the
/// immutable acknowledgement certificate. No prompt, digest lookup or
/// unacknowledged checkpoint may mint a physical hold.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) fn verify_published_mailbox_source<'a>(
    authority: &str,
    job: &ProgramJobRecord,
    stage: &'a MediaStage,
    delivery: &crate::mailbox::MailDelivery,
    reference: &MediaReference,
) -> Result<(&'a MediaBlob, String), Error> {
    verify_published_mailbox_source_inner(authority, job, stage, delivery, reference, None)
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
fn verify_published_mailbox_source_inner<'a>(
    authority: &str,
    job: &ProgramJobRecord,
    stage: &'a MediaStage,
    delivery: &crate::mailbox::MailDelivery,
    reference: &MediaReference,
    child_address: Option<&crate::mailbox::InputAddress>,
) -> Result<(&'a MediaBlob, String), Error> {
    use crate::mailbox::InputStatus;
    stage.validate_for(stage.ticket())?;
    job.submission.validate()?;
    delivery.validate()?;
    let MediaSourceOrigin::Mailbox(origin) = stage.ticket().origin() else {
        return Err(invalid("media stage is not mailbox sourced"));
    };
    let proof = stage
        .mailbox_acceptance()
        .ok_or_else(|| invalid("mailbox media not accepted"))?;
    if delivery.status != InputStatus::Delivered
        || delivery.reason.is_some()
        || !proof.matches_delivery(delivery)
        || origin.address.root_run_id != job.submission.run_id
        || if let Some(child) = child_address {
            &origin.address != child || child.run_id == child.root_run_id
        } else {
            origin.address.run_id != job.submission.run_id
                || origin.address.thread_id != job.submission.thread_id
                || origin.address.agent != job.submission.snapshot.name()
        }
        || stage.ticket().authority() != authority
        || &stage.reference()? != reference
        || !super::mailbox_media_references(&delivery.envelope)?
            .iter()
            .any(|(source, candidate)| source == stage.ticket().origin() && *candidate == reference)
    {
        return Err(invalid(
            "mailbox media source or acceptance identity differs",
        ));
    }
    let MediaStageState::Reachable { blob } = stage.state() else {
        return Err(invalid("mailbox media has not been published"));
    };
    Ok((blob, crate::system::content_digest(proof)?))
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) fn verify_published_tool_source<'a>(
    authority: &str,
    job: &ProgramJobRecord,
    stage: &'a MediaStage,
    reference: &MediaReference,
) -> Result<(&'a MediaBlob, String), Error> {
    verify_published_tool_source_inner(authority, job, stage, reference, None)
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
fn verify_published_tool_source_inner<'a>(
    authority: &str,
    job: &ProgramJobRecord,
    stage: &'a MediaStage,
    reference: &MediaReference,
    child: Option<&crate::mailbox::InputAddress>,
) -> Result<(&'a MediaBlob, String), Error> {
    stage.validate_for(stage.ticket())?;
    job.submission.validate()?;
    let MediaSourceOrigin::Tool(origin) = stage.ticket().origin() else {
        return Err(invalid("not a tool original source"));
    };
    let proof = stage
        .tool_acceptance()
        .ok_or_else(|| invalid("tool original has no committed terminal proof"))?;
    if origin.address.root_run_id != job.submission.run_id
        || if let Some(child) = child {
            &origin.address != child || child.run_id == child.root_run_id
        } else {
            origin.address.run_id != job.submission.run_id
                || origin.address.thread_id != job.submission.thread_id
                || origin.address.agent != job.submission.snapshot.name()
        }
        || stage.ticket().authority() != authority
        || &stage.reference()? != reference
    {
        return Err(invalid(
            "tool media origin does not match admitted recipient",
        ));
    }
    let MediaStageState::Reachable { blob } = stage.state() else {
        return Err(invalid("tool original not published"));
    };
    Ok((blob, crate::system::content_digest(proof)?))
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
    /// Resolve the source from the durable ticket and independently verify
    /// its earlier closed job and the current active same-thread reader.
    async fn hold_historical_job_media(
        &self,
        _lease: &Lease,
        _request: &HistoricalMediaReadRequest,
    ) -> Result<MediaReadAdmission, Error> {
        Err(invalid(
            "historical media reads are not supported by this catalog",
        ))
    }
    /// Resolve a retained or newly accepted original through the active
    /// reader, independently proving its native producer and lineage.
    async fn hold_context_media(
        &self,
        lease: &Lease,
        request: &HistoricalMediaReadRequest,
    ) -> Result<MediaReadAdmission, Error> {
        self.hold_historical_job_media(lease, request).await
    }
    /// Completed physical read, including an exact replay after release ACK
    /// loss. It cannot extend a lease or acquire a new read.
    async fn finish_media_read(&self, grant: &MediaReadGrant) -> Result<(), Error>;
}

/// Resolve only a trusted, catalog-issued store identity. Implementations are
/// installed by the Host/SDK; the Agent never supplies a file path or URL.
/// Returning a backend is not a read permission.
pub trait MediaStoreResolver: Send + Sync {
    fn resolve(&self, identity: &str) -> Result<std::sync::Arc<dyn super::MediaBlobStore>, Error>;
    /// An explicit writable original-store binding, not inferred from a
    /// read resolver. SDKs may remain read-only by leaving this absent.
    fn writable_store(&self) -> Option<(String, std::sync::Arc<dyn super::MediaBlobStore>)> {
        None
    }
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
    validate_full_read(request.reference(), request.range(), max_bytes, cancel)?;
    let admission = catalog.hold_job_media(lease, request).await?;
    finish_full_read(catalog, resolver, admission, cancel).await
}

/// Historical materialization uses the identical physical integrity and hold
/// retirement contract, but requires independent same-thread lineage proof.
pub async fn read_historical_job_bytes(
    catalog: &dyn JobMediaReadCatalog,
    resolver: &dyn MediaStoreResolver,
    lease: &Lease,
    request: &HistoricalMediaReadRequest,
    max_bytes: Option<u64>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Vec<u8>, Error> {
    request.validate()?;
    validate_full_read(request.reference(), request.range(), max_bytes, cancel)?;
    let admission = catalog.hold_context_media(lease, request).await?;
    finish_full_read(catalog, resolver, admission, cancel).await
}

fn validate_full_read(
    reference: &MediaReference,
    range: Range<u64>,
    max_bytes: Option<u64>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(), Error> {
    let len = reference.byte_len();
    if range != (0..len) {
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
    Ok(())
}

async fn finish_full_read(
    catalog: &dyn JobMediaReadCatalog,
    resolver: &dyn MediaStoreResolver,
    admission: MediaReadAdmission,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Vec<u8>, Error> {
    let MediaReadAdmission::Granted(grant) = admission else {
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
