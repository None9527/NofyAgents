use nofy_agent_runtime::{
    Checkpoint, Checkpointer, RunOutcome, RunState,
    history::ExecutionRecord,
    interjection::PendingInterjection,
    program::CompiledProgram,
    runtime_contract::{JobStatus, ProgramSubmission, RuntimeAuthority},
};
use serde_json::json;
use std::time::Duration;

/// Identical raw authority mutation inputs run against each native backend.
pub async fn contract<A: RuntimeAuthority>(store: &A, compiled: &CompiledProgram, base: &str) {
    direct_contract(store, compiled, base).await;
    let thread = format!("{base}/thread");
    let root = format!("{base}/root");
    let next = format!("{base}/next");
    let submission = |run: &str| {
        ProgramSubmission::for_program(
            compiled,
            &thread,
            run,
            Some(PendingInterjection {
                text: run.into(),
                attachments: vec![],
            }),
        )
        .unwrap()
    };
    let key = submission(&root).thread_key();
    let job = store.enqueue_program_job(submission(&root)).await.unwrap();
    let next_job = store.enqueue_program_job(submission(&next)).await.unwrap();
    let lease = store
        .acquire_lease(
            key.clone(),
            "authority-audit".into(),
            Duration::from_secs(60),
        )
        .await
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
    let next_record = ExecutionRecord {
        submission: Some(next_job.digest.clone()),
        run_id: next.clone(),
        ..running.clone()
    };
    for malformed in [
        ExecutionRecord {
            thread_id: format!("{thread}/forged"),
            ..running.clone()
        },
        ExecutionRecord {
            composition: "forged".into(),
            ..running.clone()
        },
        ExecutionRecord {
            status: "completed".into(),
            ..running.clone()
        },
        next_record.clone(),
    ] {
        assert!(
            store
                .begin_execution(&lease, malformed, false)
                .await
                .is_err()
        );
    }
    assert!(store.execution_record(&root).await.unwrap().is_none());
    assert!(store.execution_record(&next).await.unwrap().is_none());
    let claim = store
        .claim_queued_job(&lease, &root, &job.digest, true)
        .await
        .unwrap()
        .unwrap();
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
    let guarded = store.fenced_state(&lease).unwrap();
    guarded.save(&key, None, cp.clone()).await.unwrap();
    store
        .acknowledge_initial_job_input(&lease, &claim.saved)
        .await
        .unwrap();
    state.complete = true;
    guarded
        .save(
            &key,
            Some(1),
            Checkpoint {
                revision: 2,
                state: state.clone(),
                ..cp
            },
        )
        .await
        .unwrap();
    let completed = ExecutionRecord {
        status: "completed".into(),
        outcome: Some(RunOutcome::Completed {
            output: "done".into(),
            state: state.clone(),
        }),
        ..running.clone()
    };
    store
        .finish_execution(&lease, completed.clone())
        .await
        .unwrap();
    store
        .finish_execution(&lease, completed.clone())
        .await
        .unwrap();
    assert_eq!(
        store.execution_job(&root).await.unwrap().unwrap().status,
        JobStatus::Closed
    );
    let mut forged_snapshot = completed.snapshot.clone();
    forged_snapshot.version = 1;
    for forged in [
        ExecutionRecord {
            outcome: Some(RunOutcome::Completed {
                output: "forged".into(),
                state,
            }),
            ..completed.clone()
        },
        ExecutionRecord {
            thread_id: format!("{thread}/forged"),
            ..completed.clone()
        },
        ExecutionRecord {
            composition: "forged".into(),
            ..completed.clone()
        },
        ExecutionRecord {
            snapshot: forged_snapshot,
            ..completed.clone()
        },
        ExecutionRecord {
            submission: None,
            ..completed.clone()
        },
    ] {
        assert!(store.finish_execution(&lease, forged).await.is_err());
    }
    assert_eq!(
        json!(store.execution_record(&root).await.unwrap().unwrap()),
        json!(completed)
    );
    store
        .claim_queued_job(&lease, &next, &next_job.digest, true)
        .await
        .unwrap()
        .unwrap();
    store
        .begin_execution(&lease, next_record, false)
        .await
        .unwrap();
    assert!(
        store
            .finish_execution(&lease, completed.clone())
            .await
            .is_err()
    );
    assert_eq!(
        json!(store.execution_record(&root).await.unwrap().unwrap()),
        json!(completed)
    );
    assert_eq!(
        store.execution_job(&root).await.unwrap().unwrap().status,
        JobStatus::Closed
    );
    store.release_lease(&lease).await.unwrap();
}

async fn direct_contract<A: RuntimeAuthority>(store: &A, compiled: &CompiledProgram, base: &str) {
    let thread = format!("{base}/direct-thread");
    let root = format!("{base}/direct-root");
    let lease = store
        .acquire_lease(
            compiled.checkpoint_key(&thread),
            "direct-audit".into(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    let running = ExecutionRecord {
        submission: None,
        run_id: root.clone(),
        thread_id: thread,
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
    let state = RunState {
        execution_run_id: Some(root.clone()),
        complete: true,
        ..Default::default()
    };
    let completed = |output: &str| ExecutionRecord {
        status: "completed".into(),
        outcome: Some(RunOutcome::Completed {
            output: output.into(),
            state: state.clone(),
        }),
        ..running.clone()
    };
    let original = completed("original");
    store
        .finish_execution(&lease, original.clone())
        .await
        .unwrap();
    store
        .finish_execution(&lease, original.clone())
        .await
        .unwrap();
    assert!(
        store
            .finish_execution(&lease, completed("forged"))
            .await
            .is_err()
    );
    assert_eq!(
        serde_json::to_value(store.execution_record(&root).await.unwrap().unwrap()).unwrap(),
        serde_json::to_value(original).unwrap()
    );
    store
        .begin_execution(&lease, running.clone(), true)
        .await
        .unwrap();
    let next = completed("legitimate-resume");
    store.finish_execution(&lease, next.clone()).await.unwrap();
    assert_eq!(
        serde_json::to_value(store.execution_record(&root).await.unwrap().unwrap()).unwrap(),
        serde_json::to_value(next).unwrap()
    );
    store.release_lease(&lease).await.unwrap();
}
