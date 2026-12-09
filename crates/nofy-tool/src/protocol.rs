//! Core tool identities and declared capability descriptors.

mod capabilities;
mod ids;

pub use capabilities::{StreamingSpec, ToolCapabilities, ToolScope};
pub use ids::{IdError, ToolCallId, ToolId};
