//! Reusable domain-level persistence contract. It drives only the public
//! facade, so server-backed adapters can run the same acceptance cases.
use nofy_agent_eval::{
    EvalDiagnosis, EvalError, EvalRunRequest, EvalStage, EvalStore, EvalSubject,
    GatePromoteRequest, PromotionGateState, SqliteEvalBackend,
};
use serde_json::json;
use std::sync::Arc;

fn request(id: &str) -> EvalRunRequest {
    serde_json::from_value(json!({
        "eval_id": id,
        "system": "contract-system",
        "program": "main",
        "candidate_release": "a".repeat(64),
        "cases": [{"id":"one", "input":"hello"}]
    }))
    .unwrap()
}

fn pending(id: &str, req: &EvalRunRequest) -> EvalDiagnosis {
    EvalDiagnosis::pending(
        id.into(),
        EvalStage::Queued,
        EvalSubject {
            system: req.system.clone(),
            program: req.program.clone(),
            candidate_release: req.candidate_release.clone(),
            baseline_release: None,
            changed_modules: vec![],
        },
        req.cases.len(),
    )
}

async fn exercise(a: &EvalStore, b: &EvalStore) {
    // Independent connections must persist one idempotent admission, not one
    // per facade or one per process-local lock.
    let req = request("standalone");
    let diag = pending("standalone", &req);
    let (left, right) = tokio::join!(
        a.insert_eval_run(
            "standalone".into(),
            "same".into(),
            None,
            req.clone(),
            diag.clone()
        ),
        b.insert_eval_run(
            "standalone".into(),
            "same".into(),
            None,
            req.clone(),
            diag.clone()
        ),
    );
    assert_ne!(left.unwrap().1, right.unwrap().1);
    assert!(matches!(
        b.insert_eval_run("standalone".into(), "different".into(), None, req, diag)
            .await,
        Err(EvalError::Conflict(_))
    ));

    for id in ["Case", "case", "case ", "任务"] {
        let req = request(id);
        let (_, created) = a
            .insert_eval_run(
                id.into(),
                format!("digest-{id}"),
                None,
                req.clone(),
                pending(id, &req),
            )
            .await
            .unwrap();
        assert!(created);
        assert_eq!(b.get_eval_run(id).await.unwrap().unwrap().eval_id, id);
    }
    for id in ["Case", "case", "case ", "任务"] {
        a.update_eval_stage(id, "passed", EvalStage::Completed, None, None)
            .await
            .unwrap();
    }
    let case = request("standalone").cases.remove(0);
    let mut result = nofy_agent_eval::trace::score_case_execution(
        &case,
        "contract-run".into(),
        nofy_agent_eval::trace::ExtractedTrace::default(),
        None,
        false,
    );
    result.output_excerpt = "Unicode 任务".into();
    a.save_case_result("standalone", "candidate", None, &result)
        .await
        .unwrap();
    let loaded = b
        .load_case_results("standalone", "candidate")
        .await
        .unwrap();
    assert_eq!(loaded.get(&result.case_id), Some(&result));
    a.put_baseline_cache(
        "cache-key".into(),
        "a".repeat(64),
        "main".into(),
        "suite".into(),
        "fixture".into(),
        "model".into(),
        &loaded,
    )
    .await
    .unwrap();
    assert_eq!(
        b.get_baseline_cache("cache-key").await.unwrap(),
        Some(loaded.clone())
    );
    result.scoring_version = 0;
    a.save_case_result("standalone", "candidate", None, &result)
        .await
        .unwrap();
    assert!(
        b.load_case_results("standalone", "candidate")
            .await
            .unwrap()
            .is_empty()
    );
    // Independent result rows are immutable projections, even across
    // separate clients/connections and concurrent commit attempts.
    let mut independent = result.clone();
    independent.scoring_version = nofy_agent_eval::diagnosis::SCORING_VERSION;
    independent.case_evidence = Some(nofy_agent_eval::CaseEvidenceLocation {
        profile: "b".repeat(64),
        authority: "c".repeat(64),
        release: "a".repeat(64),
    });
    let class = Some(nofy_agent_eval::CaseClassification::Preserved);
    a.save_case_result("independent-projection", "candidate", class, &independent)
        .await
        .unwrap();
    b.save_case_result("independent-projection", "candidate", class, &independent)
        .await
        .unwrap();
    let mut changed = independent.clone();
    changed.output_excerpt.push_str(" changed");
    assert!(matches!(
        b.save_case_result("independent-projection", "candidate", class, &changed)
            .await,
        Err(EvalError::Conflict(_))
    ));
    assert!(matches!(
        b.save_case_result(
            "independent-projection",
            "candidate",
            Some(nofy_agent_eval::CaseClassification::Improved),
            &independent
        )
        .await,
        Err(EvalError::Conflict(_))
    ));
    let mut shared = independent.clone();
    shared.case_evidence = None;
    assert!(matches!(
        b.save_case_result("independent-projection", "candidate", class, &shared)
            .await,
        Err(EvalError::Conflict(_))
    ));
    assert_eq!(
        a.load_case_results("independent-projection", "candidate")
            .await
            .unwrap()
            .get(&independent.case_id),
        Some(&independent)
    );

    let (left, right) = tokio::join!(
        a.save_case_result("independent-race", "guard", None, &independent),
        b.save_case_result("independent-race", "guard", None, &changed),
    );
    assert_ne!(left.is_ok(), right.is_ok());
    let winner = if left.is_ok() { &independent } else { &changed };
    assert_eq!(
        a.load_case_results("independent-race", "guard")
            .await
            .unwrap()
            .get(&winner.case_id),
        Some(winner)
    );
    // A retained score remains a quality fact, while the authoritative Eval
    // status stops scheduling it. Exercise the same JSON contract across SQL
    // clients without requiring a generic transaction or backend-specific API.
    let policy = nofy_agent_eval::CaseContinuationPolicy::RequireObservedClosure;
    let mut strict = request("strict-boundary");
    strict.case_host = Some("b".repeat(64));
    strict.case_continuation = Some(policy);
    strict.use_baseline_cache = false;
    let mut blocked_diag = pending("strict-boundary", &strict);
    a.insert_eval_run(
        "strict-boundary".into(),
        "strict-content".into(),
        None,
        strict.clone(),
        blocked_diag.clone(),
    )
    .await
    .unwrap();
    a.save_case_result("strict-boundary", "candidate", class, &independent)
        .await
        .unwrap();
    let block =
        nofy_agent_eval::CaseContinuationBlock::assess(Some(policy), "candidate", &independent)
            .unwrap();
    assert_eq!(
        block.reason,
        nofy_agent_eval::CaseBoundaryReason::MissingOrUnboundObservation
    );
    blocked_diag.verdict = nofy_agent_eval::EvalVerdict::Error;
    blocked_diag.stage = EvalStage::Completed;
    blocked_diag.primary_failure_class =
        Some(nofy_agent_eval::FailureClass::CaseContinuationBlocked);
    blocked_diag.case_continuation_block = Some(block);
    b.complete_eval_run(
        "strict-boundary",
        &blocked_diag,
        Some("case_continuation_blocked".into()),
    )
    .await
    .unwrap();
    let terminal = a.get_eval_run("strict-boundary").await.unwrap().unwrap();
    assert_eq!(terminal.request, strict);
    assert_eq!(terminal.verdict.as_deref(), Some("error"));
    assert_eq!(terminal.diagnosis.as_ref(), Some(&blocked_diag));
    assert_eq!(
        b.load_case_results("strict-boundary", "candidate")
            .await
            .unwrap()
            .get(&independent.case_id),
        Some(&independent)
    );
    assert!(
        !a.list_pending_evals()
            .await
            .unwrap()
            .iter()
            .any(|row| row.eval_id == "strict-boundary")
    );
    let inline = request("inline");
    let gate: GatePromoteRequest = serde_json::from_value(json!({
        "gate_id":"gate", "system":"contract-system",
        "candidate_release":"a".repeat(64),
        "eval":inline.clone()
    }))
    .unwrap();
    // An overflowing revision is rejected after the would-be inline insert;
    // the enclosing transaction must leave neither record behind.
    assert!(
        a.insert_gate_with_inline_eval(
            "gate".into(),
            "gate-content".into(),
            None,
            Some(u64::MAX),
            "inline".into(),
            PromotionGateState::Candidate,
            gate.clone(),
            Some((
                "inline-content".into(),
                inline.clone(),
                pending("inline", &inline)
            ))
        )
        .await
        .is_err()
    );
    assert!(b.get_gate("gate").await.unwrap().is_none());
    assert!(b.get_eval_run("inline").await.unwrap().is_none());

    let (g, created) = a
        .insert_gate_with_inline_eval(
            "gate".into(),
            "gate-content".into(),
            None,
            Some(1),
            "inline".into(),
            PromotionGateState::Candidate,
            gate,
            Some((
                "inline-content".into(),
                inline.clone(),
                pending("inline", &inline),
            )),
        )
        .await
        .unwrap();
    assert!(created && g.owns_eval);
    assert!(b.get_eval_run("inline").await.unwrap().is_some());
    let queued = b.list_pending_evals().await.unwrap();
    assert_eq!(
        queued
            .iter()
            .map(|r| r.eval_id.as_str())
            .collect::<Vec<_>>(),
        ["standalone"]
    );

    a.update_gate_state("gate", PromotionGateState::GuardCheck, None)
        .await
        .unwrap();
    let (abort, accept) = tokio::join!(
        a.request_gate_abort("gate", Some("stop".into())),
        b.try_mark_gate_accepted("gate", None),
    );
    let accepted = accept.unwrap();
    let stored = b.get_gate("gate").await.unwrap().unwrap();
    if accepted {
        assert!(matches!(abort, Err(EvalError::Conflict(_))));
        assert_eq!(stored.state, PromotionGateState::Accepted);
        assert!(!stored.abort_requested);
    } else {
        assert!(abort.unwrap().0.abort_requested);
        assert!(stored.abort_requested);
        assert_eq!(stored.state, PromotionGateState::GuardCheck);
    }

    // Reach exactly one slot below the queue bound, then contend via two
    // independent connections: count/check/insert must be one authority.
    for i in 0..nofy_agent_eval::store::MAX_PENDING_EVALS - 3 {
        let id = format!("capacity-{i}");
        let req = request(&id);
        a.insert_eval_run(
            id.clone(),
            id.clone(),
            None,
            req.clone(),
            pending(&id, &req),
        )
        .await
        .unwrap();
    }
    let ra = request("capacity-left");
    let rb = request("capacity-right");
    let (left, right) = tokio::join!(
        a.insert_eval_run(
            "capacity-left".into(),
            "left".into(),
            None,
            ra.clone(),
            pending("capacity-left", &ra)
        ),
        b.insert_eval_run(
            "capacity-right".into(),
            "right".into(),
            None,
            rb.clone(),
            pending("capacity-right", &rb)
        ),
    );
    assert_ne!(left.is_ok(), right.is_ok());
    let failure = match (left, right) {
        (Err(error), Ok(_)) | (Ok(_), Err(error)) => error,
        other => panic!("expected exactly one admitted request: {other:?}"),
    };
    assert!(matches!(failure, EvalError::Unavailable(_)));
}

#[tokio::test]
async fn sqlite_default_and_injected_backend_share_the_same_contract() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let a = EvalStore::open(&root).unwrap();
    let path = a.db_path().unwrap().to_path_buf();
    let b =
        EvalStore::with_backend(&root, Arc::new(SqliteEvalBackend::open(&path).unwrap())).unwrap();
    assert_eq!(b.db_path(), Some(path.as_path()));
    assert_eq!(a.scratch_dir(), b.scratch_dir());
    let mut notifications = a.observe();
    exercise(&a, &b).await;
    assert!(notifications.has_changed().unwrap());
    notifications.borrow_and_update();
    drop(a);
    drop(b);
    let reopened = EvalStore::open(&root).unwrap();
    assert!(reopened.get_eval_run("standalone").await.unwrap().is_some());
    assert!(reopened.get_gate("gate").await.unwrap().is_some());
}

#[cfg(feature = "network-storage")]
async fn exercise_network(variable: &str, dialect: nofy_agent_eval::NetworkDialect) {
    use nofy_agent_eval::NetworkEvalBackend;
    let url = std::env::var(variable).expect("disposable Eval test database URL must be supplied");
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let a_backend = Arc::new(NetworkEvalBackend::connect(&url).await.unwrap());
    let b_backend = Arc::new(NetworkEvalBackend::connect(&url).await.unwrap());
    assert_eq!(a_backend.dialect(), dialect);
    let a = EvalStore::with_backend(&root, a_backend.clone()).unwrap();
    let b = EvalStore::with_backend(&root, b_backend.clone()).unwrap();
    assert!(a.db_path().is_none());
    assert_eq!(a.scratch_dir(), b.scratch_dir());
    exercise(&a, &b).await;
    drop(a);
    drop(b);
    a_backend.close().await;
    b_backend.close().await;
    let reopened = Arc::new(NetworkEvalBackend::connect(&url).await.unwrap());
    let store = EvalStore::with_backend(&root, reopened.clone()).unwrap();
    assert!(store.get_eval_run("standalone").await.unwrap().is_some());
    assert!(store.get_gate("gate").await.unwrap().is_some());
    assert!(matches!(
        EvalStore::open(&root),
        Err(EvalError::Conflict(_))
    ));
    assert!(!root.join("eval/eval.sqlite").exists());
    reopened.close().await;
}

#[cfg(feature = "network-storage")]
#[tokio::test]
#[ignore = "needs an explicitly provisioned empty PostgreSQL database"]
async fn postgres_contract() {
    exercise_network(
        "NOFY_TEST_EVAL_POSTGRES_URL",
        nofy_agent_eval::NetworkDialect::Postgres,
    )
    .await;
}

#[cfg(feature = "network-storage")]
#[tokio::test]
#[ignore = "needs an explicitly provisioned empty MySQL 8.4 database"]
async fn mysql_contract() {
    exercise_network(
        "NOFY_TEST_EVAL_MYSQL_URL",
        nofy_agent_eval::NetworkDialect::MySql,
    )
    .await;
}
