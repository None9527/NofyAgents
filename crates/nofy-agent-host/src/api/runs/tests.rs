use super::{
    stream::{MAX_STREAMS_PER_RUN, RunStreamLimiter, build_run_stream},
    submit::root_input_address,
    *,
};
use crate::{api::protocol::EventPage, auth::Authorizer, native};
use axum::response::IntoResponse;
use futures::StreamExt;
use nofy_agent_runtime::{
    Model, ModelRequest, ModelResponse, RunContext, ToolCall,
    credentials::EnvironmentCredentials,
    registry::{InstanceFactory, ModuleInstance},
};
use std::time::Duration;

struct DummyModel;

#[async_trait::async_trait]
impl Model for DummyModel {
    async fn complete(
        &self,
        _: ModelRequest,
        _: &RunContext,
    ) -> std::result::Result<ModelResponse, nofy_agent_runtime::Error> {
        Ok(ModelResponse {
            output: "ok".into(),
            ..Default::default()
        })
    }
}

async fn test_host_with_run(run_id: &str) -> (tempfile::TempDir, KernelHost, String) {
    let dir = tempfile::tempdir().unwrap();
    let token = "run-stream-fixture-000000000000000001".to_string();
    let mut registry = native::registry(Arc::new(
        EnvironmentCredentials::new("runs", "NOFY_RUNS_FIXTURE_").unwrap(),
    ))
    .unwrap();
    registry
        .register_factory(Arc::new(InstanceFactory::new(
            "test.dummy_model",
            "1",
            ModuleInstance::Model(Arc::new(DummyModel)),
        )))
        .unwrap();
    let auth = Authorizer::new(vec![(
        token.clone(),
        [Scope::Read, Scope::Execute, Scope::Publish].into(),
    )])
    .unwrap();
    let host = KernelHost::builder(dir.path().join("state"), auth)
        .with_registry(registry)
        .build()
        .await
        .unwrap();
    let document: SystemDocument = serde_json::from_value(json!({
        "schema_version": 1,
        "name": "sse-test",
        "modules": [
            {
                "reference": { "id": "model", "version": "1" },
                "factory": "test.dummy_model",
                "config": {}
            },
            {
                "reference": { "id": "prompt", "version": "1" },
                "factory": "prompt.static",
                "config": { "text": "hello" }
            }
        ],
        "programs": {
            "main": {
                "kind": "agent",
                "definition": {
                    "name": "runtime-main",
                    "model": { "id": "model", "version": "1" },
                    "prompt": { "id": "prompt", "version": "1" }
                }
            }
        }
    }))
    .unwrap();
    let compiled = SystemFile::Source(document)
        .prepare(&host.registry)
        .unwrap();
    let request = ManagedRunRequest {
        approval_mode: None,
        run_id: run_id.into(),
        thread_id: format!("thread-{run_id}"),
        system: "sse-test".into(),
        release: compiled.bundle.digest.clone(),
        program: "main".into(),
        input: Some(serde_json::from_value(json!({"text": "hello", "attachments": []})).unwrap()),
        parameters: None,
    };
    host.supervisor
        .submit_managed(request, &compiled)
        .await
        .unwrap();
    (dir, host, token)
}

#[tokio::test]
async fn queued_mailbox_uses_accepted_agent_identity_not_program_alias() {
    let (_dir, host, _) = test_host_with_run("mail-before-worker").await;
    let store = host.runtime_queries();
    assert!(
        store
            .execution_record("mail-before-worker")
            .await
            .unwrap()
            .is_none()
    );
    let managed = managed(store, "mail-before-worker").await.unwrap();
    assert_eq!(managed.request.program, "main");
    let address = root_input_address(store, "mail-before-worker", None, None)
        .await
        .unwrap();
    assert_eq!(address.agent, "runtime-main");
    assert_eq!(address.thread_id, "thread-mail-before-worker");
    assert_eq!(address.root_run_id, "mail-before-worker");
    assert_eq!(address.run_id, address.root_run_id);
}

#[test]
fn short_id_validation_and_determinism() {
    let req = ApprovalRequest {
        run_id: "r1".into(),
        thread_id: "t1".into(),
        step: 1,
        call: ToolCall {
            id: "c1".into(),
            name: "read".into(),
            arguments: json!({"x": 1}),
        },
        policy_id: None,
    };
    let id1 = approval_short_id(&req).unwrap();
    let id2 = approval_short_id(&req).unwrap();
    assert_eq!(id1, id2);
    assert!(valid_short_id(&id1, "apr"));
    assert!(!valid_short_id(&id1, "hum"));
    assert!(!valid_short_id("apr_ZZZZZZZZZZZZZZZZ", "apr"));
    assert!(!valid_short_id("apr_1234", "apr"));
}

#[test]
fn run_stream_limiter_enforces_per_run_and_global_limits_and_cleans_up() {
    let limiter = Arc::new(RunStreamLimiter::new(5, 2));
    let p1 = limiter.try_acquire("run-a").unwrap();
    let p2 = limiter.try_acquire("run-a").unwrap();
    let err = limiter.try_acquire("run-a").err().unwrap();
    assert_eq!(
        err.into_response().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );

    let p3 = limiter.try_acquire("run-b").unwrap();
    let p4 = limiter.try_acquire("run-b").unwrap();
    let p5 = limiter.try_acquire("run-c").unwrap();
    let global_err = limiter.try_acquire("run-d").err().unwrap();
    assert_eq!(
        global_err.into_response().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );

    drop(p1);
    let p6 = limiter.try_acquire("run-a").unwrap();
    drop((p2, p3, p4, p5, p6));

    let counts = limiter.state.lock().unwrap();
    assert_eq!(counts.total, 0);
    assert!(counts.per_run.is_empty());
}

#[tokio::test]
async fn run_stream_http_rejects_excess_connections_and_respects_max_lifetime() {
    let (_dir, host, token) = test_host_with_run("sse-cap-run").await;

    let limiter = Arc::new(RunStreamLimiter::new(4, 1));
    let permit = limiter.try_acquire("sse-cap-run").unwrap();
    assert!(limiter.try_acquire("sse-cap-run").is_err());
    let page: EventPage = serde_json::from_value(json!({})).unwrap();
    let response = build_run_stream(
        host.clone(),
        "sse-cap-run".into(),
        page,
        0,
        permit,
        Duration::from_millis(80),
    )
    .unwrap()
    .into_response();
    let mut body = response.into_body().into_data_stream();
    let ended = tokio::time::timeout(Duration::from_secs(2), body.next())
        .await
        .expect("stream must close after max_lifetime");
    assert!(ended.is_none());
    drop(body);
    assert!(
        limiter.try_acquire("sse-cap-run").is_ok(),
        "permit must be released after max_lifetime expiry"
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let stop = tokio_util::sync::CancellationToken::new();
    let shutdown = stop.clone();
    let router = host.router();
    let server = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async move { shutdown.cancelled().await })
            .await
            .unwrap();
    });

    let client = reqwest::Client::new();
    let mut open_streams = Vec::new();
    for _ in 0..MAX_STREAMS_PER_RUN {
        let resp = client
            .get(format!("{url}/api/v1/runs/sse-cap-run/stream"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        open_streams.push(resp);
    }

    let rejected = client
        .get(format!("{url}/api/v1/runs/sse-cap-run/stream"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::SERVICE_UNAVAILABLE);

    open_streams.pop();
    let reopened = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let resp = client
                .get(format!("{url}/api/v1/runs/sse-cap-run/stream"))
                .bearer_auth(&token)
                .send()
                .await
                .unwrap();
            if resp.status() == StatusCode::OK {
                break resp;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("dropping a stream must release a run SSE slot");
    assert_eq!(reopened.status(), StatusCode::OK);

    drop(reopened);
    drop(open_streams);
    host.shutdown();
    stop.cancel();
    server.await.unwrap();
}

#[test]
fn human_gate_short_id_distinguishes_parallel_targets_with_identical_requests() {
    let cmd_a = RunCommand::Human {
        target_run_id: "child-branch-a".into(),
        workflow_path: vec![],
        expected_request: json!({ "question": "proceed?" }),
        value: Value::Null,
    };
    let cmd_a_answered = RunCommand::Human {
        target_run_id: "child-branch-a".into(),
        workflow_path: vec![],
        expected_request: json!({ "question": "proceed?" }),
        value: json!(true),
    };
    let cmd_b = RunCommand::Human {
        target_run_id: "child-branch-b".into(),
        workflow_path: vec![],
        expected_request: json!({ "question": "proceed?" }),
        value: Value::Null,
    };

    let id_a = human_gate_short_id_from_command("root-run", &cmd_a).unwrap();
    let id_a_answered = human_gate_short_id_from_command("root-run", &cmd_a_answered).unwrap();
    let id_b = human_gate_short_id_from_command("root-run", &cmd_b).unwrap();

    assert!(valid_short_id(&id_a, "hum"), "{id_a}");
    assert!(valid_short_id(&id_b, "hum"), "{id_b}");
    assert_eq!(
        id_a, id_a_answered,
        "answered replay command must hash to the same hum_* short ID"
    );
    assert_ne!(
        id_a, id_b,
        "distinct target_run_id branches with identical request must produce distinct hum_* IDs"
    );
}
