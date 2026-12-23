use super::*;
use nofy_agent_runtime::{
    Checkpointer,
    governance::{BudgetScope, BudgetStore},
    registry::{ModuleInstance, ModuleRef},
    system::content_digest,
};

#[derive(Clone, Default)]
struct Wire {
    requests: Arc<Mutex<Vec<Value>>>,
    entered: Arc<tokio::sync::Notify>,
    gate: CancellationToken,
    effects: Arc<AtomicUsize>,
}
async fn fixture(wire: &Wire) -> Serving {
    let primary = wire.clone();
    let effects = wire.effects.clone();
    serve(Router::new().route("/v1/chat/completions",route_post(move|Json(body):Json<Value>|{
        let wire=primary.clone();async move {
            let first={let mut requests=wire.requests.lock().unwrap();requests.push(body.clone());requests.len()==1};
            let events=if first{
                wire.entered.notify_one();wire.gate.cancelled().await;
                nofy_test_support::sse::chat_completions_reasoning_then_tool_call_events("","effect-once","effect","{}","local-model").into_iter().map(|frame|axum::response::sse::Event::default().data(frame.data)).collect()
            }else{
                assert!(body["messages"].to_string().contains("canonical history"),"{body}");
                nofy_test_support::sse::chat_completion_events_exact("history-verified","local-model")
            };
            Sse::new(futures::stream::iter(events.into_iter().map(Ok::<_,Infallible>)))
        }
    })).route("/service/effect",route_post(move||{let effects=effects.clone();async move{effects.fetch_add(1,Ordering::SeqCst);Json(json!({"done":true}))}}))).await
}
fn document(url: &str) -> Value {
    let mut doc = source();
    config(&mut doc, "provider")["base_url"] = json!(format!("{url}/v1/"));
    config(&mut doc, "provider")["models"] = json!(["local-model"]);
    config(&mut doc, "model")["model"] = json!("local-model");
    let r = |id: &str| json!({"id":id,"version":"1"});
    doc["modules"].as_array_mut().unwrap().extend([
        json!({"reference":r("effect-connection"),"factory":"resource.http","config":{"base_url":format!("{url}/service/"),"methods":["POST"]}}),
        json!({"reference":r("effect"),"factory":"tool.http_connected","config":{"contract":{"name":"effect"},"path":"effect","method":"POST"},"dependencies":{"connection":r("effect-connection")}})
    ]);
    doc["programs"]["chat"]["definition"]["tool_packs"]
        .as_array_mut()
        .unwrap()
        .push(r("effect"));
    doc
}

#[tokio::test]
async fn settled_root_transfers_memory_and_rolls_back_while_in_flight_is_blocked() {
    for rollback in [false, true] {
        let wire = Wire::default();
        let remote = fixture(&wire).await;
        let dir = nofy_test_support::canonical_tempdir().unwrap();
        let host = host(dir.path(), Arc::new(AtomicUsize::new(0))).await;
        let server = serve(host.router()).await;
        let original = document(&remote.url);
        let compiled = host
            .control()
            .prepare(serde_json::from_value(original.clone()).unwrap())
            .unwrap();
        let resolved = compiled
            .registry()
            .resolve(&[ModuleRef::new("quota", "1")])
            .unwrap();
        let ModuleInstance::Governance(profile) =
            &resolved.instances[&ModuleRef::new("quota", "1")]
        else {
            panic!("quota")
        };
        let scope = BudgetScope {
            root_run_id: "root".into(),
            identity: profile.identity().into(),
        };
        let release = publish_doc(&server, original.clone()).await["release"]
            .as_str()
            .unwrap()
            .to_owned();
        let (stop, worker) = start(&host);
        write(
            &server,
            &release,
            "fact",
            false,
            "The canonical history records a lunar launch.",
        )
        .await;
        let mut body = submission(&release, "root", "chat");
        body["text"] = json!("canonical history");
        body["attachments"] = json!([]);
        post(&server, "/api/v1/runs", body).await;
        tokio::time::timeout(Duration::from_secs(30), wire.entered.notified())
            .await
            .unwrap();
        // While the turn is in flight, memory transfer plan must be rejected.
        assert_eq!(
            request(
                &server,
                reqwest::Method::POST,
                "/api/v1/resources/inspect",
                ADMIN,
                json!({
                    "kind": "memory_transfer",
                    "action": "plan",
                    "params": selection(&release, false)
                })
            )
            .await
            .0,
            422
        );
        wire.gate.cancel();
        let finished = outcome(&server, "root").await;
        assert_eq!(completed_output(&finished), "history-verified");
        assert_eq!(wire.effects.load(Ordering::SeqCst), 1);
        assert_eq!(wire.requests.lock().unwrap().len(), 2);
        let budget = host
            .store()
            .unwrap()
            .inspect(&scope)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(budget.used.model_calls, 2);
        assert_eq!(budget.used.tool_calls, 1);

        let name = "memory-transfer-agent";
        let key = format!("{}:{name}root", name.len());
        let before = host.store().unwrap().load(&key).await.unwrap().unwrap();
        assert!(before.state.complete);

        let first = plan(&server, &release, false).await;
        prepare(&server, &release, false, "move-live", &first).await;
        apply(&server, "move-live", &first).await;
        if rollback {
            write(
                &server,
                &release,
                "after-switch",
                true,
                "The canonical history has a later observation.",
            )
            .await;
            let reverse = plan(&server, &release, true).await;
            prepare(&server, &release, true, "reverse-live", &reverse).await;
            apply(&server, "reverse-live", &reverse).await;
        }
        let after = host.store().unwrap().load(&key).await.unwrap().unwrap();
        assert_eq!(
            content_digest(&before.state).unwrap(),
            content_digest(&after.state).unwrap()
        );
        let items = listed(&server, &release, "after-live", !rollback).await;
        assert!(items.to_string().contains("lunar launch"));
        if rollback {
            assert!(items.to_string().contains("later observation"));
        }
        stop.cancel();
        worker.await.unwrap();
    }
}
