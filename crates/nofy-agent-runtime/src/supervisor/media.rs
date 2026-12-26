//! The supervisor binds the admitted initial source to its actual worker
//! lease. Only the same authority can issue the physical reader grant.
use super::*;
use crate::media::{
    JobMediaOrigin, MediaReadRequest, MediaReference, OriginalMediaBinding, OriginalMediaReader,
    ResolverHandle, read_original_job_bytes,
};
use std::collections::BTreeMap;
use tokio_util::sync::CancellationToken;

struct OriginalJobReader<A: RuntimeAuthority> {
    store: A,
    resolver: ResolverHandle,
    lease: Lease,
    sources: BTreeMap<String, (JobMediaOrigin, MediaReference)>,
}
impl<A: RuntimeAuthority> OriginalJobReader<A> {
    fn origin(&self, reference: &MediaReference) -> Result<&JobMediaOrigin, Error> {
        let (origin, saved) = self.sources.get(reference.id()).ok_or_else(|| {
            Error::Composition("media is not an original source of this active job".into())
        })?;
        if saved != reference {
            return Err(Error::Composition(
                "original media source descriptor differs".into(),
            ));
        }
        Ok(origin)
    }
}
#[async_trait::async_trait]
impl<A: RuntimeAuthority> OriginalMediaReader for OriginalJobReader<A> {
    fn validate(&self, reference: &MediaReference) -> Result<(), Error> {
        self.origin(reference)?;
        Ok(())
    }
    async fn read(
        &self,
        reference: &MediaReference,
        max_bytes: Option<u64>,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>, Error> {
        let origin = self.origin(reference)?.clone();
        let catalog = self.store.media_catalog().ok_or_else(|| {
            Error::Composition("runtime authority has no media read catalog".into())
        })?;
        let request = MediaReadRequest::fresh(origin, reference.clone(), 0..reference.byte_len())?;
        read_original_job_bytes(
            catalog,
            self.resolver.as_ref(),
            &self.lease,
            &request,
            max_bytes,
            cancel,
        )
        .await
    }
}
impl<A: RuntimeAuthority> RunSupervisor<A> {
    pub(super) fn bind_original_media(
        &self,
        context: &mut RunContext,
        submission: &crate::runtime_contract::ProgramSubmission,
        lease: &Lease,
    ) -> Result<(), Error> {
        let Some(input) = &submission.input else {
            return Ok(());
        };
        let mut sources = BTreeMap::new();
        for (index, attachment) in input.attachments.iter().enumerate() {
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
        if sources.is_empty() {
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
            reader: Arc::new(OriginalJobReader {
                store: self.store.clone(),
                resolver,
                lease: lease.clone(),
                sources,
            }),
        });
        Ok(())
    }
}
