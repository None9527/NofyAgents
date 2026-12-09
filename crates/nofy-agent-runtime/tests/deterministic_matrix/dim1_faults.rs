//! Dimension 1 (24 cases): State Transitions × Fault Injection
//! `{Queued, Running, Waiting(Approval), Waiting(HumanInput), Waiting(BudgetExceeded), Waiting(Reconciliation)}`
//! × `{crash_before_commit, crash_after_commit_before_ack, lease_expiry_preemption, idempotent_replay}`.

use super::harness::*;
use nofy_agent_runtime::{
    governance::BudgetLimits,
    program::CompiledProgram,
    supervisor::{
        ApprovalScope, RootToolReconciliation, RunSupervisor,
        jobs::{JobStatus, ManagedAction, ProgramSubmission, RunCommand},
    },
    *,
};
use serde_json::json;
use std::sync::{Arc, atomic::Ordering};
use std::time::Duration;
use tokio::sync::Notify;

// =========================================================================
// 1. Queued × {4 fault modes}
// =========================================================================

#[tokio::test]
async fn dim1_01_queued_crash_before_commit() {
    let mut env = MatrixEnv::new();
    let model = ScriptedModel::new("m1", false, vec![ModelAction::Reply("queued-ok".into())]);
    env.register_model("model.m1", model.clone());
    let cp = env.control_plane();
    let (_, sys) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("s", "model.m1", None, false, None),
            None,
            "apply-1",
        )
        .await;
    let prog = sys.program("chat").unwrap();
    env.supervisor
        .submit_program(
            ProgramSubmission::for_program(prog, "t1", "r1", Some(text_input("hi"))).unwrap(),
        )
        .await
        .unwrap();
    assert!(matches!(
        env.store.execution_job("r1").await.unwrap().unwrap().status,
        JobStatus::Queued
    ));

    let sql = env.raw_sql();
    sql.execute_batch("CREATE TRIGGER fail_before_cp BEFORE INSERT ON agent_runtime_checkpoints BEGIN SELECT RAISE(ABORT, 'crash before commit'); END;").unwrap();
    assert!(
        env.supervisor
            .execute_submitted(&env.registry, "r1")
            .await
            .is_err()
    );
    assert!(
        env.store
            .load(&prog.checkpoint_key("t1"))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(model.call_count(), 0);

    sql.execute_batch("DROP TRIGGER fail_before_cp").unwrap();
    let outcome = env
        .supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(outcome, RunOutcome::Completed { output, .. } if output == "queued-ok"));
    assert_eq!(model.call_count(), 1);
    assert!(matches!(
        env.store.execution_job("r1").await.unwrap().unwrap().status,
        JobStatus::Closed
    ));
}

#[tokio::test]
async fn dim1_02_queued_crash_after_commit_before_ack() {
    let mut env = MatrixEnv::new();
    let model = ScriptedModel::new("m1", false, vec![ModelAction::Reply("ack-ok".into())]);
    env.register_model("model.m1", model.clone());
    let cp = env.control_plane();
    let (_, sys) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("s", "model.m1", None, false, None),
            None,
            "apply-1",
        )
        .await;
    let prog = sys.program("chat").unwrap();
    env.supervisor
        .submit_program(
            ProgramSubmission::for_program(prog, "t1", "r1", Some(text_input("once"))).unwrap(),
        )
        .await
        .unwrap();

    let sql = env.raw_sql();
    sql.execute_batch("CREATE TRIGGER fail_ack BEFORE UPDATE OF status ON agent_runtime_jobs WHEN NEW.run_id='r1' AND NEW.status='running' BEGIN SELECT RAISE(ABORT, 'crash after commit before ack'); END;").unwrap();
    assert!(
        env.supervisor
            .execute_submitted(&env.registry, "r1")
            .await
            .is_err()
    );
    // Initial checkpoint committed, zero model calls yet.
    assert!(
        env.store
            .load(&prog.checkpoint_key("t1"))
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(model.call_count(), 0);

    sql.execute_batch("DROP TRIGGER fail_ack").unwrap();
    let outcome = env
        .supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(outcome, RunOutcome::Completed { output, .. } if output == "ack-ok"));
    // Initial user message committed exactly once.
    let req = &model.requests()[0];
    let user_msgs = req
        .messages
        .iter()
        .filter(|m| matches!(m, Message::User { .. }))
        .count();
    assert_eq!(user_msgs, 1);
}

#[tokio::test]
async fn dim1_03_queued_lease_expiry_preemption() {
    let mut env = MatrixEnv::new();
    let model = ScriptedModel::new("m1", false, vec![ModelAction::Reply("preempted-ok".into())]);
    env.register_model("model.m1", model.clone());
    let cp = env.control_plane();
    let (_, sys) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("s", "model.m1", None, false, None),
            None,
            "apply-1",
        )
        .await;
    let prog = sys.program("chat").unwrap();
    env.supervisor
        .submit_program(
            ProgramSubmission::for_program(prog, "t1", "r1", Some(text_input("go"))).unwrap(),
        )
        .await
        .unwrap();

    // Worker 1 holds the lease while job is still Queued.
    let stale_lease = env
        .store
        .acquire(
            prog.checkpoint_key("t1"),
            "worker-1",
            Duration::from_millis(500),
        )
        .await
        .unwrap();
    // Before TTL expires, second acquire fails.
    assert!(
        env.store
            .acquire(
                prog.checkpoint_key("t1"),
                "worker-2",
                Duration::from_millis(500)
            )
            .await
            .is_err()
    );
    // Advance SimClock past TTL -> Worker 2 preempts cleanly and runs the job.
    env.clock.advance_ms(600);
    let outcome = env
        .supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(outcome, RunOutcome::Completed { output, .. } if output == "preempted-ok"));
    // Stale worker cannot renew or release the superseded lease.
    assert!(
        env.store
            .renew(&stale_lease, Duration::from_millis(500))
            .await
            .is_err()
    );
    assert_eq!(model.call_count(), 1);
}

#[tokio::test]
async fn dim1_04_queued_idempotent_replay() {
    let mut env = MatrixEnv::new();
    let model = ScriptedModel::new("m1", false, vec![ModelAction::Reply("replay-ok".into())]);
    env.register_model("model.m1", model.clone());
    let cp = env.control_plane();
    let (_, sys) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("s", "model.m1", None, false, None),
            None,
            "apply-1",
        )
        .await;
    let prog = sys.program("chat").unwrap();
    let sub = ProgramSubmission::for_program(prog, "t1", "r1", Some(text_input("idem"))).unwrap();

    let first = env.supervisor.submit_program(sub.clone()).await.unwrap();
    let second = env.supervisor.submit_program(sub).await.unwrap();
    assert_eq!(first.sequence, second.sequence);
    assert_eq!(first.digest, second.digest);

    let out1 = env
        .supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap()
        .unwrap();
    let out2 = env
        .supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(out1, RunOutcome::Completed { ref output, .. } if output == "replay-ok"));
    assert!(matches!(out2, RunOutcome::Completed { ref output, .. } if output == "replay-ok"));
    assert_eq!(model.call_count(), 1);
}

// =========================================================================
// 2. Running × {4 fault modes}
// =========================================================================

#[tokio::test]
async fn dim1_05_running_crash_before_commit() {
    let mut env = MatrixEnv::new();
    let (tool, calls) = CountingTool::instant("effect");
    let model = ScriptedModel::new(
        "m1",
        false,
        vec![
            ModelAction::ToolCalls(vec![call("c1", "effect", json!({"v": 1}))]),
            ModelAction::Reply("done".into()),
        ],
    );
    env.register_model("model.m1", model.clone());
    env.register_tool("tool.effect", tool);
    let cp = env.control_plane();
    let (_, sys) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("s", "model.m1", Some("tool.effect"), false, None),
            None,
            "apply-1",
        )
        .await;
    let prog = sys.program("chat").unwrap();

    // Inject FailBeforeCommit when saving the model's pending tool-call checkpoint.
    let faulty = FaultInjectingCheckpointer::new(
        Arc::new(env.store.clone()),
        FaultMode::FailBeforeCommitWhen(Arc::new(|cp| !cp.state.pending_tools.is_empty())),
    );
    let err = prog
        .agent
        .clone()
        .with_checkpointer(faulty.clone())
        .invoke(RunInput::new("run"), RunContext::new("t1", "r1"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("crash before commit"), "{err}");
    assert_eq!(faulty.injected_faults(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Clear fault and resume; model replays step 1 cleanly, tool executes once.
    faulty.clear_fault();
    model
        .actions
        .lock()
        .unwrap()
        .push_front(ModelAction::ToolCalls(vec![call(
            "c1",
            "effect",
            json!({"v": 1}),
        )]));
    let out = prog
        .agent
        .clone()
        .with_checkpointer(faulty)
        .invoke(RunInput::resume(), RunContext::new("t1", "r1"))
        .await
        .unwrap();
    assert!(matches!(out, RunOutcome::Completed { output, .. } if output == "done"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dim1_06_running_crash_after_commit_before_ack() {
    let mut env = MatrixEnv::new();
    let (tool, calls) = CountingTool::instant("effect");
    let model = ScriptedModel::new(
        "m1",
        false,
        vec![
            ModelAction::ToolCalls(vec![call("c1", "effect", json!({"v": 2}))]),
            ModelAction::Reply("recovered".into()),
        ],
    );
    env.register_model("model.m1", model.clone());
    env.register_tool("tool.effect", tool);
    let cp = env.control_plane();
    let (_, sys) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("s", "model.m1", Some("tool.effect"), false, None),
            None,
            "apply-1",
        )
        .await;
    let prog = sys.program("chat").unwrap();

    // Inject FailAfterCommitBeforeAck when saving the checkpoint containing the tool result.
    let faulty = FaultInjectingCheckpointer::new(
        Arc::new(env.store.clone()),
        FaultMode::FailAfterCommitBeforeAckWhen(Arc::new(|cp| {
            cp.state
                .messages
                .iter()
                .any(|m| matches!(m, Message::Tool { .. }))
        })),
    );
    let err = prog
        .agent
        .clone()
        .with_checkpointer(faulty.clone())
        .invoke(RunInput::new("run"), RunContext::new("t1", "r1"))
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("crash after commit before ack"),
        "{err}"
    );
    assert_eq!(faulty.injected_faults(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(faulty.committed_saves() >= 3);

    // Clear fault and resume: committed tool result is replayed, NOT re-executed.
    faulty.clear_fault();
    let out = prog
        .agent
        .clone()
        .with_checkpointer(faulty)
        .invoke(RunInput::resume(), RunContext::new("t1", "r1"))
        .await
        .unwrap();
    assert!(matches!(out, RunOutcome::Completed { output, .. } if output == "recovered"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dim1_07_running_lease_expiry_preemption() {
    let mut env = MatrixEnv::new();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let model = ScriptedModel::new(
        "m1",
        false,
        vec![
            ModelAction::GateThenReply {
                entered: entered.clone(),
                release: release.clone(),
                output: "stale-worker".into(),
            },
            ModelAction::Reply("successor-worker".into()),
        ],
    );
    env.register_model("model.m1", model.clone());
    let cp = env.control_plane();
    let (_, sys) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("s", "model.m1", None, false, None),
            None,
            "apply-1",
        )
        .await;
    let prog = sys.program("chat").unwrap();
    env.supervisor
        .submit_program(
            ProgramSubmission::for_program(prog, "t1", "r1", Some(text_input("work"))).unwrap(),
        )
        .await
        .unwrap();

    // Start worker 1 with a short TTL and freeze it inside model call.
    let store1 = env.store.clone();
    let reg1 = env.registry.clone();
    let worker1 = tokio::spawn(async move {
        RunSupervisor::new(store1)
            .with_lease_ttl(Duration::from_millis(500))
            .unwrap()
            .execute_submitted(&reg1, "r1")
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();

    // Advance SimClock far past lease TTL so worker 1's lease expires immediately.
    env.clock.advance_ms(5_000);
    // Worker 2 preempts the lease and finishes cleanly.
    let out2 = env
        .supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(out2, RunOutcome::Completed { output, .. } if output == "successor-worker"));

    // Release worker 1; it must observe lease loss and not corrupt closed state.
    release.notify_waiters();
    let res1 = tokio::time::timeout(Duration::from_secs(5), worker1)
        .await
        .unwrap()
        .unwrap();
    assert!(
        res1.is_err(),
        "stale worker must fail after lease loss: {res1:?}"
    );
    assert!(matches!(
        env.store.execution_job("r1").await.unwrap().unwrap().status,
        JobStatus::Closed
    ));
}

#[tokio::test]
async fn dim1_08_running_idempotent_replay() {
    let mut env = MatrixEnv::new();
    let (tool, calls) = CountingTool::instant("effect");
    let model = ScriptedModel::new(
        "m1",
        false,
        vec![
            ModelAction::ToolCalls(vec![call("c1", "effect", json!({}))]),
            ModelAction::Reply("finished".into()),
        ],
    );
    env.register_model("model.m1", model.clone());
    env.register_tool("tool.effect", tool);
    let cp = env.control_plane();
    let (_, sys) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("s", "model.m1", Some("tool.effect"), false, None),
            None,
            "apply-1",
        )
        .await;
    let prog = sys.program("chat").unwrap();
    let sub = ProgramSubmission::for_program(prog, "t1", "r1", Some(text_input("do"))).unwrap();
    env.supervisor.submit_program(sub).await.unwrap();

    let first = env
        .supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap()
        .unwrap();
    let replay = env
        .supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(first, RunOutcome::Completed { ref output, .. } if output == "finished"));
    assert!(matches!(replay, RunOutcome::Completed { ref output, .. } if output == "finished"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(model.call_count(), 2);
}

// =========================================================================
// 3. Waiting(Approval) × {4 fault modes}
// =========================================================================

async fn setup_waiting_approval(
    env: &mut MatrixEnv,
) -> (
    Arc<ScriptedModel>,
    Arc<std::sync::atomic::AtomicUsize>,
    CompiledProgram,
) {
    let (tool, calls) = CountingTool::instant("effect");
    let model = ScriptedModel::new(
        "m1",
        false,
        vec![
            ModelAction::ToolCalls(vec![call("c1", "effect", json!({"x": 1}))]),
            ModelAction::Reply("approved-done".into()),
        ],
    );
    env.register_model("model.m1", model.clone());
    env.register_tool("tool.effect", tool);
    let cp = env.control_plane();
    let (_, sys) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("s", "model.m1", Some("tool.effect"), true, None),
            None,
            "apply-1",
        )
        .await;
    let prog = sys.program("chat").unwrap().clone();
    env.supervisor
        .submit_program(
            ProgramSubmission::for_program(&prog, "t1", "r1", Some(text_input("ask"))).unwrap(),
        )
        .await
        .unwrap();
    let paused = env
        .supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(paused, RunOutcome::Paused { .. }));
    assert!(matches!(
        env.store.execution_job("r1").await.unwrap().unwrap().status,
        JobStatus::Waiting
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    (model, calls, prog)
}

#[tokio::test]
async fn dim1_09_waiting_approval_crash_before_commit() {
    let mut env = MatrixEnv::new();
    let (_, calls, _) = setup_waiting_approval(&mut env).await;
    let approval = env.store.pending_approvals("r1").await.unwrap().remove(0);

    let sql = env.raw_sql();
    sql.execute_batch("CREATE TRIGGER fail_approve_commit BEFORE UPDATE ON agent_runtime_approvals BEGIN SELECT RAISE(ABORT, 'crash before approval commit'); END;").unwrap();
    assert!(
        env.store
            .decide_scoped(&approval, true, ApprovalScope::Once)
            .await
            .is_err()
    );
    assert_eq!(env.store.pending_approvals("r1").await.unwrap().len(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    sql.execute_batch("DROP TRIGGER fail_approve_commit")
        .unwrap();
    env.store
        .enqueue_managed_action(ManagedAction {
            command_id: "approve-1".into(),
            run_id: "r1".into(),
            command: RunCommand::Approve {
                request: approval,
                allow: true,
                scope: ApprovalScope::Once,
            },
        })
        .await
        .unwrap();
    let rec = env
        .supervisor
        .execute_managed_action(&env.registry, "approve-1")
        .await
        .unwrap();
    assert!(
        matches!(rec.outcome, Some(RunOutcome::Completed { ref output, .. }) if output == "approved-done")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dim1_10_waiting_approval_crash_after_commit_before_ack() {
    let mut env = MatrixEnv::new();
    let (_, calls, _) = setup_waiting_approval(&mut env).await;
    let approval = env.store.pending_approvals("r1").await.unwrap().remove(0);
    env.store
        .enqueue_managed_action(ManagedAction {
            command_id: "approve-ack".into(),
            run_id: "r1".into(),
            command: RunCommand::Approve {
                request: approval,
                allow: true,
                scope: ApprovalScope::Once,
            },
        })
        .await
        .unwrap();

    // Fail right when settling the action receipt AFTER the approval & tool committed.
    let sql = env.raw_sql();
    sql.execute_batch("CREATE TRIGGER fail_action_ack BEFORE UPDATE OF result ON agent_runtime_commands WHEN NEW.command_id='approve-ack' BEGIN SELECT RAISE(ABORT, 'crash after commit before ack'); END;").unwrap();
    assert!(
        env.supervisor
            .execute_managed_action(&env.registry, "approve-ack")
            .await
            .is_err()
    );
    // Approval committed and tool ran once; action receipt was rolled back inside finish_run_with_action.
    assert!(env.store.pending_approvals("r1").await.unwrap().is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    sql.execute_batch("DROP TRIGGER fail_action_ack").unwrap();
    let rec = env
        .supervisor
        .execute_managed_action(&env.registry, "approve-ack")
        .await
        .unwrap();
    assert!(rec.finished && rec.error.is_none());
    assert!(
        matches!(rec.outcome, Some(RunOutcome::Completed { ref output, .. }) if output == "approved-done")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dim1_11_waiting_approval_lease_expiry_preemption() {
    let mut env = MatrixEnv::new();
    let (_, calls, prog) = setup_waiting_approval(&mut env).await;
    let approval = env.store.pending_approvals("r1").await.unwrap().remove(0);
    let stale = env
        .store
        .acquire(
            prog.checkpoint_key("t1"),
            "worker-stale",
            Duration::from_millis(500),
        )
        .await
        .unwrap();

    env.store
        .enqueue_managed_action(ManagedAction {
            command_id: "approve-preempt".into(),
            run_id: "r1".into(),
            command: RunCommand::Approve {
                request: approval,
                allow: true,
                scope: ApprovalScope::Once,
            },
        })
        .await
        .unwrap();
    // Fails while lease is live.
    assert!(
        env.supervisor
            .execute_managed_action(&env.registry, "approve-preempt")
            .await
            .is_err()
    );

    // Advance SimClock past TTL -> successor preempts and completes approval.
    env.clock.advance_ms(600);
    let rec = env
        .supervisor
        .execute_managed_action(&env.registry, "approve-preempt")
        .await
        .unwrap();
    assert!(
        matches!(rec.outcome, Some(RunOutcome::Completed { ref output, .. }) if output == "approved-done")
    );
    assert!(
        env.store
            .renew(&stale, Duration::from_millis(500))
            .await
            .is_err()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dim1_12_waiting_approval_idempotent_replay() {
    let mut env = MatrixEnv::new();
    let (_, calls, _) = setup_waiting_approval(&mut env).await;
    let approval = env.store.pending_approvals("r1").await.unwrap().remove(0);
    let action = ManagedAction {
        command_id: "approve-idem".into(),
        run_id: "r1".into(),
        command: RunCommand::Approve {
            request: approval,
            allow: true,
            scope: ApprovalScope::Once,
        },
    };
    let a1 = env
        .store
        .enqueue_managed_action(action.clone())
        .await
        .unwrap();
    let a2 = env.store.enqueue_managed_action(action).await.unwrap();
    assert_eq!(a1.sequence, a2.sequence);

    let r1 = env
        .supervisor
        .execute_managed_action(&env.registry, "approve-idem")
        .await
        .unwrap();
    let r2 = env
        .supervisor
        .execute_managed_action(&env.registry, "approve-idem")
        .await
        .unwrap();
    assert!(
        matches!(r1.outcome, Some(RunOutcome::Completed { ref output, .. }) if output == "approved-done")
    );
    assert!(
        matches!(r2.outcome, Some(RunOutcome::Completed { ref output, .. }) if output == "approved-done")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

// =========================================================================
// 4. Waiting(HumanInput) × {4 fault modes}
// =========================================================================

async fn setup_waiting_human(
    env: &mut MatrixEnv,
) -> (Arc<std::sync::atomic::AtomicUsize>, CompiledProgram, String) {
    let (tool, calls) = CountingTool::instant("effect");
    env.register_tool("tool.effect", tool);
    let cp = env.control_plane();
    let (_, sys) = env
        .publish_and_apply(
            &cp,
            human_workflow_doc("s-human", "tool.effect"),
            None,
            "apply-1",
        )
        .await;
    let prog = sys.program("review").unwrap().clone();
    let req = managed_req("r1", "t1", "s-human", &sys.bundle.digest, "review", None);
    env.supervisor.submit_managed(req, &sys).await.unwrap();
    let paused = env
        .supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(paused, RunOutcome::Paused { .. }));
    assert!(matches!(
        env.store.execution_job("r1").await.unwrap().unwrap().status,
        JobStatus::Waiting
    ));
    let human_child = env
        .store
        .children("r1")
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.node_id.as_deref() == Some("ask"))
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    (calls, prog, human_child.run_id)
}

fn human_action(cmd_id: &str, target_run_id: String) -> ManagedAction {
    ManagedAction {
        command_id: cmd_id.into(),
        run_id: "r1".into(),
        command: RunCommand::Human {
            target_run_id,
            workflow_path: vec![],
            expected_request: json!({"step": 1}),
            value: json!({"ok": true}),
        },
    }
}

#[tokio::test]
async fn dim1_13_waiting_human_input_crash_before_commit() {
    let mut env = MatrixEnv::new();
    let (calls, _, target_id) = setup_waiting_human(&mut env).await;
    env.store
        .enqueue_managed_action(human_action("human-1", target_id))
        .await
        .unwrap();

    // Block checkpoint update before human response commits.
    let sql = env.raw_sql();
    sql.execute_batch("CREATE TRIGGER fail_human_before BEFORE UPDATE ON agent_runtime_checkpoints BEGIN SELECT RAISE(ABORT, 'crash before human commit'); END;").unwrap();
    let failed = env
        .supervisor
        .execute_managed_action(&env.registry, "human-1")
        .await;
    let failed_or_err = failed.is_err() || failed.as_ref().is_ok_and(|r| r.error.is_some());
    assert!(failed_or_err);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    sql.execute_batch("DROP TRIGGER fail_human_before").unwrap();
    let target2 = env
        .store
        .children("r1")
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.node_id.as_deref() == Some("ask"))
        .unwrap()
        .run_id;
    env.store
        .enqueue_managed_action(human_action("human-2", target2))
        .await
        .unwrap();
    let rec = env
        .supervisor
        .execute_managed_action(&env.registry, "human-2")
        .await
        .unwrap();
    assert!(rec.error.is_none(), "{rec:?}");
    assert!(matches!(rec.outcome, Some(RunOutcome::Completed { .. })));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dim1_14_waiting_human_input_crash_after_commit_before_ack() {
    let mut env = MatrixEnv::new();
    let (calls, _, target_id) = setup_waiting_human(&mut env).await;
    env.store
        .enqueue_managed_action(human_action("human-ack", target_id))
        .await
        .unwrap();

    let sql = env.raw_sql();
    sql.execute_batch("CREATE TRIGGER fail_human_ack BEFORE UPDATE OF result ON agent_runtime_commands WHEN NEW.command_id='human-ack' BEGIN SELECT RAISE(ABORT, 'lost human ack'); END;").unwrap();
    assert!(
        env.supervisor
            .execute_managed_action(&env.registry, "human-ack")
            .await
            .is_err()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    sql.execute_batch("DROP TRIGGER fail_human_ack").unwrap();
    let rec = env
        .supervisor
        .execute_managed_action(&env.registry, "human-ack")
        .await
        .unwrap();
    assert!(rec.finished && rec.error.is_none(), "{rec:?}");
    assert!(matches!(rec.outcome, Some(RunOutcome::Completed { .. })));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dim1_15_waiting_human_input_lease_expiry_preemption() {
    let mut env = MatrixEnv::new();
    let (calls, prog, target_id) = setup_waiting_human(&mut env).await;
    let stale = env
        .store
        .acquire(
            prog.checkpoint_key("t1"),
            "stale-human-worker",
            Duration::from_millis(500),
        )
        .await
        .unwrap();
    env.store
        .enqueue_managed_action(human_action("human-preempt", target_id))
        .await
        .unwrap();
    assert!(
        env.supervisor
            .execute_managed_action(&env.registry, "human-preempt")
            .await
            .is_err()
    );

    env.clock.advance_ms(600);
    let rec = env
        .supervisor
        .execute_managed_action(&env.registry, "human-preempt")
        .await
        .unwrap();
    assert!(rec.error.is_none(), "{rec:?}");
    assert!(matches!(rec.outcome, Some(RunOutcome::Completed { .. })));
    assert!(
        env.store
            .renew(&stale, Duration::from_millis(500))
            .await
            .is_err()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dim1_16_waiting_human_input_idempotent_replay() {
    let mut env = MatrixEnv::new();
    let (calls, _, target_id) = setup_waiting_human(&mut env).await;
    let act = human_action("human-idem", target_id);
    env.store.enqueue_managed_action(act.clone()).await.unwrap();
    env.store.enqueue_managed_action(act).await.unwrap();

    let r1 = env
        .supervisor
        .execute_managed_action(&env.registry, "human-idem")
        .await
        .unwrap();
    let r2 = env
        .supervisor
        .execute_managed_action(&env.registry, "human-idem")
        .await
        .unwrap();
    assert!(matches!(r1.outcome, Some(RunOutcome::Completed { .. })));
    assert!(matches!(r2.outcome, Some(RunOutcome::Completed { .. })));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

// =========================================================================
// 5. Waiting(BudgetExceeded) × {4 fault modes}
// =========================================================================

async fn setup_waiting_budget(
    env: &mut MatrixEnv,
) -> (
    Arc<ScriptedModel>,
    Arc<std::sync::atomic::AtomicUsize>,
    CompiledProgram,
) {
    let (tool, calls) = CountingTool::instant("effect");
    let model = ScriptedModel::new(
        "m1",
        false,
        vec![
            ModelAction::ToolCalls(vec![call("c1", "effect", json!({}))]),
            ModelAction::Reply("budget-ok".into()),
        ],
    );
    env.register_model("model.m1", model.clone());
    env.register_tool("tool.effect", tool);
    let cp = env.control_plane();
    let doc = agent_system_doc(
        "s-budget",
        "model.m1",
        Some("tool.effect"),
        false,
        Some(json!({"max_model_calls": 1, "max_tool_calls": 5})),
    );
    let (_, sys) = env.publish_and_apply(&cp, doc, None, "apply-1").await;
    let prog = sys.program("chat").unwrap().clone();
    env.supervisor
        .submit_program(
            ProgramSubmission::for_program(&prog, "t1", "r1", Some(text_input("go"))).unwrap(),
        )
        .await
        .unwrap();
    let out = env
        .supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(out, RunOutcome::BudgetExceeded { .. }));
    assert!(matches!(
        env.store.execution_job("r1").await.unwrap().unwrap().status,
        JobStatus::Waiting
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(model.call_count(), 1);
    (model, calls, prog)
}

fn amend_budget_action(cmd_id: &str, max_model_calls: u64) -> ManagedAction {
    ManagedAction {
        command_id: cmd_id.into(),
        run_id: "r1".into(),
        command: RunCommand::AmendBudget {
            limits: BudgetLimits {
                max_model_calls: Some(max_model_calls),
                max_tool_calls: Some(5),
                ..Default::default()
            },
            profile_identity: None,
        },
    }
}

#[tokio::test]
async fn dim1_17_waiting_budget_exceeded_crash_before_commit() {
    let mut env = MatrixEnv::new();
    let (model, calls, _) = setup_waiting_budget(&mut env).await;
    env.store
        .enqueue_managed_action(amend_budget_action("amend-1", 3))
        .await
        .unwrap();

    let sql = env.raw_sql();
    sql.execute_batch("CREATE TRIGGER fail_budget_amend BEFORE UPDATE ON agent_runtime_budget_roots BEGIN SELECT RAISE(ABORT, 'crash before budget commit'); END;").unwrap();
    let res = env
        .supervisor
        .execute_managed_action(&env.registry, "amend-1")
        .await
        .unwrap();
    assert!(res.error.is_some());
    assert_eq!(model.call_count(), 1);

    sql.execute_batch("DROP TRIGGER fail_budget_amend").unwrap();
    env.store
        .enqueue_managed_action(amend_budget_action("amend-2", 3))
        .await
        .unwrap();
    let ok = env
        .supervisor
        .execute_managed_action(&env.registry, "amend-2")
        .await
        .unwrap();
    assert!(ok.error.is_none(), "{ok:?}");
    assert!(
        matches!(ok.outcome, Some(RunOutcome::Completed { ref output, .. }) if output == "budget-ok")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(model.call_count(), 2);
}

#[tokio::test]
async fn dim1_18_waiting_budget_exceeded_crash_after_commit_before_ack() {
    let mut env = MatrixEnv::new();
    let (model, calls, _) = setup_waiting_budget(&mut env).await;
    env.store
        .enqueue_managed_action(amend_budget_action("amend-ack", 3))
        .await
        .unwrap();

    let sql = env.raw_sql();
    sql.execute_batch("CREATE TRIGGER fail_amend_ack BEFORE UPDATE OF result ON agent_runtime_commands WHEN NEW.command_id='amend-ack' BEGIN SELECT RAISE(ABORT, 'lost amend ack'); END;").unwrap();
    assert!(
        env.supervisor
            .execute_managed_action(&env.registry, "amend-ack")
            .await
            .is_err()
    );
    assert_eq!(model.call_count(), 2);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    sql.execute_batch("DROP TRIGGER fail_amend_ack").unwrap();
    let ok = env
        .supervisor
        .execute_managed_action(&env.registry, "amend-ack")
        .await
        .unwrap();
    assert!(ok.finished && ok.error.is_none(), "{ok:?}");
    assert!(
        matches!(ok.outcome, Some(RunOutcome::Completed { ref output, .. }) if output == "budget-ok")
    );
    assert_eq!(model.call_count(), 2);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dim1_19_waiting_budget_exceeded_lease_expiry_preemption() {
    let mut env = MatrixEnv::new();
    let (model, calls, prog) = setup_waiting_budget(&mut env).await;
    let stale = env
        .store
        .acquire(
            prog.checkpoint_key("t1"),
            "stale-budget",
            Duration::from_millis(500),
        )
        .await
        .unwrap();
    env.store
        .enqueue_managed_action(amend_budget_action("amend-preempt", 3))
        .await
        .unwrap();
    assert!(
        env.supervisor
            .execute_managed_action(&env.registry, "amend-preempt")
            .await
            .is_err()
    );

    env.clock.advance_ms(600);
    let ok = env
        .supervisor
        .execute_managed_action(&env.registry, "amend-preempt")
        .await
        .unwrap();
    assert!(ok.error.is_none(), "{ok:?}");
    assert!(
        matches!(ok.outcome, Some(RunOutcome::Completed { ref output, .. }) if output == "budget-ok")
    );
    assert!(
        env.store
            .renew(&stale, Duration::from_millis(500))
            .await
            .is_err()
    );
    assert_eq!(model.call_count(), 2);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dim1_20_waiting_budget_exceeded_idempotent_replay() {
    let mut env = MatrixEnv::new();
    let (model, calls, _) = setup_waiting_budget(&mut env).await;
    let act = amend_budget_action("amend-idem", 3);
    env.store.enqueue_managed_action(act.clone()).await.unwrap();
    env.store.enqueue_managed_action(act).await.unwrap();

    let r1 = env
        .supervisor
        .execute_managed_action(&env.registry, "amend-idem")
        .await
        .unwrap();
    let r2 = env
        .supervisor
        .execute_managed_action(&env.registry, "amend-idem")
        .await
        .unwrap();
    assert!(
        matches!(r1.outcome, Some(RunOutcome::Completed { ref output, .. }) if output == "budget-ok")
    );
    assert!(
        matches!(r2.outcome, Some(RunOutcome::Completed { ref output, .. }) if output == "budget-ok")
    );
    assert_eq!(model.call_count(), 2);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

// =========================================================================
// 6. Waiting(Reconciliation) × {4 fault modes}
// =========================================================================

async fn setup_waiting_reconciliation(
    env: &mut MatrixEnv,
) -> (
    Arc<std::sync::atomic::AtomicUsize>,
    CompiledProgram,
    ToolCall,
) {
    let (tool, calls, entered) = CountingTool::hanging("effect");
    let c = call("uncertain-1", "effect", json!({"op": "pay"}));
    let model = ScriptedModel::new(
        "m1",
        false,
        vec![
            ModelAction::ToolCalls(vec![c.clone()]),
            ModelAction::Reply("reconciled-ok".into()),
        ],
    );
    env.register_model("model.m1", model);
    env.register_tool("tool.effect", tool);
    let cp = env.control_plane();
    let doc = agent_system_doc(
        "s-rec",
        "model.m1",
        Some("tool.effect"),
        false,
        Some(json!({"max_model_calls": 5, "max_tool_calls": 5})),
    );
    let (_, sys) = env.publish_and_apply(&cp, doc, None, "apply-1").await;
    let prog = sys.program("chat").unwrap().clone();
    env.supervisor
        .submit_program(
            ProgramSubmission::for_program(&prog, "t1", "r1", Some(text_input("pay"))).unwrap(),
        )
        .await
        .unwrap();

    // Start worker and abort it right after tool dispatch -> uncertain tool effect!
    let store1 = env.store.clone();
    let reg1 = env.registry.clone();
    let handle = tokio::spawn(async move {
        RunSupervisor::new(store1)
            .with_lease_ttl(Duration::from_millis(500))
            .unwrap()
            .execute_submitted(&reg1, "r1")
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    handle.abort();
    let _ = handle.await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Advance SimClock past TTL so next worker detects uncertain effect and pauses in Waiting(Reconciliation).
    env.clock.advance_ms(600);
    let paused = env
        .supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(paused, RunOutcome::Paused { .. }));
    assert!(matches!(
        env.store.execution_job("r1").await.unwrap().unwrap().status,
        JobStatus::Waiting
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    (calls, prog, c)
}

fn reconcile_root_action(cmd_id: &str, model_sequence: u64, c: ToolCall) -> ManagedAction {
    ManagedAction {
        command_id: cmd_id.into(),
        run_id: "r1".into(),
        command: RunCommand::ReconcileRootTool {
            receipt: RootToolReconciliation {
                model_sequence,
                call: c,
                result: json!({"settled": true}),
                is_error: false,
            },
        },
    }
}

#[tokio::test]
async fn dim1_21_waiting_reconciliation_crash_before_commit() {
    let mut env = MatrixEnv::new();
    let (calls, _, c) = setup_waiting_reconciliation(&mut env).await;
    let seq = env
        .store
        .root_recovery_target("r1")
        .await
        .unwrap()
        .unwrap()
        .model_sequence;
    env.store
        .enqueue_managed_action(reconcile_root_action("rec-1", seq, c.clone()))
        .await
        .unwrap();

    let sql = env.raw_sql();
    sql.execute_batch("CREATE TRIGGER fail_rec_before BEFORE UPDATE ON agent_runtime_budget_operations BEGIN SELECT RAISE(ABORT, 'crash before reconcile commit'); END;").unwrap();
    let failed = env
        .supervisor
        .execute_managed_action(&env.registry, "rec-1")
        .await
        .unwrap();
    assert!(failed.error.is_some());
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    sql.execute_batch("DROP TRIGGER fail_rec_before").unwrap();
    env.store
        .enqueue_managed_action(reconcile_root_action("rec-2", seq, c))
        .await
        .unwrap();
    let ok = env
        .supervisor
        .execute_managed_action(&env.registry, "rec-2")
        .await
        .unwrap();
    assert!(ok.error.is_none(), "{ok:?}");
    assert!(
        matches!(ok.outcome, Some(RunOutcome::Completed { ref output, .. }) if output == "reconciled-ok")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dim1_22_waiting_reconciliation_crash_after_commit_before_ack() {
    let mut env = MatrixEnv::new();
    let (calls, _, c) = setup_waiting_reconciliation(&mut env).await;
    let seq = env
        .store
        .root_recovery_target("r1")
        .await
        .unwrap()
        .unwrap()
        .model_sequence;
    env.store
        .enqueue_managed_action(reconcile_root_action("rec-ack", seq, c))
        .await
        .unwrap();

    let sql = env.raw_sql();
    sql.execute_batch("CREATE TRIGGER fail_rec_ack BEFORE UPDATE OF result ON agent_runtime_commands WHEN NEW.command_id='rec-ack' BEGIN SELECT RAISE(ABORT, 'lost reconcile ack'); END;").unwrap();
    assert!(
        env.supervisor
            .execute_managed_action(&env.registry, "rec-ack")
            .await
            .is_err()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    sql.execute_batch("DROP TRIGGER fail_rec_ack").unwrap();
    let ok = env
        .supervisor
        .execute_managed_action(&env.registry, "rec-ack")
        .await
        .unwrap();
    assert!(ok.finished && ok.error.is_none(), "{ok:?}");
    assert!(
        matches!(ok.outcome, Some(RunOutcome::Completed { ref output, .. }) if output == "reconciled-ok")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dim1_23_waiting_reconciliation_lease_expiry_preemption() {
    let mut env = MatrixEnv::new();
    let (calls, prog, c) = setup_waiting_reconciliation(&mut env).await;
    let seq = env
        .store
        .root_recovery_target("r1")
        .await
        .unwrap()
        .unwrap()
        .model_sequence;
    let stale = env
        .store
        .acquire(
            prog.checkpoint_key("t1"),
            "stale-rec",
            Duration::from_millis(500),
        )
        .await
        .unwrap();
    env.store
        .enqueue_managed_action(reconcile_root_action("rec-preempt", seq, c))
        .await
        .unwrap();
    assert!(
        env.supervisor
            .execute_managed_action(&env.registry, "rec-preempt")
            .await
            .is_err()
    );

    env.clock.advance_ms(600);
    let ok = env
        .supervisor
        .execute_managed_action(&env.registry, "rec-preempt")
        .await
        .unwrap();
    assert!(ok.error.is_none(), "{ok:?}");
    assert!(
        matches!(ok.outcome, Some(RunOutcome::Completed { ref output, .. }) if output == "reconciled-ok")
    );
    assert!(
        env.store
            .renew(&stale, Duration::from_millis(500))
            .await
            .is_err()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dim1_24_waiting_reconciliation_idempotent_replay() {
    let mut env = MatrixEnv::new();
    let (calls, _, c) = setup_waiting_reconciliation(&mut env).await;
    let seq = env
        .store
        .root_recovery_target("r1")
        .await
        .unwrap()
        .unwrap()
        .model_sequence;
    let act = reconcile_root_action("rec-idem", seq, c);
    env.store.enqueue_managed_action(act.clone()).await.unwrap();
    env.store.enqueue_managed_action(act).await.unwrap();

    let r1 = env
        .supervisor
        .execute_managed_action(&env.registry, "rec-idem")
        .await
        .unwrap();
    let r2 = env
        .supervisor
        .execute_managed_action(&env.registry, "rec-idem")
        .await
        .unwrap();
    assert!(
        matches!(r1.outcome, Some(RunOutcome::Completed { ref output, .. }) if output == "reconciled-ok")
    );
    assert!(
        matches!(r2.outcome, Some(RunOutcome::Completed { ref output, .. }) if output == "reconciled-ok")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
