use nofy_agent_runtime::governance::*;
use serde_json::json;
pub struct Proof {
    spec: BudgetSpec,
    first: BudgetRequest,
    receipt: BudgetReceipt,
}
fn request(id: &str) -> BudgetRequest {
    BudgetRequest {
        operation_id: id.into(),
        fingerprint: format!("request:{id}:v1"),
        reserve: BudgetCost {
            model_calls: 1,
            ..Default::default()
        },
        depth: 0,
        activity: BudgetActivity::Operation,
        unbounded_tokens: false,
    }
}
pub async fn fill(store: &dyn BudgetStore, prefix: &str) -> Proof {
    let spec = BudgetSpec {
        scope: BudgetScope {
            root_run_id: prefix.into(),
            identity: "meter".into(),
        },
        limits: BudgetLimits {
            max_model_calls: Some(8201),
            ..Default::default()
        },
    };
    let receipt = BudgetReceipt {
        used: BudgetCost {
            model_calls: 1,
            ..Default::default()
        },
        value: json!({"observed":true}),
    };
    for n in 0..8201 {
        let req = request(&format!("call-{n}"));
        let BudgetGroupDecision::Ready(reservations) = store
            .admit_group(std::slice::from_ref(&spec), &req, false)
            .await
            .unwrap()
        else {
            panic!("fresh operation {n} not admitted")
        };
        store
            .settle_group(&reservations, receipt.clone())
            .await
            .unwrap();
    }
    Proof {
        spec,
        first: request("call-0"),
        receipt,
    }
}
pub async fn verify(store: &dyn BudgetStore, proof: &Proof) {
    let Proof {
        spec,
        first,
        receipt,
    } = proof;
    let summary = store.inspect(&spec.scope).await.unwrap().unwrap();
    assert_eq!(summary.operation_count, 8201);
    assert_eq!(summary.used.model_calls, 8201);
    assert_eq!(summary.reserved, BudgetCost::default());
    assert!(
        matches!(store.admit_group(std::slice::from_ref(spec),first,false).await.unwrap(),BudgetGroupDecision::Replay(r) if r==*receipt)
    );
    assert!(
        matches!(store.admit_group(std::slice::from_ref(spec),&request("extra"),false).await.unwrap(),BudgetGroupDecision::Denied{denial,..} if denial.dimension=="model_calls")
    );
    let mut count = 0;
    let mut after = 0;
    loop {
        let page = store.events(&spec.scope, after, 1000).await.unwrap();
        if page.is_empty() {
            break;
        }
        for entry in page {
            assert!(entry.cursor > after);
            count += 1;
            after = entry.cursor;
        }
    }
    assert_eq!(count, 8201 * 3 + 1);
}
