use super::*;

#[tokio::test]
async fn budget_suspension_keeps_the_original_source_plan_and_successful_embeddings() {
    let wire = Wire::new(false);
    let remote = fixture(&wire).await;
    let dir = tempfile::tempdir().unwrap();
    let host = host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(host.router()).await;
    let mut doc = source(&remote.url, false, false);
    config(&mut doc, "quota")["limits"]["max_model_calls"] = json!(1);
    let release = publish_doc(&server, doc.clone()).await["release"]
        .as_str()
        .unwrap()
        .to_owned();
    let (stop, worker) = start(&host);
    write(
        &server,
        &release,
        "fact",
        "project",
        "The Saturn launcher lifts satellites.",
    )
    .await;
    post(
        &server,
        "/api/v1/runs",
        submission(&release, "root", "chat"),
    )
    .await;
    let paused = outcome(&server, "root").await;
    assert_eq!(paused["status"], "budget_exceeded", "{paused}");
    assert_eq!(wire.embeddings.lock().unwrap().len(), 1);
    assert!(wire.chats.lock().unwrap().is_empty());
    let before = host
        .store()
        .unwrap()
        .load("18:semantic-assistantroot")
        .await
        .unwrap()
        .unwrap();
    assert!(
        before
            .state
            .hook_progress
            .prepared_sources
            .as_ref()
            .unwrap()
            .pending
            .is_some()
    );
    let resolved = host
        .control()
        .prepare(serde_json::from_value(doc.clone()).unwrap())
        .unwrap()
        .registry()
        .resolve(&[ModuleRef::new("quota", "1")])
        .unwrap();
    let ModuleInstance::Governance(profile) = &resolved.instances[&ModuleRef::new("quota", "1")]
    else {
        panic!("quota")
    };
    let scope = BudgetScope {
        root_run_id: "root".into(),
        identity: profile.identity().into(),
    };
    let budget = host
        .store()
        .unwrap()
        .inspect(&scope)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(budget.used.model_calls, 1);
    post(
        &server,
        "/api/v1/runs/root/control",
        json!({
            "action": "amend_budget",
            "limits": {"max_model_calls": 3},
            "idempotency_key": "amend-source-budget"
        }),
    )
    .await;
    let finished = action_result(&server, "root", "amend-source-budget").await;
    assert!(finished["error"].is_null(), "{finished}");
    assert_eq!(
        finished["outcome"]["Completed"]["output"],
        "SATURN-RETRIEVED"
    );
    assert_eq!(wire.embeddings.lock().unwrap().len(), 2);
    assert_eq!(wire.chats.lock().unwrap().len(), 1);
    let budget = host
        .store()
        .unwrap()
        .inspect(&scope)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(budget.used.model_calls, 3);
    assert_eq!(budget.reserved.model_calls, 0);
    stop.cancel();
    worker.await.unwrap();
}
