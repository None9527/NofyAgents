use super::*;
use crate::{
    Checkpoint, Checkpointer, Error, Model, ModelRequest, ModelResponse, RunContext, RunOutcome,
    RunState, StaticPrompt,
    history::ExecutionRecord,
    interjection::PendingInterjection,
    mailbox::{InputAddress, InputInbox},
    program::CompiledProgram,
    registry::{InstanceFactory, ModuleDefinition, ModuleInstance, ModuleRef, ModuleRegistry},
};
use serde_json::json;
use std::{path::Path, sync::Arc, time::Duration};

struct Never;
#[async_trait::async_trait]
impl Model for Never {
    async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
        panic!("raw authority fixture must not dispatch");
    }
}
fn compiled() -> CompiledProgram {
    let mut registry = ModuleRegistry::default();
    registry
        .register_factory(Arc::new(InstanceFactory::new(
            "control.model",
            "1",
            ModuleInstance::Model(Arc::new(Never)),
        )))
        .unwrap();
    registry
        .register_factory(Arc::new(InstanceFactory::new(
            "control.prompt",
            "1",
            ModuleInstance::Prompt(Arc::new(StaticPrompt("act".into()))),
        )))
        .unwrap();
    for (id, factory) in [("model", "control.model"), ("prompt", "control.prompt")] {
        registry
            .define(ModuleDefinition {
                reference: ModuleRef::new(id, "1"),
                factory: factory.into(),
                config: json!({}),
                dependencies: Default::default(),
            })
            .unwrap();
    }
    let definition = serde_json::from_value(json!({
        "name": "controlled-authority",
        "model": {"id":"model","version":"1"},
        "prompt": {"id":"prompt","version":"1"},
    }))
    .unwrap();
    CompiledProgram::for_agent(&crate::compile::compile_agent(definition, &registry).unwrap())
        .unwrap()
}
fn command(root: &str, thread: &str, through: u64) -> RunControlCommand {
    RunControlCommand::ResumeChildCancel(ChildCancelResumeCommand {
        command_id: format!("{root}/control"),
        address: InputAddress {
            root_run_id: root.into(),
            run_id: format!("{root}/child"),
            thread_id: format!("{thread}/child"),
            agent: "child".into(),
        },
        through,
    })
}
fn prepared(record: &ExecutionRecord, command: RunControlCommand) -> PreparedControl {
    let key = crate::identity::key_hash(
        "child-controls-v1",
        &[&record.composition, &record.thread_id, &record.run_id],
    );
    let RunControlCommand::ResumeChildCancel(cancel) = &command else {
        unreachable!()
    };
    let next = Checkpoint {
        version: 1,
        revision: 1,
        composition: record.composition.clone(),
        state: RunState {
            data: json!({
                "sequence":1, "commands":{}, "cancel_commands":{(cancel.command_id.clone()):cancel},
                "epochs":{}, "targets":{}, "cancels":{}
            }),
            ..Default::default()
        },
    };
    PreparedControl {
        command,
        key,
        expected_revision: None,
        next: Some(next),
    }
}
fn action_identity(action: &ManagedAction) -> ActionReceiptIdentity {
    ActionReceiptIdentity {
        root_run_id: action.run_id.clone(),
        command_id: action.command_id.clone(),
        request_digest: managed_action_digest(action).unwrap(),
    }
}
async fn assert_unchanged<A: RuntimeAuthority>(
    store: &A,
    root: &str,
    old: &ExecutionRecord,
    journal: &str,
    action: &str,
) {
    assert_eq!(
        json!(store.execution_record(root).await.unwrap().unwrap()),
        json!(old)
    );
    assert_eq!(
        store.execution_job(root).await.unwrap().unwrap().status,
        JobStatus::Waiting
    );
    assert!(store.load(journal).await.unwrap().is_none());
    assert!(
        !store
            .managed_action(action)
            .await
            .unwrap()
            .unwrap()
            .finished
    );
}

async fn contract<A: RuntimeAuthority>(store: &A, base: &str, _sqlite_db: Option<&Path>) {
    let compiled = compiled();
    let root = format!("{base}/root");
    let thread = format!("{base}/thread");
    let input = Some(PendingInterjection {
        text: "begin".into(),
        attachments: vec![],
    });
    let submission =
        ProgramSubmission::for_program(&compiled, &thread, &root, input.clone()).unwrap();
    let key = submission.thread_key();
    store
        .enqueue_managed_job(
            ManagedRunRequest {
                approval_mode: None,
                run_id: root.clone(),
                thread_id: thread.clone(),
                system: "system".into(),
                release: "a".repeat(64),
                program: "chat".into(),
                input,
                parameters: None,
            },
            submission,
            None,
        )
        .await
        .unwrap();
    let job = store.execution_job(&root).await.unwrap().unwrap();
    let mut lease = store
        .acquire_lease(key.clone(), "a2-worker".into(), Duration::from_secs(60))
        .await
        .unwrap();
    let claim = store
        .claim_queued_job(&lease, &root, &job.digest, true)
        .await
        .unwrap()
        .unwrap();
    let running = ExecutionRecord {
        submission: Some(job.digest.clone()),
        run_id: root.clone(),
        thread_id: thread.clone(),
        snapshot: compiled.snapshot.clone(),
        composition: compiled.composition_identity().into(),
        status: "running".into(),
        outcome: None,
        error: None,
        model_failure: None,
    };
    store
        .begin_execution(&lease, running.clone(), false)
        .await
        .unwrap();
    let mut state = RunState {
        execution_run_id: Some(root.clone()),
        ..Default::default()
    };
    state.input_progress.initial = Some(claim.saved.proof().unwrap());
    let cp = Checkpoint {
        version: 1,
        revision: 1,
        composition: running.composition.clone(),
        state: state.clone(),
    };
    let fenced = store.fenced_state(&lease).unwrap();
    fenced.save(&key, None, cp.clone()).await.unwrap();
    store
        .acknowledge_initial_job_input(&lease, &claim.saved)
        .await
        .unwrap();
    let old = ExecutionRecord {
        status: "paused".into(),
        outcome: Some(RunOutcome::Paused {
            reason: json!("control-required"),
            state,
        }),
        ..running.clone()
    };
    store.finish_execution(&lease, old.clone()).await.unwrap();
    let earlier = ManagedAction {
        command_id: format!("{base}/earlier"),
        run_id: root.clone(),
        command: RunCommand::Resume,
    };
    let control = command(&root, &thread, 7);
    let action = ManagedAction {
        command_id: format!("{root}/control"),
        run_id: root.clone(),
        command: RunCommand::Control {
            control: control.clone(),
        },
    };
    store.enqueue_work_action(earlier.clone()).await.unwrap();
    store.enqueue_work_action(action.clone()).await.unwrap();
    let identity = action_identity(&action);
    let plan = prepared(&running, control.clone());
    assert!(
        store
            .begin_controlled_execution(
                &lease,
                running.clone(),
                plan.clone(),
                Some(identity.clone())
            )
            .await
            .is_err()
    );
    assert_unchanged(store, &root, &old, &plan.key, &identity.command_id).await;
    assert!(
        store
            .settle_managed_action(&lease, identity.clone(), Err("out of order".into()))
            .await
            .is_err()
    );
    assert_unchanged(store, &root, &old, &plan.key, &identity.command_id).await;
    // Previous rejected command does not mutate the old root outcome.
    store
        .settle_managed_action(&lease, action_identity(&earlier), Err("refused".into()))
        .await
        .unwrap();
    assert_unchanged(store, &root, &old, &plan.key, &identity.command_id).await;

    let expired = lease.clone();
    store.release_lease(&lease).await.unwrap();
    lease = store
        .acquire_lease(
            key.clone(),
            "a2-replacement".into(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    assert!(
        store
            .begin_controlled_execution(
                &expired,
                running.clone(),
                plan.clone(),
                Some(identity.clone())
            )
            .await
            .is_err()
    );
    let mut forged = identity.clone();
    forged.request_digest = "forged".into();
    assert!(
        store
            .begin_controlled_execution(&lease, running.clone(), plan.clone(), Some(forged))
            .await
            .is_err()
    );
    let forged_plan = prepared(&running, command(&root, &thread, 8));
    assert!(
        store
            .begin_controlled_execution(
                &lease,
                running.clone(),
                forged_plan,
                Some(identity.clone())
            )
            .await
            .is_err()
    );
    let mut stale = plan.clone();
    stale.expected_revision = Some(12);
    assert!(
        store
            .begin_controlled_execution(&lease, running.clone(), stale, Some(identity.clone()))
            .await
            .is_err()
    );
    let mut absent = plan.clone();
    absent.next = None;
    assert!(
        store
            .begin_controlled_execution(&lease, running.clone(), absent, Some(identity.clone()))
            .await
            .is_err()
    );

    // Missing initial input proof must not publish the journal or change the root.
    let fenced = store.fenced_state(&lease).unwrap();
    let mut no_proof = cp.clone();
    no_proof.revision = 2;
    no_proof.state.input_progress.initial = None;
    fenced.save(&key, Some(1), no_proof).await.unwrap();
    assert!(
        store
            .begin_controlled_execution(
                &lease,
                running.clone(),
                plan.clone(),
                Some(identity.clone())
            )
            .await
            .is_err()
    );
    assert_unchanged(store, &root, &old, &plan.key, &identity.command_id).await;
    let mut restored = cp.clone();
    restored.revision = 3;
    fenced.save(&key, Some(2), restored).await.unwrap();

    #[cfg(feature = "sqlite")]
    if let Some(path) = _sqlite_db {
        // This fails after tentative journal insertion and initialized ACK.
        // Both must roll back with the original receipt.
        let raw = rusqlite::Connection::open(path).unwrap();
        raw.execute_batch("CREATE TRIGGER control_abort BEFORE UPDATE ON agent_runtime_runs BEGIN SELECT RAISE(ABORT,'injected control admission failure'); END;").unwrap();
        assert!(
            store
                .begin_controlled_execution(
                    &lease,
                    running.clone(),
                    plan.clone(),
                    Some(identity.clone())
                )
                .await
                .is_err()
        );
        assert_unchanged(store, &root, &old, &plan.key, &identity.command_id).await;
        raw.execute_batch("DROP TRIGGER control_abort").unwrap();
    }
    store
        .begin_controlled_execution(
            &lease,
            running.clone(),
            plan.clone(),
            Some(identity.clone()),
        )
        .await
        .unwrap();
    assert_eq!(
        store.execution_job(&root).await.unwrap().unwrap().status,
        JobStatus::Running
    );
    assert_eq!(
        json!(store.execution_record(&root).await.unwrap().unwrap()),
        json!(running)
    );
    assert_eq!(store.load(&plan.key).await.unwrap().unwrap().revision, 1);
    let mut replay = plan.clone();
    replay.expected_revision = Some(1);
    replay.next = None;
    store
        .begin_controlled_execution(&lease, running.clone(), replay, Some(identity.clone()))
        .await
        .unwrap();
    assert_eq!(
        store.load(&plan.key).await.unwrap().unwrap().revision,
        1,
        "lost acknowledgement must not append another controller epoch"
    );
    let mut complete = cp.state.clone();
    complete.complete = true;
    let cp4 = Checkpoint {
        revision: 4,
        state: complete.clone(),
        ..cp
    };
    fenced.save(&key, Some(3), cp4).await.unwrap();
    let outcome = RunOutcome::Completed {
        output: "done".into(),
        state: complete,
    };
    let completed = ExecutionRecord {
        status: "completed".into(),
        outcome: Some(outcome.clone()),
        ..running.clone()
    };
    assert!(
        store
            .finish_execution_with_action(
                &lease,
                completed.clone(),
                identity.clone(),
                Err("wrong outcome".into())
            )
            .await
            .is_err()
    );
    assert_eq!(
        json!(store.execution_record(&root).await.unwrap().unwrap()),
        json!(running)
    );
    assert!(
        !store
            .managed_action(&identity.command_id)
            .await
            .unwrap()
            .unwrap()
            .finished
    );
    let later = ManagedAction {
        command_id: format!("{base}/later"),
        run_id: root.clone(),
        command: RunCommand::Resume,
    };
    store.enqueue_work_action(later.clone()).await.unwrap();
    assert!(
        store
            .finish_execution_with_action(
                &lease,
                completed.clone(),
                action_identity(&later),
                Ok(outcome.clone())
            )
            .await
            .is_err()
    );
    assert_eq!(
        json!(store.execution_record(&root).await.unwrap().unwrap()),
        json!(running)
    );
    store
        .finish_execution_with_action(&lease, completed.clone(), identity.clone(), Ok(outcome))
        .await
        .unwrap();
    assert_eq!(
        store.execution_job(&root).await.unwrap().unwrap().status,
        JobStatus::Closed
    );
    assert!(
        store
            .managed_action(&identity.command_id)
            .await
            .unwrap()
            .unwrap()
            .finished
    );
    assert!(
        !store
            .managed_action(&later.command_id)
            .await
            .unwrap()
            .unwrap()
            .finished
    );
    // A command on a closed older root can settle while a newer root owns
    // the thread; it must still respect its own queue and Abandon priority.
    let newer = ExecutionRecord {
        submission: None,
        run_id: format!("{base}/newer"),
        ..running.clone()
    };
    store
        .begin_execution(&lease, newer.clone(), false)
        .await
        .unwrap();
    store
        .settle_managed_action(
            &lease,
            action_identity(&later),
            Err("old command refused".into()),
        )
        .await
        .unwrap();
    assert_eq!(
        json!(store.execution_record(&root).await.unwrap().unwrap()),
        json!(completed)
    );
    assert_eq!(
        json!(
            store
                .execution_record(&newer.run_id)
                .await
                .unwrap()
                .unwrap()
        ),
        json!(newer)
    );
    let ordinary = ManagedAction {
        command_id: format!("{base}/ordinary"),
        run_id: root.clone(),
        command: RunCommand::Resume,
    };
    store.enqueue_work_action(ordinary.clone()).await.unwrap();
    assert!(
        !store
            .claim_managed_action(&lease, &ordinary.command_id)
            .await
            .unwrap()
            .record
            .finished
    );
    let abandon = ManagedAction {
        command_id: format!("{base}/abandon"),
        run_id: root.clone(),
        command: RunCommand::Abandon {
            reason: "supersede ordinary claim".into(),
            acknowledge_unresolved: true,
        },
    };
    store.enqueue_work_action(abandon.clone()).await.unwrap();
    assert!(
        store
            .settle_managed_action(
                &lease,
                action_identity(&ordinary),
                Err("must remain pending".into())
            )
            .await
            .is_err()
    );
    assert!(
        !store
            .managed_action(&ordinary.command_id)
            .await
            .unwrap()
            .unwrap()
            .finished
    );
    assert!(
        !store
            .managed_action(&abandon.command_id)
            .await
            .unwrap()
            .unwrap()
            .finished
    );
    assert_eq!(
        json!(
            store
                .execution_record(&newer.run_id)
                .await
                .unwrap()
                .unwrap()
        ),
        json!(newer)
    );
    store.release_lease(&lease).await.unwrap();

    // Unmanaged direct SDK recovery has no command or job receipt. The
    // original active root + checkpoint and controller CAS suffice.
    let direct_thread = format!("{base}/direct-thread");
    let direct_id = format!("{base}/direct-root");
    let direct = ExecutionRecord {
        submission: None,
        run_id: direct_id.clone(),
        thread_id: direct_thread.clone(),
        ..running
    };
    let direct_key = crate::state::checkpoint_key(direct.snapshot.name(), &direct_thread);
    let direct_lease = store
        .acquire_lease(direct_key.clone(), "direct".into(), Duration::from_secs(60))
        .await
        .unwrap();
    store
        .begin_execution(&direct_lease, direct.clone(), false)
        .await
        .unwrap();
    store
        .fenced_state(&direct_lease)
        .unwrap()
        .save(
            &direct_key,
            None,
            Checkpoint {
                version: 1,
                revision: 1,
                composition: direct.composition.clone(),
                state: RunState::default(),
            },
        )
        .await
        .unwrap();
    let direct_paused = ExecutionRecord {
        status: "paused".into(),
        outcome: Some(RunOutcome::Paused {
            reason: json!("pause"),
            state: RunState::default(),
        }),
        ..direct.clone()
    };
    store
        .finish_execution(&direct_lease, direct_paused)
        .await
        .unwrap();
    let direct_plan = prepared(&direct, command(&direct_id, &direct_thread, 7));
    store
        .begin_controlled_execution(&direct_lease, direct.clone(), direct_plan.clone(), None)
        .await
        .unwrap();
    assert_eq!(
        json!(store.execution_record(&direct_id).await.unwrap().unwrap()),
        json!(direct)
    );
    assert_eq!(
        store
            .load(&direct_plan.key)
            .await
            .unwrap()
            .unwrap()
            .revision,
        1
    );
    let address = InputAddress {
        root_run_id: direct_id.clone(),
        run_id: direct_id.clone(),
        thread_id: direct_thread.clone(),
        agent: direct.snapshot.name().into(),
    };
    let cursor = store
        .cancel(&address, &format!("{base}/cancel"))
        .await
        .unwrap();
    assert!(
        store
            .pending_cancel_matches(&direct_lease, &address, cursor)
            .await
            .unwrap()
    );
    assert!(
        !store
            .pending_cancel_matches(&direct_lease, &address, cursor + 1)
            .await
            .unwrap()
    );
    assert!(
        store
            .pending_cancel_matches(&expired, &address, cursor)
            .await
            .is_err()
    );
    store
        .fenced_state(&direct_lease)
        .unwrap()
        .acknowledge_cancel(&address, cursor)
        .await
        .unwrap();
    assert!(
        !store
            .pending_cancel_matches(&direct_lease, &address, cursor)
            .await
            .unwrap()
    );
    store.release_lease(&direct_lease).await.unwrap();
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn native_controlled_receipt_sqlite_contract() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runtime.db");
    let store = crate::durable::SqliteStore::open(&path).unwrap();
    contract(&store, "a2/sqlite", Some(&path)).await;
}

#[cfg(feature = "network-storage")]
#[tokio::test]
#[ignore = "requires PostgreSQL native test database"]
async fn native_controlled_receipt_postgres_contract() {
    let url = std::env::var("NOFY_TEST_RUNTIME_POSTGRES_URL").expect("test PG URL");
    let store = crate::network_storage::NetworkRuntimeCore::connect(&url)
        .await
        .unwrap();
    contract(&store, &format!("a2/{}", uuid::Uuid::new_v4()), None).await;
}
#[cfg(feature = "network-storage")]
#[tokio::test]
#[ignore = "requires MySQL native test database"]
async fn native_controlled_receipt_mysql_contract() {
    let url = std::env::var("NOFY_TEST_RUNTIME_MYSQL_URL").expect("test MySQL URL");
    let store = crate::network_storage::NetworkRuntimeCore::connect(&url)
        .await
        .unwrap();
    contract(&store, &format!("a2/{}", uuid::Uuid::new_v4()), None).await;
}
