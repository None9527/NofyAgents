use super::*;
async fn native_tool_recovery(url: &str) {
    use nofy_agent_runtime::{
        ToolCall,
        history::{ChildRunRecord, ExecutionRecord},
        interjection::PendingInterjection,
        mailbox::{InputAddress, InputInbox, MailboxSender},
        runtime_contract::*,
    };
    let a = NetworkRuntimeCore::connect(url).await.unwrap();
    let b = NetworkRuntimeCore::connect(url).await.unwrap();
    let compiled = compiled_fixture();
    let base = format!("recovery-{}", uuid::Uuid::new_v4());
    let root = format!("{base}-root");
    let next = format!("{base}-next");
    let thread = format!("{base}-thread");
    let submit = |run: &str| {
        let input = Some(PendingInterjection {
            text: "recover".into(),
            attachments: vec![],
        });
        let request = ManagedRunRequest {
            run_id: run.into(),
            thread_id: thread.clone(),
            system: "system".into(),
            release: "d".repeat(64),
            program: "chat".into(),
            input: input.clone(),
            parameters: None,
            approval_mode: None,
        };
        let submission = ProgramSubmission::for_program(&compiled, &thread, run, input).unwrap();
        (request, submission)
    };
    let (request, submission) = submit(&root);
    let first = a
        .enqueue_managed_job(request, submission.clone())
        .await
        .unwrap();
    let (request2, submission2) = submit(&next);
    b.enqueue_managed_job(request2, submission2).await.unwrap();
    let heads = b
        .managed_queue_heads(first.run.sequence - 1, 256)
        .await
        .unwrap();
    assert!(heads.iter().any(|(_, id)| id == &root));
    assert!(!heads.iter().any(|(_, id)| id == &next));
    let key = submission.thread_key();
    let lease = a
        .acquire_lease(
            key.clone(),
            "recovery-worker".into(),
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
    let job = b.execution_job(&root).await.unwrap().unwrap();
    let claim = a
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
    let call = ToolCall {
        id: "original-tool".into(),
        name: "test".into(),
        arguments: json!({"original":true}),
    };
    let state = RunState {
        execution_run_id: Some(root.clone()),
        model_sequence: 3,
        in_flight: Some(call.clone()),
        pending_tools: std::collections::VecDeque::from([call.clone()]),
        ..Default::default()
    };
    let mut state = state;
    state.input_progress.initial = Some(claim.saved.proof().unwrap());
    let cp = Checkpoint {
        version: 1,
        revision: 1,
        composition: record.composition.clone(),
        state,
    };
    let fenced = a.fenced_state(&lease).unwrap();
    fenced.save(&key, None, cp.clone()).await.unwrap();
    b.acknowledge_initial_job_input(&lease, &claim.saved)
        .await
        .unwrap();
    let target = b.root_recovery_target(&root).await.unwrap().unwrap();
    assert_eq!((target.model_sequence, target.checkpoint_revision), (3, 1));
    assert_eq!(target.call, call);
    assert_eq!(a.recovery_root_key(&root).await.unwrap(), key);
    assert!(
        b.validate_recovery_root(&foreign, &root, true)
            .await
            .is_err()
    );
    let identity = RecoveryRootIdentity {
        root_run_id: root.clone(),
        thread_id: thread.clone(),
        thread_key: key.clone(),
        composition: record.composition.clone(),
        snapshot: record.snapshot.clone(),
    };
    let receipt = RootToolReconciliation {
        model_sequence: 3,
        call: call.clone(),
        result: json!({"authorized":"observed"}),
        is_error: false,
    };
    let mut wrong = receipt.clone();
    wrong.model_sequence = 4;
    assert!(
        b.accept_tool_evidence(&lease, identity.clone(), ToolEvidence::Root(wrong))
            .await
            .is_err()
    );
    assert!(
        a.accept_tool_evidence(
            &foreign,
            identity.clone(),
            ToolEvidence::Root(receipt.clone())
        )
        .await
        .is_err()
    );
    let (x, y) = tokio::join!(
        a.accept_tool_evidence(
            &lease,
            identity.clone(),
            ToolEvidence::Root(receipt.clone())
        ),
        b.accept_tool_evidence(
            &lease,
            identity.clone(),
            ToolEvidence::Root(receipt.clone())
        )
    );
    x.unwrap();
    y.unwrap();
    let evidence_key = tool_evidence_key(&root, &root, 3, &call.id);
    let saved = b
        .read_tool_evidence(&lease, &root, &evidence_key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.receipt.result, receipt.result);
    let mut altered = receipt.clone();
    altered.result = json!({"wrong":true});
    assert!(
        b.accept_tool_evidence(&lease, identity.clone(), ToolEvidence::Root(altered))
            .await
            .is_err()
    );
    assert_eq!(
        serde_json::to_value(fenced.load(&key).await.unwrap().unwrap()).unwrap(),
        serde_json::to_value(&cp).unwrap()
    );
    a.reject_tool_evidence(&lease, &root, &evidence_key, "operator verification failed")
        .await
        .unwrap();
    assert!(
        b.read_tool_evidence(&lease, &root, &evidence_key)
            .await
            .unwrap()
            .is_none()
    );
    // A descendant's own checkpoint and native model sequence are the only
    // acceptable evidence target. Parent checkpoint remains unchanged.
    let child = format!("{base}-child");
    let child_thread = format!("{base}-child-thread");
    let child_key = compiled.checkpoint_key(&child_thread);
    let child_record = ChildRunRecord {
        root_run_id: root.clone(),
        parent_run_id: root.clone(),
        run_id: child.clone(),
        thread_id: child_thread.clone(),
        agent_name: compiled.snapshot.name().into(),
        composition: record.composition.clone(),
        status: "running".into(),
        error: None,
        kind: Some("agent".into()),
        checkpoint_key: Some(child_key.clone()),
        node_id: None,
        workflow_ref: None,
    };
    a.begin_attached_child(&lease, child_record).await.unwrap();
    let call2 = ToolCall {
        id: "child-tool".into(),
        name: "test".into(),
        arguments: json!({"child":true}),
    };
    let child_cp = Checkpoint {
        version: 1,
        revision: 1,
        composition: record.composition.clone(),
        state: RunState {
            execution_run_id: Some(child.clone()),
            model_sequence: 7,
            in_flight: Some(call2.clone()),
            pending_tools: std::collections::VecDeque::from([call2.clone()]),
            ..Default::default()
        },
    };
    fenced
        .save(&child_key, None, child_cp.clone())
        .await
        .unwrap();
    let targets = b.child_recovery_targets(&root, None, 20).await.unwrap();
    assert_eq!(targets.targets.len(), 1);
    assert_eq!(targets.targets.first().unwrap().model_sequence, 7);
    let receipt = ChildReconciliation {
        child_run_id: child.clone(),
        model_sequence: 7,
        call: call2.clone(),
        result: json!({"child-result":true}),
        is_error: false,
    };
    b.accept_tool_evidence(&lease, identity, ToolEvidence::Attached(receipt.clone()))
        .await
        .unwrap();
    let child_evidence = tool_evidence_key(&root, &child, 7, &call2.id);
    assert_eq!(
        a.read_tool_evidence(&lease, &root, &child_evidence)
            .await
            .unwrap()
            .unwrap()
            .receipt
            .result,
        receipt.result
    );
    assert_eq!(
        serde_json::to_value(fenced.load(&child_key).await.unwrap().unwrap()).unwrap(),
        serde_json::to_value(child_cp).unwrap()
    );
    let status = a.execution_status(&root).await.unwrap();
    assert_eq!(status["execution"]["status"], "running");
    assert_eq!(status["children_summary"]["by_status"]["running"], 1);
    let address = InputAddress {
        root_run_id: root.clone(),
        run_id: child,
        thread_id: child_thread,
        agent: compiled.snapshot.name().into(),
    };
    let sequence = a.cancel(&address, "child-cancel").await.unwrap();
    b.validate_pending_cancel(&lease, &address, sequence)
        .await
        .unwrap();
    assert!(
        a.validate_pending_cancel(&foreign, &address, sequence)
            .await
            .is_err()
    );
    fenced.acknowledge_cancel(&address, sequence).await.unwrap();
    assert!(
        a.validate_pending_cancel(&lease, &address, sequence)
            .await
            .is_err()
    );

    // Multiple original budget floors participate in the same command.
    // The second target's invalid ceiling rolls back the first floor too.
    let scope_a = BudgetScope {
        root_run_id: root.clone(),
        identity: "floor-a".into(),
    };
    let scope_b = BudgetScope {
        root_run_id: root.clone(),
        identity: "floor-b".into(),
    };
    let original = BudgetLimits {
        max_model_calls: Some(2),
        max_input_tokens: Some(100),
        ..Default::default()
    };
    fenced
        .enroll(&BudgetSpec {
            scope: scope_a.clone(),
            limits: original.clone(),
        })
        .await
        .unwrap();
    fenced
        .enroll(&BudgetSpec {
            scope: scope_b.clone(),
            limits: original.clone(),
        })
        .await
        .unwrap();
    let requested = BudgetLimits {
        max_model_calls: Some(3),
        ..Default::default()
    };
    let command = ManagedAction {
        command_id: format!("{base}-amend"),
        run_id: root.clone(),
        command: RunCommand::AmendBudget {
            limits: requested.clone(),
            profile_identity: None,
        },
    };
    b.enqueue_work_action(command.clone()).await.unwrap();
    let target = |id: &str, ceiling: u64| BudgetAmendTarget {
        profile_identity: id.into(),
        ledger_identity: id.into(),
        authority_identity: a.authority_identity().into(),
        ceilings: BudgetLimits {
            max_model_calls: Some(ceiling),
            ..Default::default()
        },
    };
    let amend = BudgetAmendment {
        run_id: root.clone(),
        command_id: command.command_id,
        profile_identity: None,
        requested_limits: requested,
        targets: vec![target("floor-a", 4), target("floor-b", 2)],
    };
    assert!(a.amend_managed_budget(&lease, amend.clone()).await.is_err());
    assert_eq!(
        b.inspect(&scope_a).await.unwrap().unwrap().spec.limits,
        original
    );
    assert_eq!(
        b.inspect(&scope_b).await.unwrap().unwrap().spec.limits,
        original
    );
    let mut amend = amend;
    amend.targets = vec![target("floor-b", 4), target("floor-a", 4)];
    assert!(
        a.amend_managed_budget(&foreign, amend.clone())
            .await
            .is_err()
    );
    a.amend_managed_budget(&lease, amend.clone()).await.unwrap();
    b.amend_managed_budget(&lease, amend).await.unwrap();
    for scope in [&scope_a, &scope_b] {
        let summary = b.inspect(scope).await.unwrap().unwrap();
        assert_eq!(summary.spec.limits.max_model_calls, Some(3));
        assert_eq!(summary.spec.limits.max_input_tokens, Some(100));
        let events = b.events(scope, 0, 100).await.unwrap();
        assert_eq!(
            events.iter().filter(|e| e.kind == "limits_amended").count(),
            1
        );
    }
    a.release_lease(&lease).await.unwrap();
    b.release_lease(&foreign).await.unwrap();
}
#[tokio::test]
#[ignore = "requires a disposable native PostgreSQL server"]
async fn postgres_tool_recovery_contract() {
    native_tool_recovery(&std::env::var("NOFY_TEST_RUNTIME_POSTGRES_URL").unwrap()).await;
}
#[tokio::test]
#[ignore = "requires a disposable native MySQL server"]
async fn mysql_tool_recovery_contract() {
    native_tool_recovery(&std::env::var("NOFY_TEST_RUNTIME_MYSQL_URL").unwrap()).await;
}
