use super::*;
use crate::durable::SqliteStore;
use crate::governance::{
    BudgetCost, BudgetLimits, BudgetScope, BudgetStore, GovernanceProfile, InstalledBudget,
    ModelRetryPolicy, runtime_prepare,
};

struct WaitingChild(Arc<tokio::sync::Barrier>);

#[async_trait::async_trait]
impl Model for WaitingChild {
    async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
        self.0.wait().await;
        std::future::pending().await
    }
}

#[tokio::test]
async fn two_attached_children_cancel_and_settle_before_root_shutdown_returns() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runtime.sqlite");
    let store = Arc::new(SqliteStore::open(&path).unwrap());
    let barrier = Arc::new(tokio::sync::Barrier::new(3));
    let mut components = Components::default();
    components
        .models
        .insert("waiting".into(), Arc::new(WaitingChild(barrier.clone())));
    components
        .prompts
        .insert("prompt".into(), Arc::new(StaticPrompt("wait".into())));
    let child = AgentBuilder::new("child")
        .model("waiting")
        .prompt("prompt")
        .compile(&components)
        .unwrap();
    let mut children = ToolCatalog::new();
    children
        .insert(child.as_tool("child", "attached child"))
        .unwrap();
    let mut root = RunContext::new("thread", "root");
    root.capabilities.insert(Drivers(children));
    let resource =
        InstalledBudget::install(store.clone(), BudgetLimits::default(), "attached", 1).unwrap();
    let profile = Arc::new(
        GovernanceProfile::new(
            Arc::new(resource),
            BudgetLimits::default(),
            ModelRetryPolicy::default(),
        )
        .unwrap(),
    );
    let budget = BudgetScope {
        root_run_id: root.run_id.clone(),
        identity: profile.identity().into(),
    };
    let _guard = runtime_prepare(&[profile], &mut root, true).await.unwrap();
    let (scope, owner) = Scope::open(&root, Some(store.clone()), "parent", None)
        .await
        .unwrap();
    for id in ["one", "two"] {
        let call = crate::tools::call_context(id, &root).unwrap();
        scope
            .spawn(id, "child", json!({"prompt":id}), &call)
            .await
            .unwrap();
    }
    tokio::time::timeout(std::time::Duration::from_secs(5), barrier.wait())
        .await
        .unwrap();
    let active = BudgetStore::inspect(&*store, &budget)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (active.reserved.child_calls, active.active_children),
        (2, 2)
    );
    root.cancel.cancel();
    owner.shutdown().await;
    let reopened = SqliteStore::open(&path).unwrap();
    let terminal = BudgetStore::inspect(&reopened, &budget)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (terminal.reserved.child_calls, terminal.active_children),
        (0, 0)
    );
    assert_eq!(terminal.used.child_calls, 2);
    assert_eq!(terminal.reserved, BudgetCost::default());
    for id in ["one", "two"] {
        assert_eq!(
            scope.read(Some(id), 0).await.unwrap()["status"],
            "cancelled"
        );
    }
    scope.recover().await.unwrap();
    assert_eq!(
        BudgetStore::inspect(&reopened, &budget)
            .await
            .unwrap()
            .unwrap()
            .used,
        terminal.used
    );
}
