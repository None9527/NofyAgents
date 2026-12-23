use super::*;

async fn native_managed_control_contract(url: &str) {
    use nofy_agent_runtime::{
        RunOutcome, ToolCall,
        history::{ExecutionHistoryReader, ExecutionRecord},
        interjection::PendingInterjection,
        mailbox::{InputAddress, InputInbox, MailboxSender},
        runtime_contract::{
            ActionReceiptIdentity, ApprovalLifecycle, ApprovalMode, ApprovalRequest, ApprovalScope,
            JobStatus, ManagedAction, ManagedRunRequest, ProgramSubmission, RuleApprovalEvidence,
            RunCommand, managed_action_digest,
        },
    };
    let a = NetworkRuntimeCore::connect(url).await.unwrap();
    let b = NetworkRuntimeCore::connect(url).await.unwrap();
    let compiled = compiled_fixture();
    let base = format!("managed-contract/{}", uuid::Uuid::new_v4());
    let root = format!("{base}/root");
    let thread = format!("{base}/thread");
    let input = Some(PendingInterjection {
        text: "managed".into(),
        attachments: vec![],
    });
    let request = ManagedRunRequest {
        approval_mode: Some(ApprovalMode::Build),
        run_id: root.clone(),
        thread_id: thread.clone(),
        system: "system".into(),
        release: "a".repeat(64),
        program: "chat".into(),
        input: input.clone(),
        parameters: None,
    };
    let submission = ProgramSubmission::for_program(&compiled, &thread, &root, input).unwrap();
    let (x, y) = tokio::join!(
        a.enqueue_managed_job(request.clone(), submission.clone()),
        b.enqueue_managed_job(request.clone(), submission.clone())
    );
    let (x, y) = (x.unwrap(), y.unwrap());
    assert_eq!(x.run.sequence, y.run.sequence);
    assert_eq!(x.run.request.release, request.release);
    let mut altered = request.clone();
    altered.release = "b".repeat(64);
    assert!(
        a.enqueue_managed_job(altered, submission.clone())
            .await
            .is_err()
    );
    let plain = ProgramSubmission::for_program(
        &compiled,
        format!("{thread}/plain"),
        format!("{root}/plain"),
        request.input.clone(),
    )
    .unwrap();
    a.enqueue_program_job(plain.clone()).await.unwrap();
    let mut bad = request.clone();
    bad.run_id = plain.run_id.clone();
    bad.thread_id = plain.thread_id.clone();
    assert!(b.enqueue_managed_job(bad, plain).await.is_err());
    let key = submission.thread_key();
    let ttl = Duration::from_secs(60);
    let lease = a
        .acquire_lease(key.clone(), "worker".into(), ttl)
        .await
        .unwrap();
    assert_eq!(
        b.execution_approval_mode(&lease, &root).await.unwrap(),
        Some(ApprovalMode::Build)
    );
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
    let guarded = b.fenced_state(&lease).unwrap();
    let cp = Checkpoint {
        version: 1,
        revision: 1,
        composition: record.composition.clone(),
        state: state.clone(),
    };
    guarded.save(&key, None, cp.clone()).await.unwrap();
    a.acknowledge_initial_job_input(&lease, &claim.saved)
        .await
        .unwrap();
    let approval = |id: &str| ApprovalRequest {
        run_id: root.clone(),
        thread_id: thread.clone(),
        step: 1,
        call: ToolCall {
            id: id.into(),
            name: "test".into(),
            arguments: json!({"target":"safe"}),
        },
        policy_id: Some("c".repeat(64)),
    };
    let rule = RuleApprovalEvidence {
        policy_id: "c".repeat(64),
        rule_key: "d".repeat(64),
        summary: json!({"class":"test"}),
    };
    let first = approval("first");
    let mut malformed_rule = rule.clone();
    malformed_rule.rule_key = "not-a-compiled-digest".into();
    assert!(
        a.request_approval(&lease, first.clone(), Some(malformed_rule))
            .await
            .is_err()
    );
    assert!(b.pending_approvals(&root).await.unwrap().is_empty());
    let (decision, offer) = a
        .request_approval(&lease, first.clone(), Some(rule.clone()))
        .await
        .unwrap();
    assert!(decision.is_none());
    assert!(
        offer["scopes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "thread")
    );
    assert_eq!(b.pending_approvals(&root).await.unwrap().len(), 1);
    let paused = ExecutionRecord {
        status: "paused".into(),
        outcome: Some(RunOutcome::Paused {
            reason: json!({"kind":"approval","request":first}),
            state: state.clone(),
        }),
        ..record.clone()
    };
    a.finish_execution(&lease, paused).await.unwrap();
    assert_eq!(
        a.execution_job(&root).await.unwrap().unwrap().status,
        JobStatus::Waiting
    );
    assert!(
        b.claim_queued_job(&lease, &root, &job.digest, true)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        a.decide_approval(&first, true, ApprovalScope::Thread, Some("foreign-root"))
            .await
            .is_err()
    );
    assert_eq!(a.pending_approvals(&root).await.unwrap().len(), 1);
    let (x, y) = tokio::join!(
        a.decide_approval(&first, true, ApprovalScope::Thread, Some(&root)),
        b.decide_approval(&first, true, ApprovalScope::Thread, Some(&root))
    );
    x.unwrap();
    y.unwrap();
    assert!(
        a.decide_approval(&first, false, ApprovalScope::Thread, Some(&root))
            .await
            .is_err()
    );
    assert!(
        a.decide_approval(&first, true, ApprovalScope::Root, Some(&root))
            .await
            .is_err()
    );
    assert!(
        b.claim_queued_job(&lease, &root, &job.digest, true)
            .await
            .unwrap()
            .unwrap()
            .initialized
    );
    a.begin_execution(&lease, record.clone(), true)
        .await
        .unwrap();
    let remembered = approval("remembered");
    assert_eq!(
        b.request_approval(&lease, remembered.clone(), Some(rule.clone()))
            .await
            .unwrap()
            .0,
        Some(true)
    );
    let grants = a.approval_grants("", 256, false).await.unwrap();
    let grant = grants
        .iter()
        .find(|g| g.anchor == format!("thread:{key}"))
        .unwrap();
    assert!(
        b.revoke_approval(&grant.grant_id, grant.revision + 1, "wrong-revision")
            .await
            .is_err()
    );
    let revoked = b
        .revoke_approval(&grant.grant_id, grant.revision, "revoke")
        .await
        .unwrap();
    assert!(!revoked.active);
    assert_eq!(
        a.revoke_approval(&grant.grant_id, grant.revision, "revoke")
            .await
            .unwrap()
            .revision,
        revoked.revision
    );
    let later = approval("later");
    assert_eq!(
        b.request_approval(&lease, later.clone(), Some(rule))
            .await
            .unwrap()
            .0,
        None
    );
    let address = InputAddress {
        root_run_id: root.clone(),
        run_id: root.clone(),
        thread_id: thread.clone(),
        agent: compiled.snapshot.name().into(),
    };
    let cancel = a.cancel(&address, "cancel-pending").await.unwrap();
    assert!(a.pending_approvals(&root).await.unwrap().is_empty());
    assert!(
        b.decide_approval(&later, true, ApprovalScope::Once, None)
            .await
            .is_err()
    );
    guarded.acknowledge_cancel(&address, cancel).await.unwrap();
    assert_eq!(a.pending_approvals(&root).await.unwrap().len(), 1);
    b.decide_fenced_approval(&lease, &root, &later, false, ApprovalScope::Once)
        .await
        .unwrap();
    assert!(a.pending_approvals(&root).await.unwrap().is_empty());
    let mk = |suffix: &str| ManagedAction {
        command_id: format!("{base}/{suffix}"),
        run_id: root.clone(),
        command: RunCommand::Resume,
    };
    let first_command = mk("action1");
    let second_command = mk("action2");
    let one = a.enqueue_work_action(first_command.clone()).await.unwrap();
    let two = b.enqueue_work_action(second_command.clone()).await.unwrap();
    assert!(one.sequence < two.sequence);
    assert_eq!(
        b.enqueue_work_action(first_command.clone())
            .await
            .unwrap()
            .sequence,
        one.sequence
    );
    assert!(
        a.claim_managed_action(&lease, &second_command.command_id)
            .await
            .is_err()
    );
    assert_eq!(
        b.claim_managed_action(&lease, &first_command.command_id)
            .await
            .unwrap()
            .record
            .sequence,
        one.sequence
    );
    let identity = |command: &ManagedAction| ActionReceiptIdentity {
        root_run_id: root.clone(),
        command_id: command.command_id.clone(),
        request_digest: managed_action_digest(command).unwrap(),
    };
    let mut forged = identity(&first_command);
    forged.request_digest = "d".repeat(64);
    assert!(
        a.settle_managed_action(&lease, forged, Err("wrong".into()))
            .await
            .is_err()
    );
    let settled = b
        .settle_managed_action(
            &lease,
            identity(&first_command),
            Err("explicit error".into()),
        )
        .await
        .unwrap();
    assert!(settled.finished && settled.error.as_deref() == Some("explicit error"));
    assert_eq!(
        a.claim_managed_action(&lease, &second_command.command_id)
            .await
            .unwrap()
            .record
            .sequence,
        two.sequence
    );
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
    let outcome = RunOutcome::Completed {
        output: "managed done".into(),
        state,
    };
    let completed = ExecutionRecord {
        status: "completed".into(),
        outcome: Some(outcome.clone()),
        ..record
    };
    let mut forged = identity(&second_command);
    forged.request_digest = "e".repeat(64);
    assert!(
        a.finish_execution_with_action(&lease, completed.clone(), forged, Ok(outcome.clone()))
            .await
            .is_err()
    );
    assert_eq!(
        b.execution_record(&root).await.unwrap().unwrap().status,
        "running"
    );
    assert_eq!(
        b.execution_job(&root).await.unwrap().unwrap().status,
        JobStatus::Running
    );
    assert!(
        !a.managed_action(&second_command.command_id)
            .await
            .unwrap()
            .unwrap()
            .finished
    );
    let done = b
        .finish_execution_with_action(&lease, completed, identity(&second_command), Ok(outcome))
        .await
        .unwrap();
    assert!(done.finished && done.outcome.is_some());
    assert_eq!(
        a.managed_run(&root).await.unwrap().unwrap().status,
        JobStatus::Closed
    );
    a.release_lease(&lease).await.unwrap();
}
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL test database"]
async fn postgres_native_managed_approval_control_contract() {
    native_managed_control_contract(
        &std::env::var("NOFY_TEST_RUNTIME_POSTGRES_URL").expect("test PG URL"),
    )
    .await;
}
#[tokio::test]
#[ignore = "requires dedicated MySQL test database"]
async fn mysql_native_managed_approval_control_contract() {
    native_managed_control_contract(
        &std::env::var("NOFY_TEST_RUNTIME_MYSQL_URL").expect("test MySQL URL"),
    )
    .await;
}
