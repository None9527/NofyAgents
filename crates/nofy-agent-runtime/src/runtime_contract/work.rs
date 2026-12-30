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

// A plan contains only the common deterministic decision. The store still
// authorizes the caller, verifies CAS, discovers the cancellation address,
// and commits the effects and receipt inside its native transaction.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) enum WorkDispatch {
    Cancel {
        native_id: String,
        resume: Option<super::ManagedAction>,
    },
    Enqueue(super::ManagedAction),
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
impl WorkControlReceipt {
    pub(crate) fn plan(
        node: &WorkNode,
        root: &str,
        scope_key: &str,
        command_id: &str,
        action: WorkAction,
    ) -> Result<(Self, WorkDispatch), crate::Error> {
        use super::{ManagedAction, RunCommand, RunControlCommand};
        let receipt = Self {
            work_id: node.work_id.clone(),
            run_id: node.run_id.clone(),
            command_id: command_id.to_owned(),
            phase: "accepted",
            cancellation_cursor: None,
            action_id: None,
        };
        let native_id = format!(
            "work-control:{}",
            crate::system::content_digest(&(scope_key, command_id))?
        );
        let managed = |command_id: String, command| ManagedAction {
            command_id,
            run_id: root.to_owned(),
            command,
        };
        let dispatch = match action {
            WorkAction::Cancel if node.actions.contains(&"cancel") => {
                let resume = (node.run_id == root
                    && node.native_status == "paused"
                    && node.kind == "workflow")
                    .then(|| managed(native_id.clone(), RunCommand::Resume));
                WorkDispatch::Cancel { native_id, resume }
            }
            WorkAction::Resume if node.actions.contains(&"resume") => {
                WorkDispatch::Enqueue(managed(native_id, RunCommand::Resume))
            }
            WorkAction::RetryModel {
                ticket: RunControlCommand::RetryModel(ticket),
            } if node.run_id == root
                && matches!(
                    node.native_status.as_str(),
                    "paused" | "failed" | "truncated"
                ) =>
            {
                WorkDispatch::Enqueue(managed(
                    ticket.command_id.clone(),
                    RunCommand::Control {
                        control: RunControlCommand::RetryModel(ticket),
                    },
                ))
            }
            #[cfg(feature = "workflow")]
            WorkAction::Human {
                workflow_path,
                expected_request,
                value,
            } if node.actions.contains(&"human") => WorkDispatch::Enqueue(managed(
                native_id,
                RunCommand::Human {
                    target_run_id: node.run_id.clone(),
                    workflow_path,
                    expected_request,
                    value,
                },
            )),
            _ => {
                return Err(crate::Error::Composition(format!(
                    "control unavailable for work in state {}",
                    node.status
                )));
            }
        };
        Ok((receipt, dispatch))
    }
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

#[cfg(all(test, any(feature = "sqlite", feature = "network-storage")))]
mod control_tests {
    use super::*;
    use crate::runtime_contract::{RunCommand, RunControlCommand};

    fn node(run: &str, kind: &str, status: &str, actions: Vec<&'static str>) -> WorkNode {
        WorkNode {
            work_id: format!("work-{run}"),
            run_id: run.into(),
            root_run_id: "root".into(),
            parent_work_id: None,
            kind: kind.into(),
            name: "main".into(),
            status: status.into(),
            native_status: status.into(),
            revision: "rev".into(),
            node_id: None,
            workflow: None,
            blocked_by: None,
            actions,
            cancellation_pending: false,
        }
    }

    #[test]
    fn cancellation_and_resume_dispatch_preserve_native_identity() {
        for (run, kind, state, resume_expected) in [
            ("root", "workflow", "paused", true),
            ("root", "agent", "paused", false),
            ("root", "workflow", "queued", false),
            ("child", "workflow", "paused", false),
        ] {
            let node = node(run, kind, state, vec!["cancel", "resume"]);
            let (receipt, dispatch) =
                WorkControlReceipt::plan(&node, "root", "work:scope", "cmd", WorkAction::Cancel)
                    .unwrap();
            let expected_id = format!(
                "work-control:{}",
                crate::system::content_digest(&("work:scope", "cmd")).unwrap()
            );
            assert_eq!(receipt.work_id, format!("work-{run}"));
            assert_eq!(receipt.run_id, run);
            assert_eq!(receipt.phase, "accepted");
            assert_eq!(receipt.command_id, "cmd");
            assert!(receipt.cancellation_cursor.is_none());
            assert!(receipt.action_id.is_none());
            let WorkDispatch::Cancel { native_id, resume } = dispatch else {
                panic!("wrong plan")
            };
            assert_eq!(native_id, expected_id);
            assert_eq!(resume.is_some(), resume_expected);
            if let Some(action) = resume {
                assert_eq!(action.command_id, expected_id);
                assert_eq!(action.run_id, "root");
                assert!(matches!(action.command, RunCommand::Resume));
            }
            let (_, WorkDispatch::Enqueue(action)) =
                WorkControlReceipt::plan(&node, "root", "work:scope", "cmd", WorkAction::Resume)
                    .unwrap()
            else {
                panic!("wrong resume plan")
            };
            assert_eq!(action.command_id, expected_id);
            assert_eq!(action.run_id, "root");
            assert!(matches!(action.command, RunCommand::Resume));
        }
    }

    #[test]
    fn retry_uses_original_ticket_and_rejects_unavailable_controls() {
        let retry = crate::governance::ModelRetryCommand {
            command_id: "original-retry-command".into(),
            ticket: crate::governance::ModelRetryTicket {
                thread_id: "thread".into(),
                run_id: "root".into(),
                operation_id: "operation".into(),
                operation_scope: None,
                request_fingerprint: "fingerprint".into(),
                generation: 3,
            },
        };
        for state in ["paused", "failed", "truncated", "running", "completed"] {
            for run in ["root", "child"] {
                let node = node(run, "agent", state, vec![]);
                let outcome = WorkControlReceipt::plan(
                    &node,
                    "root",
                    "work:scope",
                    "cmd",
                    WorkAction::RetryModel {
                        ticket: RunControlCommand::RetryModel(retry.clone()),
                    },
                );
                if run == "root" && matches!(state, "paused" | "failed" | "truncated") {
                    let (_, WorkDispatch::Enqueue(action)) = outcome.unwrap() else {
                        panic!("wrong retry")
                    };
                    assert_eq!(action.command_id, retry.command_id);
                    assert_eq!(action.run_id, "root");
                    let RunCommand::Control {
                        control: RunControlCommand::RetryModel(actual),
                    } = action.command
                    else {
                        panic!("wrong command")
                    };
                    assert_eq!(actual, retry);
                } else {
                    assert!(matches!(outcome, Err(crate::Error::Composition(_))));
                }
                for action in [WorkAction::Cancel, WorkAction::Resume] {
                    assert!(matches!(
                        WorkControlReceipt::plan(&node, "root", "work:scope", "cmd", action),
                        Err(crate::Error::Composition(_))
                    ));
                }
            }
        }
    }

    #[cfg(feature = "workflow")]
    #[test]
    fn human_plan_preserves_target_and_payload() {
        use serde_json::json;
        let node = node("child", "workflow_human", "waiting", vec!["human"]);
        let request = json!({"expected": "exact"});
        let value = json!([1, {"answer": true}]);
        let (_, WorkDispatch::Enqueue(action)) = WorkControlReceipt::plan(
            &node,
            "root",
            "work:scope",
            "cmd",
            WorkAction::Human {
                workflow_path: vec![],
                expected_request: request.clone(),
                value: value.clone(),
            },
        )
        .unwrap() else {
            panic!("wrong human plan")
        };
        assert_eq!(action.run_id, "root");
        let RunCommand::Human {
            target_run_id,
            workflow_path,
            expected_request,
            value: actual_value,
        } = action.command
        else {
            panic!("wrong command")
        };
        assert_eq!(target_run_id, "child");
        assert!(workflow_path.is_empty());
        assert_eq!(expected_request, request);
        assert_eq!(actual_value, value);
    }
}
