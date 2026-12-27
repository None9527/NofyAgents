//! The supervisor binds the admitted initial source to its actual worker
//! lease. Only the same authority can issue the physical reader grant.
use super::*;
use crate::media::{
    HistoricalMediaReadRequest, JobMediaOrigin, MediaRangeObservation, MediaRangeSink,
    MediaReadRequest, MediaReference, OriginalMediaBinding, OriginalMediaReader, ResolverHandle,
    read_context_media_range_to, read_original_job_range_to,
};
use std::{collections::BTreeMap, sync::RwLock};
use tokio_util::sync::CancellationToken;

struct BoundOriginalReader<A: RuntimeAuthority> {
    store: A,
    resolver: ResolverHandle,
    lease: Lease,
    sources: BTreeMap<String, (JobMediaOrigin, MediaReference)>,
    historical: RwLock<BTreeMap<String, MediaReference>>,
    run_id: String,
    thread_id: String,
    agent: String,
    child_address: Option<crate::mailbox::InputAddress>,
}
impl<A: RuntimeAuthority> BoundOriginalReader<A> {
    fn origin(&self, reference: &MediaReference) -> Result<Option<&JobMediaOrigin>, Error> {
        if let Some((origin, saved)) = self.sources.get(reference.id()) {
            if saved == reference {
                return Ok(Some(origin));
            }
        } else if self
            .historical
            .read()
            .map_err(|_| Error::Checkpoint("media binding poisoned".into()))?
            .get(reference.id())
            == Some(reference)
        {
            return Ok(None);
        }
        Err(Error::Composition("media does not match an admitted current or retained original source of this active thread".into()))
    }
}
#[async_trait::async_trait]
impl<A: RuntimeAuthority> OriginalMediaReader for BoundOriginalReader<A> {
    fn validate(&self, reference: &MediaReference) -> Result<(), Error> {
        self.origin(reference)?;
        Ok(())
    }
    fn admit_committed(&self, reference: &MediaReference) -> Result<(), Error> {
        reference.validate()?;
        if let Some((_, saved)) = self.sources.get(reference.id()) {
            if saved != reference {
                return Err(Error::Checkpoint(
                    "committed media conflicts with initial source".into(),
                ));
            }
            return Ok(());
        }
        let mut history = self
            .historical
            .write()
            .map_err(|_| Error::Checkpoint("media binding poisoned".into()))?;
        if history
            .get(reference.id())
            .is_some_and(|saved| saved != reference)
        {
            return Err(Error::Checkpoint(
                "committed media conflicts with retained source".into(),
            ));
        }
        history.insert(reference.id().into(), reference.clone());
        Ok(())
    }

    fn for_child(
        &self,
        address: crate::mailbox::InputAddress,
        checkpoint: Option<&crate::Checkpoint>,
    ) -> Result<Arc<dyn OriginalMediaReader>, Error> {
        address.key()?;
        let root = self
            .child_address
            .as_ref()
            .map_or(self.run_id.as_str(), |current| current.root_run_id.as_str());
        if address.root_run_id != root || address.run_id == address.root_run_id {
            return Err(Error::Checkpoint(
                "attached media reader escaped its root identity".into(),
            ));
        }
        let sources = BTreeMap::new();
        let historical = retained_media(&sources, checkpoint)?;
        Ok(Arc::new(Self {
            store: self.store.clone(),
            resolver: self.resolver.clone(),
            lease: self.lease.clone(),
            sources,
            historical: RwLock::new(historical),
            run_id: address.run_id.clone(),
            thread_id: address.thread_id.clone(),
            agent: address.agent.clone(),
            child_address: Some(address),
        }))
    }

    fn address(&self) -> crate::mailbox::InputAddress {
        self.child_address
            .clone()
            .unwrap_or_else(|| crate::mailbox::InputAddress {
                root_run_id: self.run_id.clone(),
                run_id: self.run_id.clone(),
                thread_id: self.thread_id.clone(),
                agent: self.agent.clone(),
            })
    }

    fn has_visible_media(&self) -> bool {
        !self.sources.is_empty()
            || self
                .historical
                .read()
                .is_ok_and(|retained| !retained.is_empty())
    }

    fn tool_media_writable(&self) -> bool {
        self.store.media_catalog().is_some() && self.resolver.writable_store().is_some()
    }

    async fn offer_peer_media(
        &self,
        intent: &crate::media::PeerMediaIntent,
    ) -> Result<crate::mailbox::MailDelivery, Error> {
        if intent.offer.sender() != &self.address() {
            return Err(Error::Checkpoint(
                "peer media sender binding changed".into(),
            ));
        }
        self.origin(intent.offer.reference())?;
        let catalog = self
            .store
            .media_catalog()
            .ok_or_else(|| Error::Composition("native media handoff unavailable".into()))?;
        catalog.offer_peer_media(&self.lease, intent).await
    }

    async fn stage_tool(
        &self,
        origin: crate::media::ToolMediaOrigin,
        mime: String,
        view: Option<crate::media::MediaViewProvenance>,
        source: crate::media::MediaByteStream,
        max_bytes: Option<u64>,
    ) -> Result<MediaReference, Error> {
        if origin.address != self.address() {
            return Err(Error::Checkpoint(
                "tool media writer recipient changed".into(),
            ));
        }
        let catalog = self
            .store
            .media_catalog()
            .ok_or_else(|| Error::Composition("runtime has no media stage catalog".into()))?;
        let (identity, backend) = self.resolver.writable_store().ok_or_else(|| {
            Error::Composition("no writable original-media store installed".into())
        })?;
        let ticket = crate::media::MediaStageTicket::fresh_with_view(
            self.lease.authority().into(),
            identity,
            origin.into(),
            mime,
            view,
        )?;
        crate::media::stage_original_bytes(catalog, backend.as_ref(), &ticket, source, max_bytes)
            .await
    }

    async fn read_range_into(
        &self,
        reference: &MediaReference,
        range: std::ops::Range<u64>,
        sink: &mut dyn MediaRangeSink,
        cancel: &CancellationToken,
    ) -> Result<MediaRangeObservation, Error> {
        let origin = self.origin(reference)?;
        let catalog = self.store.media_catalog().ok_or_else(|| {
            Error::Composition("runtime authority has no media read catalog".into())
        })?;
        if let Some(origin) = origin {
            let request = MediaReadRequest::fresh(origin.clone(), reference.clone(), range)?;
            read_original_job_range_to(
                catalog,
                self.resolver.as_ref(),
                &self.lease,
                &request,
                sink,
                cancel,
            )
            .await
        } else {
            let request = if let Some(address) = &self.child_address {
                HistoricalMediaReadRequest::fresh_child(address.clone(), reference.clone(), range)?
            } else {
                HistoricalMediaReadRequest::fresh(
                    self.run_id.clone(),
                    self.thread_id.clone(),
                    reference.clone(),
                    range,
                )?
            };
            read_context_media_range_to(
                catalog,
                self.resolver.as_ref(),
                &self.lease,
                &request,
                sink,
                cancel,
            )
            .await
        }
    }
}
/// Scope visibility from the exact committed checkpoint, never the
/// parent's messages or a model-proposed request.
fn retained_media(
    sources: &BTreeMap<String, (JobMediaOrigin, MediaReference)>,
    checkpoint: Option<&crate::Checkpoint>,
) -> Result<BTreeMap<String, MediaReference>, Error> {
    let mut historical = BTreeMap::new();
    for message in checkpoint.into_iter().flat_map(|cp| {
        cp.state
            .messages
            .iter()
            .chain(cp.state.input_progress.capture.values())
    }) {
        for reference in crate::media::message_media_references(message)? {
            if let Some((_, current)) = sources.get(reference.id()) {
                if current != &reference {
                    return Err(Error::Checkpoint(
                        "retained media conflicts with admitted source".into(),
                    ));
                }
            } else if historical
                .insert(reference.id().to_owned(), reference.clone())
                .is_some_and(|old| old != reference)
            {
                return Err(Error::Checkpoint(
                    "conflicting retained media source".into(),
                ));
            }
        }
    }
    Ok(historical)
}
impl<A: RuntimeAuthority> RunSupervisor<A> {
    pub(super) fn bind_original_media(
        &self,
        context: &mut RunContext,
        submission: &crate::runtime_contract::ProgramSubmission,
        lease: &Lease,
        checkpoint: Option<&crate::Checkpoint>,
    ) -> Result<(), Error> {
        let mut sources = BTreeMap::new();
        for (index, attachment) in submission
            .input
            .iter()
            .flat_map(|input| &input.attachments)
            .enumerate()
        {
            if let crate::InputPart::Media { reference } = attachment {
                let origin = JobMediaOrigin {
                    run_id: submission.run_id.clone(),
                    thread_id: submission.thread_id.clone(),
                    attachment_index: index as u64,
                };
                if sources
                    .insert(reference.id().into(), (origin, reference.clone()))
                    .is_some()
                {
                    return Err(Error::Checkpoint(
                        "duplicate original media reference".into(),
                    ));
                }
            }
        }
        let historical = retained_media(&sources, checkpoint)?;
        if sources.is_empty()
            && historical.is_empty()
            && (self.media_resolver.is_none() || self.store.media_catalog().is_none())
        {
            return Ok(());
        }
        let resolver = self.media_resolver.clone().ok_or_else(|| {
            Error::Composition(
                "original media requires an installed Host/SDK store resolver".into(),
            )
        })?;
        if self.store.media_catalog().is_none() {
            return Err(Error::Composition(
                "runtime authority has no media read catalog".into(),
            ));
        }
        context.capabilities.insert(OriginalMediaBinding {
            run_id: submission.run_id.clone(),
            thread_id: submission.thread_id.clone(),
            reader: Arc::new(BoundOriginalReader {
                store: self.store.clone(),
                resolver,
                lease: lease.clone(),
                sources,
                historical: RwLock::new(historical),
                run_id: submission.run_id.clone(),
                thread_id: submission.thread_id.clone(),
                agent: submission.snapshot.name().to_owned(),
                child_address: None,
            }),
        });
        Ok(())
    }
}
