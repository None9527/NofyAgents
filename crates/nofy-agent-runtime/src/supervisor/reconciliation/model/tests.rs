use super::*;
use crate::{
    Model, ModelRequest, ModelResponse, governance::*, registry::*, supervisor::jobs::*, system::*,
};
use serde_json::json;

struct EffectModel {
    path: std::path::PathBuf,
    started: Arc<tokio::sync::Notify>,
}
#[async_trait::async_trait]
impl Model for EffectModel {
    async fn request_bound(
        &self,
        _: &ModelRequest,
        _: &RunContext,
    ) -> Result<crate::model::ModelRequestBound, Error> {
        Ok(crate::model::ModelRequestBound {
            max_calls: 1,
            max_input_tokens: Some(10),
            max_output_tokens: Some(5),
        })
    }
    async fn complete(
        &self,
        request: ModelRequest,
        _: &RunContext,
    ) -> Result<ModelResponse, Error> {
        if request
            .messages
            .iter()
            .any(|m| matches!(m,crate::Message::User {content} if content=="next turn"))
        {
            return Ok(ModelResponse {
                output: "next turn completed".into(),
                input_tokens: 3,
                output_tokens: 2,
                ..Default::default()
            });
        }
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .unwrap();
        file.write_all(b"model\n").unwrap();
        file.sync_all().unwrap();
        self.started.notify_one();
        std::future::pending().await
    }
}
fn setup(
    store: &SqliteStore,
    path: &std::path::Path,
    started: Arc<tokio::sync::Notify>,
    unmetered: bool,
) -> (ModuleRegistry, CompiledSystem, Option<BudgetScope>) {
    let mut registry = ModuleRegistry::default();
    registry
        .register_factory(Arc::new(InstanceFactory::new(
            "model.wait",
            "1",
            ModuleInstance::Model(Arc::new(EffectModel {
                path: path.to_owned(),
                started,
            })),
        )))
        .unwrap();
    registry
        .register_factory(Arc::new(StaticPromptFactory))
        .unwrap();
    registry
        .register_factory(Arc::new(crate::model_journal::ModelJournalFactory))
        .unwrap();
    registry
        .register_factory(Arc::new(
            declarative::BudgetResourceFactory::new(
                Arc::new(store.clone()),
                "evidence-budget",
                BudgetLimits::default(),
                1,
            )
            .unwrap(),
        ))
        .unwrap();
    registry
        .register_factory(Arc::new(declarative::ConnectedBudgetFactory))
        .unwrap();
    let r = |id: &str| json!({"id":id,"version":"1"});
    let mut document = json!({"schema_version":1,"name":"proof-system","required_governance":[r("quota")],"modules":[
        {"reference":r("model"),"factory":"model.wait","config":{}},
        {"reference":r("prompt"),"factory":"prompt.static","config":{"text":"act"}},
        {"reference":r("ledger"),"factory":"resource.budget","config":{}},
        {"reference":r("quota"),"factory":"governance.budget","config":{"limits":{"max_model_calls":1}},"dependencies":{"budget":r("ledger")}}
    ],"programs":{"chat":{"kind":"agent","definition":{"name":"proof-agent","model":r("model"),"prompt":r("prompt")}}}});
    if unmetered {
        document
            .as_object_mut()
            .unwrap()
            .remove("required_governance");
        document["modules"].as_array_mut().unwrap().truncate(2);
        document["modules"]
            .as_array_mut()
            .unwrap()
            .push(json!({"reference":r("journal"),"factory":"binding.model_journal","config":{}}));
        document["programs"]["chat"]["definition"]["bindings"] = json!([r("journal")]);
    }
    let system = compile_system(serde_json::from_value(document).unwrap(), &registry).unwrap();
    if unmetered {
        return (registry, system, None);
    }
    let resolved = system
        .registry()
        .resolve(&[ModuleRef::new("quota", "1")])
        .unwrap();
    let ModuleInstance::Governance(profile) = &resolved.instances[&ModuleRef::new("quota", "1")]
    else {
        panic!("quota")
    };
    let scope = BudgetScope {
        root_run_id: "root".into(),
        identity: profile.identity().into(),
    };
    (registry, system, Some(scope))
}
#[tokio::test]
async fn model_evidence_and_management_ack_loss_replay_without_new_provider_effect_or_usage() {
    for unmetered in [false, true] {
        for failed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let database = dir.path().join("runtime.sqlite");
            let effects = dir.path().join("effects");
            let store = SqliteStore::open(&database).unwrap();
            let started = Arc::new(tokio::sync::Notify::new());
            let (registry, system, scope) = setup(&store, &effects, started.clone(), unmetered);
            let supervisor = RunSupervisor::new(store.clone())
                .with_lease_ttl(Duration::from_secs(2))
                .unwrap();
            supervisor
                .submit_managed(
                    ManagedRunRequest {
                        approval_mode: None,
                        run_id: "root".into(),
                        thread_id: "thread".into(),
                        system: "proof-system".into(),
                        release: system.bundle.digest.clone(),
                        program: "chat".into(),
                        input: Some(crate::interjection::PendingInterjection {
                            text: "act".into(),
                            attachments: vec![],
                        }),
                        parameters: None,
                    },
                    &system,
                )
                .await
                .unwrap();
            {
                let running = supervisor.execute_submitted(&registry, "root");
                tokio::pin!(running);
                tokio::select! {result=&mut running=>panic!("{result:?}"),_=started.notified()=>{},_=tokio::time::sleep(Duration::from_secs(10))=>panic!("model not dispatched")}
            }
            tokio::time::sleep(Duration::from_millis(2100)).await;
            let target = supervisor
                .model_reconciliation_targets("root", "root")
                .await
                .unwrap()
                .remove(0);
            let receipt = ModelReconciliation {
                ticket: target.ticket,
                result: if failed {
                    ModelReconciliationResult::Failed {
                        failure: crate::model::ModelFailure {
                            category: "auth".into(),
                            message: "confirmed provider rejection".into(),
                            status: Some(401),
                            retryable: false,
                            retry_after_ms: None,
                            code: None,
                            details: serde_json::Value::Null,
                        },
                    }
                } else {
                    ModelReconciliationResult::Completed {
                        response: ModelResponse {
                            output: "confirmed".into(),
                            input_tokens: 3,
                            output_tokens: 2,
                            ..Default::default()
                        },
                    }
                },
            };
            store
                .enqueue_managed_action(ManagedAction {
                    command_id: "model-evidence".into(),
                    run_id: "root".into(),
                    command: ManagedCommand::ReconcileModel {
                        receipt: Box::new(receipt.clone()),
                    },
                })
                .await
                .unwrap();
            let plan = ExecutionPlan::program(system.program("chat").unwrap());
            let lease = store
                .acquire(
                    plan.agent.checkpoint_key("thread"),
                    "accept-model-evidence",
                    Duration::from_secs(30),
                )
                .await
                .unwrap();
            supervisor
                .accept_model_reconciliation_leased(
                    &plan,
                    &RunContext::new("thread", "root"),
                    receipt,
                    "model-evidence",
                    &lease,
                )
                .await
                .unwrap();
            store.release(&lease).await.unwrap();
            drop(supervisor);
            drop(store);
            let store = SqliteStore::open(&database).unwrap();
            let supervisor = RunSupervisor::new(store.clone());
            let result = supervisor
                .execute_managed_action(&registry, "model-evidence")
                .await
                .unwrap();
            assert!(
                result.finished && result.error.is_some() == failed,
                "{result:?}"
            );
            if !failed {
                assert!(
                    matches!(result.outcome,Some(RunOutcome::Completed {ref output,..}) if output=="confirmed")
                );
            }
            let used = if let Some(scope) = &scope {
                let used = store.inspect(scope).await.unwrap().unwrap();
                assert_eq!(used.used.model_calls, 1);
                assert_eq!(
                    (used.used.input_tokens, used.used.output_tokens),
                    if failed { (10, 5) } else { (3, 2) }
                );
                assert_eq!(used.reserved, BudgetCost::default());
                Some(used.used)
            } else {
                None
            };
            store
                .transaction(|tx| {
                    tx.execute(
                        "UPDATE agent_runtime_commands SET result = NULL WHERE scope = '' AND command_id = 'model-evidence'",
                        [],
                    )
                    .map_err(db_error)?;
                    Ok(())
                })
                .await
                .unwrap();
            drop(supervisor);
            drop(store);
            let store = SqliteStore::open(&database).unwrap();
            let supervisor = RunSupervisor::new(store.clone());
            if !failed {
                supervisor
                    .submit_managed(
                        ManagedRunRequest {
                            approval_mode: None,
                            run_id: "next".into(),
                            thread_id: "thread".into(),
                            system: "proof-system".into(),
                            release: system.bundle.digest.clone(),
                            program: "chat".into(),
                            input: Some(crate::interjection::PendingInterjection {
                                text: "next turn".into(),
                                attachments: vec![],
                            }),
                            parameters: None,
                        },
                        &system,
                    )
                    .await
                    .unwrap();
                assert!(matches!(
                    supervisor
                        .execute_submitted(&registry, "next")
                        .await
                        .unwrap(),
                    Some(RunOutcome::Completed { .. })
                ));
            }
            let before = store
                .load(&plan.agent.checkpoint_key("thread"))
                .await
                .unwrap();
            let replay = supervisor
                .execute_managed_action(&registry, "model-evidence")
                .await
                .unwrap();
            assert!(
                replay.finished && replay.error.is_some() == failed,
                "{replay:?}"
            );
            if let Some(scope) = &scope {
                assert_eq!(
                    Some(store.inspect(scope).await.unwrap().unwrap().used),
                    used
                );
            } else {
                store
                    .transaction(|tx| {
                        let count: u64 = tx
                            .query_row("SELECT COUNT(*) FROM agent_runtime_budget_roots", [], |r| {
                                r.get(0)
                            })
                            .map_err(db_error)?;
                        assert_eq!(count, 0);
                        Ok(())
                    })
                    .await
                    .unwrap();
            }
            assert_eq!(std::fs::read_to_string(effects).unwrap(), "model\n");
            if !failed {
                assert_eq!(
                    crate::system::content_digest(&before).unwrap(),
                    crate::system::content_digest(
                        &store
                            .load(&plan.agent.checkpoint_key("thread"))
                            .await
                            .unwrap()
                    )
                    .unwrap()
                );
                let mut stale = store
                    .managed_action("model-evidence")
                    .await
                    .unwrap()
                    .unwrap()
                    .action;
                stale.command_id = "new-command-for-old-root".into();
                store.enqueue_managed_action(stale).await.unwrap();
                assert!(
                    supervisor
                        .execute_managed_action(&registry, "new-command-for-old-root")
                        .await
                        .unwrap()
                        .error
                        .is_some()
                );
                assert_eq!(
                    store
                        .execution_record("next")
                        .await
                        .unwrap()
                        .unwrap()
                        .status,
                    "completed"
                );
            }
        }
    }
}
#[tokio::test]
async fn cancelled_child_model_requires_original_fenced_evidence_and_settles_both_claims_once() {
    use crate::lease::LeaseAuthority;
    use crate::runtime_contract::{
        CancelledChildModel, RecoveryLifecycle, RunLifecycle, RuntimeHandle,
    };
    let directory = tempfile::tempdir().unwrap();
    let native = SqliteStore::open(&directory.path().join("runtime.sqlite")).unwrap();
    let (_registry, system, _) = setup(
        &native,
        &directory.path().join("unused"),
        Arc::new(tokio::sync::Notify::new()),
        false,
    );
    // Exercise the erased authority used by the real Host, not a direct SQL mock.
    let store = RuntimeHandle::erase(native.clone());
    let compiled = system.program("chat").unwrap();
    let context = RunContext::new("thread", "root");
    let lease = store
        .acquire_lease(
            compiled.agent.checkpoint_key(&context.thread_id),
            "worker".into(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    let root = ExecutionRecord {
        submission: None,
        run_id: context.run_id.clone(),
        thread_id: context.thread_id.clone(),
        snapshot: compiled.snapshot.clone(),
        composition: compiled.agent.composition_identity().into(),
        status: "running".into(),
        outcome: None,
        error: None,
        model_failure: None,
    };
    assert_eq!(
        store
            .begin_execution(&lease, root.clone(), false)
            .await
            .unwrap(),
        "root"
    );
    let child_ctx = RunContext::new("child-thread", "child");
    let child = ChildRunRecord {
        root_run_id: root.run_id.clone(),
        parent_run_id: root.run_id.clone(),
        run_id: child_ctx.run_id.clone(),
        thread_id: child_ctx.thread_id.clone(),
        agent_name: compiled.agent.name().into(),
        composition: root.composition.clone(),
        status: "paused".into(),
        error: None,
        kind: Some("agent".into()),
        checkpoint_key: Some(compiled.agent.checkpoint_key(&child_ctx.thread_id)),
        workflow_ref: None,
        node_id: Some("task-call".into()),
    };
    store
        .begin_attached_child(&lease, child.clone())
        .await
        .unwrap();
    let guarded = store.fenced_state(&lease).unwrap();
    let cp = crate::Checkpoint {
        version: 1,
        revision: 1,
        composition: child.composition.clone(),
        state: RunState {
            execution_run_id: Some(child.run_id.clone()),
            pending_model: Some(crate::model::PendingModel {
                operation_id: "model-call".into(),
                request: ModelRequest {
                    messages: vec![],
                    tools: vec![],
                    settings: json!({}),
                },
                context_revisions: vec![],
            }),
            ..Default::default()
        },
    };
    guarded
        .save(child.checkpoint_key.as_deref().unwrap(), None, cp.clone())
        .await
        .unwrap();
    let recovery = ModelRecovery::new(Arc::new(guarded.clone()), &child.composition, &child_ctx);
    let fingerprint = "a".repeat(64);
    let ticket = recovery
        .evidence_ticket(&child_ctx, "model-call", &fingerprint, 0, 0)
        .unwrap();
    let receipt = ModelReconciliation {
        ticket: ticket.clone(),
        result: ModelReconciliationResult::Completed {
            response: ModelResponse {
                output: "accepted provider response".into(),
                input_tokens: 3,
                output_tokens: 2,
                ..Default::default()
            },
        },
    };
    let scope = BudgetScope {
        root_run_id: root.run_id.clone(),
        identity: "test-floor".into(),
    };
    let spec = BudgetSpec {
        scope: scope.clone(),
        limits: BudgetLimits::default(),
    };
    let reserved = BudgetCost {
        model_calls: 1,
        input_tokens: 10,
        output_tokens: 5,
        ..Default::default()
    };
    guarded.enroll(&spec).await.unwrap();
    let model_id = serde_json::to_string(&("model-call", 0)).unwrap();
    let group_id = crate::identity::key_hash("child-control", &[&child.run_id, "0"]);
    for (operation_id, activity, reserve, fingerprint) in [
        (model_id, BudgetActivity::Operation, reserved, fingerprint),
        (
            group_id,
            BudgetActivity::Child,
            BudgetCost {
                child_calls: 1,
                ..Default::default()
            },
            "b".repeat(64),
        ),
    ] {
        let request = BudgetRequest {
            operation_id,
            fingerprint,
            reserve,
            depth: 1,
            activity,
            unbounded_tokens: false,
        };
        let BudgetDecision::Granted(reservation) = guarded.reserve(&spec, &request).await.unwrap()
        else {
            panic!("new claim")
        };
        assert!(matches!(
            guarded.claim(&reservation).await.unwrap(),
            BudgetClaim::Dispatch
        ));
    }
    recovery
        .note_model_attempt(ModelReconciliationTarget {
            ticket,
            reserved,
            unbounded_tokens: false,
            evidence_accepted: false,
            unmetered: false,
            physical_receipts: Vec::new(),
        })
        .await
        .unwrap();
    let cancellation = CancelledChildModel {
        root,
        child,
        ledger_root: "root".into(),
        checkpoint: cp,
        receipt: receipt.clone(),
        group_epoch: 0,
    };
    // Matching checkpoint digests alone do not establish the child run ID.
    let mut wrong_run = cancellation.clone();
    wrong_run.checkpoint.state.execution_run_id = Some("foreign-child".into());
    assert!(wrong_run.verify_checkpoint(&wrong_run.checkpoint).is_err());
    assert!(
        cancellation
            .verify_checkpoint(&cancellation.checkpoint)
            .is_ok()
    );
    let identity = crate::runtime_contract::RecoveryRootIdentity {
        root_run_id: cancellation.root.run_id.clone(),
        thread_id: cancellation.root.thread_id.clone(),
        thread_key: lease.key().to_owned(),
        composition: cancellation.root.composition.clone(),
        snapshot: cancellation.root.snapshot.clone(),
    };
    let mut tool = crate::runtime_contract::ChildReconciliation {
        child_run_id: cancellation.child.run_id.clone(),
        model_sequence: 5,
        call: crate::ToolCall {
            id: "call".into(),
            name: "tool".into(),
            arguments: json!({}),
        },
        result: json!({"observed":true}),
        is_error: false,
    };
    assert!(
        crate::runtime_contract::ToolEvidence::Attached(tool.clone())
            .normalize(&identity)
            .is_ok()
    );
    let mut target = cancellation.checkpoint.clone();
    target.state.model_sequence = tool.model_sequence;
    target.state.in_flight = Some(tool.call.clone());
    target.state.pending_tools.push_back(tool.call.clone());
    let verify = |cp: &crate::Checkpoint| {
        crate::runtime_contract::SavedToolEvidence::verify_target(
            cp,
            &tool,
            &cancellation.child.composition,
            false,
        )
    };
    assert!(verify(&target).unwrap());
    target.state.execution_run_id = Some("another-child".into());
    assert!(verify(&target).is_err());
    target.state.execution_run_id = None; // legacy child record, not a foreign run
    assert!(verify(&target).unwrap());
    tool.call.id.clear();
    assert!(
        crate::runtime_contract::ToolEvidence::Attached(tool)
            .normalize(&identity)
            .is_err()
    );

    let before = guarded.inspect(&scope).await.unwrap().unwrap();
    assert!(
        store
            .settle_cancelled_child_model(&lease, cancellation.clone())
            .await
            .is_err(),
        "must not settle a proposal before acceptance"
    );
    recovery
        .accept_model_command(receipt, true, Some("provider-evidence"))
        .await
        .unwrap();
    let foreign = store
        .acquire_lease(
            "another-thread".into(),
            "other-worker".into(),
            Duration::from_secs(30),
        )
        .await
        .unwrap();
    assert!(
        store
            .settle_cancelled_child_model(&foreign, cancellation.clone())
            .await
            .is_err()
    );
    let mut wrong_epoch = cancellation.clone();
    wrong_epoch.group_epoch = 1;
    assert!(
        store
            .settle_cancelled_child_model(&lease, wrong_epoch)
            .await
            .is_err()
    );
    let mut wrong = cancellation.clone();
    if let ModelReconciliationResult::Completed { response } = &mut wrong.receipt.result {
        response.input_tokens = 4;
    }
    assert!(
        store
            .settle_cancelled_child_model(&lease, wrong)
            .await
            .is_err()
    );
    let mut wrong_checkpoint = cancellation.clone();
    wrong_checkpoint.checkpoint.revision += 1;
    assert!(
        store
            .settle_cancelled_child_model(&lease, wrong_checkpoint)
            .await
            .is_err()
    );
    assert_eq!(guarded.inspect(&scope).await.unwrap().unwrap(), before);
    assert_eq!(native.children("root").await.unwrap()[0].status, "paused");
    store
        .settle_cancelled_child_model(&lease, cancellation.clone())
        .await
        .unwrap();
    let settled = guarded.inspect(&scope).await.unwrap().unwrap();
    assert_eq!(settled.used.model_calls, 1);
    assert_eq!(settled.used.child_calls, 1);
    assert_eq!(settled.used.input_tokens, 3);
    assert_eq!(settled.used.output_tokens, 2);
    assert_eq!(settled.reserved, BudgetCost::default());
    assert_eq!(
        native.children("root").await.unwrap()[0].status,
        "cancelled"
    );
    store
        .settle_cancelled_child_model(&lease, cancellation.clone())
        .await
        .unwrap();
    assert_eq!(guarded.inspect(&scope).await.unwrap().unwrap(), settled);
    store.release_lease(&lease).await.unwrap();
    assert!(
        store
            .settle_cancelled_child_model(&lease, cancellation)
            .await
            .is_err()
    );
    assert_eq!(native.inspect(&scope).await.unwrap().unwrap(), settled);
}

#[tokio::test]
async fn retired_accounting_settles_closed_root_while_next_turn_owns_thread() {
    use crate::lease::LeaseAuthority;
    use crate::model::physical::PhysicalObservation;
    use crate::runtime_contract::{RunLifecycle, RuntimeHandle};
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.sqlite");
    let native = SqliteStore::open(&db).unwrap();
    let (_registry, system, _) = setup(
        &native,
        &dir.path().join("unused"),
        Arc::new(tokio::sync::Notify::new()),
        false,
    );
    let store = RuntimeHandle::erase(native.clone());
    let compiled = system.program("chat").unwrap();
    let ctx = RunContext::new("thread", "root");
    let key = compiled.agent.checkpoint_key(&ctx.thread_id);
    let lease = store
        .acquire_lease(key.clone(), "worker".into(), Duration::from_secs(60))
        .await
        .unwrap();
    let mut root = ExecutionRecord {
        submission: None,
        run_id: ctx.run_id.clone(),
        thread_id: ctx.thread_id.clone(),
        snapshot: compiled.snapshot.clone(),
        composition: compiled.agent.composition_identity().into(),
        status: "running".into(),
        outcome: None,
        error: None,
        model_failure: None,
    };
    store
        .begin_execution(&lease, root.clone(), false)
        .await
        .unwrap();
    let guarded = store.fenced_state(&lease).unwrap();
    let journal = ModelRecovery::new(Arc::new(guarded.clone()), &root.composition, &ctx);
    let fingerprint = "a".repeat(64);
    let ticket = journal
        .evidence_ticket(&ctx, "retired", &fingerprint, 0, 0)
        .unwrap();
    let scope = BudgetScope {
        root_run_id: "root".into(),
        identity: "original-floor".into(),
    };
    let spec = BudgetSpec {
        scope: scope.clone(),
        limits: BudgetLimits::default(),
    };
    let reserved = BudgetCost {
        model_calls: 1,
        input_tokens: 10,
        output_tokens: 5,
        ..Default::default()
    };
    let req = BudgetRequest {
        operation_id: serde_json::to_string(&("retired", 0)).unwrap(),
        fingerprint,
        reserve: reserved,
        depth: 0,
        activity: BudgetActivity::Operation,
        unbounded_tokens: false,
    };
    let BudgetGroupDecision::Ready(held) = guarded.admit_group(&[spec], &req, false).await.unwrap()
    else {
        panic!("expected original claim")
    };
    journal
        .note_model_attempt(ModelReconciliationTarget {
            ticket: ticket.clone(),
            reserved,
            unbounded_tokens: false,
            evidence_accepted: false,
            unmetered: false,
            physical_receipts: Vec::new(),
        })
        .await
        .unwrap();
    let physical = journal.physical_journal(ticket.clone()).unwrap();
    let original = physical
        .claim(1, "b".repeat(64), "c".repeat(64))
        .await
        .unwrap();
    let receipts = physical.receipts().await.unwrap();
    let proof = physical
        .prepare_deferral(&held, 1, &receipts, None)
        .await
        .unwrap();
    guarded.defer_model_group(&held, &proof).await.unwrap();
    let cp = crate::Checkpoint {
        version: 1,
        revision: 1,
        composition: root.composition.clone(),
        state: RunState {
            complete: true,
            execution_run_id: Some("root".into()),
            ..Default::default()
        },
    };
    guarded.save(&key, None, cp.clone()).await.unwrap();
    root.status = "completed".into();
    root.outcome = Some(RunOutcome::Completed {
        output: "semantic winner".into(),
        state: cp.state,
    });
    store.finish_execution(&lease, root.clone()).await.unwrap();
    store.release_lease(&lease).await.unwrap();
    // Old run is terminal; a different run now owns the same mutable thread key.
    let next_lease = store
        .acquire_lease(key.clone(), "next-worker".into(), Duration::from_secs(60))
        .await
        .unwrap();
    let mut next = root.clone();
    next.run_id = "next".into();
    next.status = "running".into();
    next.outcome = None;
    store
        .begin_execution(&next_lease, next.clone(), false)
        .await
        .unwrap();
    let next_cp = crate::Checkpoint {
        version: 1,
        revision: 2,
        composition: root.composition.clone(),
        state: RunState {
            execution_run_id: Some("next".into()),
            ..Default::default()
        },
    };
    store
        .fenced_state(&next_lease)
        .unwrap()
        .save(&key, Some(1), next_cp.clone())
        .await
        .unwrap();
    // Original late callback is represented by immutable accounting evidence,
    // not access to the new live execution or its checkpoint.
    let reopened = SqliteStore::open(&db).unwrap();
    let supervisor = RunSupervisor::new(RuntimeHandle::erase(reopened.clone()));
    let debt = supervisor
        .retired_model_accounting_targets("root", "root")
        .await
        .unwrap();
    assert_eq!(debt.len(), 1);
    assert_eq!(debt[0].ticket, ticket);
    let unresolved = supervisor
        .settle_retired_model_accounting("root", &ticket, None)
        .await
        .unwrap();
    assert!(!unresolved.settled);
    assert_eq!(unresolved.unknown_requests, 1);
    let original_journal = ModelRecovery::new(Arc::new(reopened.clone()), &root.composition, &ctx);
    original_journal
        .physical_journal(ticket.clone())
        .unwrap()
        .observe(
            &original,
            PhysicalObservation::Usage {
                input_tokens: 4,
                output_tokens: 2,
            },
        )
        .await
        .unwrap();
    assert!(
        supervisor
            .settle_retired_model_accounting("next", &ticket, None)
            .await
            .is_err()
    );
    let result = supervisor
        .settle_retired_model_accounting("root", &ticket, None)
        .await
        .unwrap();
    assert!(result.settled && !result.already_settled);
    assert_eq!(
        (result.known_input_tokens, result.known_output_tokens),
        (4, 2)
    );
    assert!(
        supervisor
            .settle_retired_model_accounting("root", &ticket, None)
            .await
            .unwrap()
            .already_settled
    );
    assert!(
        supervisor
            .retired_model_accounting_targets("root", "root")
            .await
            .unwrap()
            .is_empty()
    );
    let ledger = reopened.inspect(&scope).await.unwrap().unwrap();
    assert_eq!(
        (
            ledger.used.model_calls,
            ledger.used.input_tokens,
            ledger.used.output_tokens,
            ledger.active_operations
        ),
        (1, 4, 2, 0)
    );
    assert_eq!(ledger.reserved, BudgetCost::default());
    assert_eq!(
        content_digest(&reopened.load(&key).await.unwrap().unwrap()).unwrap(),
        content_digest(&next_cp).unwrap()
    );
    assert_eq!(
        content_digest(&reopened.execution_record("root").await.unwrap().unwrap()).unwrap(),
        content_digest(&root).unwrap()
    );
    assert_eq!(
        reopened
            .execution_record("next")
            .await
            .unwrap()
            .unwrap()
            .status,
        "running"
    );
    store.release_lease(&next_lease).await.unwrap();
}
