use nofy_agent_runtime::governance::*;
use serde_json::json;

pub async fn atomic_group_contract(store: &dyn BudgetStore, root: &str) {
    let scope = |id: &str| BudgetScope {
        root_run_id: root.into(),
        identity: id.into(),
    };
    let a = BudgetSpec {
        scope: scope("a"),
        limits: BudgetLimits {
            max_model_calls: Some(4),
            ..Default::default()
        },
    };
    let b = BudgetSpec {
        scope: scope("b"),
        limits: BudgetLimits {
            max_model_calls: Some(0),
            ..Default::default()
        },
    };
    let c = BudgetSpec {
        scope: scope("c"),
        limits: BudgetLimits {
            max_model_calls: Some(4),
            ..Default::default()
        },
    };
    let request = BudgetRequest {
        operation_id: "shared-op".into(),
        fingerprint: "shared-fingerprint".into(),
        reserve: BudgetCost {
            model_calls: 1,
            steps: 1,
            ..Default::default()
        },
        depth: 0,
        activity: BudgetActivity::Operation,
        unbounded_tokens: false,
    };
    store.enroll(&a).await.unwrap();
    store.enroll(&b).await.unwrap();
    store.enroll(&c).await.unwrap();
    let denied = store
        .admit_group(&[a.clone(), b.clone()], &request, false)
        .await
        .unwrap();
    assert!(
        matches!(denied,BudgetGroupDecision::Denied{scope,phase:BudgetDenialPhase::Reserve,..} if scope==b.scope)
    );
    let before = store.inspect(&a.scope).await.unwrap().unwrap();
    assert_eq!(before.operation_count, 0);
    assert_eq!(before.reserved, BudgetCost::default());
    assert!(store.events(&a.scope, 0, 32).await.unwrap().is_empty());
    let floors = [a.clone(), c.clone()];
    // Exactly one concurrent worker receives the group dispatch; both floors
    // carry the original operation and not a partial claim.
    let (x, y) = tokio::join!(
        store.admit_group(&floors, &request, false),
        store.admit_group(&floors, &request, false)
    );
    let (x, y) = (x.unwrap(), y.unwrap());
    let held = match (x, y) {
        (BudgetGroupDecision::Ready(held), BudgetGroupDecision::Uncertain { .. })
        | (BudgetGroupDecision::Uncertain { .. }, BudgetGroupDecision::Ready(held)) => held,
        other => panic!("one worker should own the group: {other:?}"),
    };
    assert_eq!(held.len(), 2);
    for s in &floors {
        let v = store.inspect(&s.scope).await.unwrap().unwrap();
        assert_eq!(v.operation_count, 1);
        assert_eq!(v.reserved.model_calls, 1);
    }
    let receipt = BudgetReceipt {
        used: request.reserve,
        value: json!({"result":"original"}),
    };
    // Simulate an old implementation which settled the later floor before
    // crashing. An inconsistent grouped settlement must roll back all writes.
    store.settle(&held[1], receipt.clone()).await.unwrap();
    let mut changed = receipt.clone();
    changed.value = json!({"result":"different"});
    assert!(store.settle_group(&held, changed).await.is_err());
    let before = store.inspect(&a.scope).await.unwrap().unwrap();
    assert_eq!(before.used.model_calls, 0);
    assert_eq!(before.reserved.model_calls, 1);
    assert!(
        matches!(store.admit_group(&floors,&request,false).await.unwrap(),BudgetGroupDecision::Replay(actual) if actual==receipt)
    );
    for s in &floors {
        let after = store.inspect(&s.scope).await.unwrap().unwrap();
        assert_eq!(after.used.model_calls, 1);
        assert_eq!(after.reserved, BudgetCost::default());
        assert_eq!(after.active_operations, 0);
    }
    // An exact retry does not dispatch or charge again.
    assert!(
        matches!(store.admit_group(&floors,&request,false).await.unwrap(),BudgetGroupDecision::Replay(actual) if actual==receipt)
    );
    let next = BudgetRequest {
        operation_id: "next-op".into(),
        fingerprint: "next-fingerprint".into(),
        ..request
    };
    let BudgetGroupDecision::Ready(next_held) =
        store.admit_group(&floors, &next, false).await.unwrap()
    else {
        panic!("second physical operation")
    };
    let sums = store
        .settle_group(
            &next_held,
            BudgetReceipt {
                used: next.reserve,
                value: json!({"result":"second"}),
            },
        )
        .await
        .unwrap();
    assert_eq!(sums.len(), 2);
    assert!(
        sums.iter()
            .all(|s| s.used.model_calls == 2 && s.reserved == BudgetCost::default())
    );
}

/// Distinct workers share one explicit slot. Losing local liveness is not a
/// terminal provider receipt and must not admit a different operation.
pub async fn fenced_capacity_contract<A: nofy_agent_runtime::lease::LeaseAuthority>(
    a: &A,
    b: &A,
    prefix: &str,
) {
    use std::time::Duration;
    let lease_a = a
        .acquire_lease(
            format!("{prefix}-thread-a"),
            "owner-a".into(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    let lease_b = b
        .acquire_lease(
            format!("{prefix}-thread-b"),
            "owner-b".into(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    let state_a = a.fenced_state(&lease_a).unwrap();
    let state_b = b.fenced_state(&lease_b).unwrap();
    assert!(state_a.tracks_capacity_liveness() && state_b.tracks_capacity_liveness());
    let spec = BudgetSpec {
        scope: BudgetScope {
            root_run_id: format!("{prefix}-shared"),
            identity: "slot".into(),
        },
        limits: BudgetLimits {
            max_concurrent_operations: Some(1),
            ..Default::default()
        },
    };
    let req = |id: &str| BudgetRequest {
        operation_id: id.into(),
        fingerprint: format!("fp:{id}"),
        reserve: BudgetCost {
            model_calls: 1,
            ..Default::default()
        },
        depth: 0,
        activity: BudgetActivity::Operation,
        unbounded_tokens: false,
    };
    let first = req("first");
    let second = req("second");
    let BudgetGroupDecision::Ready(old) = state_a
        .admit_group(std::slice::from_ref(&spec), &first, false)
        .await
        .unwrap()
    else {
        panic!("first dispatch")
    };
    assert!(state_b.has_live_capacity(&spec.scope).await.unwrap());
    assert!(state_a.refresh_capacity_liveness(&old).await.unwrap());
    assert!(
        matches!(state_b.admit_group(std::slice::from_ref(&spec),&second,false).await.unwrap(),BudgetGroupDecision::Denied{denial,..} if denial.reason=="capacity_contended")
    );
    // Host loss: no local proof remains, and the original provider effect
    // has not been observed as terminal. A different request is still denied.
    a.release_lease(&lease_a).await.unwrap();
    assert!(!state_b.has_live_capacity(&spec.scope).await.unwrap());
    assert!(state_a.refresh_capacity_liveness(&old).await.is_err());
    assert!(
        matches!(state_b.admit_group(std::slice::from_ref(&spec),&second,false).await.unwrap(),BudgetGroupDecision::Denied{denial,..} if denial.reason=="capacity_contended")
    );
    let before = state_b.inspect(&spec.scope).await.unwrap().unwrap();
    assert_eq!(
        (
            before.used.model_calls,
            before.reserved.model_calls,
            before.active_operations
        ),
        (0, 1, 1)
    );
    // A trusted terminal receipt for the exact original claim may reconcile
    // without claiming a fresh dispatch. No inference from expired lease.
    assert!(matches!(
        state_b
            .admit_group(std::slice::from_ref(&spec), &first, false)
            .await
            .unwrap(),
        BudgetGroupDecision::Uncertain { .. }
    ));
    let BudgetGroupDecision::Ready(reconciled) = state_b
        .admit_group(std::slice::from_ref(&spec), &first, true)
        .await
        .unwrap()
    else {
        panic!("trusted original evidence")
    };
    assert!(
        !state_b
            .refresh_capacity_liveness(&reconciled)
            .await
            .unwrap(),
        "new fence cannot revive old claim"
    );
    let receipt = BudgetReceipt {
        used: first.reserve,
        value: json!({"observed":"terminal"}),
    };
    state_b
        .settle_group(&reconciled, receipt.clone())
        .await
        .unwrap();
    let BudgetGroupDecision::Ready(new) = state_b
        .admit_group(std::slice::from_ref(&spec), &second, false)
        .await
        .unwrap()
    else {
        panic!("second now allowed")
    };
    assert!(state_b.has_live_capacity(&spec.scope).await.unwrap());
    // Duplicate terminal A evidence must never touch B's current permit.
    state_b.settle_group(&reconciled, receipt).await.unwrap();
    let observed = state_b.inspect(&spec.scope).await.unwrap().unwrap();
    assert_eq!(
        (
            observed.used.model_calls,
            observed.reserved.model_calls,
            observed.active_operations
        ),
        (1, 1, 1)
    );
    assert_eq!(
        observed.tracked_claims.into_iter().collect::<Vec<_>>(),
        vec!["second"]
    );
    state_b
        .settle_group(
            &new,
            BudgetReceipt {
                used: second.reserve,
                value: json!({"observed":"second terminal"}),
            },
        )
        .await
        .unwrap();
    let end = state_b.inspect(&spec.scope).await.unwrap().unwrap();
    assert_eq!(end.used.model_calls, 2);
    assert_eq!(end.active_operations, 0);
    assert!(end.tracked_claims.is_empty());
    assert!(!state_b.has_live_capacity(&spec.scope).await.unwrap());
    b.release_lease(&lease_b).await.unwrap();
}

/// Historical model bound corrections may not redispatch an accepted attempt
/// or apply its earlier, smaller bound to a genuinely fresh operation.
pub async fn historical_model_bounds_contract(store: &dyn BudgetStore, prefix: &str) {
    let spec = BudgetSpec {
        scope: BudgetScope {
            root_run_id: format!("{prefix}-old-bound"),
            identity: "meter".into(),
        },
        limits: BudgetLimits {
            max_total_tokens: Some(100),
            ..Default::default()
        },
    };
    let old = BudgetRequest {
        operation_id: "old-attempt".into(),
        fingerprint: "a".repeat(64),
        reserve: BudgetCost {
            model_calls: 1,
            input_tokens: 10,
            output_tokens: 5,
            ..Default::default()
        },
        depth: 0,
        activity: BudgetActivity::Operation,
        unbounded_tokens: false,
    };
    let BudgetGroupDecision::Ready(original) = store
        .admit_group(std::slice::from_ref(&spec), &old, false)
        .await
        .unwrap()
    else {
        panic!("original")
    };
    let mut corrected = old.clone();
    corrected.reserve.input_tokens = 0;
    corrected.reserve.output_tokens = 0;
    corrected.unbounded_tokens = true;
    assert!(
        matches!(store.admit_group(std::slice::from_ref(&spec),&corrected,false).await.unwrap(),BudgetGroupDecision::Uncertain{original_request:Some(r),..} if r==old)
    );
    let BudgetGroupDecision::Ready(reconciled) = store
        .admit_group(std::slice::from_ref(&spec), &corrected, true)
        .await
        .unwrap()
    else {
        panic!("exact evidence")
    };
    assert_eq!(reconciled[0].request(), &old);
    let receipt = BudgetReceipt {
        used: BudgetCost {
            model_calls: 1,
            input_tokens: 3,
            output_tokens: 2,
            ..Default::default()
        },
        value: json!({"observed":true}),
    };
    store
        .settle_group(&reconciled, receipt.clone())
        .await
        .unwrap();
    assert!(
        matches!(store.admit_group(std::slice::from_ref(&spec),&corrected,false).await.unwrap(),BudgetGroupDecision::Replay(r) if r==receipt)
    );
    assert!(matches!(
        store.claim(&original[0]).await.unwrap(),
        BudgetClaim::Replay(_)
    ));
    let mut fresh = corrected.clone();
    fresh.operation_id = "fresh".into();
    assert!(
        store
            .admit_group(std::slice::from_ref(&spec), &fresh, false)
            .await
            .is_err()
    );
    let mut changed = corrected.clone();
    changed.fingerprint = "b".repeat(64);
    assert!(
        store
            .admit_group(std::slice::from_ref(&spec), &changed, false)
            .await
            .is_err()
    );
    let final_state = store.inspect(&spec.scope).await.unwrap().unwrap();
    assert_eq!(
        (
            final_state.operation_count,
            final_state.used.model_calls,
            final_state.used.input_tokens,
            final_state.used.output_tokens
        ),
        (1, 1, 3, 2)
    );
}
