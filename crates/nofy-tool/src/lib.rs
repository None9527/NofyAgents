//! Unified tool schema definitions, protocol identifiers/capabilities, and
//! execution/dispatch runtime contracts.

#![forbid(unsafe_code)]

pub mod protocol;
pub mod runtime;
pub mod types;

pub use protocol::{IdError, StreamingSpec, ToolCallId, ToolCapabilities, ToolId, ToolScope};
pub use runtime::{
    ApprovalEffect, Cancellation, ContentBlock, Cwd, ListToolsContext, ResumeInvocation,
    SessionContext, Tool, ToolCallContext, ToolDispatch, ToolDyn, ToolError, ToolErrorKind,
    ToolOperation, ToolOutput, ToolProgress, ToolStream, ToolStreamItem, TypedExtensions,
    TypedToolOutput, context, dispatch, error, extract_content_blocks, render, terminal_only, tool,
    with_progress,
};
pub use types::{FunctionTool, ToolDefinition, ToolDescription, ToolType};
