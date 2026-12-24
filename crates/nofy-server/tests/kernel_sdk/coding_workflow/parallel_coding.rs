//! Two independent read-only analyses overlap; a single effect-bearing
//! integrator is admitted only after both outputs and the task are joined.
//! Scripted model, actual file tools, immutable test fixture and verifier.
use super::*;
use nofy_agent_runtime::events::{RunEvent, read_history_page};

use nofy_agent_eval::case_host::finalization::{
    FinalizeStandaloneCase, RetainedCaseAbandonment, finalize_standalone_case,
};
struct DropFirstFinalizationReceipt<'a> {
    inner: &'a IndependentCaseHostProvider,
    calls: AtomicUsize,
}
#[async_trait::async_trait]
impl CaseHostProvider for DropFirstFinalizationReceipt<'_> {
    fn validate_profile(&self, profile: &str) -> nofy_agent_eval::Result<()> {
        self.inner.validate_profile(profile)
    }
    async fn open(
        &self,
        _: CaseHostRequest,
    ) -> nofy_agent_eval::Result<nofy_agent_eval::CaseHostLease> {
        Err(nofy_agent_eval::EvalError::Unavailable(
            "finalization must not open a worker".into(),
        ))
    }
    async fn abandon_retained(
        &self,
        request: RetainedCaseAbandonment,
    ) -> nofy_agent_eval::Result<nofy_agent_runtime::runtime_contract::Abandonment> {
        let receipt = self.inner.abandon_retained(request).await?;
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(nofy_agent_eval::EvalError::Unavailable(
                "synthetic lost native response before parent receipt".into(),
            ));
        }
        Ok(receipt)
    }
}

const PRICING: &str = "def line_total(price, quantity):\n    return price + quantity\n";
const RECEIPT: &str = "from pricing import line_total\ndef total(lines):\n    return sum(line_total(qty, qty) for price, qty in lines)\n";
const FIX_PRICE: &str = "Use price multiplied by quantity.";
const FIX_RECEIPT: &str = "Pass the original price and quantity.";
const TASK: &str = "Repair line totals and receipt aggregation together.";

struct ParallelState {
    rendezvous: tokio::sync::Barrier,
    calls: AtomicUsize,
    registry_calls: AtomicUsize,
}
impl Default for ParallelState {
    fn default() -> Self {
        Self {
            rendezvous: tokio::sync::Barrier::new(2),
            calls: AtomicUsize::new(0),
            registry_calls: AtomicUsize::new(0),
        }
    }
}
struct ParallelModel(Arc<ParallelState>);
#[async_trait::async_trait]
impl Model for ParallelModel {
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
        self.0.calls.fetch_add(1, Ordering::SeqCst);
        let system = |marker: &str| {
            request
                .messages
                .iter()
                .any(|m| matches!(m, Message::System { content } if content.contains(marker)))
        };
        let specialist = if system("Pricing specialist") {
            Some(("pricing.py", PRICING, FIX_PRICE))
        } else if system("Receipt specialist") {
            Some(("receipt.py", RECEIPT, FIX_RECEIPT))
        } else {
            None
        };
        let catalog: std::collections::BTreeSet<_> = request
            .tools
            .iter()
            .map(|t| t.function.name.as_str())
            .collect();
        let mut response = if let Some((file, before, plan)) = specialist {
            assert_eq!(catalog, ["read_file"].into_iter().collect());
            if let Some(read) = tool_result(&request, "inspect") {
                if unwrap_tool_ok(&read)["result"]["text"] != before {
                    return Err(RuntimeError::Tool(
                        "specialist observed wrong initial source".into(),
                    ));
                }
                ModelResponse {
                    output: plan.into(),
                    ..Default::default()
                }
            } else {
                // A serial execution cannot pass this barrier. Use finite
                // timeout so a broken scheduler returns an explicit error.
                tokio::time::timeout(Duration::from_secs(10), self.0.rendezvous.wait())
                    .await
                    .map_err(|_| {
                        RuntimeError::Composition("independent model calls did not overlap".into())
                    })?;
                tool_call("inspect", "read_file", json!({"path":file}))
            }
        } else {
            assert_eq!(catalog, ["read_file", "edit_file"].into_iter().collect());
            if !system("Unified control coder") && !request.messages.iter().any(|m| {
                matches!(m, Message::User { content } if content.contains(TASK)&&content.contains(FIX_PRICE)&&content.contains(FIX_RECEIPT))
            }) {return Err(RuntimeError::Composition("missing linked analyses or original task".into()));}
            let mut next = None;
            for (read, write, file, old, new, before) in [
                (
                    "read-price",
                    "edit-price",
                    "pricing.py",
                    "return price + quantity",
                    "return price * quantity",
                    PRICING,
                ),
                (
                    "read-receipt",
                    "edit-receipt",
                    "receipt.py",
                    "line_total(qty, qty)",
                    "line_total(price, qty)",
                    RECEIPT,
                ),
            ] {
                if let Some(edited) = tool_result(&request, write) {
                    if unwrap_tool_ok(&edited)["ok"] != true {
                        return Err(RuntimeError::Tool("integrator edit failed".into()));
                    }
                    continue;
                }
                next = Some(if let Some(value) = tool_result(&request, read) {
                    let result = unwrap_tool_ok(&value);
                    if result["result"]["text"] != before {
                        return Err(RuntimeError::Tool("wrong initial workspace".into()));
                    }
                    let sha = result["result"]["sha256"]
                        .as_str()
                        .ok_or_else(|| RuntimeError::Tool("missing SHA".into()))?;
                    tool_call(
                        write,
                        "edit_file",
                        json!({"path":file,"expected_sha256":sha,
                        "edits":[{"old_text":old,"new_text":new,"expected_count":1}]}),
                    )
                } else {
                    tool_call(read, "read_file", json!({"path":file}))
                });
                break;
            }
            next.unwrap_or_else(|| ModelResponse {
                output: "Integrated changes; external verification pending.".into(),
                ..Default::default()
            })
        };
        response.input_tokens = 17;
        response.output_tokens = 5;
        Ok(response)
    }
}
struct ParallelFactory(Arc<ParallelState>);
impl ModuleFactory for ParallelFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        CodingFactory(Arc::new(AtomicUsize::new(0))).descriptor()
    }
    fn build(
        &self,
        _: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, RuntimeError> {
        Ok(ModuleInstance::Model(Arc::new(ParallelModel(
            self.0.clone(),
        ))))
    }
}
struct ParallelSetup(Arc<ParallelState>);
#[async_trait::async_trait]
impl CaseHostSetup for ParallelSetup {
    fn identity(&self) -> &str {
        "parallel-coding-fixture/v1"
    }
    fn registry(&self) -> nofy_agent_host::Result<Option<ModuleRegistry>> {
        self.0.registry_calls.fetch_add(1, Ordering::SeqCst);
        let mut registry = native::registry(Arc::new(NoCredentials))?;
        registry.register_factory(Arc::new(ParallelFactory(self.0.clone())))?;
        Ok(Some(registry))
    }
}
fn parallel_grant() -> nofy_protocol::StructuralBuildGrant {
    serde_json::from_value(
        json!({"entry_program":"main","programs":{"main":["workflow"]},
        "max_workflow_nodes":4,"max_workflow_agents":3,"max_workflows":1,
        "max_tool_runtimes":0,"max_parallelism":2,"max_loop_iterations":0,
        "single_effect_lane":{"read_only_tool_packs":["files.file-read"],"effect_tool_packs":["files.file-edit"]}}),
    )
    .unwrap()
}
fn parallel_doc(path: &Path, root: &Path, split: bool) -> (SystemDocument, LeafProcessGrant) {
    let (base, leaf) = fixture_doc(path, root);
    let mut doc = serde_json::to_value(base).unwrap();
    let modules = doc["modules"].as_array_mut().unwrap();
    for (id, text) in [
        (
            "pricing-specialist",
            "Pricing specialist; inspect pricing.py readonly.",
        ),
        (
            "receipt-specialist",
            "Receipt specialist; inspect receipt.py readonly.",
        ),
        (
            "integration-prompt",
            "Integrator; use original task and both independent analyses.",
        ),
        (
            "unified-prompt",
            "Unified control coder; inspect and repair pricing and receipts.",
        ),
    ] {
        modules.push(json!({"reference":r(id),"factory":"prompt.static","config":{"text":text}}));
    }
    modules.push(json!({"reference":r("integration-adapter"),"factory":"prompt.document","config":{
        "fragments":[{"id":"bind","content":{"kind":"template","text":"Task: {{ task }}\nPricing: {{ pricing }}\nReceipt: {{ receipt }}"},"source":{"kind":"inline","reference":"operator-join","version":"1"}}],
        "variable_schema":{"type":"object","properties":{"task":{"type":"string"},"pricing":{"type":"string"},"receipt":{"type":"string"}},"required":["task","pricing","receipt"],"additionalProperties":false}
    }}));
    let agent = |id: &str, prompt: &str, read_only: bool| {
        let tools = if read_only {
            vec![r("files.file-read")]
        } else {
            vec![r("files.file-read"), r("files.file-edit")]
        };
        json!({"reference":r(id),"definition":{"name":id,"model":r("model"),"prompt":r(prompt),
            "bindings":[r("files.cwd")],"tool_packs":tools,"policies":if read_only {vec![r("planner-floor")]}else{vec![]},"settings":{"max_steps":12}}})
    };
    let (agents, nodes, parallelism) = if split {
        (
            vec![
                agent("price", "pricing-specialist", true),
                agent("receipt", "receipt-specialist", true),
                agent("integrator", "integration-prompt", false),
            ],
            vec![
                json!({"id":"price","action":{"kind":"agent","agent":r("price")},"input":{"from":"input"}}),
                json!({"id":"receipt","action":{"kind":"agent","agent":r("receipt")},"input":{"from":"input"}}),
                json!({"id":"join","needs":["price","receipt"],"action":{"kind":"prompt","prompt":r("integration-adapter")},"input":{"from":"object","fields":{"task":{"from":"input"},"pricing":{"from":"node","node":"price","pointer":"/output"},"receipt":{"from":"node","node":"receipt","pointer":"/output"}}}}),
                json!({"id":"repair","needs":["join"],"action":{"kind":"agent","agent":r("integrator")},"input":{"from":"node","node":"join"}}),
            ],
            2,
        )
    } else {
        (
            vec![agent("unified", "unified-prompt", false)],
            vec![
                json!({"id":"repair","action":{"kind":"agent","agent":r("unified")},"input":{"from":"input"}}),
            ],
            1,
        )
    };
    doc["programs"]["main"] = json!({"kind":"workflow","document":{"schema_version":1,"host":{"name":"coding-host"},"entry":r("flow"),"agents":agents,
        "workflows":[{"reference":r("flow"),"input_schema":{"type":"string"},"output_schema":{"type":"object"},"parallelism":parallelism,"nodes":nodes,"output":{"from":"object","fields":{"result":{"from":"node","node":"repair","pointer":"/output"}}}}]},"input":"default"});
    (serde_json::from_value(doc).unwrap(), leaf)
}
fn multi_case() -> EvalCaseSpec {
    serde_json::from_value(json!({"id":"cross-file","parameters":TASK,
        "workspace":{"files":{"pricing.py":PRICING,"receipt.py":RECEIPT,"tests/test_receipt.py":"import unittest\nfrom pricing import line_total\nfrom receipt import total\nclass Tests(unittest.TestCase):\n def test_price(self):\n  self.assertEqual(line_total(7,3),21)\n def test_receipt(self):\n  self.assertEqual(total([(7,3),(2,4)]),29)\n  self.assertEqual(total([]),0)\n"},"readonly_paths":["tests"]},
        "verifier":{"program":"python3","args":["-B","-m","unittest","discover","-s","tests"],"processes":"single","timeout_ms":15000},
        "approval_policy":"auto_approve_effects","timeout_ms":90000,"assertions":{"expected_status":"completed","max_tool_errors":0,"max_malformed_tool_calls":0}})).unwrap()
}

#[tokio::test]
async fn parallel_readonly_specialists_join_before_single_integrator() {
    let state = Arc::new(ParallelState::default());
    let setup = Arc::new(ParallelSetup(state.clone()));
    let parent_dir = private_tempdir();
    let source_dir = private_tempdir();
    let root = parent_dir.path().ancestors().last().unwrap();
    let case = multi_case();
    if !nofy_sandbox::platform_supported() {
        let placeholder = root.join("runtime");
        let provider = IndependentCaseHostProvider::new(
            parent_dir.path().join("cases"),
            IndependentCaseBlueprint {
                pinned_module_digests: Default::default(),
                allow_prompt_changes: false,
                native_budget_ceiling: None,
                structure: Some(parallel_grant()),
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
            setup,
        )
        .unwrap();
        let source=serde_json::from_value(json!({"schema_version":1,"document":{"schema_version":1,"name":"unsupported","modules":[],"programs":{}},"lock":{"schema_version":1,"protocol":"unsupported","modules":[],"programs":{}},"digest":"a".repeat(64)})).unwrap();
        let request = CaseHostRequest::new(
            provider.profile(),
            "unsupported",
            "candidate",
            "cross-file",
            "main",
            &content_digest(&case).unwrap(),
            &source,
            30000,
        )
        .unwrap()
        .with_workspace(case.workspace.as_ref())
        .unwrap()
        .with_protected_parent_root(parent_dir.path());
        assert!(matches!(
            provider.open(request).await,
            Err(nofy_agent_eval::EvalError::IsolationUnavailable(_))
        ));
        return;
    }
    std::fs::write(source_dir.path().join("pricing.py"), "PARENT_SENTINEL").unwrap();
    let (doc, leaf) = parallel_doc(source_dir.path(), root, true);
    let (control, _) = parallel_doc(source_dir.path(), root, false);
    let cases_root = parent_dir.path().join("eval/case-hosts");
    let blueprint = IndependentCaseBlueprint {
        pinned_module_digests: doc
            .modules
            .iter()
            .map(|m| content_digest(m).unwrap())
            .collect(),
        allow_prompt_changes: false,
        native_budget_ceiling: None,
        structure: Some(parallel_grant()),
        leaf_process: Some(leaf.clone()),
    };
    let provider = Arc::new(
        IndependentCaseHostProvider::new(cases_root.clone(), blueprint, setup.clone()).unwrap(),
    );
    let parent = ServerBuilder::new(parent_dir.path(), auth())
        .with_registry(setup.registry().unwrap().unwrap())
        .with_case_host_provider(provider.clone())
        .with_loader_helper(&leaf.helper_path)
        .build()
        .await
        .unwrap();
    // An optimizer must not turn either readonly specialist into a
    // concurrent writer, even though the write module is a valid pinned
    // capability. Check source admission before any effect or model call.
    let mut bad = serde_json::to_value(&doc).unwrap();
    bad["programs"]["main"]["document"]["agents"][0]["definition"]["tool_packs"] =
        json!([r("files.file-read"), r("files.file-edit")]);
    let bad_bundle = parent
        .context()
        .prepare_candidate_document(serde_json::from_value(bad).unwrap())
        .await
        .unwrap();
    let rejected = CaseHostRequest::new(
        provider.profile(),
        "two-writers",
        "standalone",
        &case.id,
        "main",
        &content_digest(&case).unwrap(),
        &bad_bundle,
        90000,
    )
    .unwrap()
    .with_workspace(case.workspace.as_ref())
    .unwrap()
    .with_protected_parent_root(parent.state_dir());
    let error = provider
        .open(rejected)
        .await
        .err()
        .expect("two effectful nodes must be rejected");
    assert!(
        error
            .to_string()
            .contains("more than one direct agent node"),
        "{error}"
    );
    assert_eq!(state.calls.load(Ordering::SeqCst), 0);
    let mut host_writer = serde_json::to_value(&doc).unwrap();
    host_writer["programs"]["main"]["document"]["host"]["tool_packs"] =
        json!([r("files.file-edit")]);
    let host_bundle = parent
        .context()
        .prepare_candidate_document(serde_json::from_value(host_writer).unwrap())
        .await
        .unwrap();
    let rejected = CaseHostRequest::new(
        provider.profile(),
        "host-writer",
        "standalone",
        &case.id,
        "main",
        &content_digest(&case).unwrap(),
        &host_bundle,
        90000,
    )
    .unwrap()
    .with_workspace(case.workspace.as_ref())
    .unwrap()
    .with_protected_parent_root(parent.state_dir());
    let error = provider
        .open(rejected)
        .await
        .err()
        .expect("host cannot create an uncounted writer");
    assert!(
        error.to_string().contains("graph-only host dispatch"),
        "{error}"
    );
    assert_eq!(state.calls.load(Ordering::SeqCst), 0);

    let candidate = parent
        .context()
        .prepare_candidate_document(doc)
        .await
        .unwrap();
    let baseline = parent
        .context()
        .prepare_candidate_document(control)
        .await
        .unwrap();
    let engine = EvalEngine::open(parent.state_dir())
        .unwrap()
        .with_case_host_provider(provider.clone());
    let run = |_| CancellationToken::new();
    let before = engine
        .evaluate_locked_case(
            &parent.context(),
            provider.profile(),
            "parallel-baseline",
            &baseline,
            "main",
            &case,
            &run(()),
        )
        .await
        .unwrap();
    let after = engine
        .evaluate_locked_case(
            &parent.context(),
            provider.profile(),
            "parallel-candidate",
            &candidate,
            "main",
            &case,
            &run(()),
        )
        .await
        .unwrap();
    assert!(
        before.passed && after.passed,
        "baseline={before:?} candidate={after:?}"
    );
    use nofy_agent_eval::{CaseJobObservationState, RecoveryObservation};
    use nofy_agent_runtime::runtime_contract::JobStatus;
    for result in [&before, &after] {
        let observed = result
            .case_runtime_observation
            .as_ref()
            .expect("native job observation");
        assert_eq!(
            observed.state,
            CaseJobObservationState::Bound,
            "{observed:?}"
        );
        assert_eq!(observed.job_status, Some(JobStatus::Closed), "{observed:?}");
        assert_eq!(observed.run_id, result.run_id);
        assert_eq!(
            Some(observed.scored_root_evidence_digest.as_str()),
            result.case_evidence_digest.as_deref()
        );
        assert!(observed.closed_at_scored_record(), "{observed:?}");
        let native = observed
            .native_budget
            .as_ref()
            .expect("bounded native budget observation");
        assert!(
            !native.root_ledgers.is_empty() && native.no_native_reservations_observed(),
            "{native:?}"
        );
        assert_eq!(
            observed.root_tool_recovery,
            RecoveryObservation::NotObserved
        );
        assert_eq!(
            observed.attached_tool_recovery,
            RecoveryObservation::NotObserved
        );
    }
    assert_eq!(before.distinct_model_runs, Some(1));
    assert_eq!(after.distinct_model_runs, Some(3));
    assert_eq!(before.business_passed, Some(true));
    assert_eq!(after.business_passed, Some(true));
    assert!(after.case_verifier_evidence.is_some());
    let before_overlap = before
        .model_overlap_evidence
        .as_ref()
        .expect("baseline model overlap evidence");
    let after_overlap = after
        .model_overlap_evidence
        .as_ref()
        .expect("candidate model overlap evidence");
    assert_eq!(before_overlap.peak_completed_overlap, 1);
    assert_eq!(after_overlap.peak_completed_overlap, 2);
    assert!(before_overlap.workflow_fan_in.is_none());
    let proof = after_overlap
        .workflow_fan_in
        .as_ref()
        .expect("committed two-input fan-in");
    assert_eq!(proof.root_run_id, after.run_id);
    assert_eq!(
        proof.root_evidence_digest,
        after_overlap.root_evidence_digest
    );
    assert_eq!(proof.parallelism, 2);
    let [first_span, second_span, join_span, writer_span] = &proof.node_spans;
    assert!(
        first_span.end_cursor < join_span.start_cursor
            && second_span.end_cursor < join_span.start_cursor
            && join_span.end_cursor < writer_span.start_cursor
    );
    assert!(
        first_span.start_cursor < second_span.end_cursor
            && second_span.start_cursor < first_span.end_cursor
    );
    let projected = serde_json::to_string(proof).unwrap();
    assert!(
        !projected.contains(TASK)
            && !projected.contains(FIX_PRICE)
            && !projected.contains(FIX_RECEIPT)
    );
    assert_eq!(
        Some(after_overlap.root_evidence_digest.as_str()),
        after.case_evidence_digest.as_deref()
    );

    let request = CaseHostRequest::new(
        provider.profile(),
        "parallel-candidate",
        "standalone",
        &case.id,
        "main",
        &content_digest(&case).unwrap(),
        &candidate,
        90000,
    )
    .unwrap()
    .with_workspace(case.workspace.as_ref())
    .unwrap()
    .with_protected_parent_root(parent.state_dir());
    let lease = provider.open(request).await.unwrap();
    let ctx = lease.context();
    let children = ctx.history().children(&after.run_id).await.unwrap();
    let find = |id: &str| {
        children
            .iter()
            .find(|c| {
                c.kind.as_deref() == Some("agent") && c.agent_name == id && c.status == "completed"
            })
            .unwrap()
    };
    let left = find("price");
    let right = find("receipt");
    let coder = find("integrator");
    let producers = proof
        .upstream
        .iter()
        .map(|r| r.run_id.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        producers,
        std::collections::BTreeSet::from([left.run_id.as_str(), right.run_id.as_str()])
    );
    assert_eq!(proof.downstream.run_id, coder.run_id);
    let mut cursor = 0;
    let mut first = BTreeMap::new();
    let mut finished = BTreeMap::new();
    loop {
        let page = read_history_page(ctx.history(), &after.run_id, cursor, 128)
            .await
            .unwrap();
        if page.is_empty() {
            break;
        }
        for e in page {
            cursor = e.cursor;
            match e.event {
                RunEvent::ModelStarted { .. } => {
                    first.entry(e.scope.run_id.clone()).or_insert(e.cursor);
                }
                RunEvent::ModelCompleted { .. } => {
                    finished.insert(e.scope.run_id.clone(), e.cursor);
                }
                _ => {}
            }
        }
    }
    assert!(
        first[&left.run_id] < finished[&right.run_id]
            && first[&right.run_id] < finished[&left.run_id],
        "durable model event intervals must overlap"
    );
    assert!(
        finished[&left.run_id] < first[&coder.run_id]
            && finished[&right.run_id] < first[&coder.run_id]
    );
    lease.close().await.unwrap();
    let calls = state.calls.load(Ordering::SeqCst);
    let replay = engine
        .evaluate_locked_case_with_receipt(
            &parent.context(),
            provider.profile(),
            "parallel-candidate",
            &candidate,
            "main",
            &case,
            &run(()),
        )
        .await
        .unwrap();
    assert!(replay.replayed);
    let replay = replay.result;
    assert_eq!(
        replay, after,
        "standalone score is immutable, including lifecycle evidence and metrics"
    );
    assert_eq!(replay.case_evidence_digest, after.case_evidence_digest);
    assert_eq!(replay.case_verifier_evidence, after.case_verifier_evidence);
    assert_eq!(replay.model_overlap_evidence, after.model_overlap_evidence);
    let archive_id = format!("fan-in-{}", after.run_id);
    engine
        .store()
        .save_case_result(&archive_id, "candidate", None, &after)
        .await
        .unwrap();
    let reopened = nofy_agent_eval::EvalStore::open(parent.state_dir()).unwrap();
    let rows = reopened
        .load_case_results(&archive_id, "candidate")
        .await
        .unwrap();
    assert_eq!(rows.get(&after.case_id), Some(&after));
    let mut changed_score = after.clone();
    changed_score.output_excerpt.push_str(" changed");
    assert!(matches!(
        engine
            .store()
            .save_case_result(&archive_id, "candidate", None, &changed_score)
            .await,
        Err(nofy_agent_eval::EvalError::Conflict(_))
    ));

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
                        .save_case_result(&archive_id, "candidate", None, &after)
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
                    assert_eq!(retained.get(&after.case_id), Some(&after));
                    assert!(matches!(
                        reopened
                            .save_case_result(&archive_id, "candidate", None, &changed_score)
                            .await,
                        Err(nofy_agent_eval::EvalError::Conflict(_))
                    ));

                    eprintln!("fan-in evidence archive verified on {name}");
                }
            }
            (Err(std::env::VarError::NotPresent), Err(std::env::VarError::NotPresent)) => {}
            _ => panic!("native archive qualification requires both disposable database URLs"),
        }
    }

    assert_eq!(calls, state.calls.load(Ordering::SeqCst));
    assert_eq!(
        std::fs::read_to_string(source_dir.path().join("pricing.py")).unwrap(),
        "PARENT_SENTINEL"
    );

    // The two readonly specialists execute their first read, then exhaust
    // their own one-step caps. The integrator must never be admitted.
    let (budget_doc, _) = parallel_doc(source_dir.path(), root, true);
    let mut budget_doc = serde_json::to_value(budget_doc).unwrap();
    for agent in &mut budget_doc["programs"]["main"]["document"]["agents"]
        .as_array_mut()
        .unwrap()[..2]
    {
        agent["definition"]["settings"]["max_steps"] = json!(1);
    }
    let limited = parent
        .context()
        .prepare_candidate_document(serde_json::from_value(budget_doc).unwrap())
        .await
        .unwrap();
    let limited_score = engine
        .evaluate_locked_case_with_receipt(
            &parent.context(),
            provider.profile(),
            "parallel-local-cap",
            &limited,
            "main",
            &case,
            &run(()),
        )
        .await
        .unwrap();
    assert!(!limited_score.replayed);
    let limited_score = limited_score.result;
    assert!(!limited_score.passed, "{limited_score:?}");
    assert_eq!(limited_score.status, "budget_exceeded", "{limited_score:?}");
    let observed = limited_score.case_runtime_observation.as_ref().unwrap();
    assert_eq!(
        observed.state,
        CaseJobObservationState::Bound,
        "{observed:?}"
    );
    assert_eq!(
        observed.job_status,
        Some(JobStatus::Waiting),
        "{observed:?}"
    );
    assert!(!observed.closed_at_scored_record());
    let held = observed
        .native_budget
        .as_ref()
        .expect("retained reservation evidence");
    assert!(held.page_exhausted, "{held:?}");
    assert!(!held.no_native_reservations_observed(), "{held:?}");
    assert!(
        held.root_ledgers
            .iter()
            .any(|scope| scope.active_children > 0),
        "{held:?}"
    );
    let stopped_calls = state.calls.load(Ordering::SeqCst);
    assert_eq!(stopped_calls - calls, 2, "never admit the integrator");
    let request = CaseHostRequest::new(
        provider.profile(),
        "parallel-local-cap",
        "standalone",
        &case.id,
        "main",
        &content_digest(&case).unwrap(),
        &limited,
        90000,
    )
    .unwrap()
    .with_workspace(case.workspace.as_ref())
    .unwrap()
    .with_protected_parent_root(parent.state_dir());
    let retained = provider.open(request).await.unwrap();
    retained
        .context()
        .runtime_queries()
        .execution_job(&limited_score.run_id)
        .await
        .unwrap()
        .map(|job| {
            assert_eq!(job.status, JobStatus::Waiting);
            assert_eq!(Some(job.digest), observed.job_submission_digest.clone());
        })
        .expect("retained native job");
    let workspace = retained.workspace().unwrap();
    assert_eq!(
        std::fs::read_to_string(workspace.root().join("pricing.py")).unwrap(),
        PRICING
    );
    assert_eq!(
        std::fs::read_to_string(workspace.root().join("receipt.py")).unwrap(),
        RECEIPT
    );
    retained.close().await.unwrap();
    let reopened_engine = EvalEngine::open(parent.state_dir())
        .unwrap()
        .with_case_host_provider(provider.clone());
    let frozen = reopened_engine
        .evaluate_locked_case_with_receipt(
            &parent.context(),
            provider.profile(),
            "parallel-local-cap",
            &limited,
            "main",
            &case,
            &run(()),
        )
        .await
        .unwrap();
    assert!(frozen.replayed);
    assert_eq!(frozen.result, limited_score);
    assert_eq!(state.calls.load(Ordering::SeqCst), stopped_calls);

    // Operator finalization must be independent of the score and of any
    // ordinary Host reopen. A synthetic invalid process-session record
    // would make a normal Loader startup fail/recover sessions: the
    // narrowly opened native administration rail must never read it.
    let evidence = limited_score.case_evidence.clone().unwrap();
    let child_host = cases_root.join(&evidence.authority).join("host");
    let sentinel = child_host.join("loader/process-sessions/retained-admin-sentinel.json");
    std::fs::write(
        &sentinel,
        b"not a process session; retained admin must leave untouched",
    )
    .unwrap();
    let registry_calls = state.registry_calls.load(Ordering::SeqCst);
    let wrapper = DropFirstFinalizationReceipt {
        inner: provider.as_ref(),
        calls: AtomicUsize::new(0),
    };
    let finalize = FinalizeStandaloneCase {
        evidence: evidence.clone(),
        case_id: limited_score.case_id.clone(),
        expected_score_digest: content_digest(&limited_score).unwrap(),
        reason: "synthetic fixture: operator seals unresolved local-cap case".into(),
        acknowledge_unresolved: true,
    };
    let mut unauthorized = finalize.clone();
    unauthorized.acknowledge_unresolved = false;
    assert!(
        finalize_standalone_case(parent.state_dir(), &wrapper, unauthorized)
            .await
            .is_err()
    );
    let mut wrong = finalize.clone();
    wrong.expected_score_digest = "0".repeat(64);
    assert!(
        finalize_standalone_case(parent.state_dir(), &wrapper, wrong)
            .await
            .is_err()
    );
    let mut closed = finalize.clone();
    closed.evidence = after.case_evidence.clone().unwrap();
    closed.case_id = after.case_id.clone();
    closed.expected_score_digest = content_digest(&after).unwrap();
    assert!(
        finalize_standalone_case(parent.state_dir(), &wrapper, closed)
            .await
            .is_err()
    );
    assert_eq!(wrapper.calls.load(Ordering::SeqCst), 0);

    // Native command commits, but a synthetic dropped response leaves
    // only the durable parent intent. Recover the exact existing command,
    // not a new admin action and not a new model/verifier dispatch.
    let lost = finalize_standalone_case(parent.state_dir(), &wrapper, finalize.clone())
        .await
        .unwrap_err();
    assert!(
        lost.to_string().contains("synthetic lost native response"),
        "{lost}"
    );
    // Read only parent evidence after the native command response was lost.
    // No status projection is allowed to guess a native disposition or
    // reconstruct the missing final receipt.
    let pending_status = nofy_agent_eval::case_host::finalization::inspect_retained_case(
        parent.state_dir(),
        &evidence.authority,
        &limited_score.case_id,
    )
    .unwrap();
    assert_eq!(
        pending_status.finalization_observation,
        nofy_agent_eval::case_host::finalization::CaseFinalizationObservation::IntentObserved
    );
    assert!(pending_status.finalization_receipt.is_none());
    assert_eq!(
        pending_status.native_at_score,
        limited_score.case_runtime_observation
    );
    assert_eq!(state.registry_calls.load(Ordering::SeqCst), registry_calls);
    assert_eq!(state.calls.load(Ordering::SeqCst), stopped_calls);
    let admin = nofy_agent_host::retained_admin::RetainedRuntimeAdmin::open_existing(&child_host)
        .await
        .unwrap();
    let sealed = admin
        .queries()
        .abandonment(&limited_score.run_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        admin
            .queries()
            .execution_job(&limited_score.run_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        JobStatus::Abandoned
    );
    assert!(sealed.child_count > 0);
    let budget = admin.queries().budget_page("", 32).await.unwrap();
    for original in &held.root_ledgers {
        let current = budget
            .ledgers
            .iter()
            .find(|l| content_digest(&l.spec.scope).unwrap() == original.scope_digest)
            .unwrap();
        assert_eq!(current.reserved, original.reserved);
        assert_eq!(current.active_children, original.active_children);
        assert_eq!(current.active_operations, original.active_operations);
    }
    drop(admin);
    let result = finalize_standalone_case(parent.state_dir(), &wrapper, finalize.clone())
        .await
        .unwrap();
    assert!(!result.replayed);
    assert_eq!(
        content_digest(&result.receipt.abandonment).unwrap(),
        content_digest(&sealed).unwrap()
    );
    let replayed = finalize_standalone_case(parent.state_dir(), &wrapper, finalize.clone())
        .await
        .unwrap();
    assert!(replayed.replayed);
    assert_eq!(
        content_digest(&replayed.receipt).unwrap(),
        content_digest(&result.receipt).unwrap()
    );
    let observed_status = nofy_agent_eval::case_host::finalization::inspect_retained_case(
        parent.state_dir(),
        &evidence.authority,
        &limited_score.case_id,
    )
    .unwrap();
    assert_eq!(
        observed_status.finalization_observation,
        nofy_agent_eval::case_host::finalization::CaseFinalizationObservation::ReceiptObserved
    );
    assert_eq!(
        content_digest(&observed_status.finalization_receipt.unwrap()).unwrap(),
        content_digest(&result.receipt).unwrap()
    );
    assert_eq!(
        observed_status.native_at_score,
        limited_score.case_runtime_observation
    );
    let mut changed_reason = finalize.clone();
    changed_reason.reason.push_str(" changed");
    assert!(
        finalize_standalone_case(parent.state_dir(), &wrapper, changed_reason)
            .await
            .is_err()
    );
    assert_eq!(wrapper.calls.load(Ordering::SeqCst), 2);
    assert_eq!(state.registry_calls.load(Ordering::SeqCst), registry_calls);
    assert_eq!(state.calls.load(Ordering::SeqCst), stopped_calls);
    assert_eq!(
        std::fs::read(&sentinel).unwrap(),
        b"not a process session; retained admin must leave untouched"
    );
    let after_seal = reopened_engine
        .evaluate_locked_case_with_receipt(
            &parent.context(),
            provider.profile(),
            "parallel-local-cap",
            &limited,
            "main",
            &case,
            &run(()),
        )
        .await
        .unwrap();
    assert!(after_seal.replayed);
    assert_eq!(
        after_seal.result, limited_score,
        "historical score must stay unchanged after native seal"
    );

    // A frozen result is tamper-evident. A missing/corrupt digest cannot
    // cause the evaluator to rerun the case, even after native disposition.
    let score_path = parent
        .state_dir()
        .join("eval/case-admission-intents")
        .join(format!(
            "{}.score",
            limited_score.case_evidence.as_ref().unwrap().authority
        ));
    let mut encoded: Value = serde_json::from_slice(&std::fs::read(&score_path).unwrap()).unwrap();
    encoded["result"]["passed"] = json!(true);
    std::fs::write(&score_path, serde_json::to_vec(&encoded).unwrap()).unwrap();
    let error = reopened_engine
        .evaluate_locked_case_with_receipt(
            &parent.context(),
            provider.profile(),
            "parallel-local-cap",
            &limited,
            "main",
            &case,
            &run(()),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, nofy_agent_eval::EvalError::Conflict(_)),
        "{error}"
    );
    assert!(
        finalize_standalone_case(parent.state_dir(), &wrapper, finalize)
            .await
            .is_err()
    );
    assert_eq!(wrapper.calls.load(Ordering::SeqCst), 2);
    assert_eq!(state.calls.load(Ordering::SeqCst), stopped_calls);
}
