use super::*;
use nofy_agent_runtime::durable::transport::inspect_snapshot;
#[path = "runtime_history/continuity.rs"]
mod continuity;
fn source(directory: &std::path::Path) -> Value {
    let mut value = example_system("runtime-history-system.json");
    value["modules"][1]["config"]["backend"]["directory"] = json!(directory);
    value
}
fn selection(release: &str, reverse: bool) -> Value {
    json!({"scope":"instance-runtime","target":{"system":"runtime-history","release":release,"module":{"id":if reverse{"default-history"}else{"external-history"},"version":"1"}}})
}
fn submission(release: &str, id: &str) -> Value {
    json!({"run_id":id,"thread_id":id,"system":"runtime-history","release":release,"program":"compute"})
}
/// The run record closes in a write after the execution result is visible.
/// `outcome` returns in between; this waits for the settled view, so a view read
/// after a storage move is compared with one that cannot be a step older.
async fn closed(server: &Serving, id: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let view = outcome(server, id).await;
            if view["job_status"] == "closed" {
                return view;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap()
}
fn command(id: &str, plan: &Value) -> Value {
    json!({"command_id":id,"fingerprint":plan["fingerprint"]})
}
async fn plan(server: &Serving, release: &str, reverse: bool) -> Value {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let (status, value) = request(
                server,
                reqwest::Method::POST,
                "/api/v1/resources/inspect",
                ADMIN,
                json!({
                    "kind": "runtime_storage",
                    "action": "plan",
                    "params": selection(release, reverse)
                }),
            )
            .await;
            if status == 200 {
                return value;
            }
            assert_eq!(status, 503, "{value}");
            assert_eq!(value["error"]["code"], "busy", "{value}");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap()
}
async fn prepare(server: &Serving, release: &str, reverse: bool, id: &str, plan: &Value) -> Value {
    let mut payload = selection(release, reverse);
    payload["command_id"] = json!(id);
    payload["fingerprint"] = plan["fingerprint"].clone();
    let body = json!({
        "kind": "runtime_storage",
        "action": "prepare",
        "payload": payload
    });
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let (status, value) = request(
                server,
                reqwest::Method::POST,
                "/api/v1/resources/apply",
                ADMIN,
                body.clone(),
            )
            .await;
            if status == 200 {
                return value;
            }
            assert_eq!(status, 503, "{value}");
            assert_eq!(value["error"]["code"], "busy", "{value}");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap()
}
async fn current(server: &Serving) -> Value {
    let (status, value) = request(
        server,
        reqwest::Method::POST,
        "/api/v1/resources/inspect",
        ADMIN,
        json!({"kind": "runtime_storage", "action": "status"}),
    )
    .await;
    assert_eq!(status, 200, "{value}");
    value
}
fn start(host: &KernelHost) -> (CancellationToken, tokio::task::JoinHandle<()>) {
    let stop = CancellationToken::new();
    let signal = stop.clone();
    let host = host.clone();
    (
        stop,
        tokio::spawn(async move { host.run_worker(signal, 2).await.unwrap() }),
    )
}
#[tokio::test]
async fn whole_instance_migration_preserves_real_runs_budgets_queue_and_latest_reverse_data() {
    let dir = nofy_test_support::canonical_tempdir().unwrap();
    let host = host(&dir.path().join("host"), Arc::new(AtomicUsize::new(0))).await;
    let other = host.store().unwrap().clone();
    let server = serve(host.router()).await;
    let doc = source(&dir.path().join("external"));
    let release = publish_doc(&server, doc).await["release"]
        .as_str()
        .unwrap()
        .to_owned();
    post(
        &server,
        "/api/v1/runs",
        submission(&release, "queued-original"),
    )
    .await;
    let origin = host.store().unwrap().path().unwrap();
    let original = inspect_snapshot(&origin).unwrap();
    let identity = host.store().unwrap().logical_identity().to_owned();
    let first = plan(&server, &release, false).await;
    assert_eq!(first["inventory"], json!(original));
    let ready = prepare(&server, &release, false, "move", &first).await;
    assert_eq!(ready["phase"], "prepared");
    assert_eq!(current(&server).await["writable"], false);
    // The already-admitted original command has a durable receipt; its exact
    // replay is observation, not a new mutation during the prepared cut.
    let replay = request(
        &server,
        reqwest::Method::POST,
        "/api/v1/runs",
        ADMIN,
        submission(&release, "queued-original"),
    )
    .await;
    assert_eq!(replay.0, 200, "{}", replay.1);
    assert_eq!(replay.1["created"], false);
    assert_eq!(replay.1["run_id"], "queued-original");
    let rejected = request(
        &server,
        reqwest::Method::POST,
        "/api/v1/runs",
        ADMIN,
        submission(&release, "blocked"),
    )
    .await;
    assert_eq!(rejected.0, 409, "{}", rejected.1);
    assert_eq!(rejected.1["error"]["code"], "runtime_conflict");
    assert_eq!(
        rejected.1["error"]["details"]["kind"],
        "placement_read_only"
    );
    assert_eq!(rejected.1["error"]["details"]["backend"], "sqlite");
    assert_eq!(rejected.1["error"]["details"]["phase"], "operation");
    assert_eq!(rejected.1["error"]["details"]["native_code"], "8");
    assert!(
        host.store()
            .unwrap()
            .managed_run("blocked")
            .await
            .unwrap()
            .is_none()
    );
    let moved = post(
        &server,
        "/api/v1/resources/apply",
        json!({
            "kind": "runtime_storage",
            "action": "apply",
            "payload": command("move", &first)
        }),
    )
    .await;
    assert_eq!(moved["phase"], "completed");
    let external = host.store().unwrap().path().unwrap();
    assert_ne!(external, origin);
    assert_eq!(other.path().unwrap(), external);
    assert_eq!(host.store().unwrap().logical_identity(), identity);
    assert_eq!(inspect_snapshot(&external).unwrap(), original);
    let (stop, worker) = start(&host);
    let finished = closed(&server, "queued-original").await;
    assert_eq!(finished["status"], "completed");
    let budget = rusqlite::Connection::open(&external)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM agent_runtime_budget_roots", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap();
    assert!(budget > 0);
    let latest = plan(&server, &release, true).await;
    prepare(&server, &release, true, "reverse", &latest).await;
    post(
        &server,
        "/api/v1/resources/apply",
        json!({
            "kind": "runtime_storage",
            "action": "apply",
            "payload": command("reverse", &latest)
        }),
    )
    .await;
    let returned = host.store().unwrap().path().unwrap();
    assert_ne!(returned, origin);
    assert_ne!(returned, external);
    assert_eq!(
        json!(inspect_snapshot(&returned).unwrap()),
        latest["inventory"]
    );
    assert_eq!(
        request(
            &server,
            reqwest::Method::GET,
            "/api/v1/runs/queued-original?view=result",
            ADMIN,
            Value::Null
        )
        .await
        .1,
        finished
    );
    post(
        &server,
        "/api/v1/runs",
        submission(&release, "after-reverse"),
    )
    .await;
    assert_eq!(
        outcome(&server, "after-reverse").await["status"],
        "completed"
    );
    assert_eq!(
        post(
            &server,
            "/api/v1/resources/apply",
            json!({
                "kind": "runtime_storage",
                "action": "apply",
                "payload": command("move", &first)
            })
        )
        .await,
        moved
    );
    assert_eq!(current(&server).await["backend"]["id"], "default");
    let retired = rusqlite::Connection::open(&origin).unwrap();
    assert!(
        retired
            .execute(
                "INSERT INTO agent_runtime_leases VALUES('late','old',1,1)",
                []
            )
            .is_err()
    );
    stop.cancel();
    worker.await.unwrap();
}
#[tokio::test]
async fn scope_permissions_stale_plans_and_abort_are_explicit() {
    let dir = nofy_test_support::canonical_tempdir().unwrap();
    let host = unbound_host(&dir.path().join("host"), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(host.router()).await;
    let release = publish_doc(&server, source(&dir.path().join("external"))).await["release"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/resources/inspect",
            VIEW,
            json!({"kind": "runtime_storage", "action": "status"})
        )
        .await
        .0,
        403
    );
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/resources/inspect",
            VIEW,
            json!({
                "kind": "runtime_storage",
                "action": "plan",
                "params": selection(&release, false)
            })
        )
        .await
        .0,
        403
    );
    let mut wrong = selection(&release, false);
    wrong["scope"] = json!("agent");
    assert_eq!(
        request(
            &server,
            reqwest::Method::POST,
            "/api/v1/resources/inspect",
            ADMIN,
            json!({
                "kind": "runtime_storage",
                "action": "plan",
                "params": wrong
            })
        )
        .await
        .0,
        422
    );
    let first = plan(&server, &release, false).await;
    let lease = host
        .store()
        .unwrap()
        .acquire("change", "worker", Duration::from_secs(1))
        .await
        .unwrap();
    host.store().unwrap().release(&lease).await.unwrap();
    let mut stale = selection(&release, false);
    stale["command_id"] = json!("stale");
    stale["fingerprint"] = first["fingerprint"].clone();
    let (status, rejected) = request(
        &server,
        reqwest::Method::POST,
        "/api/v1/resources/apply",
        ADMIN,
        json!({
            "kind": "runtime_storage",
            "action": "prepare",
            "payload": stale.clone()
        }),
    )
    .await;
    assert_eq!(status, 409, "{rejected}");
    assert_eq!(rejected["error"]["code"], "conflict");
    assert_eq!(rejected["error"]["details"]["reason"], "stale_plan");
    let (status, _) = request(
        &server,
        reqwest::Method::POST,
        "/api/v1/resources/inspect",
        ADMIN,
        json!({
            "kind": "runtime_storage",
            "action": "transfer",
            "id": "stale"
        }),
    )
    .await;
    assert_eq!(status, 404);
    assert_eq!(current(&server).await["writable"], true);
    let fresh = plan(&server, &release, false).await;
    assert_ne!(fresh["fingerprint"], first["fingerprint"]);
    prepare(&server, &release, false, "stale", &fresh).await;
    let (status, reused) = request(
        &server,
        reqwest::Method::POST,
        "/api/v1/resources/apply",
        ADMIN,
        json!({
            "kind": "runtime_storage",
            "action": "prepare",
            "payload": stale
        }),
    )
    .await;
    assert_eq!(status, 409, "{reused}");
    assert_eq!(reused["error"]["code"], "conflict");
    assert!(reused["error"]["details"].is_null());
    let receipt = post(
        &server,
        "/api/v1/resources/apply",
        json!({
            "kind": "runtime_storage",
            "action": "abort",
            "payload": command("stale", &fresh)
        }),
    )
    .await;
    assert_eq!(receipt["phase"], "aborted");
    assert_eq!(
        post(
            &server,
            "/api/v1/resources/apply",
            json!({
                "kind": "runtime_storage",
                "action": "apply",
                "payload": command("stale", &fresh)
            })
        )
        .await,
        receipt
    );
    assert_eq!(current(&server).await["writable"], true);
    assert_eq!(
        host.store().unwrap().path().unwrap(),
        dir.path().join("host/runtime.sqlite")
    );
}
#[tokio::test]
async fn conflicting_existing_grants_are_rejected_before_source_or_protection_changes() {
    let dir = nofy_test_support::canonical_tempdir().unwrap();
    let external = dir.path().join("external");
    std::fs::create_dir(&external).unwrap();
    let host = unbound_host(&dir.path().join("host"), Arc::new(AtomicUsize::new(0))).await;
    let server = serve(host.router()).await;
    let mut doc = source(&external);
    doc["modules"].as_array_mut().unwrap().push(json!({"reference":{"id":"files","version":"1"},"factory":"resource.directory","config":{"path":external,"access":"read_only"}}));
    let release = publish_doc(&server, doc).await["release"]
        .as_str()
        .unwrap()
        .to_owned();
    let before = current(&server).await;
    let rejected = request(
        &server,
        reqwest::Method::POST,
        "/api/v1/resources/inspect",
        ADMIN,
        json!({
            "kind": "runtime_storage",
            "action": "plan",
            "params": selection(&release, false)
        }),
    )
    .await;
    assert_eq!(rejected.0, 422, "{}", rejected.1);
    assert_eq!(current(&server).await, before);
    assert!(!external.join(".nofy-runtime-history").exists());
}
#[tokio::test]
async fn real_cli_recovers_prepared_read_only_store_then_replays_after_another_restart() {
    let dir = nofy_test_support::canonical_tempdir().unwrap();
    let doc = source(&dir.path().join("external"));
    let file = dir.path().join("system.json");
    std::fs::write(
        &file,
        serde_json::to_vec(&deployment_doc(doc.clone())).unwrap(),
    )
    .unwrap();
    let (server, mut child) = super::process::binary(dir.path(), &file).await;
    let release = publish_doc(&server, doc).await["release"]
        .as_str()
        .unwrap()
        .to_owned();
    post(&server, "/api/v1/runs", submission(&release, "before-exit")).await;
    let old = closed(&server, "before-exit").await;
    let first = plan(&server, &release, false).await;
    let ready = prepare(&server, &release, false, "durable", &first).await;
    child.kill().await.unwrap();
    child.wait().await.unwrap();
    drop(server);
    let (server, mut child) = super::process::binary(dir.path(), &file).await;
    assert_eq!(
        post(
            &server,
            "/api/v1/resources/inspect",
            json!({
                "kind": "runtime_storage",
                "action": "transfer",
                "id": "durable"
            })
        )
        .await,
        ready
    );
    assert_eq!(
        request(
            &server,
            reqwest::Method::GET,
            "/api/v1/runs/before-exit?view=result",
            ADMIN,
            Value::Null
        )
        .await
        .1,
        old
    );
    let moved = post(
        &server,
        "/api/v1/resources/apply",
        json!({
            "kind": "runtime_storage",
            "action": "apply",
            "payload": command("durable", &first)
        }),
    )
    .await;
    post(&server, "/api/v1/runs", submission(&release, "after-exit")).await;
    assert_eq!(outcome(&server, "after-exit").await["status"], "completed");
    child.kill().await.unwrap();
    child.wait().await.unwrap();
    drop(server);
    let (server, mut child) = super::process::binary(dir.path(), &file).await;
    assert_eq!(
        post(
            &server,
            "/api/v1/resources/apply",
            json!({
                "kind": "runtime_storage",
                "action": "apply",
                "payload": command("durable", &first)
            })
        )
        .await,
        moved
    );
    assert_eq!(
        request(
            &server,
            reqwest::Method::GET,
            "/api/v1/runs/before-exit?view=result",
            ADMIN,
            Value::Null
        )
        .await
        .1,
        old
    );
    child.kill().await.unwrap();
    child.wait().await.unwrap();
}
