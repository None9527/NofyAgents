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
