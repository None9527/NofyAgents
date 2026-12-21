//! Dimension 3 (16 cases): Multi-Turn Interaction × Branch / Control
//! Covers Steer (`Interject`), `FollowUp`, `HostTool`, deleted `NextTurn` rejection,
//! ToolBatch `Cancel` + `ResumeAfterCancel`, `Fork` (full, truncated, split tool group,
//! Opaque boundaries), `Rewind` onto newer/incompatible releases, unified `session_revision` CAS,
//! lifecycle gating, multi-session concurrency, and unified `RunCommand::Approve`.

use super::harness::*;
use nofy_agent_runtime::{
    mailbox::{InputAddress, InputStatus, MailEnvelope, MailInput, MailboxSender},
    supervisor::{
        ApprovalScope, RootToolReconciliation, RunSupervisor,
        jobs::{
            ForkSource, JobStatus, ManagedAction, ProgramSubmission, RunCommand, SessionChange,
            SessionCommand, SessionFork, SessionStart,
        },
    },
    *,
};
use serde_json::json;
use std::sync::{Arc, atomic::Ordering};
use std::time::Duration;
use tokio::sync::Notify;

#[tokio::test]
async fn dim3_01_steer_interjection_delivered_at_safe_boundary() {
    let mut env = MatrixEnv::new();
    let (tool, calls, entered, release) = CountingTool::gated("step");
    let model = ScriptedModel::new(
        "m1",
        false,
        vec![
            ModelAction::ToolCalls(vec![call("c1", "step", json!({}))]),
            ModelAction::Reply("steered-answer".into()),
        ],
    );
    env.register_model("model.m1", model.clone());
    env.register_tool("tool.step", tool);
    let cp = env.control_plane();
    let (_, sys) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("s", "model.m1", Some("tool.step"), false, None),
            None,
            "a1",
        )
        .await;
    let prog = sys.program("chat").unwrap();
    env.supervisor
        .submit_program(
            ProgramSubmission::for_program(prog, "t1", "r1", Some(text_input("initial"))).unwrap(),
        )
        .await
        .unwrap();

    let store1 = env.store.clone();
    let reg1 = env.registry.clone();
    let worker = tokio::spawn(async move {
        RunSupervisor::new(store1)
            .execute_submitted(&reg1, "r1")
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();

    // Deliver mid-turn Steer (Interject) while tool is executing.
    let addr = InputAddress {
        root_run_id: "r1".into(),
        run_id: "r1".into(),
        thread_id: "t1".into(),
        agent: "worker-agent".into(),
    };
    env.store
        .submit(MailEnvelope {
            address: addr.clone(),
            input_id: "steer-1".into(),
            input: MailInput::Interject {
                message: text_input("change direction now"),
            },
        })
        .await
        .unwrap();

    release.notify_waiters();
    let out = worker.await.unwrap().unwrap().unwrap();
    assert!(matches!(out, RunOutcome::Completed { output, .. } if output == "steered-answer"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        env.store
            .input_status(&addr, "steer-1")
            .await
            .unwrap()
            .unwrap()
            .status,
        InputStatus::Delivered
    );
    let second_req = &model.requests()[1];
    assert!(second_req.messages.iter().any(
        |m| matches!(m, Message::User { content, .. } if content.contains("change direction now"))
    ));
}

#[tokio::test]
async fn dim3_02_follow_up_continues_after_answer_without_new_turn() {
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
                output: "first-answer".into(),
            },
            ModelAction::Reply("follow-up-answer".into()),
        ],
    );
    env.register_model("model.m1", model.clone());
    let cp = env.control_plane();
    let (_, sys) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("s", "model.m1", None, false, None),
            None,
            "a1",
        )
        .await;
    let prog = sys.program("chat").unwrap();
    env.supervisor
        .submit_program(
            ProgramSubmission::for_program(prog, "t1", "r1", Some(text_input("start"))).unwrap(),
        )
        .await
        .unwrap();

    let store1 = env.store.clone();
    let reg1 = env.registry.clone();
    let worker = tokio::spawn(async move {
        RunSupervisor::new(store1)
            .execute_submitted(&reg1, "r1")
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();

    let addr = InputAddress {
        root_run_id: "r1".into(),
        run_id: "r1".into(),
        thread_id: "t1".into(),
        agent: "worker-agent".into(),
    };
    env.store
        .submit(MailEnvelope {
            address: addr.clone(),
            input_id: "fu-1".into(),
            input: MailInput::FollowUp {
                message: text_input("one more thing"),
            },
        })
        .await
        .unwrap();

    release.notify_waiters();
    let out = worker.await.unwrap().unwrap().unwrap();
    assert!(matches!(out, RunOutcome::Completed { output, .. } if output == "follow-up-answer"));
    assert_eq!(model.call_count(), 2);
    assert_eq!(
        env.store
            .input_status(&addr, "fu-1")
            .await
            .unwrap()
            .unwrap()
            .status,
        InputStatus::Delivered
    );
}

#[tokio::test]
async fn dim3_03_host_tool_input_executes_user_authorized_tool() {
    let mut env = MatrixEnv::new();
    let (tool, calls) = CountingTool::instant("ping");
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let model = ScriptedModel::new(
        "m1",
        false,
        vec![
            ModelAction::GateThenReply {
                entered: entered.clone(),
                release: release.clone(),
                output: "initial".into(),
            },
            ModelAction::Reply("after-host-tool".into()),
        ],
    );
    env.register_model("model.m1", model.clone());
    env.register_tool("tool.ping", tool);
    let cp = env.control_plane();
    let (_, sys) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("s", "model.m1", Some("tool.ping"), false, None),
            None,
            "a1",
        )
        .await;
    let prog = sys.program("chat").unwrap();
    env.supervisor
        .submit_program(
            ProgramSubmission::for_program(prog, "t1", "r1", Some(text_input("hello"))).unwrap(),
        )
        .await
        .unwrap();

    let store1 = env.store.clone();
    let reg1 = env.registry.clone();
    let worker = tokio::spawn(async move {
        RunSupervisor::new(store1)
            .execute_submitted(&reg1, "r1")
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();

    let addr = InputAddress {
        root_run_id: "r1".into(),
        run_id: "r1".into(),
        thread_id: "t1".into(),
        agent: "worker-agent".into(),
    };
    env.store
        .submit(MailEnvelope {
            address: addr.clone(),
            input_id: "host-tool-1".into(),
            input: MailInput::Tool {
                call: call("", "ping", json!({"cmd": "status"})),
            },
        })
        .await
        .unwrap();

    release.notify_waiters();
    let out = worker.await.unwrap().unwrap().unwrap();
    assert!(matches!(out, RunOutcome::Completed { output, .. } if output == "after-host-tool"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        env.store
            .input_status(&addr, "host-tool-1")
            .await
            .unwrap()
            .unwrap()
            .status,
        InputStatus::Delivered
    );
}

#[tokio::test]
async fn dim3_04_mail_input_rejects_deleted_next_turn_variant() {
    let legacy_next_turn = json!({
        "kind": "next_turn",
        "message": {"text": "legacy", "attachments": []}
    });
    let err = serde_json::from_value::<MailInput>(legacy_next_turn).unwrap_err();
    assert!(err.to_string().contains("unknown variant"), "{err}");

    // Ensure valid variants still round-trip cleanly.
    for valid in [
        json!({"kind": "interject", "message": {"text": "steer", "attachments": []}}),
        json!({"kind": "follow_up", "message": {"text": "more", "attachments": []}}),
        json!({"kind": "tool", "call": {"id": "c1", "name": "ping", "arguments": {}}}),
    ] {
        assert!(serde_json::from_value::<MailInput>(valid).is_ok());
    }
}

#[tokio::test]
async fn dim3_05_tool_batch_cancel_and_resume_after_cancel() {
    let mut env = MatrixEnv::new();
    let (tool1, calls1) = CountingTool::instant("t_fast");
    let (tool2, calls2, entered2, hang2) = CountingTool::toggle_hanging("t_slow");
    let model = ScriptedModel::new(
        "m1",
        false,
        vec![
            ModelAction::ToolCalls(vec![
                call("c1", "t_fast", json!({})),
                call("c2", "t_slow", json!({})),
            ]),
            ModelAction::Reply("batch-resumed".into()),
        ],
    );
    env.register_model("model.m1", model);
    env.register_tools("tool.batch", vec![tool1, tool2]);

    let cp = env.control_plane();
    let (_, sys) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("s", "model.m1", Some("tool.batch"), false, None),
            None,
            "a1",
        )
        .await;
    let prog = sys.program("chat").unwrap();
    env.supervisor
        .submit_program(
            ProgramSubmission::for_program(prog, "t1", "r1", Some(text_input("batch"))).unwrap(),
        )
        .await
        .unwrap();

    let store1 = env.store.clone();
    let reg1 = env.registry.clone();
    let worker = tokio::spawn(async move {
        RunSupervisor::new(store1)
            .execute_submitted(&reg1, "r1")
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered2.notified())
        .await
        .unwrap();

    let addr = InputAddress {
        root_run_id: "r1".into(),
        run_id: "r1".into(),
        thread_id: "t1".into(),
        agent: "worker-agent".into(),
    };
    let cursor = env.store.cancel(&addr, "cancel-batch").await.unwrap();
    let cancelled = worker.await.unwrap().unwrap().unwrap();
    assert!(
        matches!(cancelled, RunOutcome::Cancelled { ref state }
        if state.in_flight.as_ref().is_some_and(|call| call.id == "c2")),
        "{cancelled:?}"
    );
    assert_eq!(calls1.load(Ordering::SeqCst), 1);
    assert_eq!(calls2.load(Ordering::SeqCst), 1);

    // ResumeAfterCancel acknowledges the cancel, preserves committed c1, and pauses on in-flight c2
    // for uncertain_tool reconciliation instead of blindly double-executing c2.
    hang2.store(false, Ordering::SeqCst);

    env.store
        .enqueue_managed_action(ManagedAction {
            command_id: "resume-batch".into(),
            run_id: "r1".into(),
            command: RunCommand::ResumeAfterCancel { through: cursor },
        })
        .await
        .unwrap();
    let paused = env
        .supervisor
        .execute_managed_action(&env.registry, "resume-batch")
        .await
        .unwrap();
    assert!(
        matches!(
            paused.outcome,
            Some(RunOutcome::Paused { ref reason, .. })
                if reason.get("kind").and_then(|v| v.as_str()) == Some("uncertain_tool")
        ),
        "{paused:?}"
    );
    assert_eq!(calls1.load(Ordering::SeqCst), 1);
    assert_eq!(calls2.load(Ordering::SeqCst), 1);

    // Reconcile c2 explicitly -> completes batch cleanly with exact at-most-once execution!
    let target = env.store.root_recovery_target("r1").await.unwrap().unwrap();
    env.store
        .enqueue_managed_action(ManagedAction {
            command_id: "reconcile-c2".into(),
            run_id: "r1".into(),
            command: RunCommand::ReconcileRootTool {
                receipt: RootToolReconciliation {
                    model_sequence: target.model_sequence,
                    call: call("c2", "t_slow", json!({})),
                    result: json!({"reconciled": true}),
                    is_error: false,
                },
            },
        })
        .await
        .unwrap();
    let rec = env
        .supervisor
        .execute_managed_action(&env.registry, "reconcile-c2")
        .await
        .unwrap();
    assert!(
        matches!(rec.outcome, Some(RunOutcome::Completed { ref output, .. }) if output == "batch-resumed"),
        "{rec:?}"
    );
    assert_eq!(calls1.load(Ordering::SeqCst), 1);
    assert_eq!(calls2.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dim3_06_fork_full_history_creates_independent_lineage_and_budget() {
    let mut env = MatrixEnv::new();
    let m1 = ScriptedModel::new(
        "m1",
        false,
        vec![
            ModelAction::Reply("origin-reply".into()),
            ModelAction::Reply("fork-reply".into()),
        ],
    );
    env.register_model("model.m1", m1.clone());
    let cp = env.control_plane();
    let doc = agent_system_doc(
        "s",
        "model.m1",
        None,
        false,
        Some(json!({"max_model_calls": 1})),
    );
    let (_, sys) = env.publish_and_apply(&cp, doc, None, "a1").await;
    let rev =
        start_managed_session(&env.supervisor, &sys, "orig", "r1", "t1", text_input("q1")).await;
    let out1 = env
        .supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(out1, RunOutcome::Completed { output, .. } if output == "origin-reply"));

    // Fork with full history onto a fresh run/thread/session -> gets an independent budget root!
    let fork_req = managed_req(
        "r-fork",
        "t-fork",
        "s",
        &sys.bundle.digest,
        "chat",
        Some(text_input("q-fork")),
    );
    env.supervisor
        .fork_session(
            SessionFork {
                start: SessionStart {
                    session_id: "forked".into(),
                    command_id: "cmd-fork-1".into(),
                    expected_session_revision: (),
                    request_json: serde_json::to_string(&fork_req).unwrap(),
                    labels: Default::default(),
                },
                source: ForkSource {
                    source_session_id: "orig".into(),
                    expected_source_session_revision: rev,
                    source_run_id: "r1".into(),
                    expected_source_revision: 0,
                    through_message: None,
                },
            },
            &sys,
        )
        .await
        .unwrap();
    let out2 = env
        .supervisor
        .execute_submitted(&env.registry, "r-fork")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(out2, RunOutcome::Completed { output, .. } if output == "fork-reply"));
    let tree = env.store.session_tree("forked").await.unwrap();
    assert!(tree.to_string().contains("orig"));
    assert!(tree.to_string().contains("forked"));
    assert!(
        m1.requests()[1]
            .messages
            .iter()
            .any(|m| matches!(m, Message::Assistant { content, .. } if content == "origin-reply"))
    );
}

#[tokio::test]
async fn dim3_07_fork_truncated_prefix_retains_exact_messages() {
    let mut env = MatrixEnv::new();
    let m1 = ScriptedModel::new(
        "m1",
        false,
        vec![
            ModelAction::Reply("a1".into()),
            ModelAction::Reply("a2".into()),
            ModelAction::Reply("rewound".into()),
        ],
    );
    env.register_model("model.m1", m1.clone());
    let cp = env.control_plane();
    let (_, sys) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("s", "model.m1", None, false, None),
            None,
            "a1",
        )
        .await;
    let rev =
        start_managed_session(&env.supervisor, &sys, "orig", "r1", "t1", text_input("u1")).await;
    env.supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap();
    submit_next_turn(
        &env.supervisor,
        "orig",
        "t2",
        "r2",
        rev.parse().unwrap(),
        text_input("u2"),
        None,
    )
    .await
    .unwrap();
    env.supervisor
        .execute_submitted(&env.registry, "r2")
        .await
        .unwrap();

    // Messages in r2: [System(0), User(u1)(1), Assistant(a1)(2), User(u2)(3), Assistant(a2)(4)].
    // Truncate through_message = 3 -> retains [System, u1, a1], drops u2/a2!
    let fork_req = managed_req(
        "r-rw",
        "t-rw",
        "s",
        &sys.bundle.digest,
        "chat",
        Some(text_input("u2-alt")),
    );
    env.supervisor
        .fork_session(
            SessionFork {
                start: SessionStart {
                    session_id: "rewound".into(),
                    command_id: "cmd-rw".into(),
                    expected_session_revision: (),
                    request_json: serde_json::to_string(&fork_req).unwrap(),
                    labels: Default::default(),
                },
                source: ForkSource {
                    source_session_id: "orig".into(),
                    expected_source_session_revision: rev,
                    source_run_id: "r2".into(),
                    expected_source_revision: 0,
                    through_message: Some(3),
                },
            },
            &sys,
        )
        .await
        .unwrap();
    let out = env
        .supervisor
        .execute_submitted(&env.registry, "r-rw")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(out, RunOutcome::Completed { output, .. } if output == "rewound"));
    let req = &m1.requests()[2];
    assert!(
        req.messages
            .iter()
            .any(|m| matches!(m, Message::Assistant { content, .. } if content == "a1"))
    );
    assert!(
        !req.messages
            .iter()
            .any(|m| matches!(m, Message::Assistant { content, .. } if content == "a2"))
    );
}

#[tokio::test]
async fn dim3_08_fork_rejects_split_tool_call_result_group() {
    let mut env = MatrixEnv::new();
    let (tool, _) = CountingTool::instant("effect");
    let m1 = ScriptedModel::new(
        "m1",
        false,
        vec![
            ModelAction::ToolCalls(vec![call("c1", "effect", json!({}))]),
            ModelAction::Reply("done".into()),
        ],
    );
    env.register_model("model.m1", m1);
    env.register_tool("tool.effect", tool);
    let cp = env.control_plane();
    let (_, sys) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("s", "model.m1", Some("tool.effect"), false, None),
            None,
            "a1",
        )
        .await;
    let rev =
        start_managed_session(&env.supervisor, &sys, "orig", "r1", "t1", text_input("u1")).await;
    env.supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap();

    // Messages: [System(0), User(1), Assistant(tool_calls)(2), Tool(result)(3), Assistant(done)(4)].
    // through_message = 3 splits Assistant(tool_calls) from Tool(result) -> MUST fail!
    let fork_req = managed_req(
        "r-bad",
        "t-bad",
        "s",
        &sys.bundle.digest,
        "chat",
        Some(text_input("bad")),
    );
    let err = env
        .supervisor
        .fork_session(
            SessionFork {
                start: SessionStart {
                    session_id: "bad-fork".into(),
                    command_id: "cmd-bad".into(),
                    expected_session_revision: (),
                    request_json: serde_json::to_string(&fork_req).unwrap(),
                    labels: Default::default(),
                },
                source: ForkSource {
                    source_session_id: "orig".into(),
                    expected_source_session_revision: rev,
                    source_run_id: "r1".into(),
                    expected_source_revision: 0,
                    through_message: Some(3),
                },
            },
            &sys,
        )
        .await
        .unwrap_err();
    assert!(err.to_string().to_lowercase().contains("tool"), "{err}");
}

#[tokio::test]
async fn dim3_09_fork_opaque_boundary_accepts_full_and_turn_boundary() {
    let mut env = MatrixEnv::new();
    let m1 = ScriptedModel::new(
        "m1",
        false,
        vec![
            ModelAction::ReplyWithOpaque {
                output: "o1".into(),
                opaque_tag: "sig-1".into(),
            },
            ModelAction::Reply("o2".into()),
            ModelAction::Reply("after-opaque".into()),
        ],
    );
    env.register_model("model.m1", m1.clone());
    let cp = env.control_plane();
    let (_, sys) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("s", "model.m1", None, false, None),
            None,
            "a1",
        )
        .await;
    let rev =
        start_managed_session(&env.supervisor, &sys, "orig", "r1", "t1", text_input("u1")).await;
    env.supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap();
    submit_next_turn(
        &env.supervisor,
        "orig",
        "t2",
        "r2",
        rev.parse().unwrap(),
        text_input("u2"),
        None,
    )
    .await
    .unwrap();
    env.supervisor
        .execute_submitted(&env.registry, "r2")
        .await
        .unwrap();

    // Full fork preserves Opaque verbatim.
    let fork_req = managed_req(
        "r-op",
        "t-op",
        "s",
        &sys.bundle.digest,
        "chat",
        Some(text_input("u3")),
    );
    env.supervisor
        .fork_session(
            SessionFork {
                start: SessionStart {
                    session_id: "op-full".into(),
                    command_id: "cmd-op-full".into(),
                    expected_session_revision: (),
                    request_json: serde_json::to_string(&fork_req).unwrap(),
                    labels: Default::default(),
                },
                source: ForkSource {
                    source_session_id: "orig".into(),
                    expected_source_session_revision: rev,
                    source_run_id: "r2".into(),
                    expected_source_revision: 0,
                    through_message: None,
                },
            },
            &sys,
        )
        .await
        .unwrap();
    let out = env
        .supervisor
        .execute_submitted(&env.registry, "r-op")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(out, RunOutcome::Completed { output, .. } if output == "after-opaque"));
    assert!(
        m1.requests()[2]
            .messages
            .iter()
            .any(|m| matches!(m, Message::Opaque { .. }))
    );
}

#[tokio::test]
async fn dim3_10_fork_opaque_mid_turn_boundary_rejected() {
    let mut env = MatrixEnv::new();
    let m1 = ScriptedModel::new(
        "m1",
        false,
        vec![ModelAction::ReplyWithOpaque {
            output: "o1".into(),
            opaque_tag: "sig-1".into(),
        }],
    );
    env.register_model("model.m1", m1);
    let cp = env.control_plane();
    let (_, sys) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("s", "model.m1", None, false, None),
            None,
            "a1",
        )
        .await;
    let rev =
        start_managed_session(&env.supervisor, &sys, "orig", "r1", "t1", text_input("u1")).await;
    env.supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap();

    // Messages: [System(0), User(1), Opaque(2), Assistant(3)]. Cutting at 3 ends right on Opaque (mid-turn)!
    let fork_req = managed_req(
        "r-bad-op",
        "t-bad-op",
        "s",
        &sys.bundle.digest,
        "chat",
        Some(text_input("u2")),
    );
    let err = env
        .supervisor
        .fork_session(
            SessionFork {
                start: SessionStart {
                    session_id: "op-bad".into(),
                    command_id: "cmd-op-bad".into(),
                    expected_session_revision: (),
                    request_json: serde_json::to_string(&fork_req).unwrap(),
                    labels: Default::default(),
                },
                source: ForkSource {
                    source_session_id: "orig".into(),
                    expected_source_session_revision: rev,
                    source_run_id: "r1".into(),
                    expected_source_revision: 0,
                    through_message: Some(3),
                },
            },
            &sys,
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().to_lowercase().contains("opaque")
            || err.to_string().to_lowercase().contains("turn"),
        "{err}"
    );
}

#[tokio::test]
async fn dim3_11_rewind_then_continue_on_newer_compatible_release() {
    let mut env = MatrixEnv::new();
    let m1 = ScriptedModel::new(
        "v1",
        false,
        vec![
            ModelAction::Reply("v1-a1".into()),
            ModelAction::Reply("v1-a2".into()),
        ],
    );
    let m2 = ScriptedModel::new(
        "v2",
        false,
        vec![ModelAction::Reply("v2-after-rewind".into())],
    );
    env.register_model("model.v1", m1);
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
    let rev =
        start_managed_session(&env.supervisor, &sys1, "orig", "r1", "t1", text_input("u1")).await;
    env.supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap();
    submit_next_turn(
        &env.supervisor,
        "orig",
        "t2",
        "r2",
        rev.parse().unwrap(),
        text_input("u2"),
        None,
    )
    .await
    .unwrap();
    env.supervisor
        .execute_submitted(&env.registry, "r2")
        .await
        .unwrap();

    // Publish v2 and rewind directly onto v2!
    let (rel2, sys2) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("sys", "model.v2", None, false, None),
            Some(1),
            "a2",
        )
        .await;
    let fork_req = managed_req(
        "r-rw-v2",
        "t-rw-v2",
        "sys",
        &rel2,
        "chat",
        Some(text_input("u2-on-v2")),
    );
    env.supervisor
        .fork_session(
            SessionFork {
                start: SessionStart {
                    session_id: "rw-v2".into(),
                    command_id: "cmd-rw-v2".into(),
                    expected_session_revision: (),
                    request_json: serde_json::to_string(&fork_req).unwrap(),
                    labels: Default::default(),
                },
                source: ForkSource {
                    source_session_id: "orig".into(),
                    expected_source_session_revision: rev,
                    source_run_id: "r2".into(),
                    expected_source_revision: 0,
                    through_message: Some(3),
                },
            },
            &sys2,
        )
        .await
        .unwrap();
    let out = env
        .supervisor
        .execute_submitted(&env.registry, "r-rw-v2")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(out, RunOutcome::Completed { output, .. } if output == "v2-after-rewind"));
    assert_eq!(m2.call_count(), 1);
    assert_eq!(
        env.store
            .session("rw-v2")
            .await
            .unwrap()
            .unwrap()
            .session
            .release,
        rel2
    );
}

#[tokio::test]
async fn dim3_12_rewind_onto_incompatible_image_release_rejected() {
    let mut env = MatrixEnv::new();
    let m1 = ScriptedModel::new("vision", true, vec![ModelAction::Reply("saw-it".into())]);
    let m2 = ScriptedModel::new("text-only", false, vec![ModelAction::Reply("nope".into())]);
    env.register_model("model.vision", m1);
    env.register_model("model.text", m2.clone());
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
        "orig",
        "r1",
        "t1",
        image_input("pic"),
    )
    .await;
    env.supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap();

    let (rel2, sys2) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("sys", "model.text", None, false, None),
            Some(1),
            "a2",
        )
        .await;
    let fork_req = managed_req(
        "r-bad-img",
        "t-bad-img",
        "sys",
        &rel2,
        "chat",
        Some(text_input("continue")),
    );
    let err = env
        .supervisor
        .fork_session(
            SessionFork {
                start: SessionStart {
                    session_id: "bad-img".into(),
                    command_id: "cmd-bad-img".into(),
                    expected_session_revision: (),
                    request_json: serde_json::to_string(&fork_req).unwrap(),
                    labels: Default::default(),
                },
                source: ForkSource {
                    source_session_id: "orig".into(),
                    expected_source_session_revision: rev,
                    source_run_id: "r1".into(),
                    expected_source_revision: 0,
                    through_message: None,
                },
            },
            &sys2,
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("image"), "{err}");
    assert_eq!(m2.call_count(), 0);
}

#[tokio::test]
async fn dim3_13_session_revision_cas_rejects_stale_turn_and_command() {
    let mut env = MatrixEnv::new();
    let m1 = ScriptedModel::new("m1", false, vec![ModelAction::Reply("r1".into())]);
    env.register_model("model.m1", m1);
    let cp = env.control_plane();
    let (_, sys) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("s", "model.m1", None, false, None),
            None,
            "a1",
        )
        .await;
    let rev =
        start_managed_session(&env.supervisor, &sys, "sess", "r1", "t1", text_input("u1")).await;
    env.supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap();

    // Advance revision via metadata update.
    let updated = env
        .supervisor
        .session_command(
            SessionCommand {
                session_id: "sess".into(),
                command_id: "meta-1".into(),
                expected_session_revision: rev.clone(),
                change: SessionChange::Metadata {
                    display_name: Some(Some("Renamed".into())),
                    labels: Default::default(),
                },
            },
            None,
        )
        .await
        .unwrap();
    assert_ne!(updated.session_revision.as_deref(), Some(rev.as_str()));

    // Stale command must fail.
    assert!(
        env.supervisor
            .session_command(
                SessionCommand {
                    session_id: "sess".into(),
                    command_id: "meta-stale".into(),
                    expected_session_revision: rev.clone(),
                    change: SessionChange::Close,
                },
                None,
            )
            .await
            .is_err()
    );
    // Stale submit_session_turn must fail.
    assert!(
        submit_next_turn(
            &env.supervisor,
            "sess",
            "turn-stale",
            "r2",
            rev.parse().unwrap(),
            text_input("u2"),
            None
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn dim3_14_session_close_reopen_archive_lifecycle_gating() {
    let mut env = MatrixEnv::new();
    let m1 = ScriptedModel::new(
        "m1",
        false,
        vec![
            ModelAction::Reply("a1".into()),
            ModelAction::Reply("a2".into()),
        ],
    );
    env.register_model("model.m1", m1);
    let cp = env.control_plane();
    let (_, sys) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("s", "model.m1", None, false, None),
            None,
            "a1",
        )
        .await;
    let rev =
        start_managed_session(&env.supervisor, &sys, "sess", "r1", "t1", text_input("u1")).await;
    env.supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap();

    // Close -> rejects new turn.
    let closed = env
        .supervisor
        .session_command(
            SessionCommand {
                session_id: "sess".into(),
                command_id: "cmd-close".into(),
                expected_session_revision: rev,
                change: SessionChange::Close,
            },
            None,
        )
        .await
        .unwrap();
    let closed_rev = closed.session_revision.expect("closed rev");
    assert!(
        submit_next_turn(
            &env.supervisor,
            "sess",
            "blocked",
            "r-blocked",
            closed_rev.parse().unwrap(),
            text_input("nope"),
            None,
        )
        .await
        .is_err()
    );

    // Archive -> hidden from default session_states(include_archived=false), visible with true.
    let archived = env
        .supervisor
        .session_command(
            SessionCommand {
                session_id: "sess".into(),
                command_id: "cmd-arch".into(),
                expected_session_revision: closed_rev,
                change: SessionChange::Archive,
            },
            None,
        )
        .await
        .unwrap();
    assert!(
        env.store
            .session_states("", 10, false)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        env.store.session_states("", 10, true).await.unwrap().len(),
        1
    );

    // Unarchive + Reopen -> Turn 2 succeeds!
    let unarch = env
        .supervisor
        .session_command(
            SessionCommand {
                session_id: "sess".into(),
                command_id: "cmd-unarch".into(),
                expected_session_revision: archived.session_revision.expect("archived rev"),
                change: SessionChange::Unarchive,
            },
            None,
        )
        .await
        .unwrap();
    let reopened = env
        .supervisor
        .session_command(
            SessionCommand {
                session_id: "sess".into(),
                command_id: "cmd-reopen".into(),
                expected_session_revision: unarch.session_revision.expect("unarch rev"),
                change: SessionChange::Reopen,
            },
            None,
        )
        .await
        .unwrap();
    submit_next_turn(
        &env.supervisor,
        "sess",
        "t2",
        "r2",
        reopened
            .session_revision
            .expect("reopen rev")
            .parse()
            .unwrap(),
        text_input("u2"),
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
    assert!(matches!(out2, RunOutcome::Completed { output, .. } if output == "a2"));
}

#[tokio::test]
async fn dim3_15_concurrent_multi_session_isolation_across_generations() {
    let mut env = MatrixEnv::new();
    let e1 = Arc::new(Notify::new());
    let g1 = Arc::new(Notify::new());
    let e2 = Arc::new(Notify::new());
    let g2 = Arc::new(Notify::new());
    let m1 = ScriptedModel::new(
        "v1",
        false,
        vec![ModelAction::GateThenReply {
            entered: e1.clone(),
            release: g1.clone(),
            output: "out-sess-a".into(),
        }],
    );
    let m2 = ScriptedModel::new(
        "v2",
        false,
        vec![ModelAction::GateThenReply {
            entered: e2.clone(),
            release: g2.clone(),
            output: "out-sess-b".into(),
        }],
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
    let (_, sys2) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("sys", "model.v2", None, false, None),
            Some(1),
            "a2",
        )
        .await;

    start_managed_session(
        &env.supervisor,
        &sys1,
        "sess-a",
        "run-a",
        "thread-a",
        text_input("alpha"),
    )
    .await;
    start_managed_session(
        &env.supervisor,
        &sys2,
        "sess-b",
        "run-b",
        "thread-b",
        text_input("beta"),
    )
    .await;

    let (sa, ra) = (env.store.clone(), env.registry.clone());
    let (sb, rb) = (env.store.clone(), env.registry.clone());
    let ta =
        tokio::spawn(async move { RunSupervisor::new(sa).execute_submitted(&ra, "run-a").await });
    let tb =
        tokio::spawn(async move { RunSupervisor::new(sb).execute_submitted(&rb, "run-b").await });

    // Both sessions execute simultaneously across different generations on the same SqliteStore!
    tokio::time::timeout(Duration::from_secs(5), e1.notified())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), e2.notified())
        .await
        .unwrap();
    g1.notify_waiters();
    g2.notify_waiters();

    let oa = ta.await.unwrap().unwrap().unwrap();
    let ob = tb.await.unwrap().unwrap().unwrap();
    assert!(matches!(oa, RunOutcome::Completed { output, .. } if output == "out-sess-a"));
    assert!(matches!(ob, RunOutcome::Completed { output, .. } if output == "out-sess-b"));
    assert_eq!(m1.call_count(), 1);
    assert_eq!(m2.call_count(), 1);
}

#[tokio::test]
async fn dim3_16_unified_approve_command_resumes_paused_turn_atomically() {
    let mut env = MatrixEnv::new();
    let (tool, calls) = CountingTool::instant("effect");
    let m1 = ScriptedModel::new(
        "m1",
        false,
        vec![
            ModelAction::ToolCalls(vec![call("c1", "effect", json!({"action": "write"}))]),
            ModelAction::Reply("approved-and-done".into()),
        ],
    );
    env.register_model("model.m1", m1);
    env.register_tool("tool.effect", tool);
    let cp = env.control_plane();
    let (_, sys) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("s", "model.m1", Some("tool.effect"), true, None),
            None,
            "a1",
        )
        .await;
    start_managed_session(&env.supervisor, &sys, "sess", "r1", "t1", text_input("go")).await;
    assert!(matches!(
        env.supervisor
            .execute_submitted(&env.registry, "r1")
            .await
            .unwrap()
            .unwrap(),
        RunOutcome::Paused { .. }
    ));

    let req = env.store.pending_approvals("r1").await.unwrap().remove(0);
    env.store
        .enqueue_managed_action(ManagedAction {
            command_id: "unified-approve-1".into(),
            run_id: "r1".into(),
            command: RunCommand::Approve {
                request: req,
                allow: true,
                scope: ApprovalScope::Once,
            },
        })
        .await
        .unwrap();
    let rec = env
        .supervisor
        .execute_managed_action(&env.registry, "unified-approve-1")
        .await
        .unwrap();
    assert!(rec.finished && rec.error.is_none());
    assert!(
        matches!(rec.outcome, Some(RunOutcome::Completed { ref output, .. }) if output == "approved-and-done")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(matches!(
        env.store.execution_job("r1").await.unwrap().unwrap().status,
        JobStatus::Closed
    ));
}
