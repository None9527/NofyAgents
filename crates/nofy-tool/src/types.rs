//! Shared tool description and model-facing definition types.

mod definition;
mod description;

pub use definition::{FunctionTool, ToolDefinition, ToolType};
pub use description::ToolDescription;
