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
