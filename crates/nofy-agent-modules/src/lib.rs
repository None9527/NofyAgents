//! Declarative capabilities with explicit data, dependencies and execution.
//! No legacy agent builder, product settings, implicit discovery or UI.
pub mod bindings;
pub mod context_evidence;
pub mod media_view;
pub mod prompt;
pub mod resource_status;
pub mod rules;
#[cfg(feature = "rhai")]
pub mod scope_program;
pub mod skills;

pub mod dynamic_assembly;

pub mod task_experience;
