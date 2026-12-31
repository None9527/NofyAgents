use super::*;

/// Real SDK/Host admission path, without platform-specific process code or a
/// paid model. The actual primitive is deliberately not resumable.
struct Effect(Arc<SdkScriptEvidence>, Option<Arc<tokio::sync::Notify>>);
#[async_trait::async_trait]
impl ToolDispatch for Effect {
    async fn call(
        &self,
        id: ToolId,
        args: Value,
        context: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        self.0.attached_calls.lock().unwrap().push(args.clone());
        if args["argv"][0] == "B"
            && let Some(release) = &self.1
        {
            let run = context.get::<RunContext>().unwrap();
            tokio::select! {
                _ = release.notified() => {},
                _ = run.cancel.cancelled() => {
                    // This fixture owns the actual activity and has observed
                    // its stop. Unlike a lost transport it can settle exactly.
                    return terminal_only(Ok(TypedToolOutput::from_value(
                        id, json!({"ok":false,"error":{"effect":"partial","code":"process_cancelled"},"argv":args["argv"]}),
                    )));
                }
            }
        }
        terminal_only(Ok(TypedToolOutput::from_value(
            id,
            json!({"ok":true,"exit_code":0,"argv":args["argv"]}),
        )))
    }
}

struct Main(Arc<SdkScriptEvidence>, bool, bool);
#[async_trait::async_trait]
impl Model for Main {
    async fn complete(
        &self,
        request: ModelRequest,
        _: &RunContext,
    ) -> Result<ModelResponse, RuntimeError> {
        for msg in &request.messages {
            if let Message::Tool {
                call_id, content, ..
            } = msg
            {
                self.0
                    .results
                    .lock()
                    .unwrap()
                    .insert(call_id.clone(), content.clone());
            }
        }
        if self.2 {
            if tool_result(&request, "start_observe").is_none() {
                return Ok(tool_call(
                    "start_observe",
                    "nofy_run_start",
                    json!({"scope":"attached","tool":"run_command","run_id":"B","arguments":{"argv":["B"]}}),
                ));
            }
            if tool_result(&request, "wait_cancelled").is_none() {
                return Ok(ModelResponse {
                    tool_calls: [
                        (
                            "observe_window",
                            "nofy_run_wait",
                            json!({"run_id":"B","timeout_ms":1200}),
                        ),
                        ("inspect_active", "nofy_run_inspect", json!({"run_id":"B"})),
                        ("list_active", "nofy_run_list", json!({})),
                        (
                            "foreign_list",
                            "nofy_run_list",
                            json!({"session_id":"not-owned"}),
                        ),
                        (
                            "cancel_active",
                            "nofy_run_control",
                            json!({"run_id":"B","action":"cancel"}),
                        ),
                        (
                            "wait_cancelled",
                            "nofy_run_wait",
                            json!({"run_id":"B","timeout_ms":5000}),
                        ),
                        (
                            "denied_operator",
                            "nofy_run_control",
                            json!({"run_id":"B","action":"approve","allow":true}),
                        ),
                    ]
                    .into_iter()
                    .map(|(id, name, arguments)| ToolCall {
                        id: id.into(),
                        name: name.into(),
                        arguments,
                    })
                    .collect(),
                    ..Default::default()
                });
            }
            return Ok(ModelResponse {
                output: "verified".into(),
                ..Default::default()
            });
        }
        let steps = if self.1 {
            vec![
                (
                    "start_a",
                    "nofy_run_start",
                    json!({"scope":"attached","tool":"run_command","run_id":"A","arguments":{"argv":["A"]}}),
                ),
                (
                    "start_b",
                    "nofy_run_start",
                    json!({"scope":"attached","tool":"run_command","run_id":"B","arguments":{"argv":["B"]}}),
                ),
                (
                    "wait_a",
                    "nofy_run_wait",
                    json!({"run_id":"A","timeout_ms":30000}),
                ),
                (
                    "wait_b",
                    "nofy_run_wait",
                    json!({"run_id":"B","timeout_ms":30000}),
                ),
            ]
        } else {
            vec![
                ("targets", "nofy_run_list", json!({"targets":true})),
                (
                    "hidden",
                    "nofy_run_start",
                    json!({"scope":"attached","tool":"hidden_primitive","run_id":"hidden","arguments":{"argv":["okay"]}}),
                ),
                (
                    "deny_start",
                    "nofy_run_start",
                    json!({"scope":"attached","tool":"run_command","run_id":"forbidden","arguments":{"argv":["forbidden"]}}),
                ),
                (
                    "deny_wait",
                    "nofy_run_wait",
                    json!({"run_id":"forbidden","timeout_ms":5000}),
                ),
                (
                    "start",
                    "nofy_run_start",
                    json!({"scope":"attached","tool":"run_command","run_id":"actual","arguments":{"argv":["okay"]}}),
                ),
                (
                    "poll",
                    "nofy_run_wait",
                    json!({"run_id":"actual","timeout_ms":0}),
                ),
                (
                    "model_may_not_approve",
                    "nofy_run_control",
                    json!({"run_id":"actual","action":"approve","approval_id":"apr_0000000000000000","allow":true}),
                ),
                (
                    "wait",
                    "nofy_run_wait",
                    json!({"run_id":"actual","timeout_ms":30000}),
                ),
            ]
        };
        for (id, name, args) in steps {
            if tool_result(&request, id).is_none() {
                return Ok(tool_call(id, name, args));
            }
        }
        Ok(ModelResponse {
            output: "verified".into(),
            ..Default::default()
        })
    }
}

struct FixtureFactory {
    model: bool,
    evidence: Arc<SdkScriptEvidence>,
    block_b: Option<Arc<tokio::sync::Notify>>,
    observe_cancel: bool,
}
impl ModuleFactory for FixtureFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            factory: if self.model {
                "host.attached_primitive_model"
            } else {
                "host.attached_primitive_tools"
            }
            .into(),
            revision: "1".into(),
            kind: if self.model {
                ModuleKind::Model
            } else {
                ModuleKind::ToolPack
            },
            config_schema: json!({"type":"object","additionalProperties":false}),
            input_schema: None,
            output_schema: None,
            dependencies: BTreeMap::new(),
            required_capabilities: Default::default(),
        }
    }
    fn build(
        &self,
        _: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, RuntimeError> {
        if self.model {
            return Ok(ModuleInstance::Model(Arc::new(Main(
                self.evidence.clone(),
                self.block_b.is_some(),
                self.observe_cancel,
            ))));
        }
        let mut pack = ToolCatalog::new();
        for name in ["run_command", "hidden_primitive"] {
            pack.insert(ToolEntry{
                definition:ToolDefinition::function(name,Some("primitive fixture"),json!({"type":"object","additionalProperties":false,"required":["argv"],"properties":{"argv":{"type":"array","minItems":1,"items":{"type":"string"}}}})),
                dispatch:Arc::new(Effect(self.evidence.clone(), self.block_b.clone())),
            })?;
        }
        Ok(ModuleInstance::ToolPack(pack))
    }
}

fn declaration() -> Value {
    let r = |id: &str| json!({"id":id,"version":"1"});
    json!({
        "schema_version":1,"name":"attached-sdk",
        "required_policies":[r("scope"),r("argv"),r("effect")],
        "required_governance":[r("quota")],
        "modules":[
            {"reference":r("model"),"factory":"host.attached_primitive_model","config":{}},
            {"reference":r("prompt"),"factory":"prompt.static","config":{"text":"verify"}},
            {"reference":r("tools"),"factory":"host.attached_primitive_tools","config":{}},
            {"reference":r("sdk"),"factory":"tool.kernel_sdk","config":{
                "allow_operations":["run.list","run.start","run.wait","run.inspect","run.control"],
                "attached_targets":["run_command","hidden_primitive"]
            }},
            {"reference":r("scope"),"factory":"policy.tool_scope","config":{"allowed":["nofy_run_list","nofy_run_start","nofy_run_wait","nofy_run_inspect","nofy_run_control","run_command"]}},
            {"reference":r("argv"),"factory":"policy.tool_rules","config":{"default":"allow","unknown_command":"deny","rules":[{"id":"deny-argv","action":"deny","tools":["run_command"],"category":"command","command":{"pointer":"/argv","prefixes":[["forbidden"]]}}]}},
            {"reference":r("ledger"),"factory":"resource.budget","config":{}},
            {"reference":r("quota"),"factory":"governance.budget","config":{"limits":{"max_concurrent_operations":1}},"dependencies":{"budget":r("ledger")}},
            {"reference":r("approval"),"factory":"policy.approval","config":{}},
            {"reference":r("effect"),"factory":"policy.on_tools","config":{"tools":["run_command"]},"dependencies":{"policy":r("approval")}}
        ],
        "programs":{"main":{"kind":"agent","definition":{
            "name":"main","model":r("model"),"prompt":r("prompt"),"tool_packs":[r("sdk"),r("tools")],
            "settings":{"attached_tool_programs":["run_command","hidden_primitive"]}
        }}}
    })
}

#[tokio::test]
async fn attached_primitive_sdk_waits_live_for_exact_operator_continue_and_keeps_denials_recoverable()
 {
    let dir = private_tempdir();
    let evidence = Arc::new(SdkScriptEvidence::default());
    let mut registry = native::registry(Arc::new(NoCredentials)).unwrap();
    for model in [false, true] {
        registry
            .register_factory(Arc::new(FixtureFactory {
                model,
                evidence: evidence.clone(),
                block_b: None,
                observe_cancel: false,
            }))
            .unwrap();
    }
    let kernel = ServerBuilder::new(dir.path(), auth())
        .with_registry(registry)
        .build()
        .await
        .unwrap();
    let server = serve(kernel.router()).await;
    let stop = CancellationToken::new();
    let worker = tokio::spawn({
        let stop = stop.clone();
        let kernel = kernel.clone();
        async move { kernel.run_worker(stop, 2).await.unwrap() }
    });
    let doc = declaration();
    let (status, deployed) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/releases/deploy",
        json!({"source":{"document":doc},"mode":"activate"}),
    )
    .await;
    assert_eq!(status, 200, "{deployed}");
    let (status, started) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/sessions/send",
        json!({"system":"attached-sdk","program":"main","text":"verify"}),
    )
    .await;
    assert!(matches!(status, 200 | 202), "{started}");
    let id = started["run_id"].as_str().unwrap();
    let approval = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let (status, recovery) = req(
                &server,
                reqwest::Method::GET,
                &format!("/api/v1/runs/{id}?view=recovery"),
                Value::Null,
            )
            .await;
            assert_eq!(status, 200, "{recovery}");
            let approvals = recovery["approvals"].as_array().unwrap();
            if let Some(approval) = approvals
                .iter()
                .find(|a| a["call"]["name"] == "run_command")
                && evidence
                    .results
                    .lock()
                    .unwrap()
                    .contains_key("model_may_not_approve")
            {
                assert_eq!(approval["call"]["arguments"]["argv"], json!(["okay"]));
                break approval.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let approval = match approval {
        Ok(value) => value,
        Err(_) => {
            let (_, recovery) = req(
                &server,
                reqwest::Method::GET,
                &format!("/api/v1/runs/{id}?view=recovery"),
                Value::Null,
            )
            .await;
            let (_, result) = req(
                &server,
                reqwest::Method::GET,
                &format!("/api/v1/runs/{id}?view=result"),
                Value::Null,
            )
            .await;
            panic!(
                "approval timeout: recovery={recovery}, result={result}, model={:?}",
                evidence.results.lock().unwrap()
            );
        }
    };
    assert!(evidence.attached_calls.lock().unwrap().is_empty());
    let (status, live) = req(
        &server,
        reqwest::Method::GET,
        &format!("/api/v1/runs/{id}?view=result"),
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{live}");
    assert_eq!(live["status"], "running", "{live}");
    let waiting = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let row = kernel
                .runtime_queries()
                .budget_page("", 64)
                .await
                .unwrap()
                .ledgers
                .into_iter()
                .find(|row| row.spec.scope.root_run_id == id)
                .unwrap();
            if row.reserved.tool_calls == 1
                && row.active_operations == 0
                && row.active_children == 1
            {
                break row;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(waiting.used.tool_calls, 7);
    assert_eq!(waiting.reserved.tool_calls, 1); // real logical wait receipt
    assert_eq!(waiting.active_operations, 0); // no contention with the primitive
    let gate = approval["approval_id"].as_str().unwrap();
    for continue_run in [false, true] {
        let (status, decision) = req(
            &server,
            reqwest::Method::POST,
            &format!("/api/v1/runs/{id}/control"),
            json!({"action":"approve","approval_id":gate,"allow":true,"continue_run":continue_run}),
        )
        .await;
        assert_eq!(status, 200, "{decision}");
        if !continue_run {
            // The work stream observes the record-only decision; it is not
            // authorization to continue this live child until explicit wake.
            tokio::time::sleep(Duration::from_millis(1250)).await;
            assert!(evidence.attached_calls.lock().unwrap().is_empty());
        }
    }
    let done = wait_run_result(&server, id).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["outcome"]["output"], "verified", "{done}");
    let budget = kernel
        .runtime_queries()
        .budget_page("", 64)
        .await
        .unwrap()
        .ledgers
        .into_iter()
        .find(|row| row.spec.scope.root_run_id == id)
        .unwrap();
    assert_eq!(budget.used.tool_calls, 9);
    assert_eq!(budget.reserved.tool_calls, 0);
    assert_eq!(budget.active_operations, 0);
    assert_eq!(budget.active_children, 0);
    {
        let results = evidence.results.lock().unwrap();
        let targets = unwrap_tool_ok(&results["targets"]);
        assert_eq!(targets["attached"].as_array().unwrap().len(), 1);
        assert_eq!(targets["attached"][0]["tool"], "run_command");
        assert!(
            results["hidden"]
                .to_string()
                .contains("attached_driver_unavailable")
        );
        let denied = unwrap_tool_ok(&results["deny_wait"]);
        assert_eq!(denied["status"], "failed", "{denied}");
        assert!(
            denied
                .to_string()
                .contains("denied by permission rule deny-argv")
        );
        assert_eq!(unwrap_tool_ok(&results["poll"])["status"], "running");
        assert!(
            results["model_may_not_approve"]
                .to_string()
                .contains("operator_only_control_action")
        );
        let settled = unwrap_tool_ok(&results["wait"]);
        assert_eq!(settled["status"], "completed", "{settled}");
        assert_eq!(
            settled["result"],
            json!({"ok":true,"exit_code":0,"argv":["okay"]})
        );
        assert_eq!(
            *evidence.attached_calls.lock().unwrap(),
            vec![json!({"argv":["okay"]})]
        );
    }
    stop.cancel();
    worker.await.unwrap();
}

async fn gate(server: &Serving, id: &str, name: &str, argv: &str) -> Value {
    let observed = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let (status, recovery) = req(
                server,
                reqwest::Method::GET,
                &format!("/api/v1/runs/{id}?view=recovery"),
                Value::Null,
            )
            .await;
            assert_eq!(status, 200, "{recovery}");
            if let Some(gate) = recovery["approvals"].as_array().unwrap().iter().find(|a| {
                a["call"]["name"] == name
                    && (a["call"]["arguments"]["argv"] == json!([argv])
                        || a["call"]["arguments"]["arguments"]["argv"] == json!([argv]))
            }) {
                return gate.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    match observed {
        Ok(gate) => gate,
        Err(_) => {
            let (_, recovery) = req(
                server,
                reqwest::Method::GET,
                &format!("/api/v1/runs/{id}?view=recovery"),
                Value::Null,
            )
            .await;
            let (_, result) = req(
                server,
                reqwest::Method::GET,
                &format!("/api/v1/runs/{id}?view=result"),
                Value::Null,
            )
            .await;
            panic!("missing {name}/{argv}: {recovery}; {result}");
        }
    }
}
async fn approve(server: &Serving, id: &str, approval: &Value) {
    let (status,decision)=req(server,reqwest::Method::POST,&format!("/api/v1/runs/{id}/control"),json!({"action":"approve","approval_id":approval["approval_id"],"allow":true,"continue_run":true})).await;
    assert_eq!(status, 200, "{decision}");
}

#[tokio::test]
async fn explicit_global_ask_holds_live_sibling_and_capacity_until_real_owner_releases() {
    let dir = private_tempdir();
    let evidence = Arc::new(SdkScriptEvidence::default());
    let release_b = Arc::new(tokio::sync::Notify::new());
    let mut registry = native::registry(Arc::new(NoCredentials)).unwrap();
    for model in [false, true] {
        registry
            .register_factory(Arc::new(FixtureFactory {
                model,
                evidence: evidence.clone(),
                block_b: Some(release_b.clone()),
                observe_cancel: false,
            }))
            .unwrap();
    }
    let kernel = ServerBuilder::new(dir.path(), auth())
        .with_registry(registry)
        .build()
        .await
        .unwrap();
    let server = serve(kernel.router()).await;
    let stop = CancellationToken::new();
    let worker = tokio::spawn({
        let stop = stop.clone();
        let kernel = kernel.clone();
        async move { kernel.run_worker(stop, 2).await.unwrap() }
    });
    let (status, deployed) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/releases/deploy",
        json!({"source":{"document":declaration()},"mode":"activate"}),
    )
    .await;
    assert_eq!(status, 200, "{deployed}");
    let (status, started) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/sessions/send",
        json!({"system":"attached-sdk","program":"main","text":"verify","approval_mode":"ask"}),
    )
    .await;
    assert!(matches!(status, 200 | 202), "{started}");
    let id = started["run_id"].as_str().unwrap();
    let a_outer = gate(&server, id, "nofy_run_start", "A").await;
    let first = wait_run_result(&server, id).await;
    assert_eq!(first["status"], "paused", "{first}"); // no active owner yet
    approve(&server, id, &a_outer).await;
    let a_inner = gate(&server, id, "run_command", "A").await;
    let b_outer = gate(&server, id, "nofy_run_start", "B").await;
    let (_, root) = req(
        &server,
        reqwest::Method::GET,
        &format!("/api/v1/runs/{id}?view=result"),
        Value::Null,
    )
    .await;
    assert_eq!(
        root["status"], "running",
        "the second gate must keep A's ownership live: {root}"
    );
    assert!(evidence.attached_calls.lock().unwrap().is_empty());
    // A remains unapproved; B can obtain actual physical capacity first.
    approve(&server, id, &b_outer).await;
    let b_inner = gate(&server, id, "run_command", "B").await;
    approve(&server, id, &b_inner).await;
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            if !evidence.attached_calls.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        *evidence.attached_calls.lock().unwrap(),
        vec![json!({"argv":["B"]})]
    );
    approve(&server, id, &a_inner).await;
    // B is holding the only physical slot. Its release is independent from A
    // and from the already-admitted passive Main wait.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        *evidence.attached_calls.lock().unwrap(),
        vec![json!({"argv":["B"]})]
    );
    let active = kernel
        .runtime_queries()
        .budget_page("", 64)
        .await
        .unwrap()
        .ledgers
        .into_iter()
        .find(|l| l.spec.scope.root_run_id == id)
        .unwrap();
    assert_eq!(active.active_operations, 1);
    assert_eq!(active.active_children, 2);
    release_b.notify_one();
    let done = wait_run_result(&server, id).await;
    assert_eq!(done["status"], "completed", "{done}");
    let budget = kernel
        .runtime_queries()
        .budget_page("", 64)
        .await
        .unwrap()
        .ledgers
        .into_iter()
        .find(|l| l.spec.scope.root_run_id == id)
        .unwrap();
    assert_eq!(budget.used.tool_calls, 6);
    assert_eq!(budget.active_operations, 0);
    assert_eq!(budget.active_children, 0);
    assert_eq!(budget.reserved.tool_calls, 0);
    assert_eq!(
        *evidence.attached_calls.lock().unwrap(),
        vec![json!({"argv":["B"]}), json!({"argv":["A"]})]
    );
    {
        let results = evidence.results.lock().unwrap();
        for command in ["A", "B"] {
            let settled = unwrap_tool_ok(&results[&format!("wait_{}", command.to_lowercase())]);
            assert_eq!(settled["status"], "completed", "{settled}");
            assert_eq!(settled["result"]["argv"], json!([command]));
        }
    }
    stop.cancel();
    worker.await.unwrap();
}

#[tokio::test]
async fn active_command_keeps_sdk_observation_and_exact_cancel_available_with_one_slot() {
    let dir = private_tempdir();
    let evidence = Arc::new(SdkScriptEvidence::default());
    let release_b = Arc::new(tokio::sync::Notify::new());
    let mut registry = native::registry(Arc::new(NoCredentials)).unwrap();
    for model in [false, true] {
        registry
            .register_factory(Arc::new(FixtureFactory {
                model,
                evidence: evidence.clone(),
                block_b: Some(release_b.clone()),
                observe_cancel: true,
            }))
            .unwrap();
    }
    let kernel = ServerBuilder::new(dir.path(), auth())
        .with_registry(registry)
        .build()
        .await
        .unwrap();
    let server = serve(kernel.router()).await;
    let stop = CancellationToken::new();
    let worker = tokio::spawn({
        let stop = stop.clone();
        let kernel = kernel.clone();
        async move { kernel.run_worker(stop, 2).await.unwrap() }
    });
    let (status, deployed) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/releases/deploy",
        json!({"source":{"document":declaration()},"mode":"activate"}),
    )
    .await;
    assert_eq!(status, 200, "{deployed}");
    let (status, started) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/sessions/send",
        json!({"system":"attached-sdk","program":"main","text":"observe and cancel"}),
    )
    .await;
    assert!(matches!(status, 200 | 202), "{started}");
    let id = started["run_id"].as_str().unwrap();
    let b = gate(&server, id, "run_command", "B").await;
    // The single model request planned the entire coordination batch before B
    // gets the only physical slot. Its first passive wait gives the operator
    // an independently observable reservation to synchronize child approval.
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            let row = kernel
                .runtime_queries()
                .budget_page("", 64)
                .await
                .unwrap()
                .ledgers
                .into_iter()
                .find(|l| l.spec.scope.root_run_id == id)
                .unwrap();
            if row.used.tool_calls == 1
                && row.reserved.tool_calls == 1
                && row.active_operations == 0
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    approve(&server, id, &b).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if !evidence.attached_calls.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let done = tokio::time::timeout(Duration::from_secs(6), wait_run_result(&server, id)).await;
    if done.is_err() {
        release_b.notify_one(); // cleanup only after proving the slot deadlock
        let _ = wait_run_result(&server, id).await;
        stop.cancel();
        worker.await.unwrap();
        panic!("SDK observation/cancel was blocked by the very physical slot it must control");
    }
    let done = done.unwrap();
    assert_eq!(done["status"], "completed", "{done}");
    {
        let results = evidence.results.lock().unwrap();
        assert_eq!(
            unwrap_tool_ok(&results["observe_window"])["status"],
            "running"
        );
        assert_eq!(
            unwrap_tool_ok(&results["inspect_active"])["status"],
            "running"
        );
        let list = unwrap_tool_ok(&results["list_active"]);
        assert!(list["attached_tasks"].to_string().contains("B"), "{list}");
        assert!(
            results["foreign_list"]
                .to_string()
                .contains("cross_session_denied")
        );
        assert_eq!(
            unwrap_tool_ok(&results["wait_cancelled"])["status"],
            "cancelled"
        );
        assert!(
            results["denied_operator"]
                .to_string()
                .contains("operator_only_control_action")
        );
        assert_eq!(
            *evidence.attached_calls.lock().unwrap(),
            vec![json!({"argv":["B"]})]
        );
    }
    let row = kernel
        .runtime_queries()
        .budget_page("", 64)
        .await
        .unwrap()
        .ledgers
        .into_iter()
        .find(|l| l.spec.scope.root_run_id == id)
        .unwrap();
    assert_eq!(row.used.tool_calls, 9);
    assert_eq!(row.reserved.tool_calls, 0);
    assert_eq!(row.active_operations, 0);
    assert_eq!(row.active_children, 0);
    stop.cancel();
    worker.await.unwrap();
}
