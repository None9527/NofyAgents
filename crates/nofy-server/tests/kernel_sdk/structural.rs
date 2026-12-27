//! Persistent structured Agent Build Agent. No dynamic-assembly shortcut:
//! a scripted model uses the public project SDK and the ordinary Eval/gate.
use super::*;
use nofy_agent_eval::{EvalCaseSpec, EvalEngine};
use nofy_agent_runtime::system::{ProgramDefinition, SystemDocument, content_digest};
use nofy_server::case_host::{
    CaseHostSetup, IndependentCaseBlueprint, IndependentCaseHostProvider,
};

const TARGET: &str = "composed";

fn r(id: &str) -> Value {
    json!({"id":id,"version":"1"})
}
fn m(id: &str) -> Value {
    json!({"$module":id})
}

fn worker_definition(name: &str, prompt: &str, model: &str) -> Value {
    json!({"name":name,"model":m(model),"prompt":m(prompt),"settings":{"max_steps":2}})
}
fn workflow_doc(model: &str, wide: bool) -> Value {
    let mut nodes = vec![
        json!({"id":"normalize","action":{"kind":"agent","agent":r("normalizer")},"input":{"from":"input"}}),
        json!({"id":"label","needs":["normalize"],"action":{"kind":"agent","agent":r("labeler")},"input":{"from":"node","node":"normalize","pointer":"/output"}}),
    ];
    if wide {
        nodes.push(json!({"id":"excess","needs":["label"],"action":{"kind":"transform"},"input":{"from":"literal","value":"extra"}}));
    }
    json!({"document":{"schema_version":1,
        "agents":[{"reference":r("normalizer"),"definition":worker_definition("normalizer","normalize-prompt",model)},
                  {"reference":r("labeler"),"definition":worker_definition("labeler","label-prompt",model)}],
        "host":{"name":"composed-host"},
        "entry":r("pipeline"),
        "workflows":[{"reference":r("pipeline"),"input_schema":{"type":"string"},"output_schema":{"type":"object"},
            "parallelism":1,"nodes":nodes,
            "output":{"from":"object","fields":{"normalized":{"from":"node","node":"normalize","pointer":"/output"},
                "label":{"from":"node","node":"label","pointer":"/output"}}}}]},
        "input":"default"})
}
fn module_ops(model: &str, workflow: bool) -> Value {
    let mut ops = vec![
        json!({"op":"upsert_module","module_id":model,"factory":"host.structure_worker_model","config":{}}),
        json!({"op":"upsert_module","module_id":"normalize-prompt","factory":"prompt.static","config":{"text":"Normalize text."}}),
        json!({"op":"upsert_module","module_id":"label-prompt","factory":"prompt.static","config":{"text":"Prefix label."}}),
        json!({"op":"upsert_module","module_id":"ledger","factory":"resource.budget","config":{}}),
        json!({"op":"upsert_module","module_id":"quota","factory":"governance.budget","config":{"limits":{"max_model_calls":4,"max_total_tokens":20000}},"dependencies":{"budget":m("ledger")}}),
        json!({"op":"upsert_module","module_id":"workflow-floor","factory":"policy.tool_scope","config":{"allowed":["workflow_execute","workflow_agent"]}}),
        json!({"op":"configure","required_governance":[m("quota")],"required_policies":[m("workflow-floor")]}),
    ];
    ops.push(if workflow {
        json!({"op":"upsert_program","program_id":"main","kind":"workflow","definition":workflow_doc(model,false)})
    }else{
        json!({"op":"upsert_program","program_id":"main","kind":"agent","definition":worker_definition("incorrect-shape","normalize-prompt",model)})
    });
    json!(ops)
}

#[derive(Default)]
struct GuardProbe {
    entered: tokio::sync::Notify,
    proceed: tokio::sync::Notify,
}
struct WorkerModel {
    input_tokens: u64,
    fail_guard: bool,
    probe: Option<Arc<GuardProbe>>,
}
#[async_trait::async_trait]
impl Model for WorkerModel {
    async fn request_bound(
        &self,
        _: &ModelRequest,
        _: &RunContext,
    ) -> Result<nofy_agent_runtime::model::ModelRequestBound, RuntimeError> {
        Ok(nofy_agent_runtime::model::ModelRequestBound {
            max_calls: 1,
            max_input_tokens: Some(1024),
            max_output_tokens: Some(128),
        })
    }
    async fn complete(
        &self,
        request: ModelRequest,
        _: &RunContext,
    ) -> Result<ModelResponse, RuntimeError> {
        let normalize = request
            .messages
            .iter()
            .any(|v| matches!(v,Message::System{content} if content.contains("Normalize text.")));
        let raw = request
            .messages
            .iter()
            .rev()
            .find_map(|v| match v {
                Message::User { content } => Some(content.as_str()),
                Message::UserParts { content } => content.iter().find_map(|p| match p {
                    nofy_agent_runtime::InputPart::Text { text } => Some(text.as_str()),
                    _ => None,
                }),
                _ => None,
            })
            .unwrap_or_default();
        let verify = request
            .messages
            .iter()
            .any(|v| matches!(v, Message::System { content } if content.contains("Verify label.")));
        if normalize
            && raw.trim().eq_ignore_ascii_case("beta")
            && let Some(probe) = &self.probe
        {
            probe.entered.notify_one();
            probe.proceed.notified().await;
        }
        let output = if normalize {
            raw.trim().to_ascii_lowercase()
        } else if verify {
            raw.to_owned()
        } else if self.fail_guard && raw.trim().eq_ignore_ascii_case("beta") {
            "WRONG".to_owned()
        } else {
            format!("LABEL:{}", raw)
        };
        Ok(ModelResponse {
            output,
            input_tokens: self.input_tokens,
            output_tokens: 2,
            ..Default::default()
        })
    }
}
struct WorkerFactory;
impl ModuleFactory for WorkerFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            factory: "host.structure_worker_model".into(),
            revision: "1".into(),
            kind: ModuleKind::Model,
            config_schema: json!({"type":"object","additionalProperties":false,"properties":{
                "input_tokens":{"type":"integer","minimum":1,"maximum":1024},
                "fail_guard":{"type":"boolean"}}}),
            input_schema: None,
            output_schema: None,
            dependencies: BTreeMap::new(),
            required_capabilities: Default::default(),
        }
    }
    fn build(
        &self,
        config: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, RuntimeError> {
        Ok(ModuleInstance::Model(Arc::new(WorkerModel {
            input_tokens: config["input_tokens"].as_u64().unwrap_or(5),
            fail_guard: config["fail_guard"].as_bool().unwrap_or(false),
            probe: None,
        })))
    }
}

struct BuilderModel(Arc<Mutex<BTreeMap<String, Value>>>);
#[async_trait::async_trait]
impl Model for BuilderModel {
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
                    .lock()
                    .unwrap()
                    .insert(call_id.clone(), content.clone());
            }
        }
        let value = |id: &str, key: &str| {
            tool_result(&request, id)
                .map(|v| unwrap_tool_ok(&v)[key].clone())
                .unwrap_or(Value::Null)
        };
        let project = json!({"project_id":TARGET});
        for (id, tool, args) in [
            (
                "create",
                "nofy_project_create",
                json!({"project_id":TARGET,"agent":"main"}),
            ),
            (
                "wrong_kind",
                "nofy_project_patch",
                json!({"project_id":TARGET,"ops":module_ops("worker-a",false)}),
            ),
            (
                "check_kind_denied",
                "nofy_release_check",
                json!({"source":project}),
            ),
            (
                "wide",
                "nofy_project_patch",
                json!({"project_id":TARGET,"ops":[{"op":"upsert_program","program_id":"main","kind":"workflow","definition":workflow_doc("worker-a",true)}]}),
            ),
            (
                "check_wide_denied",
                "nofy_release_check",
                json!({"source":project}),
            ),
            (
                "valid_shape_rogue_pin",
                "nofy_project_patch",
                json!({"project_id":TARGET,"ops":[
                    {"op":"upsert_program","program_id":"main","kind":"workflow","definition":workflow_doc("worker-a",false)},
                    {"op":"upsert_module","module_id":"rogue","factory":"host.structure_worker_model","config":{}}
                ]}),
            ),
            (
                "check_ungranted_denied",
                "nofy_release_check",
                json!({"source":project}),
            ),
            (
                "remove_rogue",
                "nofy_project_patch",
                json!({"project_id":TARGET,"ops":[{"op":"remove_module","module_id":"rogue"}]}),
            ),
            ("check", "nofy_release_check", json!({"source":project})),
            (
                "publish",
                "nofy_release_deploy",
                json!({"mode":"publish","source":project,"expected_release":value("check","release")}),
            ),
            (
                "eval",
                "nofy_eval_run",
                json!({"eval_id":"1","system":TARGET,"program":"main","candidate_release":value("publish","release"),"cases":[]}),
            ),
            (
                "inspect",
                "nofy_eval_inspect",
                json!({"eval_id":value("eval","eval_id"),"wait_ms":10000}),
            ),
            (
                "gate",
                "nofy_gate_promote",
                json!({"system":TARGET,"candidate_release":value("publish","release"),"eval_id":value("eval","eval_id"),"expected_revision":value("eval","baseline_generation")}),
            ),
            (
                "gate_status",
                "nofy_gate_status",
                json!({"gate_id":value("gate","gate_id"),"wait_ms":10000}),
            ),
            (
                "export",
                "nofy_release_inspect",
                json!({"release":value("publish","release"),"view":"deployment"}),
            ),
        ] {
            if matches!(id, "inspect" | "gate_status") {
                // wait_ms is a bounded observation, not a terminal-verdict contract.
                // Only repeat the read-only status call; never replay eval or promotion.
                let mut attempt = 0usize;
                loop {
                    let poll_id = if attempt == 0 {
                        id.to_owned()
                    } else {
                        format!("{id}-poll-{attempt}")
                    };
                    let Some(response) = tool_result(&request, &poll_id) else {
                        return Ok(tool_call(&poll_id, tool, args));
                    };
                    let body = unwrap_tool_ok(&response);
                    let pending = if id == "gate_status" {
                        matches!(
                            body["state"].as_str(),
                            Some(
                                "candidate"
                                    | "evaluating"
                                    | "promoting"
                                    | "guard_check"
                                    | "rolling_back"
                            )
                        )
                    } else {
                        body["verdict"] == "running"
                    };
                    if !pending {
                        self.0.lock().unwrap().insert(id.into(), response);
                        break;
                    }
                    attempt += 1;
                }
            } else if tool_result(&request, id).is_none() {
                return Ok(tool_call(id, tool, args));
            }
        }
        Ok(ModelResponse {
            output: "structure-campaign-completed".into(),
            ..Default::default()
        })
    }
}
struct BuilderFactory(Arc<Mutex<BTreeMap<String, Value>>>);
impl ModuleFactory for BuilderFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            factory: "host.structure_builder_model".into(),
            ..WorkerFactory.descriptor()
        }
    }
    fn build(
        &self,
        _: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, RuntimeError> {
        Ok(ModuleInstance::Model(Arc::new(BuilderModel(
            self.0.clone(),
        ))))
    }
}
struct ProbedWorkerFactory(Arc<GuardProbe>);
impl ModuleFactory for ProbedWorkerFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        WorkerFactory.descriptor()
    }
    fn build(
        &self,
        config: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, RuntimeError> {
        Ok(ModuleInstance::Model(Arc::new(WorkerModel {
            input_tokens: config["input_tokens"].as_u64().unwrap_or(5),
            fail_guard: config["fail_guard"].as_bool().unwrap_or(false),
            probe: Some(self.0.clone()),
        })))
    }
}
struct ProbedWorkerSetup(Arc<GuardProbe>);
#[async_trait::async_trait]
impl CaseHostSetup for ProbedWorkerSetup {
    fn identity(&self) -> &str {
        "structured-case-worker-probed/v1"
    }
    fn registry(&self) -> nofy_agent_host::Result<Option<ModuleRegistry>> {
        let mut reg = native::registry(Arc::new(NoCredentials))?;
        reg.register_factory(Arc::new(ProbedWorkerFactory(self.0.clone())))?;
        Ok(Some(reg))
    }
}
struct WorkerSetup;
#[async_trait::async_trait]
impl CaseHostSetup for WorkerSetup {
    fn identity(&self) -> &str {
        "structured-case-worker/v1"
    }
    fn registry(&self) -> nofy_agent_host::Result<Option<ModuleRegistry>> {
        let mut reg = native::registry(Arc::new(NoCredentials))?;
        reg.register_factory(Arc::new(WorkerFactory))?;
        Ok(Some(reg))
    }
}
fn case(id: &str, input: &str, normalized: &str) -> EvalCaseSpec {
    serde_json::from_value(json!({"id":id,"parameters":input,"assertions":{"expected_status":"completed",
        "min_distinct_model_runs":2,"json_pointer_equals":{"/value/normalized":normalized,"/value/label":format!("LABEL:{normalized}")}},"timeout_ms":30000})).unwrap()
}

#[tokio::test]
async fn scoped_builder_publishes_two_agent_workflow_and_clean_host_reuses_release() {
    let dir = private_tempdir();
    let evidence = Arc::new(Mutex::new(BTreeMap::new()));
    let mut reg = native::registry(Arc::new(NoCredentials)).unwrap();
    reg.register_factory(Arc::new(WorkerFactory)).unwrap();
    reg.register_factory(Arc::new(BuilderFactory(evidence.clone())))
        .unwrap();
    let kinds = reg
        .descriptors()
        .into_iter()
        .map(|d| {
            (
                d.factory,
                serde_json::to_value(d.kind)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_owned(),
            )
        })
        .collect();
    let resolved = |model: &str| {
        let mut source = nofy_agent_project::Source::empty("main", TARGET).unwrap();
        let ops: Vec<nofy_protocol::PatchOp> =
            serde_json::from_value(module_ops(model, true)).unwrap();
        nofy_agent_project::patch(&mut source, &ops, &kinds, |_, _, _| unreachable!()).unwrap();
        serde_json::from_value::<SystemDocument>(
            nofy_agent_project::build_document(&source, &kinds).unwrap(),
        )
        .unwrap()
    };
    let source_a = resolved("worker-a");
    let source_b = resolved("worker-b");
    let required_pins: Vec<_> = source_a
        .modules
        .iter()
        .filter(|m| {
            matches!(
                m.factory.as_str(),
                "governance.budget" | "resource.budget" | "policy.tool_scope"
            )
        })
        .map(|m| content_digest(m).unwrap())
        .collect();
    let available: Vec<_> = [&source_a, &source_b]
        .into_iter()
        .map(|d| {
            content_digest(
                d.modules
                    .iter()
                    .find(|m| m.factory == "host.structure_worker_model")
                    .unwrap(),
            )
            .unwrap()
        })
        .collect();
    let grant:nofy_protocol::StructuralBuildGrant=serde_json::from_value(json!({"entry_program":"main","programs":{"main":["workflow"]},
        "available_module_digests":available,"max_workflow_nodes":2,"max_workflow_agents":2,"max_workflows":1,"max_tool_runtimes":0,"max_parallelism":2,"max_loop_iterations":0})).unwrap();
    let blueprint = IndependentCaseBlueprint {
        pinned_module_digests: required_pins
            .iter()
            .chain(available.iter())
            .cloned()
            .collect(),
        allow_prompt_changes: true,
        native_budget_ceiling: Some(nofy_agent_eval::NativeCaseBudgetCeiling {
            max_model_calls: 4,
            max_total_tokens: 20000,
        }),
        leaf_process: None,
        structure: Some(grant.clone()),
    };
    let provider = Arc::new(
        IndependentCaseHostProvider::new(
            dir.path().join("case-hosts"),
            blueprint.clone(),
            Arc::new(WorkerSetup),
        )
        .unwrap(),
    );
    let profile:nofy_server::extensions::EvolutionProfile=serde_json::from_value(json!({
        "id":"structure-campaign","system":TARGET,"program":"main","round_limit":1,"allow_promotion":true,
        "campaign":{"mode":"formation"},"case_continuation":"require_observed_closure","guard_before_activation":true,
        "campaign_budget":{"case_ceiling":{"max_model_calls":4,"max_total_tokens":20000},
            "max_case_authorities":3,"max_model_calls":12,"max_total_tokens":60000},
        "cases":[case("alpha","  Alpha ","alpha"),case("delta"," DeLTa ","delta")],"thresholds":{"min_pass_rate":1.0},
        "change_policy":{},"guard_cases":[case("beta"," BETA ","beta")],"guard_thresholds":{"min_pass_rate":1.0},
        "case_host":provider.profile()
    })).unwrap();
    let parent = ServerBuilder::new(dir.path(), auth())
        .with_registry(reg)
        .with_evolution_profiles(vec![profile])
        .with_case_host_provider(provider)
        .build()
        .await
        .unwrap();
    let server = serve(parent.router()).await;
    let root = json!({"schema_version":1,"name":"structure-builder","modules":[
        {"reference":r("model"),"factory":"host.structure_builder_model","config":{}},
        {"reference":r("prompt"),"factory":"prompt.static","config":{"text":"Create a structured candidate."}},
        {"reference":r("sdk"),"factory":"tool.kernel_sdk","config":{
            "allow_operations":["project.create","project.patch","release.check","release.deploy","release.inspect","eval.run","eval.inspect","gate.promote","gate.status"],
            "build_targets":[{"project_id":TARGET,"system":TARGET,"evaluation_profile":"structure-campaign",
                "mutable_factories":["prompt.static"],"pinned_module_digests":required_pins,"required_policies":source_a.required_policies,"required_governance":source_a.required_governance,"structure":grant}]
        }}],"programs":{"main":{"kind":"agent","definition":{"name":"main","model":r("model"),"prompt":r("prompt"),"tool_packs":[r("sdk")],"settings":{"max_steps":32}}}}});
    let (status, body) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/releases/deploy",
        json!({"mode":"activate","source":{"document":root}}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let worker = tokio::spawn({
        let parent = parent.clone();
        async move { parent.run_worker(worker_stop, 2).await.unwrap() }
    });
    let (status,body)=req(&server,reqwest::Method::POST,"/api/v1/runs",json!({"run_id":"structure-builder","thread_id":"structure-builder-thread","system":"structure-builder","program":"main","text":"Create candidate"})).await;
    assert!(matches!(status, 200 | 202), "{body}");
    let result = wait_structural_campaign_result(&server, "structure-builder", &evidence).await;
    assert_eq!(result["status"], "completed", "{result}");
    let (release, eval_id, export) = {
        let e = evidence.lock().unwrap();
        for (id, marker) in [
            ("check_kind_denied", "build_structure_program_denied"),
            ("check_wide_denied", "build_structure_limit_denied"),
            ("check_ungranted_denied", "build_module_denied"),
        ] {
            assert!(e[id].to_string().contains(marker), "{id}: {}", e[id]);
        }
        assert_eq!(
            unwrap_tool_ok(&e["inspect"])["verdict"],
            "passed",
            "{}",
            e["inspect"]
        );
        assert_eq!(
            unwrap_tool_ok(&e["gate_status"])["state"],
            "accepted",
            "{}",
            e["gate_status"]
        );
        let release = unwrap_tool_ok(&e["publish"])["release"]
            .as_str()
            .unwrap()
            .to_owned();
        let eval_id = unwrap_tool_ok(&e["eval"])["eval_id"]
            .as_str()
            .unwrap()
            .to_owned();
        (release, eval_id, unwrap_tool_ok(&e["export"]).clone())
    };
    let bundle = parent.control().export(&release).await.unwrap();
    assert!(
        bundle
            .document
            .modules
            .iter()
            .any(|m| m.reference.id == "worker-a")
    );
    assert!(
        !bundle
            .document
            .modules
            .iter()
            .any(|m| m.reference.id == "worker-b" || m.reference.id == "rogue")
    );
    let ProgramDefinition::Workflow { document, .. } = &bundle.document.programs["main"] else {
        panic!("candidate not workflow")
    };
    assert_eq!(document.agents.len(), 2);
    assert_eq!(document.workflows[0].nodes.len(), 2);
    assert_eq!(export["system"]["digest"], release);
    let (_, cases) = req(
        &server,
        reqwest::Method::GET,
        &format!("/api/v1/evals/{eval_id}?include_cases=true"),
        Value::Null,
    )
    .await;
    assert_eq!(cases["cases"].as_array().unwrap().len(), 2);
    for case_result in cases["cases"].as_array().unwrap() {
        assert_eq!(case_result["passed"], true, "{case_result}");
        assert_eq!(case_result["metrics"]["steps"], 2, "{case_result}");
        assert!(case_result["case_evidence_digest"].is_string());
    }
    let clean = private_tempdir();
    let clean_provider = Arc::new(
        IndependentCaseHostProvider::new(
            clean.path().join("case-hosts"),
            blueprint,
            Arc::new(WorkerSetup),
        )
        .unwrap(),
    );
    let clean_host = ServerBuilder::new(clean.path(), auth())
        .build()
        .await
        .unwrap();
    let engine = EvalEngine::open(clean_host.state_dir())
        .unwrap()
        .with_case_host_provider(clean_provider.clone());
    let deployment_case = case("gamma", " Gamma ", "gamma");
    let passed = engine
        .evaluate_locked_case(
            &clean_host.context(),
            clean_provider.profile(),
            "clean-workflow",
            &bundle,
            "main",
            &deployment_case,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(passed.passed, "{passed:?}");
    assert_eq!(passed.metrics.steps, 2);
    assert_eq!(passed.distinct_model_runs, Some(2));
    assert!(
        clean_host
            .control()
            .inspect()
            .await
            .unwrap()
            .is_none_or(|v| v.data.publications.is_empty())
    );
    let replay = engine
        .evaluate_locked_case(
            &clean_host.context(),
            clean_provider.profile(),
            "clean-workflow",
            &bundle,
            "main",
            &deployment_case,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(passed.case_evidence_digest, replay.case_evidence_digest);
    stop.cancel();
    worker.await.unwrap();
}

// The baseline evaluates the identical business output with one unnecessary
// third model-backed check. Candidates may select from two immutable model
// definitions, but the authoring grant permits at most two workflow nodes.
// The independent evaluator admits both the baseline and the candidates.
fn optimization_ops(model: &str, three_nodes: bool, fail_guard: bool) -> Value {
    let mut ops = module_ops(model, true).as_array().unwrap().clone();
    if model == "worker-b" {
        ops[0]["config"] = json!({"input_tokens":3,"fail_guard":fail_guard});
    }
    if three_nodes {
        let mut program = ops.pop().unwrap();
        let doc = &mut program["definition"]["document"];
        doc["agents"].as_array_mut().unwrap().push(json!({
            "reference":r("checker"),"definition":worker_definition("checker","verify-prompt",model)
        }));
        let entry = &mut doc["workflows"][0];
        entry["nodes"].as_array_mut().unwrap().push(json!({
            "id":"verify","needs":["label"],"action":{"kind":"agent","agent":r("checker")},
            "input":{"from":"node","node":"label","pointer":"/output"}
        }));
        entry["output"]["fields"]["label"] =
            json!({"from":"node","node":"verify","pointer":"/output"});
        ops.push(
            json!({"op":"upsert_module","module_id":"verify-prompt","factory":"prompt.static",
            "config":{"text":"Verify label."}}),
        );
        ops.push(program);
    }
    json!(ops)
}

struct OptimizationBuilder {
    evidence: Arc<Mutex<BTreeMap<String, Value>>>,
    fail_guard: bool,
}
#[async_trait::async_trait]
impl Model for OptimizationBuilder {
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
                self.evidence
                    .lock()
                    .unwrap()
                    .insert(call_id.clone(), content.clone());
            }
        }
        if let Some(replay) = request.messages.iter().find_map(|msg| match msg {
            Message::User { content } => serde_json::from_str::<Value>(content)
                .ok()
                .and_then(|v| v.get("replay").cloned()),
            _ => None,
        }) {
            for (id, tool, args) in [
                (
                    "reopened_gate",
                    "nofy_gate_status",
                    json!({"gate_id":replay["gate_id"]}),
                ),
                (
                    "reopened_same",
                    "nofy_gate_promote",
                    json!({"system":TARGET,
                    "candidate_release":replay["chosen"],"eval_id":replay["eval_id"],"expected_revision":"1"}),
                ),
                (
                    "reopened_other",
                    "nofy_gate_promote",
                    json!({"system":TARGET,
                    "candidate_release":replay["other"],"eval_id":replay["other_eval_id"],"expected_revision":"1"}),
                ),
                (
                    "reopened_trial",
                    "nofy_eval_run",
                    json!({"eval_id":"1","system":TARGET,"program":"main",
                    "candidate_release":replay["other"],"cases":[]}),
                ),
                (
                    "reopened_export",
                    "nofy_release_inspect",
                    json!({"release":replay["chosen"],"view":"deployment"}),
                ),
            ] {
                if tool_result(&request, id).is_none() {
                    return Ok(tool_call(id, tool, args));
                }
            }
            return Ok(ModelResponse {
                output: "optimization-recovered".into(),
                ..Default::default()
            });
        }
        let value = |id: &str, key: &str| {
            tool_result(&request, id)
                .map(|v| unwrap_tool_ok(&v)[key].clone())
                .unwrap_or(Value::Null)
        };
        let project = json!({"project_id":TARGET});
        let mut candidate_two = optimization_ops("worker-b", false, self.fail_guard);
        candidate_two
            .as_array_mut()
            .unwrap()
            .push(json!({"op":"remove_module","module_id":"worker-a"}));
        let promote = |round: &str, publish: &str| {
            json!({
                "system":TARGET,"candidate_release":value(publish,"release"),"eval_id":value(round,"eval_id"),
                "expected_revision":value(round,"baseline_generation")
            })
        };
        let eval = |round: &str, publish: &str| {
            json!({
                "eval_id":round,"system":TARGET,"program":"main","candidate_release":value(publish,"release"),"cases":[]
            })
        };
        for (id, tool, args) in [
            (
                "create",
                "nofy_project_create",
                json!({"project_id":TARGET,"agent":"main"}),
            ),
            (
                "patch1",
                "nofy_project_patch",
                json!({"project_id":TARGET,"ops":optimization_ops("worker-a",false,false)}),
            ),
            ("check1", "nofy_release_check", json!({"source":project})),
            (
                "publish1",
                "nofy_release_deploy",
                json!({"mode":"publish","source":project,"expected_release":value("check1","release")}),
            ),
            ("eval1", "nofy_eval_run", eval("1", "publish1")),
            (
                "inspect1",
                "nofy_eval_inspect",
                json!({"eval_id":value("eval1","eval_id"),"wait_ms":10000}),
            ),
            (
                "patch2",
                "nofy_project_patch",
                json!({"project_id":TARGET,"ops":candidate_two}),
            ),
            ("check2", "nofy_release_check", json!({"source":project})),
            (
                "publish2",
                "nofy_release_deploy",
                json!({"mode":"publish","source":project,"expected_release":value("check2","release")}),
            ),
            ("eval2", "nofy_eval_run", eval("2", "publish2")),
            (
                "inspect2",
                "nofy_eval_inspect",
                json!({"eval_id":value("eval2","eval_id"),"wait_ms":10000}),
            ),
            ("final", "nofy_gate_promote", promote("eval2", "publish2")),
            (
                "final_status",
                "nofy_gate_status",
                json!({"gate_id":value("final","gate_id"),"wait_ms":10000}),
            ),
            ("repeat", "nofy_gate_promote", promote("eval2", "publish2")),
            (
                "other_selection",
                "nofy_gate_promote",
                promote("eval1", "publish1"),
            ),
            ("sealed_trial", "nofy_eval_run", eval("3", "publish2")),
            (
                "guard_dump_denied",
                "nofy_gate_status",
                json!({"gate_id":value("final","gate_id"),"include_cases":true}),
            ),
            (
                "baseline_dump_denied",
                "nofy_eval_inspect",
                json!({"eval_id":value("eval1","eval_id"),"case_arm":"baseline"}),
            ),
            (
                "old_eval",
                "nofy_eval_inspect",
                json!({"eval_id":value("eval1","eval_id")}),
            ),
            (
                "old_export",
                "nofy_release_inspect",
                json!({"release":value("publish1","release"),"view":"deployment"}),
            ),
            (
                "final_export",
                "nofy_release_inspect",
                json!({"release":value("publish2","release"),"view":"deployment"}),
            ),
        ] {
            if matches!(id, "inspect1" | "inspect2" | "final_status") {
                // The SDK wait is bounded: Running is a legitimate response,
                // not a terminal verdict. Poll with a new exact tool-call ID
                // before submitting the next trial or promoting the candidate.
                // The whole campaign has a 120-second wall deadline and a
                // finite root step budget. Do not impose a second, shorter
                // per-inspection attempt cap on a still-running valid case.
                let mut attempt = 0usize;
                loop {
                    let poll_id = if attempt == 0 {
                        id.to_owned()
                    } else {
                        format!("{id}-poll-{attempt}")
                    };
                    let Some(response) = tool_result(&request, &poll_id) else {
                        return Ok(tool_call(&poll_id, tool, args));
                    };
                    let body = unwrap_tool_ok(&response);
                    let pending = if id == "final_status" {
                        matches!(
                            body["state"].as_str(),
                            Some(
                                "candidate"
                                    | "evaluating"
                                    | "promoting"
                                    | "guard_check"
                                    | "rolling_back"
                            )
                        )
                    } else {
                        body["verdict"] == "running"
                    };
                    if !pending {
                        self.evidence.lock().unwrap().insert(id.into(), response);
                        break;
                    }
                    attempt += 1;
                }
            } else if tool_result(&request, id).is_none() {
                return Ok(tool_call(id, tool, args));
            }
        }
        Ok(ModelResponse {
            output: "optimization-campaign-completed".into(),
            ..Default::default()
        })
    }
}
struct OptimizationFactory {
    evidence: Arc<Mutex<BTreeMap<String, Value>>>,
    fail_guard: bool,
}
impl ModuleFactory for OptimizationFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            factory: "host.structure_optimizer_model".into(),
            ..WorkerFactory.descriptor()
        }
    }
    fn build(
        &self,
        _: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, RuntimeError> {
        Ok(ModuleInstance::Model(Arc::new(OptimizationBuilder {
            evidence: self.evidence.clone(),
            fail_guard: self.fail_guard,
        })))
    }
}

// This campaign runs two paired trials and a guard across nine disposable
// case authorities, followed by a Host restart. The ordinary 20-second
// smoke-test polling deadline is not a product latency contract (Windows
// CI exhausted it while the root was still Running). Keep individual case
// budgets and assertions unchanged, report actual progress on a stuck run.
async fn wait_structural_campaign_result(
    server: &Serving,
    run_id: &str,
    evidence: &Arc<Mutex<BTreeMap<String, Value>>>,
) -> Value {
    let mut last = Value::Null;
    let completed = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            let (status, value) = req(
                server,
                reqwest::Method::GET,
                &format!("/api/v1/runs/{run_id}?view=result"),
                Value::Null,
            )
            .await;
            assert_eq!(status, 200, "{value}");
            if matches!(
                value["status"].as_str(),
                Some("completed" | "failed" | "cancelled" | "paused")
            ) {
                return value;
            }
            last = value;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    completed.unwrap_or_else(|_| {
        panic!(
            "structural campaign test deadline: {run_id}, last={last}; tool receipts={:?}",
            evidence.lock().unwrap().keys().collect::<Vec<_>>()
        )
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GuardRace {
    None,
    Abort,
    CompetingActivation,
}
async fn optimization_campaign(
    fail_guard: bool,
    pre_guard: bool,
    race: GuardRace,
    urls: Option<(&str, &str)>,
) {
    let dir = private_tempdir();
    let evidence = Arc::new(Mutex::new(BTreeMap::new()));
    let mut reg = native::registry(Arc::new(NoCredentials)).unwrap();
    reg.register_factory(Arc::new(WorkerFactory)).unwrap();
    reg.register_factory(Arc::new(OptimizationFactory {
        evidence: evidence.clone(),
        fail_guard,
    }))
    .unwrap();
    let kinds = reg
        .descriptors()
        .into_iter()
        .map(|d| {
            (
                d.factory,
                serde_json::to_value(d.kind)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_owned(),
            )
        })
        .collect();
    let document = |model: &str, three_nodes: bool| {
        let mut source = nofy_agent_project::Source::empty("main", TARGET).unwrap();
        let ops: Vec<nofy_protocol::PatchOp> =
            serde_json::from_value(optimization_ops(model, three_nodes, fail_guard)).unwrap();
        nofy_agent_project::patch(&mut source, &ops, &kinds, |_, _, _| unreachable!()).unwrap();
        serde_json::from_value::<SystemDocument>(
            nofy_agent_project::build_document(&source, &kinds).unwrap(),
        )
        .unwrap()
    };
    let baseline_doc = document("worker-a", true);
    let b_doc = document("worker-b", false);
    let baseline = {
        let preflight_dir = private_tempdir();
        let preflight = ServerBuilder::new(preflight_dir.path(), auth())
            .with_registry(reg.clone())
            .build()
            .await
            .unwrap();
        preflight
            .context()
            .prepare_candidate_document(baseline_doc.clone())
            .await
            .unwrap()
            .digest
    };
    let required_pins: Vec<_> = baseline_doc
        .modules
        .iter()
        .filter(|m| {
            matches!(
                m.factory.as_str(),
                "governance.budget" | "resource.budget" | "policy.tool_scope"
            )
        })
        .map(|m| content_digest(m).unwrap())
        .collect();
    let available: Vec<_> = [&baseline_doc, &b_doc]
        .into_iter()
        .map(|d| {
            content_digest(
                d.modules
                    .iter()
                    .find(|m| m.factory == "host.structure_worker_model")
                    .unwrap(),
            )
            .unwrap()
        })
        .collect();
    let grant:nofy_protocol::StructuralBuildGrant=serde_json::from_value(json!({
        "entry_program":"main","programs":{"main":["workflow"]},"available_module_digests":available,
        "max_workflow_nodes":2,"max_workflow_agents":2,"max_workflows":1,"max_tool_runtimes":0,"max_parallelism":2,"max_loop_iterations":0
    })).unwrap();
    let mut comparator_grant = grant.clone();
    comparator_grant.max_workflow_nodes = 3;
    comparator_grant.max_workflow_agents = 3;
    let blueprint = IndependentCaseBlueprint {
        pinned_module_digests: required_pins
            .iter()
            .chain(available.iter())
            .cloned()
            .collect(),
        allow_prompt_changes: true,
        native_budget_ceiling: Some(nofy_agent_eval::NativeCaseBudgetCeiling {
            max_model_calls: 4,
            max_total_tokens: 20000,
        }),
        leaf_process: None,
        structure: Some(comparator_grant),
    };
    let probe = pre_guard.then(|| Arc::new(GuardProbe::default()));
    let setup: Arc<dyn CaseHostSetup> = if let Some(probe) = &probe {
        Arc::new(ProbedWorkerSetup(probe.clone()))
    } else {
        Arc::new(WorkerSetup)
    };
    let provider = Arc::new(
        IndependentCaseHostProvider::new(dir.path().join("cases"), blueprint, setup).unwrap(),
    );
    let mut profile:nofy_server::extensions::EvolutionProfile=serde_json::from_value(json!({
        "id":"structural-optimization","system":TARGET,"program":"main","round_limit":3,
        "campaign":{"mode":"optimization","baseline_release":baseline,"baseline_generation":"1"},
        "allow_promotion":true,"case_host":provider.profile(),
        "cases":[case("alpha","  Alpha  ","alpha"),case("delta"," DeLTa ","delta")],
        "thresholds":{"min_pass_rate":1.0,"forbid_any_regression":true,"min_token_savings_if_equal_pass":0.05},
        "change_policy":{"forbid_floor_changes":["policy","governance"],"forbid_new_resources":true,
            "allowed_modules":["program:main","worker-a","worker-b","normalize-prompt","label-prompt","verify-prompt"]},
        "guard_cases":[case("beta"," BETA ","beta")],"guard_thresholds":{"min_pass_rate":1.0}
    })).unwrap();
    profile.guard_before_activation = pre_guard.then_some(true);
    if pre_guard && race == GuardRace::None {
        profile.case_continuation =
            Some(nofy_agent_eval::CaseContinuationPolicy::RequireObservedClosure);
        profile.campaign_budget = Some(nofy_server::extensions::CampaignBudgetEnvelope {
            case_ceiling: nofy_agent_eval::NativeCaseBudgetCeiling {
                max_model_calls: 4,
                max_total_tokens: 20000,
            },
            max_case_authorities: 13,
            max_model_calls: 52,
            max_total_tokens: 260000,
        });
    }
    let final_id = profile.gate_id_for_round(1).unwrap();
    assert_eq!(final_id, profile.gate_id_for_round(3).unwrap());
    let parent = build_campaign_host(
        ServerBuilder::new(dir.path(), auth())
            .with_registry(reg)
            .with_evolution_profiles(vec![profile.clone()])
            .with_case_host_provider(provider.clone()),
        urls,
    )
    .await;
    let mut server = serve(parent.router()).await;
    let (status,body)=req(&server,reqwest::Method::POST,"/api/v1/releases/deploy",
        json!({"mode":"activate","source":{"document":baseline_doc},"expected_release":baseline,"expected_revision":"0"})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["release"], baseline);
    let root = json!({"schema_version":1,"name":"structure-optimizer","modules":[
        {"reference":r("model"),"factory":"host.structure_optimizer_model","config":{}},
        {"reference":r("prompt"),"factory":"prompt.static","config":{"text":"Optimize structure."}},
        {"reference":r("sdk"),"factory":"tool.kernel_sdk","config":{
            "allow_operations":["project.create","project.patch","release.check","release.deploy","release.inspect","eval.run","eval.inspect","gate.promote","gate.status"],
            "build_targets":[{"project_id":TARGET,"system":TARGET,"evaluation_profile":"structural-optimization",
                "mutable_factories":["prompt.static"],"pinned_module_digests":required_pins,
                "required_policies":baseline_doc.required_policies,"required_governance":baseline_doc.required_governance,"structure":grant}]
        }}],"programs":{"main":{"kind":"agent","definition":{"name":"main","model":r("model"),"prompt":r("prompt"),
            "tool_packs":[r("sdk")],"settings":{"max_steps":40}}}}});
    let (status, body) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/releases/deploy",
        json!({"mode":"activate","source":{"document":root}}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let stop = CancellationToken::new();
    let worker = tokio::spawn({
        let parent = parent.clone();
        let stop = stop.clone();
        async move { parent.run_worker(stop, 2).await.unwrap() }
    });
    let (status,body)=req(&server,reqwest::Method::POST,"/api/v1/runs",json!({
        "run_id":"optimization","thread_id":"optimization","system":"structure-optimizer","program":"main","text":"Optimize with two trials"
    })).await;
    assert!(matches!(status, 200 | 202), "{body}");
    if let Some(probe) = &probe {
        tokio::time::timeout(Duration::from_secs(90), probe.entered.notified())
            .await
            .expect("independent guard must enter before candidate activation");
        let (_, mid) = req(
            &server,
            reqwest::Method::GET,
            &format!("/api/v1/gates/{final_id}"),
            Value::Null,
        )
        .await;
        assert_eq!(mid["state"], "guard_check", "{mid}");
        assert!(mid.get("promoted_generation").is_none());
        let ctl = parent.control().inspect().await.unwrap().unwrap();
        assert_eq!(ctl.data.active[TARGET].release, baseline);
        assert_eq!(ctl.data.active[TARGET].generation, 1);
        assert!(
            !ctl.data
                .commands
                .contains_key(&format!("eval-gate-promote-{final_id}"))
        );
        match race {
            GuardRace::None => {}
            GuardRace::Abort => {
                let (status, body) = req(
                    &server,
                    reqwest::Method::POST,
                    &format!("/api/v1/gates/{final_id}/abort"),
                    json!({"reason":"operator cancelled pre-guard"}),
                )
                .await;
                assert!(matches!(status, 200 | 202), "{status}: {body}");
            }
            GuardRace::CompetingActivation => {
                let other = {
                    let e = evidence.lock().unwrap();
                    unwrap_tool_ok(&e["publish1"])["release"]
                        .as_str()
                        .unwrap()
                        .to_owned()
                };
                parent
                    .control()
                    .apply(nofy_agent_runtime::control::ApplyCommand {
                        command_id: "operator-competing-activation".into(),
                        system: TARGET.into(),
                        release: other,
                        expected_generation: Some(1),
                    })
                    .await
                    .unwrap();
            }
        }
        probe.proceed.notify_one();
    }
    let result = wait_structural_campaign_result(&server, "optimization", &evidence).await;
    if race != GuardRace::None {
        assert_eq!(result["status"], "completed", "{result}");
        let (_, done) = req(
            &server,
            reqwest::Method::GET,
            &format!("/api/v1/gates/{final_id}"),
            Value::Null,
        )
        .await;
        assert_eq!(
            done["state"],
            match race {
                GuardRace::Abort => "aborted",
                GuardRace::CompetingActivation => "superseded",
                GuardRace::None => unreachable!(),
            }
        );
        let ctl = parent.control().inspect().await.unwrap().unwrap();
        assert!(
            !ctl.data
                .commands
                .contains_key(&format!("eval-gate-promote-{final_id}"))
        );
        assert!(
            !ctl.data
                .commands
                .contains_key(&format!("eval-gate-rollback-{final_id}"))
        );
        assert_eq!(
            ctl.data.active[TARGET].generation,
            if race == GuardRace::Abort { 1 } else { 2 }
        );
        if race == GuardRace::Abort {
            assert_eq!(ctl.data.active[TARGET].release, baseline);
        } else {
            assert_eq!(
                ctl.data.active[TARGET],
                ctl.data.commands["operator-competing-activation"].active
            );
        }
        assert!(done.get("promoted_generation").is_none());
        stop.cancel();
        worker.await.unwrap();
        return;
    }
    assert_eq!(result["status"], "completed", "{result}");
    let (chosen, guard_state, eval_id) = {
        let e = evidence.lock().unwrap();
        for id in ["inspect1", "inspect2", "old_eval"] {
            let d = unwrap_tool_ok(&e[id]);
            assert_eq!(d["verdict"], "passed", "{id}: {d}");
            assert_eq!(d["subject"]["baseline_release"], baseline);
            assert_eq!(d["ab_summary"]["baseline_metrics"]["steps"], 6);
            assert_eq!(d["ab_summary"]["candidate_metrics"]["steps"], 4);
            assert_eq!(d["ab_summary"]["regressed"], 0);
        }
        let tokens = |id: &str| {
            unwrap_tool_ok(&e[id])["ab_summary"]["candidate_metrics"]["total_confirmed_tokens"]
                .as_u64()
                .unwrap()
        };
        assert!(tokens("inspect2") < tokens("inspect1"));
        let first = unwrap_tool_ok(&e["eval1"]);
        let second = unwrap_tool_ok(&e["eval2"]);
        assert_ne!(first["eval_id"], second["eval_id"]);
        assert_eq!(first["baseline_generation"], "1");
        assert_eq!(second["baseline_generation"], "1");
        let gate = unwrap_tool_ok(&e["final_status"]);
        assert_eq!(gate["gate_id"], final_id);
        assert_eq!(gate["eval_id"], second["eval_id"]);
        assert!(gate.get("guard_diagnosis").is_none());
        assert_eq!(unwrap_tool_ok(&e["repeat"])["gate_id"], final_id);
        for (id, reason) in [
            ("other_selection", "evolution_final_selection_conflict"),
            ("sealed_trial", "evolution_campaign_sealed"),
            ("guard_dump_denied", "include_cases"),
            ("baseline_dump_denied", "case_arm"),
            ("old_export", "evolution_export_denied"),
        ] {
            assert!(e[id].to_string().contains(reason), "{id}: {}", e[id]);
        }
        assert!(
            e["guard_dump_denied"]
                .to_string()
                .contains("invalid tool arguments"),
            "{}",
            e["guard_dump_denied"]
        );
        let chosen = second["candidate_release"].as_str().unwrap().to_owned();
        if fail_guard {
            assert!(
                e["final_export"]
                    .to_string()
                    .contains("evolution_export_denied")
            );
        } else {
            assert_eq!(
                unwrap_tool_ok(&e["final_export"])["system"]["digest"],
                chosen
            );
        }
        (
            chosen,
            gate["state"].as_str().unwrap().to_owned(),
            second["eval_id"].as_str().unwrap().to_owned(),
        )
    };
    assert_eq!(
        guard_state,
        if fail_guard && pre_guard {
            "rejected"
        } else if fail_guard {
            "rolled_back"
        } else {
            "accepted"
        }
    );
    let (_, guard) = req(
        &server,
        reqwest::Method::GET,
        &format!("/api/v1/gates/{final_id}?include_cases=true"),
        Value::Null,
    )
    .await;
    assert_eq!(guard["eval_id"], format!("guard-{final_id}"));
    assert_eq!(guard["cases"].as_array().unwrap().len(), 1);
    assert_eq!(guard["cases"][0]["passed"], !fail_guard);
    let (_, train) = req(
        &server,
        reqwest::Method::GET,
        &format!("/api/v1/evals/{eval_id}?include_cases=true"),
        Value::Null,
    )
    .await;
    assert_eq!(train["cases"].as_array().unwrap().len(), 2);
    for row in train["cases"].as_array().unwrap() {
        assert_eq!(row["distinct_model_runs"], 2);
        assert_eq!(row["passed"], true);
    }
    let (status, baseline_cases) = req(
        &server,
        reqwest::Method::GET,
        &format!("/api/v1/evals/{eval_id}?include_cases=true&case_arm=baseline"),
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{baseline_cases}");
    assert_eq!(baseline_cases["case_arm"], "baseline");
    assert_eq!(baseline_cases["baseline_cache_hit"], false);
    assert_eq!(baseline_cases["baseline_release"], baseline);
    assert_eq!(baseline_cases["evidence_source"], "archived");
    assert_eq!(baseline_cases["cases"].as_array().unwrap().len(), 2);
    for (base, candidate) in baseline_cases["cases"]
        .as_array()
        .unwrap()
        .iter()
        .zip(train["cases"].as_array().unwrap())
    {
        assert_eq!(base["case_id"], candidate["case_id"]);
        assert_eq!(base["distinct_model_runs"], 3);
        assert_eq!(base["passed"], true);
        assert_ne!(base["run_id"], candidate["run_id"]);
    }
    let ctl = parent.control().inspect().await.unwrap().unwrap();
    let active = &ctl.data.active[TARGET];
    assert_eq!(
        active.release.as_str(),
        if fail_guard {
            baseline.as_str()
        } else {
            chosen.as_str()
        }
    );
    assert_eq!(
        active.generation,
        if fail_guard && pre_guard {
            1
        } else if fail_guard {
            3
        } else {
            2
        }
    );
    let promote_command = format!("eval-gate-promote-{final_id}");
    let rollback_command = format!("eval-gate-rollback-{final_id}");
    assert_eq!(
        ctl.data.commands.contains_key(&promote_command),
        !(fail_guard && pre_guard)
    );
    assert_eq!(
        ctl.data.commands.contains_key(&rollback_command),
        fail_guard && !pre_guard
    );
    let (_, gate_receipt) = req(
        &server,
        reqwest::Method::GET,
        &format!("/api/v1/gates/{final_id}"),
        Value::Null,
    )
    .await;
    if pre_guard {
        assert_eq!(gate_receipt["guard_before_activation"], true);
        assert_eq!(
            gate_receipt["guard_diagnosis"]["verdict"],
            if fail_guard { "rejected" } else { "passed" }
        );
        if fail_guard {
            assert!(gate_receipt.get("promoted_generation").is_none());
            assert!(gate_receipt.get("rollback_receipt").is_none());
        }
    }
    let bundle = parent.control().export(&chosen).await.unwrap();
    let ProgramDefinition::Workflow { document, .. } = &bundle.document.programs["main"] else {
        panic!("not workflow")
    };
    assert_eq!(document.workflows[0].nodes.len(), 2);
    assert!(
        bundle
            .document
            .modules
            .iter()
            .any(|m| m.reference.id == "worker-b")
    );
    assert!(
        !bundle
            .document
            .modules
            .iter()
            .any(|m| m.reference.id == "worker-a")
    );
    let generation = active.generation;
    let active_release = active.release.clone();
    let replay = {
        let e = evidence.lock().unwrap();
        let other = unwrap_tool_ok(&e["eval1"]);
        json!({"replay":{"gate_id":final_id,"chosen":chosen,"eval_id":eval_id,
            "other":other["candidate_release"],"other_eval_id":other["eval_id"]}})
        .to_string()
    };
    server.task.abort();
    let _ = (&mut server.task).await;
    drop(server);
    stop.cancel();
    worker.await.unwrap();
    drop(parent);

    // Reopen the durable stores and retry both the chosen and an alternative
    // selection. The one-shot identity survives process/Host replacement.
    let mut reg = native::registry(Arc::new(NoCredentials)).unwrap();
    reg.register_factory(Arc::new(WorkerFactory)).unwrap();
    reg.register_factory(Arc::new(OptimizationFactory {
        evidence: evidence.clone(),
        fail_guard,
    }))
    .unwrap();
    let parent = build_campaign_host(
        ServerBuilder::new(dir.path(), auth())
            .with_registry(reg)
            .with_evolution_profiles(vec![profile])
            .with_case_host_provider(provider),
        urls,
    )
    .await;
    let server = serve(parent.router()).await;
    let stop = CancellationToken::new();
    let worker = tokio::spawn({
        let parent = parent.clone();
        let stop = stop.clone();
        async move { parent.run_worker(stop, 2).await.unwrap() }
    });
    let (status, body) = req(
        &server,
        reqwest::Method::POST,
        "/api/v1/runs",
        json!({
            "run_id":"optimization-reopen","thread_id":"optimization-reopen",
            "system":"structure-optimizer","program":"main","text":replay
        }),
    )
    .await;
    assert!(matches!(status, 200 | 202), "{body}");
    let reopened = wait_structural_campaign_result(&server, "optimization-reopen", &evidence).await;
    let (status, reopened_baseline) = req(
        &server,
        reqwest::Method::GET,
        &format!("/api/v1/evals/{eval_id}?include_cases=true&case_arm=baseline"),
        Value::Null,
    )
    .await;
    assert_eq!(status, 200, "{reopened_baseline}");
    assert_eq!(reopened_baseline, baseline_cases);

    assert_eq!(reopened["status"], "completed", "{reopened}");
    assert_eq!(
        reopened["outcome"]["output"], "optimization-recovered",
        "{reopened}"
    );
    {
        let e = evidence.lock().unwrap();
        for id in ["reopened_gate", "reopened_same"] {
            let g = unwrap_tool_ok(&e[id]);
            assert_eq!(g["gate_id"], final_id);
            assert_eq!(g["eval_id"], eval_id);
            assert_eq!(g["state"], guard_state);
        }
        assert!(
            e["reopened_other"]
                .to_string()
                .contains("evolution_final_selection_conflict")
        );
        assert_eq!(
            unwrap_tool_ok(&e["reopened_trial"])["baseline_release"],
            baseline
        );
        if fail_guard {
            assert!(
                e["reopened_export"]
                    .to_string()
                    .contains("evolution_export_denied")
            );
        } else {
            assert_eq!(
                unwrap_tool_ok(&e["reopened_export"])["system"]["digest"],
                chosen
            );
        }
    }
    let (_, guard_after) = req(
        &server,
        reqwest::Method::GET,
        &format!("/api/v1/gates/{final_id}?include_cases=true"),
        Value::Null,
    )
    .await;
    assert_eq!(guard_after, guard, "guard case must not rerun");
    let ctl = parent.control().inspect().await.unwrap().unwrap();
    assert_eq!(ctl.data.active[TARGET].generation, generation);
    assert_eq!(ctl.data.active[TARGET].release, active_release);
    stop.cancel();
    worker.await.unwrap();
}

#[tokio::test]
async fn structural_optimization_paired_trials_select_one_final_guard() {
    optimization_campaign(false, false, GuardRace::None, None).await;
}

#[tokio::test]
async fn structural_optimization_guard_rollback_still_seals_campaign() {
    optimization_campaign(true, false, GuardRace::None, None).await;
}

#[cfg(all(feature = "network-runtime-storage", feature = "network-eval-storage"))]
#[tokio::test]
#[ignore = "requires disposable PostgreSQL structural optimization runtime and Eval databases"]
async fn postgres_structural_optimization_paired_trials_pre_activation_guard() {
    let rt = std::env::var("NOFY_TEST_STRUCT_OPT_POSTGRES_RUNTIME_URL").unwrap();
    let ev = std::env::var("NOFY_TEST_STRUCT_OPT_POSTGRES_EVAL_URL").unwrap();
    optimization_campaign(false, true, GuardRace::None, Some((&rt, &ev))).await;
}

#[cfg(all(feature = "network-runtime-storage", feature = "network-eval-storage"))]
#[tokio::test]
#[ignore = "requires disposable MySQL structural optimization runtime and Eval databases"]
async fn mysql_structural_optimization_pre_activation_rejection_still_seals_campaign() {
    let rt = std::env::var("NOFY_TEST_STRUCT_OPT_MYSQL_RUNTIME_URL").unwrap();
    let ev = std::env::var("NOFY_TEST_STRUCT_OPT_MYSQL_EVAL_URL").unwrap();
    optimization_campaign(true, true, GuardRace::None, Some((&rt, &ev))).await;
}

#[tokio::test]
async fn structural_optimization_pre_guard_passes_and_activates_once() {
    optimization_campaign(false, true, GuardRace::None, None).await;
}

#[tokio::test]
async fn structural_optimization_pre_guard_rejects_without_activation() {
    optimization_campaign(true, true, GuardRace::None, None).await;
}

#[tokio::test]
async fn structural_optimization_pre_guard_abort_never_activates() {
    optimization_campaign(false, true, GuardRace::Abort, None).await;
}
#[tokio::test]
async fn structural_optimization_pre_guard_competing_activation_supersedes() {
    optimization_campaign(false, true, GuardRace::CompetingActivation, None).await;
}
