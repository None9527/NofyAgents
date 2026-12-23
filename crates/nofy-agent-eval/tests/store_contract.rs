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
