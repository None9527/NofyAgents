//! Upper-layer services composed onto [`nofy_agent_host::KernelHost`] strictly via
//! [`nofy_agent_host::extension::HostExtension`].

pub mod authoring;
pub mod memory;
pub mod session_titles;
pub mod work_sdk;

pub use authoring::AuthoringExtension;
pub use memory::MemoryExtension;
pub use session_titles::SessionTitleExtension;
pub use work_sdk::WorkAndSdkExtension;
