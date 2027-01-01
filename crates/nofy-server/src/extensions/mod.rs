//! Upper-layer services composed onto [`nofy_agent_host::KernelHost`] strictly via
//! [`nofy_agent_host::extension::HostExtension`].

pub mod authoring;
pub mod kernel_sdk;
#[cfg(feature = "memory")]
pub mod memory;
pub mod session_titles;

pub use authoring::AuthoringExtension;
pub use kernel_sdk::{
    BackgroundTargetConfig, BuildTargetConfig, CampaignBudgetEnvelope, EvolutionCampaign,
    EvolutionProfile, ExplicitBackgroundTarget, KernelSdkConfig, KernelSdkExtension,
};
#[cfg(feature = "memory")]
pub use memory::MemoryExtension;
pub use session_titles::SessionTitleExtension;
