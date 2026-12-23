//! Work tree query and control records.
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkBlocker {
    Approval {
        run_id: String,
        call_id: String,
    },
    HumanInput {
        run_id: String,
    },
    BudgetExceeded {
        run_id: String,
    },
    Reconciliation {
        run_id: String,
        reason: &'static str,
    },
}

#[derive(Serialize)]
pub struct WorkNode {
    pub work_id: String,
    pub run_id: String,
    pub root_run_id: String,
    pub parent_work_id: Option<String>,
    pub kind: String,
    pub name: String,
    pub status: String,
    pub native_status: String,
    pub revision: String,
    pub node_id: Option<String>,
    pub workflow: Option<crate::registry::ModuleRef>,
    pub blocked_by: Option<WorkBlocker>,
    pub actions: Vec<&'static str>,
    pub cancellation_pending: bool,
}

#[derive(Serialize)]
pub struct WorkPage {
    pub protocol: &'static str,
    pub root: WorkNode,
    pub items: Vec<WorkNode>,
    pub next_cursor: Option<String>,
    pub watermark: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkAction {
    Cancel,
    Resume,
    RetryModel {
        ticket: super::RunControlCommand,
    },
    #[cfg(feature = "workflow")]
    Human {
        #[serde(default)]
        workflow_path: Vec<crate::registry::ModuleRef>,
        expected_request: serde_json::Value,
        value: serde_json::Value,
    },
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkCommand {
    pub work_id: String,
    pub command_id: String,
    pub expected_revision: String,
    pub action: WorkAction,
}

#[derive(Serialize)]
pub struct WorkControlReceipt {
    pub work_id: String,
    pub run_id: String,
    pub command_id: String,
    pub phase: &'static str,
    pub cancellation_cursor: Option<String>,
    pub action_id: Option<String>,
}

#[derive(Serialize)]
pub struct WorkChange {
    pub cursor: String,
    pub work_id: String,
    pub root_run_id: String,
    pub kind: String,
    pub native_status: Option<String>,
}

#[derive(Serialize)]
pub struct WorkChanges {
    pub changes: Vec<WorkChange>,
    pub watermark: String,
    pub more: bool,
}

#[derive(Serialize)]
pub struct SessionWorkPage {
    pub session_id: String,
    pub items: Vec<WorkNode>,
    pub next_cursor: Option<String>,
    pub watermark: String,
}

#[derive(Serialize)]
pub struct WorkAdmission {
    pub work_id: String,
    pub run_id: String,
    pub session_id: String,
    pub parent_work_id: String,
    pub command_id: String,
    pub release: String,
    pub program: String,
    pub kind: String,
    pub sequence: u64,
}
