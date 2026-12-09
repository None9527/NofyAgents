use super::*;
use nofy_agent_runtime::artifact::ArtifactBundle;
async fn inspect(server: &Serving, objects: Value) -> Value {
    let (status, value) = request(
        server,
        reqwest::Method::POST,
        "/api/v1/resources/inspect",
        VIEW,
        json!({"kind": "loader", "action": "references", "params": {"objects": objects, "sample_limit": 2}}),
    )
    .await;
    assert_eq!(status, 200, "{value}");
    assert_eq!(value["deletion_authorized"], false);
    value
}
#[tokio::test]
async fn reference_views_cover_drafts_unapplied_publications_jobs_and_execution_without_leaking_content()
 {
    let dir = tempfile::tempdir().unwrap();
    let (kernel, server, installed) = setup(dir.path()).await;
    let bundle = package(2);
    let digest = serde_json::from_value::<ArtifactBundle>(bundle.clone())
        .unwrap()
        .digest()
        .unwrap();
    let source = document(&installed, json!({"bundle":bundle}));
    let objects = json!([{"kind":"artifact","digest":digest}]);
    let absent = inspect(&server, objects.clone()).await;
    assert_eq!(absent["references"][0]["state"], "not_observed");
    let publication = publish_doc(&server, source.clone()).await;
    let release = publication["release"].as_str().unwrap();
    let first = inspect(&server, objects.clone()).await;
    assert_eq!(first["references"][0]["counts"]["publication"], 1);
    // No apply has occurred; every publication is retained, not only active.
    assert!(
        kernel
            .control()
            .inspect()
            .await
            .unwrap()
            .unwrap()
            .data
            .active
            .is_empty()
    );
    post(&server, "/api/v1/runs", run(release, "reference-run")).await;
    let queued = inspect(&server, objects.clone()).await;
    assert_eq!(queued["references"][0]["counts"]["job"], 1);
    assert_eq!(
        queued["references"][0]["samples"].as_array().unwrap().len(),
        2
    );
    let stop = CancellationToken::new();
    let signal = stop.clone();
    let worker_kernel = kernel.clone();
    let worker = tokio::spawn(async move { worker_kernel.run_worker(signal, 1).await.unwrap() });
    let outcome_before = outcome(&server, "reference-run").await;
    assert_eq!(output(&outcome_before)["result"], 14);
    let finished = inspect(&server, objects.clone()).await;
    assert_eq!(finished["references"][0]["counts"]["execution"], 1);
    assert_eq!(finished["references"][0]["counts"]["checkpoint"], 1);
    assert_eq!(finished["references"][0]["more_samples"], true);
    assert_eq!(
        finished["references"][0]["samples"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(finished["runtime"]["opaque_compositions"], 0);
    assert!(!finished.to_string().contains("main.py"));
    assert!(!finished.to_string().contains("import json"));
    let again = inspect(&server, objects).await;
    assert_eq!(
        again["runtime"]["fingerprint"],
        finished["runtime"]["fingerprint"]
    );
    assert_eq!(
        outcome(&server, "reference-run").await["outcome"],
        outcome_before["outcome"]
    );
    stop.cancel();
    worker.await.unwrap();
}
#[tokio::test]
async fn invalid_draft_and_opaque_checkpoint_are_unknown_not_absent_and_invalid_queries_are_rejected()
 {
    let dir = tempfile::tempdir().unwrap();
    use nofy_agent_runtime::{Checkpoint, Checkpointer, RunState, durable::SqliteStore};
    // A legacy checkpoint predates adoption of managed commit admission.
    SqliteStore::open(&dir.path().join("runtime.sqlite"))
        .unwrap()
        .save(
            "private-legacy-checkpoint",
            None,
            Checkpoint {
                version: 1,
                revision: 1,
                composition: "opaque-native-composition".into(),
                state: RunState {
                    data: json!({"private_payload":"not-reference-metadata"}),
                    ..RunState::default()
                },
            },
        )
        .await
        .unwrap();
    let kernel = host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(kernel.router()).await;
    let key = json!({"kind":"image","digest":"0".repeat(64)});
    for objects in [
        json!([]),
        json!([key.clone(), key.clone()]),
        json!([{"kind":"image","digest":"../outside"}]),
        json!([{"kind":"runtime","id":"r0","revision":"0".repeat(64)}]),
        json!(
            (0..17)
                .map(|i| json!({"kind":"image","digest":format!("{i:064x}")}))
                .collect::<Vec<_>>()
        ),
    ] {
        assert_eq!(
            request(
                &server,
                reqwest::Method::POST,
                "/api/v1/resources/inspect",
                VIEW,
                json!({"kind": "loader", "action": "references", "params": {"objects": objects}})
            )
            .await
            .0,
            422
        );
    }
    let checkpoint = inspect(&server, json!([key])).await;
    assert_eq!(checkpoint["references"][0]["state"], "unknown");
    assert_eq!(checkpoint["runtime"]["opaque_compositions"], 1);
    assert!(
        checkpoint["references"][0]["samples"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let origin = &checkpoint["runtime"]["opaque_samples"][0];
    assert_eq!(origin["kind"], "checkpoint");
    assert!(origin["key"].as_str().unwrap().starts_with("sha256:"));
    assert!(!checkpoint.to_string().contains("private-legacy"));
    assert!(!checkpoint.to_string().contains("not-reference-metadata"));
    assert!(!dir.path().join("credentials.json").exists());
}
