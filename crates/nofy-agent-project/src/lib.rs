//! Source manipulation is pure data work. Runtime actions belong to the kernel.
mod codec;
mod edit;
mod executables;
mod files;
mod patch;
mod render;
pub mod repository;
mod store;
mod template;
pub use codec::*;
pub use edit::{FactoryKinds, agent_names, import_modules};
pub use executables::{EXECUTABLE_DECLARATION, ExecutableOrigin, host_records_executable_bit};
pub use files::{archive_info, complete, load_directory, pack, pack_to, write_directory};
use nofy_fs::durable::sync_directory;
pub use patch::patch;
pub use render::{build, build_document, inspect};
pub use store::{ProjectStore, ProjectView, TemplateRegistry};
pub use template::package_template;
