//! Shared tool description and model-facing definition types.

#![forbid(unsafe_code)]

mod definition;
mod types;

pub use definition::{FunctionTool, ToolDefinition, ToolType};
pub use types::ToolDescription;
