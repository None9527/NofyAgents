#![cfg(feature = "agent-runtime")]
//! Native cross-task learning uses actual committed task-receipt proof and the
//! canonical project memory service, not a scripted memory injection.
use nofy_agent_modules::task_experience::TaskExperienceFactory;
use nofy_agent_runtime::{
    durable::SqliteStore,
    model_journal::ModelJournalBinding,
    registry::{ModuleFactory, ModuleInstance},
    task_evidence::TaskEvidenceBinding,
    *,
};
use nofy_memory::{
    runtime::*,
    service::{NofyMemoryService, NofyMemoryServiceConfig},
    types::*,
};
use nofy_tool::{
    protocol::ToolId,
    runtime::{ContentBlock, ListToolsContext, Tool, ToolCallContext, ToolError, ToolOutput},
    types::ToolDescription,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
#[derive(Serialize)]
struct Observation {
    revision: u32,
    key: String,
    hidden: String,
}
impl ToolOutput for Observation {
    fn model_output(&self) -> Vec<ContentBlock> {
        vec![ContentBlock::Text {
            text: json!({"revision":self.revision,"verified_key":self.key}).to_string(),
        }]
    }
}
struct Observe(Arc<AtomicUsize>);
impl Tool for Observe {
    type Args = Value;
    type Output = Observation;
    fn id(&self) -> ToolId {
        ToolId::new("observe_rule").unwrap()
    }
    fn description(&self, _: &ListToolsContext) -> ToolDescription {
        let mut d = ToolDescription::new("observe_rule", "return an externally verified task rule");
        d.arguments_schema = Some(
            json!({"type":"object","properties":{"revision":{"type":"integer","enum":[2,3]}},"required":["revision"],"additionalProperties":false}),
        );
        d
    }
    async fn run(&self, _: ToolCallContext, args: Value) -> Result<Observation, ToolError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        let revision = args["revision"].as_u64().unwrap() as u32;
        Ok(Observation {
            revision,
            key: if revision == 2 {
                "tenant,customer_id"
            } else {
                "tenant,customer_id,region"
            }
            .into(),
            hidden: "PRIVATE-TYPED-ONLY".into(),
        })
    }
}
struct Apply(Arc<AtomicUsize>);
impl Tool for Apply {
    type Args = Value;
    type Output = Value;
    fn id(&self) -> ToolId {
        ToolId::new("apply_rule").unwrap()
    }
    fn description(&self, _: &ListToolsContext) -> ToolDescription {
        let mut d = ToolDescription::new("apply_rule", "independently verify applying the rule");
        d.arguments_schema = Some(
            json!({"type":"object","properties":{"revision":{"type":"integer"},"key":{"type":"string"}},"required":["revision","key"],"additionalProperties":false}),
        );
        d
    }
    async fn run(&self, _: ToolCallContext, args: Value) -> Result<Value, ToolError> {
        let revision = args["revision"].as_u64().unwrap();
        let expected = if revision == 2 {
            "tenant,customer_id"
        } else {
            "tenant,customer_id,region"
        };
        assert_eq!(args["key"], expected);
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"verified":true,"revision":revision}))
    }
}
fn result<'a>(request: &'a ModelRequest, id: &str) -> Option<(&'a Value, bool)> {
    request.messages.iter().rev().find_map(|m| match m {
        Message::Tool {
            call_id,
            content,
            is_error,
        } if call_id == id => Some((content, *is_error)),
        _ => None,
    })
}
fn output(request: &ModelRequest, id: &str) -> Option<Value> {
    result(request, id).map(|(v, error)| {
        assert!(!error, "{id} unexpected error {v}");
        v["value"].clone()
    })
}
fn call(id: &str, name: &str, args: Value) -> ModelResponse {
    ModelResponse {
        tool_calls: vec![ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: args,
        }],
        ..Default::default()
    }
}
fn native(action: Value, id: &str) -> ModelResponse {
    call(id, "task_experience", action)
}

fn memory(id: &str, operation: &str, request: Value) -> ModelResponse {
    call(
        id,
        "memory",
        json!({"operation":operation,"request":request}),
    )
}
struct Transfer {
    revision: u32,
    old_target: Option<Value>,
    user_target: Value,
    retained: Arc<Mutex<Option<Value>>>,
}
#[async_trait::async_trait]
impl Model for Transfer {
    async fn complete(&self, q: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
        let changed = self.revision == 3;
        if changed {
            if result(&q, "search-prior").is_none() {
                assert!(!q.tools.iter().any(|t| t.function.name == "task_experience"));
                return Ok(memory(
                    "search-prior",
                    "search",
                    json!({"query":"tenant customer_id join revision","max_results":20,"min_score":0.0}),
                ));
            }
            let hits = output(&q, "search-prior").unwrap();
            let old = self.old_target.as_ref().unwrap();
            let target = hits["hits"]
                .as_array()
                .unwrap()
                .iter()
                .find(|h| h["target"]["id"] == old["id"])
                .expect("previous task proposal searchable")["target"]
                .clone();
            assert_eq!(target, *old);
            if result(&q, "get-prior").is_none() {
                return Ok(memory("get-prior", "get", target.clone()));
            }
            let doc = output(&q, "get-prior").unwrap().to_string();
            assert!(
                doc.contains("tenant,customer_id")
                    && doc.contains("MODEL-PROPOSED CONDITIONAL EXPERIENCE")
            );
            if result(&q, "explain-prior").is_none() {
                return Ok(memory("explain-prior", "explain", target.clone()));
            }
            assert!(
                output(&q, "explain-prior").unwrap()["source"]
                    .as_str()
                    .unwrap()
                    .contains("模型")
            );
            if result(&q, "snapshot-prior").is_none() {
                return Ok(memory(
                    "snapshot-prior",
                    "snapshot",
                    json!({"query":"tenant customer_id join revision","max_items":20}),
                ));
            }
            assert!(
                output(&q, "snapshot-prior")
                    .unwrap()
                    .to_string()
                    .contains("模型条件经验提案")
            );
        }
        if result(&q, "observe").is_none() {
            return Ok(call(
                "observe",
                "observe_rule",
                json!({"revision":self.revision}),
            ));
        }
        if result(&q, "list").is_none() {
            return Ok(native(json!({"action":"evidence"}), "list"));
        }
        let evidence = output(&q, "list").unwrap()["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["call_id"] == "observe")
            .unwrap()["id"]
            .clone();
        let key = if changed {
            "tenant,customer_id,region"
        } else {
            "tenant,customer_id"
        };
        if result(&q, "propose").is_none() {
            return Ok(native(
                json!({"action":"propose","lesson":key,"applies_when":format!("revision {} join when verified_key is {key}",self.revision),"evidence_ids":[evidence]}),
                "propose",
            ));
        }
        let proposal = output(&q, "propose").unwrap()["proposal"]["id"].clone();
        if result(&q, "forged").is_none() {
            return Ok(memory(
                "forged",
                "retain_experience",
                json!({"proposal_id":"0".repeat(64)}),
            ));
        }
        assert!(result(&q, "forged").unwrap().1);
        if result(&q, "bad-target").is_none() {
            return Ok(memory(
                "bad-target",
                "retain_experience",
                json!({"proposal_id":proposal,"replace_target":self.user_target}),
            ));
        }
        assert!(result(&q, "bad-target").unwrap().1);
        let mut req = json!({"proposal_id":proposal});
        if let Some(old) = &self.old_target {
            req["replace_target"] = old.clone();
        }
        if result(&q, "retain").is_none() {
            return Ok(memory("retain", "retain_experience", req.clone()));
        }
        let receipt = output(&q, "retain").unwrap();
        assert_eq!(receipt["authority"], "model_proposal");
        assert_eq!(receipt["proposal_id"], proposal);
        if changed {
            assert_eq!(
                receipt["superseded_target"],
                self.old_target.as_ref().unwrap()["id"]
            );
        }
        if result(&q, "duplicate").is_none() {
            return Ok(memory("duplicate", "retain_experience", req.clone()));
        }
        assert_eq!(output(&q, "duplicate").unwrap(), receipt);
        if result(&q, "apply").is_none() {
            return Ok(call(
                "apply",
                "apply_rule",
                json!({"revision":self.revision,"key":key}),
            ));
        }
        assert_eq!(output(&q, "apply").unwrap()["verified"], true);
        if changed {
            if result(&q, "forget").is_none() {
                return Ok(memory(
                    "forget",
                    "forget",
                    json!({"target":receipt["target"],"confirmed":true}),
                ));
            }
            assert_eq!(output(&q, "forget").unwrap()["forgotten"], true);
            if result(&q, "after-forget").is_none() {
                return Ok(memory("after-forget", "retain_experience", req));
            }
            assert!(result(&q, "after-forget").unwrap().1);
        }
        *self.retained.lock().unwrap() = Some(receipt);
        Ok(ModelResponse {
            output: "verified".into(),
            ..Default::default()
        })
    }
}
fn memory_module(service: Arc<NofyMemoryService>) -> MemoryModule {
    memory_module_with_mode(service, MemoryContextMode::UserGoal)
}
fn memory_module_with_mode(
    service: Arc<NofyMemoryService>,
    context_mode: MemoryContextMode,
) -> MemoryModule {
    MemoryModule::bind(
        Arc::new(
            InstalledMemory::install(
                service,
                "v1",
                MemoryGrants {
                    read: vec![MemoryArea::Project],
                    write: vec![MemoryArea::Project],
                    ..Default::default()
                },
                Default::default(),
            )
            .unwrap(),
        ),
        MemoryModuleConfig {
            resource: "canonical".into(),
            context_mode,
            write: vec![MemoryArea::Project],
            operations: [
                "search",
                "get",
                "explain",
                "snapshot",
                "retain_experience",
                "remember",
                "forget",
            ]
            .map(str::to_owned)
            .to_vec(),
            ..Default::default()
        },
    )
    .unwrap()
}
struct AutoRecallProbe {
    revision: u32,
    expected: bool,
    calls: Arc<AtomicUsize>,
}
#[async_trait::async_trait]
impl Model for AutoRecallProbe {
    async fn complete(&self, q: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let context = q
            .messages
            .iter()
            .filter_map(|m| match m {
                Message::User { content }
                    if content.starts_with("Conditional project experience (historical") =>
                {
                    Some(content)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        if result(&q, "auto-observe").is_none() {
            assert!(context.is_empty(), "no tool evidence yet");
            return Ok(call(
                "auto-observe",
                "observe_rule",
                json!({"revision":self.revision}),
            ));
        }
        if result(&q, "auto-apply").is_none() {
            assert_eq!(
                !context.is_empty(),
                self.expected,
                "literal match must gate optional context"
            );
            if self.expected {
                assert_eq!(context.len(), 1);
                assert!(context[0].contains("Previous working lesson: tenant,customer_id"));
                assert!(!context[0].contains("PRIVATE-TYPED-ONLY"));
                assert!(context[0].contains("not user authority"));
            }
            let key = if self.revision == 2 {
                "tenant,customer_id"
            } else {
                "tenant,customer_id,region"
            };
            return Ok(call(
                "auto-apply",
                "apply_rule",
                json!({"revision":self.revision,"key":key}),
            ));
        }
        assert!(
            context.is_empty(),
            "latest unrelated observation must not repeatedly reactivate lesson"
        );
        Ok(ModelResponse {
            output: "verified auto context".into(),
            ..Default::default()
        })
    }
}
async fn auto_context_probe(
    config: &NofyMemoryServiceConfig,
    path: &std::path::Path,
    revision: u32,
    expected: bool,
    label: &str,
) {
    let memory = memory_module_with_mode(
        Arc::new(NofyMemoryService::new(config.clone()).unwrap()),
        MemoryContextMode::EvidenceExperienceV1,
    );
    let count = Arc::new(AtomicUsize::new(0));
    let effects = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolCatalog::new();
    tools
        .insert(ToolEntry::typed(Observe(Arc::new(AtomicUsize::new(0)))))
        .unwrap();
    tools
        .insert(ToolEntry::typed(Apply(effects.clone())))
        .unwrap();
    let mut c = Components::default();
    c.models.insert(
        "model".into(),
        Arc::new(AutoRecallProbe {
            revision,
            expected,
            calls: count.clone(),
        }),
    );
    c.prompts.insert(
        "prompt".into(),
        Arc::new(StaticPrompt("use current actual observation".into())),
    );
    c.tool_packs.insert("tools".into(), tools);
    c.context_sources
        .insert("experience-context".into(), Arc::new(memory));
    let agent = AgentBuilder::new("auto-context")
        .model("model")
        .prompt("prompt")
        .tools("tools")
        .context_source("experience-context")
        .compile(&c)
        .unwrap()
        .with_binding("task-evidence", Arc::new(TaskEvidenceBinding))
        .with_binding("journal", Arc::new(ModelJournalBinding))
        .with_checkpointer(Arc::new(SqliteStore::open(path).unwrap()));
    let RunOutcome::Completed { output, .. } = agent
        .invoke(
            RunInput::new("verify current task"),
            RunContext::new(format!("auto-{label}"), format!("root-auto-{label}")),
        )
        .await
        .unwrap()
    else {
        panic!("auto context incomplete")
    };
    assert_eq!(output, "verified auto context");
    assert_eq!(
        count.load(Ordering::SeqCst),
        3,
        "context is not an extra model sampler"
    );
    assert_eq!(effects.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn cross_task_retention_reopens_and_replaces_only_grounded_experience_without_resurrection() {
    let tmp = tempfile::tempdir().unwrap();
    let config = NofyMemoryServiceConfig {
        root: tmp.path().join("memory"),
        workspace: tmp.path().join("workspace"),
        ..NofyMemoryServiceConfig::default_for_tests()
    };
    let path = tmp.path().join("agent.sqlite");
    let observations = Arc::new(AtomicUsize::new(0));
    let applications = Arc::new(AtomicUsize::new(0));
    let module = memory_module(Arc::new(NofyMemoryService::new(config.clone()).unwrap()));
    let ctx = RunContext::new("user", "initial");
    let user = module
        .execute(
            MemoryOperation::Remember(RememberRequest {
                area: MemoryArea::Project,
                statement: "User's stable independent project preference".into(),
                title: None,
                confirm_sensitive: false,
            }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(
        module
            .execute(
                MemoryOperation::RetainExperience(RetainExperienceRequest {
                    proposal_id: "0".repeat(64),
                    replace_target: None
                }),
                &ctx
            )
            .await
            .is_err()
    );
    drop(module);
    let retained = Arc::new(Mutex::new(None));
    let mut old_target = None;
    for revision in [2, 3] {
        let module = memory_module(Arc::new(NofyMemoryService::new(config.clone()).unwrap()));
        let ModuleInstance::ToolPack(mut tools) = TaskExperienceFactory
            .build(&json!({}), &BTreeMap::new())
            .unwrap()
        else {
            panic!("tools")
        };
        tools.extend(module.tools().unwrap()).unwrap();
        tools
            .insert(ToolEntry::typed(Observe(observations.clone())))
            .unwrap();
        tools
            .insert(ToolEntry::typed(Apply(applications.clone())))
            .unwrap();
        let mut c = Components::default();
        c.models.insert(
            "model".into(),
            Arc::new(Transfer {
                revision,
                old_target: old_target.clone(),
                user_target: user["target"].clone(),
                retained: retained.clone(),
            }),
        );
        c.prompts.insert(
            "prompt".into(),
            Arc::new(StaticPrompt("verified transfer fixture".into())),
        );
        c.tool_packs.insert("tools".into(), tools);
        let agent = AgentBuilder::new("transfer")
            .model("model")
            .prompt("prompt")
            .tools("tools")
            .compile(&c)
            .unwrap()
            .with_binding("task-evidence", Arc::new(TaskEvidenceBinding))
            .with_binding("journal", Arc::new(ModelJournalBinding))
            .with_checkpointer(Arc::new(SqliteStore::open(&path).unwrap()));
        let RunOutcome::Completed { output, .. } = agent
            .invoke(
                RunInput::new("verify current rule"),
                RunContext::new(format!("task-{revision}"), format!("root-{revision}")),
            )
            .await
            .unwrap()
        else {
            panic!("did not complete")
        };
        assert_eq!(output, "verified");
        let receipt = retained.lock().unwrap().clone().unwrap();
        let target: MemoryTarget = serde_json::from_value(receipt["target"].clone()).unwrap();
        if revision == 2 {
            assert!(
                module
                    .execute(MemoryOperation::Get(target), &ctx)
                    .await
                    .is_ok()
            );
            // Matched actual evidence activates a compact source; changed
            // evidence and no anchor abstain, without an extra model sample.
            auto_context_probe(&config, &path, 2, true, "match").await;
            auto_context_probe(&config, &path, 3, false, "changed").await;
            // Canonical transport retains experience and its receipt. The
            // isolated copy also lets us emulate a stop immediately after
            // immutable file creation, before the authority transaction.
            let target_root = tmp.path().join("copy");
            let inventory = nofy_memory::transport::inspect_snapshot(&config.root).unwrap();
            nofy_memory::transport::copy_snapshot(&config.root, &target_root, &inventory).unwrap();
            let copy_config = NofyMemoryServiceConfig {
                root: target_root.clone(),
                ..config.clone()
            };
            let copied = memory_module(Arc::new(
                NofyMemoryService::new(copy_config.clone()).unwrap(),
            ));
            let persisted: MemoryTarget =
                serde_json::from_value(receipt["target"].clone()).unwrap();
            assert!(
                copied
                    .execute(MemoryOperation::Get(persisted.clone()), &ctx)
                    .await
                    .is_ok()
            );
            drop(copied);
            auto_context_probe(&copy_config, &path, 2, true, "transported").await;
            let scope = nofy_memory::layout::UnifiedMemoryLayout::new(&target_root)
                .project_scope(config.project_id);
            let db = rusqlite::Connection::open(scope.state_database()).unwrap();
            db.execute(
                "DELETE FROM observation_states WHERE observation_id=?1",
                [&persisted.id],
            )
            .unwrap();
            db.execute("DELETE FROM files WHERE id=?1", [&persisted.id])
                .unwrap();
            db.execute("UPDATE task_experience_receipts_v1 SET phase='pending',receipt=NULL WHERE observation_id=?1", [&persisted.id]).unwrap();
            drop(db);
            assert!(
                nofy_memory::transport::inspect_snapshot(&target_root)
                    .unwrap_err()
                    .to_string()
                    .contains("pending experience")
            );
            auto_context_probe(&copy_config, &path, 2, false, "pending").await;
            let orphan = memory_module(Arc::new(NofyMemoryService::new(copy_config).unwrap()));
            let result = orphan
                .execute(
                    MemoryOperation::Search(SearchRequest {
                        query: "tenant customer_id join revision".into(),
                        max_results: 20,
                        min_score: 0.0,
                    }),
                    &ctx,
                )
                .await
                .unwrap();
            assert!(
                result["hits"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|h| h["target"]["id"] != persisted.id)
            );
            assert!(
                orphan
                    .execute(MemoryOperation::Get(persisted), &ctx)
                    .await
                    .is_err()
            );
            old_target = Some(receipt["target"].clone());
        } else {
            auto_context_probe(&config, &path, 2, false, "retired").await;
            auto_context_probe(&config, &path, 3, false, "forgotten").await;
            assert!(
                module
                    .execute(MemoryOperation::Get(target), &ctx)
                    .await
                    .is_err()
            );
            let old: MemoryTarget = serde_json::from_value(old_target.clone().unwrap()).unwrap();
            assert!(
                module
                    .execute(MemoryOperation::Get(old), &ctx)
                    .await
                    .is_err()
            );
        }
        drop(agent);
        assert!(
            module
                .execute(
                    MemoryOperation::Get(serde_json::from_value(user["target"].clone()).unwrap()),
                    &ctx
                )
                .await
                .is_ok()
        );
    }
    assert_eq!(observations.load(Ordering::SeqCst), 2);
    assert_eq!(applications.load(Ordering::SeqCst), 2);
}
