//! Dimension 2 (10 cases): `generation` Hot-Switch × In-Flight Session
//! Verifies Turn-Boundary Immutable Pinning, Next-Turn Adoption (`follow_active`),
//! `pinned(release)` isolation, `check_history_compatibility`, and post-cancel adoption.

use super::harness::*;
use nofy_agent_runtime::{
    governance::BudgetLimits,
    mailbox::{InputAddress, MailboxSender},
    model::ModelCapabilities,
    supervisor::{
        ApprovalScope, RootToolReconciliation, RunSupervisor,
        jobs::{
            JobStatus, ManagedAction, RunCommand, SessionChange, SessionCommand, SessionPinMode,
            check_history_compatibility,
        },
    },
    *,
};
use serde_json::json;
use std::sync::{Arc, atomic::Ordering};
use std::time::Duration;
use tokio::sync::Notify;

#[tokio::test]
async fn dim2_01_generation_switch_during_running_pins_in_flight_turn() {
    let mut env = MatrixEnv::new();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let m1 = ScriptedModel::new(
        "v1-model",
        false,
        vec![ModelAction::GateThenReply {
            entered: entered.clone(),
            release: release.clone(),
            output: "from-v1".into(),
        }],
    );
    let m2 = ScriptedModel::new(
        "v2-model",
        false,
        vec![ModelAction::Reply("from-v2".into())],
    );
    env.register_model("model.v1", m1.clone());
    env.register_model("model.v2", m2.clone());

    let cp = env.control_plane();
    let (rel1, sys1) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("sys", "model.v1", None, false, None),
            None,
            "a1",
        )
        .await;
    start_managed_session(
        &env.supervisor,
        &sys1,
        "sess",
        "r1",
        "t1",
        text_input("turn1"),
    )
    .await;

    let store = env.store.clone();
    let reg = env.registry.clone();
    let worker = tokio::spawn(async move {
        RunSupervisor::new(store)
            .execute_submitted(&reg, "r1")
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();

    // Hot-switch generation to v2 while Turn 1 is actively Running.
    let (rel2, _) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("sys", "model.v2", None, false, None),
            Some(1),
            "a2",
        )
        .await;
    assert_ne!(rel1, rel2);

    release.notify_waiters();
    let out = worker.await.unwrap().unwrap().unwrap();
    assert!(matches!(out, RunOutcome::Completed { output, .. } if output == "from-v1"));
    assert_eq!(m1.call_count(), 1);
    assert_eq!(m2.call_count(), 0);
}

#[tokio::test]
async fn dim2_02_generation_switch_during_waiting_approval_pins_in_flight_turn() {
    let mut env = MatrixEnv::new();
    let (tool, calls) = CountingTool::instant("effect");
    let m1 = ScriptedModel::new(
        "v1-model",
        false,
        vec![
            ModelAction::ToolCalls(vec![call("c1", "effect", json!({}))]),
            ModelAction::Reply("v1-after-approval".into()),
        ],
    );
    let m2 = ScriptedModel::new("v2-model", false, vec![ModelAction::Reply("v2".into())]);
    env.register_model("model.v1", m1.clone());
    env.register_model("model.v2", m2.clone());
    env.register_tool("tool.effect", tool);

    let cp = env.control_plane();
    let (_, sys1) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("sys", "model.v1", Some("tool.effect"), true, None),
            None,
            "a1",
        )
        .await;
    start_managed_session(&env.supervisor, &sys1, "sess", "r1", "t1", text_input("go")).await;
    let paused = env
        .supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(paused, RunOutcome::Paused { .. }));

    // Hot-switch to v2 while Turn 1 is Waiting(Approval).
    env.publish_and_apply(
        &cp,
        agent_system_doc("sys", "model.v2", Some("tool.effect"), true, None),
        Some(1),
        "a2",
    )
    .await;

    let approval = env.store.pending_approvals("r1").await.unwrap().remove(0);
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
        matches!(rec.outcome, Some(RunOutcome::Completed { ref output, .. }) if output == "v1-after-approval")
    );
    assert_eq!(m1.call_count(), 2);
    assert_eq!(m2.call_count(), 0);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dim2_03_generation_switch_during_waiting_human_input_pins_in_flight_turn() {
    let mut env = MatrixEnv::new();
    let (tool1, calls1) = CountingTool::instant("effect");
    let (tool2, calls2) = CountingTool::instant("effect");
    env.register_tool("tool.v1", tool1);
    env.register_tool("tool.v2", tool2);

    let cp = env.control_plane();
    let (_, sys1) = env
        .publish_and_apply(&cp, human_workflow_doc("sys-h", "tool.v1"), None, "a1")
        .await;
    env.supervisor
        .submit_managed(
            managed_req("r1", "t1", "sys-h", &sys1.bundle.digest, "review", None),
            &sys1,
        )
        .await
        .unwrap();
    assert!(matches!(
        env.supervisor
            .execute_submitted(&env.registry, "r1")
            .await
            .unwrap()
            .unwrap(),
        RunOutcome::Paused { .. }
    ));

    // Hot-switch generation to tool.v2 while r1 is Waiting(HumanInput).
    env.publish_and_apply(&cp, human_workflow_doc("sys-h", "tool.v2"), Some(1), "a2")
        .await;

    let target = env
        .store
        .children("r1")
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.node_id.as_deref() == Some("ask"))
        .unwrap()
        .run_id;
    env.store
        .enqueue_managed_action(ManagedAction {
            command_id: "ans-1".into(),
            run_id: "r1".into(),
            command: RunCommand::Human {
                target_run_id: target,
                workflow_path: vec![],
                expected_request: json!({"step": 1}),
                value: json!({"ok": true}),
            },
        })
        .await
        .unwrap();
    let rec = env
        .supervisor
        .execute_managed_action(&env.registry, "ans-1")
        .await
        .unwrap();
    assert!(matches!(rec.outcome, Some(RunOutcome::Completed { .. })));
    // Pinned to v1's tool!
    assert_eq!(calls1.load(Ordering::SeqCst), 1);
    assert_eq!(calls2.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn dim2_04_generation_switch_during_waiting_budget_exceeded_pins_in_flight_turn() {
    let mut env = MatrixEnv::new();
    let (tool, _) = CountingTool::instant("effect");
    let m1 = ScriptedModel::new(
        "v1-model",
        false,
        vec![
            ModelAction::ToolCalls(vec![call("c1", "effect", json!({}))]),
            ModelAction::Reply("v1-budget-finished".into()),
        ],
    );
    let m2 = ScriptedModel::new("v2-model", false, vec![ModelAction::Reply("v2".into())]);
    env.register_model("model.v1", m1.clone());
    env.register_model("model.v2", m2.clone());
    env.register_tool("tool.effect", tool);

    let cp = env.control_plane();
    let doc1 = agent_system_doc(
        "sys",
        "model.v1",
        Some("tool.effect"),
        false,
        Some(json!({"max_model_calls": 1, "max_tool_calls": 5})),
    );
    let doc2 = agent_system_doc(
        "sys",
        "model.v2",
        Some("tool.effect"),
        false,
        Some(json!({"max_model_calls": 5, "max_tool_calls": 5})),
    );
    let (_, sys1) = env.publish_and_apply(&cp, doc1, None, "a1").await;
    start_managed_session(&env.supervisor, &sys1, "sess", "r1", "t1", text_input("go")).await;
    assert!(matches!(
        env.supervisor
            .execute_submitted(&env.registry, "r1")
            .await
            .unwrap()
            .unwrap(),
        RunOutcome::BudgetExceeded { .. }
    ));

    // Hot-switch generation to v2 while r1 is Waiting(BudgetExceeded).
    env.publish_and_apply(&cp, doc2, Some(1), "a2").await;

    env.store
        .enqueue_managed_action(ManagedAction {
            command_id: "amend-1".into(),
            run_id: "r1".into(),
            command: RunCommand::AmendBudget {
                limits: BudgetLimits {
                    max_model_calls: Some(3),
                    max_tool_calls: Some(5),
                    ..Default::default()
                },
                profile_identity: None,
            },
        })
        .await
        .unwrap();
    let rec = env
        .supervisor
        .execute_managed_action(&env.registry, "amend-1")
        .await
        .unwrap();
    assert!(
        matches!(rec.outcome, Some(RunOutcome::Completed { ref output, .. }) if output == "v1-budget-finished")
    );
    assert_eq!(m1.call_count(), 2);
    assert_eq!(m2.call_count(), 0);
}

#[tokio::test]
async fn dim2_05_generation_switch_during_waiting_reconciliation_pins_in_flight_turn() {
    let mut env = MatrixEnv::new();
    let (tool, calls, entered) = CountingTool::hanging("effect");
    let c = call("u1", "effect", json!({}));
    let m1 = ScriptedModel::new(
        "v1-model",
        false,
        vec![
            ModelAction::ToolCalls(vec![c.clone()]),
            ModelAction::Reply("v1-reconciled".into()),
        ],
    );
    let m2 = ScriptedModel::new("v2-model", false, vec![ModelAction::Reply("v2".into())]);
    env.register_model("model.v1", m1.clone());
    env.register_model("model.v2", m2.clone());
    env.register_tool("tool.effect", tool);

    let cp = env.control_plane();
    let doc1 = agent_system_doc(
        "sys",
        "model.v1",
        Some("tool.effect"),
        false,
        Some(json!({"max_model_calls": 5, "max_tool_calls": 5})),
    );
    let doc2 = agent_system_doc(
        "sys",
        "model.v2",
        Some("tool.effect"),
        false,
        Some(json!({"max_model_calls": 5, "max_tool_calls": 5})),
    );
    let (_, sys1) = env.publish_and_apply(&cp, doc1, None, "a1").await;
    start_managed_session(&env.supervisor, &sys1, "sess", "r1", "t1", text_input("go")).await;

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
    env.clock.advance_ms(600);
    assert!(matches!(
        env.supervisor
            .execute_submitted(&env.registry, "r1")
            .await
            .unwrap()
            .unwrap(),
        RunOutcome::Paused { .. }
    ));

    // Hot-switch generation to v2 while r1 is Waiting(Reconciliation).
    env.publish_and_apply(&cp, doc2, Some(1), "a2").await;

    let seq = env
        .store
        .root_recovery_target("r1")
        .await
        .unwrap()
        .unwrap()
        .model_sequence;
    env.store
        .enqueue_managed_action(ManagedAction {
            command_id: "rec-1".into(),
            run_id: "r1".into(),
            command: RunCommand::ReconcileRootTool {
                receipt: RootToolReconciliation {
                    model_sequence: seq,
                    call: c,
                    result: json!({"ok": true}),
                    is_error: false,
                },
            },
        })
        .await
        .unwrap();
    let rec = env
        .supervisor
        .execute_managed_action(&env.registry, "rec-1")
        .await
        .unwrap();
    assert!(
        matches!(rec.outcome, Some(RunOutcome::Completed { ref output, .. }) if output == "v1-reconciled")
    );
    assert_eq!(m1.call_count(), 2);
    assert_eq!(m2.call_count(), 0);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dim2_06_next_turn_adoption_follow_active_switches_to_new_release() {
    let mut env = MatrixEnv::new();
    let m1 = ScriptedModel::new(
        "v1-model",
        false,
        vec![ModelAction::Reply("reply-v1".into())],
    );
    let m2 = ScriptedModel::new(
        "v2-model",
        false,
        vec![ModelAction::Reply("reply-v2".into())],
    );
    env.register_model("model.v1", m1.clone());
    env.register_model("model.v2", m2.clone());

    let cp = env.control_plane();
    let (rel1, sys1) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("sys", "model.v1", None, false, None),
            None,
            "a1",
        )
        .await;
    let rev = start_managed_session(
        &env.supervisor,
        &sys1,
        "sess",
        "r1",
        "t1",
        text_input("hello-v1"),
    )
    .await;
    let out1 = env
        .supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(out1, RunOutcome::Completed { output, .. } if output == "reply-v1"));

    // Activate v2 -> Turn 2 with FollowActive adopts v2 seamlessly and keeps Turn 1 transcript!
    let (rel2, sys2) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("sys", "model.v2", None, false, None),
            Some(1),
            "a2",
        )
        .await;
    assert_ne!(rel1, rel2);
    submit_next_turn(
        &env.supervisor,
        "sess",
        "turn-2",
        "r2",
        rev.parse().unwrap(),
        text_input("hello-v2"),
        Some(&sys2),
    )
    .await
    .unwrap();
    let out2 = env
        .supervisor
        .execute_submitted(&env.registry, "r2")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(out2, RunOutcome::Completed { output, .. } if output == "reply-v2"));
    assert_eq!(m1.call_count(), 1);
    assert_eq!(m2.call_count(), 1);
    // Verify Turn 1 transcript carried over into Turn 2's v2 model request.
    let v2_req = &m2.requests()[0];
    assert!(
        v2_req
            .messages
            .iter()
            .any(|m| matches!(m, Message::Assistant { content, .. } if content == "reply-v1"))
    );
    assert_eq!(
        env.store
            .session("sess")
            .await
            .unwrap()
            .unwrap()
            .session
            .release,
        rel2
    );
}

#[tokio::test]
async fn dim2_07_pinned_session_stays_isolated_across_generation_switch() {
    let mut env = MatrixEnv::new();
    let m1 = ScriptedModel::new(
        "v1-model",
        false,
        vec![
            ModelAction::Reply("v1-t1".into()),
            ModelAction::Reply("v1-t2".into()),
        ],
    );
    let m2 = ScriptedModel::new("v2-model", false, vec![ModelAction::Reply("v2".into())]);
    env.register_model("model.v1", m1.clone());
    env.register_model("model.v2", m2.clone());

    let cp = env.control_plane();
    let (rel1, sys1) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("sys", "model.v1", None, false, None),
            None,
            "a1",
        )
        .await;
    let rev =
        start_managed_session(&env.supervisor, &sys1, "sess", "r1", "t1", text_input("t1")).await;
    env.supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap();

    // Pin session to rel1.
    let pin_rec = env
        .supervisor
        .session_command(
            SessionCommand {
                session_id: "sess".into(),
                command_id: "pin-v1".into(),
                expected_session_revision: rev,
                change: SessionChange::SetPinMode {
                    pin_mode: SessionPinMode::Pinned {
                        release: rel1.clone(),
                    },
                },
            },
            None,
        )
        .await
        .unwrap();

    // Activate v2.
    let (_, sys2) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("sys", "model.v2", None, false, None),
            Some(1),
            "a2",
        )
        .await;

    let pin_rev = pin_rec.session_revision.expect("pin rev");
    // Passing sys2 for a pinned(rel1) session keeps it isolated on rel1 (or rejects mismatched target).
    let err = submit_next_turn(
        &env.supervisor,
        "sess",
        "t2-wrong",
        "r2-wrong",
        pin_rev.parse().unwrap(),
        text_input("try-v2"),
        Some(&sys2),
    )
    .await;
    assert!(
        err.is_err(),
        "pinned session must reject unrequested v2 target"
    );

    // Passing None (or sys1) runs Turn 2 on pinned rel1!
    submit_next_turn(
        &env.supervisor,
        "sess",
        "t2-pinned",
        "r2",
        pin_rev.parse().unwrap(),
        text_input("stay-v1"),
        None,
    )
    .await
    .unwrap();
    let out2 = env
        .supervisor
        .execute_submitted(&env.registry, "r2")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(out2, RunOutcome::Completed { output, .. } if output == "v1-t2"));
    assert_eq!(m1.call_count(), 2);
    assert_eq!(m2.call_count(), 0);
}

#[tokio::test]
async fn dim2_08_set_pin_mode_switches_between_pinned_and_follow_active() {
    let mut env = MatrixEnv::new();
    let m1 = ScriptedModel::new(
        "v1-model",
        false,
        vec![
            ModelAction::Reply("v1-t1".into()),
            ModelAction::Reply("v1-t2".into()),
        ],
    );
    let m2 = ScriptedModel::new("v2-model", false, vec![ModelAction::Reply("v2-t3".into())]);
    env.register_model("model.v1", m1.clone());
    env.register_model("model.v2", m2.clone());

    let cp = env.control_plane();
    let (rel1, sys1) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("sys", "model.v1", None, false, None),
            None,
            "a1",
        )
        .await;
    let rev =
        start_managed_session(&env.supervisor, &sys1, "sess", "r1", "t1", text_input("t1")).await;
    env.supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap();

    // Pin to v1 -> verify mode -> run Turn 2 on v1.
    let pin = env
        .supervisor
        .session_command(
            SessionCommand {
                session_id: "sess".into(),
                command_id: "cmd-pin".into(),
                expected_session_revision: rev,
                change: SessionChange::SetPinMode {
                    pin_mode: SessionPinMode::Pinned { release: rel1 },
                },
            },
            None,
        )
        .await
        .unwrap();
    assert!(matches!(
        env.store
            .session("sess")
            .await
            .unwrap()
            .unwrap()
            .session
            .pin_mode,
        SessionPinMode::Pinned { .. }
    ));

    // Switch back to FollowActive -> Turn 3 adopts v2!
    let unpin = env
        .supervisor
        .session_command(
            SessionCommand {
                session_id: "sess".into(),
                command_id: "cmd-unpin".into(),
                expected_session_revision: pin.session_revision.expect("pin rev"),
                change: SessionChange::SetPinMode {
                    pin_mode: SessionPinMode::FollowActive,
                },
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        env.store
            .session("sess")
            .await
            .unwrap()
            .unwrap()
            .session
            .pin_mode,
        SessionPinMode::FollowActive
    );

    let (rel2, sys2) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("sys", "model.v2", None, false, None),
            Some(1),
            "a2",
        )
        .await;
    submit_next_turn(
        &env.supervisor,
        "sess",
        "t3",
        "r3",
        unpin.session_revision.expect("unpin rev").parse().unwrap(),
        text_input("adopt-v2"),
        Some(&sys2),
    )
    .await
    .unwrap();
    let out = env
        .supervisor
        .execute_submitted(&env.registry, "r3")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(out, RunOutcome::Completed { output, .. } if output == "v2-t3"));
    assert_eq!(
        env.store
            .session("sess")
            .await
            .unwrap()
            .unwrap()
            .session
            .release,
        rel2
    );
    assert_eq!(m2.call_count(), 1);
}

#[tokio::test]
async fn dim2_09_history_image_incompatibility_rejected_with_fork_hint() {
    // Pure function check first.
    let img_messages = vec![Message::UserParts {
        content: vec![
            InputPart::Text {
                text: "look".into(),
            },
            InputPart::Image {
                url: "data:image/png;base64,iVBORw0KGgo=".into(),
            },
        ],
    }];
    let text_only = ModelCapabilities {
        image_input: false,
        ..Default::default()
    };
    let vision = ModelCapabilities {
        image_input: true,
        ..Default::default()
    };
    let pure_err = check_history_compatibility(&img_messages, &text_only).unwrap_err();
    assert!(pure_err.to_string().contains("fork"), "{pure_err}");
    assert!(check_history_compatibility(&img_messages, &vision).is_ok());

    // End-to-end Next-Turn Adoption rejects switching from vision v1 to text-only v2.
    let mut env = MatrixEnv::new();
    let m_vision = ScriptedModel::new(
        "vision-v1",
        true,
        vec![ModelAction::Reply("saw-image".into())],
    );
    let m_text = ScriptedModel::new(
        "text-v2",
        false,
        vec![ModelAction::Reply("text-only".into())],
    );
    env.register_model("model.vision", m_vision.clone());
    env.register_model("model.text", m_text.clone());

    let cp = env.control_plane();
    let (_, sys1) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("sys", "model.vision", None, false, None),
            None,
            "a1",
        )
        .await;
    let rev = start_managed_session(
        &env.supervisor,
        &sys1,
        "sess",
        "r1",
        "t1",
        image_input("see this"),
    )
    .await;
    let out1 = env
        .supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(out1, RunOutcome::Completed { output, .. } if output == "saw-image"));

    let (_, sys2) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("sys", "model.text", None, false, None),
            Some(1),
            "a2",
        )
        .await;
    let err = submit_next_turn(
        &env.supervisor,
        "sess",
        "t2-incompat",
        "r2",
        rev.parse().unwrap(),
        text_input("follow up"),
        Some(&sys2),
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("image") && err.to_string().contains("fork"),
        "{err}"
    );
    assert_eq!(m_text.call_count(), 0);
}

#[tokio::test]
async fn dim2_10_cancel_and_settle_then_next_turn_adopts_new_release() {
    let mut env = MatrixEnv::new();
    let entered = Arc::new(Notify::new());
    let m1 = ScriptedModel::new(
        "v1-model",
        false,
        vec![
            ModelAction::Hang {
                entered: entered.clone(),
            },
            ModelAction::Reply("v1-resumed".into()),
        ],
    );
    let m2 = ScriptedModel::new(
        "v2-model",
        false,
        vec![ModelAction::Reply("v2-adopted".into())],
    );
    env.register_model("model.v1", m1.clone());
    env.register_model("model.v2", m2.clone());

    let cp = env.control_plane();
    let (_, sys1) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("sys", "model.v1", None, false, None),
            None,
            "a1",
        )
        .await;
    let rev = start_managed_session(
        &env.supervisor,
        &sys1,
        "sess",
        "r1",
        "t1",
        text_input("start"),
    )
    .await;

    let store = env.store.clone();
    let reg = env.registry.clone();
    let worker = tokio::spawn(async move {
        RunSupervisor::new(store)
            .execute_submitted(&reg, "r1")
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();

    // Activate v2 and cancel Turn 1.
    let (rel2, sys2) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("sys", "model.v2", None, false, None),
            Some(1),
            "a2",
        )
        .await;
    let addr = InputAddress {
        root_run_id: "r1".into(),
        run_id: "r1".into(),
        thread_id: "t1".into(),
        agent: "worker-agent".into(),
    };
    let cursor = env.store.cancel(&addr, "cancel-r1").await.unwrap();
    let cancelled = worker.await.unwrap().unwrap().unwrap();
    assert!(matches!(cancelled, RunOutcome::Cancelled { .. }));
    assert!(matches!(
        env.store.execution_job("r1").await.unwrap().unwrap().status,
        JobStatus::Closed
    ));

    // ResumeAfterCancel acknowledges the cancel cursor and returns the settled Cancelled receipt on v1.
    env.store
        .enqueue_managed_action(ManagedAction {
            command_id: "resume-r1".into(),
            run_id: "r1".into(),
            command: RunCommand::ResumeAfterCancel { through: cursor },
        })
        .await
        .unwrap();
    let res1 = env
        .supervisor
        .execute_managed_action(&env.registry, "resume-r1")
        .await
        .unwrap();
    assert!(
        matches!(res1.outcome, Some(RunOutcome::Cancelled { .. })),
        "{res1:?}"
    );
    assert_eq!(m1.call_count(), 1);
    assert_eq!(m2.call_count(), 0);

    // Turn 2 now cleanly adopts v2!
    submit_next_turn(
        &env.supervisor,
        "sess",
        "t2",
        "r2",
        rev.parse().unwrap(),
        text_input("next"),
        Some(&sys2),
    )
    .await
    .unwrap();
    let out2 = env
        .supervisor
        .execute_submitted(&env.registry, "r2")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(out2, RunOutcome::Completed { output, .. } if output == "v2-adopted"));
    assert_eq!(
        env.store
            .session("sess")
            .await
            .unwrap()
            .unwrap()
            .session
            .release,
        rel2
    );
    assert_eq!(m2.call_count(), 1);
}

#[tokio::test]
async fn dim2_11_set_pin_mode_to_different_release_rejects_none_and_switches_back_cleanly() {
    let mut env = MatrixEnv::new();
    let m1 = ScriptedModel::new(
        "v1-model",
        false,
        vec![
            ModelAction::Reply("v1-t1".into()),
            ModelAction::Reply("v1-t3".into()),
        ],
    );
    let m2 = ScriptedModel::new("v2-model", false, vec![ModelAction::Reply("v2-t2".into())]);
    env.register_model("model.v1", m1.clone());
    env.register_model("model.v2", m2.clone());

    let cp = env.control_plane();
    let (rel1, sys1) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("sys", "model.v1", None, false, None),
            None,
            "a1",
        )
        .await;
    let (rel2, sys2) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("sys", "model.v2", None, false, None),
            Some(1),
            "a2",
        )
        .await;

    let rev =
        start_managed_session(&env.supervisor, &sys1, "sess", "r1", "t1", text_input("t1")).await;
    let out1 = env
        .supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(out1, RunOutcome::Completed { output, .. } if output == "v1-t1"));
    assert_eq!(m1.call_count(), 1);

    // Pin session to rel2 while latest executed turn is rel1 -> session.release stays rel1.
    let pin2 = env
        .supervisor
        .session_command(
            SessionCommand {
                session_id: "sess".into(),
                command_id: "pin-v2".into(),
                expected_session_revision: rev,
                change: SessionChange::SetPinMode {
                    pin_mode: SessionPinMode::Pinned {
                        release: rel2.clone(),
                    },
                },
            },
            None,
        )
        .await
        .unwrap();
    let pin2_rev: u64 = pin2.session_revision.expect("pin2 rev").parse().unwrap();
    assert_eq!(
        env.store
            .session("sess")
            .await
            .unwrap()
            .unwrap()
            .session
            .release,
        rel1
    );
    assert_eq!(
        env.store
            .session_latest_release("sess")
            .await
            .unwrap()
            .as_deref(),
        Some(rel1.as_str())
    );

    // Omitting target_system when pinned release != latest release MUST fail instead of running rel1!
    let err = submit_next_turn(
        &env.supervisor,
        "sess",
        "t2-none",
        "r2-none",
        pin2_rev,
        text_input("must-fail"),
        None,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("pinned"), "{err}");

    // Supplying compiled sys2 runs Turn 2 on rel2 and updates session.release upon execution.
    submit_next_turn(
        &env.supervisor,
        "sess",
        "t2-v2",
        "r2",
        pin2_rev,
        text_input("run-v2"),
        Some(&sys2),
    )
    .await
    .unwrap();
    let out2 = env
        .supervisor
        .execute_submitted(&env.registry, "r2")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(out2, RunOutcome::Completed { output, .. } if output == "v2-t2"));
    assert_eq!(m2.call_count(), 1);
    assert_eq!(
        env.store
            .session("sess")
            .await
            .unwrap()
            .unwrap()
            .session
            .release,
        rel2
    );

    // Pin back to rel1 after rel2 -> None rejects, explicit sys1 executes Turn 3 on rel1.
    let pin1 = env
        .supervisor
        .session_command(
            SessionCommand {
                session_id: "sess".into(),
                command_id: "pin-back-v1".into(),
                expected_session_revision: pin2_rev.to_string(),
                change: SessionChange::SetPinMode {
                    pin_mode: SessionPinMode::Pinned {
                        release: rel1.clone(),
                    },
                },
            },
            None,
        )
        .await
        .unwrap();
    let pin1_rev: u64 = pin1.session_revision.expect("pin1 rev").parse().unwrap();
    assert_eq!(
        env.store
            .session("sess")
            .await
            .unwrap()
            .unwrap()
            .session
            .release,
        rel2
    );
    assert!(
        submit_next_turn(
            &env.supervisor,
            "sess",
            "t3-none",
            "r3-none",
            pin1_rev,
            text_input("must-fail-back"),
            None,
        )
        .await
        .is_err()
    );
    submit_next_turn(
        &env.supervisor,
        "sess",
        "t3-v1",
        "r3",
        pin1_rev,
        text_input("back-to-v1"),
        Some(&sys1),
    )
    .await
    .unwrap();
    let out3 = env
        .supervisor
        .execute_submitted(&env.registry, "r3")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(out3, RunOutcome::Completed { output, .. } if output == "v1-t3"));
    assert_eq!(m1.call_count(), 2);
    assert_eq!(m2.call_count(), 1);
    assert_eq!(
        env.store
            .session("sess")
            .await
            .unwrap()
            .unwrap()
            .session
            .release,
        rel1
    );
}

#[tokio::test]
async fn dim2_12_consecutive_queued_turns_across_generation_switch_and_cancel_recovery() {
    let mut env = MatrixEnv::new();
    let m1 = ScriptedModel::new("v1-model", false, vec![ModelAction::Reply("v1-t1".into())]);
    let m2 = ScriptedModel::new(
        "v2-model",
        false,
        vec![
            ModelAction::Reply("v2-t2".into()),
            ModelAction::Reply("v2-t3".into()),
            ModelAction::Reply("v2-t5".into()),
        ],
    );
    env.register_model("model.v1", m1.clone());
    env.register_model("model.v2", m2.clone());

    let cp = env.control_plane();
    let (rel1, sys1) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("sys", "model.v1", None, false, None),
            None,
            "a1",
        )
        .await;
    let rev: u64 =
        start_managed_session(&env.supervisor, &sys1, "sess", "r1", "t1", text_input("t1"))
            .await
            .parse()
            .unwrap();
    let out1 = env
        .supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(out1, RunOutcome::Completed { output, .. } if output == "v1-t1"));

    // Hot-switch generation to v2, then queue Turn 2 (sys2) AND Turn 3 (None) before Turn 2 runs.
    let (rel2, sys2) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("sys", "model.v2", None, false, None),
            Some(1),
            "a2",
        )
        .await;
    submit_next_turn(
        &env.supervisor,
        "sess",
        "t2",
        "r2",
        rev,
        text_input("queued-v2-first"),
        Some(&sys2),
    )
    .await
    .unwrap();
    // Before r2 executes, session.release is still rel1 while session_latest_release is rel2.
    assert_eq!(
        env.store
            .session("sess")
            .await
            .unwrap()
            .unwrap()
            .session
            .release,
        rel1
    );
    assert_eq!(
        env.store
            .session_latest_release("sess")
            .await
            .unwrap()
            .as_deref(),
        Some(rel2.as_str())
    );
    submit_next_turn(
        &env.supervisor,
        "sess",
        "t3",
        "r3",
        rev,
        text_input("queued-v2-second"),
        None,
    )
    .await
    .unwrap();

    // Execute r2 then r3 -> BOTH execute on v2!
    let out2 = env
        .supervisor
        .execute_submitted(&env.registry, "r2")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(out2, RunOutcome::Completed { output, .. } if output == "v2-t2"));
    let out3 = env
        .supervisor
        .execute_submitted(&env.registry, "r3")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(out3, RunOutcome::Completed { output, .. } if output == "v2-t3"));
    assert_eq!(m1.call_count(), 1);
    assert_eq!(m2.call_count(), 2);
    assert_eq!(
        env.store
            .session("sess")
            .await
            .unwrap()
            .unwrap()
            .session
            .release,
        rel2
    );

    // Queue Turn 4 on rel1 and cancel it before execution -> session.release & latest_release remain rel2.
    submit_next_turn(
        &env.supervisor,
        "sess",
        "t4-cancel",
        "r4",
        rev,
        text_input("cancelled-switch"),
        Some(&sys1),
    )
    .await
    .unwrap();
    env.supervisor.cancel_submitted("r4").await.unwrap();
    assert!(matches!(
        env.store.execution_job("r4").await.unwrap().unwrap().status,
        JobStatus::Cancelled
    ));
    assert_eq!(
        env.store
            .session("sess")
            .await
            .unwrap()
            .unwrap()
            .session
            .release,
        rel2
    );
    assert_eq!(
        env.store
            .session_latest_release("sess")
            .await
            .unwrap()
            .as_deref(),
        Some(rel2.as_str())
    );

    // Subsequent Turn 5 with None continues cleanly on rel2, not cancelled rel1!
    submit_next_turn(
        &env.supervisor,
        "sess",
        "t5",
        "r5",
        rev,
        text_input("after-cancel"),
        None,
    )
    .await
    .unwrap();
    let out5 = env
        .supervisor
        .execute_submitted(&env.registry, "r5")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(out5, RunOutcome::Completed { output, .. } if output == "v2-t5"));
    assert_eq!(m1.call_count(), 1);
    assert_eq!(m2.call_count(), 3);
}
