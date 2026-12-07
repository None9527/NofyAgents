//! Core tool execution, dispatch, streaming, and call-context contracts.

#![forbid(unsafe_code)]

pub mod context;
pub mod dispatch;
pub mod error;
pub mod render;
pub mod tool;

pub use context::{
    Cancellation, Cwd, ListToolsContext, SessionContext, ToolCallContext, TypedExtensions,
};
pub use dispatch::{ResumeInvocation, ToolDispatch};
pub use error::{ToolError, ToolErrorKind};
pub use nofy_tool_protocol::{StreamingSpec, ToolCallId, ToolCapabilities, ToolId, ToolScope};
pub use render::{ToolOutput, extract_content_blocks};
pub use tool::{
    ContentBlock, Tool, ToolDyn, ToolProgress, ToolStream, ToolStreamItem, TypedToolOutput,
    terminal_only, with_progress,
};
