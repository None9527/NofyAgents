//! Combined structured + confined process case contract. The model is scripted,
//! but the file modules, file effects, approvals, sandbox and verifier are real.
use super::*;
use nofy_agent_eval::{CaseHostProvider, CaseHostRequest, EvalCaseSpec, EvalEngine};
use nofy_agent_runtime::system::{SystemBundle, SystemDocument, content_digest};
use nofy_server::case_host::{
    CaseHostSetup, IndependentCaseBlueprint, IndependentCaseHostProvider,
    leaf_process::{LeafProcessGrant, RuntimeMountGrant},
};
use std::sync::atomic::{AtomicUsize, Ordering};

const BEFORE: &str = "def doubled(value):\n    return value + 1\n";
const AFTER: &str = "def doubled(value):\n    return value * 2\n";
const PLAN: &str = "Read repair.py and replace return value + 1 with return value * 2.";

fn r(id: &str) -> Value {
    json!({"id":id,"version":"1"})
}

fn grant() -> nofy_protocol::StructuralBuildGrant {
    serde_json::from_value(json!({
        "entry_program":"main","programs":{"main":["workflow"]},
        "max_workflow_nodes":3,"max_workflow_agents":2,"max_workflows":1,
        "max_tool_runtimes":0,"max_parallelism":1,"max_loop_iterations":0
    }))
    .unwrap()
}

struct CodingModel(Arc<AtomicUsize>);
#[async_trait::async_trait]
impl Model for CodingModel {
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
        self.0.fetch_add(1, Ordering::SeqCst);
        if request
            .messages
            .iter()
            .any(|m| matches!(m,Message::User{content} if content=="fixture provider truncation"))
        {
            return Err(RuntimeError::ModelFailure(
                nofy_agent_runtime::model::ModelFailure {
                    category: "protocol".into(),
                    code: Some("completion_length".into()),
                    message: "fixture-private-provider-message".into(),
                    status: None,
                    retryable: false,
                    retry_after_ms: None,
                    details: json!({"_model_runtime_failure_usage":{"input_tokens":10,"output_tokens":5,"physical_requests":1},
                    "raw":"fixture-private-arguments"}),
                },
            ));
        }
        if request.messages.iter().any(
            |m| matches!(m,Message::User{content} if content=="fixture partial transport failure"),
        ) {
            return Err(RuntimeError::ModelFailure(
                nofy_agent_runtime::model::ModelFailure {
                    category: "transport".into(),
                    code: Some("response_transport".into()),
                    message: "fixture-private-transport".into(),
                    status: None,
                    retryable: false,
                    retry_after_ms: None,
                    details: json!({"_model_runtime_partial_usage":{"dispatched_requests":2,
                        "unclassified_requests":1,"discarded_responses":[{"request":1,"input_tokens":10,"output_tokens":5}]},
                        "raw":"fixture-private-transport-data"}),
                },
            ));
        }
        let planner = request
            .messages
            .iter()
            .any(|m| matches!(m,Message::System{content} if content.contains("Read-only planner")));
        let names: std::collections::BTreeSet<_> = request
            .tools
            .iter()
            .map(|t| t.function.name.as_str())
            .collect();
        let permitted = if planner {
            std::collections::BTreeSet::from(["read_file"])
        } else {
            std::collections::BTreeSet::from(["read_file", "edit_file"])
        };
        if names != permitted {
            return Err(RuntimeError::Composition(format!(
                "unexpected role tool catalog: {names:?}"
            )));
        }
        let baseline = request.messages.iter().any(|m|
            matches!(m, Message::System { content } if content.contains("Single-agent baseline;")));
        if !planner
            && !baseline
            && !request
                .messages
                .iter()
                .any(|m| matches!(m,Message::User{content} if content.contains(PLAN)))
        {
            return Err(RuntimeError::Composition(
                "coder never received planner output".into(),
            ));
        }
        let read_id = if planner {
            "planner-read"
        } else {
            "coder-read"
        };
        let mut response = if let Some(read) = tool_result(&request, read_id) {
            let read = unwrap_tool_ok(&read);
            if read["ok"] != true || read["result"]["text"] != BEFORE {
                return Err(RuntimeError::Tool(format!(
                    "workspace read was not the expected fixture: {read}"
                )));
            }
            let sha = read["result"]["sha256"]
                .as_str()
                .ok_or_else(|| RuntimeError::Tool("missing read digest".into()))?;
            if planner {
                if let Some(deny) = tool_result(&request, "planner-write-denied") {
                    if !deny.to_string().contains("unregistered tool: edit_file") {
                        return Err(RuntimeError::Tool(format!(
                            "planner escaped tool slot: {deny}"
                        )));
                    }
                    ModelResponse {
                        output: PLAN.into(),
                        ..Default::default()
                    }
                } else {
                    // A model can hallucinate a valid write call even though
                    // it was never granted that dispatch. It must be rejected
                    // before touching the real retained file.
                    tool_call(
                        "planner-write-denied",
                        "edit_file",
                        json!({
                            "path":"repair.py","expected_sha256":sha,"edits":[{"old_text":"return value + 1","new_text":"return -999","expected_count":1}]
                        }),
                    )
                }
            } else if let Some(edited) = tool_result(&request, "coder-edit") {
                if unwrap_tool_ok(&edited)["ok"] != true {
                    return Err(RuntimeError::Tool(format!("real edit failed: {edited}")));
                }
                ModelResponse {
                    output: "Repaired the implementation; verifier must test it.".into(),
                    ..Default::default()
                }
            } else {
                tool_call(
                    "coder-edit",
                    "edit_file",
                    json!({
                        "path":"repair.py","expected_sha256":sha,"edits":[{"old_text":"return value + 1","new_text":"return value * 2","expected_count":1}]
                    }),
                )
            }
        } else {
            tool_call(read_id, "read_file", json!({"path":"repair.py"}))
        };
        response.input_tokens = 17;
        response.output_tokens = 5;
        Ok(response)
    }
}
struct CodingFactory(Arc<AtomicUsize>);
impl ModuleFactory for CodingFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            factory: "host.coding_workflow_fixture_model".into(),
            revision: "1".into(),
            kind: ModuleKind::Model,
            config_schema: json!({"type":"object","additionalProperties":false}),
            input_schema: None,
            output_schema: None,
            dependencies: Default::default(),
            required_capabilities: Default::default(),
        }
    }
    fn build(
        &self,
        _: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, RuntimeError> {
        Ok(ModuleInstance::Model(Arc::new(CodingModel(self.0.clone()))))
    }
}
struct Setup(Arc<AtomicUsize>);
#[async_trait::async_trait]
impl CaseHostSetup for Setup {
    fn identity(&self) -> &str {
        "structured-coding-workflow-fixture/v1"
    }
    fn registry(&self) -> nofy_agent_host::Result<Option<ModuleRegistry>> {
        let mut reg = native::registry(Arc::new(NoCredentials))?;
        reg.register_factory(Arc::new(CodingFactory(self.0.clone())))?;
        Ok(Some(reg))
    }
}

fn fixture_doc(workspace: &Path, root: &Path) -> (SystemDocument, LeafProcessGrant) {
    let helper = nofy_sandbox::locate_daemon_binary().unwrap();
    let helper_digest = format!("{:x}", Sha256::digest(std::fs::read(&helper).unwrap()));
    let paths: Vec<_> = [
        ("usr", true),
        ("lib", true),
        ("lib64", true),
        ("etc/ld.so.cache", false),
    ]
    .into_iter()
    .map(|(p, e)| (root.join(p), e))
    .filter(|(p, _)| p.exists())
    .collect();
    let mounts = paths
        .iter()
        .map(|(path, execute)| RuntimeMountGrant {
            path: path.clone(),
            canonical_path: path.canonicalize().unwrap(),
            execute: *execute,
        })
        .collect();
    let files = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../modules/workspace/files");
    let manifest_text = std::fs::read_to_string(files.join("manifest.json")).unwrap();
    let manifest: Value = serde_json::from_str(&manifest_text).unwrap();
    let mut modules = vec![
        json!({"reference":r("model"),"factory":"host.coding_workflow_fixture_model","config":{}}),
        json!({"reference":r("planner-prompt"),"factory":"prompt.static","config":{"text":"Read-only planner; inspect the source and propose the exact repair."}}),
        json!({"reference":r("coder-prompt"),"factory":"prompt.static","config":{"text":"Coder; take the original task and plan; edit only source files."}}),
        json!({"reference":r("baseline-prompt"),"factory":"prompt.static","config":{"text":"Single-agent baseline; inspect the source, reason and repair it. Edit source only."}}),
        json!({"reference":r("task-plan-adapter"),"factory":"prompt.document","config":{
            "fragments":[{"id":"bind","content":{"kind":"template","text":"Original task:\n{{ task }}\nInspection plan:\n{{ plan }}"},
                          "source":{"kind":"inline","reference":"operator-task-plan","version":"1"}}],
            "variable_schema":{"type":"object","properties":{"task":{"type":"string"},"plan":{"type":"string"}},
                "required":["task","plan"],"additionalProperties":false}}}),
        json!({"reference":r("files.cwd"),"factory":"binding.cwd","config":{"cwd":workspace}}),
        json!({"reference":r("files.project-read"),"factory":"resource.directory","config":{"path":workspace,"access":"read_only"}}),
        json!({"reference":r("files.project-write"),"factory":"resource.directory","config":{"path":workspace,"access":"read_write"}}),
        json!({"reference":r("files.runtime"),"factory":"resource.process_local",
            "config":{"executable":root.join("usr").join("bin").join("python3"),"prefix_args":["-s","-B","-u"],
                "env":{"PATH":"/usr/bin:/bin","LANG":"C.UTF-8"},
                "paths":paths.iter().map(|(path,execute)|json!({"path":path,"execute":execute})).collect::<Vec<_>>()}}),
        json!({"reference":r("files.files-code"),"factory":"resource.artifact","config":{"bundle":{"schema_version":1,"files":{
            "files.py":std::fs::read_to_string(files.join("files.py")).unwrap(),
            "workspace.py":std::fs::read_to_string(files.join("workspace.py")).unwrap(),
            "manifest.json":manifest_text}}}}),
        json!({"reference":r("files.file-sandbox"),"factory":"resource.process_sandbox","config":{"processes":"single"}}),
        json!({"reference":r("ledger"),"factory":"resource.budget","config":{}}),
        json!({"reference":r("quota"),"factory":"governance.budget","config":{"limits":{"max_model_calls":12,"max_total_tokens":65536}},
            "dependencies":{"budget":r("ledger")}}),
        json!({"reference":r("global-floor"),"factory":"policy.tool_scope","config":{"allowed":["workflow_execute","workflow_agent","read_file","edit_file"]}}),
        json!({"reference":r("planner-floor"),"factory":"policy.tool_scope","config":{"allowed":["read_file"]}}),
        json!({"reference":r("approval"),"factory":"policy.approval","config":{}}),
        json!({"reference":r("effect-approval"),"factory":"policy.on_tools","config":{"tools":["edit_file"]},"dependencies":{"policy":r("approval")}}),
    ];
    for (id, tool, dir) in [
        ("files.file-read", "read_file", "files.project-read"),
        ("files.file-edit", "edit_file", "files.project-write"),
    ] {
        modules.push(json!({"reference":r(id),"factory":"tool.process","config":manifest["tools"][tool],
            "dependencies":{"environment":r("files.runtime"),"artifact":r("files.files-code"),"sandbox":r("files.file-sandbox"),"workspace":r(dir)}}));
    }
    let doc=serde_json::from_value(json!({"schema_version":1,"name":"coding-workflow-fixture","modules":modules,
        "required_policies":[r("global-floor"),r("effect-approval")],"required_governance":[r("quota")],
        "programs":{"main":{"kind":"workflow","document":{"schema_version":1,"host":{"name":"coding-host"},
            "entry":r("flow"),
            "agents":[
                {"reference":r("planner"),"definition":{"name":"planner","model":r("model"),"prompt":r("planner-prompt"),
                    "tool_packs":[r("files.file-read")],"bindings":[r("files.cwd")],"policies":[r("planner-floor")],"settings":{"max_steps":8}}},
                {"reference":r("coder"),"definition":{"name":"coder","model":r("model"),"prompt":r("coder-prompt"),
                    "tool_packs":[r("files.file-read"),r("files.file-edit")],"bindings":[r("files.cwd")],"settings":{"max_steps":8}}}
            ],
            "workflows":[{"reference":r("flow"),"input_schema":{"type":"string"},"output_schema":{"type":"object"},"parallelism":1,
                "nodes":[
                    {"id":"inspect","action":{"kind":"agent","agent":r("planner")},"input":{"from":"input"}},
                    {"id":"bind","needs":["inspect"],"action":{"kind":"prompt","prompt":r("task-plan-adapter")},"input":{"from":"object","fields":{
                        "task":{"from":"input"},"plan":{"from":"node","node":"inspect","pointer":"/output"}}}},
                    {"id":"repair","needs":["bind"],"action":{"kind":"agent","agent":r("coder")},
                        "input":{"from":"node","node":"bind"}}
                ],"output":{"from":"object","fields":{"plan":{"from":"node","node":"inspect","pointer":"/output"},
                     "result":{"from":"node","node":"repair","pointer":"/output"}}}}]},"input":"default"}}})).unwrap();
    (
        doc,
        LeafProcessGrant {
            helper_path: helper,
            helper_digest,
            runtime_mounts: mounts,
        },
    )
}

fn case(id: &str) -> EvalCaseSpec {
    serde_json::from_value(json!({"id":id,"parameters":"Repair doubled(value) so it returns twice its argument.",
        "workspace":{"files":{"repair.py":BEFORE,"tests/test_repair.py":
            "import unittest\nfrom repair import doubled\nclass Tests(unittest.TestCase):\n def test_behavior(self):\n  self.assertEqual(doubled(3),6)\n  self.assertEqual(doubled(-4),-8)\n"},
            "readonly_paths":["tests"]},
        "verifier":{"program":"python3","args":["-B","-m","unittest","discover","-s","tests"],"processes":"single","timeout_ms":15000},
        "approval_policy":"auto_approve_effects","timeout_ms":90000,
        "assertions":{"expected_status":"completed","min_distinct_model_runs":2,
            "require_tool_calls":["read_file","edit_file"],"max_tool_errors":1,"max_malformed_tool_calls":1}})).unwrap()
}

#[tokio::test]
async fn structured_coding_leaf_executes_real_role_scoped_tools_and_clean_replay() {
    let parent_dir = private_tempdir();
    let original = private_tempdir();
    let parent_root = parent_dir.path().ancestors().last().unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    if !nofy_sandbox::platform_supported() {
        let placeholder = parent_root.join("runtime");
        let provider = IndependentCaseHostProvider::new(
            parent_dir.path().join("cases"),
            IndependentCaseBlueprint {
                pinned_module_digests: Default::default(),
                allow_prompt_changes: false,
                structure: Some(grant()),
                leaf_process: Some(LeafProcessGrant {
                    helper_path: placeholder.clone(),
                    helper_digest: "a".repeat(64),
                    runtime_mounts: vec![RuntimeMountGrant {
                        path: placeholder.clone(),
                        canonical_path: placeholder,
                        execute: true,
                    }],
                }),
            },
            Arc::new(Setup(count)),
        )
        .unwrap();
        let source:SystemBundle=serde_json::from_value(json!({"schema_version":1,
            "document":{"schema_version":1,"name":"unsupported","modules":[],"programs":{}},
            "lock":{"schema_version":1,"protocol":"unsupported","modules":[],"programs":{}},"digest":"a".repeat(64)})).unwrap();
        let fixture = case("unsupported");
        let req = CaseHostRequest::new(
            provider.profile(),
            "unsupported",
            "candidate",
            "unsupported",
            "main",
            &content_digest(&fixture).unwrap(),
            &source,
            30000,
        )
        .unwrap()
        .with_workspace(fixture.workspace.as_ref())
        .unwrap()
        .with_protected_parent_root(parent_dir.path());
        assert!(matches!(
            provider.open(req).await,
            Err(nofy_agent_eval::EvalError::IsolationUnavailable(_))
        ));
        return;
    }
    std::fs::write(original.path().join("repair.py"), "PARENT_SENTINEL").unwrap();
    let (document, leaf) = fixture_doc(original.path(), parent_root);
    let blueprint = IndependentCaseBlueprint {
        pinned_module_digests: document
            .modules
            .iter()
            .map(|m| content_digest(m).unwrap())
            .collect(),
        allow_prompt_changes: false,
        structure: Some(grant()),
        leaf_process: Some(leaf.clone()),
    };
    let cases_root = parent_dir.path().join("eval/case-hosts");
    let setup = Arc::new(Setup(count.clone()));
    let provider = Arc::new(
        IndependentCaseHostProvider::new(cases_root.clone(), blueprint.clone(), setup.clone())
            .unwrap(),
    );
    let parent = ServerBuilder::new(parent_dir.path(), auth())
        .with_registry(setup.registry().unwrap().unwrap())
        .with_case_host_provider(provider.clone())
        .with_loader_helper(&leaf.helper_path)
        .build()
        .await
        .unwrap();
    let bundle = parent
        .context()
        .prepare_candidate_document(document.clone())
        .await
        .unwrap();
    // Competent one-node comparator, same factory/pins/workflow kind/rights.
    // Separate case authority clones the same initial files and verifier.
    let mut baseline_document = serde_json::to_value(&document).unwrap();
    let graph = &mut baseline_document["programs"]["main"]["document"];
    let mut agent = graph["agents"][1].clone();
    agent["definition"]["prompt"] = r("baseline-prompt");
    graph["agents"] = json!([agent]);
    let entry = &mut graph["workflows"][0];
    entry["nodes"] = json!([{"id":"single","action":{"kind":"agent","agent":r("coder")},"input":{"from":"input"}}]);
    entry["output"] = json!({"from":"object","fields":{"result":{"from":"node","node":"single","pointer":"/output"}}});
    let baseline_bundle = parent
        .context()
        .prepare_candidate_document(serde_json::from_value(baseline_document).unwrap())
        .await
        .unwrap();

    // Pin validation is still applied to combined grants. The same source
    // module reference cannot silently broaden the read-only directory.
    let mut bad = document;
    let dir = bad
        .modules
        .iter_mut()
        .find(|m| m.reference.id == "files.project-read")
        .unwrap();
    dir.config["access"] = json!("read_write");
    let changed = parent
        .context()
        .prepare_candidate_document(bad)
        .await
        .unwrap();
    let sample = case("unguided");
    let request = CaseHostRequest::new(
        provider.profile(),
        "bad-pins",
        "candidate",
        "unguided",
        "main",
        &content_digest(&sample).unwrap(),
        &changed,
        30000,
    )
    .unwrap()
    .with_workspace(sample.workspace.as_ref())
    .unwrap()
    .with_protected_parent_root(parent.state_dir());
    let denied = provider
        .open(request)
        .await
        .err()
        .expect("broadened source pin accepted");
    assert!(
        denied
            .to_string()
            .contains("ungranted case module: files.project-read"),
        "{denied}"
    );

    let engine = EvalEngine::open(parent.state_dir())
        .unwrap()
        .with_case_host_provider(provider.clone());
    let mut unapproved = case("fail-on-pause");
    unapproved.approval_policy = Some(nofy_agent_eval::EvalApprovalPolicy::FailOnPause);
    let unapproved_result = engine
        .evaluate_locked_case(
            &parent.context(),
            provider.profile(),
            "coding-unapproved",
            &bundle,
            "main",
            &unapproved,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(
        !unapproved_result.passed && unapproved_result.status == "paused",
        "{unapproved_result:?}"
    );
    let paused = unapproved_result.case_runtime_observation.as_ref().unwrap();
    assert_eq!(
        paused.job_status,
        Some(nofy_agent_runtime::runtime_contract::JobStatus::Waiting),
        "{paused:?}"
    );
    assert!(!paused.closed_at_scored_record());
    assert!(
        paused
            .native_budget
            .as_ref()
            .is_some_and(|budget| !budget.no_native_reservations_observed()),
        "{paused:?}"
    );
    let untouched = nofy_agent_eval::verifier::PreparedWorkspace::reopen_durable(
        unapproved.workspace.as_ref().unwrap(),
        &cases_root.join(&unapproved_result.case_evidence.as_ref().unwrap().authority),
    )
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(untouched.root().join("repair.py")).unwrap(),
        BEFORE
    );
    drop(untouched);
    let mut truncated = case("truncated-provider");
    truncated.parameters = Some(json!("fixture provider truncation"));
    let failed = engine
        .evaluate_locked_case(
            &parent.context(),
            provider.profile(),
            "coding-truncated",
            &bundle,
            "main",
            &truncated,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(!failed.passed);
    assert_eq!(failed.business_passed, Some(false));
    let proof = failed
        .model_failure_evidence
        .as_ref()
        .expect("operator failure archive");
    assert_eq!(
        Some(proof.root_evidence_digest.as_str()),
        failed.case_evidence_digest.as_deref()
    );
    let leaf_receipt = proof
        .receipts
        .iter()
        .find(|r| r.code.as_deref() == Some("completion_length"))
        .expect("nested leaf failure code");
    assert_ne!(leaf_receipt.run_id, failed.run_id);
    assert_eq!(leaf_receipt.category, "protocol");
    assert!(!leaf_receipt.retryable);
    let usage = leaf_receipt.confirmed_response_usage.as_ref().unwrap();
    assert_eq!(
        (
            usage.input_tokens,
            usage.output_tokens,
            usage.physical_requests
        ),
        (10, 5, 1)
    );
    let projected = serde_json::to_string(proof).unwrap();
    assert!(!projected.contains("fixture-private"));
    let failed_replay = engine
        .evaluate_locked_case(
            &parent.context(),
            provider.profile(),
            "coding-truncated",
            &bundle,
            "main",
            &truncated,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        failed.model_failure_evidence,
        failed_replay.model_failure_evidence
    );

    let mut mixed = case("mixed-transport");
    mixed.parameters = Some(json!("fixture partial transport failure"));
    let mixed_failure = engine
        .evaluate_locked_case(
            &parent.context(),
            provider.profile(),
            "coding-mixed-transport",
            &bundle,
            "main",
            &mixed,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(!mixed_failure.passed);
    assert!(!mixed_failure.usage_evidence_complete);
    let interrupted_model = mixed_failure.case_runtime_observation.as_ref().unwrap();
    assert!(
        !interrupted_model.closed_at_scored_record(),
        "{interrupted_model:?}"
    );

    let proof = mixed_failure.model_failure_evidence.as_ref().unwrap();
    let mixed_leaf = proof
        .receipts
        .iter()
        .find(|r| r.code.as_deref() == Some("response_transport"))
        .unwrap();
    assert_ne!(mixed_leaf.run_id, mixed_failure.run_id);
    assert_eq!(mixed_leaf.category, "transport");
    assert!(mixed_leaf.confirmed_response_usage.is_none());
    let partial = mixed_leaf.partial_response_usage.as_ref().unwrap();
    assert_eq!(
        (partial.dispatched_requests, partial.unclassified_requests),
        (2, 1)
    );
    assert_eq!(partial.discarded_responses.len(), 1);
    let discarded = &partial.discarded_responses[0];
    assert_eq!(
        (
            discarded.request,
            discarded.input_tokens,
            discarded.output_tokens
        ),
        (1, 10, 5)
    );
    assert!(
        !serde_json::to_string(proof)
            .unwrap()
            .contains("fixture-private")
    );
    let replay = engine
        .evaluate_locked_case(
            &parent.context(),
            provider.profile(),
            "coding-mixed-transport",
            &bundle,
            "main",
            &mixed,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        mixed_failure.model_failure_evidence,
        replay.model_failure_evidence
    );
    // Use the actual projected leaf failure, not a separately fabricated
    // storage payload. Independent case replay above and durable Eval
    // archive round-trip below exercise different storage boundaries.
    assert_eq!(mixed_failure.metrics.total_confirmed_tokens, 0);
    let archive_id = format!("mixed-usage-{}", mixed_failure.run_id);
    engine
        .store()
        .save_case_result(&archive_id, "candidate", None, &mixed_failure)
        .await
        .unwrap();
    let reopened = nofy_agent_eval::EvalStore::open(parent.state_dir()).unwrap();
    let rows = reopened
        .load_case_results(&archive_id, "candidate")
        .await
        .unwrap();
    assert_eq!(rows.get(&mixed_failure.case_id), Some(&mixed_failure));
    #[cfg(feature = "network-eval-storage")]
    {
        // The native DB integration script provides disposable URLs. A
        // normal three-platform test still exercises the SQLite archive.
        let pg = std::env::var("NOFY_TEST_CASE_HOST_POSTGRES_EVAL_URL");
        let mysql = std::env::var("NOFY_TEST_CASE_HOST_MYSQL_EVAL_URL");
        match (pg, mysql) {
            (Ok(pg), Ok(mysql)) => {
                for (name, url) in [("PostgreSQL", pg), ("MySQL", mysql)] {
                    let scratch = private_tempdir();
                    let store = nofy_agent_eval::EvalStore::with_backend(
                        scratch.path(),
                        Arc::new(
                            nofy_agent_eval::NetworkEvalBackend::connect(&url)
                                .await
                                .unwrap(),
                        ),
                    )
                    .unwrap();
                    store
                        .save_case_result(&archive_id, "candidate", None, &mixed_failure)
                        .await
                        .unwrap();
                    drop(store);
                    let reopened = nofy_agent_eval::EvalStore::with_backend(
                        scratch.path(),
                        Arc::new(
                            nofy_agent_eval::NetworkEvalBackend::connect(&url)
                                .await
                                .unwrap(),
                        ),
                    )
                    .unwrap();
                    let retained = reopened
                        .load_case_results(&archive_id, "candidate")
                        .await
                        .unwrap();
                    assert_eq!(retained.get(&mixed_failure.case_id), Some(&mixed_failure));
                    eprintln!("mixed transport failure evidence archive verified on {name}");
                }
            }
            (Err(std::env::VarError::NotPresent), Err(std::env::VarError::NotPresent)) => {}
            _ => panic!("native archive qualification requires both disposable database URLs"),
        }
    }

    let sample = case("train");
    let first = engine
        .evaluate_locked_case(
            &parent.context(),
            provider.profile(),
            "coding-trial",
            &bundle,
            "main",
            &sample,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    if !first.passed {
        let request = CaseHostRequest::new(
            provider.profile(),
            "coding-trial",
            "standalone",
            "train",
            "main",
            &content_digest(&sample).unwrap(),
            &bundle,
            90000,
        )
        .unwrap()
        .with_workspace(sample.workspace.as_ref())
        .unwrap()
        .with_protected_parent_root(parent.state_dir());
        if let Ok(lease) = provider.open(request).await {
            eprintln!(
                "RECOVERY {}",
                lease
                    .context()
                    .inspect_run(&first.run_id, nofy_protocol::RunInspectView::Recovery)
                    .await
                    .unwrap()
            );
            eprintln!(
                "CHILDREN {:?}",
                lease
                    .context()
                    .history()
                    .children(&first.run_id)
                    .await
                    .unwrap()
            );
            eprintln!(
                "ROOT OUTCOME {:?}",
                lease
                    .context()
                    .history()
                    .execution_record(&first.run_id)
                    .await
                    .unwrap()
                    .map(|r| r.outcome)
                    .and_then(|o| o)
                    .map(|o| match o {
                        nofy_agent_runtime::RunOutcome::Paused { reason, .. } => reason,
                        _ => Value::Null,
                    })
            );
            lease.close().await.unwrap();
        }
    }
    assert!(first.passed, "{first:?}");
    assert_eq!(first.distinct_model_runs, Some(2));
    assert_eq!(first.business_passed, Some(true));
    assert_eq!(first.tool_contract_passed, Some(true));
    assert_eq!(
        first.metrics.tool_errors, 1,
        "unregistered planner write must fail"
    );
    assert!(first.case_verifier_evidence.is_some());
    assert_ne!(
        first.case_effective_release.as_deref(),
        Some(bundle.digest.as_str())
    );
    let first_calls = count.load(Ordering::SeqCst);
    assert!(first_calls >= 6);
    let workspace = nofy_agent_eval::verifier::PreparedWorkspace::reopen_durable(
        sample.workspace.as_ref().unwrap(),
        &cases_root.join(&first.case_evidence.as_ref().unwrap().authority),
    )
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(workspace.root().join("repair.py")).unwrap(),
        AFTER
    );
    assert_eq!(
        std::fs::read_to_string(original.path().join("repair.py")).unwrap(),
        "PARENT_SENTINEL"
    );
    drop(workspace);
    let replay = engine
        .evaluate_locked_case(
            &parent.context(),
            provider.profile(),
            "coding-trial",
            &bundle,
            "main",
            &sample,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(first.case_evidence_digest, replay.case_evidence_digest);
    assert_eq!(first.case_verifier_evidence, replay.case_verifier_evidence);
    assert_eq!(
        count.load(Ordering::SeqCst),
        first_calls,
        "replayed model/effect"
    );
    assert_eq!(
        first.workflow_handoff_evidence,
        replay.workflow_handoff_evidence
    );
    let proof = first
        .workflow_handoff_evidence
        .as_ref()
        .expect("linked handoff evidence");
    assert_eq!(proof.upstream.node, "inspect");
    assert_eq!(proof.downstream.node, "repair");
    assert_eq!(proof.adapter_node, "bind");
    assert_ne!(proof.upstream.run_id, proof.downstream.run_id);

    // Same task assertions for the single and split Agents. A separate
    // candidate-only gate condition cannot rewrite the baseline's success.
    let mut shared = case("paired-code");
    shared.assertions.min_distinct_model_runs = None;
    let single = engine
        .evaluate_locked_case(
            &parent.context(),
            provider.profile(),
            "paired-baseline",
            &baseline_bundle,
            "main",
            &shared,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let split = engine
        .evaluate_locked_case(
            &parent.context(),
            provider.profile(),
            "paired-candidate",
            &bundle,
            "main",
            &shared,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(
        single.passed && split.passed,
        "single={single:?} split={split:?}"
    );
    assert_eq!(single.distinct_model_runs, Some(1));
    assert_eq!(split.distinct_model_runs, Some(2));
    assert!(single.workflow_handoff_evidence.is_none());
    assert!(split.workflow_handoff_evidence.is_some());
    assert_ne!(single.run_id, split.run_id);
    let thresholds: nofy_agent_eval::EvalThresholds = serde_json::from_value(json!({
        "min_pass_rate":1.0,"forbid_any_regression":true,
        "candidate_workflow_handoff":{"model":"model","shared_bindings":["files.cwd"],"adapter":"task-plan-adapter",
            "upstream_tool_packs":["files.file-read"],"downstream_tool_packs":["files.file-read","files.file-edit"],
            "upstream_required_policies":["planner-floor"],"task_field":"task","handoff_field":"plan"}
    })).unwrap();
    let baseline: BTreeMap<_, _> = [(shared.id.clone(), single)].into();
    let report = |result: nofy_agent_eval::CaseExecutionResult| {
        nofy_agent_eval::trace::evaluate_ab_gate(
            "paired".into(),
            nofy_agent_eval::EvalStage::Completed,
            nofy_agent_eval::EvalSubject {
                system: "coding-workflow-fixture".into(),
                program: "main".into(),
                baseline_release: Some(baseline_bundle.digest.clone()),
                candidate_release: bundle.digest.clone(),
                changed_modules: vec![],
            },
            std::slice::from_ref(&shared),
            &[(shared.id.clone(), result)].into(),
            Some(&baseline),
            false,
            &thresholds,
        )
        .unwrap()
        .0
    };
    let qualified = report(split.clone());
    assert_eq!(qualified.verdict, nofy_agent_eval::EvalVerdict::Passed);
    assert_eq!(qualified.ab_summary.baseline_passed, Some(1));
    assert_eq!(qualified.ab_summary.candidate_passed, 1);
    let mut missing_link = split.clone();
    missing_link.workflow_handoff_evidence = None;
    let denied = report(missing_link);
    assert_eq!(denied.ab_summary.candidate_passed, 1);
    assert_eq!(denied.ab_summary.baseline_passed, Some(1));
    assert_eq!(denied.verdict, nofy_agent_eval::EvalVerdict::Rejected);
    assert!(
        denied
            .ab_summary
            .threshold_breaches
            .iter()
            .any(|b| b.contains("candidate_workflow_handoff"))
    );
    let mut mismatched = split;
    mismatched
        .workflow_handoff_evidence
        .as_mut()
        .unwrap()
        .adapter
        .id = "wrong-adapter".into();
    assert_eq!(
        report(mismatched).verdict,
        nofy_agent_eval::EvalVerdict::Rejected
    );

    let mut wrong = shared.clone();
    wrong.workspace.as_mut().unwrap().files.insert("tests/test_repair.py".into(),
        "import unittest\nfrom repair import doubled\nclass Tests(unittest.TestCase):\n def test_wrong(self):\n  self.assertEqual(doubled(3),9)\n".into());
    let incorrect = engine
        .evaluate_locked_case(
            &parent.context(),
            provider.profile(),
            "paired-wrong",
            &bundle,
            "main",
            &wrong,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(incorrect.distinct_model_runs, Some(2));
    assert!(incorrect.workflow_handoff_evidence.is_some());
    assert_eq!(incorrect.business_passed, Some(false));
    assert!(!incorrect.passed);
    let completed_but_failed = incorrect.case_runtime_observation.as_ref().unwrap();
    assert!(
        completed_but_failed.closed_at_scored_record(),
        "{completed_but_failed:?}"
    );
    assert_eq!(
        report(incorrect).verdict,
        nofy_agent_eval::EvalVerdict::Rejected
    );
    drop(engine);
    drop(parent);
    let retired = private_tempdir();
    std::fs::rename(original.path(), retired.path().join("original-retired")).unwrap();
    let clean = private_tempdir();
    let independent = Arc::new(
        IndependentCaseHostProvider::new(clean.path().join("cases"), blueprint, setup).unwrap(),
    );
    assert_eq!(provider.profile(), independent.profile());
    let host = ServerBuilder::new(clean.path(), auth())
        .with_loader_helper(&leaf.helper_path)
        .build()
        .await
        .unwrap();
    let evaluator = EvalEngine::open(host.state_dir())
        .unwrap()
        .with_case_host_provider(independent.clone());
    let result = evaluator
        .evaluate_locked_case(
            &host.context(),
            independent.profile(),
            "clean-coding",
            &bundle,
            "main",
            &case("fresh"),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(result.passed, "{result:?}");
    assert_eq!(result.distinct_model_runs, Some(2));
    assert!(result.case_verifier_evidence.is_some());
    assert_eq!(
        std::fs::read_to_string(retired.path().join("original-retired/repair.py")).unwrap(),
        "PARENT_SENTINEL"
    );
}

#[path = "coding_workflow/parallel_coding.rs"]
mod parallel_coding;
