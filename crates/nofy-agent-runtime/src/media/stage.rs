//! Durable pre-publication protocol. Only trusted Host/SDK code owns these
//! tickets. A stage is not a source reference, model-visible object, or
//! authority to physically delete storage; that requires separate reachability
//! and writer/read fences in the owning Runtime transaction.
use super::{MediaBlob, MediaIncarnation, MediaInventoryPage, MediaInventoryRequest};
#[cfg(all(test, any(feature = "sqlite", feature = "network-storage")))]
use super::{MediaInventoryEntry, MediaInventorySourceState, MediaInventoryWriterState};
use crate::Error;
use async_trait::async_trait;
use nofy_tool::runtime::MediaViewProvenance;
use serde::{Deserialize, Serialize};

fn conflict(message: &str) -> Error {
    Error::Checkpoint(format!("media stage: {message}"))
}

/// Exact origin reserved before ingest. It is checked against the actual
/// committed ProgramSubmission, never used on its own to authorize a read.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobMediaOrigin {
    pub run_id: String,
    pub thread_id: String,
    /// Position within PendingInterjection.attachments, not framed text.
    pub attachment_index: u64,
}

impl JobMediaOrigin {
    pub(super) fn validate(&self) -> Result<(), Error> {
        if [&self.run_id, &self.thread_id]
            .into_iter()
            .any(|id| id.trim().is_empty() || id.len() > 4096)
        {
            return Err(conflict("invalid job origin identity"));
        }
        Ok(())
    }
}

/// Exact in-turn input address and original attachment position. The identity
/// is bound before byte I/O, and is not itself proof of successful delivery.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MailboxMediaOrigin {
    pub address: crate::mailbox::InputAddress,
    pub input_id: String,
    pub kind: crate::mailbox::InputKind,
    pub attachment_index: u64,
}

impl MailboxMediaOrigin {
    fn validate(&self) -> Result<(), Error> {
        self.address.key()?;
        if self.input_id.trim().is_empty()
            || self.input_id.len() > 256
            || !matches!(
                self.kind,
                crate::mailbox::InputKind::Interject | crate::mailbox::InputKind::FollowUp
            )
        {
            return Err(conflict("invalid mailbox origin identity"));
        }
        Ok(())
    }
}

/// Exact trusted tool dispatch and model-facing output block position.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolMediaOrigin {
    pub address: crate::mailbox::InputAddress,
    pub operation_id: String,
    pub call_id: String,
    pub tool_name: String,
    pub tool_revision: String,
    pub dispatch_fingerprint: String,
    pub block_index: u64,
}

impl ToolMediaOrigin {
    fn validate(&self) -> Result<(), Error> {
        self.address.key()?;
        if [
            &self.operation_id,
            &self.call_id,
            &self.tool_name,
            &self.tool_revision,
        ]
        .into_iter()
        .any(|id| id.trim().is_empty())
            || !super::canonical_digest(&self.dispatch_fingerprint)
        {
            return Err(conflict("invalid tool media operation identity"));
        }
        Ok(())
    }
}

/// A single source algebra for the immutable physical catalog. The legacy
/// job variant remains the same untagged JSON object, including field order,
/// to preserve existing serialized tickets and receipt digests. The mailbox
/// shape is disjoint and explicitly carries the full native input identity.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MediaSourceOrigin {
    Job(JobMediaOrigin),
    Mailbox(MailboxMediaOrigin),
    Tool(ToolMediaOrigin),
}

impl MediaSourceOrigin {
    pub fn root_run_id(&self) -> &str {
        match self {
            Self::Job(origin) => &origin.run_id,
            Self::Mailbox(origin) => &origin.address.root_run_id,
            Self::Tool(origin) => &origin.address.root_run_id,
        }
    }
    pub fn thread_id(&self) -> &str {
        match self {
            Self::Job(origin) => &origin.thread_id,
            Self::Mailbox(origin) => &origin.address.thread_id,
            Self::Tool(origin) => &origin.address.thread_id,
        }
    }
    pub fn job(&self) -> Result<&JobMediaOrigin, Error> {
        match self {
            Self::Job(origin) => Ok(origin),
            Self::Mailbox(_) | Self::Tool(_) => {
                Err(conflict("media origin is not an initial job attachment"))
            }
        }
    }
    pub(super) fn validate(&self) -> Result<(), Error> {
        match self {
            Self::Job(origin) => origin.validate(),
            Self::Mailbox(origin) => origin.validate(),
            Self::Tool(origin) => origin.validate(),
        }
    }
}

impl From<JobMediaOrigin> for MediaSourceOrigin {
    fn from(origin: JobMediaOrigin) -> Self {
        Self::Job(origin)
    }
}
impl From<MailboxMediaOrigin> for MediaSourceOrigin {
    fn from(origin: MailboxMediaOrigin) -> Self {
        Self::Mailbox(origin)
    }
}

impl From<ToolMediaOrigin> for MediaSourceOrigin {
    fn from(origin: ToolMediaOrigin) -> Self {
        Self::Tool(origin)
    }
}

/// Model-facing reference metadata: no physical locator, writer ticket, or
/// storage path. Possession of the opaque id/digest does not grant access.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaReference {
    id: String,
    declared_mime: String,
    sha256: String,
    byte_len: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    view: Option<Box<MediaViewProvenance>>,
}

fn validate_view(reference_id: &str, view: &MediaViewProvenance) -> Result<(), Error> {
    MediaIncarnation::parse(view.parent_id.clone())?;
    if view.parent_id == reference_id
        || !super::canonical_digest(&view.parent_descriptor_digest)
        || !super::canonical_digest(&view.parent_sha256)
        || !super::canonical_digest(&view.source_sha256)
        || view.source_start >= view.source_end
        || view.source_end > view.parent_byte_len
        || (view.source_start == 0
            && view.source_end == view.parent_byte_len
            && view.source_sha256 != view.parent_sha256)
        || view.transform.adapter.trim().is_empty()
        || view.transform.revision.trim().is_empty()
    {
        return Err(conflict("invalid derived media provenance"));
    }
    Ok(())
}

fn valid_mime(value: &str) -> bool {
    let Some((kind, subtype)) = value.split_once('/') else {
        return false;
    };
    value.len() <= 256
        && [kind, subtype].into_iter().all(|token| {
            !token.is_empty()
                && token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&b))
        })
}
impl MediaReference {
    /// Export exact metadata without granting original-byte access.
    pub fn descriptor(&self) -> nofy_tool::runtime::MediaReferenceDescriptor {
        nofy_tool::runtime::MediaReferenceDescriptor {
            id: self.id.clone(),
            declared_mime: self.declared_mime.clone(),
            sha256: self.sha256.clone(),
            byte_len: self.byte_len,
            view: self.view.clone(),
        }
    }
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn declared_mime(&self) -> &str {
        &self.declared_mime
    }
    pub fn sha256(&self) -> &str {
        &self.sha256
    }
    pub fn byte_len(&self) -> u64 {
        self.byte_len
    }
    pub fn view(&self) -> Option<&MediaViewProvenance> {
        self.view.as_deref()
    }
    pub fn validate(&self) -> Result<(), Error> {
        MediaIncarnation::parse(self.id.clone())?;
        if let Some(view) = &self.view {
            validate_view(&self.id, view)?;
        }
        if !valid_mime(&self.declared_mime)
            || !super::canonical_digest(&self.sha256)
            || self.byte_len == 0
        {
            return Err(conflict("invalid reference metadata"));
        }
        Ok(())
    }
}

/// Generated before any byte I/O. Retrying an admission after lost ACK must
/// submit the same ticket, never accidentally allocate a second incarnation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaStageTicket {
    authority: String,
    store: String,
    incarnation: MediaIncarnation,
    writer: MediaIncarnation,
    reference_id: String,
    origin: MediaSourceOrigin,
    declared_mime: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    view: Option<Box<MediaViewProvenance>>,
}

impl MediaStageTicket {
    pub fn fresh(
        authority: String,
        store: String,
        origin: JobMediaOrigin,
        declared_mime: String,
    ) -> Result<Self, Error> {
        Self::fresh_source(authority, store, origin.into(), declared_mime)
    }

    pub fn fresh_source(
        authority: String,
        store: String,
        origin: MediaSourceOrigin,
        declared_mime: String,
    ) -> Result<Self, Error> {
        Self::fresh_with_view(authority, store, origin, declared_mime, None)
    }

    pub(crate) fn fresh_with_view(
        authority: String,
        store: String,
        origin: MediaSourceOrigin,
        declared_mime: String,
        view: Option<MediaViewProvenance>,
    ) -> Result<Self, Error> {
        let ticket = Self {
            authority,
            store,
            incarnation: MediaIncarnation::new(),
            writer: MediaIncarnation::new(),
            reference_id: MediaIncarnation::new().as_str().to_owned(),
            origin,
            declared_mime,
            view: view.map(Box::new),
        };
        ticket.validate()?;
        Ok(ticket)
    }

    pub fn authority(&self) -> &str {
        &self.authority
    }
    pub fn store(&self) -> &str {
        &self.store
    }
    pub fn incarnation(&self) -> &MediaIncarnation {
        &self.incarnation
    }

    pub fn reference_id(&self) -> &str {
        &self.reference_id
    }
    pub fn origin(&self) -> &MediaSourceOrigin {
        &self.origin
    }
    pub fn job_origin(&self) -> Result<&JobMediaOrigin, Error> {
        self.origin.job()
    }
    pub fn validate(&self) -> Result<(), Error> {
        self.origin.validate()?;
        MediaIncarnation::parse(self.reference_id.clone())?;
        if let Some(view) = &self.view {
            if !matches!(&self.origin, MediaSourceOrigin::Tool(_)) {
                return Err(conflict("derived media requires a tool producer"));
            }
            validate_view(&self.reference_id, view)?;
        }
        self.incarnation.validate()?;
        self.writer.validate()?;
        if self.authority.is_empty()
            || self.authority.len() > 16384
            || self.store.is_empty()
            || self.store.len() > 1024
            || self.authority.chars().any(char::is_control)
            || self.store.chars().any(char::is_control)
            || self.writer == self.incarnation
            || self.reference_id == self.incarnation.as_str()
            || self.reference_id == self.writer.as_str()
            || !valid_mime(&self.declared_mime)
        {
            return Err(conflict("invalid authority/store/writer identity"));
        }
        Ok(())
    }
}

/// Reserved and verified are *not* visible to agents. Abandoned retains the
/// non-reusable identity and forbids publication or ordinary late Verify.
/// A separate physical closure receipt can confirm quiescence without revival;
/// neither state nor closure alone grants physical deletion.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum MediaStageState {
    Reserved,
    Verified {
        blob: MediaBlob,
    },
    Reachable {
        blob: MediaBlob,
    },
    Abandoned {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verified: Option<MediaBlob>,
    },
}

/// Small native acceptance certificate. Publication pins the original for
/// storage; this second, immutable fact proves the actual user-input commit.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MailboxMediaAcceptance {
    sequence: u64,
    delivery_digest: String,
    checkpoint_revision: u64,
    raw_digest: String,
    view_digest: String,
}

impl MailboxMediaAcceptance {
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn from_checkpoint(
        delivery: &crate::mailbox::MailDelivery,
        checkpoint: &crate::Checkpoint,
    ) -> Result<Self, Error> {
        use crate::{InputPart, Message, mailbox::MailInput};
        delivery.validate()?;
        let progress = &checkpoint.state.input_progress;
        let ack = progress
            .unacknowledged
            .as_ref()
            .ok_or_else(|| conflict("mailbox media missing committed acknowledgement"))?;
        if checkpoint.state.execution_run_id.as_deref() != Some(&delivery.envelope.address.run_id)
            || ack.rejection.is_some()
            || ack.delivery.sequence != delivery.sequence
            || ack.delivery.digest != delivery.digest
            || ack.delivery.envelope.fingerprint()? != delivery.digest
            || progress.delivered.get(&delivery.sequence) != Some(&delivery.digest)
        {
            return Err(conflict("mailbox media acknowledgement identity differs"));
        }
        let (MailInput::Interject { message } | MailInput::FollowUp { message }) =
            &delivery.envelope.input
        else {
            return Err(conflict("non-message mailbox media acknowledgement"));
        };
        let raw = Message::UserParts {
            content: std::iter::once(InputPart::Text {
                text: message.text.clone(),
            })
            .chain(message.attachments.iter().cloned())
            .collect(),
        };
        let mut matches = progress.capture.iter().filter(|(_, value)| **value == raw);
        let (index, _) = matches
            .next()
            .ok_or_else(|| conflict("mailbox media raw capture missing"))?;
        if matches.next().is_some() {
            return Err(conflict("mailbox media raw capture ambiguous"));
        }
        let view = checkpoint
            .state
            .messages
            .get(*index)
            .ok_or_else(|| conflict("mailbox media accepted view missing"))?;
        verify_mailbox_media_view(view, &message.attachments)?;
        let proof = Self {
            sequence: delivery.sequence,
            delivery_digest: delivery.digest.clone(),
            checkpoint_revision: checkpoint.revision,
            raw_digest: crate::system::content_digest(&raw)?,
            view_digest: crate::system::content_digest(view)?,
        };
        proof.validate()?;
        Ok(proof)
    }
    fn validate(&self) -> Result<(), Error> {
        if self.sequence == 0
            || self.checkpoint_revision == 0
            || ![&self.delivery_digest, &self.raw_digest, &self.view_digest]
                .into_iter()
                .all(|s| super::canonical_digest(s))
        {
            return Err(conflict("invalid mailbox media acceptance receipt"));
        }
        Ok(())
    }
    pub(crate) fn matches_delivery(&self, delivery: &crate::mailbox::MailDelivery) -> bool {
        self.sequence == delivery.sequence && self.delivery_digest == delivery.digest
    }
}

/// A hook may select or omit an admitted source, but never manufacture a new
/// media reference or duplicate one input slot into multiple model inputs.
pub(crate) fn verify_mailbox_media_view(
    view: &crate::Message,
    attachments: &[crate::InputPart],
) -> Result<(), Error> {
    if let crate::Message::UserParts { content } = view {
        let mut selected = std::collections::BTreeSet::new();
        for part in content {
            if let crate::InputPart::Media { reference } = part {
                reference.validate()?;
                if !attachments.iter().any(|actual| actual == part)
                    || !selected.insert(reference.id())
                {
                    return Err(conflict("mailbox hook introduced or duplicated media"));
                }
            }
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ToolMediaAcceptance {
    pub checkpoint_revision: u64,
    pub result_digest: String,
}
impl ToolMediaAcceptance {
    fn validate(&self) -> Result<(), Error> {
        if self.checkpoint_revision == 0 || !super::canonical_digest(&self.result_digest) {
            return Err(conflict("invalid tool media acceptance receipt"));
        }
        Ok(())
    }
}

/// Positive backend acknowledgement after its physical writer has stopped.
/// Only trusted data-plane adapters may attest this; it is not a model result,
/// a content hash alone, an expired lease, or a reclamation permit.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaWriterClosure {
    ticket_digest: String,
    blob_digest: String,
}

impl MediaWriterClosure {
    /// Backend contract: call only after the exact admitted writer has no
    /// outstanding writes/publication, including detached blocking work.
    pub fn attest_completed(ticket: &MediaStageTicket, blob: &MediaBlob) -> Result<Self, Error> {
        ticket.validate()?;
        blob.validate()?;
        if blob.incarnation() != ticket.incarnation() {
            return Err(conflict("writer completion incarnation differs"));
        }
        Ok(Self {
            ticket_digest: crate::system::content_digest(ticket)?,
            blob_digest: crate::system::content_digest(blob)?,
        })
    }

    fn validate_for(&self, ticket: &MediaStageTicket, blob: &MediaBlob) -> Result<(), Error> {
        if self != &Self::attest_completed(ticket, blob)? {
            return Err(conflict("writer closure identity differs"));
        }
        Ok(())
    }
}

/// Missing state means legacy/unknown; Admitted is not evidence of closure.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum MediaWriterLifecycle {
    Admitted,
    Closed { receipt: MediaWriterClosure },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaStage {
    ticket: MediaStageTicket,
    state: MediaStageState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mailbox_acceptance: Option<MailboxMediaAcceptance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_acceptance: Option<ToolMediaAcceptance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    writer_lifecycle: Option<MediaWriterLifecycle>,
}

impl MediaStage {
    pub fn ticket(&self) -> &MediaStageTicket {
        &self.ticket
    }
    pub fn state(&self) -> &MediaStageState {
        &self.state
    }

    /// Positive physical writer closure, independent of source visibility.
    pub fn writer_closed(&self) -> bool {
        matches!(
            self.writer_lifecycle,
            Some(MediaWriterLifecycle::Closed { .. })
        )
    }

    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(super) fn writer_admitted(&self) -> bool {
        self.writer_lifecycle.is_some()
    }

    /// A trusted producer can construct the descriptor from a confirmed
    /// original, but it becomes reachable only in the owning job admission.
    pub fn reference(&self) -> Result<MediaReference, Error> {
        let blob = match &self.state {
            MediaStageState::Verified { blob } | MediaStageState::Reachable { blob } => blob,
            _ => return Err(conflict("stage has no publishable reference")),
        };
        self.validate_for(&self.ticket)?;
        let reference = MediaReference {
            id: self.ticket.reference_id.clone(),
            declared_mime: self.ticket.declared_mime.clone(),
            sha256: blob.sha256().to_owned(),
            byte_len: blob.byte_len(),
            view: self.ticket.view.clone(),
        };
        reference.validate()?;
        Ok(reference)
    }

    // Only the existing Runtime admission transaction may invoke this.
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn publish_source(
        mut self,
        authority: &str,
        origin: &MediaSourceOrigin,
        reference: &MediaReference,
        allow_publish: bool,
    ) -> Result<Self, Error> {
        if self.ticket.authority() != authority
            || self.ticket.origin() != origin
            || &self.reference()? != reference
        {
            return Err(conflict(
                "media source or reference does not match admitted source",
            ));
        }
        match &self.state {
            MediaStageState::Reachable { .. } => Ok(self),
            MediaStageState::Verified { blob } if allow_publish => {
                self.state = MediaStageState::Reachable { blob: blob.clone() };
                Ok(self)
            }
            _ => Err(conflict(
                "media reference not committed by original admission",
            )),
        }
    }

    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn confirm_mailbox(
        mut self,
        origin: &MediaSourceOrigin,
        reference: &MediaReference,
        delivery: &crate::mailbox::MailDelivery,
        proof: Option<&MailboxMediaAcceptance>,
    ) -> Result<Self, Error> {
        if self.ticket.origin() != origin
            || &self.reference()? != reference
            || !matches!(self.state, MediaStageState::Reachable { .. })
        {
            return Err(conflict(
                "mailbox media source not published for this delivery",
            ));
        }
        if let Some(existing) = &self.mailbox_acceptance {
            if !existing.matches_delivery(delivery) || proof.is_some_and(|new| new != existing) {
                return Err(conflict("mailbox media acceptance changed"));
            }
        } else {
            let proof = proof.ok_or_else(|| conflict("mailbox media acceptance is missing"))?;
            if !proof.matches_delivery(delivery) {
                return Err(conflict("mailbox media acceptance delivery differs"));
            }
            self.mailbox_acceptance = Some(proof.clone());
        }
        self.validate_for(&self.ticket)?;
        Ok(self)
    }

    pub(crate) fn mailbox_acceptance(&self) -> Option<&MailboxMediaAcceptance> {
        self.mailbox_acceptance.as_ref()
    }

    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn confirm_tool(
        mut self,
        authority: &str,
        origin: &MediaSourceOrigin,
        reference: &MediaReference,
        proof: &ToolMediaAcceptance,
        previously_retained: bool,
    ) -> Result<Self, Error> {
        proof.validate()?;
        if self.ticket.origin() != origin && previously_retained {
            self.validate_for(&self.ticket)?;
            if self.ticket.authority() != authority
                || &self.reference()? != reference
                || !matches!(self.state, MediaStageState::Reachable { .. })
                || match self.ticket.origin() {
                    MediaSourceOrigin::Job(_) => false,
                    MediaSourceOrigin::Mailbox(_) => self.mailbox_acceptance.is_none(),
                    MediaSourceOrigin::Tool(_) => self.tool_acceptance.is_none(),
                }
            {
                return Err(conflict(
                    "retained tool media source is not an accepted original",
                ));
            }
            // No mutation or additional source privilege: the next materializer
            // independently verifies the original native recipient and lineage.
            return Ok(self);
        }
        self = self.publish_source(authority, origin, reference, true)?;
        if self
            .tool_acceptance
            .as_ref()
            .is_some_and(|existing| existing != proof)
        {
            return Err(conflict("tool media terminal receipt changed"));
        }
        self.tool_acceptance = Some(proof.clone());
        self.validate_for(&self.ticket)?;
        Ok(self)
    }

    pub(crate) fn tool_acceptance(&self) -> Option<&ToolMediaAcceptance> {
        self.tool_acceptance.as_ref()
    }

    pub fn validate_for(&self, ticket: &MediaStageTicket) -> Result<(), Error> {
        ticket.validate()?;
        if &self.ticket != ticket {
            return Err(conflict("original reservation identity differs"));
        }
        if let Some(proof) = &self.mailbox_acceptance {
            proof.validate()?;
            if !matches!(self.ticket.origin(), MediaSourceOrigin::Mailbox(_))
                || !matches!(self.state, MediaStageState::Reachable { .. })
            {
                return Err(conflict(
                    "mailbox acceptance is inconsistent with source state",
                ));
            }
        }
        if let Some(proof) = &self.tool_acceptance {
            proof.validate()?;
            if !matches!(self.ticket.origin(), MediaSourceOrigin::Tool(_))
                || !matches!(self.state, MediaStageState::Reachable { .. })
            {
                return Err(conflict("tool acceptance inconsistent with source state"));
            }
        }
        if let MediaStageState::Verified { blob }
        | MediaStageState::Reachable { blob }
        | MediaStageState::Abandoned {
            verified: Some(blob),
        } = &self.state
        {
            blob.validate()?;
            if blob.incarnation() != ticket.incarnation() {
                return Err(conflict("verified receipt incarnation mismatch"));
            }
        }
        if let Some(MediaWriterLifecycle::Closed { receipt }) = &self.writer_lifecycle {
            let blob = match &self.state {
                MediaStageState::Verified { blob }
                | MediaStageState::Reachable { blob }
                | MediaStageState::Abandoned {
                    verified: Some(blob),
                } => blob,
                _ => return Err(conflict("writer closure has no verified blob")),
            };
            receipt.validate_for(ticket, blob)?;
        }
        Ok(())
    }
}

/// Media descriptors carried by one concrete job admission. The caller uses
/// the real submission fields and original attachment order, not a requested
/// scope supplied by an Agent.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) fn job_media_references(
    submission: &crate::runtime_contract::ProgramSubmission,
) -> Result<Vec<(MediaSourceOrigin, &MediaReference)>, Error> {
    let mut references = Vec::new();
    if let Some(input) = &submission.input {
        for (index, attachment) in input.attachments.iter().enumerate() {
            if let crate::InputPart::Media { reference } = attachment {
                reference.validate()?;
                references.push((
                    MediaSourceOrigin::Job(JobMediaOrigin {
                        run_id: submission.run_id.clone(),
                        thread_id: submission.thread_id.clone(),
                        attachment_index: u64::try_from(index)
                            .map_err(|_| conflict("attachment index overflow"))?,
                    }),
                    reference,
                ));
            }
        }
    }
    Ok(references)
}

/// Only the exact immutable envelope can publish a mailbox source. The
/// accepted delivery is proved separately from the storage publication.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) fn mailbox_media_references(
    envelope: &crate::mailbox::MailEnvelope,
) -> Result<Vec<(MediaSourceOrigin, &MediaReference)>, Error> {
    use crate::mailbox::MailInput;
    let (MailInput::Interject { message } | MailInput::FollowUp { message }) = &envelope.input
    else {
        return Ok(Vec::new());
    };
    let mut references = Vec::new();
    for (index, attachment) in message.attachments.iter().enumerate() {
        if let crate::InputPart::Media { reference } = attachment {
            reference.validate()?;
            let origin = MailboxMediaOrigin {
                address: envelope.address.clone(),
                input_id: envelope.input_id.clone(),
                kind: envelope.input.kind(),
                attachment_index: u64::try_from(index)
                    .map_err(|_| conflict("attachment index overflow"))?,
            };
            origin.validate()?;
            references.push((MediaSourceOrigin::Mailbox(origin), reference));
        }
    }
    // Deterministic catalog lock order across concurrent network transactions.
    references.sort_by(|a, b| a.1.id().cmp(b.1.id()));
    if references
        .windows(2)
        .any(|p| matches!(p, [a,b] if a.1.id()==b.1.id()))
    {
        return Err(conflict("duplicate mailbox media reference"));
    }
    Ok(references)
}

/// Shared transition semantics drive the real SQLite and network authority
/// adapters. Adapters lock/CAS the exact original row in the parent transaction.
#[derive(Clone, Debug)]
pub enum MediaStageCommand {
    /// Idempotent metadata reservation; does not grant physical writer admission.
    Reserve,
    /// Single-use admission before physical ingest; an existing row, even an
    /// exact Reserved replay after lost ACK, must never admit a second writer.
    ReserveFresh,
    Verify(MediaBlob),
    /// Atomically record durable verified bytes and positive backend closure.
    VerifyClosed {
        blob: MediaBlob,
        receipt: MediaWriterClosure,
    },
    Abandon,
}

impl MediaStageCommand {
    pub fn apply(
        self,
        ticket: &MediaStageTicket,
        previous: Option<MediaStage>,
    ) -> Result<MediaStage, Error> {
        ticket.validate()?;
        let Some(mut current) = previous else {
            let fresh = matches!(&self, Self::ReserveFresh);
            return match self {
                Self::Reserve | Self::ReserveFresh => Ok(MediaStage {
                    ticket: ticket.clone(),
                    state: MediaStageState::Reserved,
                    mailbox_acceptance: None,
                    tool_acceptance: None,
                    writer_lifecycle: fresh.then_some(MediaWriterLifecycle::Admitted),
                }),
                _ => Err(conflict("original reservation missing")),
            };
        };
        current.validate_for(ticket)?;
        match (self, &current.state) {
            (Self::Reserve, _) => {}
            (Self::ReserveFresh, _) => {
                return Err(conflict("physical media writer was already admitted"));
            }
            (Self::Verify(blob), MediaStageState::Reserved) => {
                blob.validate()?;
                if blob.incarnation() != ticket.incarnation() {
                    return Err(conflict("receipt is for another incarnation"));
                }
                current.state = MediaStageState::Verified { blob };
            }
            (
                Self::Verify(blob),
                MediaStageState::Verified { blob: original }
                | MediaStageState::Reachable { blob: original },
            ) if &blob == original => {}
            (Self::VerifyClosed { blob, receipt }, state) => {
                receipt.validate_for(ticket, &blob)?;
                match &current.writer_lifecycle {
                    Some(MediaWriterLifecycle::Admitted) => {}
                    Some(MediaWriterLifecycle::Closed { receipt: old }) if old == &receipt => {}
                    _ => return Err(conflict("writer closure requires exact fresh admission")),
                }
                current.state = match state {
                    MediaStageState::Reserved => MediaStageState::Verified { blob },
                    MediaStageState::Verified { blob: original }
                    | MediaStageState::Reachable { blob: original }
                        if original == &blob =>
                    {
                        state.clone()
                    }
                    MediaStageState::Abandoned { verified }
                        if verified.as_ref().is_none_or(|original| original == &blob) =>
                    {
                        MediaStageState::Abandoned {
                            verified: Some(blob),
                        }
                    }
                    _ => return Err(conflict("writer closure would replace verified bytes")),
                };
                current.writer_lifecycle = Some(MediaWriterLifecycle::Closed { receipt });
            }
            (Self::Verify(_), _) => {
                return Err(conflict(
                    "cannot replace or revive verified/abandoned stage",
                ));
            }
            (Self::Abandon, MediaStageState::Reserved) => {
                current.state = MediaStageState::Abandoned { verified: None };
            }
            (Self::Abandon, MediaStageState::Verified { blob }) => {
                current.state = MediaStageState::Abandoned {
                    verified: Some(blob.clone()),
                };
            }
            (Self::Abandon, MediaStageState::Abandoned { .. }) => {}
            (Self::Abandon, MediaStageState::Reachable { .. }) => {
                return Err(conflict("reachable source cannot be abandoned"));
            }
        }
        current.validate_for(ticket)?;
        Ok(current)
    }
}

/// One byte-ingest lifecycle for Host inputs and trusted tool producers.
pub async fn stage_original_bytes(
    catalog: &dyn MediaStageCatalog,
    backend: &dyn super::MediaBlobStore,
    ticket: &MediaStageTicket,
    source: super::MediaByteStream,
    max_bytes: Option<u64>,
) -> Result<MediaReference, Error> {
    let reserved = catalog
        .mutate_media_stage(ticket, MediaStageCommand::ReserveFresh)
        .await?;
    reserved.validate_for(ticket)?;
    if reserved.state() != &MediaStageState::Reserved {
        return Err(conflict("fresh original is not reserved"));
    }
    let (blob, closure) = backend
        .ingest_with_closure(ticket, source, max_bytes)
        .await?;
    let command = match closure {
        Some(receipt) => MediaStageCommand::VerifyClosed { blob, receipt },
        None => MediaStageCommand::Verify(blob),
    };
    let verified = catalog.mutate_media_stage(ticket, command).await?;
    verified.validate_for(ticket)?;
    verified.reference()
}

/// Optional durable staging capability of a RuntimeAuthority. No model tool
/// receives this port. Later source admission can atomically make a verified
/// object reachable, and GC must additionally protect physical writer liveness.
#[async_trait]
pub trait MediaStageCatalog: Send + Sync {
    /// Native-only explicit peer offer; never inferred from model text.
    async fn offer_peer_media(
        &self,
        _lease: &crate::lease::Lease,
        _intent: &super::PeerMediaIntent,
    ) -> Result<crate::mailbox::MailDelivery, Error> {
        Err(conflict("native media handoff is unavailable"))
    }
    async fn mutate_media_stage(
        &self,
        ticket: &MediaStageTicket,
        command: MediaStageCommand,
    ) -> Result<MediaStage, Error>;
    async fn media_stage(&self, ticket: &MediaStageTicket) -> Result<Option<MediaStage>, Error>;
    /// Native operator/SDK diagnostics only; never exposed as a model tool.
    async fn media_inventory(
        &self,
        request: MediaInventoryRequest,
    ) -> Result<MediaInventoryPage, Error> {
        request.validate()?;
        Err(conflict("native media inventory is unavailable"))
    }
}
#[cfg(all(test, any(feature = "sqlite", feature = "network-storage")))]
pub(crate) async fn catalog_contract(
    catalog: &dyn MediaStageCatalog,
    authority: &str,
) -> MediaStageTicket {
    use crate::media::{LocalMediaBlobStore, MediaBlobStore};
    use futures::stream;
    let ticket = MediaStageTicket::fresh(
        authority.to_owned(),
        "test-media-store".into(),
        JobMediaOrigin {
            run_id: "test-run".into(),
            thread_id: "test-thread".into(),
            attachment_index: 0,
        },
        "image/png".into(),
    )
    .unwrap();
    use MediaStageCommand as Command;
    assert!(catalog.media_stage(&ticket).await.unwrap().is_none());
    let (a, b) = tokio::join!(
        catalog.mutate_media_stage(&ticket, Command::Reserve),
        catalog.mutate_media_stage(&ticket, Command::Reserve)
    );
    let initial = a.unwrap();
    assert_eq!(initial, b.unwrap());
    assert_eq!(initial.state(), &MediaStageState::Reserved);
    assert!(!initial.writer_closed());
    let legacy_payload = serde_json::to_value(&initial).unwrap();
    assert!(legacy_payload.get("writer_lifecycle").is_none());
    assert_eq!(
        serde_json::from_value::<MediaStage>(legacy_payload).unwrap(),
        initial
    );
    let wrong = MediaStageTicket {
        writer: MediaIncarnation::new(),
        ..ticket.clone()
    };
    assert!(
        catalog
            .mutate_media_stage(&wrong, Command::Reserve)
            .await
            .is_err()
    );
    assert!(catalog.media_stage(&wrong).await.is_err());
    // A conflict on reference_id alone must not be accepted as an
    // idempotent replay of a different incarnation.
    let alias = MediaStageTicket {
        incarnation: MediaIncarnation::new(),
        ..ticket.clone()
    };
    assert!(
        catalog
            .mutate_media_stage(&alias, Command::Reserve)
            .await
            .is_err()
    );
    assert!(catalog.media_stage(&alias).await.unwrap().is_none());
    assert_eq!(
        catalog.media_stage(&ticket).await.unwrap(),
        Some(initial.clone())
    );

    let dir = tempfile::tempdir().unwrap();
    let bytes = LocalMediaBlobStore::open(&dir.path().join("media")).unwrap();
    let blob = bytes
        .ingest(
            ticket.incarnation(),
            Box::pin(stream::iter([Ok(b"media bytes".to_vec())])),
            None,
        )
        .await
        .unwrap();
    let verified = catalog
        .mutate_media_stage(&ticket, Command::Verify(blob.clone()))
        .await
        .unwrap();
    assert_eq!(
        verified.state(),
        &MediaStageState::Verified { blob: blob.clone() }
    );
    assert!(
        !verified.writer_closed(),
        "legacy Verify is not closure evidence"
    );
    assert!(
        catalog
            .mutate_media_stage(
                &ticket,
                Command::VerifyClosed {
                    receipt: MediaWriterClosure::attest_completed(&ticket, &blob).unwrap(),
                    blob: blob.clone(),
                }
            )
            .await
            .is_err(),
        "legacy reservation must not acquire fresh closure"
    );
    assert_eq!(
        catalog
            .mutate_media_stage(&ticket, Command::Verify(blob.clone()))
            .await
            .unwrap(),
        verified
    );
    assert_eq!(
        catalog
            .mutate_media_stage(&ticket, Command::Reserve)
            .await
            .unwrap(),
        verified
    );
    let false_receipt = MediaBlob::from_verified_parts(
        ticket.incarnation().clone(),
        "a".repeat(64),
        blob.byte_len(),
        blob.chunk_sha256().to_owned(),
    )
    .unwrap();
    assert!(
        catalog
            .mutate_media_stage(&ticket, Command::Verify(false_receipt))
            .await
            .is_err()
    );
    let wrong_authority = MediaStageTicket {
        authority: "other-authority".into(),
        ..ticket.clone()
    };
    assert!(catalog.media_stage(&wrong_authority).await.is_err());

    let (settled, late) = tokio::join!(
        catalog.mutate_media_stage(&ticket, Command::Abandon),
        catalog.mutate_media_stage(&ticket, Command::Verify(blob.clone()))
    );
    let expected = MediaStageState::Abandoned {
        verified: Some(blob.clone()),
    };
    assert_eq!(settled.unwrap().state(), &expected);
    if let Ok(late) = late {
        assert_eq!(late, verified);
    }
    let retired = catalog.media_stage(&ticket).await.unwrap().unwrap();
    assert_eq!(retired.state(), &expected);
    assert!(
        catalog
            .mutate_media_stage(&ticket, Command::Verify(blob))
            .await
            .is_err()
    );
    assert_eq!(
        catalog
            .mutate_media_stage(&ticket, Command::Reserve)
            .await
            .unwrap(),
        retired
    );
    physical_ingress_contract(catalog, authority).await;
    ticket
}

#[cfg(all(test, any(feature = "sqlite", feature = "network-storage")))]
async fn physical_ingress_contract(catalog: &dyn MediaStageCatalog, authority: &str) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::oneshot;
    let ticket = || {
        MediaStageTicket::fresh(
            authority.to_owned(),
            "test-media-store".into(),
            JobMediaOrigin {
                run_id: "test-ingress".into(),
                thread_id: "test-thread".into(),
                attachment_index: 0,
            },
            "image/png".into(),
        )
        .unwrap()
    };
    let dir = tempfile::tempdir().unwrap();
    let backend = super::LocalMediaBlobStore::open(&dir.path().join("media")).unwrap();
    // Existing third-party implementations only implement ingest/read/delete.
    // The default must preserve content verification without implying closure.
    struct LegacyBackend<'a>(&'a super::LocalMediaBlobStore);
    #[async_trait]
    impl super::MediaBlobStore for LegacyBackend<'_> {
        async fn ingest(
            &self,
            incarnation: &MediaIncarnation,
            source: super::MediaByteStream,
            max_bytes: Option<u64>,
        ) -> Result<MediaBlob, Error> {
            self.0.ingest(incarnation, source, max_bytes).await
        }
        async fn read_range(
            &self,
            blob: &MediaBlob,
            range: std::ops::Range<u64>,
        ) -> Result<super::MediaByteStream, Error> {
            self.0.read_range(blob, range).await
        }
        async fn delete_incarnation(&self, incarnation: &MediaIncarnation) -> Result<(), Error> {
            self.0.delete_incarnation(incarnation).await
        }
    }
    let legacy = ticket();
    let source = Box::pin(futures::stream::iter([Ok(b"legacy".to_vec())]));
    stage_original_bytes(catalog, &LegacyBackend(&backend), &legacy, source, None)
        .await
        .unwrap();
    let legacy = catalog.media_stage(&legacy).await.unwrap().unwrap();
    assert!(!legacy.writer_closed());
    assert!(legacy.reference().is_ok());

    let race = ticket();
    let (entered, wait_enter) = oneshot::channel();
    let (resume, wait_resume) = oneshot::channel();
    let duplicate_polls = std::sync::Arc::new(AtomicUsize::new(0));
    let polls = duplicate_polls.clone();
    let first = Box::pin(futures::stream::once(async move {
        entered.send(()).unwrap();
        wait_resume.await.unwrap();
        Ok(b"first physical stream".to_vec())
    }));
    let duplicate = Box::pin(futures::stream::once(async move {
        polls.fetch_add(1, Ordering::SeqCst);
        Ok(b"duplicate physical stream".to_vec())
    }));
    let (first, duplicate) = tokio::join!(
        stage_original_bytes(catalog, &backend, &race, first, None),
        async {
            wait_enter.await.unwrap();
            let result = stage_original_bytes(catalog, &backend, &race, duplicate, None).await;
            resume.send(()).unwrap();
            result
        }
    );
    assert_eq!(
        duplicate_polls.load(Ordering::SeqCst),
        0,
        "duplicate must not poll input"
    );
    assert!(duplicate.is_err());
    let verified = first.unwrap();
    assert_eq!(verified.byte_len(), 21);
    let closed = catalog.media_stage(&race).await.unwrap().unwrap();
    assert!(closed.writer_closed());
    let MediaStageState::Verified { blob } = closed.state() else {
        panic!("expected verified stage")
    };
    assert_eq!(
        catalog
            .mutate_media_stage(
                &race,
                MediaStageCommand::VerifyClosed {
                    blob: blob.clone(),
                    receipt: MediaWriterClosure::attest_completed(&race, blob).unwrap(),
                }
            )
            .await
            .unwrap(),
        closed
    );
    assert_eq!(
        catalog
            .media_stage(&race)
            .await
            .unwrap()
            .unwrap()
            .reference()
            .unwrap(),
        verified
    );

    let concurrent = ticket();
    let (a, b) = tokio::join!(
        catalog.mutate_media_stage(&concurrent, MediaStageCommand::ReserveFresh),
        catalog.mutate_media_stage(&concurrent, MediaStageCommand::ReserveFresh)
    );
    assert_ne!(
        a.is_ok(),
        b.is_ok(),
        "exactly one fresh native writer admission"
    );
    let winning = a.or(b).unwrap();
    assert_eq!(winning.state(), &MediaStageState::Reserved);
    assert!(!winning.writer_closed());
    assert_eq!(
        catalog.media_stage(&concurrent).await.unwrap(),
        Some(winning)
    );

    let lost = ticket();
    catalog
        .mutate_media_stage(&lost, MediaStageCommand::ReserveFresh)
        .await
        .unwrap();
    let retry_polls = std::sync::Arc::new(AtomicUsize::new(0));
    let polls = retry_polls.clone();
    let retry = Box::pin(futures::stream::once(async move {
        polls.fetch_add(1, Ordering::SeqCst);
        Ok(b"uncertain retry".to_vec())
    }));
    assert!(
        stage_original_bytes(catalog, &backend, &lost, retry, None)
            .await
            .is_err()
    );
    assert_eq!(retry_polls.load(Ordering::SeqCst), 0);
    assert_eq!(
        catalog.media_stage(&lost).await.unwrap().unwrap().state(),
        &MediaStageState::Reserved
    );
    assert!(
        !catalog
            .media_stage(&lost)
            .await
            .unwrap()
            .unwrap()
            .writer_closed()
    );

    // Abandon while a physical stream is alive does not prove quiescence.
    // When the real backend later finishes, record closure without reviving
    // the source. The invoking helper must still refuse a reference.
    let abandoned = ticket();
    let (entered, wait_enter) = oneshot::channel();
    let (resume, wait_resume) = oneshot::channel();
    let delayed = Box::pin(futures::stream::once(async move {
        entered.send(()).unwrap();
        wait_resume.await.unwrap();
        Ok(b"late durable bytes".to_vec())
    }));
    let (result, retired) = tokio::join!(
        stage_original_bytes(catalog, &backend, &abandoned, delayed, None),
        async {
            wait_enter.await.unwrap();
            let retired = catalog
                .mutate_media_stage(&abandoned, MediaStageCommand::Abandon)
                .await
                .unwrap();
            assert!(!retired.writer_closed());
            resume.send(()).unwrap();
            retired
        }
    );
    assert!(
        result.is_err(),
        "abandoned bytes must never become a reference"
    );
    assert_eq!(
        retired.state(),
        &MediaStageState::Abandoned { verified: None }
    );
    let closed_retired = catalog.media_stage(&abandoned).await.unwrap().unwrap();
    assert!(closed_retired.writer_closed());
    assert!(closed_retired.reference().is_err());
    let MediaStageState::Abandoned {
        verified: Some(blob),
    } = closed_retired.state()
    else {
        panic!("late physical receipt missing")
    };
    assert_eq!(
        catalog
            .mutate_media_stage(
                &abandoned,
                MediaStageCommand::VerifyClosed {
                    blob: blob.clone(),
                    receipt: MediaWriterClosure::attest_completed(&abandoned, blob).unwrap(),
                }
            )
            .await
            .unwrap(),
        closed_retired
    );
    let bad = MediaWriterClosure::attest_completed(&abandoned, blob).unwrap();
    assert!(
        catalog
            .mutate_media_stage(
                &race,
                MediaStageCommand::VerifyClosed {
                    blob: blob.clone(),
                    receipt: bad,
                }
            )
            .await
            .is_err()
    );

    // A failed stream or a dropped future is not positive physical closure.
    let failed = ticket();
    let error_input = Box::pin(futures::stream::iter([Err(conflict(
        "injected source failure",
    ))]));
    assert!(
        stage_original_bytes(catalog, &backend, &failed, error_input, None)
            .await
            .is_err()
    );
    let failed_state = catalog
        .mutate_media_stage(&failed, MediaStageCommand::Abandon)
        .await
        .unwrap();
    assert!(!failed_state.writer_closed());

    // Force the native create-new publication to fail after streaming and
    // flushing the temporary file. A storage error is not a close receipt.
    let blocked = ticket();
    use super::MediaBlobStore;
    backend
        .ingest(
            blocked.incarnation(),
            Box::pin(futures::stream::iter([Ok(b"existing".to_vec())])),
            None,
        )
        .await
        .unwrap();
    let collision = Box::pin(futures::stream::iter([Ok(b"must not replace".to_vec())]));
    assert!(
        stage_original_bytes(catalog, &backend, &blocked, collision, None)
            .await
            .is_err()
    );
    let blocked_state = catalog
        .mutate_media_stage(&blocked, MediaStageCommand::Abandon)
        .await
        .unwrap();
    assert!(!blocked_state.writer_closed());

    let cancelled = ticket();
    let (entered, wait_enter) = oneshot::channel();
    {
        let open = Box::pin(futures::stream::once(async move {
            entered.send(()).unwrap();
            std::future::pending::<Result<Vec<u8>, Error>>().await
        }));
        let pending = stage_original_bytes(catalog, &backend, &cancelled, open, None);
        tokio::pin!(pending);
        tokio::select! {
            result = &mut pending => panic!("writer completed without source: {result:?}"),
            result = wait_enter => result.unwrap(),
        }
        // dropping the in-flight future is intentionally not a receipt
    }
    let cancelled_state = catalog
        .mutate_media_stage(&cancelled, MediaStageCommand::Abandon)
        .await
        .unwrap();
    assert!(!cancelled_state.writer_closed());

    // Simulate a backend that owns a detached asynchronous writer. Dropping
    // the caller while its ingest is pending must not assert closure, even
    // when that writer later really publishes a readable immutable blob.
    struct DetachedBackend {
        store: super::LocalMediaBlobStore,
        completed: std::sync::Mutex<Option<oneshot::Sender<MediaBlob>>>,
    }
    #[async_trait]
    impl super::MediaBlobStore for DetachedBackend {
        async fn ingest(
            &self,
            incarnation: &MediaIncarnation,
            source: super::MediaByteStream,
            max_bytes: Option<u64>,
        ) -> Result<MediaBlob, Error> {
            let store = self.store.clone();
            let incarnation = incarnation.clone();
            let completed = self.completed.lock().unwrap().take().unwrap();
            tokio::spawn(async move {
                let blob = store.ingest(&incarnation, source, max_bytes).await?;
                completed.send(blob.clone()).unwrap();
                Ok(blob)
            })
            .await
            .map_err(|_| conflict("detached test writer join failure"))?
        }
        async fn ingest_with_closure(
            &self,
            ticket: &MediaStageTicket,
            source: super::MediaByteStream,
            max_bytes: Option<u64>,
        ) -> Result<(MediaBlob, Option<MediaWriterClosure>), Error> {
            let blob = self.ingest(ticket.incarnation(), source, max_bytes).await?;
            Ok((
                blob.clone(),
                Some(MediaWriterClosure::attest_completed(ticket, &blob)?),
            ))
        }
        async fn read_range(
            &self,
            blob: &MediaBlob,
            range: std::ops::Range<u64>,
        ) -> Result<super::MediaByteStream, Error> {
            self.store.read_range(blob, range).await
        }
        async fn delete_incarnation(&self, incarnation: &MediaIncarnation) -> Result<(), Error> {
            self.store.delete_incarnation(incarnation).await
        }
    }
    let detached = ticket();
    let (completed, wait_completed) = oneshot::channel();
    let detached_backend = DetachedBackend {
        store: backend.clone(),
        completed: std::sync::Mutex::new(Some(completed)),
    };
    let (entered, wait_enter) = oneshot::channel();
    let (release, wait_release) = oneshot::channel();
    {
        let source = Box::pin(futures::stream::once(async move {
            entered.send(()).unwrap();
            wait_release.await.unwrap();
            Ok(b"detached physical publish".to_vec())
        }));
        let pending = stage_original_bytes(catalog, &detached_backend, &detached, source, None);
        tokio::pin!(pending);
        tokio::select! {
            result = &mut pending => panic!("detached writer completed before release: {result:?}"),
            result = wait_enter => result.unwrap(),
        }
    }
    let retired = catalog
        .mutate_media_stage(&detached, MediaStageCommand::Abandon)
        .await
        .unwrap();
    assert!(!retired.writer_closed());
    release.send(()).unwrap();
    let blob = wait_completed.await.unwrap();
    use futures::TryStreamExt;
    let read = backend
        .read_range(&blob, 0..blob.byte_len())
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .concat();
    assert_eq!(read, b"detached physical publish");
    assert_eq!(
        catalog.media_stage(&detached).await.unwrap().unwrap(),
        retired
    );

    // Query the same native catalog in small pages. No bytes are loaded,
    // no original row is mutated, and no state is a deletion authorization.
    assert!(
        catalog
            .media_inventory(MediaInventoryRequest {
                after: None,
                limit: 0
            })
            .await
            .is_err()
    );
    let mut after = None;
    let mut observed = std::collections::BTreeMap::new();
    loop {
        let page = catalog
            .media_inventory(MediaInventoryRequest {
                after: after.clone(),
                limit: 2,
            })
            .await
            .unwrap();
        assert!(page.entries.len() <= 2);
        for entry in &page.entries {
            if let Some(previous) = &after {
                assert!(entry.incarnation.as_str() > previous.as_str());
            }
            assert!(
                observed
                    .insert(entry.incarnation.as_str().to_owned(), entry.clone())
                    .is_none()
            );
        }
        match page.next_after {
            Some(cursor) => {
                assert_eq!(page.entries.last().unwrap().incarnation, cursor);
                after = Some(cursor);
            }
            None => break,
        }
    }
    let completed = &observed[race.incarnation().as_str()];
    assert_eq!(completed.source_state, MediaInventorySourceState::Verified);
    assert_eq!(completed.writer_state, MediaInventoryWriterState::Closed);
    assert_eq!(completed.verified_bytes, Some(21));
    let retired = &observed[abandoned.incarnation().as_str()];
    assert_eq!(retired.source_state, MediaInventorySourceState::Abandoned);
    assert_eq!(retired.writer_state, MediaInventoryWriterState::Closed);
    let unknown = &observed[cancelled.incarnation().as_str()];
    assert_eq!(unknown.source_state, MediaInventorySourceState::Abandoned);
    assert_eq!(
        unknown.writer_state,
        MediaInventoryWriterState::AdmittedUnclosed
    );
    assert_eq!(unknown.verified_bytes, None);
    assert_eq!(
        observed[legacy.ticket().incarnation().as_str()].writer_state,
        MediaInventoryWriterState::AdmittedUnclosed
    );
    assert_eq!(
        catalog.media_stage(&abandoned).await.unwrap().unwrap(),
        closed_retired
    );
}

#[cfg(all(test, any(feature = "sqlite", feature = "network-storage")))]
async fn inventory_entry(
    catalog: &dyn MediaStageCatalog,
    ticket: &MediaStageTicket,
) -> MediaInventoryEntry {
    let mut after = None;
    loop {
        let page = catalog
            .media_inventory(MediaInventoryRequest { after, limit: 128 })
            .await
            .unwrap();
        if let Some(entry) = page
            .entries
            .into_iter()
            .find(|entry| &entry.incarnation == ticket.incarnation())
        {
            return entry;
        }
        after = page.next_after;
        assert!(after.is_some(), "original missing from native inventory");
    }
}

/// Exercise the real queue admission rather than a stand-alone state mock.
#[cfg(all(test, any(feature = "sqlite", feature = "network-storage")))]
pub(crate) async fn publication_contract<
    A: crate::runtime_contract::RuntimeAuthority + MediaStageCatalog + super::JobMediaReadCatalog,
>(
    catalog: &A,
    authority: &str,
) -> MediaStageTicket {
    use crate::{
        InputPart, Model, ModelRequest, ModelResponse, RunContext, StaticPrompt,
        interjection::PendingInterjection,
        media::{LocalMediaBlobStore, MediaBlobStore},
        program::CompiledProgram,
        registry::{InstanceFactory, ModuleDefinition, ModuleInstance, ModuleRef, ModuleRegistry},
        runtime_contract::ProgramSubmission,
    };
    use futures::stream;
    use std::sync::Arc;
    struct Never;
    #[async_trait]
    impl Model for Never {
        async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
            Err(conflict("publication fixture must never dispatch"))
        }
    }
    let mut registry = ModuleRegistry::default();
    registry
        .register_factory(Arc::new(InstanceFactory::new(
            "media.fixture.model",
            "1",
            ModuleInstance::Model(Arc::new(Never)),
        )))
        .unwrap();
    registry
        .register_factory(Arc::new(InstanceFactory::new(
            "media.fixture.prompt",
            "1",
            ModuleInstance::Prompt(Arc::new(StaticPrompt("Inspect original media.".into()))),
        )))
        .unwrap();
    for (id, factory) in [
        ("model", "media.fixture.model"),
        ("prompt", "media.fixture.prompt"),
    ] {
        registry
            .define(ModuleDefinition {
                reference: ModuleRef::new(id, "1"),
                factory: factory.into(),
                config: serde_json::json!({}),
                dependencies: Default::default(),
            })
            .unwrap();
    }
    let definition = serde_json::from_value(serde_json::json!({
        "name":"media-job-fixture", "model":{"id":"model","version":"1"}, "prompt":{"id":"prompt","version":"1"}
    })).unwrap();
    let compiled =
        CompiledProgram::for_agent(&crate::compile::compile_agent(definition, &registry).unwrap())
            .unwrap();
    let run = format!("media-run-{}", MediaIncarnation::new().as_str());
    let thread = format!("media-thread-{}", MediaIncarnation::new().as_str());
    let origin = JobMediaOrigin {
        run_id: run.clone(),
        thread_id: thread.clone(),
        attachment_index: 0,
    };
    let ticket = MediaStageTicket::fresh(
        authority.into(),
        "test-store".into(),
        origin.clone(),
        "image/png".into(),
    )
    .unwrap();
    let wrong_position = MediaStageTicket::fresh(
        authority.into(),
        "test-store".into(),
        origin,
        "image/png".into(),
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = LocalMediaBlobStore::open(&dir.path().join("media")).unwrap();
    let stride = crate::media::MEDIA_INTEGRITY_CHUNK;
    let mut payload = b"raw evidence".to_vec();
    payload.extend((0..2 * stride + 37).map(|i| (i % 251) as u8));
    let mut descriptors = Vec::new();
    for stage in [&ticket, &wrong_position] {
        catalog
            .mutate_media_stage(stage, MediaStageCommand::Reserve)
            .await
            .unwrap();
        let blob = store
            .ingest(
                stage.incarnation(),
                Box::pin(stream::iter([Ok(payload.clone())])),
                None,
            )
            .await
            .unwrap();
        let verified = catalog
            .mutate_media_stage(stage, MediaStageCommand::Verify(blob))
            .await
            .unwrap();
        descriptors.push(InputPart::Media {
            reference: verified.reference().unwrap(),
        });
    }
    let submit = |id: &str, attachments: Vec<InputPart>| {
        ProgramSubmission::for_program(
            &compiled,
            &thread,
            id,
            Some(PendingInterjection {
                text: "Inspect.".into(),
                attachments,
            }),
        )
        .unwrap()
    };
    // Inserting the first reference and failing the second must roll back the
    // whole job plus its first reference. Equal bytes confer no access.
    assert!(
        catalog
            .enqueue_program_job(submit(&run, descriptors.clone()))
            .await
            .is_err()
    );
    assert!(catalog.execution_job(&run).await.unwrap().is_none());
    for stage in [&ticket, &wrong_position] {
        assert!(matches!(
            catalog.media_stage(stage).await.unwrap().unwrap().state(),
            MediaStageState::Verified { .. }
        ));
    }
    let part = descriptors.first().unwrap().clone();
    let denied = crate::governance::sample_model(
        &Never,
        ModelRequest {
            messages: vec![crate::Message::UserParts {
                content: vec![part.clone()],
            }],
            tools: vec![],
            settings: serde_json::Value::Null,
        },
        &RunContext::default(),
        "media-before-materialization",
        false,
        |_| std::future::ready(Ok(())),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(denied, Error::Composition(ref message) if message.contains("unmaterialized media reference"))
    );
    let valid = submit(&run, vec![part.clone()]);
    let accepted = catalog.enqueue_program_job(valid.clone()).await.unwrap();
    let replay = catalog.enqueue_program_job(valid).await.unwrap();
    assert_eq!(accepted.digest, replay.digest);
    let reachable = catalog.media_stage(&ticket).await.unwrap().unwrap();
    assert!(matches!(
        reachable.state(),
        MediaStageState::Reachable { .. }
    ));
    assert!(
        catalog
            .mutate_media_stage(&ticket, MediaStageCommand::Abandon)
            .await
            .is_err()
    );
    let misuse = format!("media-misuse-{}", MediaIncarnation::new().as_str());
    assert!(
        catalog
            .enqueue_program_job(submit(&misuse, vec![part]))
            .await
            .is_err()
    );
    assert!(catalog.execution_job(&misuse).await.unwrap().is_none());

    // Physical read admission uses the *committed* original job and a live
    // lease, not a digest, prospective writer ticket or requested scope.
    use futures::TryStreamExt;
    use std::time::Duration;
    let lease = catalog
        .acquire_lease(
            accepted.submission.thread_key(),
            "reader-one".into(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    let reference = reachable.reference().unwrap();
    let request = super::MediaReadRequest::fresh(
        ticket.job_origin().unwrap().clone(),
        reference.clone(),
        4..12,
    )
    .unwrap();
    assert!(
        catalog.hold_job_media(&lease, &request).await.is_err(),
        "queued is not active read authority"
    );
    let claimed = catalog
        .claim_queued_job(&lease, &run, &accepted.digest, true)
        .await
        .unwrap()
        .unwrap();
    assert!(!claimed.initialized);
    // A queue claim is not an acknowledged running job. Exercise the real
    // begin + checkpoint proof + input acknowledgment used by the worker.
    let composition = compiled.composition_identity().to_string();
    catalog
        .begin_execution(
            &lease,
            crate::history::ExecutionRecord {
                submission: Some(accepted.digest.clone()),
                run_id: run.clone(),
                thread_id: thread.clone(),
                snapshot: accepted.submission.snapshot.clone(),
                composition: composition.clone(),
                status: "running".into(),
                outcome: None,
                error: None,
                model_failure: None,
            },
            false,
        )
        .await
        .unwrap();
    let proof = claimed.saved.proof().unwrap();
    use crate::Checkpointer;
    catalog
        .fenced_state(&lease)
        .unwrap()
        .save(
            lease.key(),
            None,
            crate::Checkpoint {
                version: 1,
                revision: 1,
                composition,
                state: crate::RunState {
                    execution_run_id: Some(run.clone()),
                    input_progress: crate::mailbox::InputProgress {
                        initial: Some(proof),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            },
        )
        .await
        .unwrap();
    catalog
        .acknowledge_initial_job_input(&lease, &claimed.saved)
        .await
        .unwrap();
    assert_eq!(
        catalog.execution_job(&run).await.unwrap().unwrap().status,
        crate::runtime_contract::JobStatus::Running
    );
    // The common native source contract also proves an explicit peer offer:
    // a real admitted sender/child, immutable source and mailbox under the
    // same root lease. Pending offers cannot acquire read authority.
    use crate::mailbox::{
        InputAcknowledgment, InputAddress, InputInbox, InputKind, InputStatus, MailInput,
        MailboxSender,
    };
    let sender = InputAddress {
        root_run_id: run.clone(),
        run_id: run.clone(),
        thread_id: thread.clone(),
        agent: accepted.submission.snapshot.name().to_string(),
    };
    let child_id = format!("{}-handoff-child", run);
    let sibling_id = format!("{}-handoff-sibling", run);
    let mut children = Vec::new();
    for target in [&child_id, &sibling_id] {
        let child = crate::history::ChildRunRecord {
            root_run_id: run.clone(),
            parent_run_id: run.clone(),
            run_id: target.clone(),
            thread_id: format!("{target}-thread"),
            agent_name: "media-recipient-fixture".into(),
            composition: compiled.composition_identity().to_string(),
            status: "running".into(),
            error: None,
            kind: Some("agent".into()),
            checkpoint_key: Some(crate::state::checkpoint_key(
                "media-recipient-fixture",
                &format!("{target}-thread"),
            )),
            workflow_ref: None,
            node_id: None,
        };
        children.push(InputAddress {
            root_run_id: run.clone(),
            run_id: target.clone(),
            thread_id: child.thread_id.clone(),
            agent: child.agent_name.clone(),
        });
        catalog.begin_attached_child(&lease, child).await.unwrap();
    }
    let child_address = children.first().unwrap().clone();
    let sibling_address = children.last().unwrap().clone();
    let fenced = catalog.fenced_state(&lease).unwrap();
    let before = fenced.load(lease.key()).await.unwrap().unwrap();
    let mut dispatch = before.clone();
    dispatch.revision += 1;
    let call = crate::ToolCall {
        id: "peer-offer-fixture".into(),
        name: "agent_messages".into(),
        arguments: serde_json::json!({}),
    };
    dispatch.state.in_flight = Some(call.clone());
    dispatch.state.pending_tools.push_back(call.clone());
    dispatch.state.tool_revision = "peer-fixture-revision".into();
    dispatch.state.messages.push(crate::Message::UserParts {
        content: vec![InputPart::Media {
            reference: reference.clone(),
        }],
    });
    let op = crate::tools::operation_key(
        &dispatch.state,
        &RunContext::new(thread.clone(), run.clone()),
        &call,
    )
    .unwrap();
    let offer = super::PeerMediaIntent::fixture(
        sender.clone(),
        call.clone(),
        op.clone(),
        reference.clone(),
        child_id.clone(),
    );
    assert!(
        catalog.offer_peer_media(&lease, &offer).await.is_err(),
        "no committed dispatch"
    );
    fenced
        .save(lease.key(), Some(before.revision), dispatch.clone())
        .await
        .unwrap();
    let delivery = catalog.offer_peer_media(&lease, &offer).await.unwrap();
    assert_eq!(delivery.envelope.address, child_address);
    assert_eq!(delivery.status, InputStatus::Pending);
    let observed = inventory_entry(catalog, &ticket).await;
    assert_eq!(observed.source_state, MediaInventorySourceState::Reachable);
    assert!(
        observed.indexed_peer_offer,
        "pending native peer offer remains visible"
    );
    let repeated = catalog.offer_peer_media(&lease, &offer).await.unwrap();
    assert_eq!(delivery.sequence, repeated.sequence);
    assert_eq!(delivery.digest, repeated.digest);
    let changed = super::PeerMediaIntent::fixture(
        sender.clone(),
        call,
        op,
        reference.clone(),
        sibling_id.clone(),
    );
    assert!(
        catalog.offer_peer_media(&lease, &changed).await.is_err(),
        "one operation cannot change recipient"
    );
    assert!(
        MailboxSender::input_status(catalog, &sibling_address, &delivery.envelope.input_id)
            .await
            .unwrap()
            .is_none()
    );
    for address in [child_address.clone(), sibling_address.clone()] {
        let pending =
            super::HistoricalMediaReadRequest::fresh_child(address, reference.clone(), 0..1)
                .unwrap();
        assert!(
            catalog.hold_context_media(&lease, &pending).await.is_err(),
            "pending offer is not a read grant"
        );
    }
    // A claimed delivery alone and a malformed committed view cannot
    // mint a recipient acceptance. Only the exact synthetic view may ACK.
    let claimed_peer = fenced
        .claim(&child_address, InputKind::PeerMedia)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claimed_peer.sequence, delivery.sequence);
    assert!(
        fenced.acknowledge(&claimed_peer, None).await.is_err(),
        "no recipient checkpoint"
    );
    let MailInput::PeerMedia { offer: peer } = &claimed_peer.envelope.input else {
        panic!("typed peer delivery expected");
    };
    let child_key = crate::state::checkpoint_key(&child_address.agent, &child_address.thread_id);
    let mut recipient_cp = crate::Checkpoint {
        version: 1,
        revision: 1,
        composition: compiled.composition_identity().to_string(),
        state: crate::RunState {
            execution_run_id: Some(child_address.run_id.clone()),
            messages: vec![crate::Message::User {
                content: "not the certified view".into(),
            }],
            ..Default::default()
        },
    };
    recipient_cp.state.hook_progress.synthetic_inputs.push(0);
    recipient_cp
        .state
        .input_progress
        .delivered
        .insert(delivery.sequence, delivery.digest.clone());
    recipient_cp.state.input_progress.unacknowledged = Some(InputAcknowledgment {
        delivery: claimed_peer.clone(),
        rejection: None,
        peer_index: Some(0),
    });
    fenced
        .save(&child_key, None, recipient_cp.clone())
        .await
        .unwrap();
    assert!(
        fenced.acknowledge(&claimed_peer, None).await.is_err(),
        "wrong synthetic view"
    );
    recipient_cp.revision += 1;
    recipient_cp.state.messages = vec![peer.message()];
    fenced
        .save(&child_key, Some(1), recipient_cp.clone())
        .await
        .unwrap();
    let mut forged = claimed_peer.clone();
    forged.digest = "a".repeat(64);
    assert!(fenced.acknowledge(&forged, None).await.is_err());
    fenced.acknowledge(&claimed_peer, None).await.unwrap();
    recipient_cp.revision += 1;
    recipient_cp.state.input_progress.unacknowledged = None;
    fenced
        .save(&child_key, Some(2), recipient_cp.clone())
        .await
        .unwrap();
    // Delivery replay after the checkpoint moves beyond the ACK must remain
    // idempotent, without consulting a no-longer-present ACK.
    fenced.acknowledge(&claimed_peer, None).await.unwrap();
    let delivered_peer =
        MailboxSender::input_status(catalog, &child_address, &delivery.envelope.input_id)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(delivered_peer.status, InputStatus::Delivered);
    assert!(
        fenced
            .claim(&child_address, InputKind::PeerMedia)
            .await
            .unwrap()
            .is_none()
    );
    let received_read = super::HistoricalMediaReadRequest::fresh_child(
        child_address.clone(),
        reference.clone(),
        0..1,
    )
    .unwrap();
    let super::MediaReadAdmission::Granted(received_grant) = catalog
        .hold_context_media(&lease, &received_read)
        .await
        .unwrap()
    else {
        panic!("accepted peer media must grant an exact read hold");
    };
    assert_eq!(received_grant.blob().incarnation(), ticket.incarnation());
    assert_eq!(received_grant.reference(), &reference);
    assert!(
        inventory_entry(catalog, &ticket)
            .await
            .indexed_unreleased_read
    );
    assert!(matches!(
        catalog
            .hold_context_media(&lease, &received_read)
            .await
            .unwrap(),
        super::MediaReadAdmission::AlreadyHeld
    ));
    catalog.finish_media_read(&received_grant).await.unwrap();
    // Other holds may remain; a peer pin is not removed by finishing a read.
    assert!(inventory_entry(catalog, &ticket).await.indexed_peer_offer);
    let sibling_read = super::HistoricalMediaReadRequest::fresh_child(
        sibling_address.clone(),
        reference.clone(),
        0..1,
    )
    .unwrap();
    assert!(
        catalog
            .hold_context_media(&lease, &sibling_read)
            .await
            .is_err(),
        "accepted grant cannot leak to sibling"
    );
    // Explicit onward handoff proves the child's accepted relation, rather
    // than ambient root visibility. A sibling receives the same incarnation.
    let mut child_dispatch = recipient_cp.clone();
    child_dispatch.revision += 1;
    let child_call = crate::ToolCall {
        id: "peer-onward-fixture".into(),
        name: "agent_messages".into(),
        arguments: serde_json::json!({}),
    };
    child_dispatch.state.in_flight = Some(child_call.clone());
    child_dispatch
        .state
        .pending_tools
        .push_back(child_call.clone());
    child_dispatch.state.tool_revision = "peer-fixture-revision".into();
    let child_op = crate::tools::operation_key(
        &child_dispatch.state,
        &RunContext::new(
            child_address.thread_id.clone(),
            child_address.run_id.clone(),
        ),
        &child_call,
    )
    .unwrap();
    fenced
        .save(
            &child_key,
            Some(recipient_cp.revision),
            child_dispatch.clone(),
        )
        .await
        .unwrap();
    let onward = super::PeerMediaIntent::fixture(
        child_address.clone(),
        child_call,
        child_op,
        reference.clone(),
        sibling_id.clone(),
    );
    let onward_delivery = catalog.offer_peer_media(&lease, &onward).await.unwrap();
    assert_eq!(onward_delivery.envelope.address, sibling_address);
    let onward_claim = fenced
        .claim(&sibling_address, InputKind::PeerMedia)
        .await
        .unwrap()
        .unwrap();
    let MailInput::PeerMedia {
        offer: onward_offer,
    } = &onward_claim.envelope.input
    else {
        panic!("peer expected");
    };
    let sibling_key =
        crate::state::checkpoint_key(&sibling_address.agent, &sibling_address.thread_id);
    let mut sibling_cp = crate::Checkpoint {
        version: 1,
        revision: 1,
        composition: compiled.composition_identity().to_string(),
        state: crate::RunState {
            execution_run_id: Some(sibling_address.run_id.clone()),
            messages: vec![onward_offer.message()],
            ..Default::default()
        },
    };
    sibling_cp.state.hook_progress.synthetic_inputs.push(0);
    sibling_cp
        .state
        .input_progress
        .delivered
        .insert(onward_claim.sequence, onward_claim.digest.clone());
    sibling_cp.state.input_progress.unacknowledged = Some(InputAcknowledgment {
        delivery: onward_claim.clone(),
        rejection: None,
        peer_index: Some(0),
    });
    fenced.save(&sibling_key, None, sibling_cp).await.unwrap();
    fenced.acknowledge(&onward_claim, None).await.unwrap();
    let onward_read = super::HistoricalMediaReadRequest::fresh_child(
        sibling_address.clone(),
        reference.clone(),
        0..1,
    )
    .unwrap();
    let super::MediaReadAdmission::Granted(onward_grant) = catalog
        .hold_context_media(&lease, &onward_read)
        .await
        .unwrap()
    else {
        panic!("explicit onward grant");
    };
    assert_eq!(onward_grant.blob().incarnation(), ticket.incarnation());
    catalog.finish_media_read(&onward_grant).await.unwrap();

    // A completely different producer: original attached child mailbox media.
    // Root has no ambient access; explicit child->root acceptance is required.
    let child_media_id = "child-original-input";
    let child_ticket = MediaStageTicket::fresh_source(
        authority.into(),
        "test-store".into(),
        MailboxMediaOrigin {
            address: child_address.clone(),
            input_id: child_media_id.into(),
            kind: InputKind::Interject,
            attachment_index: 0,
        }
        .into(),
        "image/png".into(),
    )
    .unwrap();
    catalog
        .mutate_media_stage(&child_ticket, MediaStageCommand::Reserve)
        .await
        .unwrap();
    let child_blob = store
        .ingest(
            child_ticket.incarnation(),
            Box::pin(stream::iter([Ok(payload.clone())])),
            None,
        )
        .await
        .unwrap();
    let child_verified = catalog
        .mutate_media_stage(&child_ticket, MediaStageCommand::Verify(child_blob))
        .await
        .unwrap();
    let root_peer_reference = child_verified.reference().unwrap();
    let child_input = MailboxSender::submit(
        catalog,
        crate::mailbox::MailEnvelope {
            address: child_address.clone(),
            input_id: child_media_id.into(),
            input: MailInput::Interject {
                message: PendingInterjection {
                    text: "child original".into(),
                    attachments: vec![InputPart::Media {
                        reference: root_peer_reference.clone(),
                    }],
                },
            },
        },
    )
    .await
    .unwrap();
    let child_claim = fenced
        .claim(&child_address, InputKind::Interject)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(child_claim.sequence, child_input.sequence);
    let mut child_source_cp = child_dispatch.clone();
    child_source_cp.revision += 1;
    child_source_cp.state.in_flight = None;
    child_source_cp.state.pending_tools.clear();
    let child_index = child_source_cp.state.messages.len();
    let child_raw = crate::Message::UserParts {
        content: vec![
            InputPart::Text {
                text: "child original".into(),
            },
            InputPart::Media {
                reference: root_peer_reference.clone(),
            },
        ],
    };
    child_source_cp.state.messages.push(child_raw.clone());
    child_source_cp
        .state
        .input_progress
        .capture
        .insert(child_index, child_raw);
    child_source_cp
        .state
        .hook_progress
        .synthetic_inputs
        .push(child_index);
    child_source_cp
        .state
        .input_progress
        .delivered
        .insert(child_claim.sequence, child_claim.digest.clone());
    child_source_cp.state.input_progress.unacknowledged = Some(InputAcknowledgment {
        delivery: child_claim.clone(),
        rejection: None,
        peer_index: None,
    });
    fenced
        .save(
            &child_key,
            Some(child_dispatch.revision),
            child_source_cp.clone(),
        )
        .await
        .unwrap();
    fenced.acknowledge(&child_claim, None).await.unwrap();
    let child_original_stage = catalog.media_stage(&child_ticket).await.unwrap().unwrap();
    let denied_root = super::HistoricalMediaReadRequest::fresh(
        run.clone(),
        thread.clone(),
        root_peer_reference.clone(),
        0..1,
    )
    .unwrap();
    assert!(
        catalog
            .hold_context_media(&lease, &denied_root)
            .await
            .is_err(),
        "child original is not ambient root media"
    );
    let mut child_send_cp = child_source_cp.clone();
    child_send_cp.revision += 1;
    child_send_cp.state.input_progress.unacknowledged = None;
    let child_send_call = crate::ToolCall {
        id: "child-to-root-fixture".into(),
        name: "agent_messages".into(),
        arguments: serde_json::json!({}),
    };
    child_send_cp.state.in_flight = Some(child_send_call.clone());
    child_send_cp
        .state
        .pending_tools
        .push_back(child_send_call.clone());
    let op = crate::tools::operation_key(
        &child_send_cp.state,
        &RunContext::new(
            child_address.thread_id.clone(),
            child_address.run_id.clone(),
        ),
        &child_send_call,
    )
    .unwrap();
    fenced
        .save(&child_key, Some(child_source_cp.revision), child_send_cp)
        .await
        .unwrap();
    let to_root = super::PeerMediaIntent::fixture(
        child_address.clone(),
        child_send_call,
        op,
        root_peer_reference.clone(),
        run.clone(),
    );
    let root_offer = catalog.offer_peer_media(&lease, &to_root).await.unwrap();
    assert_eq!(root_offer.envelope.address, sender);
    assert!(
        catalog
            .hold_context_media(&lease, &denied_root)
            .await
            .is_err(),
        "unaccepted child offer"
    );
    let root_claim = fenced
        .claim(&sender, InputKind::PeerMedia)
        .await
        .unwrap()
        .unwrap();
    let MailInput::PeerMedia {
        offer: root_peer_offer,
    } = &root_claim.envelope.input
    else {
        panic!("peer expected")
    };
    assert_eq!(
        catalog.media_stage(&ticket).await.unwrap().unwrap(),
        reachable
    );
    let mut restored = before;
    restored.revision = dispatch.revision + 1;
    let root_peer_index = restored.state.messages.len();
    restored.state.messages.push(root_peer_offer.message());
    restored
        .state
        .hook_progress
        .synthetic_inputs
        .push(root_peer_index);
    restored
        .state
        .input_progress
        .delivered
        .insert(root_claim.sequence, root_claim.digest.clone());
    restored.state.input_progress.unacknowledged = Some(InputAcknowledgment {
        delivery: root_claim.clone(),
        rejection: None,
        peer_index: Some(root_peer_index),
    });
    fenced
        .save(lease.key(), Some(dispatch.revision), restored.clone())
        .await
        .unwrap();
    assert!(
        catalog.offer_peer_media(&lease, &offer).await.is_err(),
        "settled dispatch cannot issue or replay"
    );
    fenced.acknowledge(&root_claim, None).await.unwrap();
    let previous = restored.revision;
    restored.revision += 1;
    restored.state.input_progress.unacknowledged = None;
    fenced
        .save(lease.key(), Some(previous), restored)
        .await
        .unwrap();
    let super::MediaReadAdmission::Granted(root_peer_grant) = catalog
        .hold_context_media(&lease, &denied_root)
        .await
        .unwrap()
    else {
        panic!("accepted child original");
    };
    assert_eq!(
        root_peer_grant.blob().incarnation(),
        child_ticket.incarnation()
    );
    assert_eq!(
        catalog.media_stage(&child_ticket).await.unwrap().unwrap(),
        child_original_stage
    );
    catalog.finish_media_read(&root_peer_grant).await.unwrap();
    for target in [&child_id, &sibling_id] {
        catalog
            .end_attached_child(&lease, &run, target, "completed".into(), None)
            .await
            .unwrap();
    }
    let foreign = catalog
        .acquire_lease(
            "unrelated-media-thread".into(),
            "reader-other".into(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    assert!(catalog.hold_job_media(&foreign, &request).await.is_err());
    catalog.release_lease(&foreign).await.unwrap();

    let mut wrong_origin = ticket.job_origin().unwrap().clone();
    wrong_origin.attachment_index = 1;
    let wrong_request =
        super::MediaReadRequest::fresh(wrong_origin, reference.clone(), 4..12).unwrap();
    assert!(
        catalog
            .hold_job_media(&lease, &wrong_request)
            .await
            .is_err()
    );
    let other = catalog
        .media_stage(&wrong_position)
        .await
        .unwrap()
        .unwrap()
        .reference()
        .unwrap();
    assert_eq!(other.sha256(), reference.sha256());
    let wrong_reference =
        super::MediaReadRequest::fresh(ticket.job_origin().unwrap().clone(), other.clone(), 4..12)
            .unwrap();
    assert!(
        catalog
            .hold_job_media(&lease, &wrong_reference)
            .await
            .is_err(),
        "equal bytes are not permission"
    );
    use super::MediaReadAdmission::{AlreadyHeld, Granted};
    let (a, b) = tokio::join!(
        catalog.hold_job_media(&lease, &request),
        catalog.hold_job_media(&lease, &request)
    );
    let grant = match (a.unwrap(), b.unwrap()) {
        (Granted(grant), AlreadyHeld) | (AlreadyHeld, Granted(grant)) => grant,
        other => panic!("one physical reader only: {other:?}"),
    };
    assert_eq!(grant.store_identity(), "test-store");
    assert_eq!(grant.reference(), &reference);
    assert_eq!(grant.blob().incarnation(), ticket.incarnation());
    let bytes = store
        .read_range(grant.blob(), grant.range())
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .concat();
    assert_eq!(bytes, b"evidence");
    assert!(matches!(
        catalog.hold_job_media(&lease, &request).await.unwrap(),
        AlreadyHeld
    ));
    let mut tamper = serde_json::to_value(&request).unwrap();
    tamper["start"] = serde_json::json!(0);
    let changed = serde_json::from_value(tamper).unwrap();
    assert!(
        catalog.hold_job_media(&lease, &changed).await.is_err(),
        "same hold ID cannot change range"
    );

    // Native encoder handoff verifies the complete original independently,
    // resolves only the catalog-issued store, and closes the exact hold
    // on each known outcome. Neither capacity nor cancellation admits a read.
    struct Resolver(Arc<dyn MediaBlobStore>);
    impl super::MediaStoreResolver for Resolver {
        fn resolve(&self, identity: &str) -> Result<Arc<dyn MediaBlobStore>, Error> {
            if identity != "test-store" {
                return Err(conflict("unregistered storage identity"));
            }
            Ok(self.0.clone())
        }
    }
    let resolve = Resolver(Arc::new(store.clone()));
    let cancel = tokio_util::sync::CancellationToken::new();
    let full = || {
        super::MediaReadRequest::fresh(
            ticket.job_origin().unwrap().clone(),
            reference.clone(),
            0..reference.byte_len(),
        )
        .unwrap()
    };
    let materialization = full();
    assert!(
        super::read_original_job_bytes(
            catalog,
            &resolve,
            &lease,
            &materialization,
            Some(1),
            &cancel
        )
        .await
        .is_err()
    );
    assert_eq!(
        super::read_original_job_bytes(catalog, &resolve, &lease, &materialization, None, &cancel)
            .await
            .unwrap(),
        payload.as_slice()
    );
    assert!(
        catalog
            .hold_job_media(&lease, &materialization)
            .await
            .is_err()
    );
    let cancelled = full();
    let stopped = tokio_util::sync::CancellationToken::new();
    stopped.cancel();
    assert!(matches!(
        super::read_original_job_bytes(catalog, &resolve, &lease, &cancelled, None, &stopped).await,
        Err(Error::Cancelled)
    ));
    assert_eq!(
        super::read_original_job_bytes(catalog, &resolve, &lease, &cancelled, None, &cancel)
            .await
            .unwrap(),
        payload.as_slice()
    );

    struct IncorrectBytes;
    #[async_trait]
    impl MediaBlobStore for IncorrectBytes {
        async fn ingest(
            &self,
            _: &MediaIncarnation,
            _: super::MediaByteStream,
            _: Option<u64>,
        ) -> Result<MediaBlob, Error> {
            Err(conflict("unsupported test ingest"))
        }
        async fn read_range(
            &self,
            blob: &MediaBlob,
            _: std::ops::Range<u64>,
        ) -> Result<super::MediaByteStream, Error> {
            Ok(Box::pin(stream::iter([Ok(vec![
                0;
                blob.byte_len() as usize
            ])])))
        }
        async fn delete_incarnation(&self, _: &MediaIncarnation) -> Result<(), Error> {
            Err(conflict("unsupported test delete"))
        }
    }
    let corrupt = full();
    assert!(
        super::read_original_job_bytes(
            catalog,
            &Resolver(Arc::new(IncorrectBytes)),
            &lease,
            &corrupt,
            None,
            &cancel
        )
        .await
        .is_err()
    );
    assert!(catalog.hold_job_media(&lease, &corrupt).await.is_err());

    #[derive(Default)]
    struct RangeSink {
        bytes: Vec<u8>,
        chunks: usize,
        cancel_after_chunk: Option<tokio_util::sync::CancellationToken>,
    }
    #[async_trait]
    impl super::MediaRangeSink for RangeSink {
        async fn write_chunk(&mut self, chunk: &[u8]) -> Result<(), Error> {
            self.chunks += 1;
            self.bytes.extend_from_slice(chunk);
            if let Some(cancel) = &self.cancel_after_chunk {
                cancel.cancel();
            }
            Ok(())
        }
    }
    let range = (stride - 7)..(stride + 11);
    let partial = || {
        super::MediaReadRequest::fresh(
            ticket.job_origin().unwrap().clone(),
            reference.clone(),
            range.start as u64..range.end as u64,
        )
        .unwrap()
    };
    let request_range = partial();
    let mut sink = RangeSink::default();
    let observation = super::read_original_job_range_to(
        catalog,
        &resolve,
        &lease,
        &request_range,
        &mut sink,
        &cancel,
    )
    .await
    .unwrap();
    let expected = payload.get(range.clone()).unwrap();
    assert_eq!(&sink.bytes, expected);
    assert_eq!(sink.chunks, 2);
    assert_eq!(observation.bytes_read, expected.len() as u64);
    use sha2::Digest;
    assert_eq!(
        observation.sha256,
        format!("{:x}", sha2::Sha256::digest(expected))
    );
    assert!(
        catalog
            .hold_job_media(&lease, &request_range)
            .await
            .is_err()
    );

    // A backend can fragment a physical chunk arbitrarily. The consumer
    // still verifies whole chunks, never reading the unrelated third chunk.
    struct FragmentedRange(Vec<u8>);
    #[async_trait]
    impl MediaBlobStore for FragmentedRange {
        async fn ingest(
            &self,
            _: &MediaIncarnation,
            _: super::MediaByteStream,
            _: Option<u64>,
        ) -> Result<MediaBlob, Error> {
            Err(conflict("unsupported test ingest"))
        }
        async fn read_range(
            &self,
            blob: &MediaBlob,
            requested: std::ops::Range<u64>,
        ) -> Result<super::MediaByteStream, Error> {
            assert_eq!(requested, 0..2 * crate::media::MEDIA_INTEGRITY_CHUNK as u64);
            assert!(requested.end < blob.byte_len());
            let chunks = self
                .0
                .get(requested.start as usize..requested.end as usize)
                .unwrap()
                .chunks(65_521)
                .map(|bytes| Ok(bytes.to_vec()))
                .collect::<Vec<_>>();
            Ok(Box::pin(stream::iter(chunks)))
        }
        async fn delete_incarnation(&self, _: &MediaIncarnation) -> Result<(), Error> {
            Err(conflict("unsupported test delete"))
        }
    }
    let fragmented = partial();
    let fragmented_resolver = Resolver(Arc::new(FragmentedRange(payload.clone())));
    let mut sink = RangeSink::default();
    assert_eq!(
        super::read_original_job_range_to(
            catalog,
            &fragmented_resolver,
            &lease,
            &fragmented,
            &mut sink,
            &cancel,
        )
        .await
        .unwrap(),
        observation
    );
    assert_eq!(sink.bytes, expected);
    assert_eq!(sink.chunks, 2);

    let wrong_range = super::MediaReadRequest::fresh(
        ticket.job_origin().unwrap().clone(),
        reference.clone(),
        0..reference.byte_len().saturating_add(1),
    );
    assert!(wrong_range.is_err());

    // Cancellation at a completed chunk boundary releases this exact read,
    // while a hard-aborted in-flight backend future stays pinned.
    let interrupted = partial();
    let stop_range = tokio_util::sync::CancellationToken::new();
    let mut sink = RangeSink {
        cancel_after_chunk: Some(stop_range.clone()),
        ..Default::default()
    };
    assert!(matches!(
        super::read_original_job_range_to(
            catalog,
            &resolve,
            &lease,
            &interrupted,
            &mut sink,
            &stop_range,
        )
        .await,
        Err(Error::Cancelled)
    ));
    assert_eq!(sink.chunks, 1);
    assert!(catalog.hold_job_media(&lease, &interrupted).await.is_err());

    struct InvalidRange(usize);
    #[async_trait]
    impl MediaBlobStore for InvalidRange {
        async fn ingest(
            &self,
            _: &MediaIncarnation,
            _: super::MediaByteStream,
            _: Option<u64>,
        ) -> Result<MediaBlob, Error> {
            Err(conflict("unsupported test ingest"))
        }
        async fn read_range(
            &self,
            _: &MediaBlob,
            _: std::ops::Range<u64>,
        ) -> Result<super::MediaByteStream, Error> {
            Ok(Box::pin(stream::iter([Ok(vec![0; self.0])])))
        }
        async fn delete_incarnation(&self, _: &MediaIncarnation) -> Result<(), Error> {
            Err(conflict("unsupported test delete"))
        }
    }
    for invalid_len in [0, 2 * stride - 1, 2 * stride, 2 * stride + 1] {
        let invalid_request = partial();
        let resolver = Resolver(Arc::new(InvalidRange(invalid_len)));
        let mut sink = RangeSink::default();
        assert!(
            super::read_original_job_range_to(
                catalog,
                &resolver,
                &lease,
                &invalid_request,
                &mut sink,
                &cancel,
            )
            .await
            .is_err()
        );
        assert!(
            sink.bytes.is_empty(),
            "invalid physical bytes must not become evidence"
        );
        assert!(
            catalog
                .hold_job_media(&lease, &invalid_request)
                .await
                .is_err()
        );
    }

    struct PendingRange(Arc<tokio::sync::Notify>);
    #[async_trait]
    impl MediaBlobStore for PendingRange {
        async fn ingest(
            &self,
            _: &MediaIncarnation,
            _: super::MediaByteStream,
            _: Option<u64>,
        ) -> Result<MediaBlob, Error> {
            Err(conflict("unsupported test ingest"))
        }
        async fn read_range(
            &self,
            _: &MediaBlob,
            _: std::ops::Range<u64>,
        ) -> Result<super::MediaByteStream, Error> {
            let started = self.0.clone();
            Ok(Box::pin(stream::once(async move {
                started.notify_one();
                std::future::pending::<Result<Vec<u8>, Error>>().await
            })))
        }
        async fn delete_incarnation(&self, _: &MediaIncarnation) -> Result<(), Error> {
            Err(conflict("unsupported test delete"))
        }
    }
    let pending = partial();
    let started = Arc::new(tokio::sync::Notify::new());
    let resolver = Resolver(Arc::new(PendingRange(started.clone())));
    let mut sink = RangeSink::default();
    let mut reading = Box::pin(super::read_original_job_range_to(
        catalog, &resolver, &lease, &pending, &mut sink, &cancel,
    ));
    tokio::select! {
        () = started.notified() => {},
        done = &mut reading => panic!("in-flight read unexpectedly completed: {done:?}"),
    }
    drop(reading);
    assert!(sink.bytes.is_empty());
    assert!(matches!(
        catalog.hold_job_media(&lease, &pending).await.unwrap(),
        AlreadyHeld
    ));

    // Lease release/staleness cannot retire the original reader. The new
    // owner cannot reuse its hold, and retiring the old reader cannot affect
    // a concurrently acquired hold for the new worker.
    catalog.release_lease(&lease).await.unwrap();
    assert!(catalog.hold_job_media(&lease, &request).await.is_err());
    let replacement = catalog
        .acquire_lease(
            accepted.submission.thread_key(),
            "reader-two".into(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    assert!(
        catalog
            .hold_job_media(&replacement, &request)
            .await
            .is_err()
    );
    let fresh = super::MediaReadRequest::fresh(
        ticket.job_origin().unwrap().clone(),
        reference.clone(),
        0..3,
    )
    .unwrap();
    let Granted(second) = catalog.hold_job_media(&replacement, &fresh).await.unwrap() else {
        panic!("new reader")
    };
    catalog.finish_media_read(&grant).await.unwrap();
    catalog.finish_media_read(&grant).await.unwrap();
    assert!(matches!(
        catalog.hold_job_media(&replacement, &fresh).await.unwrap(),
        AlreadyHeld
    ));
    catalog.finish_media_read(&second).await.unwrap();
    assert!(
        catalog.hold_job_media(&replacement, &fresh).await.is_err(),
        "released hold never revives"
    );
    // Historical reads must independently prove a later, acknowledged
    // Running reader and an exact earlier Closed source in the same thread.
    let same_job = super::HistoricalMediaReadRequest::fresh(
        run.clone(),
        thread.clone(),
        reference.clone(),
        0..3,
    )
    .unwrap();
    assert!(
        catalog
            .hold_historical_job_media(&replacement, &same_job)
            .await
            .is_err()
    );

    let fenced = catalog.fenced_state(&replacement).unwrap();
    let mut closed = fenced.load(replacement.key()).await.unwrap().unwrap();
    let original_rev = closed.revision;
    closed.revision += 1;
    closed.state.complete = true;
    closed.state.messages.push(crate::Message::UserParts {
        content: vec![InputPart::Media {
            reference: reference.clone(),
        }],
    });
    fenced
        .save(replacement.key(), Some(original_rev), closed.clone())
        .await
        .unwrap();
    let mut original_record = catalog.execution_record(&run).await.unwrap().unwrap();
    original_record.status = "completed".into();
    original_record.outcome = Some(crate::RunOutcome::Completed {
        output: "closed original".into(),
        state: closed.state.clone(),
    });
    catalog
        .finish_execution(&replacement, original_record)
        .await
        .unwrap();
    assert_eq!(
        catalog.execution_job(&run).await.unwrap().unwrap().status,
        crate::runtime_contract::JobStatus::Closed
    );
    catalog.release_lease(&replacement).await.unwrap();

    let later = format!("media-later-{}", MediaIncarnation::new().as_str());
    let next = catalog
        .enqueue_program_job(submit(&later, vec![]))
        .await
        .unwrap();
    let reader = catalog
        .acquire_lease(
            next.submission.thread_key(),
            "history-reader".into(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    let historic = super::HistoricalMediaReadRequest::fresh(
        later.clone(),
        thread.clone(),
        reference.clone(),
        0..reference.byte_len(),
    )
    .unwrap();
    assert!(
        catalog
            .hold_historical_job_media(&reader, &historic)
            .await
            .is_err(),
        "queued reader"
    );
    let claimed = catalog
        .claim_queued_job(&reader, &later, &next.digest, true)
        .await
        .unwrap()
        .unwrap();
    catalog
        .begin_execution(
            &reader,
            crate::history::ExecutionRecord {
                submission: Some(next.digest.clone()),
                run_id: later.clone(),
                thread_id: thread.clone(),
                snapshot: next.submission.snapshot.clone(),
                composition: compiled.composition_identity().to_string(),
                status: "running".into(),
                outcome: None,
                error: None,
                model_failure: None,
            },
            false,
        )
        .await
        .unwrap();
    closed.state.complete = false;
    closed.state.execution_run_id = Some(later.clone());
    closed.state.input_progress.initial = Some(claimed.saved.proof().unwrap());
    let previous_rev = closed.revision;
    closed.revision += 1;
    catalog
        .fenced_state(&reader)
        .unwrap()
        .save(reader.key(), Some(previous_rev), closed)
        .await
        .unwrap();
    catalog
        .acknowledge_initial_job_input(&reader, &claimed.saved)
        .await
        .unwrap();
    let inherited_peer = super::HistoricalMediaReadRequest::fresh(
        later.clone(),
        thread.clone(),
        root_peer_reference.clone(),
        0..1,
    )
    .unwrap();
    let super::MediaReadAdmission::Granted(historic_peer_grant) = catalog
        .hold_context_media(&reader, &inherited_peer)
        .await
        .unwrap()
    else {
        panic!("later root turn inherited accepted child original");
    };
    assert_eq!(
        historic_peer_grant.blob().incarnation(),
        child_ticket.incarnation()
    );
    catalog
        .finish_media_read(&historic_peer_grant)
        .await
        .unwrap();
    assert!(
        catalog.hold_job_media(&reader, &fresh).await.is_err(),
        "old original-job receipt is not current"
    );
    assert!(
        catalog
            .hold_historical_job_media(&replacement, &historic)
            .await
            .is_err(),
        "stale lease"
    );
    let different_thread = super::HistoricalMediaReadRequest::fresh(
        later.clone(),
        "foreign-thread".into(),
        reference.clone(),
        0..3,
    )
    .unwrap();
    assert!(
        catalog
            .hold_historical_job_media(&reader, &different_thread)
            .await
            .is_err()
    );
    let wrong_digest_equal =
        super::HistoricalMediaReadRequest::fresh(later.clone(), thread.clone(), other, 0..3)
            .unwrap();
    assert!(
        catalog
            .hold_historical_job_media(&reader, &wrong_digest_equal)
            .await
            .is_err(),
        "same digest, uncommitted source"
    );
    let (one, two) = tokio::join!(
        catalog.hold_historical_job_media(&reader, &historic),
        catalog.hold_historical_job_media(&reader, &historic)
    );
    let held = match (one.unwrap(), two.unwrap()) {
        (Granted(held), AlreadyHeld) | (AlreadyHeld, Granted(held)) => held,
        unexpected => panic!("historical one-time hold: {unexpected:?}"),
    };
    assert_eq!(held.blob().incarnation(), ticket.incarnation());
    let mut altered = serde_json::to_value(&historic).unwrap();
    altered["start"] = serde_json::json!(1);
    assert!(
        catalog
            .hold_historical_job_media(&reader, &serde_json::from_value(altered).unwrap())
            .await
            .is_err()
    );
    catalog.finish_media_read(&held).await.unwrap();
    catalog.finish_media_read(&held).await.unwrap();
    assert!(
        catalog
            .hold_historical_job_media(&reader, &historic)
            .await
            .is_err()
    );
    let second = super::HistoricalMediaReadRequest::fresh(
        later.clone(),
        thread.clone(),
        reference.clone(),
        0..reference.byte_len(),
    )
    .unwrap();
    assert_eq!(
        super::read_historical_job_bytes(catalog, &resolve, &reader, &second, None, &cancel)
            .await
            .unwrap(),
        payload.as_slice()
    );
    assert!(
        catalog
            .hold_historical_job_media(&reader, &second)
            .await
            .is_err()
    );
    let part = super::HistoricalMediaReadRequest::fresh(
        later,
        thread,
        reference.clone(),
        range.start as u64..range.end as u64,
    )
    .unwrap();
    let mut sink = RangeSink::default();
    let observation =
        super::read_context_media_range_to(catalog, &resolve, &reader, &part, &mut sink, &cancel)
            .await
            .unwrap();
    assert_eq!(sink.bytes, expected);
    assert_eq!(observation.bytes_read, expected.len() as u64);
    assert!(catalog.hold_context_media(&reader, &part).await.is_err());
    catalog.release_lease(&reader).await.unwrap();
    ticket
}

#[cfg(test)]
mod source_origin_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn original_job_ticket_preserves_legacy_wire_and_digest() {
        let original = JobMediaOrigin {
            run_id: "old-run".into(),
            thread_id: "old-thread".into(),
            attachment_index: 2,
        };
        let ticket = MediaStageTicket::fresh(
            "authority".into(),
            "store".into(),
            original.clone(),
            "image/png".into(),
        )
        .unwrap();
        let wire = serde_json::to_value(&ticket).unwrap();
        assert_eq!(wire["origin"], serde_json::to_value(original).unwrap());
        let legacy = json!({
            "authority":ticket.authority,
            "store":ticket.store,
            "incarnation":ticket.incarnation,
            "writer":ticket.writer,
            "reference_id":ticket.reference_id,
            "origin":{"run_id":"old-run","thread_id":"old-thread","attachment_index":2},
            "declared_mime":"image/png"
        });
        assert_eq!(wire, legacy);
        assert_eq!(
            crate::system::content_digest(&ticket).unwrap(),
            crate::system::content_digest(&legacy).unwrap()
        );
        assert_eq!(
            serde_json::from_value::<MediaStageTicket>(legacy).unwrap(),
            ticket
        );
    }

    #[test]
    fn mailbox_source_is_disjoint_and_invalid_mixed_shapes_fail_closed() {
        use crate::mailbox::{InputAddress, InputKind};
        let origin = MailboxMediaOrigin {
            address: InputAddress {
                root_run_id: "root".into(),
                run_id: "root".into(),
                thread_id: "thread".into(),
                agent: "main".into(),
            },
            input_id: "input".into(),
            kind: InputKind::Interject,
            attachment_index: 0,
        };
        let source = MediaSourceOrigin::Mailbox(origin.clone());
        let mut wire = serde_json::to_value(&source).unwrap();
        assert_eq!(
            serde_json::from_value::<MediaSourceOrigin>(wire.clone()).unwrap(),
            source
        );
        assert!(source.job().is_err());
        wire["run_id"] = json!("forged");
        assert!(serde_json::from_value::<MediaSourceOrigin>(wire).is_err());
        let mut origin = origin;
        origin.kind = InputKind::Tool;
        assert!(
            MediaStageTicket::fresh_source(
                "authority".into(),
                "store".into(),
                origin.into(),
                "image/png".into()
            )
            .is_err()
        );
    }
}
