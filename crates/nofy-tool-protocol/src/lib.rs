//! Core tool identities and declared capability descriptors.

#![forbid(unsafe_code)]

mod capabilities;
mod ids;

pub use capabilities::{StreamingSpec, ToolCapabilities, ToolScope};
pub use ids::{IdError, ToolCallId, ToolId};
