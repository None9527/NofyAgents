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

// Both storage authorities derive status/action availability from the same
// committed projection; only obtaining evidence and the change cursor is
// backend-specific.
impl WorkNode {
    pub fn project_status(&mut self) {
        self.status = if self.blocked_by.is_some() {
            "waiting"
        } else {
            match self.native_status.as_str() {
                "paused" => "waiting",
                "refused" | "truncated" | "abandoned" | "closed" => "failed",
                status => status,
            }
        }
        .into();
    }
    pub fn is_active_projection(&self) -> bool {
        matches!(self.status.as_str(), "queued" | "running" | "waiting")
    }
    pub fn finish_projection(
        &mut self,
        cancellation_pending: bool,
        change: Option<i64>,
    ) -> Result<(), crate::Error> {
        self.project_status();
        let active = self.is_active_projection();
        let is_root = self.run_id == self.root_run_id;
        self.cancellation_pending = active && cancellation_pending;
        self.actions.clear();
        if (is_root || self.kind == "agent") && active && !self.cancellation_pending {
            self.actions.push("cancel");
        }
        if is_root
            && self.native_status == "paused"
            && self.blocked_by.is_none()
            && !self.cancellation_pending
        {
            self.actions.push("resume");
        }
        if matches!(self.blocked_by, Some(WorkBlocker::HumanInput { .. })) {
            self.actions.push("human");
        }
        self.revision.clear();
        self.revision = crate::system::content_digest(&(&self, change))?;
        Ok(())
    }
}

pub fn reconciliation_reason<'a>(
    mut pause: &'a serde_json::Value,
    mut run: &'a str,
) -> Option<(&'static str, &'a str)> {
    loop {
        match pause.get("kind").and_then(serde_json::Value::as_str)? {
            "budget_uncertain" => return Some(("budget_uncertain", run)),
            "uncertain_tool" => return Some(("uncertain_tool", run)),
            "uncertain_hook" => return Some(("uncertain_hook", run)),
            "child_paused" | "hook_workflow_paused" => {
                run = pause
                    .get("run_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(run);
                pause = pause.get("reason")?;
            }
            _ => return None,
        }
    }
}
