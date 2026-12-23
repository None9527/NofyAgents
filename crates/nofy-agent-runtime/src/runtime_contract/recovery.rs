//! Durable reconciliation request and advisory evidence contracts.
#[cfg(feature = "workflow")]
use super::ManagedCommand;
use crate::ToolCall;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChildReconciliation {
    pub child_run_id: String,
    pub model_sequence: u64,
    pub call: ToolCall,
    pub result: serde_json::Value,
    pub is_error: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootToolReconciliation {
    pub model_sequence: u64,
    pub call: ToolCall,
    pub result: serde_json::Value,
    pub is_error: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootRecoveryTarget {
    pub run_id: String,
    pub thread_id: String,
    pub checkpoint_revision: u64,
    pub model_sequence: u64,
    pub call: ToolCall,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildRecoveryTarget {
    pub root_run_id: String,
    pub run_id: String,
    pub thread_id: String,
    pub kind: String,
    pub checkpoint_revision: u64,
    pub model_sequence: u64,
    pub call: ToolCall,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildRecoveryPage {
    pub schema_version: u32,
    pub targets: Vec<ChildRecoveryTarget>,
    pub next: Option<String>,
}

#[cfg(feature = "workflow")]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanRecoveryTarget {
    pub root_run_id: String,
    pub target_run_id: String,
    pub node_id: String,
    pub response_schema: serde_json::Value,
    /// Replace only value, then place this command inside a ManagedAction.
    pub command: ManagedCommand,
}
#[cfg(feature = "workflow")]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanRecoveryPage {
    pub schema_version: u32,
    pub targets: Vec<HumanRecoveryTarget>,
}
