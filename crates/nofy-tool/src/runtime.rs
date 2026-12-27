//! Core tool execution, dispatch, streaming, and call-context contracts.

pub mod context;
pub mod dispatch;
pub mod error;
pub mod render;
pub mod tool;

pub use crate::protocol::{StreamingSpec, ToolCallId, ToolCapabilities, ToolId, ToolScope};
pub use context::{
    Cancellation, Cwd, ListToolsContext, SessionContext, ToolCallContext, TypedExtensions,
};
pub use dispatch::{ApprovalEffect, ResumeInvocation, ToolDispatch, ToolOperation};
pub use error::{ToolError, ToolErrorKind};
pub use render::{ToolOutput, extract_content_blocks};
pub use tool::{
    ContentBlock, MediaReferenceDescriptor, MediaViewProvenance, MediaViewTransform, Tool, ToolDyn,
    ToolProgress, ToolStream, ToolStreamItem, TypedToolOutput, terminal_only, with_progress,
};
