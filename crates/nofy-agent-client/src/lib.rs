//! Shared `nofy.kernel/v2` operation contract, capability-filtered engine,
//! authenticated HTTP transport, and SSE stream client.

mod contract;
mod operations;
mod sse;
mod toolset;
mod transport;

pub use contract::*;
pub use operations::{Engine, refs_from_input};
pub use sse::{SseFrame, SseStream};
pub use toolset::OperationView;
pub use transport::{KernelClient, Native};
