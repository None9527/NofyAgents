//! Original-byte production is a capability of one trusted admitted tool
//! invocation. Its native checkpoint commit is the publication boundary.
use super::{
    MediaByteStream, MediaRangeObservation, MediaRangeSink, MediaReference, MediaViewProvenance,
    MediaViewTransform, OriginalMediaReader, ToolMediaOrigin,
};
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
use super::{MediaSourceOrigin, ToolMediaAcceptance};
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
use crate::Checkpoint;
use crate::{Error, Message, RunContext, ToolCall, mailbox::InputAddress};
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
use nofy_tool::runtime::ContentBlock;
use nofy_tool::runtime::{ToolCallContext, TypedToolOutput};
use std::sync::Arc;

fn invalid(reason: &str) -> Error {
    Error::Checkpoint(format!("tool media: {reason}"))
}

#[derive(Clone)]
pub(crate) struct ToolMediaScope {
    pub address: InputAddress,
    pub call: ToolCall,
    pub operation_id: String,
    pub revision: String,
    pub fingerprint: String,
    pub reader: Arc<dyn OriginalMediaReader>,
}
impl ToolMediaScope {
    fn origin(&self, index: u64) -> ToolMediaOrigin {
        ToolMediaOrigin {
            address: self.address.clone(),
            operation_id: self.operation_id.clone(),
            call_id: self.call.id.clone(),
            tool_name: self.call.name.clone(),
            tool_revision: self.revision.clone(),
            dispatch_fingerprint: self.fingerprint.clone(),
            block_index: index,
        }
    }
}

/// Optional compatibility path for adapters whose wire format has explicit
/// binary blocks. Unsupervised/read-only SDK callers retain their existing
/// output contract rather than discovering a writable store implicitly.
pub fn tool_media_available(context: &ToolCallContext) -> bool {
    context
        .get::<ToolMediaScope>()
        .is_some_and(|scope| scope.reader.tool_media_writable())
}

/// Trusted tool adapters can stage an original from a byte stream for their
/// own declared model-facing output slot. The descriptor is not an access
/// grant and cannot be published until the exact terminal checkpoint commits.
/// Business JSON and user-supplied operation IDs cannot obtain this capability.
pub async fn stage_tool_media(
    context: &ToolCallContext,
    block_index: u64,
    mime: String,
    source: MediaByteStream,
    max_bytes: Option<u64>,
) -> Result<MediaReference, Error> {
    let (scope, _) = writer_scope(context)?;
    scope
        .reader
        .stage_tool(scope.origin(block_index), mime, None, source, max_bytes)
        .await
}

fn writer_scope(
    context: &ToolCallContext,
) -> Result<(Arc<ToolMediaScope>, Arc<RunContext>), Error> {
    let scope = context
        .get::<ToolMediaScope>()
        .ok_or_else(|| invalid("no admitted original media writer"))?;
    let run = context
        .get::<RunContext>()
        .ok_or_else(|| invalid("missing original media run"))?;
    if InputAddress::for_run(&scope.address.agent, &run) != scope.address {
        return Err(invalid("writer context changed"));
    }
    Ok((scope, run))
}

/// Submit an explicit peer offer under the actual trusted tool dispatch.
pub async fn offer_tool_media(
    context: &ToolCallContext,
    recipient_run_id: String,
    reference: MediaReference,
    note: String,
) -> Result<crate::mailbox::MailDelivery, Error> {
    let (scope, _) = writer_scope(context)?;
    let intent = super::PeerMediaIntent::from_scope(&scope, recipient_run_id, reference, note)?;
    scope.reader.offer_peer_media(&intent).await
}

/// Non-serializable evidence that this exact native dispatch successfully
/// read the authorized parent range. It confers no independent read grant.
pub struct ToolMediaParentRead {
    dispatch: ToolMediaOrigin,
    parent: MediaReference,
    range: std::ops::Range<u64>,
    observation: MediaRangeObservation,
}

/// Read the parent through the scope of the real admitted tool dispatch.
/// Only successful native reads yield a receipt usable for derived staging.
pub async fn read_tool_media_parent(
    context: &ToolCallContext,
    parent: &MediaReference,
    range: std::ops::Range<u64>,
    sink: &mut dyn MediaRangeSink,
) -> Result<ToolMediaParentRead, Error> {
    let (scope, run) = writer_scope(context)?;
    if !scope.reader.tool_media_writable() {
        return Err(invalid("derived media requires a writable store"));
    }
    scope.reader.validate(parent)?;
    let observation = scope
        .reader
        .read_range_into(parent, range.clone(), sink, &run.cancel)
        .await?;
    Ok(ToolMediaParentRead {
        dispatch: scope.origin(0),
        parent: parent.clone(),
        range,
        observation,
    })
}

/// A trusted transform publishes new immutable bytes under its own exact
/// tool output slot. Its parent/read certificate cannot be serialized,
/// forged by model arguments or carried across a different tool dispatch.
pub async fn stage_tool_derived_media(
    context: &ToolCallContext,
    block_index: u64,
    parent: &ToolMediaParentRead,
    transform: MediaViewTransform,
    mime: String,
    source: MediaByteStream,
    max_bytes: Option<u64>,
) -> Result<MediaReference, Error> {
    let (scope, _) = writer_scope(context)?;
    if parent.dispatch != scope.origin(0)
        || parent.observation.bytes_read != parent.range.end.saturating_sub(parent.range.start)
    {
        return Err(invalid(
            "derived media parent read belongs to another dispatch",
        ));
    }
    let view = MediaViewProvenance {
        parent_id: parent.parent.id().into(),
        parent_descriptor_digest: crate::system::content_digest(&parent.parent)?,
        parent_sha256: parent.parent.sha256().into(),
        parent_byte_len: parent.parent.byte_len(),
        source_start: parent.range.start,
        source_end: parent.range.end,
        source_sha256: parent.observation.sha256.clone(),
        transform,
    };
    scope
        .reader
        .stage_tool(
            scope.origin(block_index),
            mime,
            Some(view),
            source,
            max_bytes,
        )
        .await
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) struct ToolMediaAdmission {
    pub origin: MediaSourceOrigin,
    pub reference: MediaReference,
    pub previously_retained: bool,
}

/// Only the trusted AgentHost creates this intent. The native Checkpointer
/// validates the exact previous in-flight checkpoint and paired terminal
/// result, then publishes the references in the same CAS transaction.
#[derive(Clone)]
pub struct ToolMediaCommit {
    address: InputAddress,
    call: ToolCall,
    operation_id: String,
    revision: String,
    fingerprint: String,
    result_digest: String,
}
impl ToolMediaCommit {
    pub(crate) fn prepare(
        context: &RunContext,
        agent: &str,
        call: &ToolCall,
        operation_id: &str,
        revision: &str,
        fingerprint: &str,
        result: &Message,
    ) -> Result<Option<Self>, Error> {
        let Message::Tool {
            content,
            is_error: false,
            ..
        } = result
        else {
            return Ok(None);
        };
        if !super::tool_model_blocks(content)
            .is_some_and(|blocks| blocks.iter().any(super::is_media_block))
        {
            return Ok(None);
        }
        let output: TypedToolOutput = serde_json::from_value(content.clone())
            .map_err(|_| invalid("malformed typed terminal result"))?;
        if output.tool_id.as_str() != call.name {
            return Err(invalid("terminal tool identity changed"));
        }
        Ok(Some(Self {
            address: InputAddress::for_run(agent, context),
            call: call.clone(),
            operation_id: operation_id.into(),
            revision: revision.into(),
            fingerprint: fingerprint.into(),
            result_digest: crate::system::content_digest(result)?,
        }))
    }

    pub fn address(&self) -> &InputAddress {
        &self.address
    }

    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn verify(
        &self,
        key: &str,
        previous: &Checkpoint,
        next: &Checkpoint,
    ) -> Result<(Vec<ToolMediaAdmission>, ToolMediaAcceptance), Error> {
        let scope = &self.address;
        let mut context = RunContext::new(scope.thread_id.clone(), scope.run_id.clone());
        context.capabilities.insert(crate::events::RunLineage {
            root_run_id: scope.root_run_id.clone(),
            parent_run_id: None,
            node_id: None,
        });
        if key != crate::state::checkpoint_key(&scope.agent, &scope.thread_id)
            || previous.version != 1
            || next.version != 1
            || previous.revision.checked_add(1) != Some(next.revision)
            || previous.composition != next.composition
            || previous.state.execution_run_id.as_deref() != Some(scope.run_id.as_str())
            || next.state.execution_run_id.as_deref() != Some(scope.run_id.as_str())
            || previous.state.in_flight.as_ref() != Some(&self.call)
            || previous
                .state
                .pending_tools
                .front()
                .is_none_or(|call| call.id != self.call.id)
            || previous.state.tool_revision != self.revision
            || crate::tools::operation_key(&previous.state, &context, &self.call)?
                != self.operation_id
            || next.state.in_flight.is_some()
            || next.state.messages.len() != previous.state.messages.len().saturating_add(1)
            || !next.state.messages.starts_with(&previous.state.messages)
        {
            return Err(invalid(
                "terminal checkpoint does not settle original dispatch",
            ));
        }
        let result = next
            .state
            .messages
            .last()
            .ok_or_else(|| invalid("missing terminal message"))?;
        let Message::Tool {
            call_id,
            content,
            is_error: false,
        } = result
        else {
            return Err(invalid("not a successful terminal tool message"));
        };
        if call_id != &self.call.id || crate::system::content_digest(result)? != self.result_digest
        {
            return Err(invalid("terminal result identity differs"));
        }
        let output: TypedToolOutput = serde_json::from_value(content.clone())
            .map_err(|_| invalid("malformed terminal output"))?;
        if output.tool_id.as_str() != self.call.name {
            return Err(invalid("terminal tool identity differs"));
        }
        // A recall tool can legitimately return an already admitted original.
        // Prove exact prior visibility once; this is not a new publication.
        let mut retained = std::collections::BTreeMap::new();
        for message in previous
            .state
            .messages
            .iter()
            .chain(previous.state.input_progress.capture.values())
        {
            for reference in super::message_media_references(message)? {
                if retained
                    .insert(reference.id().to_owned(), reference.clone())
                    .is_some_and(|old| old != reference)
                {
                    return Err(invalid("conflicting retained original identities"));
                }
            }
        }
        let mut references = Vec::new();
        for (index, block) in output.model_output.iter().enumerate() {
            if let ContentBlock::Media { reference } = block {
                let reference: MediaReference = serde_json::from_value(
                    serde_json::to_value(reference)
                        .map_err(|_| invalid("media descriptor serialization"))?,
                )
                .map_err(|_| invalid("invalid media descriptor"))?;
                reference.validate()?;
                let origin = ToolMediaOrigin {
                    address: scope.clone(),
                    operation_id: self.operation_id.clone(),
                    call_id: self.call.id.clone(),
                    tool_name: self.call.name.clone(),
                    tool_revision: self.revision.clone(),
                    dispatch_fingerprint: self.fingerprint.clone(),
                    block_index: index as u64,
                };
                let previously_retained = retained.get(reference.id()) == Some(&reference);
                if !previously_retained && let Some(view) = reference.view() {
                    let parent = retained.get(&view.parent_id).ok_or_else(|| {
                        invalid("derived media parent not retained in prior recipient")
                    })?;
                    if crate::system::content_digest(parent)? != view.parent_descriptor_digest
                        || parent.sha256() != view.parent_sha256
                        || parent.byte_len() != view.parent_byte_len
                    {
                        return Err(invalid("derived media parent identity changed"));
                    }
                }
                references.push(ToolMediaAdmission {
                    origin: MediaSourceOrigin::Tool(origin),
                    reference,
                    previously_retained,
                });
            }
        }
        references.sort_by(|a, b| a.reference.id().cmp(b.reference.id()));
        if references.is_empty()
            || references
                .windows(2)
                .any(|p| matches!(p, [a,b] if a.reference.id()==b.reference.id()))
        {
            return Err(invalid("empty or duplicate terminal original media"));
        }
        Ok((
            references,
            ToolMediaAcceptance {
                checkpoint_revision: next.revision,
                result_digest: self.result_digest.clone(),
            },
        ))
    }
}
