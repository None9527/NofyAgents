//! Trusted in-process producer path for original job attachments. The Host
//! connects its physical store and the same transactional Runtime catalog;
//! agent modules never receive this writer authority.
use crate::{HostError, KernelHost, Result};
use nofy_agent_runtime::{
    Error,
    lease::LeaseAuthority,
    media::{
        JobMediaOrigin, LocalMediaBlobStore, MailboxMediaOrigin, MediaBlobStore, MediaByteStream,
        MediaReference, MediaSourceOrigin, MediaStageCommand, MediaStageState, MediaStageTicket,
        MediaStoreResolver,
    },
    runtime_contract::RuntimeAuthorityPort,
};
use std::{path::Path, sync::Arc};

pub(crate) struct ManagedMediaIngress {
    identity: String,
    store: Arc<LocalMediaBlobStore>,
}

impl ManagedMediaIngress {
    pub(crate) fn open(directory: &Path) -> Result<Self> {
        let (store, identity) = LocalMediaBlobStore::open_managed(directory)?;
        Ok(Self {
            identity,
            store: Arc::new(store),
        })
    }
}

impl MediaStoreResolver for ManagedMediaIngress {
    fn resolve(&self, identity: &str) -> std::result::Result<Arc<dyn MediaBlobStore>, Error> {
        if identity != self.identity {
            return Err(Error::Checkpoint(
                "media store identity unavailable on this Host".into(),
            ));
        }
        Ok(self.store.clone())
    }
}

impl KernelHost {
    /// Stage an original for a prospective job's exact run/thread/index. The
    /// returned descriptor is not yet reachable or an access grant; the caller
    /// must submit it as an InputPart::Media at that position. No model-facing
    /// tool receives the stage ticket or a file path.
    ///
    /// The caller owns stream production and may supply an explicit byte cap
    /// appropriate to its deployment. The Host never substitutes a context
    /// window or a fixed image/video size for a physical storage policy.
    ///
    /// Errors leave the reserved identity pinned for later reconciliation,
    /// including cancellation/lost verification acknowledgement. Physical
    /// writer completion is not inferred from time or an aborted future.
    /// A custom resolver disables this default writable ingress: it cannot
    /// accidentally stage media into a store the resolver does not service.
    pub async fn stage_original_media(
        &self,
        origin: JobMediaOrigin,
        declared_mime: String,
        source: MediaByteStream,
        max_bytes: Option<u64>,
    ) -> Result<MediaReference> {
        self.stage_source_media(origin.into(), declared_mime, source, max_bytes)
            .await
    }

    /// Stage bytes for an exact asynchronous input address and attachment slot.
    /// The caller submits the resulting typed reference through the native
    /// mailbox. This operation alone does not admit or deliver that input.
    pub async fn stage_mailbox_media(
        &self,
        origin: MailboxMediaOrigin,
        declared_mime: String,
        source: MediaByteStream,
        max_bytes: Option<u64>,
    ) -> Result<MediaReference> {
        self.stage_source_media(origin.into(), declared_mime, source, max_bytes)
            .await
    }

    async fn stage_source_media(
        &self,
        origin: MediaSourceOrigin,
        declared_mime: String,
        source: MediaByteStream,
        max_bytes: Option<u64>,
    ) -> Result<MediaReference> {
        let ingress = self.media_ingress.as_ref().ok_or_else(|| {
            HostError::Unavailable("default writable media store is not installed".into())
        })?;
        if self.stop.is_cancelled() {
            return Err(HostError::Unavailable("Host is stopping".into()));
        }
        let _execution = self
            .backend
            .execution()?
            .ok_or_else(|| HostError::Unavailable("runtime history is not writable".into()))?;
        let catalog = self.runtime.media_catalog().ok_or_else(|| {
            HostError::Unavailable("runtime does not support original media".into())
        })?;
        let ticket = MediaStageTicket::fresh_source(
            self.runtime.authority_identity().to_owned(),
            ingress.identity.clone(),
            origin,
            declared_mime,
        )?;
        let reserved = catalog
            .mutate_media_stage(&ticket, MediaStageCommand::Reserve)
            .await?;
        reserved.validate_for(&ticket)?;
        if reserved.state() != &MediaStageState::Reserved {
            return Err(HostError::Unavailable(
                "fresh media stage is not reserved".into(),
            ));
        }
        let blob = ingress
            .store
            .ingest(ticket.incarnation(), source, max_bytes)
            .await?;
        let verified = catalog
            .mutate_media_stage(&ticket, MediaStageCommand::Verify(blob))
            .await?;
        verified.validate_for(&ticket)?;
        Ok(verified.reference()?)
    }
}
