//! Live original-job source binding. Never serialize a resolved byte buffer or
//! grant in a ModelRequest/checkpoint. A trusted adapter resolves a reference
//! only at its actual model transport boundary.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
use super::MediaStoreResolver;
use super::{MediaRangeObservation, MediaRangeSink, MediaReference};
use crate::{Error, InputPart, Message, ModelRequest, RunContext};
use std::sync::Arc;

#[async_trait::async_trait]
pub(crate) trait OriginalMediaReader: Send + Sync {
    fn validate(&self, reference: &MediaReference) -> Result<(), Error>;
    fn admit_committed(&self, reference: &MediaReference) -> Result<(), Error>;
    fn for_child(
        &self,
        address: crate::mailbox::InputAddress,
        checkpoint: Option<&crate::Checkpoint>,
    ) -> Result<Arc<dyn OriginalMediaReader>, Error>;
    fn address(&self) -> crate::mailbox::InputAddress;
    fn tool_media_writable(&self) -> bool;
    fn has_visible_media(&self) -> bool;
    async fn offer_peer_media(
        &self,
        intent: &super::PeerMediaIntent,
    ) -> Result<crate::mailbox::MailDelivery, Error>;
    async fn stage_tool(
        &self,
        origin: super::ToolMediaOrigin,
        mime: String,
        view: Option<super::MediaViewProvenance>,
        source: super::MediaByteStream,
        max_bytes: Option<u64>,
    ) -> Result<MediaReference, Error>;
    async fn read_range_into(
        &self,
        reference: &MediaReference,
        range: std::ops::Range<u64>,
        sink: &mut dyn MediaRangeSink,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<MediaRangeObservation, Error>;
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

/// Derive a fresh recipient-scoped reader when an attached Agent enters its
/// own invocation. A cloned parent binding is never itself usable by a child.
pub(crate) fn bind_child_media(
    context: &mut RunContext,
    agent: &str,
    checkpoint: Option<&crate::Checkpoint>,
) -> Result<(), Error> {
    let Some(parent) = context.capabilities.get::<OriginalMediaBinding>() else {
        return Ok(());
    };
    if parent.run_id == context.run_id && parent.thread_id == context.thread_id {
        return Ok(());
    }
    let address = crate::mailbox::InputAddress::for_run(agent, context);
    let reader = parent.reader.for_child(address, checkpoint)?;
    context.capabilities.insert(OriginalMediaBinding {
        run_id: context.run_id.clone(),
        thread_id: context.thread_id.clone(),
        reader,
    });
    Ok(())
}

/// Only the AgentHost invokes this after the native mailbox acknowledgment
/// has committed. This live cache cannot replace the catalog acceptance proof.
pub(crate) fn admit_committed_model_media(
    context: &RunContext,
    reference: &MediaReference,
) -> Result<(), Error> {
    source(context)?.reader.admit_committed(reference)
}

/// Mint the private writer scope only for the actual runtime-admitted
/// invocation. A provider/tool argument cannot supply this extension.
pub(crate) fn bind_tool_media(
    run: &RunContext,
    tools: &mut nofy_tool::runtime::ToolCallContext,
    call: &crate::ToolCall,
    operation_id: &str,
    revision: &str,
    fingerprint: &str,
) -> Result<(), Error> {
    tools.extensions.remove::<super::ToolMediaScope>();
    let Some(binding) = run.capabilities.get::<OriginalMediaBinding>() else {
        return Ok(());
    };
    if binding.run_id != run.run_id
        || binding.thread_id != run.thread_id
        || tools
            .get::<crate::context::ToolInvocationState>()
            .is_none_or(|view| view.state().in_flight.as_ref() != Some(call))
    {
        // A controller, hook, or unrelated primitive cannot reuse a parent
        // model tool's producer capability.
        return Ok(());
    }
    tools.insert(super::ToolMediaScope {
        address: binding.reader.address(),
        call: call.clone(),
        operation_id: operation_id.into(),
        revision: revision.into(),
        fingerprint: fingerprint.into(),
        reader: binding.reader.clone(),
    });
    Ok(())
}

/// Pure tool-advertisement hint. Native invocation and reader checks remain
/// mandatory; an extension or boolean does not grant access.
/// Navigation is read-only and is independent of whether the bound
/// immutable store permits a new derived view.
pub fn media_navigation_available(extensions: &nofy_tool::runtime::TypedExtensions) -> bool {
    extensions
        .get::<OriginalMediaBinding>()
        .is_some_and(|binding| binding.reader.has_visible_media())
}

pub fn media_view_available(extensions: &nofy_tool::runtime::TypedExtensions) -> bool {
    extensions
        .get::<OriginalMediaBinding>()
        .is_some_and(|binding| {
            binding.reader.tool_media_writable() && binding.reader.has_visible_media()
        })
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
    let range = 0..reference.byte_len();
    super::read::validate_full_read(reference, range.clone(), max_bytes, &context.cancel)?;
    let mut sink = super::read::CollectBytes(Vec::new());
    binding
        .reader
        .read_range_into(reference, range, &mut sink, &context.cancel)
        .await?;
    Ok(sink.0)
}

/// Trusted transform adapters can stream an explicitly selected byte range
/// from the active recipient, with the same native read fences as a model.
/// No materialized bytes/physical grant escape through the run capability.
pub async fn read_original_media_range_to(
    context: &RunContext,
    reference: &MediaReference,
    range: std::ops::Range<u64>,
    sink: &mut dyn MediaRangeSink,
) -> Result<MediaRangeObservation, Error> {
    let binding = source(context)?;
    binding.reader.validate(reference)?;
    binding
        .reader
        .read_range_into(reference, range, sink, &context.cancel)
        .await
}

// Only the explicit model-facing TypedToolOutput block list is understood as
// a media input. Arbitrary nested business JSON is not inspected for IDs.
fn typed_tool_output(content: &serde_json::Value) -> bool {
    content.as_object().is_some_and(|map| {
        map.len() == 3
            && map.get("tool_id").is_some_and(serde_json::Value::is_string)
            && map.contains_key("value")
            && map
                .get("model_output")
                .is_some_and(serde_json::Value::is_array)
    })
}

pub fn tool_model_blocks(content: &serde_json::Value) -> Option<&Vec<serde_json::Value>> {
    if !typed_tool_output(content) {
        return None;
    }
    content.get("model_output")?.as_array()
}
pub fn tool_model_blocks_mut(
    content: &mut serde_json::Value,
) -> Option<&mut Vec<serde_json::Value>> {
    if !typed_tool_output(content) {
        return None;
    }
    content.get_mut("model_output")?.as_array_mut()
}
pub fn is_media_block(block: &serde_json::Value) -> bool {
    block.get("type").and_then(serde_json::Value::as_str) == Some("media")
}
pub fn media_block_reference(block: &serde_json::Value) -> Result<MediaReference, Error> {
    if !is_media_block(block) {
        return Err(Error::Composition(
            "not an original media model block".into(),
        ));
    }
    let reference: MediaReference =
        serde_json::from_value(block.get("reference").cloned().unwrap_or_default())
            .map_err(|_| Error::Composition("invalid original media model block".into()))?;
    reference.validate()?;
    Ok(reference)
}
pub fn has_media_references(request: &ModelRequest) -> bool {
    request.messages.iter().any(|message| match message {
        Message::UserParts { content } => content
            .iter()
            .any(|part| matches!(part, InputPart::Media { .. })),
        Message::Tool { content, .. } => {
            tool_model_blocks(content).is_some_and(|blocks| blocks.iter().any(is_media_block))
        }
        _ => false,
    })
}

pub(crate) fn message_media_references(message: &Message) -> Result<Vec<MediaReference>, Error> {
    let mut refs = Vec::new();
    match message {
        Message::UserParts { content } => {
            for part in content {
                if let InputPart::Media { reference } = part {
                    reference.validate()?;
                    refs.push(reference.clone());
                }
            }
        }
        Message::Tool {
            content,
            is_error: false,
            ..
        } => {
            for block in tool_model_blocks(content)
                .into_iter()
                .flatten()
                .filter(|block| is_media_block(block))
            {
                refs.push(media_block_reference(block)?);
            }
        }
        _ => {}
    }
    Ok(refs)
}

pub fn model_media_references(request: &ModelRequest) -> Result<Vec<MediaReference>, Error> {
    let mut refs = Vec::new();
    for message in &request.messages {
        refs.extend(message_media_references(message)?);
    }
    Ok(refs)
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) type ResolverHandle = Arc<dyn MediaStoreResolver>;
