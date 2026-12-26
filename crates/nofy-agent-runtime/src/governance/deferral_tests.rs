//! Storage-level contract for unresolved model accounting. The test proof
//! stands for an already durable, sealed physical intent, never a live provider.
use super::*;
use serde_json::json;

fn floors(root: &str) -> [BudgetSpec; 2] {
    ["a", "b"].map(|identity| BudgetSpec {
        scope: BudgetScope {
            root_run_id: root.into(),
            identity: identity.into(),
        },
        limits: BudgetLimits {
            max_model_calls: Some(2),
            max_total_tokens: Some(100),
            max_concurrent_operations: Some(1),
            ..Default::default()
        },
    })
}
fn request(id: &str) -> BudgetRequest {
    BudgetRequest {
        operation_id: id.into(),
        fingerprint: "a".repeat(64),
        reserve: BudgetCost {
            model_calls: 1,
            input_tokens: 40,
            output_tokens: 10,
            ..Default::default()
        },
        depth: 0,
        activity: BudgetActivity::Operation,
        unbounded_tokens: false,
    }
}
fn proof(floors: &[BudgetSpec], original: &BudgetRequest) -> ModelDeferral {
    ModelDeferral {
        operation_id: original.operation_id.clone(),
        fingerprint: original.fingerprint.clone(),
        scopes: floors.iter().map(|f| f.scope.clone()).collect(),
        evidence_digest: "b".repeat(64),
    }
}
async fn admit(
    store: &dyn BudgetStore,
    floors: &[BudgetSpec],
    request: &BudgetRequest,
) -> Vec<BudgetReservation> {
    match store.admit_group(floors, request, false).await.unwrap() {
        BudgetGroupDecision::Ready(held) => held,
        other => panic!("expected initial admission: {other:?}"),
    }
}
async fn initialize(
    store: &dyn BudgetStore,
    floors: &[BudgetSpec],
) -> (BudgetRequest, Vec<BudgetReservation>, ModelDeferral) {
    let original = request("original");
    let held = admit(store, floors, &original).await;
    assert!(matches!(
        store
            .admit_group(floors, &request("next"), false)
            .await
            .unwrap(),
        BudgetGroupDecision::Denied { .. }
    ));
    let proof = proof(floors, &original);
    let results = store.defer_model_group(&held, &proof).await.unwrap();
    assert_eq!(results.len(), 2);
    for s in results {
        assert_eq!(s.version, 2);
        assert_eq!(s.active_operations, 0);
        assert_eq!(s.reserved, original.reserve);
        assert_eq!(s.used, BudgetCost::default());
    }
    (original, held, proof)
}
async fn verify_after_reopen(
    store: &dyn BudgetStore,
    floors: &[BudgetSpec],
    original: BudgetRequest,
    held: Vec<BudgetReservation>,
    proof: ModelDeferral,
) {
    for s in floors {
        let value = store.inspect(&s.scope).await.unwrap().unwrap();
        assert_eq!(value.active_operations, 0);
        assert_eq!(value.reserved, original.reserve);
    }
    // With the old worker slot free, a request that individually fits the
    // original ceiling must still be denied if the unresolved physical
    // reservation would make its cumulative projection exceed the limit.
    let mut too_many = request("overlap-call-cap");
    too_many.reserve.model_calls = 2;
    assert!(matches!(
        store.admit_group(floors, &too_many, false).await.unwrap(),
        BudgetGroupDecision::Denied { denial, .. }
            if denial.reason == "reserved_capacity" && denial.dimension == "model_calls"
    ));
    let mut too_large = request("overlap-token-cap");
    too_large.reserve.input_tokens = 80;
    assert!(matches!(
        store.admit_group(floors, &too_large, false).await.unwrap(),
        BudgetGroupDecision::Denied { denial, .. }
            if denial.reason == "reserved_capacity" && denial.dimension == "total_tokens"
    ));
    let mut foreign = proof.clone();
    foreign.evidence_digest = "c".repeat(64);
    assert!(store.defer_model_group(&held, &foreign).await.is_err());
    assert!(matches!(
        store.admit_group(floors, &original, false).await.unwrap(),
        BudgetGroupDecision::Uncertain { .. }
    ));
    for r in &held {
        assert!(matches!(
            store.claim(r).await.unwrap(),
            BudgetClaim::Uncertain
        ));
    }
    store.defer_model_group(&held, &proof).await.unwrap();
    let next_request = request("next");
    let next = admit(store, floors, &next_request).await;
    assert!(matches!(
        store
            .admit_group(floors, &request("third"), false)
            .await
            .unwrap(),
        BudgetGroupDecision::Denied { .. }
    ));
    let late = BudgetReceipt {
        used: BudgetCost {
            model_calls: 1,
            input_tokens: 12,
            output_tokens: 4,
            ..Default::default()
        },
        value: json!({"original":"late_authoritative_usage_only"}),
    };
    let result = store.settle_group(&held, late.clone()).await.unwrap();
    for s in result {
        assert_eq!(
            s.active_operations, 1,
            "late old billing must not release a newer live permit"
        );
        assert_eq!(s.used, late.used);
        assert_eq!(s.reserved, next_request.reserve);
    }
    store.settle_group(&held, late.clone()).await.unwrap();
    store.defer_model_group(&held, &proof).await.unwrap();
    let winner = BudgetReceipt {
        used: next_request.reserve,
        value: json!({"winner":"new"}),
    };
    let result = store.settle_group(&next, winner).await.unwrap();
    for s in result {
        assert_eq!(s.active_operations, 0);
        assert_eq!(s.used.model_calls, 2);
        assert_eq!(s.used.input_tokens, 52);
        assert_eq!(s.used.output_tokens, 14);
        assert_eq!(s.reserved, BudgetCost::default());
    }
    assert!(matches!(
        store
            .admit_group(floors, &request("third"), false)
            .await
            .unwrap(),
        BudgetGroupDecision::Denied { .. }
    ));
    for s in floors {
        let events = store.events(&s.scope, 0, 128).await.unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|e| e.kind == "model_accounting_deferred")
                .count(),
            1
        );
        assert_eq!(events.iter().filter(|e| e.kind == "settled").count(), 2);
    }
}
async fn reject_mixed_settlement_atomically(store: &dyn BudgetStore, root: &str) {
    let floors = floors(root);
    let original = request("original");
    let held = admit(store, &floors, &original).await;
    let last = held.last().unwrap();
    store
        .settle(
            last,
            BudgetReceipt {
                used: original.reserve,
                value: json!({"done":true}),
            },
        )
        .await
        .unwrap();
    assert!(
        store
            .defer_model_group(&held, &proof(&floors, &original))
            .await
            .is_err()
    );
    let first = store.inspect(&floors[0].scope).await.unwrap().unwrap();
    assert_eq!(first.version, 1);
    assert_eq!(first.active_operations, 1);
    assert_eq!(first.reserved, original.reserve);
    assert!(
        store
            .events(&floors[0].scope, 0, 32)
            .await
            .unwrap()
            .iter()
            .all(|e| e.kind != "model_accounting_deferred")
    );
}
#[tokio::test]
async fn memory_deferral_contract() {
    let store = InMemoryBudgetStore::default();
    let scope = floors("defer-memory");
    let (original, held, proof) = initialize(&store, &scope).await;
    verify_after_reopen(&store, &scope, original, held, proof).await;
    reject_mixed_settlement_atomically(&store, "defer-memory-rollback").await;
}
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_deferral_reopen_and_stale_fence_contract() {
    use crate::{durable::SqliteStore, lease::LeaseAuthority};
    use std::time::Duration;
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("runtime.sqlite");
    let store = SqliteStore::open(&db).unwrap();
    let scope = floors("defer-sqlite");
    let key = "deferral-worker".to_string();
    let lease = store
        .acquire_lease(key.clone(), "old".into(), Duration::from_secs(60))
        .await
        .unwrap();
    let old = store.guarded(&lease);
    let (original, held, proof) = initialize(&old, &scope).await;
    store.release_lease(&lease).await.unwrap();
    let reopened = SqliteStore::open(&db).unwrap();
    let lease = reopened
        .acquire_lease(key, "new".into(), Duration::from_secs(60))
        .await
        .unwrap();
    assert!(old.defer_model_group(&held, &proof).await.is_err());
    let new = reopened.guarded(&lease);
    verify_after_reopen(&new, &scope, original, held, proof).await;
    reject_mixed_settlement_atomically(&new, "defer-sqlite-rollback").await;
    reopened.release_lease(&lease).await.unwrap();
}
#[cfg(feature = "network-storage")]
async fn network_deferral_contract(variable: &str) {
    use crate::network_storage::NetworkRuntimeCore;
    use std::time::Duration;
    let url = std::env::var(variable).expect("dedicated native test database URL");
    let root = format!("model-deferral/{}", uuid::Uuid::new_v4());
    let store = NetworkRuntimeCore::connect(&url).await.unwrap();
    let scope = floors(&root);
    let key = format!("{root}/worker");
    let lease = store
        .acquire_lease(key.clone(), "old".into(), Duration::from_secs(60))
        .await
        .unwrap();
    let old = store.fenced_state(&lease).unwrap();
    let (original, held, proof) = initialize(&old, &scope).await;
    store.release_lease(&lease).await.unwrap();
    let reopened = NetworkRuntimeCore::connect(&url).await.unwrap();
    let lease = reopened
        .acquire_lease(key, "new".into(), Duration::from_secs(60))
        .await
        .unwrap();
    assert!(old.defer_model_group(&held, &proof).await.is_err());
    let new = reopened.fenced_state(&lease).unwrap();
    verify_after_reopen(&new, &scope, original, held, proof).await;
    reject_mixed_settlement_atomically(&new, &format!("{root}/rollback")).await;
    reopened.release_lease(&lease).await.unwrap();
}
#[cfg(feature = "network-storage")]
#[tokio::test]
#[ignore = "requires a dedicated PostgreSQL test database"]
async fn postgres_model_deferral_contract() {
    network_deferral_contract("NOFY_TEST_RUNTIME_POSTGRES_URL").await;
}
#[cfg(feature = "network-storage")]
#[tokio::test]
#[ignore = "requires a dedicated MySQL test database"]
async fn mysql_model_deferral_contract() {
    network_deferral_contract("NOFY_TEST_RUNTIME_MYSQL_URL").await;
}
