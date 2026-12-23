//! Layer 4 resident server composition crate (`nofyd`).
//!
//! Assembles the pure Layer 3 [`nofy_agent_host::KernelHost`] microkernel with
//! upper-layer [`nofy_agent_host::extension::HostExtension`] plugins:
//! - [`extensions::MemoryExtension`]
//! - [`extensions::AuthoringExtension`]
//! - [`nofy_agent_eval::EvalGateExtension`]
//! - [`extensions::SessionTitleExtension`]
//! - [`extensions::KernelSdkExtension`]
//!
//! Also provides the independent [`dev_proxy`] BFF reverse proxy and
//! [`image_cli`] runtime image capture/sign subcommands.

pub mod assembly;
pub mod case_host;
pub mod dev_proxy;
pub mod extensions;
pub mod image_cli;
mod structure;

pub use assembly::{ServerBuilder, ServerOptions};
pub use nofy_agent_host::{HostError, KernelHost, Result, WORKER_STACK_BYTES};
