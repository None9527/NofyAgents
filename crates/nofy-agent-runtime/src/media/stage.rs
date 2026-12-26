//! Durable pre-publication protocol. Only trusted Host/SDK code owns these
//! tickets. A stage is not a source reference, model-visible object, or
//! authority to physically delete storage; that requires separate reachability
//! and writer/read fences in the owning Runtime transaction.
use super::{MediaBlob, MediaIncarnation};
use crate::Error;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

fn conflict(message: &str) -> Error {
    Error::Checkpoint(format!("media stage: {message}"))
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
}

impl MediaStageTicket {
    pub fn fresh(authority: String, store: String) -> Result<Self, Error> {
        let ticket = Self {
            authority,
            store,
            incarnation: MediaIncarnation::new(),
            writer: MediaIncarnation::new(),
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

    pub fn validate(&self) -> Result<(), Error> {
        self.incarnation.validate()?;
        self.writer.validate()?;
        if self.authority.is_empty()
            || self.authority.len() > 16384
            || self.store.is_empty()
            || self.store.len() > 1024
            || self.authority.chars().any(char::is_control)
            || self.store.chars().any(char::is_control)
            || self.writer == self.incarnation
        {
            return Err(conflict("invalid authority/store/writer identity"));
        }
        Ok(())
    }
}

/// Reserved and verified are *not* visible to agents. Abandoned retains the
/// non-reusable identity, and forbids any later writer acknowledgement; it is
/// not by itself a physical deletion permit.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum MediaStageState {
    Reserved,
    Verified {
        blob: MediaBlob,
    },
    Abandoned {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verified: Option<MediaBlob>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaStage {
    ticket: MediaStageTicket,
    state: MediaStageState,
}

impl MediaStage {
    pub fn ticket(&self) -> &MediaStageTicket {
        &self.ticket
    }
    pub fn state(&self) -> &MediaStageState {
        &self.state
    }

    pub fn validate_for(&self, ticket: &MediaStageTicket) -> Result<(), Error> {
        ticket.validate()?;
        if &self.ticket != ticket {
            return Err(conflict("original reservation identity differs"));
        }
        if let MediaStageState::Verified { blob }
        | MediaStageState::Abandoned {
            verified: Some(blob),
        } = &self.state
        {
            blob.validate()?;
            if blob.incarnation() != ticket.incarnation() {
                return Err(conflict("verified receipt incarnation mismatch"));
            }
        }
        Ok(())
    }
}

/// Shared transition semantics drive the real SQLite and network authority
/// adapters. Adapters lock/CAS the exact original row in the parent transaction.
#[derive(Clone, Debug)]
pub enum MediaStageCommand {
    Reserve,
    Verify(MediaBlob),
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
            return match self {
                Self::Reserve => Ok(MediaStage {
                    ticket: ticket.clone(),
                    state: MediaStageState::Reserved,
                }),
                _ => Err(conflict("original reservation missing")),
            };
        };
        current.validate_for(ticket)?;
        match (self, &current.state) {
            (Self::Reserve, _) => {}
            (Self::Verify(blob), MediaStageState::Reserved) => {
                blob.validate()?;
                if blob.incarnation() != ticket.incarnation() {
                    return Err(conflict("receipt is for another incarnation"));
                }
                current.state = MediaStageState::Verified { blob };
            }
            (Self::Verify(blob), MediaStageState::Verified { blob: original })
                if &blob == original => {}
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
        }
        Ok(current)
    }
}

/// Optional durable staging capability of a RuntimeAuthority. No model tool
/// receives this port. Later source admission can atomically make a verified
/// object reachable, and GC must additionally protect physical writer liveness.
#[async_trait]
pub trait MediaStageCatalog: Send + Sync {
    async fn mutate_media_stage(
        &self,
        ticket: &MediaStageTicket,
        command: MediaStageCommand,
    ) -> Result<MediaStage, Error>;
    async fn media_stage(&self, ticket: &MediaStageTicket) -> Result<Option<MediaStage>, Error>;
}
#[cfg(all(test, any(feature = "sqlite", feature = "network-storage")))]
pub(crate) async fn catalog_contract(
    catalog: &dyn MediaStageCatalog,
    authority: &str,
) -> MediaStageTicket {
    use crate::media::{LocalMediaBlobStore, MediaBlobStore};
    use futures::stream;
    let ticket = MediaStageTicket::fresh(authority.to_owned(), "test-media-store".into()).unwrap();
    use MediaStageCommand as Command;
    assert!(catalog.media_stage(&ticket).await.unwrap().is_none());
    let (a, b) = tokio::join!(
        catalog.mutate_media_stage(&ticket, Command::Reserve),
        catalog.mutate_media_stage(&ticket, Command::Reserve)
    );
    let initial = a.unwrap();
    assert_eq!(initial, b.unwrap());
    assert_eq!(initial.state(), &MediaStageState::Reserved);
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
    ticket
}
