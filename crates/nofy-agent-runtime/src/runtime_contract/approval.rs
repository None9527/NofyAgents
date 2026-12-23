//! Approval contracts; proposal/acceptance authority lives in the backend.
use crate::ToolCall;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub run_id: String,
    pub thread_id: String,
    pub step: usize,
    pub call: ToolCall,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingApproval {
    #[serde(flatten)]
    pub request: ApprovalRequest,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub can_allow_for_session: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    #[serde(rename = "ask", alias = "build")]
    Build,
    #[serde(rename = "auto", alias = "guarded")]
    Guarded,
    #[serde(rename = "full_access", alias = "yolo")]
    Yolo,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalScope {
    #[default]
    Once,
    Root,
    Thread,
    Session,
}
impl ApprovalScope {
    pub fn name(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Root => "root",
            Self::Thread => "thread",
            Self::Session => "session",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalGrant {
    pub protocol: String,
    pub grant_id: String,
    pub scope: String,
    pub anchor: String,
    pub policy_id: String,
    pub rule_key: String,
    pub summary: Value,
    pub source_approval: String,
    pub allow: bool,
    pub revision: u64,
    pub active: bool,
    pub created_at_ms: u64,
    pub revoke_command_id: Option<String>,
}
