//! Live original-job source binding. Never serialize a resolved byte buffer or
//! grant in a ModelRequest/checkpoint. A trusted adapter resolves a reference
//! only at its actual model transport boundary.
use super::MediaReference;
#[cfg(feature = "sqlite")]
use super::MediaStoreResolver;
use crate::{Error, InputPart, Message, ModelRequest, RunContext};
use std::sync::Arc;

#[async_trait::async_trait]
pub(crate) trait OriginalMediaReader: Send + Sync {
    fn validate(&self, reference: &MediaReference) -> Result<(), Error>;
    async fn read(
        &self,
        reference: &MediaReference,
        max_bytes: Option<u64>,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<Vec<u8>, Error>;
}

/// This capability is installed by the supervised original job, not by
/// project configuration or a model/tool. It cannot authorize a child by
/// inheriting its parent's extension map.
pub(crate) struct OriginalMediaBinding {
    pub run_id: String,
    pub thread_id: String,
    pub reader: Arc<dyn OriginalMediaReader>,
}
fn source(context: &RunContext) -> Result<Arc<OriginalMediaBinding>, Error> {
    let binding = context
        .capabilities
        .get::<OriginalMediaBinding>()
        .ok_or_else(|| {
            Error::Composition(
                "unmaterialized media reference in model request: no original job reader".into(),
            )
        })?;
    if binding.run_id != context.run_id || binding.thread_id != context.thread_id {
        return Err(Error::Composition(
            "original media reader belongs to another run/thread".into(),
        ));
    }
    Ok(binding)
}

/// Trusted model adapters use this pure validation before reserving a request.
/// The actual catalog transaction still checks the current source and lease.
pub fn validate_original_model_media(
    context: &RunContext,
    reference: &MediaReference,
) -> Result<(), Error> {
    source(context)?.reader.validate(reference)
}

/// Resolve immutable original bytes for a native model wire codec. Nothing
/// about the temporary representation changes the logical operation identity.
pub async fn read_original_model_media(
    context: &RunContext,
    reference: &MediaReference,
    max_bytes: Option<u64>,
) -> Result<Vec<u8>, Error> {
    let binding = source(context)?;
    binding.reader.validate(reference)?;
    binding
        .reader
        .read(reference, max_bytes, &context.cancel)
        .await
}

pub fn has_media_references(request: &ModelRequest) -> bool {
    request.messages.iter().any(|message| matches!(
        message, Message::UserParts { content } if content.iter().any(|part| matches!(part, InputPart::Media { .. }))
    ))
}

#[cfg(feature = "sqlite")]
pub(crate) type ResolverHandle = Arc<dyn MediaStoreResolver>;
