//! Durable pre-publication protocol. Only trusted Host/SDK code owns these
//! tickets. A stage is not a source reference, model-visible object, or
//! authority to physically delete storage; that requires separate reachability
//! and writer/read fences in the owning Runtime transaction.
use super::{MediaBlob, MediaIncarnation, MediaInventoryPage, MediaInventoryRequest};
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
    pub fn view(&self) -> Option<&MediaViewProvenance> {
        self.view.as_deref()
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

/// Read-only proposal from one consistent native cut. It is deliberately
/// not accepted by the physical deletion or metadata confirmation port.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaReclamationProposal {
    pub ticket: MediaStageTicket,
    pub blob: MediaBlob,
    pub authority_version: u32,
    pub expected_stage_digest: String,
    pub reason: MediaReclamationReason,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaReclamationReason {
    ClosedNeverPublishedWithNoNativePin,
}

/// Exact immutable identity of one native reclamation decision. Access to
/// its bytes is not a read grant; a serialized record alone is not a permit.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaReclamationPermit {
    ticket: MediaStageTicket,
    blob: MediaBlob,
    intent_digest: String,
}

impl MediaReclamationPermit {
    pub fn ticket(&self) -> &MediaStageTicket {
        &self.ticket
    }
    pub fn blob(&self) -> &MediaBlob {
        &self.blob
    }
    pub fn intent_digest(&self) -> &str {
        &self.intent_digest
    }

    fn new(ticket: &MediaStageTicket, blob: &MediaBlob) -> Result<Self, Error> {
        ticket.validate()?;
        blob.validate()?;
        if blob.incarnation() != ticket.incarnation() {
            return Err(conflict("reclamation incarnation mismatch"));
        }
        Ok(Self {
            ticket: ticket.clone(),
            blob: blob.clone(),
            intent_digest: crate::system::content_digest(&("media-reclamation-v1", ticket, blob))?,
        })
    }

    fn validate_for(&self, ticket: &MediaStageTicket, blob: &MediaBlob) -> Result<(), Error> {
        if self != &Self::new(ticket, blob)? {
            return Err(conflict("reclamation permit identity changed"));
        }
        Ok(())
    }
}

/// Tombstone is durable before the physical operation; confirmed only
/// after exact adapter completion. Missing completion is never success.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaReclamationRecord {
    permit: MediaReclamationPermit,
    confirmed: bool,
}
impl MediaReclamationRecord {
    pub fn permit(&self) -> &MediaReclamationPermit {
        &self.permit
    }
    pub fn confirmed(&self) -> bool {
        self.confirmed
    }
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reclamation: Option<MediaReclamationRecord>,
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

    pub fn reclamation(&self) -> Option<&MediaReclamationRecord> {
        self.reclamation.as_ref()
    }

    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    fn closed_abandoned_blob(&self) -> Result<&MediaBlob, Error> {
        match &self.state {
            MediaStageState::Abandoned {
                verified: Some(blob),
            } if self.writer_closed()
                && self.mailbox_acceptance.is_none()
                && self.tool_acceptance.is_none() =>
            {
                Ok(blob)
            }
            _ => Err(conflict(
                "reclamation requires closed never-published verified bytes",
            )),
        }
    }

    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn reclamation_proposal(
        &self,
        authority_version: u32,
    ) -> Result<MediaReclamationProposal, Error> {
        self.validate_for(&self.ticket)?;
        if self.reclamation.is_some() {
            return Err(conflict("media incarnation already has reclamation record"));
        }
        Ok(MediaReclamationProposal {
            ticket: self.ticket.clone(),
            blob: self.closed_abandoned_blob()?.clone(),
            authority_version,
            expected_stage_digest: crate::system::content_digest(self)?,
            reason: MediaReclamationReason::ClosedNeverPublishedWithNoNativePin,
        })
    }

    /// Native authority invokes only inside the fenced positive root cut.
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn prepare_reclamation(mut self) -> Result<Self, Error> {
        self.validate_for(&self.ticket)?;
        let permit = MediaReclamationPermit::new(&self.ticket, self.closed_abandoned_blob()?)?;
        if self.reclamation.is_none() {
            self.reclamation = Some(MediaReclamationRecord {
                permit,
                confirmed: false,
            });
        }
        self.validate_for(&self.ticket)?;
        Ok(self)
    }

    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn confirm_reclamation(
        mut self,
        permit: &MediaReclamationPermit,
    ) -> Result<Self, Error> {
        self.validate_for(&self.ticket)?;
        let record = self
            .reclamation
            .as_mut()
            .ok_or_else(|| conflict("reclamation was not admitted"))?;
        if record.permit() != permit {
            return Err(conflict("reclamation acknowledgement identity changed"));
        }
        record.confirmed = true;
        self.validate_for(&self.ticket)?;
        Ok(self)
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
        if let Some(record) = &self.reclamation {
            let MediaStageState::Abandoned {
                verified: Some(blob),
            } = &self.state
            else {
                return Err(conflict("reclamation record attached to live source"));
            };
            if !self.writer_closed()
                || self.mailbox_acceptance.is_some()
                || self.tool_acceptance.is_some()
            {
                return Err(conflict("reclamation without physical closure"));
            }
            record.permit.validate_for(ticket, blob)?;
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
                    reclamation: None,
                }),
                _ => Err(conflict("original reservation missing")),
            };
        };
        current.validate_for(ticket)?;
        if current.reclamation.is_some() && !matches!(&self, Self::Reserve | Self::Abandon) {
            return Err(conflict(
                "media incarnation has a nonrevivable reclamation tombstone",
            ));
        }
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

/// Explicit trusted operator operation, never invoked by normal model
/// execution. Resolve the exact store and require its native deletion
/// capability before admitting a durable tombstone. Lost acknowledgements
/// retry only the same non-reused incarnation.
pub async fn reclaim_abandoned_media(
    catalog: &dyn MediaStageCatalog,
    stores: &dyn super::MediaStoreResolver,
    ticket: &MediaStageTicket,
) -> Result<MediaReclamationRecord, Error> {
    let backend = stores.resolve(ticket.store())?;
    if !backend.supports_reclamation() {
        return Err(conflict(
            "media store has no explicit reclamation capability",
        ));
    }
    let record = catalog.prepare_media_reclamation(ticket).await?;
    if record.permit().ticket() != ticket {
        return Err(conflict("native reclamation target changed"));
    }
    // A persisted confirmation certifies a previous successful adapter
    // operation, not a fresh observation of absence after storage recovery.
    // In particular, Windows namespace removal has no directory-fsync
    // equivalent in this adapter. Explicit retries must reassert deletion
    // against the exact non-reused incarnation even after confirmation.
    backend
        .delete_incarnation(record.permit().ticket().incarnation())
        .await?;
    if record.confirmed() {
        return Ok(record);
    }
    catalog.confirm_media_reclamation(record.permit()).await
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
    /// Read-only full native cut for dry-run diagnostics. A new admission
    /// must independently recheck all roots and the exact incarnation.
    async fn inspect_media_reclamation(
        &self,
        _ticket: &MediaStageTicket,
    ) -> Result<MediaReclamationProposal, Error> {
        Err(conflict(
            "native media reclamation inspection is unavailable",
        ))
    }
    /// Explicit trusted maintenance operation. Native implementations
    /// establish a fresh root cut and persist the nonrevivable tombstone
    /// before returning its record. No model or background loop calls this.
    async fn prepare_media_reclamation(
        &self,
        _ticket: &MediaStageTicket,
    ) -> Result<MediaReclamationRecord, Error> {
        Err(conflict("native media reclamation is unavailable"))
    }

    /// Called only after positive exact-incarnation physical completion.
    async fn confirm_media_reclamation(
        &self,
        _permit: &MediaReclamationPermit,
    ) -> Result<MediaReclamationRecord, Error> {
        Err(conflict("native media reclamation is unavailable"))
    }

    /// One read-only native logical-root inspection. Absence from this
    /// diagnostic is never a reclamation permit.
    async fn checkpoint_media_evidence(
        &self,
        _key: &str,
    ) -> Result<Option<super::CheckpointMediaEvidence>, Error> {
        Err(conflict("native checkpoint media evidence is unavailable"))
    }
    /// Positive observations across logical history and retained physical
    /// chunks for one native reference. Not a reclaimability certificate.
    async fn audit_media_history(
        &self,
        _reference_id: &str,
    ) -> Result<super::MediaHistoryAudit, Error> {
        Err(conflict("native media history audit is unavailable"))
    }
    /// Native operator/SDK diagnostics only; never exposed as a model tool.
    async fn media_inventory(
        &self,
        request: MediaInventoryRequest,
    ) -> Result<MediaInventoryPage, Error> {
        request.validate()?;
        Err(conflict("native media inventory is unavailable"))
    }
}

#[cfg(test)]
mod tests;
#[cfg(all(test, any(feature = "sqlite", feature = "network-storage")))]
pub(crate) use tests::{
    catalog_contract, checkpoint_evidence_contract, publication_contract, reclamation_contract,
};
