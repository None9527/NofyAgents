//! Dynamic tool dispatch interface and recovery metadata.

use crate::protocol::ToolId;
use async_trait::async_trait;
use futures::StreamExt;
use serde_json::Value;

use super::context::ToolCallContext;
use super::error::ToolError;
use super::tool::{ToolStream, ToolStreamItem, TypedToolOutput};

/// Object-safe dispatch contract implemented by tool routers and adapters.
#[async_trait]
pub trait ToolDispatch: Send + Sync {
    /// Pure dynamic advertisement within the current model-call scope. This
    /// is presentation only; it never grants invocation authority.
    fn should_advertise(&self, _context: &super::context::TypedExtensions) -> bool {
        true
    }

    /// Resolve the advertised or selected call schema within the admitted capabilities.
    fn scoped_parameters(
        &self,
        _context: &super::context::TypedExtensions,
        _call: Option<&Value>,
    ) -> Option<Value> {
        None
    }

    /// Declared side-effect class used by approval policies.
    fn approval_effect(&self) -> ApprovalEffect {
        ApprovalEffect::Unknown
    }

    /// Pure classification of a successful, actually dispatched read-only
    /// observation as a blocking wait on work that is still live. This is
    /// advisory feedback for a repeat policy, never authorization, accounting
    /// or permission to repeat an uncertain effect. The default makes no claim.
    fn is_live_wait_result(
        &self,
        _arguments: &Value,
        _result: &Value,
        _context: &ToolCallContext,
    ) -> bool {
        false
    }

    /// Physical operation capacity is distinct from logical tool accounting
    /// and durable resumability. A trusted passive observer can wait on work
    /// without occupying the capacity needed by that work. Legacy dispatchers
    /// preserve the original resumable/non-resumable classification.
    fn requires_operation_slot(
        &self,
        _context: &super::context::TypedExtensions,
        _arguments: &Value,
    ) -> bool {
        !self.is_resumable()
    }

    /// Optional native executor boundary, never inferred from a tool name,
    /// schema, model argument or result. A trusted dispatcher may certify
    /// this only when execution is confined to the identified workspace,
    /// pinned read-only runtime dependencies and private scratch, with no
    /// external network or credential authority. Runtime policies may use
    /// it to *request* a bounded grant, not as permission on its own.
    fn confined_workspace(&self) -> Option<ConfinedWorkspace> {
        None
    }

    /// Opt-in final-result capability. Only a pinned, read-only dispatcher
    /// may certify this contract. Successful calls must already satisfy its
    /// deterministic applicability/result verifier; a failed verifier returns
    /// a normal tool error. The runtime independently validates the schema.
    /// This is declaration metadata, never a flag supplied by tool output.
    fn direct_result_contract(&self) -> Option<DirectResultContract> {
        None
    }

    /// A pinned pure dispatcher may certify that a particular failure depends
    /// only on the admitted arguments and this immutable implementation.
    /// Deterministic negative evidence may avoid redundant execution of the
    /// same input during the current task. Transient, permission, external
    /// state, and unknown-effect failures must never opt in.
    fn deterministic_input_failure(&self, _error: &ToolError) -> bool {
        false
    }

    /// Whether this dispatch target supports durable invocation recovery.
    fn is_resumable(&self) -> bool {
        false
    }

    /// Explicitly certify that this returned error is a terminal outcome
    /// of the original invocation, not an unresolved controller or effect.
    /// Resumable tools default to preserving all errors for recovery.
    fn definitive_error(&self, _error: &ToolError) -> bool {
        false
    }

    /// Stable version key required when `is_resumable()` returns `true`.
    fn recovery_identity(&self) -> Option<String> {
        None
    }

    /// Whether committed receipts can be queried for `args` without re-execution.
    fn supports_committed_receipt(&self, _args: &Value) -> bool {
        false
    }

    /// Lookup an already-committed receipt without side effects.
    async fn committed_receipt(
        &self,
        _tool_id: ToolId,
        _args: &Value,
        _ctx: ToolCallContext,
    ) -> Result<Option<TypedToolOutput>, ToolError> {
        Ok(None)
    }

    /// Invoke a tool and return its progress-plus-terminal stream.
    async fn call(
        &self,
        tool_id: ToolId,
        args: Value,
        ctx: ToolCallContext,
    ) -> ToolStream<TypedToolOutput>;

    /// Consume progress items until the single terminal result arrives.
    async fn call_terminal(
        &self,
        tool_id: ToolId,
        args: Value,
        ctx: ToolCallContext,
    ) -> Result<TypedToolOutput, ToolError> {
        let mut stream = self.call(tool_id, args, ctx).await;
        while let Some(item) = stream.next().await {
            if let ToolStreamItem::Terminal(outcome) = item {
                return outcome;
            }
        }
        Err(ToolError::custom(
            "stream_no_terminal",
            "dispatch stream ended without a terminal item",
        ))
    }
}

/// Native executor scope for an explicit bounded approval. The identity
/// binds the effective profile, resources and implementation, and changes
/// whenever they change. Never include actual credentials in this value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfinedWorkspace {
    pub identity: String,
    pub workspace: String,
}

/// Call-local marker emitted only after the runtime's explicit compiled
/// workspace rule has admitted the invocation. A dispatcher must recheck
/// the scope before a physical effect; this marker cannot grant authority.
#[derive(Clone, Debug)]
pub struct AuthorizedConfinedWorkspace(pub String);

/// Immutable contract for a model-selected final JSON result.
#[derive(Clone, Debug, PartialEq)]
pub struct DirectResultContract {
    pub identity: String,
    pub output_schema: Value,
}

/// Side-effect classification exposed to runtime approval policies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalEffect {
    ReadOnly,
    SessionControl,
    Unknown,
}

/// Extension flag marking an invocation as a durable recovery attempt.
#[derive(Debug, Clone, Copy)]
pub struct ResumeInvocation(pub bool);

/// Stable operation key attached by the runtime for durable recovery.
#[derive(Debug, Clone)]
pub struct ToolOperation(pub String);
