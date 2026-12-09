//! Real Rhai tools exercise persisted approvals without a model fixture.
use super::*;
fn r(id: &str) -> Value {
    json!({"id":id,"version":"1"})
}
fn document() -> Value {
    json!({"schema_version":1,"name":"permission-system","modules":[
        {"reference":r("approval"),"factory":"policy.approval","config":{}},
        {"reference":r("rules"),"factory":"policy.tool_rules","config":{"default":"deny","rules":[{"id":"named-read","category":"workspace.read","action":"ask","tools":["read_value"],"arguments_schema":{"type":"object","required":["value"],"properties":{"value":{"type":"integer","minimum":0,"maximum":10}},"additionalProperties":false}}]},"dependencies":{"approval":r("approval")}},
        {"reference":r("tool"),"factory":"tool.rhai","config":{"contract":{"name":"read_value","input_schema":{"type":"object","required":["value"],"properties":{"value":{"type":"integer"}}}},"source":"#{value:args.value + 1}"}}
    ],"required_policies":[r("rules")],"programs":{"read":{"kind":"tool","definition":{"name":"read","tool_packs":[r("tool")]},"call":{"id":"read","name":"read_value","arguments":{"value":1}}}}})
}
fn worker(kernel: &KernelHost) -> (CancellationToken, tokio::task::JoinHandle<()>) {
    let stop = CancellationToken::new();
    let signal = stop.clone();
    let kernel = kernel.clone();
    (
        stop,
        tokio::spawn(async move { kernel.run_worker(signal, 2).await.unwrap() }),
    )
}
async fn submit(server: &Serving, release: &Value, run: &str, thread: &str, value: u64) -> Value {
    post(server,"/api/v1/runs",json!({"run_id":run,"thread_id":thread,"system":"permission-system","release":release,"program":"read","parameters":{"value":value}})).await;
    outcome(server, run).await
}
async fn approve(server: &Serving, run: &str, scope: &str) -> Value {
    let rec = recovery(server, run).await;
    let approval = &rec["approvals"][0];
    assert!(approval["policy_id"].as_str().is_some());
    let approval_id = approval["approval_id"].as_str().unwrap().to_owned();
    control(
        server,
        run,
        json!({"action":"approve","approval_id":approval_id,"allow":true,"scope":scope,"continue_run":false}),
    )
    .await;
    control(
        server,
        run,
        json!({"action":"resume","idempotency_key":format!("resume-{run}")}),
    )
    .await;
    action_result(server, run, &format!("resume-{run}")).await
}
#[tokio::test]
async fn remembered_thread_rule_survives_restart_is_bounded_and_exactly_revocable() {
    let directory = tempfile::tempdir().unwrap();
    let kernel = host(directory.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(kernel.router()).await;
    let release = json!(import_value(&server, document()).await);
    let (stop, worker) = self::worker(&kernel);
    assert_eq!(
        submit(&server, &release, "first", "same-thread", 1).await["status"],
        "paused"
    );
    let accepted = approve(&server, "first", "workspace").await;
    assert!(accepted["error"].is_null(), "{accepted}");
    assert_eq!(
        submit(&server, &release, "second", "same-thread", 1).await["status"],
        "completed"
    );
    let outside = submit(&server, &release, "outside", "outside-thread", 99).await;
    assert_eq!(outside["status"], "completed");
    assert!(
        outside
            .to_string()
            .contains("outside the declared permission rules"),
        "{outside}"
    );
    assert_eq!(
        submit(&server, &release, "other", "other-thread", 3).await["status"],
        "paused"
    );
    let grants_resp = post(&server, "/api/v1/policy/inspect", json!({"mode": "grants"})).await;
    let grants = grants_resp["grants"].as_array().unwrap();
    assert_eq!(grants.len(), 1, "{grants_resp}");
    let grant = grants[0].clone();
    stop.cancel();
    worker.await.unwrap();
    drop(server);
    drop(kernel);
    let kernel = host(directory.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(kernel.router()).await;
    let (stop, worker) = self::worker(&kernel);
    assert_eq!(
        submit(&server, &release, "after-restart", "same-thread", 1).await["status"],
        "completed"
    );
    let revoke = json!({"expected_revision":"0","idempotency_key":"revoke-original"});
    let path = format!(
        "/api/v1/policy/grants/{}/revoke",
        grant["grant_id"].as_str().unwrap()
    );
    let first = post(&server, &path, revoke.clone()).await;
    assert_eq!(first["active"], false);
    assert_eq!(post(&server, &path, revoke).await, first);
    assert_eq!(
        submit(&server, &release, "after-revoke", "same-thread", 1).await["status"],
        "paused"
    );
    stop.cancel();
    worker.await.unwrap();
}
#[tokio::test]
async fn remembered_policy_never_approves_another_policy_namespace() {
    let directory = tempfile::tempdir().unwrap();
    let kernel = host(directory.path(), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(kernel.router()).await;
    let mut source = document();
    let mut second = source["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["reference"]["id"] == "rules")
        .unwrap()
        .clone();
    second["reference"] = r("second-rules");
    source["modules"].as_array_mut().unwrap().push(second);
    source["required_policies"]
        .as_array_mut()
        .unwrap()
        .push(r("second-rules"));
    let release = json!(import_value(&server, source).await);
    let (stop, worker) = self::worker(&kernel);
    assert_eq!(
        submit(&server, &release, "double", "double-thread", 1).await["status"],
        "paused"
    );
    let mut identities = Vec::new();
    for (index, scope) in ["workspace", "once"].into_iter().enumerate() {
        let rec = recovery(&server, "double").await;
        let requests = rec["approvals"].as_array().unwrap();
        assert_eq!(requests.len(), 1, "{rec}");
        identities.push(requests[0]["policy_id"].clone());
        let approval_id = requests[0]["approval_id"].as_str().unwrap().to_owned();
        control(
            &server,
            "double",
            json!({"action":"approve","approval_id":approval_id,"allow":true,"scope":scope,"continue_run":false}),
        )
        .await;
        let id = format!("double-resume-{index}");
        control(
            &server,
            "double",
            json!({"action":"resume","idempotency_key":id}),
        )
        .await;
        let action = action_result(&server, "double", &id).await;
        assert!(action["error"].is_null(), "{action}");
        if index == 0 {
            assert_eq!(outcome(&server, "double").await["status"], "paused");
        }
    }
    assert_ne!(identities[0], identities[1]);
    assert_eq!(outcome(&server, "double").await["status"], "completed");
    assert_eq!(
        submit(&server, &release, "double-next", "double-thread", 1).await["status"],
        "paused"
    );
    let pending = recovery(&server, "double-next").await["approvals"].clone();
    assert_eq!(pending[0]["policy_id"], identities[1]);
    stop.cancel();
    worker.await.unwrap();
}
