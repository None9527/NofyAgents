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

struct WorkerModel;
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
        let output = if normalize {
            raw.trim().to_ascii_lowercase()
        } else {
            format!("LABEL:{}", raw)
        };
        Ok(ModelResponse {
            output,
            input_tokens: 5,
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
        Ok(ModuleInstance::Model(Arc::new(WorkerModel)))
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
            if tool_result(&request, id).is_none() {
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
    let result = wait_run_result(&server, "structure-builder").await;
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
