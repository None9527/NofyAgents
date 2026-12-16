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

    /// Whether this dispatch target supports durable invocation recovery.
    fn is_resumable(&self) -> bool {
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
