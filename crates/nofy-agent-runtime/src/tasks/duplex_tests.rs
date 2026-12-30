use super::*;

#[tokio::test]
async fn idle_preflight_observes_failure_committed_while_waiting_for_task_journal() {
    let context = RunContext::new("parent-thread", "root");
    let (scope, _owner) = Scope::open(&context, None, "fixture", None).await.unwrap();
    let mut journal = scope.shared.journal.lock().await;
    let idle = scope.has_running();
    tokio::pin!(idle);
    assert!(futures::poll!(&mut idle).is_pending());
    // A child settles under the journal lock, but its terminal save fails.
    // An idle check must not use the earlier clean failure view with this
    // later speculative outcome and then start another parent model turn.
    journal
        .admit(
            "worker",
            &LaunchTask {
                tool: "child".into(),
                arguments: json!({}),
                call_id: "spawn".into(),
                state: Arc::new(RunState::default()),
                identity: "fixture".into(),
            },
            &scope.shared.notify,
            None,
        )
        .await
        .unwrap();
    journal.poison("terminal save failed".into());
    drop(journal);
    assert!(
        matches!(idle.await, Err(Error::Checkpoint(reason)) if reason == "terminal save failed")
    );
}

#[tokio::test]
async fn idle_preflight_and_join_do_not_complete_after_last_child_is_cancelled() {
    let context = RunContext::new("parent-thread", "root");
    let (scope, _owner) = Scope::open(&context, None, "fixture", None).await.unwrap();
    let mut journal = scope.shared.journal.lock().await;
    let idle = scope.has_running();
    tokio::pin!(idle);
    assert!(futures::poll!(&mut idle).is_pending());
    let finish = scope.finish();
    tokio::pin!(finish);
    assert!(futures::poll!(&mut finish).is_pending());
    // Reproduce a root cancellation during the locked last-child settlement.
    context.cancel.cancel();
    journal
        .admit(
            "worker",
            &LaunchTask {
                tool: "child".into(),
                arguments: json!({}),
                call_id: "spawn".into(),
                state: Arc::new(RunState::default()),
                identity: "fixture".into(),
            },
            &scope.shared.notify,
            None,
        )
        .await
        .unwrap();
    journal
        .settle("worker", TaskOutcome::Cancelled, &scope.shared.notify)
        .await
        .unwrap();
    drop(journal);
    assert!(matches!(idle.await, Err(Error::Cancelled)));
    assert!(matches!(finish.await, Err(Error::Cancelled)));
}
