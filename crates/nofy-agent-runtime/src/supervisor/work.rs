//! Read-only tree projection view over unified runs, `ChildWork` (`agent_runtime_children`),
//! and unified `RunCommand` (`agent_runtime_commands`).
use super::*;
use crate::runtime_contract::WorkCallerProof;
#[cfg(feature = "sqlite")]
mod changes;
#[cfg(feature = "sqlite")]
mod ownership;
#[cfg(feature = "sqlite")]
mod sqlite;
pub use crate::runtime_contract::{SessionWorkPage, WorkAdmission, WorkChange, WorkChanges};
#[cfg(feature = "sqlite")]
use sqlite::{check_work_caller, root_node};

/// Proof that an embedded tool is acting from the currently fenced root.
#[derive(Clone)]
pub struct WorkCaller(SupervisedIdentity);

impl WorkCaller {
    pub fn from_context(context: &RunContext) -> Option<Self> {
        let identity = context.capabilities.get::<SupervisedIdentity>()?;
        (identity.run_id == context.run_id).then(|| Self((*identity).clone()))
    }

    pub fn run_id(&self) -> &str {
        &self.0.run_id
    }

    pub fn into_proof(self) -> WorkCallerProof<Lease> {
        WorkCallerProof {
            root_run_id: self.0.run_id,
            lease: self.0.lease,
        }
    }
}

#[cfg(feature = "sqlite")]
pub(in crate::supervisor) use ownership::persisted_work_parent;
pub(in crate::supervisor) type WorkOwnership = crate::runtime_contract::OwnedWorkAdmission<Lease>;

pub use crate::runtime_contract::{
    WorkAction, WorkBlocker, WorkCommand, WorkControlReceipt, WorkNode, WorkPage,
};

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::sqlite::finish_node;
    use super::*;
    use crate::mailbox::InputAddress;
    use crate::system::content_digest;
    use serde_json::json;

    #[tokio::test]
    async fn terminal_work_does_not_report_a_pending_cancellation() {
        let state = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&state.path().join("runtime.sqlite")).unwrap();
        store
            .transaction(|tx| {
                let address = InputAddress {
                    root_run_id: "workflow".into(),
                    run_id: "workflow".into(),
                    thread_id: "thread".into(),
                    agent: "workflow".into(),
                };
                let key = address.key()?;
                tx.execute(
                    "INSERT INTO agent_runtime_commands(scope, command_id, run_id, kind, address, acknowledged, digest, payload)
                     VALUES(?1, 'cancel', 'workflow', 'cancel', ?1, 0, '', '{}')",
                    [key],
                )
                .map_err(db_error)?;
                let mut work = WorkNode {
                    work_id: "work".into(),
                    run_id: address.run_id,
                    root_run_id: address.root_run_id,
                    parent_work_id: None,
                    kind: "workflow".into(),
                    name: "workflow".into(),
                    status: String::new(),
                    native_status: "running".into(),
                    revision: String::new(),
                    node_id: None,
                    workflow: None,
                    blocked_by: None,
                    actions: Vec::new(),
                    cancellation_pending: false,
                };
                finish_node(tx, &mut work)?;
                assert!(work.cancellation_pending);

                work.native_status = "cancelled".into();
                finish_node(tx, &mut work)?;
                assert_eq!(work.status, "cancelled");
                assert!(!work.cancellation_pending);
                assert!(work.actions.is_empty());
                Ok(())
            })
            .await
            .unwrap();
    }

    #[test]
    fn nested_reconciliation_reports_the_owning_run() {
        let pause = json!({
            "kind": "hook_workflow_paused",
            "run_id": "workflow",
            "reason": {
                "kind": "child_paused",
                "run_id": "child",
                "reason": { "kind": "budget_uncertain", "operation_id": "original-call" }
            }
        });
        assert_eq!(
            crate::runtime_contract::reconciliation_reason(&pause, "root"),
            Some(("budget_uncertain", "child"))
        );
        assert_eq!(
            crate::runtime_contract::reconciliation_reason(&json!({"kind": "approval"}), "root"),
            None
        );
    }

    #[tokio::test]
    async fn reconciliation_blocked_paused_root_hides_and_rejects_resume() {
        let state = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&state.path().join("runtime.sqlite")).unwrap();

        let release = content_digest(&"rel").unwrap();
        let managed_row = |run_id: &str| {
            let req = jobs::ManagedRunRequest {
                approval_mode: None,
                run_id: run_id.into(),
                thread_id: run_id.into(),
                system: "sys".into(),
                release: release.clone(),
                program: "agent-program".into(),
                input: None,
                parameters: None,
            };
            (
                content_digest(&req).unwrap(),
                serde_json::to_string(&req).unwrap(),
            )
        };

        for reason in ["budget_uncertain", "uncertain_tool", "uncertain_hook"] {
            let run_id = format!("root-{reason}");
            let (managed_digest, managed) = managed_row(&run_id);
            let run_payload = json!({
                "status": "paused",
                "snapshot": { "program": { "kind": "agent" } },
                "outcome": {
                    "Paused": {
                        "reason": { "kind": reason, "operation_id": "op-1" }
                    }
                }
            })
            .to_string();
            let run_id_tx = run_id.clone();
            store
                .transaction(move |tx| {
                    tx.execute(
                        "INSERT INTO agent_runtime_jobs(run_id, thread_key, digest, payload, status, managed_digest, managed_payload)
                         VALUES(?1, ?1, ?2, '{}', 'waiting', ?2, ?3)",
                        params![run_id_tx, managed_digest, managed],
                    )
                    .map_err(db_error)?;
                    tx.execute(
                        "INSERT INTO agent_runtime_runs(id, thread_key, payload) VALUES(?1, ?1, ?2)",
                        params![run_id_tx, run_payload],
                    )
                    .map_err(db_error)?;
                    Ok(())
                })
                .await
                .unwrap();

            let node = store
                .work_inspect(&run_id, &run_id)
                .await
                .unwrap()
                .expect("managed paused root must be inspectable");
            assert_eq!(node.status, "waiting");
            assert!(
                matches!(
                    node.blocked_by,
                    Some(WorkBlocker::Reconciliation {
                        run_id: ref blocker_run,
                        reason: actual_reason,
                    }) if blocker_run == &run_id && actual_reason == reason
                ),
                "expected reconciliation blocker for {reason}"
            );
            assert!(
                !node.actions.contains(&"resume"),
                "reconciliation-blocked root must not advertise resume for {reason}"
            );
            assert!(node.actions.contains(&"cancel"));

            let control = store
                .control_work(
                    "scope",
                    &run_id,
                    WorkCommand {
                        work_id: run_id.clone(),
                        command_id: format!("resume-{reason}"),
                        expected_revision: node.revision.clone(),
                        action: WorkAction::Resume,
                    },
                    None,
                )
                .await;
            assert!(
                matches!(control, Err(Error::Composition(ref msg)) if msg.contains("control unavailable")),
                "control_work(Resume) must fail for reconciliation-blocked root ({reason}): {control:?}"
            );
        }

        // Non-reconciliation paused roots continue to expose and accept resume.
        let resumable_id = "root-resumable".to_string();
        let (managed_digest, managed) = managed_row(&resumable_id);
        let run_payload = json!({
            "status": "paused",
            "snapshot": { "program": { "kind": "agent" } },
            "outcome": {
                "Paused": {
                    "reason": { "kind": "manual" }
                }
            }
        })
        .to_string();
        let resumable_tx = resumable_id.clone();
        store
            .transaction(move |tx| {
                tx.execute(
                    "INSERT INTO agent_runtime_jobs(run_id, thread_key, digest, payload, status, managed_digest, managed_payload)
                     VALUES(?1, ?1, ?2, '{}', 'waiting', ?2, ?3)",
                    params![resumable_tx, managed_digest, managed],
                )
                .map_err(db_error)?;
                tx.execute(
                    "INSERT INTO agent_runtime_runs(id, thread_key, payload) VALUES(?1, ?1, ?2)",
                    params![resumable_tx, run_payload],
                )
                .map_err(db_error)?;
                Ok(())
            })
            .await
            .unwrap();

        let node = store
            .work_inspect(&resumable_id, &resumable_id)
            .await
            .unwrap()
            .unwrap();
        assert!(node.blocked_by.is_none());
        assert!(node.actions.contains(&"resume"));
        store
            .control_work(
                "scope",
                &resumable_id,
                WorkCommand {
                    work_id: resumable_id.clone(),
                    command_id: "resume-ok".into(),
                    expected_revision: node.revision,
                    action: WorkAction::Resume,
                },
                None,
            )
            .await
            .unwrap();
    }
}
