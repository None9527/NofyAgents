use super::*;

#[tokio::test]
async fn real_binary_exit_reconciles_the_original_embedding_plan_with_and_without_budget() {
    for unmetered in [false, true] {
        let wire = Wire::new(false);
        let remote = fixture(&wire).await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("semantic.json");
        let doc = source(&remote.url, unmetered, false);
        tokio::fs::write(
            &file,
            serde_json::to_vec(&deployment_doc(doc.clone())).unwrap(),
        )
        .await
        .unwrap();
        let (server, mut process) = super::super::process::binary(dir.path(), &file).await;
        let release = publish_doc(&server, doc).await["release"]
            .as_str()
            .unwrap()
            .to_owned();
        write(
            &server,
            &release,
            "fact",
            "project",
            "The Saturn launcher lifts satellites.",
        )
        .await;
        let original = canonical(dir.path());
        wire.hold_embedding.store(true, Ordering::SeqCst);
        post(
            &server,
            "/api/v1/runs",
            submission(&release, "root", "chat"),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(30), wire.embedding_entered.notified())
            .await
            .unwrap();
        assert!(wire.chats.lock().unwrap().is_empty());
        let initial = wire.embeddings.lock().unwrap()[0].clone();
        process.kill().await.unwrap();
        assert!(!process.wait().await.unwrap().success());
        drop(server);
        wire.hold_embedding.store(false, Ordering::SeqCst);
        wire.embedding_gate.cancel();
        let (server, mut process) = super::super::process::binary(dir.path(), &file).await;
        let (status, recovery) = request(
            &server,
            reqwest::Method::GET,
            "/api/v1/runs/root?view=recovery",
            ADMIN,
            Value::Null,
        )
        .await;
        assert_eq!(status, 200, "{recovery}");
        let models = recovery["reconciliation"]["models"].as_array().unwrap();
        assert_eq!(models.len(), 1, "{recovery}");
        let target = &models[0];
        assert_eq!(
            target["unmetered"],
            if unmetered { json!(true) } else { Value::Null }
        );
        assert!(
            target["ticket"]["request"]["operation_scope"]
                .as_str()
                .unwrap()
                .starts_with("context-source:")
        );
        let operation: Value = serde_json::from_str(
            target["ticket"]["request"]["operation_id"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            operation,
            json!([
                "memory-embedding/v1",
                target["ticket"]["request"]["operation_scope"],
                "embedding:documents:0"
            ])
        );
        let vectors = initial["input"]
            .as_array()
            .unwrap()
            .iter()
            .map(|text| vector(text.as_str().unwrap(), initial["model"].as_str().unwrap()))
            .collect::<Vec<_>>();
        let mut response = ModelResponse {
            output: serde_json::to_string(&vectors).unwrap(),
            input_tokens: (vectors.len() * 3) as u64,
            output_tokens: 0,
            ..Default::default()
        };
        response.info.stop_reason = Some("embeddings".into());
        response.info.provider = json!({"model":"local-embedding","protocol":"embeddings/v1","_model_runtime":{"calls":1}});
        let command = json!({
            "action": "reconcile",
            "reconcile_kind": "model",
            "idempotency_key": "recover-embedding",
            "receipt": {
                "ticket": target["ticket"],
                "result": {"kind": "completed", "response": response}
            }
        });
        assert_eq!(
            request(
                &server,
                reqwest::Method::POST,
                "/api/v1/runs/root/control",
                VIEW,
                command.clone()
            )
            .await
            .0,
            401
        );
        post(&server, "/api/v1/runs/root/control", command).await;
        let result = action_result_within(
            &server,
            "root",
            "recover-embedding",
            Duration::from_secs(60),
        )
        .await;
        assert!(result["error"].is_null(), "{result}");
        assert_eq!(result["outcome"]["Completed"]["output"], "SATURN-RETRIEVED");
        assert_eq!(wire.embeddings.lock().unwrap().len(), 2);
        assert_eq!(wire.chats.lock().unwrap().len(), 1);
        assert_eq!(canonical(dir.path()), original);
        let after_result = request(
            &server,
            reqwest::Method::GET,
            "/api/v1/runs/root?view=result",
            ADMIN,
            Value::Null,
        )
        .await
        .1;
        assert_eq!(after_result["status"], "completed", "{after_result}");
        assert_eq!(after_result["outcome"]["has_pending_work"], false);
        let after_recovery = request(
            &server,
            reqwest::Method::GET,
            "/api/v1/runs/root?view=recovery",
            ADMIN,
            Value::Null,
        )
        .await
        .1;
        assert!(
            after_recovery["reconciliation"]["models"]
                .as_array()
                .unwrap()
                .is_empty(),
            "{after_recovery}"
        );
        process.kill().await.unwrap();
        process.wait().await.unwrap();
    }
}
