#![cfg(feature = "sqlite")]
#[path = "sessions/policy.rs"]
mod session_policy_tests;
use nofy_agent_runtime::{
    durable::{Clock, SqliteStore},
    governance::*,
    registry::*,
    supervisor::{RunSupervisor, jobs::*},
    system::*,
    *,
};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

struct TestClock(AtomicU64);
impl Clock for TestClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}
struct CountingModel(Arc<AtomicUsize>);
#[async_trait::async_trait]
impl Model for CountingModel {
    async fn request_bound(
        &self,
        _: &ModelRequest,
        _: &RunContext,
    ) -> Result<model::ModelRequestBound, Error> {
        Ok(model::ModelRequestBound {
            max_calls: 1,
            max_input_tokens: Some(10),
            max_output_tokens: Some(5),
        })
    }
    async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ModelResponse {
            output: "answer".into(),
            input_tokens: 3,
            output_tokens: 2,
            ..Default::default()
        })
    }
}
struct ResetBindings;
impl context::ContextBinding for ResetBindings {
    fn bind(&self, context: &mut RunContext) -> Result<(), Error> {
        context.capabilities = Default::default();
        Ok(())
    }
}
fn r(id: &str) -> Value {
    json!({"id":id,"version":"1"})
}
fn setup(
    path: &Path,
    max_calls: u64,
) -> (
    SqliteStore,
    ModuleRegistry,
    CompiledSystem,
    Arc<AtomicUsize>,
    Arc<TestClock>,
    BudgetScope,
) {
    let clock = Arc::new(TestClock(AtomicU64::new(1000)));
    let store = SqliteStore::open_with_clock(&path.join("runtime.sqlite"), clock.clone()).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut registry = ModuleRegistry::default();
    registry
        .register_factory(Arc::new(
            governance::declarative::BudgetResourceFactory::new(
                Arc::new(store.clone()),
                "sessions-test",
                BudgetLimits::default(),
                1,
            )
            .unwrap(),
        ))
        .unwrap();
    registry
        .register_factory(Arc::new(governance::declarative::ConnectedBudgetFactory))
        .unwrap();
    registry
        .register_factory(Arc::new(InstanceFactory::new(
            "model.count",
            "1",
            ModuleInstance::Model(Arc::new(CountingModel(calls.clone()))),
        )))
        .unwrap();
    registry
        .register_factory(Arc::new(InstanceFactory::new(
            "binding.reset",
            "1",
            ModuleInstance::Binding(Arc::new(ResetBindings)),
        )))
        .unwrap();
    registry
        .register_factory(Arc::new(StaticPromptFactory))
        .unwrap();
    let system = compile_system(serde_json::from_value(json!({"schema_version":1,"name":"session-system","modules":[
        {"reference":r("model"),"factory":"model.count","config":{}},
        {"reference":r("prompt"),"factory":"prompt.static","config":{"text":"preserve conversation"}},
        {"reference":r("reset"),"factory":"binding.reset","config":{}},
        {"reference":r("ledger"),"factory":"resource.budget","config":{}},
        {"reference":r("budget"),"factory":"governance.budget","config":{"limits":{"max_model_calls":max_calls,"max_duration_ms":60000}},"dependencies":{"budget":r("ledger")}}
    ],"required_governance":[r("budget")],"programs":{"chat":{"kind":"agent","definition":{"name":"chat","model":r("model"),"prompt":r("prompt"),"bindings":[r("reset")]}}}})).unwrap(), &registry).unwrap();
    let resolved = system
        .registry()
        .resolve(&[ModuleRef::new("budget", "1")])
        .unwrap();
    let ModuleInstance::Governance(profile) = &resolved.instances[&ModuleRef::new("budget", "1")]
    else {
        panic!("profile")
    };
    let scope = BudgetScope {
        root_run_id: "one".into(),
        identity: profile.identity().into(),
    };
    (store, registry, system, calls, clock, scope)
}
fn request(system: &CompiledSystem, run: &str) -> ManagedRunRequest {
    ManagedRunRequest {
        approval_mode: None,
        run_id: run.into(),
        thread_id: "thread".into(),
        system: "session-system".into(),
        release: system.bundle.digest.clone(),
        program: "chat".into(),
        input: Some(PendingInterjection {
            text: run.to_owned(),
            attachments: vec![],
        }),
        parameters: None,
    }
}
fn session() -> SessionRequest {
    SessionRequest {
        id: "conversation".into(),
        root_run_id: "one".into(),
    }
}
async fn checkpoint(store: &SqliteStore) -> Checkpoint {
    store.load(&key()).await.unwrap().unwrap()
}
fn key() -> String {
    "4:chatthread".into()
}

#[tokio::test]
async fn continuous_roots_keep_original_ledger_deadline_inputs_and_immutable_submissions() {
    let dir = tempfile::tempdir().unwrap();
    let (store, registry, system, calls, clock, scope) = setup(dir.path(), 2);
    let supervisor = RunSupervisor::new(store.clone());
    for id in ["one", "two", "three"] {
        supervisor
            .submit_managed(request(&system, id), &system)
            .await
            .unwrap();
    }
    let before = store.execution_job("two").await.unwrap().unwrap();
    let enrolled = supervisor.create_session(session()).await.unwrap();
    assert_eq!(enrolled.session.budget_root_run_id, "one");
    assert!(enrolled.active_run_id.is_none());
    assert!(matches!(
        supervisor
            .execute_submitted(&registry, "one")
            .await
            .unwrap(),
        Some(RunOutcome::Completed { .. })
    ));
    let first = store.inspect(&scope).await.unwrap().unwrap();
    assert_eq!(first.used.model_calls, 1);
    clock.0.store(2000, Ordering::SeqCst);
    assert!(matches!(
        supervisor
            .execute_submitted(&registry, "two")
            .await
            .unwrap(),
        Some(RunOutcome::Completed { .. })
    ));
    let second = store.inspect(&scope).await.unwrap().unwrap();
    assert_eq!(second.used.model_calls, 2);
    assert_eq!(second.used.input_tokens, 6);
    assert_eq!(second.used.output_tokens, 4);
    assert_eq!(second.created_at_ms, first.created_at_ms);
    assert_eq!(second.deadline_ms, first.deadline_ms);
    let mut new_scope = scope.clone();
    new_scope.root_run_id = "two".into();
    assert!(store.inspect(&new_scope).await.unwrap().is_none());
    let after = store.execution_job("two").await.unwrap().unwrap();
    assert_eq!(before.digest, after.digest);
    assert_eq!(
        serde_json::to_value(before.submission).unwrap(),
        serde_json::to_value(after.submission).unwrap()
    );
    let cp = checkpoint(&store).await;
    let messages = serde_json::to_string(&cp.state.messages).unwrap();
    assert!(messages.contains("one") && messages.contains("two"));
    assert_eq!(cp.state.execution_run_id.as_deref(), Some("two"));
    assert_eq!(
        cp.state.input_progress.initial.as_ref().unwrap().run_id,
        "two"
    );
    assert!(matches!(
        supervisor
            .execute_submitted(&registry, "three")
            .await
            .unwrap(),
        Some(RunOutcome::BudgetExceeded { .. })
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        store
            .inspect(&scope)
            .await
            .unwrap()
            .unwrap()
            .used
            .model_calls,
        2
    );
    let turns = store.session_turns("conversation", 0, 10).await.unwrap();
    assert_eq!(
        turns.iter().map(|t| t.run_id.as_str()).collect::<Vec<_>>(),
        ["one", "two", "three"]
    );
    assert_eq!(
        store
            .session_turns("conversation", turns[0].sequence, 1)
            .await
            .unwrap()[0]
            .run_id,
        "two"
    );
    assert_eq!(
        store
            .session("conversation")
            .await
            .unwrap()
            .unwrap()
            .active_run_id
            .as_deref(),
        Some("three")
    );
    let cp = serde_json::to_value(checkpoint(&store).await).unwrap();
    assert!(matches!(
        supervisor
            .execute_submitted(&registry, "one")
            .await
            .unwrap(),
        Some(RunOutcome::Completed { .. })
    ));
    assert_eq!(cp, serde_json::to_value(checkpoint(&store).await).unwrap());
}

#[tokio::test]
async fn existing_first_root_adoption_and_ack_loss_do_not_reset_spent_budget() {
    let dir = tempfile::tempdir().unwrap();
    let (store, registry, system, calls, _, scope) = setup(dir.path(), 1);
    let supervisor = RunSupervisor::new(store.clone());
    for id in ["one", "two"] {
        supervisor
            .submit_managed(request(&system, id), &system)
            .await
            .unwrap();
    }
    supervisor
        .execute_submitted(&registry, "one")
        .await
        .unwrap();
    let before = store.inspect(&scope).await.unwrap().unwrap();
    let original = supervisor.create_session(session()).await.unwrap();
    // An exact retry is a read, even while a different worker holds the lease.
    let lease = store
        .acquire(key(), "other", std::time::Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(&original).unwrap(),
        serde_json::to_value(supervisor.create_session(session()).await.unwrap()).unwrap()
    );
    store.release(&lease).await.unwrap();
    assert!(matches!(
        supervisor
            .execute_submitted(&registry, "two")
            .await
            .unwrap(),
        Some(RunOutcome::BudgetExceeded { .. })
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let after = store.inspect(&scope).await.unwrap().unwrap();
    assert_eq!(before.used, after.used);
    assert_eq!(before.deadline_ms, after.deadline_ms);
}

#[tokio::test]
async fn no_opt_in_retains_legacy_independent_root_budgets_and_retroactive_merge_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let (store, registry, system, calls, _, scope) = setup(dir.path(), 1);
    let supervisor = RunSupervisor::new(store.clone());
    for id in ["one", "two"] {
        supervisor
            .submit_managed(request(&system, id), &system)
            .await
            .unwrap();
        assert!(matches!(
            supervisor.execute_submitted(&registry, id).await.unwrap(),
            Some(RunOutcome::Completed { .. })
        ));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        store
            .inspect(&scope)
            .await
            .unwrap()
            .unwrap()
            .used
            .model_calls,
        1
    );
    let mut scope = scope;
    scope.root_run_id = "two".into();
    assert_eq!(
        store
            .inspect(&scope)
            .await
            .unwrap()
            .unwrap()
            .used
            .model_calls,
        1
    );
    assert!(supervisor.create_session(session()).await.is_err());
    assert!(
        supervisor
            .create_session(SessionRequest {
                id: "late".into(),
                root_run_id: "two".into()
            })
            .await
            .is_err()
    );
    assert!(store.sessions("", 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn enrollment_is_fenced_unique_bounded_and_reopen_preserves_absolute_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let (store, registry, system, calls, clock, scope) = setup(dir.path(), 10);
    let supervisor = RunSupervisor::new(store.clone());
    for id in ["one", "two"] {
        supervisor
            .submit_managed(request(&system, id), &system)
            .await
            .unwrap();
    }
    let lease = store
        .acquire(key(), "other", std::time::Duration::from_secs(30))
        .await
        .unwrap();
    assert!(supervisor.create_session(session()).await.is_err());
    assert!(store.session("conversation").await.unwrap().is_none());
    store.release(&lease).await.unwrap();
    let original = supervisor.create_session(session()).await.unwrap().session;
    assert!(
        supervisor
            .create_session(SessionRequest {
                id: "alias".into(),
                root_run_id: "one".into()
            })
            .await
            .is_err()
    );
    assert!(
        supervisor
            .create_session(SessionRequest {
                id: "conversation".into(),
                root_run_id: "two".into()
            })
            .await
            .is_err()
    );
    assert!(store.session_turns("conversation", 0, 0).await.is_err());
    assert!(
        store
            .session_turns("conversation", u64::MAX, 1)
            .await
            .is_err()
    );
    assert!(store.sessions("", 257).await.is_err());
    assert!(store.sessions("conversation", 10).await.unwrap().is_empty());
    supervisor
        .execute_submitted(&registry, "one")
        .await
        .unwrap();
    let before = store.inspect(&scope).await.unwrap().unwrap();
    let reopened = SqliteStore::open_with_clock(&store.path().unwrap(), clock.clone()).unwrap();
    assert_eq!(
        serde_json::to_value(&original).unwrap(),
        serde_json::to_value(
            reopened
                .session("conversation")
                .await
                .unwrap()
                .unwrap()
                .session
        )
        .unwrap()
    );
    clock
        .0
        .store(before.deadline_ms.unwrap() + 1, Ordering::SeqCst);
    let recovered = RunSupervisor::new(reopened.clone());
    assert!(matches!(
        recovered.execute_submitted(&registry, "two").await.unwrap(),
        Some(RunOutcome::BudgetExceeded { .. })
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let after = reopened.inspect(&scope).await.unwrap().unwrap();
    assert_eq!(before.used, after.used);
    assert_eq!(before.created_at_ms, after.created_at_ms);
    assert_eq!(before.deadline_ms, after.deadline_ms);
    assert_eq!(
        reopened
            .execution_job("two")
            .await
            .unwrap()
            .unwrap()
            .submission
            .input
            .unwrap()
            .text,
        "two"
    );
}

#[tokio::test]
async fn queued_cancellation_preserves_input_and_does_not_consume_session_budget() {
    let dir = tempfile::tempdir().unwrap();
    let (store, registry, system, calls, _, scope) = setup(dir.path(), 2);
    let supervisor = RunSupervisor::new(store.clone());
    for id in ["one", "two", "three"] {
        supervisor
            .submit_managed(request(&system, id), &system)
            .await
            .unwrap();
    }
    supervisor.create_session(session()).await.unwrap();
    supervisor
        .execute_submitted(&registry, "one")
        .await
        .unwrap();
    let original = store.execution_job("two").await.unwrap().unwrap();
    supervisor.cancel_submitted("two").await.unwrap();
    assert!(
        supervisor
            .execute_submitted(&registry, "two")
            .await
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        supervisor
            .execute_submitted(&registry, "three")
            .await
            .unwrap(),
        Some(RunOutcome::Completed { .. })
    ));
    let cancelled = store.execution_job("two").await.unwrap().unwrap();
    assert!(matches!(cancelled.status, JobStatus::Cancelled));
    assert_eq!(cancelled.digest, original.digest);
    assert_eq!(cancelled.submission.input.unwrap().text, "two");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        store
            .inspect(&scope)
            .await
            .unwrap()
            .unwrap()
            .used
            .model_calls,
        2
    );
    assert_eq!(
        store
            .session_turns("conversation", 0, 10)
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn corrupt_session_cannot_change_owner_or_dispatch_another_model() {
    let dir = tempfile::tempdir().unwrap();
    let (store, registry, system, calls, _, _) = setup(dir.path(), 3);
    let supervisor = RunSupervisor::new(store.clone());
    for id in ["one", "two"] {
        supervisor
            .submit_managed(request(&system, id), &system)
            .await
            .unwrap();
    }
    supervisor.create_session(session()).await.unwrap();
    supervisor
        .execute_submitted(&registry, "one")
        .await
        .unwrap();
    let cp = serde_json::to_value(checkpoint(&store).await).unwrap();
    let db = rusqlite::Connection::open(store.path().unwrap()).unwrap();
    db.execute("UPDATE agent_runtime_sessions SET digest='corrupt'", [])
        .unwrap();
    assert!(
        supervisor
            .execute_submitted(&registry, "two")
            .await
            .is_err()
    );
    assert!(store.execution_record("two").await.unwrap().is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(cp, serde_json::to_value(checkpoint(&store).await).unwrap());
    let count: u64 = db
        .query_row(
            "SELECT COUNT(*) FROM agent_runtime_session_turns",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    let owner: String = db
        .query_row("SELECT active_run FROM agent_runtime_threads", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(owner, "one");
}

#[tokio::test]
async fn transaction_failures_leave_no_half_session_or_half_turn_and_retry_keeps_input_once() {
    let dir = tempfile::tempdir().unwrap();
    let (store, registry, system, calls, _, scope) = setup(dir.path(), 2);
    let supervisor = RunSupervisor::new(store.clone());
    for id in ["one", "two"] {
        supervisor
            .submit_managed(request(&system, id), &system)
            .await
            .unwrap();
    }
    let db = rusqlite::Connection::open(store.path().unwrap()).unwrap();
    db.execute_batch("CREATE TRIGGER fail_member BEFORE INSERT ON agent_runtime_session_turns BEGIN SELECT RAISE(ABORT,'injected member failure'); END;").unwrap();
    assert!(supervisor.create_session(session()).await.is_err());
    assert!(store.session("conversation").await.unwrap().is_none());
    db.execute_batch("DROP TRIGGER fail_member").unwrap();
    supervisor.create_session(session()).await.unwrap();
    supervisor
        .execute_submitted(&registry, "one")
        .await
        .unwrap();
    let cp = serde_json::to_value(checkpoint(&store).await).unwrap();
    db.execute_batch("CREATE TRIGGER fail_run BEFORE INSERT ON agent_runtime_runs WHEN NEW.id='two' BEGIN SELECT RAISE(ABORT,'injected run failure'); END;").unwrap();
    assert!(
        supervisor
            .execute_submitted(&registry, "two")
            .await
            .is_err()
    );
    assert_eq!(
        store
            .session_turns("conversation", 0, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        store
            .session("conversation")
            .await
            .unwrap()
            .unwrap()
            .active_run_id
            .as_deref(),
        Some("one")
    );
    assert!(store.execution_record("two").await.unwrap().is_none());
    assert_eq!(cp, serde_json::to_value(checkpoint(&store).await).unwrap());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    db.execute_batch("DROP TRIGGER fail_run").unwrap();
    assert!(matches!(
        supervisor
            .execute_submitted(&registry, "two")
            .await
            .unwrap(),
        Some(RunOutcome::Completed { .. })
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        store
            .session_turns("conversation", 0, 10)
            .await
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        store
            .inspect(&scope)
            .await
            .unwrap()
            .unwrap()
            .used
            .model_calls,
        2
    );
    let cp = checkpoint(&store).await;
    assert_eq!(
        cp.state
            .messages
            .iter()
            .filter(|m| matches!(m, Message::User { .. }))
            .count(),
        2
    );
}

#[tokio::test]
async fn original_next_turn_mailbox_keeps_source_proof_and_joins_the_same_session_budget() {
    let dir = tempfile::tempdir().unwrap();
    let (store, registry, system, calls, _, scope) = setup(dir.path(), 2);
    let supervisor = RunSupervisor::new(store.clone());
    supervisor
        .submit_managed(request(&system, "one"), &system)
        .await
        .unwrap();
    supervisor.create_session(session()).await.unwrap();
    supervisor
        .execute_submitted(&registry, "one")
        .await
        .unwrap();
    supervisor
        .submit_session_turn(
            "conversation",
            SessionTurnRequest {
                command_id: "turn-two".into(),
                source_run_id: Some("one".into()),
                expected_source_revision: 0,
                turn: SessionTurnInput::New {
                    run_id: "two".into(),
                    input: PendingInterjection {
                        text: "next turn input".into(),
                        attachments: vec![],
                    },
                },
            },
            Some(0),
            None,
        )
        .await
        .unwrap();
    let before = store.execution_job("two").await.unwrap().unwrap();
    let mut stricter = registry.clone();
    stricter.require_governance(ModuleRef::new("new-host-floor", "1"));
    assert!(
        supervisor
            .execute_submitted(&stricter, "two")
            .await
            .is_err()
    );
    assert!(store.execution_record("two").await.unwrap().is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        store
            .session_turns("conversation", 0, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(matches!(
        supervisor
            .execute_submitted(&registry, "two")
            .await
            .unwrap(),
        Some(RunOutcome::Completed { .. })
    ));
    assert_eq!(
        store.execution_job("two").await.unwrap().unwrap().digest,
        before.digest
    );
    assert_eq!(
        checkpoint(&store)
            .await
            .state
            .input_progress
            .initial
            .as_ref()
            .unwrap()
            .digest,
        before.digest
    );
    assert_eq!(
        store.session_turns("conversation", 0, 10).await.unwrap()[1].submission_digest,
        before.digest
    );
    assert_eq!(
        store
            .inspect(&scope)
            .await
            .unwrap()
            .unwrap()
            .used
            .model_calls,
        2
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn prepared_turn_cannot_replace_original_user_input() {
    use nofy_agent_runtime::runtime_contract::{PreparedSessionTurn, SessionLifecycle};
    let dir = tempfile::tempdir().unwrap();
    let (store, registry, system, calls, _, _) = setup(dir.path(), 2);
    let supervisor = RunSupervisor::new(store.clone());
    supervisor
        .submit_managed(request(&system, "one"), &system)
        .await
        .unwrap();
    supervisor.create_session(session()).await.unwrap();
    supervisor
        .execute_submitted(&registry, "one")
        .await
        .unwrap();
    let basis = store
        .session_turn_basis("conversation", Some("one"), Some(0))
        .await
        .unwrap();
    let input = PendingInterjection {
        text: "original input".into(),
        attachments: vec![],
    };
    let turn = SessionTurnRequest {
        command_id: "turn-two".into(),
        source_run_id: Some("one".into()),
        expected_source_revision: 0,
        turn: SessionTurnInput::New {
            run_id: "two".into(),
            input: input.clone(),
        },
    };
    let mut submission = basis.latest_submission;
    submission.run_id = "two".into();
    submission.input = Some(PendingInterjection {
        text: "substituted input".into(),
        attachments: vec![],
    });
    let mut managed_request = basis.origin;
    managed_request.run_id = "two".into();
    managed_request.input = Some(input.clone());
    let lease = store
        .acquire(basis.thread_key, "test", std::time::Duration::from_secs(10))
        .await
        .unwrap();
    let err = store
        .commit_session_turn(
            &lease,
            PreparedSessionTurn {
                session_id: "conversation".into(),
                request: turn.clone(),
                expected_session_revision: Some(0),
                explicit_target: false,
                submission,
                managed_request,
            },
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("prepared session turn identity changed")
    );
    assert!(store.execution_job("two").await.unwrap().is_none());
    assert!(
        store
            .session_command_receipt("conversation", "turn-two")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    store.release(&lease).await.unwrap();
    supervisor
        .submit_session_turn("conversation", turn, Some(0), None)
        .await
        .unwrap();
    let accepted = store.execution_job("two").await.unwrap().unwrap();
    assert_eq!(accepted.submission.input, Some(input));
}

#[tokio::test]
async fn accepted_independent_turn_replay_and_queued_continuation_share_exact_task_authority() {
    let dir = tempfile::tempdir().unwrap();
    let (store, registry, system, calls, clock, first) = setup(dir.path(), 1);
    let supervisor = RunSupervisor::new(store.clone());
    supervisor
        .submit_managed(request(&system, "one"), &system)
        .await
        .unwrap();
    supervisor.create_session(session()).await.unwrap();
    assert!(matches!(
        supervisor
            .execute_submitted(&registry, "one")
            .await
            .unwrap(),
        Some(RunOutcome::Completed { .. })
    ));
    let command = |run: &str, id: &str, source: Option<&str>| SessionTurnRequest {
        command_id: id.into(),
        source_run_id: source.map(str::to_owned),
        expected_source_revision: 0,
        turn: SessionTurnInput::New {
            run_id: run.into(),
            input: PendingInterjection {
                text: "one".into(),
                attachments: vec![],
            },
        },
    };
    let turn = command("two", "user-task-two", None);
    let receipt = supervisor
        .submit_session_turn("conversation", turn.clone(), None, None)
        .await
        .unwrap();
    let accepted = store.execution_job("two").await.unwrap().unwrap();
    assert_eq!(accepted.submission.resource_root_run_id(), Some("two"));
    // Drop the original supervisor and reopen the durable database before
    // retrying the command whose acceptance response may have been lost.
    let reopened = SqliteStore::open_with_clock(&dir.path().join("runtime.sqlite"), clock).unwrap();
    let supervisor = RunSupervisor::new(reopened.clone());
    let replay = supervisor
        .submit_session_turn("conversation", turn, None, None)
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(receipt).unwrap(),
        serde_json::to_value(replay).unwrap()
    );
    assert!(
        supervisor
            .submit_session_turn(
                "conversation",
                command("two", "different-command", None),
                None,
                None
            )
            .await
            .is_err()
    );
    supervisor
        .submit_session_turn(
            "conversation",
            command("three", "queued-continuation", None),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        reopened
            .execution_job("three")
            .await
            .unwrap()
            .unwrap()
            .submission
            .resource_root_run_id(),
        Some("two")
    );
    // Same user text, distinct accepted task. The original is still spent,
    // while the queued continuation cannot acquire a third authority.
    let second = BudgetScope {
        root_run_id: "two".into(),
        ..first.clone()
    };
    let third = BudgetScope {
        root_run_id: "three".into(),
        ..first.clone()
    };
    assert!(matches!(
        supervisor
            .execute_submitted(&registry, "two")
            .await
            .unwrap(),
        Some(RunOutcome::Completed { .. })
    ));
    assert!(matches!(
        supervisor
            .execute_submitted(&registry, "three")
            .await
            .unwrap(),
        Some(RunOutcome::BudgetExceeded { .. })
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        reopened
            .inspect(&first)
            .await
            .unwrap()
            .unwrap()
            .used
            .model_calls,
        1
    );
    assert_eq!(
        reopened
            .inspect(&second)
            .await
            .unwrap()
            .unwrap()
            .used
            .model_calls,
        1
    );
    assert!(reopened.inspect(&third).await.unwrap().is_none());
}

#[tokio::test]
async fn continued_task_cannot_replace_governance_with_a_new_release() {
    let dir = tempfile::tempdir().unwrap();
    let (store, registry, system, calls, _, scope) = setup(dir.path(), 1);
    let supervisor = RunSupervisor::new(store.clone());
    supervisor
        .submit_managed(request(&system, "one"), &system)
        .await
        .unwrap();
    supervisor.create_session(session()).await.unwrap();
    assert!(matches!(
        supervisor
            .execute_submitted(&registry, "one")
            .await
            .unwrap(),
        Some(RunOutcome::Completed { .. })
    ));

    let mut harmless_doc = system.bundle.document.clone();
    let prompt = harmless_doc
        .modules
        .iter_mut()
        .find(|m| m.reference.id == "prompt")
        .unwrap();
    prompt.config["text"] = json!("new prompt, same authority");
    let harmless = compile_system(harmless_doc, &registry).unwrap();
    let mut changed_doc = harmless.bundle.document.clone();
    let budget = changed_doc
        .modules
        .iter_mut()
        .find(|m| m.reference.id == "budget")
        .unwrap();
    budget.config["limits"]["max_model_calls"] = json!(10);
    let changed = compile_system(changed_doc, &registry).unwrap();
    let command = |run: &str, source: Option<&str>| SessionTurnRequest {
        command_id: format!("command-{run}"),
        source_run_id: source.map(str::to_owned),
        expected_source_revision: 0,
        turn: SessionTurnInput::New {
            run_id: run.into(),
            input: PendingInterjection {
                text: "follow up".into(),
                attachments: vec![],
            },
        },
    };
    let err = supervisor
        .submit_session_turn(
            "conversation",
            command("denied", Some("one")),
            None,
            Some(&changed),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("task_governance_changed"), "{err}");
    assert!(store.execution_job("denied").await.unwrap().is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    // A separate new user task can adopt the new release. First accept an
    // independent job and prove later continuation still uses its exact floor.
    let new_task = supervisor
        .submit_session_turn(
            "conversation",
            command("independent", None),
            None,
            Some(&changed),
        )
        .await
        .unwrap();
    assert_eq!(new_task.run_id.as_deref(), Some("independent"));
    assert_eq!(
        store
            .execution_job("independent")
            .await
            .unwrap()
            .unwrap()
            .submission
            .resource_root_run_id(),
        Some("independent")
    );
    // A targeted follow-up to the original task may adopt a release with
    // unrelated changes only, while retaining the original spent ledger.
    supervisor
        .submit_session_turn(
            "conversation",
            command("allowed", Some("one")),
            None,
            Some(&harmless),
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .execution_job("allowed")
            .await
            .unwrap()
            .unwrap()
            .submission
            .resource_root_run_id(),
        Some("one")
    );
    assert!(matches!(
        supervisor
            .execute_submitted(&registry, "independent")
            .await
            .unwrap(),
        Some(RunOutcome::Completed { .. })
    ));
    assert!(matches!(
        supervisor
            .execute_submitted(&registry, "allowed")
            .await
            .unwrap(),
        Some(RunOutcome::BudgetExceeded { .. })
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        store
            .inspect(&scope)
            .await
            .unwrap()
            .unwrap()
            .used
            .model_calls,
        1
    );
}

#[tokio::test]
async fn background_child_inherits_original_user_task_and_program_local_governance() {
    let dir = tempfile::tempdir().unwrap();
    let (store, registry, base, calls, clock, first) = setup(dir.path(), 1);
    // The origin owns a program-local floor; the background target does not
    // declare it. Registration alone must not be a way to escape task authority.
    let mut doc = base.bundle.document.clone();
    doc.required_governance.clear();
    let ProgramDefinition::Agent { definition } = doc.programs.get_mut("chat").unwrap() else {
        panic!("agent")
    };
    definition.governance.push(ModuleRef::new("budget", "1"));
    let mut worker = definition.clone();
    worker.name = "worker".into();
    worker.governance.clear();
    doc.programs.insert(
        "worker".into(),
        ProgramDefinition::Agent { definition: worker },
    );
    let system = compile_system(doc, &registry).unwrap();
    let supervisor = RunSupervisor::new(store.clone());
    supervisor
        .submit_managed(request(&system, "one"), &system)
        .await
        .unwrap();
    supervisor.create_session(session()).await.unwrap();
    assert!(matches!(
        supervisor
            .execute_submitted(&registry, "one")
            .await
            .unwrap(),
        Some(RunOutcome::Completed { .. })
    ));
    let turn = SessionTurnRequest {
        command_id: "other-task".into(),
        source_run_id: None,
        expected_source_revision: 0,
        turn: SessionTurnInput::New {
            run_id: "two".into(),
            input: PendingInterjection {
                text: "one".into(),
                attachments: vec![],
            },
        },
    };
    supervisor
        .submit_session_turn("conversation", turn, None, None)
        .await
        .unwrap();
    // A late descendant remains on A even after B was independently accepted.
    let mut bg = request(&system, "ignored");
    bg.program = "worker".into();
    let work = supervisor
        .start_work(
            "conversation",
            "one",
            "late-child",
            bg.clone(),
            &system,
            None,
        )
        .await
        .unwrap();
    let job = store.execution_job(&work.run_id).await.unwrap().unwrap();
    assert_eq!(job.submission.resource_root_run_id(), Some("one"));
    let reopened = SqliteStore::open_with_clock(&dir.path().join("runtime.sqlite"), clock).unwrap();
    let supervisor = RunSupervisor::new(reopened.clone());
    let replay = supervisor
        .start_work(
            "conversation",
            "one",
            "late-child",
            bg.clone(),
            &system,
            None,
        )
        .await
        .unwrap();
    assert_eq!(replay.run_id, work.run_id);
    assert!(
        supervisor
            .start_work("conversation", "two", "late-child", bg, &system, None)
            .await
            .is_err()
    );
    assert!(matches!(
        supervisor
            .execute_submitted(&registry, &work.run_id)
            .await
            .unwrap(),
        Some(RunOutcome::BudgetExceeded { .. })
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let second = BudgetScope {
        root_run_id: "two".into(),
        ..first.clone()
    };
    assert!(matches!(
        supervisor
            .execute_submitted(&registry, "two")
            .await
            .unwrap(),
        Some(RunOutcome::Completed { .. })
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        reopened
            .inspect(&first)
            .await
            .unwrap()
            .unwrap()
            .used
            .model_calls,
        1
    );
    assert_eq!(
        reopened
            .inspect(&second)
            .await
            .unwrap()
            .unwrap()
            .used
            .model_calls,
        1
    );
    assert!(
        reopened
            .inspect(&BudgetScope {
                root_run_id: work.run_id,
                identity: first.identity
            })
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn background_depth_and_explicit_child_count_cannot_reset_at_a_new_thread() {
    let dir = tempfile::tempdir().unwrap();
    let (store, registry, base, calls, _, _) = setup(dir.path(), 10);
    let mut doc = base.bundle.document.clone();
    let budget = doc
        .modules
        .iter_mut()
        .find(|m| m.reference.id == "budget")
        .unwrap();
    budget.config["limits"]["max_child_calls"] = json!(1);
    budget.config["limits"]["max_depth"] = json!(1);
    let system = compile_system(doc, &registry).unwrap();
    let resolved = system
        .registry()
        .resolve(&[ModuleRef::new("budget", "1")])
        .unwrap();
    let ModuleInstance::Governance(profile) = &resolved.instances[&ModuleRef::new("budget", "1")]
    else {
        panic!("profile")
    };
    let scope = BudgetScope {
        root_run_id: "one".into(),
        identity: profile.identity().into(),
    };
    let supervisor = RunSupervisor::new(store.clone());
    supervisor
        .submit_managed(request(&system, "one"), &system)
        .await
        .unwrap();
    supervisor.create_session(session()).await.unwrap();
    assert!(matches!(
        supervisor
            .execute_submitted(&registry, "one")
            .await
            .unwrap(),
        Some(RunOutcome::Completed { .. })
    ));
    let child = supervisor
        .start_work(
            "conversation",
            "one",
            "first-child",
            request(&system, "ignored"),
            &system,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .execution_job(&child.run_id)
            .await
            .unwrap()
            .unwrap()
            .submission
            .resource_depth(),
        1
    );
    assert!(matches!(
        supervisor
            .execute_submitted(&registry, &child.run_id)
            .await
            .unwrap(),
        Some(RunOutcome::Completed { .. })
    ));
    let nested = supervisor
        .start_work(
            "conversation",
            &child.run_id,
            "too-deep",
            request(&system, "ignored"),
            &system,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .execution_job(&nested.run_id)
            .await
            .unwrap()
            .unwrap()
            .submission
            .resource_depth(),
        2
    );
    assert!(matches!(
        supervisor
            .execute_submitted(&registry, &nested.run_id)
            .await
            .unwrap(),
        Some(RunOutcome::BudgetExceeded { .. })
    ));
    let second = supervisor
        .start_work(
            "conversation",
            "one",
            "too-many",
            request(&system, "ignored"),
            &system,
            None,
        )
        .await
        .unwrap();
    assert!(matches!(
        supervisor
            .execute_submitted(&registry, &second.run_id)
            .await
            .unwrap(),
        Some(RunOutcome::BudgetExceeded { .. })
    ));
    let summary = store.inspect(&scope).await.unwrap().unwrap();
    assert_eq!(summary.used.model_calls, 2);
    assert_eq!(summary.used.child_calls, 1);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let events = BudgetStore::events(&store, &scope, 0, 64).await.unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.denial.as_ref().is_some_and(|d| d.dimension == "depth"))
    );
    assert!(events.iter().any(|e| {
        e.denial
            .as_ref()
            .is_some_and(|d| d.dimension == "child_calls")
    }));
}
