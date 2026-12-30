#![cfg(feature = "network-storage")]

use nofy_agent_runtime::{
    Checkpoint, Checkpointer, RunState,
    governance::{
        BudgetActivity, BudgetClaim, BudgetCost, BudgetDecision, BudgetLimits, BudgetReceipt,
        BudgetRequest, BudgetScope, BudgetSpec, BudgetStore,
    },
    lease::Lease,
    network_storage::NetworkRuntimeCore,
};
use serde_json::json;
use std::time::Duration;

fn checkpoint(revision: u64, value: &str) -> Checkpoint {
    Checkpoint {
        version: 1,
        revision,
        composition: "contract-v1".into(),
        state: RunState {
            data: json!({"value": value}),
            ..Default::default()
        },
    }
}

async fn native_contract(url: &str) {
    let a = NetworkRuntimeCore::connect(url).await.unwrap();
    let b = NetworkRuntimeCore::connect(url).await.unwrap();
    assert_eq!(a.authority_identity(), b.authority_identity());
    assert!(!a.authority_identity().contains(url));
    let key = format!("native-runtime-contract/{}-线程", uuid::Uuid::new_v4());
    let lease_ttl = Duration::from_secs(60);
    let (x, y) = tokio::join!(
        a.acquire_lease(key.clone(), "worker-a".into(), lease_ttl),
        b.acquire_lease(key.clone(), "worker-b".into(), lease_ttl),
    );
    assert_ne!(x.is_ok(), y.is_ok(), "exactly one native lease owner");
    let proof = x.or(y).unwrap();
    let state_a = a.fenced_state(&proof).unwrap();
    let state_b = b.fenced_state(&proof).unwrap();
    let foreign = Lease::issued(
        "other-storage".into(),
        key.clone(),
        proof.owner().into(),
        proof.fence(),
    )
    .unwrap();
    assert!(a.fenced_state(&foreign).is_err());
    assert!(a.renew_lease(&foreign, lease_ttl).await.is_err());
    assert!(a.release_lease(&foreign).await.is_err());
    state_a
        .save(&key, None, checkpoint(1, "initial"))
        .await
        .unwrap();
    assert_eq!(state_b.load(&key).await.unwrap().unwrap().revision, 1);
    let (x, y) = tokio::join!(
        state_a.save(&key, Some(1), checkpoint(2, "from-a")),
        state_b.save(&key, Some(1), checkpoint(2, "from-b")),
    );
    assert_ne!(x.is_ok(), y.is_ok(), "checkpoint revision CAS");
    let committed = state_a.load(&key).await.unwrap().unwrap();
    assert_eq!(committed.revision, 2);
    assert_eq!(
        committed.state.data["value"],
        if x.is_ok() { "from-a" } else { "from-b" }
    );

    // Independent native connections compete for one budget reservation and
    // dispatch claim. Lost acknowledgement must replay the exact receipt.
    let scope = BudgetScope {
        root_run_id: key.clone(),
        identity: "budget-floor-测试".into(),
    };
    let spec = BudgetSpec {
        scope: scope.clone(),
        limits: BudgetLimits {
            max_model_calls: Some(1),
            max_input_tokens: Some(10),
            max_output_tokens: Some(5),
            ..Default::default()
        },
    };
    let request = BudgetRequest {
        operation_id: "sample/1".into(),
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
    let (p, q) = tokio::join!(
        state_a.reserve(&spec, &request),
        state_b.reserve(&spec, &request)
    );
    let (p, q) = (p.unwrap(), q.unwrap());
    let (reservation, other) = match (p, q) {
        (BudgetDecision::Granted(p), BudgetDecision::Uncertain(q))
        | (BudgetDecision::Uncertain(q), BudgetDecision::Granted(p)) => (p, q),
        other => {
            panic!("expected one reservation and one replay of the original intent: {other:?}")
        }
    };
    let (p, q) = tokio::join!(state_a.claim(&reservation), state_b.claim(&other));
    assert!(matches!(
        (p.unwrap(), q.unwrap()),
        (BudgetClaim::Dispatch, BudgetClaim::Uncertain)
            | (BudgetClaim::Uncertain, BudgetClaim::Dispatch)
    ));
    let receipt = BudgetReceipt {
        used: BudgetCost {
            model_calls: 1,
            input_tokens: 3,
            output_tokens: 2,
            ..Default::default()
        },
        value: json!({"provider":"confirmed"}),
    };
    state_a.settle(&reservation, receipt.clone()).await.unwrap();
    assert!(
        matches!(state_b.claim(&other).await.unwrap(),BudgetClaim::Replay(result) if result==receipt)
    );
    let mut altered = receipt.clone();
    altered.used.input_tokens = 4;
    assert!(state_b.settle(&other, altered).await.is_err());
    let events = state_b.events(&scope, 0, 100).await.unwrap();
    assert!(!events.is_empty() && events.windows(2).all(|p| p[0].cursor < p[1].cursor));
    let last = events.last().unwrap().cursor;
    assert!(state_b.events(&scope, last, 100).await.unwrap().is_empty());
    let summary = state_b.inspect(&scope).await.unwrap().unwrap();
    assert_eq!(summary.used, receipt.used);
    assert_eq!(summary.reserved, BudgetCost::default());
    let mut next = request.clone();
    next.operation_id = "sample/2".into();
    assert!(matches!(
        state_a.reserve(&spec, &next).await.unwrap(),
        BudgetDecision::Denied(_)
    ));
    let denied_scope = BudgetScope {
        root_run_id: key.clone(),
        identity: "denied-floor".into(),
    };
    let denied_spec = BudgetSpec {
        scope: denied_scope.clone(),
        limits: BudgetLimits::default(),
    };
    let BudgetDecision::Granted(held) = state_a.reserve(&denied_spec, &request).await.unwrap()
    else {
        panic!("new claim")
    };
    assert!(matches!(
        state_a.claim(&held).await.unwrap(),
        BudgetClaim::Dispatch
    ));
    let mut oversized = receipt.clone();
    oversized.used.input_tokens = 11;
    state_a.settle(&held, oversized).await.unwrap();
    assert!(
        state_b
            .inspect(&denied_scope)
            .await
            .unwrap()
            .unwrap()
            .blocked
            .is_some()
    );
    let page = b
        .budget_operation_page(denied_scope, String::new(), 1)
        .await
        .unwrap();
    assert_eq!(page["operations"][0]["settlement_denied"], json!(true));
    assert!(!page.to_string().contains("confirmed"));
    group_contract::atomic_group_contract(&state_a, &format!("{key}/atomic-group")).await;
    a.release_lease(&proof).await.unwrap();

    // Independent reconnect and takeover retain exact committed data and fence.
    let reopened = NetworkRuntimeCore::connect(url).await.unwrap();
    assert_eq!(reopened.authority_identity(), a.authority_identity());
    let newer = reopened
        .acquire_lease(key.clone(), "replacement".into(), lease_ttl)
        .await
        .unwrap();
    assert!(newer.fence() > proof.fence());
    assert!(
        state_a
            .save(&key, Some(2), checkpoint(3, "stale"))
            .await
            .is_err()
    );
    assert!(state_a.inspect(&scope).await.is_err());
    assert!(state_a.reserve(&spec, &request).await.is_err());
    assert!(state_b.claim(&other).await.is_err());
    assert!(state_b.settle(&other, receipt.clone()).await.is_err());
    assert!(state_b.events(&scope, 0, 100).await.is_err());
    assert!(a.release_lease(&proof).await.is_err());
    let current = reopened.fenced_state(&newer).unwrap();
    assert_eq!(
        current.load(&key).await.unwrap().unwrap().state.data,
        committed.state.data
    );
    assert!(
        matches!(current.reserve(&spec,&request).await.unwrap(),BudgetDecision::Replay(old) if old==receipt)
    );
    current
        .save(&key, Some(2), checkpoint(3, "new-owner"))
        .await
        .unwrap();
    reopened.release_lease(&newer).await.unwrap();

    // Expiry uses the database clock, not the acquiring process clock.
    let expiring_key = format!("{key}/expiry");
    let old = a
        .acquire_lease(
            expiring_key.clone(),
            "expiring".into(),
            Duration::from_millis(800),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1300)).await;
    assert!(a.renew_lease(&old, lease_ttl).await.is_err());
    let next = b
        .acquire_lease(expiring_key, "after-expiry".into(), lease_ttl)
        .await
        .unwrap();
    assert!(next.fence() > old.fence());
    assert!(a.release_lease(&old).await.is_err());
    b.release_lease(&next).await.unwrap();
}

#[tokio::test]
#[ignore = "requires dedicated PostgreSQL 17 test database"]
async fn postgres_native_lease_checkpoint_budget_contract() {
    let url = std::env::var("NOFY_TEST_RUNTIME_POSTGRES_URL").expect("dedicated test URL");
    native_contract(&url).await;
}

#[tokio::test]
#[ignore = "requires dedicated MySQL 8.4 test database"]
async fn mysql_native_lease_checkpoint_budget_contract() {
    let url = std::env::var("NOFY_TEST_RUNTIME_MYSQL_URL").expect("dedicated test URL");
    native_contract(&url).await;
}

/// Equal key/owner/fence values in two actual database engines are not authority.
#[tokio::test]
#[ignore = "requires both dedicated PostgreSQL and MySQL test databases"]
async fn cross_native_authority_isolation() {
    let pg = NetworkRuntimeCore::connect(
        &std::env::var("NOFY_TEST_RUNTIME_POSTGRES_URL").expect("test PG URL"),
    )
    .await
    .unwrap();
    let mysql = NetworkRuntimeCore::connect(
        &std::env::var("NOFY_TEST_RUNTIME_MYSQL_URL").expect("test MySQL URL"),
    )
    .await
    .unwrap();
    let key = format!("cross-authority/{}", uuid::Uuid::new_v4());
    let ttl = Duration::from_secs(60);
    let p = pg
        .acquire_lease(key.clone(), "same-owner".into(), ttl)
        .await
        .unwrap();
    let m = mysql
        .acquire_lease(key.clone(), "same-owner".into(), ttl)
        .await
        .unwrap();
    assert_eq!(p.fence(), m.fence());
    assert_eq!(p.owner(), m.owner());
    assert_ne!(p.authority(), m.authority());
    let pg_state = pg.fenced_state(&p).unwrap();
    let mysql_state = mysql.fenced_state(&m).unwrap();
    pg_state
        .save(&key, None, checkpoint(1, "pg"))
        .await
        .unwrap();
    mysql_state
        .save(&key, None, checkpoint(1, "mysql"))
        .await
        .unwrap();
    assert!(pg.fenced_state(&m).is_err());
    assert!(mysql.fenced_state(&p).is_err());
    assert!(pg.renew_lease(&m, ttl).await.is_err());
    assert!(mysql.release_lease(&p).await.is_err());
    assert_eq!(
        pg_state.load(&key).await.unwrap().unwrap().state.data["value"],
        "pg"
    );
    assert_eq!(
        mysql_state.load(&key).await.unwrap().unwrap().state.data["value"],
        "mysql"
    );
    pg.release_lease(&p).await.unwrap();
    mysql.release_lease(&m).await.unwrap();
}
// A real compiled Program is used to create the original immutable submission.
// No model IO is needed to verify the native admission/control transactions.
struct NoDispatch;
#[async_trait::async_trait]
impl nofy_agent_runtime::Model for NoDispatch {
    async fn complete(
        &self,
        _: nofy_agent_runtime::ModelRequest,
        _: &nofy_agent_runtime::RunContext,
    ) -> Result<nofy_agent_runtime::ModelResponse, nofy_agent_runtime::Error> {
        Err(nofy_agent_runtime::Error::Model(
            "native contract must not dispatch".into(),
        ))
    }
}
fn compiled_fixture() -> nofy_agent_runtime::program::CompiledProgram {
    compiled_fixture_steps(32)
}
struct AllowSession;
#[async_trait::async_trait]
impl nofy_agent_runtime::session_policy::SessionPolicy for AllowSession {
    async fn evaluate(
        &self,
        input: nofy_agent_runtime::session_policy::Input,
        _: tokio_util::sync::CancellationToken,
    ) -> Result<nofy_agent_runtime::session_policy::Proposal, nofy_agent_runtime::Error> {
        Ok(nofy_agent_runtime::session_policy::Proposal::allow(&input))
    }
}
fn compiled_fixture_steps(max_steps: usize) -> nofy_agent_runtime::program::CompiledProgram {
    use nofy_agent_runtime::{StaticPrompt, registry::*};
    let mut registry = ModuleRegistry::default();
    registry
        .register_factory(std::sync::Arc::new(InstanceFactory::new(
            "native.fixture.model",
            "1",
            ModuleInstance::Model(std::sync::Arc::new(NoDispatch)),
        )))
        .unwrap();
    registry
        .register_factory(std::sync::Arc::new(InstanceFactory::new(
            "native.fixture.prompt",
            "1",
            ModuleInstance::Prompt(std::sync::Arc::new(StaticPrompt("act".into()))),
        )))
        .unwrap();
    for (id, factory) in [
        ("model", "native.fixture.model"),
        ("prompt", "native.fixture.prompt"),
    ] {
        registry
            .define(ModuleDefinition {
                reference: ModuleRef::new(id, "1"),
                factory: factory.into(),
                config: json!({}),
                dependencies: Default::default(),
            })
            .unwrap();
    }
    let mut raw = json!({"name":"native-fixture-agent","settings":{"max_steps":max_steps},"model":{"id":"model","version":"1"},"prompt":{"id":"prompt","version":"1"}});
    if max_steps != 32 {
        registry
            .register_factory(std::sync::Arc::new(InstanceFactory::new(
                "native.fixture.policy",
                "1",
                ModuleInstance::SessionPolicy(std::sync::Arc::new(AllowSession)),
            )))
            .unwrap();
        registry
            .define(ModuleDefinition {
                reference: ModuleRef::new("policy", "1"),
                factory: "native.fixture.policy".into(),
                config: json!({}),
                dependencies: Default::default(),
            })
            .unwrap();
        raw["schema_version"] = json!(2);
        raw["session_policy"] = json!({"id":"policy","version":"1"});
    }
    let definition = serde_json::from_value(raw).unwrap();
    nofy_agent_runtime::program::CompiledProgram::for_agent(
        &nofy_agent_runtime::compile::compile_agent(definition, &registry).unwrap(),
    )
    .unwrap()
}

#[path = "network_substrate/execution.rs"]
mod execution;
#[path = "network_substrate/managed.rs"]
mod managed;

#[path = "network_substrate/session.rs"]
mod session;

#[path = "network_substrate/abandonment.rs"]
mod abandonment;

#[path = "network_substrate/recovery.rs"]
mod recovery;

#[path = "governance/group_contract.rs"]
mod group_contract;

#[path = "governance/long_contract.rs"]
mod long_contract;

async fn long_native_ledger(url: &str) {
    let store = NetworkRuntimeCore::connect(url).await.unwrap();
    let proof = long_contract::fill(&store, &format!("long-{}", uuid::Uuid::new_v4())).await;
    drop(store);
    let reopened = NetworkRuntimeCore::connect(url).await.unwrap();
    long_contract::verify(&reopened, &proof).await;
}
#[tokio::test]
#[ignore = "durable 8201-operation stress contract"]
async fn native_postgres_long_ledger_contract() {
    long_native_ledger(&std::env::var("NOFY_TEST_RUNTIME_POSTGRES_URL").unwrap()).await;
}
#[tokio::test]
#[ignore = "durable 8201-operation stress contract"]
async fn native_mysql_long_ledger_contract() {
    long_native_ledger(&std::env::var("NOFY_TEST_RUNTIME_MYSQL_URL").unwrap()).await;
}

async fn native_fenced_capacity(url: &str) {
    let a = NetworkRuntimeCore::connect(url).await.unwrap();
    let b = NetworkRuntimeCore::connect(url).await.unwrap();
    group_contract::fenced_capacity_contract(&a, &b, &format!("capacity-{}", uuid::Uuid::new_v4()))
        .await;
    group_contract::historical_model_bounds_contract(
        &a,
        &format!("historical-{}", uuid::Uuid::new_v4()),
    )
    .await;
}
#[tokio::test]
#[ignore = "native PostgreSQL contract"]
async fn native_postgres_fenced_capacity_contract() {
    native_fenced_capacity(&std::env::var("NOFY_TEST_RUNTIME_POSTGRES_URL").unwrap()).await;
}
#[tokio::test]
#[ignore = "native MySQL contract"]
async fn native_mysql_fenced_capacity_contract() {
    native_fenced_capacity(&std::env::var("NOFY_TEST_RUNTIME_MYSQL_URL").unwrap()).await;
}

#[path = "support/authority_receipts.rs"]
mod authority_receipts;

#[tokio::test]
#[ignore = "requires PostgreSQL test database"]
async fn postgres_native_authority_receipt_contract() {
    let url = std::env::var("NOFY_TEST_RUNTIME_POSTGRES_URL").expect("test PG URL");
    let store = NetworkRuntimeCore::connect(&url).await.unwrap();
    authority_receipts::contract(
        &store,
        &compiled_fixture(),
        &format!("authority-audit/{}", uuid::Uuid::new_v4()),
    )
    .await;
}

#[tokio::test]
#[ignore = "requires MySQL test database"]
async fn mysql_native_authority_receipt_contract() {
    let url = std::env::var("NOFY_TEST_RUNTIME_MYSQL_URL").expect("test MySQL URL");
    let store = NetworkRuntimeCore::connect(&url).await.unwrap();
    authority_receipts::contract(
        &store,
        &compiled_fixture(),
        &format!("authority-audit/{}", uuid::Uuid::new_v4()),
    )
    .await;
}
