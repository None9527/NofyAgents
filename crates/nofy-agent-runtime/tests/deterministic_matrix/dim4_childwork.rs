//! Dimension 4 (14 cases): `ChildWork` Tree × Fault Tolerance
//! Covers nested attached Agent & Workflow, parallel attached children sharing atomic budget,
//! background `ChildWork` (`mode = 'background'`), `tool.agent_messages`, `AmendBudget` recovery/bounds,
//! parent `Cancel` cascade, targeted child cancel + `ResumeChildCancel`, uncertain root/child/model
//! reconciliation & retry, and `Abandon` sealing + command supersession.

use super::harness::*;
use nofy_agent_runtime::{
    governance::{
        BudgetLimits, BudgetScope, BudgetStore, ModelReconciliation, ModelReconciliationResult,
        ModelRetryCommand,
    },
    mailbox::{InputAddress, MailboxSender},
    model::ModelFailure,
    registry::{ModuleInstance, ModuleRef},
    supervisor::{
        ChildCancelResumeCommand, ChildReconciliation, RootToolReconciliation, RunControlCommand,
        RunSupervisor,
        jobs::{JobStatus, ManagedAction, ProgramSubmission, RunCommand},
    },
    *,
};
use serde_json::{Value, json};
use std::sync::{Arc, atomic::Ordering};
use std::time::Duration;
use tokio::sync::Notify;

/// Build a workflow document whose root runs 1 or 2 child agents in parallel.
fn parallel_child_workflow_doc(
    system_name: &str,
    child_model_factory: &str,
    tool_factory: Option<&str>,
    budget_limits: Option<Value>,
    two_children: bool,
) -> Value {
    let mut modules = vec![
        json!({"reference": mref("cmodel"), "factory": child_model_factory, "config": {}}),
        json!({"reference": mref("cprompt"), "factory": "prompt.static", "config": {"text": "child"}}),
    ];
    let mut child_tools = Vec::new();
    let mut host_gov = Vec::new();
    if let Some(tf) = tool_factory {
        modules.push(json!({"reference": mref("ctools"), "factory": tf, "config": {}}));
        child_tools.push(mref("ctools"));
    }
    if let Some(limits) = budget_limits {
        modules
            .push(json!({"reference": mref("ledger"), "factory": "resource.budget", "config": {}}));
        modules.push(json!({
            "reference": mref("quota"),
            "factory": "governance.budget",
            "config": {"limits": limits},
            "dependencies": {"budget": mref("ledger")}
        }));
        host_gov.push(mref("quota"));
    }
    let nodes = if two_children {
        json!([
            {
                "id": "a",
                "action": {"kind": "agent", "agent": mref("worker_a")},
                "input": {"from": "literal", "value": "task-a"}
            },
            {
                "id": "b",
                "action": {"kind": "agent", "agent": mref("worker_b")},
                "input": {"from": "literal", "value": "task-b"}
            },
            {
                "id": "join",
                "needs": ["a", "b"],
                "action": {"kind": "join", "mode": "all_settled"},
                "input": {"from": "literal", "value": {}}
            }
        ])
    } else {
        json!([
            {
                "id": "a",
                "action": {"kind": "agent", "agent": mref("worker_a")},
                "input": {"from": "literal", "value": "task-a"}
            }
        ])
    };
    let output_node = if two_children { "join" } else { "a" };
    let mut agents = vec![json!({
        "reference": mref("worker_a"),
        "definition": {
            "name": "worker-a",
            "model": mref("cmodel"),
            "prompt": mref("cprompt"),
            "tool_packs": child_tools,
            "settings": {"scope_identity": "hashed_v2"}
        }
    })];
    if two_children {
        agents.push(json!({
            "reference": mref("worker_b"),
            "definition": {
                "name": "worker-b",
                "model": mref("cmodel"),
                "prompt": mref("cprompt"),
                "tool_packs": child_tools,
                "settings": {"scope_identity": "hashed_v2"}
            }
        }));
    }
    json!({
        "schema_version": 1,
        "name": system_name,
        "modules": modules,
        "programs": {
            "flow": {
                "kind": "workflow",
                "input": {},
                "document": {
                    "host": {
                        "name": "flow-host",
                        "governance": host_gov,
                        "scope_identity": "hashed_v2"
                    },
                    "entry": mref("main"),
                    "agents": agents,
                    "workflows": [{
                        "reference": mref("main"),
                        "input_schema": true,
                        "output_schema": true,
                        "nodes": nodes,
                        "output": {"from": "node", "node": output_node}
                    }]
                }
            }
        }
    })
}

#[tokio::test]
async fn dim4_01_nested_attached_child_agent_records_unified_children_table() {
    let mut env = MatrixEnv::new();
    let cm = ScriptedModel::new("child", false, vec![ModelAction::Reply("child-ok".into())]);
    env.register_model("model.child", cm.clone());
    let cp = env.control_plane();
    let doc = parallel_child_workflow_doc("s-child", "model.child", None, None, false);
    let (_, sys) = env.publish_and_apply(&cp, doc, None, "a1").await;
    let prog = sys.program("flow").unwrap();
    env.supervisor
        .submit_program(ProgramSubmission::for_program(prog, "t1", "r1", None).unwrap())
        .await
        .unwrap();
    let out = env
        .supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(out, RunOutcome::Completed { .. }));
    let children = env.store.children("r1").await.unwrap();
    assert!(!children.is_empty());
    assert!(
        children
            .iter()
            .any(|c| c.agent_name == "worker-a" && c.status == "completed")
    );

    // Verify stored inside unified `agent_runtime_children` with mode='attached'.
    let attached_count: i64 = env
        .raw_sql()
        .query_row(
            "SELECT COUNT(*) FROM agent_runtime_children WHERE root_id='r1' AND mode='attached'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(attached_count >= 1);
}

#[tokio::test]
async fn dim4_02_nested_workflow_graph_parallel_children_join() {
    let mut env = MatrixEnv::new();
    let e1 = Arc::new(Notify::new());
    let g1 = Arc::new(Notify::new());
    let e2 = Arc::new(Notify::new());
    let g2 = Arc::new(Notify::new());
    let cm = ScriptedModel::new(
        "child",
        false,
        vec![
            ModelAction::GateThenReply {
                entered: e1.clone(),
                release: g1.clone(),
                output: "res-a".into(),
            },
            ModelAction::GateThenReply {
                entered: e2.clone(),
                release: g2.clone(),
                output: "res-b".into(),
            },
        ],
    );
    env.register_model("model.child", cm.clone());
    let cp = env.control_plane();
    let doc = parallel_child_workflow_doc("s-par", "model.child", None, None, true);
    let (_, sys) = env.publish_and_apply(&cp, doc, None, "a1").await;
    let prog = sys.program("flow").unwrap();
    env.supervisor
        .submit_program(ProgramSubmission::for_program(prog, "t1", "r1", None).unwrap())
        .await
        .unwrap();

    let store1 = env.store.clone();
    let reg1 = env.registry.clone();
    let worker = tokio::spawn(async move {
        RunSupervisor::new(store1)
            .execute_submitted(&reg1, "r1")
            .await
    });
    // Both parallel attached children enter concurrently before either finishes!
    tokio::time::timeout(Duration::from_secs(5), e1.notified())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), e2.notified())
        .await
        .unwrap();
    g1.notify_waiters();
    g2.notify_waiters();

    let out = worker.await.unwrap().unwrap().unwrap();
    assert!(matches!(out, RunOutcome::Completed { .. }));
    assert_eq!(cm.call_count(), 2);
}

#[tokio::test]
async fn dim4_03_parallel_attached_children_share_root_budget_atomically() {
    let mut env = MatrixEnv::new();
    let cm = ScriptedModel::new(
        "child",
        false,
        vec![
            ModelAction::Reply("a".into()),
            ModelAction::Reply("b".into()),
        ],
    );
    env.register_model("model.child", cm.clone());
    let cp = env.control_plane();
    let doc = parallel_child_workflow_doc(
        "s-par-budget",
        "model.child",
        None,
        Some(json!({"max_model_calls": 2, "max_child_calls": 4, "max_active_children": 4})),
        true,
    );
    let (_, sys) = env.publish_and_apply(&cp, doc, None, "a1").await;
    let prog = sys.program("flow").unwrap();
    env.supervisor
        .submit_program(ProgramSubmission::for_program(prog, "t1", "r1", None).unwrap())
        .await
        .unwrap();
    let out = env
        .supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(out, RunOutcome::Completed { .. }));
    let resolved = sys
        .registry()
        .resolve(&[ModuleRef::new("quota", "1")])
        .unwrap();
    let ModuleInstance::Governance(profile) = &resolved.instances[&ModuleRef::new("quota", "1")]
    else {
        panic!("quota");
    };
    let summary = env
        .store
        .inspect(&BudgetScope {
            root_run_id: "r1".into(),
            identity: profile.identity().into(),
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(summary.used.model_calls, 2);
    assert_eq!(summary.active_children, 0);
}

#[tokio::test]
async fn dim4_04_background_child_work_independent_execution_and_ownership() {
    let mut env = MatrixEnv::new();
    let m1 = ScriptedModel::new("m1", false, vec![ModelAction::Reply("parent-ok".into())]);
    let m2 = ScriptedModel::new("bg", false, vec![ModelAction::Reply("bg-ok".into())]);
    env.register_model("model.m1", m1);
    env.register_model("model.bg", m2);
    let cp = env.control_plane();
    let doc = json!({
        "schema_version": 1,
        "name": "s-bg",
        "modules": [
            {"reference": mref("m1"), "factory": "model.m1", "config": {}},
            {"reference": mref("m2"), "factory": "model.bg", "config": {}},
            {"reference": mref("p"), "factory": "prompt.static", "config": {"text": "sys"}}
        ],
        "programs": {
            "chat": {
                "kind": "agent",
                "definition": {
                    "name": "parent",
                    "model": mref("m1"),
                    "prompt": mref("p"),
                    "settings": {"scope_identity": "hashed_v2"}
                }
            },
            "worker": {
                "kind": "agent",
                "definition": {
                    "name": "bg-worker",
                    "model": mref("m2"),
                    "prompt": mref("p"),
                    "settings": {"scope_identity": "hashed_v2"}
                }
            }
        }
    });
    let (rel, sys) = env.publish_and_apply(&cp, doc, None, "a1").await;
    start_managed_session(
        &env.supervisor,
        &sys,
        "sess-bg",
        "r-parent",
        "t-parent",
        text_input("hi"),
    )
    .await;
    env.supervisor
        .execute_submitted(&env.registry, "r-parent")
        .await
        .unwrap();

    // Launch background work owned by sess-bg / r-parent inside unified `agent_runtime_children` (mode='background').
    let bg_req = managed_req(
        "r-bg-1",
        "t-bg-1",
        "s-bg",
        &rel,
        "worker",
        Some(text_input("background job")),
    );
    let admission = env
        .supervisor
        .start_work("sess-bg", "r-parent", "cmd-bg-1", bg_req, &sys, None)
        .await
        .unwrap();
    assert!(
        admission.run_id.starts_with("work-run:"),
        "{}",
        admission.run_id
    );
    assert_eq!(admission.session_id, "sess-bg");

    let bg_count: i64 = env
        .raw_sql()
        .query_row(
            "SELECT COUNT(*) FROM agent_runtime_children WHERE mode='background' AND run_id=?1",
            [&admission.run_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(bg_count, 1);

    let out = env
        .supervisor
        .execute_submitted(&env.registry, &admission.run_id)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(out, RunOutcome::Completed { output, .. } if output == "bg-ok"));
}

#[tokio::test]
async fn dim4_05_agent_messages_inter_tree_collaboration_preserved() {
    let mut env = MatrixEnv::new();
    let m1 = ScriptedModel::new(
        "m1",
        false,
        vec![
            ModelAction::ToolCalls(vec![call(
                "msg-1",
                "agent_messages",
                json!({"action": "send", "message_id": "k1", "to": "r1", "body": "hello-tree"}),
            )]),
            ModelAction::ToolCalls(vec![call(
                "msg-2",
                "agent_messages",
                json!({"action": "read", "after": 0}),
            )]),
            ModelAction::Reply("messages-ok".into()),
        ],
    );
    env.register_model("model.m1", m1.clone());
    let cp = env.control_plane();
    let doc = json!({
        "schema_version": 1,
        "name": "s-msg",
        "modules": [
            {"reference": mref("m"), "factory": "model.m1", "config": {}},
            {"reference": mref("p"), "factory": "prompt.static", "config": {"text": "sys"}},
            {"reference": mref("msgs"), "factory": "tool.agent_messages", "config": {}}
        ],
        "programs": {
            "chat": {
                "kind": "agent",
                "definition": {
                    "name": "msg-agent",
                    "model": mref("m"),
                    "prompt": mref("p"),
                    "tool_packs": [mref("msgs")],
                    "settings": {"scope_identity": "hashed_v2"}
                }
            }
        }
    });
    let (_, sys) = env.publish_and_apply(&cp, doc, None, "a1").await;
    let prog = sys.program("chat").unwrap();
    env.supervisor
        .submit_program(
            ProgramSubmission::for_program(prog, "t1", "r1", Some(text_input("msg"))).unwrap(),
        )
        .await
        .unwrap();
    let out = env
        .supervisor
        .execute_submitted(&env.registry, "r1")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(out, RunOutcome::Completed { output, .. } if output == "messages-ok"));
    assert!(m1.requests()[2].messages.iter().any(
        |m| matches!(m, Message::Tool { content, .. } if content.to_string().contains("hello-tree"))
    ));
}

#[tokio::test]
async fn dim4_06_budget_exceeded_amend_budget_recovers_atomically() {
    let mut env = MatrixEnv::new();
    let (tool, calls) = CountingTool::instant("effect");
    let m1 = ScriptedModel::new(
        "m1",
        false,
        vec![
            ModelAction::ToolCalls(vec![call("c1", "effect", json!({}))]),
            ModelAction::Reply("amended-done".into()),
        ],
    );
    env.register_model("model.m1", m1.clone());
    env.register_tool("tool.effect", tool);
    let cp = env.control_plane();
    let doc = agent_system_doc(
        "s-amend",
        "model.m1",
        Some("tool.effect"),
        false,
        Some(json!({"max_model_calls": 1, "max_tool_calls": 2})),
    );
    let (_, sys) = env.publish_and_apply(&cp, doc, None, "a1").await;
    let prog = sys.program("chat").unwrap();
    env.supervisor
        .submit_program(
            ProgramSubmission::for_program(prog, "t1", "r1", Some(text_input("go"))).unwrap(),
        )
        .await
        .unwrap();
    assert!(matches!(
        env.supervisor
            .execute_submitted(&env.registry, "r1")
            .await
            .unwrap()
            .unwrap(),
        RunOutcome::BudgetExceeded { .. }
    ));

    env.store
        .enqueue_managed_action(ManagedAction {
            command_id: "amend-atomic".into(),
            run_id: "r1".into(),
            command: RunCommand::AmendBudget {
                limits: BudgetLimits {
                    max_model_calls: Some(2),
                    max_tool_calls: Some(2),
                    ..Default::default()
                },
                profile_identity: None,
            },
        })
        .await
        .unwrap();
    let rec = env
        .supervisor
        .execute_managed_action(&env.registry, "amend-atomic")
        .await
        .unwrap();
    assert!(
        matches!(rec.outcome, Some(RunOutcome::Completed { ref output, .. }) if output == "amended-done")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(m1.call_count(), 2);
}

#[tokio::test]
async fn dim4_07_amend_budget_idempotent_replay_and_multiple_increments() {
    let mut env = MatrixEnv::new();
    let (tool, calls) = CountingTool::instant("effect");
    let m1 = ScriptedModel::new(
        "m1",
        false,
        vec![
            ModelAction::ToolCalls(vec![call("c1", "effect", json!({}))]),
            ModelAction::ToolCalls(vec![call("c2", "effect", json!({}))]),
            ModelAction::Reply("double-amended".into()),
        ],
    );
    env.register_model("model.m1", m1.clone());
    env.register_tool("tool.effect", tool);
    let cp = env.control_plane();
    let doc = agent_system_doc(
        "s-amend2",
        "model.m1",
        Some("tool.effect"),
        false,
        Some(json!({"max_model_calls": 1, "max_tool_calls": 4})),
    );
    let (_, sys) = env.publish_and_apply(&cp, doc, None, "a1").await;
    let prog = sys.program("chat").unwrap();
    env.supervisor
        .submit_program(
            ProgramSubmission::for_program(prog, "t1", "r1", Some(text_input("go"))).unwrap(),
        )
        .await
        .unwrap();
    assert!(matches!(
        env.supervisor
            .execute_submitted(&env.registry, "r1")
            .await
            .unwrap()
            .unwrap(),
        RunOutcome::BudgetExceeded { .. }
    ));

    // Increment #1: 1 -> 2 -> hits BudgetExceeded again before call #3.
    env.store
        .enqueue_managed_action(ManagedAction {
            command_id: "inc-1".into(),
            run_id: "r1".into(),
            command: RunCommand::AmendBudget {
                limits: BudgetLimits {
                    max_model_calls: Some(2),
                    max_tool_calls: Some(4),
                    ..Default::default()
                },
                profile_identity: None,
            },
        })
        .await
        .unwrap();
    let r1 = env
        .supervisor
        .execute_managed_action(&env.registry, "inc-1")
        .await
        .unwrap();
    assert!(matches!(
        r1.outcome,
        Some(RunOutcome::BudgetExceeded { .. })
    ));
    // Idempotent replay of inc-1 returns exact cached outcome without running model again.
    let r1_dup = env
        .supervisor
        .execute_managed_action(&env.registry, "inc-1")
        .await
        .unwrap();
    assert!(matches!(
        r1_dup.outcome,
        Some(RunOutcome::BudgetExceeded { .. })
    ));
    assert_eq!(m1.call_count(), 2);

    // Increment #2: 2 -> 3 -> completes!
    env.store
        .enqueue_managed_action(ManagedAction {
            command_id: "inc-2".into(),
            run_id: "r1".into(),
            command: RunCommand::AmendBudget {
                limits: BudgetLimits {
                    max_model_calls: Some(3),
                    max_tool_calls: Some(4),
                    ..Default::default()
                },
                profile_identity: None,
            },
        })
        .await
        .unwrap();
    let r2 = env
        .supervisor
        .execute_managed_action(&env.registry, "inc-2")
        .await
        .unwrap();
    assert!(
        matches!(r2.outcome, Some(RunOutcome::Completed { ref output, .. }) if output == "double-amended")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(m1.call_count(), 3);
}

#[tokio::test]
async fn dim4_08_amend_budget_rejects_lowering_or_exceeding_ceiling() {
    let mut env = MatrixEnv::new();
    let (tool, _) = CountingTool::instant("effect");
    let m1 = ScriptedModel::new(
        "m1",
        false,
        vec![
            ModelAction::ToolCalls(vec![call("c1", "effect", json!({}))]),
            ModelAction::Reply("ok".into()),
        ],
    );
    env.register_model("model.m1", m1);
    env.register_tool("tool.effect", tool);
    let cp = env.control_plane();
    let doc = agent_system_doc(
        "s-ceil",
        "model.m1",
        Some("tool.effect"),
        false,
        Some(json!({"max_model_calls": 1, "max_tool_calls": 2})),
    );
    let (_, sys) = env.publish_and_apply(&cp, doc, None, "a1").await;
    let prog = sys.program("chat").unwrap();
    env.supervisor
        .submit_program(
            ProgramSubmission::for_program(prog, "t1", "r1", Some(text_input("go"))).unwrap(),
        )
        .await
        .unwrap();
    assert!(matches!(
        env.supervisor
            .execute_submitted(&env.registry, "r1")
            .await
            .unwrap()
            .unwrap(),
        RunOutcome::BudgetExceeded { .. }
    ));

    // Attempt to exceed installed ceiling (100) -> rejected!
    env.store
        .enqueue_managed_action(ManagedAction {
            command_id: "too-high".into(),
            run_id: "r1".into(),
            command: RunCommand::AmendBudget {
                limits: BudgetLimits {
                    max_model_calls: Some(999),
                    ..Default::default()
                },
                profile_identity: None,
            },
        })
        .await
        .unwrap();
    let high_res = env
        .supervisor
        .execute_managed_action(&env.registry, "too-high")
        .await
        .unwrap();
    assert!(
        high_res.error.is_some(),
        "must reject above ceiling: {high_res:?}"
    );

    // Attempt to lower below already-used (0 < 1) -> rejected!
    env.store
        .enqueue_managed_action(ManagedAction {
            command_id: "too-low".into(),
            run_id: "r1".into(),
            command: RunCommand::AmendBudget {
                limits: BudgetLimits {
                    max_model_calls: Some(0),
                    ..Default::default()
                },
                profile_identity: None,
            },
        })
        .await
        .unwrap();
    let low_res = env
        .supervisor
        .execute_managed_action(&env.registry, "too-low")
        .await
        .unwrap();
    assert!(
        low_res.error.is_some(),
        "must reject below used: {low_res:?}"
    );
}

#[tokio::test]
async fn dim4_09_parent_cancel_cascades_to_attached_children() {
    let mut env = MatrixEnv::new();
    let entered = Arc::new(Notify::new());
    let cm = ScriptedModel::new(
        "child",
        false,
        vec![ModelAction::Hang {
            entered: entered.clone(),
        }],
    );
    env.register_model("model.child", cm.clone());
    let cp = env.control_plane();
    let doc = parallel_child_workflow_doc("s-cascade", "model.child", None, None, false);
    let (_, sys) = env.publish_and_apply(&cp, doc, None, "a1").await;
    let prog = sys.program("flow").unwrap();
    env.supervisor
        .submit_program(ProgramSubmission::for_program(prog, "t1", "r1", None).unwrap())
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

    // Cancel root -> cascades cancellation immediately through attached child!
    let addr = InputAddress {
        root_run_id: "r1".into(),
        run_id: "r1".into(),
        thread_id: "t1".into(),
        agent: "flow-host".into(),
    };
    env.store.cancel(&addr, "cancel-root").await.unwrap();
    let out = tokio::time::timeout(Duration::from_secs(5), worker)
        .await
        .expect("root cancel must abort hanging attached child promptly")
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(out, RunOutcome::Cancelled { .. }));
    let children = env.store.children("r1").await.unwrap();
    assert!(
        children.iter().any(|c| c.agent_name == "worker-a"),
        "{children:?}"
    );
    let rec = env.store.execution_record("r1").await.unwrap().unwrap();
    assert_eq!(rec.status, "cancelled");
    assert_eq!(cm.call_count(), 1);
}

#[tokio::test]
async fn dim4_10_targeted_child_cancel_and_resume_child_cancel() {
    let mut env = MatrixEnv::new();
    let (tool, calls) = CountingTool::instant("effect");
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let cm = ScriptedModel::new(
        "child",
        false,
        vec![
            ModelAction::ToolCalls(vec![call("c1", "effect", json!({}))]),
            ModelAction::GateThenReply {
                entered: entered.clone(),
                release: release.clone(),
                output: "never".into(),
            },
            ModelAction::Reply("child-resumed".into()),
        ],
    );
    env.register_model("model.child", cm);
    env.register_tool("tool.effect", tool);
    let cp = env.control_plane();
    let doc = parallel_child_workflow_doc(
        "s-tcc",
        "model.child",
        Some("tool.effect"),
        Some(json!({"max_model_calls": 10, "max_tool_calls": 10, "max_child_calls": 10})),
        false,
    );
    let (_, sys) = env.publish_and_apply(&cp, doc, None, "a1").await;
    let prog = sys.program("flow").unwrap();
    env.supervisor
        .submit_program(ProgramSubmission::for_program(prog, "t1", "r1", None).unwrap())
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

    let child = env
        .store
        .children("r1")
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.agent_name == "worker-a")
        .unwrap();
    let caddr = InputAddress {
        root_run_id: "r1".into(),
        run_id: child.run_id,
        thread_id: child.thread_id,
        agent: child.agent_name,
    };
    let cursor = env.store.cancel(&caddr, "cancel-child").await.unwrap();
    assert!(matches!(
        worker.await.unwrap().unwrap().unwrap(),
        RunOutcome::Cancelled { .. }
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Resume targeted child via unified RunCommand::Control(ResumeChildCancel).
    let cmd = ChildCancelResumeCommand {
        command_id: "resume-child-1".into(),
        address: caddr,
        through: cursor,
    };
    env.store
        .enqueue_managed_action(ManagedAction {
            command_id: "resume-child-1".into(),
            run_id: "r1".into(),
            command: RunCommand::Control {
                control: RunControlCommand::ResumeChildCancel(cmd),
            },
        })
        .await
        .unwrap();
    let rec = env
        .supervisor
        .execute_managed_action(&env.registry, "resume-child-1")
        .await
        .unwrap();
    assert!(rec.error.is_none(), "{rec:?}");
    assert!(matches!(rec.outcome, Some(RunOutcome::Completed { .. })));
    // Prior committed tool effect NOT repeated!
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dim4_11_uncertain_root_tool_reconcile_recovers_without_redispatch() {
    let mut env = MatrixEnv::new();
    let (tool, calls, entered) = CountingTool::hanging("effect");
    let c = call("root-u1", "effect", json!({"n": 7}));
    let m1 = ScriptedModel::new(
        "m1",
        false,
        vec![
            ModelAction::ToolCalls(vec![c.clone()]),
            ModelAction::Reply("root-reconciled".into()),
        ],
    );
    env.register_model("model.m1", m1);
    env.register_tool("tool.effect", tool);
    let cp = env.control_plane();
    let doc = agent_system_doc(
        "s-ur",
        "model.m1",
        Some("tool.effect"),
        false,
        Some(json!({"max_model_calls": 5, "max_tool_calls": 5})),
    );
    let (_, sys) = env.publish_and_apply(&cp, doc, None, "a1").await;
    let prog = sys.program("chat").unwrap();
    env.supervisor
        .submit_program(
            ProgramSubmission::for_program(prog, "t1", "r1", Some(text_input("do"))).unwrap(),
        )
        .await
        .unwrap();

    let store1 = env.store.clone();
    let reg1 = env.registry.clone();
    let h = tokio::spawn(async move {
        RunSupervisor::new(store1)
            .with_lease_ttl(Duration::from_millis(500))
            .unwrap()
            .execute_submitted(&reg1, "r1")
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    h.abort();
    let _ = h.await;
    env.clock.advance_ms(600);
    assert!(matches!(
        env.supervisor
            .execute_submitted(&env.registry, "r1")
            .await
            .unwrap()
            .unwrap(),
        RunOutcome::Paused { .. }
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let seq = env
        .store
        .root_recovery_target("r1")
        .await
        .unwrap()
        .unwrap()
        .model_sequence;
    env.store
        .enqueue_managed_action(ManagedAction {
            command_id: "reconcile-root".into(),
            run_id: "r1".into(),
            command: RunCommand::ReconcileRootTool {
                receipt: RootToolReconciliation {
                    model_sequence: seq,
                    call: c,
                    result: json!({"applied": true}),
                    is_error: false,
                },
            },
        })
        .await
        .unwrap();
    let rec = env
        .supervisor
        .execute_managed_action(&env.registry, "reconcile-root")
        .await
        .unwrap();
    assert!(
        matches!(rec.outcome, Some(RunOutcome::Completed { ref output, .. }) if output == "root-reconciled")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dim4_12_uncertain_child_tool_reconcile_recovers_tree() {
    let mut env = MatrixEnv::new();
    let (tool, calls, entered) = CountingTool::hanging("effect");
    let c = call("child-u1", "effect", json!({"k": "v"}));
    let cm = ScriptedModel::new(
        "child",
        false,
        vec![
            ModelAction::ToolCalls(vec![c.clone()]),
            ModelAction::Reply("child-reconciled".into()),
        ],
    );
    env.register_model("model.child", cm);
    env.register_tool("tool.effect", tool);
    let cp = env.control_plane();
    let doc = parallel_child_workflow_doc(
        "s-uc",
        "model.child",
        Some("tool.effect"),
        Some(json!({"max_model_calls": 5, "max_tool_calls": 5, "max_child_calls": 5})),
        false,
    );
    let (_, sys) = env.publish_and_apply(&cp, doc, None, "a1").await;
    let prog = sys.program("flow").unwrap();
    env.supervisor
        .submit_program(ProgramSubmission::for_program(prog, "t1", "r1", None).unwrap())
        .await
        .unwrap();

    let store1 = env.store.clone();
    let reg1 = env.registry.clone();
    let h = tokio::spawn(async move {
        RunSupervisor::new(store1)
            .with_lease_ttl(Duration::from_millis(500))
            .unwrap()
            .execute_submitted(&reg1, "r1")
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    h.abort();
    let _ = h.await;
    env.clock.advance_ms(600);
    assert!(matches!(
        env.supervisor
            .execute_submitted(&env.registry, "r1")
            .await
            .unwrap()
            .unwrap(),
        RunOutcome::Paused { .. }
    ));
    let child = env
        .store
        .children("r1")
        .await
        .unwrap()
        .into_iter()
        .find(|ch| ch.agent_name == "worker-a")
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let target = env
        .store
        .child_recovery_targets("r1", None, 10)
        .await
        .unwrap()
        .targets
        .remove(0);
    env.store
        .enqueue_managed_action(ManagedAction {
            command_id: "reconcile-child".into(),
            run_id: "r1".into(),
            command: RunCommand::ReconcileChild {
                receipt: ChildReconciliation {
                    child_run_id: child.run_id,
                    model_sequence: target.model_sequence,
                    call: c,
                    result: json!({"settled": true}),
                    is_error: false,
                },
            },
        })
        .await
        .unwrap();
    let rec = env
        .supervisor
        .execute_managed_action(&env.registry, "reconcile-child")
        .await
        .unwrap();
    assert!(rec.error.is_none(), "{rec:?}");
    assert!(matches!(rec.outcome, Some(RunOutcome::Completed { .. })));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dim4_13_uncertain_model_reconcile_and_retry_model_control() {
    let mut env = MatrixEnv::new();
    let entered = Arc::new(Notify::new());
    let m1 = ScriptedModel::new(
        "m1",
        false,
        vec![
            ModelAction::Hang {
                entered: entered.clone(),
            },
            ModelAction::Reply("retried-ok".into()),
        ],
    );
    env.register_model("model.m1", m1.clone());
    let cp = env.control_plane();
    let doc = agent_system_doc(
        "s-um",
        "model.m1",
        None,
        false,
        Some(json!({"max_model_calls": 5})),
    );
    let (_, sys) = env.publish_and_apply(&cp, doc, None, "a1").await;
    let prog = sys.program("chat").unwrap();
    env.supervisor
        .submit_program(
            ProgramSubmission::for_program(prog, "t1", "r1", Some(text_input("ask"))).unwrap(),
        )
        .await
        .unwrap();

    // Crash mid-model call -> uncertain model dispatch!
    let store1 = env.store.clone();
    let reg1 = env.registry.clone();
    let h = tokio::spawn(async move {
        RunSupervisor::new(store1)
            .with_lease_ttl(Duration::from_millis(500))
            .unwrap()
            .execute_submitted(&reg1, "r1")
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    h.abort();
    let _ = h.await;
    env.clock.advance_ms(600);
    assert!(matches!(
        env.supervisor
            .execute_submitted(&env.registry, "r1")
            .await
            .unwrap()
            .unwrap(),
        RunOutcome::Paused { .. }
    ));

    // Step 1: Reconcile uncertain model dispatch as failed (not executed remotely).
    let targets = env
        .supervisor
        .model_reconciliation_targets("r1", "r1")
        .await
        .unwrap();
    assert_eq!(targets.len(), 1);
    env.store
        .enqueue_managed_action(ManagedAction {
            command_id: "rec-model-1".into(),
            run_id: "r1".into(),
            command: RunCommand::ReconcileModel {
                receipt: Box::new(ModelReconciliation {
                    ticket: targets[0].ticket.clone(),
                    result: ModelReconciliationResult::Failed {
                        failure: ModelFailure {
                            category: "provider_aborted".into(),
                            message: "confirmed no remote response".into(),
                            status: None,
                            retryable: true,
                            retry_after_ms: None,
                            code: None,
                            details: Value::Null,
                        },
                    },
                }),
            },
        })
        .await
        .unwrap();
    let settled_fail = env
        .supervisor
        .execute_managed_action(&env.registry, "rec-model-1")
        .await
        .unwrap();
    assert!(settled_fail.error.is_some());

    // Step 2: Explicitly authorize RetryModel via unified RunCommand::Control(RetryModel).
    let retry_ticket = prog
        .agent
        .clone()
        .with_checkpointer(Arc::new(env.store.clone()))
        .model_retry_ticket("t1", "r1")
        .await
        .unwrap()
        .unwrap();
    env.store
        .enqueue_managed_action(ManagedAction {
            command_id: "retry-model-1".into(),
            run_id: "r1".into(),
            command: RunCommand::Control {
                control: RunControlCommand::RetryModel(ModelRetryCommand {
                    command_id: "retry-model-1".into(),
                    ticket: retry_ticket,
                }),
            },
        })
        .await
        .unwrap();
    let ok = env
        .supervisor
        .execute_managed_action(&env.registry, "retry-model-1")
        .await
        .unwrap();
    assert!(ok.error.is_none(), "{ok:?}");
    assert!(
        matches!(ok.outcome, Some(RunOutcome::Completed { ref output, .. }) if output == "retried-ok")
    );
    assert_eq!(m1.call_count(), 2);
}

#[tokio::test]
async fn dim4_14_abandon_seals_thread_and_supersedes_pending_commands() {
    let mut env = MatrixEnv::new();
    let (tool, calls) = CountingTool::instant("effect");
    let m1 = ScriptedModel::new(
        "m1",
        false,
        vec![
            ModelAction::ToolCalls(vec![call("c1", "effect", json!({}))]),
            ModelAction::Reply("never".into()),
        ],
    );
    env.register_model("model.m1", m1);
    env.register_tool("tool.effect", tool);
    let cp = env.control_plane();
    let (_, sys) = env
        .publish_and_apply(
            &cp,
            agent_system_doc("s-ab", "model.m1", Some("tool.effect"), true, None),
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

    // Enqueue a pending Resume action AND an Abandon command.
    env.store
        .enqueue_managed_action(ManagedAction {
            command_id: "pending-resume".into(),
            run_id: "r1".into(),
            command: RunCommand::Resume,
        })
        .await
        .unwrap();
    env.store
        .enqueue_managed_action(ManagedAction {
            command_id: "abandon-1".into(),
            run_id: "r1".into(),
            command: RunCommand::Abandon {
                reason: "operator retired stuck thread".into(),
                acknowledge_unresolved: true,
            },
        })
        .await
        .unwrap();

    let rec = env
        .supervisor
        .execute_managed_action(&env.registry, "abandon-1")
        .await
        .unwrap();
    assert!(rec.finished && rec.error.is_none());
    let receipt = rec.abandonment.expect("abandonment receipt");
    assert_eq!(receipt.run_id, "r1");
    assert_eq!(receipt.superseded_commands, 1);
    assert!(matches!(
        env.store.execution_job("r1").await.unwrap().unwrap().status,
        JobStatus::Abandoned
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Sealed thread refuses new commands and re-execution!
    assert!(
        env.store
            .enqueue_managed_action(ManagedAction {
                command_id: "after-abandon".into(),
                run_id: "r1".into(),
                command: RunCommand::Resume,
            })
            .await
            .is_err()
    );
    assert!(
        env.supervisor
            .execute_submitted(&env.registry, "r1")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn dim4_15_amend_budget_partial_patch_preserves_limits_and_rejects_elapsed_duration() {
    let mut env = MatrixEnv::new();
    let (tool, calls) = CountingTool::instant("effect");
    let m1 = ScriptedModel::new(
        "m1",
        false,
        vec![
            ModelAction::ToolCalls(vec![call("c1", "effect", json!({}))]),
            ModelAction::Reply("partial-amended-ok".into()),
        ],
    );
    env.register_model("model.m1", m1.clone());
    env.register_tool("tool.effect", tool);
    let cp = env.control_plane();
    // Tighter profile limits than host ceilings (ceilings: steps=100, model=100, tool=100, duration=600_000).
    let doc = agent_system_doc(
        "s-partial",
        "model.m1",
        Some("tool.effect"),
        false,
        Some(json!({
            "max_model_calls": 1,
            "max_tool_calls": 2,
            "max_steps": 5,
            "max_duration_ms": 10_000
        })),
    );
    let (_, sys) = env.publish_and_apply(&cp, doc, None, "a1").await;
    let prog = sys.program("chat").unwrap();
    env.supervisor
        .submit_program(
            ProgramSubmission::for_program(prog, "t1", "r1", Some(text_input("go"))).unwrap(),
        )
        .await
        .unwrap();
    assert!(matches!(
        env.supervisor
            .execute_submitted(&env.registry, "r1")
            .await
            .unwrap()
            .unwrap(),
        RunOutcome::BudgetExceeded { .. }
    ));

    // Advance SimClock by 1,500ms -> amending max_duration_ms <= 1,500ms MUST fail!
    env.clock.advance_ms(1_500);
    for bad_duration in [1_000_u64, 1_500_u64] {
        let cmd_id = format!("bad-dur-{bad_duration}");
        env.store
            .enqueue_managed_action(ManagedAction {
                command_id: cmd_id.clone(),
                run_id: "r1".into(),
                command: RunCommand::AmendBudget {
                    limits: BudgetLimits {
                        max_duration_ms: Some(bad_duration),
                        ..Default::default()
                    },
                    profile_identity: None,
                },
            })
            .await
            .unwrap();
        let res = env
            .supervisor
            .execute_managed_action(&env.registry, &cmd_id)
            .await
            .unwrap();
        assert!(
            res.error
                .as_deref()
                .is_some_and(|e| e.contains("elapsed budget duration")),
            "expected elapsed duration rejection for {bad_duration}: {res:?}"
        );
    }

    // Partial AmendBudget (ONLY max_model_calls specified) MUST preserve tighter unmodified fields!
    env.store
        .enqueue_managed_action(ManagedAction {
            command_id: "partial-ok".into(),
            run_id: "r1".into(),
            command: RunCommand::AmendBudget {
                limits: BudgetLimits {
                    max_model_calls: Some(3),
                    ..Default::default()
                },
                profile_identity: None,
            },
        })
        .await
        .unwrap();
    let rec = env
        .supervisor
        .execute_managed_action(&env.registry, "partial-ok")
        .await
        .unwrap();
    assert!(
        matches!(rec.outcome, Some(RunOutcome::Completed { ref output, .. }) if output == "partial-amended-ok"),
        "{rec:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(m1.call_count(), 2);

    // Idempotent replay succeeds with identical cached outcome.
    let replay = env
        .supervisor
        .execute_managed_action(&env.registry, "partial-ok")
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(&replay.outcome).unwrap(),
        serde_json::to_value(&rec.outcome).unwrap()
    );

    // Inspect ledger: unmodified fields preserved verbatim (NOT escalated to host ceilings or None)!
    let resolved = sys
        .registry()
        .resolve(&[ModuleRef::new("quota", "1")])
        .unwrap();
    let ModuleInstance::Governance(profile) = &resolved.instances[&ModuleRef::new("quota", "1")]
    else {
        panic!("quota");
    };
    let summary = env
        .store
        .inspect(&BudgetScope {
            root_run_id: "r1".into(),
            identity: profile.identity().into(),
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(summary.spec.limits.max_model_calls, Some(3));
    assert_eq!(summary.spec.limits.max_tool_calls, Some(2));
    assert_eq!(summary.spec.limits.max_steps, Some(5));
    assert_eq!(summary.spec.limits.max_duration_ms, Some(10_000));
}
