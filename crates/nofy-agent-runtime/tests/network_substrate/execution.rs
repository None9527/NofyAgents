use super::*;

async fn native_program_contract(url: &str) {
    use nofy_agent_runtime::{
        RunOutcome, ToolCall,
        events::{EventHistoryReader, EventScope, RunEvent},
        history::{ChildRunRecord, ExecutionHistoryReader, ExecutionRecord},
        interjection::PendingInterjection,
        mailbox::{
            InputAddress, InputInbox, InputKind, InputStatus, MailEnvelope, MailInput,
            MailboxSender,
        },
        runtime_contract::{ClosedJobIdentity, JobStatus, ProgramSubmission, cached_job_outcome},
    };
    let a = NetworkRuntimeCore::connect(url).await.unwrap();
    let b = NetworkRuntimeCore::connect(url).await.unwrap();
    let compiled = compiled_fixture();
    let base = format!("native-program/{}", uuid::Uuid::new_v4());
    let root = format!("{base}/root");
    let next = format!("{base}/next");
    let third = format!("{base}/third");
    let thread = format!("{base}/thread");
    let input = |text: &str| PendingInterjection {
        text: text.into(),
        attachments: vec![],
    };
    let submit = |run: &str, text: &str| {
        ProgramSubmission::for_program(&compiled, &thread, run, Some(input(text))).unwrap()
    };
    let first = submit(&root, "first");
    let (x, y) = tokio::join!(
        a.enqueue_program_job(first.clone()),
        b.enqueue_program_job(first.clone())
    );
    let (x, y) = (x.unwrap(), y.unwrap());
    assert_eq!((x.sequence, &x.digest), (y.sequence, &y.digest));
    assert!(
        a.enqueue_program_job(submit(&root, "altered"))
            .await
            .is_err()
    );
    let wrong_thread = ProgramSubmission::for_program(
        &compiled,
        format!("{thread}/other"),
        &root,
        Some(input("first")),
    )
    .unwrap();
    assert!(b.enqueue_program_job(wrong_thread).await.is_err());
    let next_job = b
        .enqueue_program_job(submit(&next, "second"))
        .await
        .unwrap();
    assert!(next_job.sequence > x.sequence);
    let third_job = a
        .enqueue_program_job(submit(&third, "third"))
        .await
        .unwrap();
    a.cancel_queued_job(&third).await.unwrap();
    b.cancel_queued_job(&third).await.unwrap();
    assert_eq!(
        a.execution_job(&third).await.unwrap().unwrap().status,
        JobStatus::Cancelled
    );
    assert!(third_job.sequence > next_job.sequence);
    let key = first.thread_key();
    assert_eq!(
        b.next_queued_job(&key).await.unwrap().as_deref(),
        Some(root.as_str())
    );
    let ttl = Duration::from_secs(60);
    let mut lease = a
        .acquire_lease(key.clone(), "worker".into(), ttl)
        .await
        .unwrap();
    let foreign = b
        .acquire_lease(format!("{key}/foreign"), "worker".into(), ttl)
        .await
        .unwrap();
    assert!(
        b.claim_queued_job(&foreign, &root, &x.digest, false)
            .await
            .is_err()
    );
    assert!(
        a.claim_queued_job(&lease, &root, "bad-digest", false)
            .await
            .is_err()
    );
    assert!(
        b.claim_queued_job(&lease, &next, &next_job.digest, false)
            .await
            .unwrap()
            .is_none()
    );
    let claim = a
        .claim_queued_job(&lease, &root, &x.digest, true)
        .await
        .unwrap()
        .unwrap();
    assert!(!claim.initialized);
    let root_record = ExecutionRecord {
        submission: Some(x.digest.clone()),
        run_id: root.clone(),
        thread_id: thread.clone(),
        snapshot: compiled.snapshot.clone(),
        composition: compiled.composition_identity().into(),
        status: "running".into(),
        outcome: None,
        error: None,
        model_failure: None,
    };
    a.begin_execution(&lease, root_record.clone(), false)
        .await
        .unwrap();
    assert!(a.cancel_queued_job(&root).await.is_err());
    // Simulate a crash after root admission but before initial input CAS.
    a.release_lease(&lease).await.unwrap();
    lease = b
        .acquire_lease(key.clone(), "replacement".into(), ttl)
        .await
        .unwrap();
    let claim = b
        .claim_queued_job(&lease, &root, &x.digest, true)
        .await
        .unwrap()
        .unwrap();
    assert!(!claim.initialized);
    b.begin_execution(&lease, root_record.clone(), false)
        .await
        .unwrap();
    assert!(
        a.acknowledge_initial_job_input(&lease, &claim.saved)
            .await
            .is_err()
    );
    let mut state = RunState {
        execution_run_id: Some(root.clone()),
        ..Default::default()
    };
    state.input_progress.initial = Some(claim.saved.proof().unwrap());
    let cp = Checkpoint {
        version: 1,
        revision: 1,
        composition: root_record.composition.clone(),
        state: state.clone(),
    };
    let guarded = a.fenced_state(&lease).unwrap();
    guarded.save(&key, None, cp.clone()).await.unwrap();
    a.acknowledge_initial_job_input(&lease, &claim.saved)
        .await
        .unwrap();
    b.acknowledge_initial_job_input(&lease, &claim.saved)
        .await
        .unwrap();
    assert_eq!(
        a.execution_job(&root).await.unwrap().unwrap().status,
        JobStatus::Running
    );
    assert!(
        a.begin_execution(&lease, root_record.clone(), false)
            .await
            .is_err()
    );
    assert!(
        b.claim_queued_job(&lease, &root, &x.digest, true)
            .await
            .unwrap()
            .unwrap()
            .initialized
    );

    let scope = EventScope {
        root_run_id: root.clone(),
        run_id: root.clone(),
        thread_id: thread.clone(),
        parent_run_id: None,
        node_id: None,
        agent: compiled.snapshot.name().into(),
    };
    let (p, q) = tokio::join!(
        a.append_event_batch(
            &lease,
            &root,
            vec![(scope.clone(), RunEvent::RunStarted { resume: false }, 10)]
        ),
        b.append_event_batch(
            &lease,
            &root,
            vec![(scope.clone(), RunEvent::ModelStarted { step: 1 }, 11)]
        )
    );
    assert_ne!(p.unwrap(), q.unwrap());
    a.append_stable_event(
        &lease,
        &root,
        scope.clone(),
        RunEvent::Finished,
        "stable".into(),
        12,
    )
    .await
    .unwrap();
    b.append_stable_event(
        &lease,
        &root,
        scope.clone(),
        RunEvent::Finished,
        "stable".into(),
        13,
    )
    .await
    .unwrap();
    assert!(
        b.append_stable_event(
            &lease,
            &root,
            scope.clone(),
            RunEvent::ModelStarted { step: 2 },
            "stable".into(),
            14
        )
        .await
        .is_err()
    );
    assert!(
        b.append_event_batch(
            &foreign,
            &root,
            vec![(scope.clone(), RunEvent::Finished, 14)]
        )
        .await
        .is_err()
    );
    let events = b.read_page(&root, 0, 100).await.unwrap();
    assert_eq!(
        events.iter().map(|e| e.cursor).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );

    let child_id = format!("{base}/child");
    let child_thread = format!("{base}/child-thread");
    let child = ChildRunRecord {
        root_run_id: root.clone(),
        parent_run_id: root.clone(),
        run_id: child_id.clone(),
        thread_id: child_thread.clone(),
        agent_name: compiled.snapshot.name().into(),
        composition: root_record.composition.clone(),
        status: "running".into(),
        error: None,
        kind: Some("agent".into()),
        checkpoint_key: Some(format!("{base}/child-checkpoint")),
        workflow_ref: None,
        node_id: Some("child-tool".into()),
    };
    a.begin_attached_child(&lease, child.clone()).await.unwrap();
    let mut invalid_child = child.clone();
    invalid_child.composition = "forged".into();
    assert!(b.begin_attached_child(&lease, invalid_child).await.is_err());
    assert!(
        a.end_attached_child(&foreign, &root, &child_id, "cancelled".into(), None)
            .await
            .is_err()
    );
    assert_eq!(b.children(&root).await.unwrap()[0].status, "running");

    let address = InputAddress {
        root_run_id: root.clone(),
        run_id: root.clone(),
        thread_id: thread.clone(),
        agent: compiled.snapshot.name().into(),
    };
    let child_address = InputAddress {
        root_run_id: root.clone(),
        run_id: child_id.clone(),
        thread_id: child_thread,
        agent: compiled.snapshot.name().into(),
    };
    let mail = |id: &str, input: MailInput| MailEnvelope {
        address: address.clone(),
        input_id: id.into(),
        input,
    };
    let steering = mail(
        "steer",
        MailInput::Interject {
            message: input("steer"),
        },
    );
    let follow = mail(
        "follow",
        MailInput::FollowUp {
            message: input("follow"),
        },
    );
    let tool = mail(
        "tool",
        MailInput::Tool {
            call: ToolCall {
                id: String::new(),
                name: "test".into(),
                arguments: json!({}),
            },
        },
    );
    let later = mail(
        "later",
        MailInput::FollowUp {
            message: input("later"),
        },
    );
    let first_mail = a.submit(steering.clone()).await.unwrap();
    assert_eq!(
        b.submit(steering.clone()).await.unwrap().sequence,
        first_mail.sequence
    );
    assert!(
        a.submit(mail(
            "steer",
            MailInput::Interject {
                message: input("changed")
            }
        ))
        .await
        .is_err()
    );
    b.submit(follow.clone()).await.unwrap();
    a.submit(tool).await.unwrap();
    b.submit(later).await.unwrap();
    let other_state = b.fenced_state(&lease).unwrap();
    let follow_claim = InputInbox::claim(&guarded, &address, InputKind::FollowUp)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(follow_claim.envelope.input_id, "follow");
    assert_eq!(
        InputInbox::claim(&other_state, &address, InputKind::FollowUp)
            .await
            .unwrap()
            .unwrap()
            .sequence,
        follow_claim.sequence
    );
    let mut forged = follow_claim.clone();
    forged.sequence += 1;
    assert!(other_state.acknowledge(&forged, None).await.is_err());
    guarded.acknowledge(&follow_claim, None).await.unwrap();
    other_state.acknowledge(&follow_claim, None).await.unwrap();
    assert!(
        InputInbox::claim(&guarded, &address, InputKind::FollowUp)
            .await
            .unwrap()
            .is_none(),
        "tool barrier"
    );
    let steer = InputInbox::claim(&guarded, &address, InputKind::Interject)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(steer.envelope.input_id, "steer");
    guarded.acknowledge(&steer, None).await.unwrap();
    let tool_claim = InputInbox::claim(&other_state, &address, InputKind::Tool)
        .await
        .unwrap()
        .unwrap();
    guarded.acknowledge(&tool_claim, None).await.unwrap();
    let later_claim = InputInbox::claim(&other_state, &address, InputKind::FollowUp)
        .await
        .unwrap()
        .unwrap();
    guarded
        .acknowledge(&later_claim, Some("rejected".into()))
        .await
        .unwrap();
    assert!(other_state.acknowledge(&later_claim, None).await.is_err());
    let child_mail = MailEnvelope {
        address: child_address.clone(),
        input_id: "child-message".into(),
        input: MailInput::Interject {
            message: input("child"),
        },
    };
    a.submit(child_mail.clone()).await.unwrap();
    assert!(
        InputInbox::claim(
            &a.fenced_state(&foreign).unwrap(),
            &child_address,
            InputKind::Interject
        )
        .await
        .is_err()
    );
    let child_claim = InputInbox::claim(&other_state, &child_address, InputKind::Interject)
        .await
        .unwrap()
        .unwrap();
    guarded.acknowledge(&child_claim, None).await.unwrap();
    let c1 = a.cancel(&address, "cancel-a").await.unwrap();
    let c2 = b.cancel(&address, "cancel-b").await.unwrap();
    let cc = a.cancel(&child_address, "cancel-child").await.unwrap();
    assert_eq!(b.cancel(&address, "cancel-a").await.unwrap(), c1);
    assert!(c1 < c2 && c2 < cc);
    guarded.acknowledge_cancel(&address, c1).await.unwrap();
    assert_eq!(
        other_state.pending_cancel(&address).await.unwrap(),
        Some(c2)
    );
    assert!(
        guarded
            .acknowledge_cancel(&child_address, c2)
            .await
            .is_err()
    );
    guarded
        .acknowledge_cancel(&child_address, cc)
        .await
        .unwrap();
    b.release_lease(&lease).await.unwrap();
    let renewed = a
        .acquire_lease(key.clone(), "after-recovery".into(), ttl)
        .await
        .unwrap();
    assert!(
        InputInbox::claim(&guarded, &address, InputKind::Interject)
            .await
            .is_err()
    );
    assert!(guarded.acknowledge_cancel(&address, c2).await.is_err());
    let current = b.fenced_state(&renewed).unwrap();
    assert_eq!(current.pending_cancel(&address).await.unwrap(), Some(c2));
    current.acknowledge_cancel(&address, c2).await.unwrap();
    assert_eq!(current.pending_cancel(&address).await.unwrap(), None);
    b.end_attached_child(&renewed, &root, &child_id, "completed".into(), None)
        .await
        .unwrap();
    state.complete = true;
    current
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
        ..root_record.clone()
    };
    a.finish_execution(&renewed, completed.clone())
        .await
        .unwrap();
    let closed = a.execution_job(&root).await.unwrap().unwrap();
    assert_eq!(closed.status, JobStatus::Closed);
    let identity = ClosedJobIdentity {
        run_id: root.clone(),
        thread_id: thread.clone(),
        composition: root_record.composition.clone(),
        snapshot: root_record.snapshot.clone(),
    };
    assert!(
        matches!(a.closed_job_outcome(&renewed,identity.clone()).await.unwrap(),Some(RunOutcome::Completed{output,..}) if output=="done")
    );
    let forged = ExecutionRecord {
        outcome: Some(RunOutcome::Completed {
            output: "changed".into(),
            state,
        }),
        ..completed
    };
    assert!(b.finish_execution(&renewed, forged).await.is_err());
    assert!(
        b.claim_queued_job(&renewed, &next, &next_job.digest, true)
            .await
            .unwrap()
            .is_some()
    );
    let next_record = ExecutionRecord {
        run_id: next.clone(),
        submission: Some(next_job.digest),
        ..root_record
    };
    b.begin_execution(&renewed, next_record, false)
        .await
        .unwrap();
    assert!(
        a.submit(mail(
            "late",
            MailInput::Interject {
                message: input("late")
            }
        ))
        .await
        .is_err()
    );
    assert_eq!(
        b.submit(steering).await.unwrap().status,
        InputStatus::Delivered
    );
    assert_eq!(
        a.input_status(&address, "follow")
            .await
            .unwrap()
            .unwrap()
            .status,
        InputStatus::Delivered
    );
    assert!(a.closed_job_outcome(&renewed, identity).await.is_err());
    assert!(
        matches!(cached_job_outcome(b.execution_record(&root).await.unwrap().unwrap(),&closed.submission,&closed.digest).unwrap(),RunOutcome::Completed{output,..} if output=="done")
    );
    a.release_lease(&renewed).await.unwrap();
    b.release_lease(&foreign).await.unwrap();
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL test database"]
async fn postgres_native_program_job_mailbox_contract() {
    native_program_contract(&std::env::var("NOFY_TEST_RUNTIME_POSTGRES_URL").expect("test PG URL"))
        .await;
}
#[tokio::test]
#[ignore = "requires dedicated MySQL test database"]
async fn mysql_native_program_job_mailbox_contract() {
    native_program_contract(&std::env::var("NOFY_TEST_RUNTIME_MYSQL_URL").expect("test MySQL URL"))
        .await;
}
