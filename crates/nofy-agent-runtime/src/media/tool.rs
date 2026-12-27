//! Original-byte production is a capability of one trusted admitted tool
//! invocation. Its native checkpoint commit is the publication boundary.
use super::{
    MediaByteStream, MediaReference, MediaSourceOrigin, OriginalMediaReader, ToolMediaAcceptance,
    ToolMediaOrigin,
};
use crate::{Checkpoint, Error, Message, RunContext, ToolCall, mailbox::InputAddress};
use nofy_tool::runtime::{ContentBlock, ToolCallContext, TypedToolOutput};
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
    let scope = context
        .get::<ToolMediaScope>()
        .ok_or_else(|| invalid("no admitted original media writer"))?;
    let run = context
        .get::<RunContext>()
        .ok_or_else(|| invalid("missing original media run"))?;
    if InputAddress::for_run(&scope.address.agent, &run) != scope.address {
        return Err(invalid("writer context changed"));
    }
    scope
        .reader
        .stage_tool(scope.origin(block_index), mime, source, max_bytes)
        .await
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
    ) -> Result<
        (
            Vec<(MediaSourceOrigin, MediaReference)>,
            ToolMediaAcceptance,
        ),
        Error,
    > {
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
                references.push((MediaSourceOrigin::Tool(origin), reference));
            }
        }
        references.sort_by(|a, b| a.1.id().cmp(b.1.id()));
        if references.is_empty() || references.windows(2).any(|p| p[0].1.id() == p[1].1.id()) {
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
