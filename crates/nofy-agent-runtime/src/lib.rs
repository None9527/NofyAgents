//! Composable agent execution without application, filesystem or provider defaults.
//!
//! Hosts keep ownership of policy and side effects; the driver is shared by
//! standalone agents and the resident declarative platform. Product presets
//! use that same execution path rather than a second application loop.

pub mod admission;
pub mod agent;
pub mod artifact;
pub mod bounded_json;
pub mod coding;
pub mod compile;
pub mod composition;
pub mod context;
pub mod context_policy;
pub mod control;
mod controllers;
pub mod credentials;
pub mod driver;
#[cfg(feature = "sqlite")]
pub mod durable;
pub mod event_program;
pub mod events;
pub mod governance;
pub mod history;
pub mod hooks;
mod identity;
pub mod interjection;
pub mod lease;
pub mod mailbox;
pub mod managed;
pub mod media;
pub mod memory;
pub mod model;
pub mod model_journal;
#[cfg(feature = "network-storage")]
pub mod network_storage;
pub mod policy;
pub mod program;
pub mod prompt;
pub mod recipe;
mod reconciliation;
pub mod registry;
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub mod retention_contract;
#[cfg(feature = "rhai-guard")]
pub mod rhai_guard;
pub mod runtime_contract;
mod schema;
pub mod session_policy;
pub mod settings;
pub mod system;
pub mod tasks;
pub use identity::IdentityScheme;
pub mod state;
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub mod supervisor;
pub mod task_evidence;
pub mod tool_program;
pub mod tools;
#[cfg(feature = "workflow")]
pub mod workflow;

pub use agent::{Agent, AgentBuilder, Components, RunInput, RunOutcome};
pub use context::RunContext;
pub use interjection::{PendingInterjection, format_interjection};
pub use model::{
    CompletionInfo, InputPart, Message, Model, ModelCapabilities, ModelChunk, ModelDelta,
    ModelRequest, ModelResponse, ModelStream, ToolCall, ToolCallParseError,
};
pub use policy::{Admission, Policy};
pub use prompt::{Prompt, PromptTemplate, StaticPrompt};
pub use settings::{
    Settings, SettingsResolver, SettingsSource, StaticSettings, ToolArgumentCoercion,
};
pub use state::{Checkpoint, Checkpointer, InMemoryCheckpointer, RunState};
pub use tools::{ToolCatalog, ToolEntry, ToolSnapshot, ToolSource};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid agent composition: {0}")]
    Composition(String),
    #[error("model failed: {0}")]
    Model(String),
    #[error("model failed: {0}")]
    ModelFailure(#[from] model::ModelFailure),
    #[error("tool failed: {0}")]
    Tool(String),
    #[error("checkpoint failed: {0}")]
    Checkpoint(String),
    #[error("agent run cancelled")]
    Cancelled,
    #[error("agent run exceeded its execution budget")]
    BudgetExceeded,
    #[error("governed operation requires reconciliation: {0}")]
    GovernancePaused(serde_json::Value),
}
