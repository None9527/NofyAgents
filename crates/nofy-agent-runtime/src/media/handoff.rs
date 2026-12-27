//! Typed peer transfer proposal. Deserializing this object or possessing an
//! original descriptor does not authorize a read or native mailbox submission.
//! The native offer and acceptance transactions supply those separate facts.
use super::MediaReference;
use crate::{Error, ToolCall, mailbox::InputAddress};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerMediaOffer {
    sender: InputAddress,
    call: ToolCall,
    operation_id: String,
    revision: String,
    fingerprint: String,
    reference: MediaReference,
    note: String,
}

impl PeerMediaOffer {
    pub fn sender(&self) -> &InputAddress {
        &self.sender
    }
    pub fn reference(&self) -> &MediaReference {
        &self.reference
    }
    /// One logical handoff per admitted dispatch. A changed recipient,
    /// reference or note retains the ID and must conflict with the original
    /// payload, not silently become another delivery.
    pub fn input_id(&self) -> Result<String, Error> {
        Ok(format!(
            "peer-media:{}",
            crate::system::content_digest(&(&self.sender, &self.operation_id))?
        ))
    }
    pub(crate) fn validate_for(
        &self,
        recipient: &InputAddress,
        input_id: &str,
    ) -> Result<(), Error> {
        self.sender.key()?;
        recipient.key()?;
        self.reference.validate()?;
        nofy_tool::protocol::ToolId::new(&self.call.name)
            .map_err(|err| Error::Composition(err.to_string()))?;
        if self.sender.root_run_id != recipient.root_run_id
            || self.sender.run_id == recipient.run_id
            || recipient.run_id == "*"
            || [&self.call.id, &self.operation_id, &self.revision]
                .into_iter()
                .any(|value| value.trim().is_empty())
            || !super::canonical_digest(&self.fingerprint)
            || self.note.len() > 65536
            || self.input_id()? != input_id
        {
            return Err(Error::Composition(
                "peer media offer identity or scope differs".into(),
            ));
        }
        Ok(())
    }
}
/// Unserializable dispatch-scoped authorization request. Only the trusted
/// tool binding can mint it; the native store independently checks the live
/// sender checkpoint before issuing an offer.
#[derive(Clone)]
pub struct PeerMediaIntent {
    pub(crate) offer: PeerMediaOffer,
    pub(crate) recipient_run_id: String,
}
impl PeerMediaIntent {
    pub(super) fn from_scope(
        scope: &super::ToolMediaScope,
        recipient_run_id: String,
        reference: MediaReference,
        note: String,
    ) -> Result<Self, Error> {
        scope.reader.validate(&reference)?;
        if recipient_run_id.trim().is_empty()
            || recipient_run_id == "*"
            || recipient_run_id == scope.address.run_id
        {
            return Err(Error::Composition(
                "peer media requires an exact distinct recipient".into(),
            ));
        }
        Ok(Self {
            offer: PeerMediaOffer {
                sender: scope.address.clone(),
                call: scope.call.clone(),
                operation_id: scope.operation_id.clone(),
                revision: scope.revision.clone(),
                fingerprint: scope.fingerprint.clone(),
                reference,
                note,
            },
            recipient_run_id,
        })
    }

    #[cfg(test)]
    pub(crate) fn fixture(
        sender: InputAddress,
        call: ToolCall,
        operation_id: String,
        reference: MediaReference,
        recipient_run_id: String,
    ) -> Self {
        Self {
            offer: PeerMediaOffer {
                sender,
                call,
                operation_id,
                revision: "peer-fixture-revision".into(),
                fingerprint: "a".repeat(64),
                reference,
                note: "untrusted fixture note".into(),
            },
            recipient_run_id,
        }
    }

    pub(crate) fn envelope(
        &self,
        recipient: InputAddress,
    ) -> Result<crate::mailbox::MailEnvelope, Error> {
        if recipient.run_id != self.recipient_run_id {
            return Err(Error::Checkpoint("resolved peer recipient changed".into()));
        }
        let envelope = crate::mailbox::MailEnvelope {
            address: recipient,
            input_id: self.offer.input_id()?,
            input: crate::mailbox::MailInput::PeerMedia {
                offer: self.offer.clone(),
            },
        };
        envelope.validate()?;
        Ok(envelope)
    }
    pub(crate) fn verify_sender(
        &self,
        cp: &crate::Checkpoint,
        composition: &str,
    ) -> Result<(), Error> {
        let sender = self.offer.sender();
        let mut context = crate::RunContext::new(sender.thread_id.clone(), sender.run_id.clone());
        context.capabilities.insert(crate::events::RunLineage {
            root_run_id: sender.root_run_id.clone(),
            parent_run_id: None,
            node_id: None,
        });
        if cp.version != 1
            || cp.revision == 0
            || cp.composition != composition
            || cp.state.execution_run_id.as_deref() != Some(sender.run_id.as_str())
            || cp.state.in_flight.as_ref() != Some(&self.offer.call)
            || cp.state.pending_tools.front() != Some(&self.offer.call)
            || cp.state.tool_revision != self.offer.revision
            || crate::tools::operation_key(&cp.state, &context, &self.offer.call)?
                != self.offer.operation_id
        {
            return Err(Error::Checkpoint(
                "peer media sender dispatch is not current".into(),
            ));
        }
        let retained = crate::context_policy::select_retained_media(
            &cp.state,
            Some(self.offer.reference.id()),
            None,
        )
        .map_err(|_| Error::Checkpoint("peer media source not retained by sender".into()))?;
        if retained != self.offer.reference {
            return Err(Error::Checkpoint(
                "peer media retained reference differs".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PeerMediaRecord {
    pub offer_id: String,
    pub sequence: u64,
    pub delivery_digest: String,
    pub recipient: InputAddress,
    pub reference_id: String,
    pub source_incarnation: super::MediaIncarnation,
    pub source_digest: String,
    pub sender_composition: String,
    pub sender_revision: u64,
    pub sender_checkpoint_digest: String,
}
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
impl PeerMediaRecord {
    pub(crate) fn new(
        delivery: &crate::mailbox::MailDelivery,
        stage: &super::MediaStage,
        cp: &crate::Checkpoint,
        grant: &super::MediaReadGrant,
    ) -> Result<Self, Error> {
        delivery.validate()?;
        let crate::mailbox::MailInput::PeerMedia { offer } = &delivery.envelope.input else {
            return Err(Error::Checkpoint("not a peer media delivery".into()));
        };
        if delivery.status != crate::mailbox::InputStatus::Pending
            || grant.reference() != offer.reference()
            || stage.reference()? != *offer.reference()
            || grant.blob().incarnation() != stage.ticket().incarnation()
            || !matches!(stage.state(), super::MediaStageState::Reachable { .. })
        {
            return Err(Error::Checkpoint(
                "peer media source grant or offer changed".into(),
            ));
        }
        let record = Self {
            offer_id: delivery.envelope.input_id.clone(),
            sequence: delivery.sequence,
            delivery_digest: delivery.digest.clone(),
            recipient: delivery.envelope.address.clone(),
            reference_id: offer.reference().id().into(),
            source_incarnation: stage.ticket().incarnation().clone(),
            source_digest: crate::system::content_digest(stage)?,
            sender_composition: cp.composition.clone(),
            sender_revision: cp.revision,
            sender_checkpoint_digest: crate::system::content_digest(cp)?,
        };
        record.validate()?;
        Ok(record)
    }
    pub(crate) fn validate(&self) -> Result<(), Error> {
        self.recipient.key()?;
        self.source_incarnation.validate()?;
        if self.sequence == 0
            || self.sender_revision == 0
            || self.sender_composition.trim().is_empty()
            || !self
                .offer_id
                .strip_prefix("peer-media:")
                .is_some_and(super::canonical_digest)
            || !super::canonical_digest(&self.delivery_digest)
            || !super::canonical_digest(&self.source_digest)
            || !super::canonical_digest(&self.sender_checkpoint_digest)
            || super::MediaIncarnation::parse(self.reference_id.clone()).is_err()
        {
            return Err(Error::Checkpoint(
                "invalid native peer media receipt".into(),
            ));
        }
        Ok(())
    }
    pub(crate) fn recipient_hash(&self) -> Result<String, Error> {
        crate::system::content_digest(&self.recipient)
    }
    pub(crate) fn verify_delivery(
        &self,
        delivery: &crate::mailbox::MailDelivery,
    ) -> Result<(), Error> {
        self.validate()?;
        delivery.validate()?;
        let crate::mailbox::MailInput::PeerMedia { offer } = &delivery.envelope.input else {
            return Err(Error::Checkpoint("not a peer media delivery".into()));
        };
        if self.offer_id != delivery.envelope.input_id
            || self.sequence != delivery.sequence
            || self.delivery_digest != delivery.digest
            || self.recipient != delivery.envelope.address
            || self.reference_id != offer.reference().id()
        {
            return Err(Error::Checkpoint(
                "peer media receipt differs from delivery".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mailbox::{MailEnvelope, MailInput};
    use serde_json::json;

    fn address(run_id: &str) -> InputAddress {
        InputAddress {
            root_run_id: "root".into(),
            run_id: run_id.into(),
            thread_id: format!("thread-{run_id}"),
            agent: "agent".into(),
        }
    }
    fn proposal() -> PeerMediaOffer {
        PeerMediaOffer {
            sender: address("root"),
            call: ToolCall {
                id: "call".into(),
                name: "agent_messages".into(),
                arguments: json!({}),
            },
            operation_id: "operation".into(),
            revision: "revision".into(),
            fingerprint: "a".repeat(64),
            reference: serde_json::from_value(json!({
                "id":"01963f68-85f1-7000-8000-000000000000",
                "declared_mime":"image/png",
                "sha256":"b".repeat(64),
                "byte_len":42
            }))
            .unwrap(),
            note: "untrusted peer report".into(),
        }
    }
    #[test]
    fn native_offer_is_exact_and_does_not_rewrite_identity_on_conflict() {
        let offer = proposal();
        let input_id = offer.input_id().unwrap();
        let first = MailEnvelope {
            address: address("child"),
            input_id: input_id.clone(),
            input: MailInput::PeerMedia {
                offer: offer.clone(),
            },
        };
        let mut changed = first.clone();
        changed.address = address("sibling");
        assert_ne!(first.fingerprint().unwrap(), changed.fingerprint().unwrap());
        assert_eq!(first.input_id, changed.input_id);
        let mut changed_offer = offer.clone();
        changed_offer.note = "different".into();
        changed.input = MailInput::PeerMedia {
            offer: changed_offer,
        };
        assert_ne!(first.fingerprint().unwrap(), changed.fingerprint().unwrap());
        assert_eq!(changed.input_id, input_id);
        changed.address.root_run_id = "another-root".into();
        assert!(changed.validate().is_err());
        changed.address = offer.sender().clone();
        assert!(changed.validate().is_err());
        changed.address = address("*");
        assert!(changed.validate().is_err());
        changed.address = address("child");
        changed.input_id = "forged".into();
        assert!(changed.validate().is_err());
    }
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn public_mailbox_cannot_submit_peer_media_even_with_valid_shape() {
        use crate::mailbox::MailboxSender;
        let dir = tempfile::tempdir().unwrap();
        let store = crate::durable::SqliteStore::open(&dir.path().join("runtime.db")).unwrap();
        let offer = proposal();
        let envelope = MailEnvelope {
            address: address("child"),
            input_id: offer.input_id().unwrap(),
            input: MailInput::PeerMedia { offer },
        };
        envelope.validate().unwrap();
        let err = store.submit(envelope).await.unwrap_err();
        assert!(err.to_string().contains("native handoff authority"));
    }
}
