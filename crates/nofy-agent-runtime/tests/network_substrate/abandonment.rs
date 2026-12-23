use super::*;
async fn native_abandonment_contract(url: &str) {
    use nofy_agent_runtime::{
        events::EventHistoryReader,
        history::{ChildRunRecord, ExecutionHistoryReader, ExecutionRecord},
        interjection::PendingInterjection,
        mailbox::{InputAddress, InputStatus, MailEnvelope, MailInput, MailboxSender},
        runtime_contract::*,
    };
    let a = NetworkRuntimeCore::connect(url).await.unwrap();
    let b = NetworkRuntimeCore::connect(url).await.unwrap();
    let compiled = compiled_fixture();
    let base = format!("abandon-native-{}", uuid::Uuid::new_v4());
    let root = format!("{base}-root");
    let next = format!("{base}-next");
    let thread = format!("{base}-thread");
    let message = |s: &str| PendingInterjection {
        text: s.into(),
        attachments: vec![],
    };
    let submit = |run: &str| {
        let input = Some(message("request"));
        let request = ManagedRunRequest {
            run_id: run.into(),
            thread_id: thread.clone(),
            system: "system".into(),
            release: "c".repeat(64),
            program: "chat".into(),
            input: input.clone(),
            parameters: None,
            approval_mode: None,
        };
        let submission = ProgramSubmission::for_program(&compiled, &thread, run, input).unwrap();
        (request, submission)
    };
    let (req, sub) = submit(&root);
    a.enqueue_managed_job(req, sub.clone()).await.unwrap();
    let (req2, sub2) = submit(&next);
    b.enqueue_managed_job(req2, sub2).await.unwrap();
    let key = sub.thread_key();
    let lease = a
        .acquire_lease(
            key.clone(),
            "abandon-worker".into(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    let foreign = b
        .acquire_lease(
            format!("{key}-foreign"),
            "foreign".into(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    let job = a.execution_job(&root).await.unwrap().unwrap();
    let claim = b
        .claim_queued_job(&lease, &root, &job.digest, true)
        .await
        .unwrap()
        .unwrap();
    let record = ExecutionRecord {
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
    a.begin_execution(&lease, record.clone(), false)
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
        composition: record.composition.clone(),
        state,
    };
    let fenced = a.fenced_state(&lease).unwrap();
    fenced.save(&key, None, cp.clone()).await.unwrap();
    a.acknowledge_initial_job_input(&lease, &claim.saved)
        .await
        .unwrap();
    let address = InputAddress {
        root_run_id: root.clone(),
        run_id: root.clone(),
        thread_id: thread.clone(),
        agent: compiled.snapshot.name().into(),
    };
    let mail = MailEnvelope {
        address: address.clone(),
        input_id: "pending".into(),
        input: MailInput::FollowUp {
            message: message("retain original"),
        },
    };
    b.submit(mail.clone()).await.unwrap();
    let child = format!("{base}-child");
    let child_record = ChildRunRecord {
        root_run_id: root.clone(),
        parent_run_id: root.clone(),
        run_id: child.clone(),
        thread_id: format!("{base}-child-thread"),
        agent_name: compiled.snapshot.name().into(),
        composition: record.composition.clone(),
        status: "running".into(),
        error: None,
        kind: Some("agent".into()),
        checkpoint_key: None,
        node_id: None,
        workflow_ref: None,
    };
    a.begin_attached_child(&lease, child_record.clone())
        .await
        .unwrap();
    let scope = BudgetScope {
        root_run_id: root.clone(),
        identity: "unresolved-effect".into(),
    };
    let spec = BudgetSpec {
        scope: scope.clone(),
        limits: BudgetLimits::default(),
    };
    let request = BudgetRequest {
        operation_id: "effect".into(),
        fingerprint: "a".repeat(64),
        reserve: BudgetCost {
            model_calls: 1,
            ..Default::default()
        },
        depth: 0,
        activity: BudgetActivity::Operation,
        unbounded_tokens: false,
    };
    let reservation = match fenced.reserve(&spec, &request).await.unwrap() {
        BudgetDecision::Granted(r) => r,
        other => panic!("expected reservation {other:?}"),
    };
    assert!(matches!(
        fenced.claim(&reservation).await.unwrap(),
        BudgetClaim::Dispatch
    ));
    let before_budget = a.inspect(&scope).await.unwrap().unwrap();
    let before_cp = serde_json::to_value(&cp).unwrap();
    let earlier = ManagedAction {
        command_id: format!("{base}-resume"),
        run_id: root.clone(),
        command: RunCommand::Resume,
    };
    a.enqueue_work_action(earlier.clone()).await.unwrap();
    let invalid = ManagedAction {
        command_id: format!("{base}-invalid"),
        run_id: root.clone(),
        command: RunCommand::Abandon {
            reason: "stop".into(),
            acknowledge_unresolved: false,
        },
    };
    assert!(b.enqueue_work_action(invalid).await.is_err());
    let abandon = ManagedAction {
        command_id: format!("{base}-abandon"),
        run_id: root.clone(),
        command: RunCommand::Abandon {
            reason: "operator closure".into(),
            acknowledge_unresolved: true,
        },
    };
    b.enqueue_work_action(abandon.clone()).await.unwrap();
    assert!(
        a.apply_administrative_action(&foreign, &abandon.command_id)
            .await
            .is_err()
    );
    assert!(a.abandonment(&root).await.unwrap().is_none());
    assert_eq!(
        b.input_status(&address, "pending")
            .await
            .unwrap()
            .unwrap()
            .status,
        InputStatus::Pending
    );
    let (x, y) = tokio::join!(
        a.apply_administrative_action(&lease, &abandon.command_id),
        b.apply_administrative_action(&lease, &abandon.command_id)
    );
    let x = x.unwrap();
    let y = y.unwrap();
    assert_eq!(
        serde_json::to_value(&x).unwrap(),
        serde_json::to_value(y).unwrap()
    );
    let receipt = x.abandonment.unwrap();
    assert_eq!(receipt.cancelled_jobs, 1);
    assert_eq!(receipt.rejected_inputs, 1);
    assert_eq!(receipt.superseded_commands, 1);
    assert_eq!(receipt.child_count, 1);
    assert_eq!(receipt.checkpoint_revision, Some(1));
    assert_eq!(receipt.reason, "operator closure");
    assert_eq!(
        a.execution_job(&root).await.unwrap().unwrap().status,
        JobStatus::Abandoned
    );
    assert_eq!(
        a.execution_job(&next).await.unwrap().unwrap().status,
        JobStatus::Cancelled
    );
    assert!(
        b.managed_action(&earlier.command_id)
            .await
            .unwrap()
            .unwrap()
            .error
            .unwrap()
            .contains("superseded")
    );
    assert_eq!(
        b.input_status(&address, "pending")
            .await
            .unwrap()
            .unwrap()
            .status,
        InputStatus::Rejected
    );
    assert_eq!(a.submit(mail).await.unwrap().status, InputStatus::Rejected);
    assert!(a.validate_open_thread(&lease).await.is_err());
    let (_, third) = submit(&format!("{base}-third"));
    assert!(b.enqueue_program_job(third).await.is_err());
    assert!(a.begin_execution(&lease, record, false).await.is_err());
    // The seal is administrative only. No original checkpoint, child or
    // charged/uncertain model receipt is fabricated or cleared.
    assert_eq!(
        serde_json::to_value(fenced.load(&key).await.unwrap().unwrap()).unwrap(),
        before_cp
    );
    assert_eq!(a.inspect(&scope).await.unwrap().unwrap(), before_budget);
    let children = b.children(&root).await.unwrap();
    assert_eq!(
        serde_json::to_value(children.first().unwrap()).unwrap(),
        serde_json::to_value(child_record).unwrap()
    );
    let events = b.read_page(&root, 0, 100).await.unwrap();
    assert!(events.iter().any(|e| matches!(
        &e.event,
        nofy_agent_runtime::events::RunEvent::Input {
            status: InputStatus::Rejected,
            ..
        }
    )));
    let stored = a.abandonment(&root).await.unwrap().unwrap();
    assert_eq!(
        serde_json::to_value(stored).unwrap(),
        serde_json::to_value(&receipt).unwrap()
    );
    a.release_lease(&lease).await.unwrap();
    let replacement = b
        .acquire_lease(key, "replacement".into(), Duration::from_secs(60))
        .await
        .unwrap();
    let replay = a
        .apply_administrative_action(&replacement, &abandon.command_id)
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(replay.abandonment.unwrap()).unwrap(),
        serde_json::to_value(receipt).unwrap()
    );
    b.release_lease(&replacement).await.unwrap();
    b.release_lease(&foreign).await.unwrap();
}
#[tokio::test]
#[ignore = "requires a disposable native PostgreSQL server"]
async fn postgres_abandonment_contract() {
    native_abandonment_contract(&std::env::var("NOFY_TEST_RUNTIME_POSTGRES_URL").unwrap()).await;
}
#[tokio::test]
#[ignore = "requires a disposable native MySQL server"]
async fn mysql_abandonment_contract() {
    native_abandonment_contract(&std::env::var("NOFY_TEST_RUNTIME_MYSQL_URL").unwrap()).await;
}
