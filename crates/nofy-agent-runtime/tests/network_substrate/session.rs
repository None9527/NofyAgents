use super::*;

async fn native_session_contract(url: &str) {
    use nofy_agent_runtime::{
        RunOutcome,
        history::{ExecutionHistoryReader, ExecutionRecord},
        interjection::PendingInterjection,
        runtime_contract::*,
        session_policy::{self as policy, Phase},
        system::content_digest,
    };
    let a = NetworkRuntimeCore::connect(url).await.unwrap();
    let b = NetworkRuntimeCore::connect(url).await.unwrap();
    let compiled = compiled_fixture();
    let base = format!("session-{}", uuid::Uuid::new_v4());
    let session = format!("{base}-session");
    let root = format!("{base}-root");
    let thread = format!("{base}-thread");
    let command = format!("{base}-start");
    let candidate = |root: &str, thread: &str, session: &str, command: &str, now: u64| {
        let input = Some(PendingInterjection {
            text: "session".into(),
            attachments: vec![],
        });
        let request = ManagedRunRequest {
            run_id: root.into(),
            thread_id: thread.into(),
            system: "system".into(),
            release: "a".repeat(64),
            program: "chat".into(),
            input: input.clone(),
            parameters: None,
            approval_mode: None,
        };
        let submission = ProgramSubmission::for_program(&compiled, thread, root, input).unwrap();
        let cmd = SessionStart {
            session_id: session.into(),
            command_id: command.into(),
            expected_session_revision: (),
            request_json: serde_json::to_string(&request).unwrap(),
            labels: Default::default(),
        };
        let body = serde_json::to_value(cmd).unwrap();
        let digest = content_digest(&("session.start", &body)).unwrap();
        let input = session_policy_input(
            Phase::Create,
            None,
            None,
            Some(session.into()),
            digest.clone(),
            Default::default(),
            now,
        );
        let snapshot = policy::agent_snapshot(&submission.snapshot).unwrap();
        let frozen = policy::Frozen::from_snapshot(snapshot, &request.release).unwrap();
        SessionOperation {
            receipt: SessionReceipt {
                session_id: session.into(),
                command_id: command.into(),
                operation: "session.start".into(),
                request_digest: digest,
                phase: "prepared".into(),
                session_revision: None,
                policy_revision: None,
                session: None,
                run_id: Some(root.into()),
                error: None,
            },
            request: body,
            prepared: Some(SessionStartPreparation {
                request,
                submission,
                policy: frozen,
                input,
                proposal: None,
                branch: None,
            }),
            turn_submission_digest: None,
        }
    };
    let now = a.session_now_ms().await.unwrap();
    let denied = candidate(
        &format!("{base}-denied"),
        &format!("{base}-denied-thread"),
        &format!("{base}-denied-session"),
        &format!("{base}-denied-cmd"),
        now,
    );
    let receipt = denied.receipt.clone();
    let prepared = a.prepare_session_start(denied).await.unwrap();
    let p = prepared.prepared.unwrap();
    let mut deny = policy::Proposal::allow(&p.input);
    deny.decision = policy::Decision::Deny;
    deny.reason = "denied admission".into();
    b.save_session_start_proposal(&receipt.command_id, &receipt.request_digest, deny)
        .await
        .unwrap();
    let denied_lease = a
        .acquire_lease(
            p.submission.thread_key(),
            "denied-test".into(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    assert!(
        a.apply_session_start(&denied_lease, &receipt.command_id, &receipt.request_digest)
            .await
            .is_err()
    );
    assert_eq!(
        b.reject_session_start(
            &receipt.command_id,
            &receipt.request_digest,
            "policy_rejected",
            "denied admission"
        )
        .await
        .unwrap()
        .phase,
        "rejected"
    );
    assert!(
        b.execution_job(&p.submission.run_id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        b.session_state(&receipt.session_id)
            .await
            .unwrap()
            .is_none()
    );
    a.release_lease(&denied_lease).await.unwrap();

    let intent = candidate(&root, &thread, &session, &command, now);
    let digest = intent.receipt.request_digest.clone();
    let (x, y) = tokio::join!(
        a.prepare_session_start(intent.clone()),
        b.prepare_session_start(intent.clone())
    );
    assert_eq!(
        serde_json::to_value(x.unwrap()).unwrap(),
        serde_json::to_value(y.unwrap()).unwrap()
    );
    let p = intent.prepared.unwrap();
    let mut proposal = policy::Proposal::allow(&p.input);
    proposal.display_name = Some("Test session".into());
    let mut other = proposal.clone();
    other.display_name = Some("Losing proposal".into());
    let (x, y) = tokio::join!(
        a.save_session_start_proposal(&command, &digest, proposal),
        b.save_session_start_proposal(&command, &digest, other)
    );
    let x = x.unwrap();
    let y = y.unwrap();
    assert_eq!(
        serde_json::to_value(&x).unwrap(),
        serde_json::to_value(&y).unwrap()
    );
    let winning = x.prepared.unwrap().proposal.unwrap().display_name;
    assert!(
        a.replay_session_operation(&command, &digest, true)
            .await
            .unwrap()
            .is_none()
    );
    let key = p.submission.thread_key();
    let lease = a
        .acquire_lease(
            key.clone(),
            "session-worker".into(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    let foreign = b
        .acquire_lease(
            format!("{key}-foreign"),
            "other-worker".into(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    assert!(
        b.apply_session_start(&foreign, &command, &digest)
            .await
            .is_err()
    );
    assert!(b.execution_job(&root).await.unwrap().is_none());
    let (x, y) = tokio::join!(
        a.apply_session_start(&lease, &command, &digest),
        b.apply_session_start(&lease, &command, &digest)
    );
    assert_eq!(
        serde_json::to_value(x.unwrap()).unwrap(),
        serde_json::to_value(y.unwrap()).unwrap()
    );
    assert_eq!(
        b.replay_session_operation(&command, &digest, true)
            .await
            .unwrap()
            .unwrap()
            .phase,
        "applied"
    );
    assert!(
        b.replay_session_operation(&command, "wrong", true)
            .await
            .is_err()
    );
    let state = b.session_state(&session).await.unwrap().unwrap();
    assert_eq!(state.budget_root_run_id, root);
    assert_eq!(state.display_name, winning);
    assert!(state.has_queued_input);
    assert!(!state.busy);
    let root_job = a.execution_job(&root).await.unwrap().unwrap();
    let metadata = SessionCommand {
        session_id: session.clone(),
        command_id: format!("{base}-metadata"),
        expected_session_revision: "0".into(),
        change: SessionChange::Metadata {
            display_name: Some(Some("renamed".into())),
            labels: None,
        },
    };
    let mut race = metadata.clone();
    race.command_id = format!("{base}-metadata-2");
    let (x, y) = tokio::join!(
        a.apply_session_change(metadata.clone(), None),
        b.apply_session_change(race.clone(), None)
    );
    assert_ne!(x.is_ok(), y.is_ok());
    let applied = if x.is_ok() { metadata } else { race };
    assert_eq!(
        b.apply_session_change(applied, None)
            .await
            .unwrap()
            .session_revision
            .as_deref(),
        Some("1")
    );
    let blocked = SessionPlan {
        session_id: session.clone(),
        expected_session_revision: "1".into(),
        change: SessionChange::Close,
    };
    assert!(
        !a.session_plan_basis(&blocked, None)
            .await
            .unwrap()
            .blocking_reasons
            .is_empty()
    );
    let closed = SessionCommand {
        session_id: session.clone(),
        command_id: format!("{base}-close"),
        expected_session_revision: "1".into(),
        change: SessionChange::Close,
    };
    assert!(b.apply_session_change(closed, None).await.is_err());

    let submit = |run: &str, text: &str| {
        ProgramSubmission::for_program(
            &compiled,
            &thread,
            run,
            Some(PendingInterjection {
                text: text.into(),
                attachments: vec![],
            }),
        )
        .unwrap()
    };
    let second = format!("{base}-second");
    let third = format!("{base}-third");
    let next = b
        .enqueue_program_job(submit(&second, "second"))
        .await
        .unwrap();
    let rejected = a
        .enqueue_program_job(submit(&third, "third"))
        .await
        .unwrap();
    let second_intent = b.prepare_session_admission(&second).await.unwrap().unwrap();
    assert_eq!(second_intent.session_id, session);
    assert_eq!(second_intent.job_digest, next.digest);
    assert_eq!(second_intent.policy_revision, 0);
    let mut bad = second_intent.clone();
    bad.job_digest = "wrong".into();
    assert!(
        a.persist_session_admission_proposal(bad, policy::Proposal::allow(&second_intent.input))
            .await
            .is_err()
    );
    let denied = b.prepare_session_admission(&third).await.unwrap().unwrap();
    assert_eq!(denied.job_digest, rejected.digest);
    let mut deny = policy::Proposal::allow(&denied.input);
    deny.decision = policy::Decision::Deny;
    deny.reason = "turn denied".into();
    a.persist_session_admission_proposal(denied, deny)
        .await
        .unwrap();
    assert_eq!(
        b.finalize_session_admission(&third)
            .await
            .unwrap()
            .as_deref(),
        Some("turn denied")
    );
    assert_eq!(
        a.execution_job(&third).await.unwrap().unwrap().status,
        JobStatus::Cancelled
    );
    assert!(a.execution_record(&third).await.unwrap().is_none());
    let denied_evidence = a
        .session_policy_admission(&session, &third)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(denied_evidence["phase"], "rejected");
    assert_eq!(denied_evidence["proposal"]["decision"], "deny");
    assert!(denied_evidence["error"].is_null());
    assert_eq!(
        b.execution_job(&third).await.unwrap().unwrap().digest,
        rejected.digest
    );

    // An evaluator fault is not a policy Deny. Persist its own evidence,
    // cancel only the unstarted affected job, and observe it across pools.
    let faulted = format!("{base}-faulted-policy");
    let faulted_job = a
        .enqueue_program_job(submit(&faulted, "faulted policy"))
        .await
        .unwrap();
    let intent = b
        .prepare_session_admission(&faulted)
        .await
        .unwrap()
        .unwrap();
    a.persist_session_admission_fault(
        intent.clone(),
        SessionError {
            code: "policy_evaluation_unconfirmed".into(),
            message: "fixture evaluator unknown".into(),
        },
    )
    .await
    .unwrap();
    assert!(
        b.persist_session_admission_proposal(
            intent.clone(),
            policy::Proposal::allow(&intent.input)
        )
        .await
        .is_err()
    );
    let evidence = b
        .session_policy_admission(&session, &faulted)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(evidence["phase"], "evaluation_failed");
    assert_eq!(evidence["error"]["code"], "policy_evaluation_unconfirmed");
    assert!(evidence["proposal"].is_null());
    assert_eq!(
        b.execution_job(&faulted).await.unwrap().unwrap().status,
        JobStatus::Cancelled
    );
    assert!(b.execution_record(&faulted).await.unwrap().is_none());
    let retained_faulted = b.execution_job(&faulted).await.unwrap().unwrap();
    assert_eq!(retained_faulted.digest, faulted_job.digest);
    assert_eq!(
        retained_faulted.submission.input.unwrap().text,
        "faulted policy"
    );
    // A queued job, explicit policy denial, and evaluator fault do not
    // establish execution membership. Only the enrolled root exists so far.
    // Both cancelled jobs remain independently inspectable by original IDs.
    let admitted = a.session_turns(&session, 0, 20).await.unwrap();
    assert_eq!(
        admitted
            .iter()
            .map(|t| t.run_id.as_str())
            .collect::<Vec<_>>(),
        [root.as_str()]
    );
    assert_eq!(admitted[0].submission_digest, root_job.digest);

    let record = |job: &ProgramJobRecord| ExecutionRecord {
        submission: Some(job.digest.clone()),
        run_id: job.submission.run_id.clone(),
        thread_id: thread.clone(),
        snapshot: compiled.snapshot.clone(),
        composition: compiled.composition_identity().into(),
        status: "running".into(),
        outcome: None,
        error: None,
        model_failure: None,
    };
    let initial = record(&root_job);
    let claim = b
        .claim_queued_job(&lease, &root, &root_job.digest, true)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        a.begin_execution(&lease, initial.clone(), false)
            .await
            .unwrap(),
        root
    );
    assert_eq!(b.session_budget_root(&lease, &root).await.unwrap(), root);
    let request_for = |run: &str, id: &str| ApprovalRequest {
        run_id: run.into(),
        thread_id: thread.clone(),
        step: 1,
        call: nofy_agent_runtime::ToolCall {
            id: id.into(),
            name: "test".into(),
            arguments: json!({}),
        },
        policy_id: Some("a".repeat(64)),
    };
    let rule = RuleApprovalEvidence {
        policy_id: "a".repeat(64),
        rule_key: "b".repeat(64),
        summary: json!({"class":"test"}),
    };
    let approval = request_for(&root, "first");
    let (_, offer) = a
        .request_approval(&lease, approval.clone(), Some(rule.clone()))
        .await
        .unwrap();
    assert!(
        offer["scopes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "session")
    );
    b.decide_approval(&approval, true, ApprovalScope::Session, Some(&root))
        .await
        .unwrap();
    let mut state = RunState {
        execution_run_id: Some(root.clone()),
        ..Default::default()
    };
    state.input_progress.initial = Some(claim.saved.proof().unwrap());
    state.messages.push(nofy_agent_runtime::Message::User {
        content: "seed history".into(),
    });
    let cp = Checkpoint {
        version: 1,
        revision: 1,
        composition: initial.composition.clone(),
        state: state.clone(),
    };
    let fenced = a.fenced_state(&lease).unwrap();
    fenced.save(&key, None, cp).await.unwrap();
    b.acknowledge_initial_job_input(&lease, &claim.saved)
        .await
        .unwrap();
    a.finish_execution(
        &lease,
        ExecutionRecord {
            status: "completed".into(),
            outcome: Some(RunOutcome::Completed {
                state,
                output: "completed".into(),
            }),
            ..initial
        },
    )
    .await
    .unwrap();
    let next_record = record(&next);
    assert!(
        a.begin_execution(&lease, next_record.clone(), false)
            .await
            .is_err(),
        "unreviewed turn cannot begin"
    );
    assert!(b.execution_record(&second).await.unwrap().is_none());
    let allow = policy::Proposal::allow(&second_intent.input);
    b.persist_session_admission_proposal(second_intent, allow)
        .await
        .unwrap();
    assert!(
        a.finalize_session_admission(&second)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        b.begin_execution(&lease, next_record, false).await.unwrap(),
        root
    );
    assert_eq!(a.session_budget_root(&lease, &second).await.unwrap(), root);
    assert_eq!(
        a.request_approval(&lease, request_for(&second, "remembered"), Some(rule))
            .await
            .unwrap()
            .0,
        Some(true)
    );
    assert!(a.session_budget_root(&foreign, &second).await.is_err());
    assert_eq!(
        a.session_state(&session)
            .await
            .unwrap()
            .unwrap()
            .active_run_id
            .as_deref(),
        Some(second.as_str())
    );

    // Settle turn 2, then accept an explicitly prepared new release while
    // preserving the original ledger root and advancing checkpoint identity.
    let second_claim = a
        .claim_queued_job(&lease, &second, &next.digest, true)
        .await
        .unwrap()
        .unwrap();
    let second_record = record(&next);
    let mut state = RunState {
        execution_run_id: Some(second.clone()),
        ..Default::default()
    };
    state.input_progress.initial = Some(second_claim.saved.proof().unwrap());
    fenced
        .save(
            &key,
            Some(1),
            Checkpoint {
                version: 1,
                revision: 2,
                composition: second_record.composition.clone(),
                state: state.clone(),
            },
        )
        .await
        .unwrap();
    a.acknowledge_initial_job_input(&lease, &second_claim.saved)
        .await
        .unwrap();
    b.finish_execution(
        &lease,
        ExecutionRecord {
            status: "completed".into(),
            outcome: Some(RunOutcome::Completed {
                state,
                output: "completed".into(),
            }),
            ..second_record
        },
    )
    .await
    .unwrap();
    let upgraded = compiled_fixture_steps(16);
    let frozen = policy::Frozen::from_snapshot(
        policy::agent_snapshot(&upgraded.snapshot).unwrap(),
        &"b".repeat(64),
    )
    .unwrap()
    .unwrap();
    let reconfigure = SessionCommand {
        session_id: session.clone(),
        command_id: format!("{base}-policy"),
        expected_session_revision: "1".into(),
        change: SessionChange::Reconfigure {
            source_run_id: second.clone(),
            expected_source_revision: "0".into(),
            policy: PolicySelection {
                release: frozen.identity.release.clone(),
                module: frozen.identity.module.clone(),
            },
        },
    };
    let changed = a
        .apply_session_change(reconfigure.clone(), Some(frozen.clone()))
        .await
        .unwrap();
    assert_eq!(changed.session_revision.as_deref(), Some("2"));
    assert_eq!(changed.policy_revision.as_deref(), Some("1"));
    assert_eq!(
        b.apply_session_change(reconfigure, Some(frozen.clone()))
            .await
            .unwrap()
            .policy_revision
            .as_deref(),
        Some("1")
    );
    let basis = a
        .session_turn_basis(&session, Some(&second), Some(2))
        .await
        .unwrap();
    assert_ne!(
        compiled.composition_identity(),
        upgraded.composition_identity()
    );
    let upgraded_root = format!("{base}-upgraded");
    let input = PendingInterjection {
        text: "upgraded".into(),
        attachments: vec![],
    };
    let new_submission =
        ProgramSubmission::for_program(&upgraded, &thread, &upgraded_root, Some(input.clone()))
            .unwrap();
    let new_request = ManagedRunRequest {
        run_id: upgraded_root.clone(),
        thread_id: thread.clone(),
        input: Some(input.clone()),
        release: "b".repeat(64),
        ..basis.origin
    };
    let turn = PreparedSessionTurn {
        session_id: session.clone(),
        request: SessionTurnRequest {
            command_id: format!("{base}-adopt"),
            source_run_id: Some(second.clone()),
            expected_source_revision: 0,
            turn: SessionTurnInput::New {
                run_id: upgraded_root.clone(),
                input,
            },
        },
        expected_session_revision: Some(2),
        explicit_target: true,
        submission: new_submission,
        managed_request: new_request,
    };
    let mut stale = turn.clone();
    stale.expected_session_revision = Some(0);
    assert!(a.commit_session_turn(&lease, stale).await.is_err());
    let (x, y) = tokio::join!(
        a.commit_session_turn(&lease, turn.clone()),
        b.commit_session_turn(&lease, turn)
    );
    assert_eq!(
        serde_json::to_value(x.unwrap()).unwrap(),
        serde_json::to_value(y.unwrap()).unwrap()
    );
    let i = b
        .prepare_session_admission(&upgraded_root)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(i.policy_revision, 1);
    assert_eq!(
        serde_json::to_value(&i.policy).unwrap(),
        serde_json::to_value(Some(frozen)).unwrap()
    );
    let allow = policy::Proposal::allow(&i.input);
    a.persist_session_admission_proposal(i, allow)
        .await
        .unwrap();
    let job = a.execution_job(&upgraded_root).await.unwrap().unwrap();
    let upgraded_record = ExecutionRecord {
        snapshot: upgraded.snapshot.clone(),
        composition: upgraded.composition_identity().into(),
        ..record(&job)
    };
    assert_eq!(
        b.begin_execution(&lease, upgraded_record, false)
            .await
            .unwrap(),
        root
    );
    let cp = fenced.load(&key).await.unwrap().unwrap();
    assert_eq!(cp.revision, 3);
    assert_eq!(cp.composition, upgraded.composition_identity());
    assert_eq!(
        a.session_budget_root(&lease, &upgraded_root).await.unwrap(),
        root
    );
    assert_eq!(
        a.session_state(&session).await.unwrap().unwrap().release,
        "b".repeat(64)
    );

    // Fork an earlier closed turn while the source is running a later turn.
    // The original execution and ledger are not rewound.
    let branch_session = format!("{base}-branch");
    let branch_root = format!("{base}-branch-root");
    let branch_thread = format!("{base}-branch-thread");
    let branch_command = format!("{base}-fork");
    let mut intent = candidate(
        &branch_root,
        &branch_thread,
        &branch_session,
        &branch_command,
        now,
    );
    let source = ForkSource {
        source_session_id: session.clone(),
        expected_source_session_revision: "2".into(),
        source_run_id: root.clone(),
        expected_source_revision: 0,
        through_message: Some(1),
    };
    let p = intent.prepared.as_mut().unwrap();
    let seed = a
        .prepare_session_branch(
            source.clone(),
            &p.submission,
            compiled.composition_identity().into(),
            &p.request,
        )
        .await
        .unwrap();
    assert_eq!(seed.messages.len(), 1);
    intent.request = json!({"start":intent.request,"source":source});
    intent.receipt.operation = "session.rewind".into();
    intent.receipt.request_digest = content_digest(&("session.rewind", &intent.request)).unwrap();
    let branch_digest = intent.receipt.request_digest.clone();
    p.input.request.request_digest = branch_digest.clone();
    p.policy = seed.policy.clone();
    p.branch = Some(seed);
    let branch_key = p.submission.thread_key();
    let proposal = policy::Proposal::allow(&p.input);
    a.prepare_session_start(intent).await.unwrap();
    b.save_session_start_proposal(&branch_command, &branch_digest, proposal)
        .await
        .unwrap();
    let branch_lease = b
        .acquire_lease(
            branch_key.clone(),
            "branch-worker".into(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    let applied = a
        .apply_session_start(&branch_lease, &branch_command, &branch_digest)
        .await
        .unwrap();
    assert_eq!(
        applied.session.as_ref().unwrap().budget_root_run_id,
        branch_root
    );
    let cp = b
        .fenced_state(&branch_lease)
        .unwrap()
        .load(&branch_key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cp.revision, 0);
    assert_eq!(cp.state.messages.len(), 1);
    let tree = a.session_tree(&branch_session).await.unwrap();
    assert_eq!(tree["root_session_id"], session);
    assert_eq!(tree["branches"].as_array().unwrap().len(), 1);
    // Turns is the admitted execution-member history, not every job ever
    // submitted. Both policy-rejected and evaluator-faulted jobs remained
    // unstarted. The original and upgraded admitted members are retained.
    let turns = b.session_turns(&session, 0, 20).await.unwrap();
    assert_eq!(
        turns.iter().map(|t| t.run_id.as_str()).collect::<Vec<_>>(),
        [root.as_str(), second.as_str(), upgraded_root.as_str()]
    );
    assert_eq!(turns[0].submission_digest, root_job.digest);
    assert_eq!(turns[1].submission_digest, next.digest);
    assert_eq!(turns[2].submission_digest, job.digest);
    let page = a
        .session_turns(&session, turns[0].sequence, 1)
        .await
        .unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].run_id, second);
    let page = a
        .session_turns(&session, turns[1].sequence, 1)
        .await
        .unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].run_id, upgraded_root);
    assert!(
        a.session_turns(&session, turns[2].sequence, 1)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        b.session_policy_admission(&session, &third)
            .await
            .unwrap()
            .unwrap(),
        denied_evidence,
    );
    assert_eq!(
        a.session_policy_admission(&session, &faulted)
            .await
            .unwrap()
            .unwrap(),
        evidence,
    );
    assert!(b.execution_record(&third).await.unwrap().is_none());
    assert!(a.execution_record(&faulted).await.unwrap().is_none());
    let branch_turns = b.session_turns(&branch_session, 0, 20).await.unwrap();
    assert_eq!(
        branch_turns
            .iter()
            .map(|t| t.run_id.as_str())
            .collect::<Vec<_>>(),
        [branch_root.as_str()]
    );
    assert_eq!(
        b.session_turn_receipt(&branch_session, &branch_root)
            .await
            .unwrap()
            .unwrap()
            .operation,
        "session.rewind"
    );
    assert_eq!(
        a.session_budget_root(&lease, &upgraded_root).await.unwrap(),
        root
    );
    b.release_lease(&branch_lease).await.unwrap();
    a.release_lease(&lease).await.unwrap();
    b.release_lease(&foreign).await.unwrap();

    // Independent existing-session enrollment and native at-most-once title claim.
    let title_session = format!("{base}-title");
    let title_root = format!("{base}-title-root");
    let title_thread = format!("{base}-title-thread");
    let fixture = candidate(
        &title_root,
        &title_thread,
        &title_session,
        &format!("{base}-title-unused"),
        now,
    );
    let p = fixture.prepared.unwrap();
    let key = p.submission.thread_key();
    let job = a
        .enqueue_managed_job(p.request.clone(), p.submission.clone())
        .await
        .unwrap();
    let submission = a.execution_job(&title_root).await.unwrap().unwrap();
    assert_eq!(job.run.sequence, submission.sequence);
    let lease = a
        .acquire_lease(key.clone(), "title-worker".into(), Duration::from_secs(60))
        .await
        .unwrap();
    let request = SessionRequest {
        id: title_session.clone(),
        root_run_id: title_root.clone(),
    };
    let input = session_policy_input(
        Phase::Create,
        None,
        None,
        Some(title_session.clone()),
        content_digest(&request).unwrap(),
        Default::default(),
        now,
    );
    let proposal = policy::Proposal::allow(&input);
    a.enroll_existing_session(
        &lease,
        PreparedSessionEnrollment {
            request,
            job_digest: submission.digest.clone(),
            frozen: p.policy,
            input,
            proposal,
            observed_ms: now,
        },
    )
    .await
    .unwrap();
    let state = a.session_state(&title_session).await.unwrap().unwrap();
    assert!(state.display_name.is_none());
    let projected = b.project_session_titles(vec![state]).await.unwrap();
    assert_eq!(
        projected.first().unwrap().display_name.as_deref(),
        Some("session")
    );
    assert!(a.claim_title().await.unwrap().1);
    let run_record = ExecutionRecord {
        thread_id: title_thread.clone(),
        ..record(&submission)
    };
    a.begin_execution(&lease, run_record, false).await.unwrap();
    let scope = nofy_agent_runtime::events::EventScope {
        root_run_id: title_root.clone(),
        run_id: title_root.clone(),
        thread_id: title_thread,
        parent_run_id: None,
        node_id: None,
        agent: compiled.snapshot.name().into(),
    };
    b.append_event_batch(
        &lease,
        &title_root,
        vec![(
            scope,
            nofy_agent_runtime::events::RunEvent::ModelCompleted {
                output: "done".into(),
            },
            now,
        )],
    )
    .await
    .unwrap();
    let (x, y) = tokio::join!(a.claim_title(), b.claim_title());
    let x = x.unwrap().0;
    let y = y.unwrap().0;
    assert_ne!(x.is_some(), y.is_some());
    assert_eq!(
        x.or(y).unwrap(),
        (title_session.clone(), title_root.clone())
    );
    assert!(a.session_title_is_current(&title_session).await.unwrap());
    b.finish_title(
        title_session.clone(),
        title_root.clone(),
        "New title".into(),
    )
    .await
    .unwrap();
    let state = a.session_state(&title_session).await.unwrap().unwrap();
    let projected = b.project_session_titles(vec![state]).await.unwrap();
    assert_eq!(
        projected.first().unwrap().display_name.as_deref(),
        Some("New title")
    );
    assert!(a.claim_title().await.unwrap().0.is_none());
    assert!(!b.session_states("", 256, true).await.unwrap().is_empty());
    assert!(b.session_policy_view(&session).await.unwrap().is_some());
    assert_eq!(
        b.session_policy_admission(&session, &second)
            .await
            .unwrap()
            .unwrap()["phase"],
        "allowed"
    );

    // The native session and background admission share the ownership
    // authority; each work run receives its own root and lease.
    let make_work = |session: &str, origin: &str, command: &str, proof: Lease| {
        let d = content_digest(&("nofy.background/v1", session, command)).unwrap();
        let run = format!("work-run:{d}");
        let input = Some(PendingInterjection {
            text: "background".into(),
            attachments: vec![],
        });
        let request = ManagedRunRequest {
            run_id: run.clone(),
            thread_id: run.clone(),
            system: "system".into(),
            release: "a".repeat(64),
            program: "chat".into(),
            input: input.clone(),
            parameters: None,
            approval_mode: None,
        };
        let submission = ProgramSubmission::for_program(&compiled, &run, &run, input).unwrap();
        let owned = OwnedWorkAdmission {
            work_id: format!("work:{d}"),
            session_id: session.into(),
            origin: origin.into(),
            command_id: command.into(),
            kind: "agent".into(),
            caller: Some(WorkCallerProof {
                root_run_id: origin.into(),
                lease: proof,
            }),
        };
        (request, submission, owned)
    };
    let items = (0..5)
        .map(|n| {
            make_work(
                &title_session,
                &title_root,
                &format!("{base}-work-{n}"),
                lease.clone(),
            )
        })
        .collect::<Vec<_>>();
    let results = futures::future::join_all(items.iter().enumerate().map(|(n, (r, s, o))| {
        let db = if n % 2 == 0 { &a } else { &b };
        db.enqueue_owned_managed_job(r.clone(), s.clone(), Some(o.clone()))
    }))
    .await;
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 5);
    let admitted = items
        .iter()
        .zip(results.iter())
        .filter_map(|(item, re)| re.as_ref().ok().map(|v| (item, v)))
        .collect::<Vec<_>>();
    let (first, receipt) = admitted.first().unwrap();
    let (request, submission, owned) = first;
    assert_eq!(receipt.parent_work_id.as_deref(), Some(title_root.as_str()));
    assert_eq!(
        b.work_session(&request.run_id).await.unwrap().as_deref(),
        Some(title_session.as_str())
    );
    assert_eq!(
        b.work_root_run(&owned.work_id).await.unwrap(),
        request.run_id
    );
    assert!(
        a.work_scope_allows(&title_root, &request.run_id)
            .await
            .unwrap()
    );
    assert!(
        a.work_can_control(&title_root, &request.run_id)
            .await
            .unwrap()
    );
    assert!(
        !a.work_can_control(&request.run_id, &title_root)
            .await
            .unwrap()
    );
    let replay = b
        .enqueue_owned_managed_job(request.clone(), submission.clone(), Some(owned.clone()))
        .await
        .unwrap();
    assert_eq!(receipt.run.sequence, replay.run.sequence);
    for (request, _, _) in &items {
        assert_eq!(
            a.execution_job(&request.run_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            JobStatus::Queued
        );
    }
    let sibling = admitted.get(1).unwrap().0;
    assert!(
        !a.work_can_control(&request.run_id, &sibling.0.run_id)
            .await
            .unwrap()
    );
    let cancelled = admitted.last().unwrap().0;
    a.cancel_queued_job(&cancelled.0.run_id).await.unwrap();
    let work_lease = b
        .acquire_lease(
            submission.thread_key(),
            "background-worker".into(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    let job = a.execution_job(&request.run_id).await.unwrap().unwrap();
    assert_eq!(
        job.submission.resource_root_run_id(),
        Some(title_root.as_str())
    );
    assert_eq!(job.submission.resource_depth(), 1);
    let run_record = ExecutionRecord {
        thread_id: request.thread_id.clone(),
        ..record(&job)
    };
    assert_eq!(
        b.begin_execution(&work_lease, run_record, false)
            .await
            .unwrap(),
        title_root
    );
    assert_eq!(
        a.session_budget_root(&work_lease, &request.run_id)
            .await
            .unwrap(),
        title_root
    );
    let (child, child_submission, child_owner) = make_work(
        &title_session,
        &request.run_id,
        &format!("{base}-child"),
        work_lease.clone(),
    );
    let child_receipt = a
        .enqueue_owned_managed_job(child.clone(), child_submission, Some(child_owner))
        .await
        .unwrap();
    assert_eq!(
        child_receipt.parent_work_id.as_deref(),
        Some(owned.work_id.as_str())
    );
    let child_job = a.execution_job(&child.run_id).await.unwrap().unwrap();
    assert_eq!(
        child_job.submission.resource_root_run_id(),
        Some(title_root.as_str())
    );
    assert_eq!(child_job.submission.resource_depth(), 2);
    assert!(
        b.work_can_control(&request.run_id, &child.run_id)
            .await
            .unwrap()
    );
    assert!(
        !b.work_can_control(&child.run_id, &request.run_id)
            .await
            .unwrap()
    );
    assert!(
        a.work_scope_allows(&child.run_id, &title_root)
            .await
            .unwrap()
    );
    let (foreign_req, foreign_sub, foreign_owner) = make_work(
        &branch_session,
        &title_root,
        &format!("{base}-foreign-work"),
        lease.clone(),
    );
    assert!(
        a.enqueue_owned_managed_job(foreign_req.clone(), foreign_sub, Some(foreign_owner))
            .await
            .is_err()
    );
    assert!(
        b.execution_job(&foreign_req.run_id)
            .await
            .unwrap()
            .is_none()
    );

    // Native projection, exact CAS and atomic work control receipts.
    let page = b.session_work_list(&title_session, None, 64).await.unwrap();
    assert!(page.items.iter().any(|x| x.work_id == owned.work_id));
    assert!(page.items.iter().any(|x| x.run_id == child.run_id));
    let all_changes = a
        .wait_work(true, &title_session, None, vec![], 64, Duration::ZERO)
        .await
        .unwrap();
    assert!(
        all_changes
            .changes
            .iter()
            .any(|x| x.kind == "run" && x.work_id == owned.work_id)
    );
    assert!(
        all_changes
            .changes
            .iter()
            .any(|x| x.native_status.as_deref() == Some("cancelled"))
    );
    let sibling_run = &sibling.0.run_id;
    let sibling_page = b.work_list(sibling_run, None, 64).await.unwrap().unwrap();
    assert_eq!(sibling_page.root.native_status, "queued");
    let mut cancel = WorkCommand {
        work_id: sibling.2.work_id.clone(),
        command_id: format!("{base}-cancel-sibling"),
        expected_revision: "stale".into(),
        action: WorkAction::Cancel,
    };
    let caller = WorkCallerProof {
        root_run_id: title_root.clone(),
        lease: lease.clone(),
    };
    assert!(
        a.apply_work_control(
            "test-scope",
            sibling_run,
            cancel.clone(),
            Some(caller.clone())
        )
        .await
        .is_err()
    );
    assert!(
        b.wait_work(
            false,
            sibling_run,
            Some(sibling_page.watermark.clone()),
            vec![],
            8,
            Duration::ZERO
        )
        .await
        .unwrap()
        .changes
        .is_empty()
    );
    cancel.expected_revision = sibling_page.root.revision;
    let (x, y) = tokio::join!(
        a.apply_work_control(
            "test-scope",
            sibling_run,
            cancel.clone(),
            Some(caller.clone())
        ),
        b.apply_work_control(
            "test-scope",
            sibling_run,
            cancel.clone(),
            Some(caller.clone())
        )
    );
    let receipt = x.unwrap();
    assert_eq!(receipt, y.unwrap());
    assert_eq!(receipt["phase"], "settled");
    let change = b
        .wait_work(
            false,
            sibling_run,
            Some(sibling_page.watermark),
            vec![sibling.2.work_id.clone()],
            8,
            Duration::ZERO,
        )
        .await
        .unwrap();
    assert_eq!(change.changes.len(), 1);
    assert_eq!(
        change.changes.first().unwrap().native_status.as_deref(),
        Some("cancelled")
    );
    assert!(
        a.wait_work(
            false,
            sibling_run,
            Some(change.watermark.clone()),
            vec![],
            8,
            Duration::ZERO
        )
        .await
        .unwrap()
        .changes
        .is_empty()
    );
    assert!(
        a.wait_work(
            false,
            &request.run_id,
            Some(change.watermark),
            vec![],
            8,
            Duration::ZERO
        )
        .await
        .is_err()
    );

    // A recorded child shares the root's tree but is not the background root.
    let attached = format!("{base}-attached");
    let attached_record = nofy_agent_runtime::history::ChildRunRecord {
        root_run_id: request.run_id.clone(),
        parent_run_id: request.run_id.clone(),
        run_id: attached.clone(),
        thread_id: format!("{base}-attached-thread"),
        agent_name: compiled.snapshot.name().into(),
        composition: compiled.composition_identity().into(),
        status: "running".into(),
        kind: Some("agent".into()),
        checkpoint_key: None,
        node_id: None,
        workflow_ref: None,
        error: None,
    };
    a.begin_attached_child(&work_lease, attached_record)
        .await
        .unwrap();
    let root_page = a
        .work_list(&request.run_id, None, 64)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(root_page.items.len(), 1);
    assert_eq!(
        root_page.items.first().unwrap().parent_work_id.as_deref(),
        Some(owned.work_id.as_str())
    );
    assert_eq!(
        b.locate_work(&attached).await.unwrap().as_deref(),
        Some(request.run_id.as_str())
    );
    let child_node = root_page.items.first().unwrap();
    let child_cancel = WorkCommand {
        work_id: attached.clone(),
        command_id: format!("{base}-cancel-attached"),
        expected_revision: child_node.revision.clone(),
        action: WorkAction::Cancel,
    };
    let embedded = WorkCallerProof {
        root_run_id: request.run_id.clone(),
        lease: work_lease.clone(),
    };
    let child_receipt = b
        .apply_work_control(
            "test-scope",
            &request.run_id,
            child_cancel.clone(),
            Some(embedded.clone()),
        )
        .await
        .unwrap();
    assert!(child_receipt["cancellation_cursor"].as_str().is_some());
    let child_change = a
        .wait_work(
            false,
            &request.run_id,
            Some(root_page.watermark.clone()),
            vec![attached.clone()],
            32,
            Duration::ZERO,
        )
        .await
        .unwrap();
    assert_eq!(child_change.changes.len(), 1);
    assert_eq!(
        child_change.changes.first().unwrap().kind,
        "cancel_requested"
    );
    assert!(
        b.work_inspect(&request.run_id, &attached)
            .await
            .unwrap()
            .unwrap()
            .cancellation_pending
    );
    assert_eq!(
        a.apply_work_control(
            "test-scope",
            &request.run_id,
            child_cancel,
            Some(embedded.clone())
        )
        .await
        .unwrap(),
        child_receipt
    );

    let node = a
        .work_inspect(&request.run_id, &owned.work_id)
        .await
        .unwrap()
        .unwrap();
    assert!(node.actions.contains(&"cancel"));
    let root_cancel = WorkCommand {
        work_id: owned.work_id.clone(),
        command_id: format!("{base}-cancel-work-root"),
        expected_revision: node.revision,
        action: WorkAction::Cancel,
    };
    assert!(
        b.apply_work_control(
            "test-scope",
            &request.run_id,
            root_cancel.clone(),
            Some(embedded)
        )
        .await
        .is_err()
    );
    // A real independent reader waits on the committed journal, not a process-local hint.
    let watermark = b
        .work_list(&request.run_id, None, 64)
        .await
        .unwrap()
        .unwrap()
        .watermark;
    let (changes, receipt) = tokio::join!(
        a.wait_work(
            false,
            &request.run_id,
            Some(watermark),
            vec![owned.work_id.clone()],
            8,
            Duration::from_secs(5)
        ),
        async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            b.apply_work_control("test-scope", &request.run_id, root_cancel, Some(caller))
                .await
        }
    );
    let changes = changes.unwrap();
    assert_eq!(changes.changes.len(), 1);
    assert_eq!(changes.changes.first().unwrap().kind, "cancel_requested");
    let receipt = receipt.unwrap();
    let through = receipt["cancellation_cursor"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let address = nofy_agent_runtime::mailbox::InputAddress {
        root_run_id: request.run_id.clone(),
        run_id: request.run_id.clone(),
        thread_id: request.thread_id.clone(),
        agent: compiled.snapshot.name().into(),
    };
    let state = a.fenced_state(&work_lease).unwrap();
    use nofy_agent_runtime::mailbox::InputInbox;
    state.acknowledge_cancel(&address, through).await.unwrap();
    let ack = b
        .wait_work(
            false,
            &request.run_id,
            Some(changes.watermark),
            vec![owned.work_id.clone()],
            8,
            Duration::ZERO,
        )
        .await
        .unwrap();
    assert_eq!(ack.changes.first().unwrap().kind, "cancel_acknowledged");
    assert!(
        !b.work_inspect(&request.run_id, &owned.work_id)
            .await
            .unwrap()
            .unwrap()
            .cancellation_pending
    );

    // Cross the native ownership retention cap with real rows. One cancelled
    // owner still has a live lease and must survive, as must active ancestry.
    let (protected, protected_sub, protected_owner) = make_work(
        &title_session,
        &title_root,
        &format!("{base}-retained-lease"),
        lease.clone(),
    );
    a.enqueue_owned_managed_job(
        protected.clone(),
        protected_sub.clone(),
        Some(protected_owner),
    )
    .await
    .unwrap();
    let protected_lease = b
        .acquire_lease(
            protected_sub.thread_key(),
            "retention-proof".into(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    a.cancel_queued_job(&protected.run_id).await.unwrap();
    let mut settled = vec![];
    for n in 0..65 {
        let (r, s, o) = make_work(
            &title_session,
            &title_root,
            &format!("{base}-retention-{n}"),
            lease.clone(),
        );
        a.enqueue_owned_managed_job(r.clone(), s, Some(o))
            .await
            .unwrap();
        b.cancel_queued_job(&r.run_id).await.unwrap();
        settled.push(r.run_id);
    }
    assert!(
        b.work_session(&protected.run_id).await.unwrap().is_some(),
        "live lease must survive ownership pruning"
    );
    assert!(
        b.work_session(&request.run_id).await.unwrap().is_some(),
        "active ancestor must survive pruning"
    );
    assert!(
        b.work_session(&child.run_id).await.unwrap().is_some(),
        "active descendant must survive pruning"
    );
    let mut retired = 0;
    for run in settled {
        if b.work_session(&run).await.unwrap().is_none() {
            retired += 1;
            assert!(
                b.execution_job(&run).await.unwrap().is_some(),
                "retirement cannot erase job evidence"
            );
        }
    }
    assert!(retired > 0);
    b.release_lease(&protected_lease).await.unwrap();
    b.release_lease(&work_lease).await.unwrap();
    a.release_lease(&lease).await.unwrap();
}

#[tokio::test]
#[ignore = "requires a disposable native PostgreSQL server"]
async fn native_postgres_session_contract() {
    native_session_contract(&std::env::var("NOFY_TEST_RUNTIME_POSTGRES_URL").unwrap()).await
}
#[tokio::test]
#[ignore = "requires a disposable native MySQL server"]
async fn native_mysql_session_contract() {
    native_session_contract(&std::env::var("NOFY_TEST_RUNTIME_MYSQL_URL").unwrap()).await
}
