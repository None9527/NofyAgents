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
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
async fn operation_view(
    query: &dyn crate::runtime_contract::GovernanceQueries,
    scope: &BudgetScope,
    id: &str,
) -> Value {
    let page = query
        .budget_operation_page(scope.clone(), String::new(), 64)
        .await
        .unwrap();
    assert_eq!(page["protocol"], "nofy.budget-operations/v1");
    let operations = page["operations"].as_array().unwrap();
    let op = operations.iter().find(|op| op["id"] == id).unwrap();
    assert!(!op.to_string().contains("private-worker-owner"));
    assert!(op.get("liveness").is_none());
    op.clone()
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
async fn verify_claim_projection(
    store: &dyn BudgetStore,
    query: &dyn crate::runtime_contract::GovernanceQueries,
    root: &str,
) {
    let [spec, _] = floors(root);
    let req = request("claimed");
    let BudgetDecision::Granted(held) = store.reserve(&spec, &req).await.unwrap() else {
        panic!("expected unclaimed reservation");
    };
    let op = operation_view(query, &spec.scope, "claimed").await;
    assert_eq!(op["ledger_state"], "reserved_unclaimed");
    assert_eq!(op["dispatched"], false);
    assert!(op["used"].is_null());
    assert!(op["local_heartbeat_until_ms"].is_null());
    assert!(op["deferred_digest"].is_null());
    assert!(matches!(
        store.claim(&held).await.unwrap(),
        BudgetClaim::Dispatch
    ));
    let op = operation_view(query, &spec.scope, "claimed").await;
    assert_eq!(op["ledger_state"], "claimed_unsettled");
    assert_eq!(op["dispatched"], true);
    assert!(op["used"].is_null());
    // The legacy split reserve/claim API has no tracked worker heartbeat.
    // Claiming the operation must not invent one.
    assert!(op["local_heartbeat_until_ms"].is_null());
    assert!(op["deferred_digest"].is_null());
    store
        .settle(
            &held,
            BudgetReceipt {
                used: BudgetCost::default(),
                value: Value::Null,
            },
        )
        .await
        .unwrap();
    let op = operation_view(query, &spec.scope, "claimed").await;
    assert_eq!(op["ledger_state"], "settled");
    assert_eq!(op["used"], json!(BudgetCost::default()));
    assert!(op["local_heartbeat_until_ms"].is_null());

    // The ordinary fenced atomic admission path tracks its worker lease.
    let tracked = request("tracked");
    let reservations = admit(store, std::slice::from_ref(&spec), &tracked).await;
    let op = operation_view(query, &spec.scope, "tracked").await;
    assert_eq!(op["ledger_state"], "claimed_unsettled");
    assert!(op["local_heartbeat_until_ms"].as_u64().is_some());
    assert!(op["used"].is_null());
    store
        .settle_group(
            &reservations,
            BudgetReceipt {
                used: BudgetCost::default(),
                value: Value::Null,
            },
        )
        .await
        .unwrap();
    let op = operation_view(query, &spec.scope, "tracked").await;
    assert_eq!(op["ledger_state"], "settled");
    assert!(op["local_heartbeat_until_ms"].is_null());
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
async fn verify_deferral_projection(
    query: &dyn crate::runtime_contract::GovernanceQueries,
    scopes: &[BudgetSpec],
    settled: bool,
) {
    for spec in scopes {
        let op = operation_view(query, &spec.scope, "original").await;
        assert_eq!(op["dispatched"], true);
        assert_eq!(op["deferred_digest"], "b".repeat(64));
        assert_eq!(op["reserve"], json!(request("original").reserve));
        assert!(op["local_heartbeat_until_ms"].is_null());
        if settled {
            assert_eq!(op["ledger_state"], "settled");
            assert_eq!(op["used"]["model_calls"], 1);
            assert_eq!(op["used"]["input_tokens"], 12);
            assert_eq!(op["used"]["output_tokens"], 4);
        } else {
            assert_eq!(op["ledger_state"], "deferred_unsettled");
            assert!(op["used"].is_null(), "unconfirmed usage is not zero");
        }
    }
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
        .acquire_lease(key, "private-worker-owner".into(), Duration::from_secs(60))
        .await
        .unwrap();
    assert!(old.defer_model_group(&held, &proof).await.is_err());
    let new = reopened.guarded(&lease);
    verify_deferral_projection(&reopened, &scope, false).await;
    verify_after_reopen(&new, &scope, original, held, proof).await;
    verify_deferral_projection(&reopened, &scope, true).await;
    verify_claim_projection(&new, &reopened, "project-sqlite").await;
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
        .acquire_lease(key, "private-worker-owner".into(), Duration::from_secs(60))
        .await
        .unwrap();
    assert!(old.defer_model_group(&held, &proof).await.is_err());
    let new = reopened.fenced_state(&lease).unwrap();
    verify_deferral_projection(&reopened, &scope, false).await;
    verify_after_reopen(&new, &scope, original, held, proof).await;
    verify_deferral_projection(&reopened, &scope, true).await;
    verify_claim_projection(&new, &reopened, &format!("{root}/project")).await;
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
