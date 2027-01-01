use super::*;
use crate::{InMemoryCheckpointer, governance::*};
use std::sync::atomic::{AtomicUsize, Ordering};

struct WaitingModel {
    known_failures: usize,
    calls: Arc<AtomicUsize>,
    started: Arc<tokio::sync::Notify>,
}

#[tokio::test]
async fn only_an_unsent_attempt_releases_the_provider_budget_after_a_local_failure() {
    struct FailingTransport(bool);
    #[async_trait::async_trait]
    impl Model for FailingTransport {
        fn tracks_dispatch(&self) -> bool {
            true
        }
        async fn request_bound(
            &self,
            _: &ModelRequest,
            _: &RunContext,
        ) -> Result<crate::model::ModelRequestBound, Error> {
            Ok(crate::model::ModelRequestBound {
                max_calls: 1,
                max_input_tokens: Some(262144),
                max_output_tokens: Some(12288),
            })
        }
        async fn complete(
            &self,
            _: ModelRequest,
            ctx: &RunContext,
        ) -> Result<ModelResponse, Error> {
            if self.0 {
                ctx.capabilities
                    .get::<crate::model::ModelDispatch>()
                    .unwrap()
                    .before_send()?;
            }
            Err(Error::Model("protocol request failed".into()))
        }
    }
    for sent in [false, true] {
        let (ctx, _journal, store, scope, _, _guard) = setup().await;
        let err = sample_model(
            &FailingTransport(sent),
            request(),
            &ctx,
            "operation",
            true,
            |_| async { Ok(()) },
        )
        .await;
        assert!(matches!(err, Err(Error::ModelFailure(_))));
        let ledger = store.inspect(&scope).await.unwrap().unwrap();
        assert_eq!(
            ledger.used.input_tokens + ledger.used.output_tokens,
            if sent { 274432 } else { 0 }
        );
        assert_eq!(ledger.used.model_calls, u64::from(sent));
        assert_eq!(ledger.reserved, BudgetCost::default());
        assert_eq!(ledger.active_operations, 0);
    }
    let fence = crate::model::ModelDispatch::default();
    assert!(fence.close_unsent());
    assert!(fence.before_send().is_err());
}
#[tokio::test]
async fn confirmed_length_failure_charges_exact_once_and_ignores_untrusted_or_stale_claims() {
    use crate::model::{ConfirmedFailureUsage, ModelDispatch};
    struct Truncated {
        mode: u8,
        calls: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl Model for Truncated {
        fn tracks_dispatch(&self) -> bool {
            true
        }
        async fn request_bound(
            &self,
            _: &ModelRequest,
            _: &RunContext,
        ) -> Result<crate::model::ModelRequestBound, Error> {
            Ok(crate::model::ModelRequestBound {
                max_calls: 2,
                max_input_tokens: Some(100),
                max_output_tokens: Some(50),
            })
        }
        async fn complete(
            &self,
            _: ModelRequest,
            ctx: &RunContext,
        ) -> Result<ModelResponse, Error> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let dispatch = ctx.capabilities.get::<ModelDispatch>().unwrap();
            dispatch.before_send()?;
            if self.mode != 0 {
                dispatch.confirm_failed_response_usage(ConfirmedFailureUsage {
                    input_tokens: 17,
                    output_tokens: 9,
                    physical_requests: 1,
                });
            }
            if self.mode == 2 {
                dispatch.before_send()?;
            }
            Err(Error::ModelFailure(ModelFailure {
                category: "protocol".into(),
                code: Some("completion_length".into()),
                message: "truncated".into(),
                status: None,
                retryable: false,
                retry_after_ms: None,
                details: json!({"_model_runtime_failure_usage":{
                    "input_tokens": 1, "output_tokens": 1, "physical_requests": 1
                }}),
            }))
        }
    }
    #[derive(Default)]
    struct Sink(std::sync::Mutex<std::collections::BTreeMap<String, crate::events::RunEvent>>);
    #[async_trait::async_trait]
    impl crate::events::EventSink for Sink {
        async fn record(
            &self,
            _: crate::events::EventScope,
            _: crate::events::RunEvent,
        ) -> Result<(), Error> {
            panic!("failed usage must have stable producer identity")
        }
        async fn record_once(
            &self,
            _: crate::events::EventScope,
            event: crate::events::RunEvent,
            key: &str,
        ) -> Result<(), Error> {
            self.0.lock().unwrap().entry(key.into()).or_insert(event);
            Ok(())
        }
    }
    for mode in 0..=2 {
        let (mut ctx, _, store, scope, _, _guard) = setup().await;
        let sink = Arc::new(Sink::default());
        ctx.capabilities
            .insert(crate::events::EventSinkBinding(sink.clone()));
        let model = Truncated {
            mode,
            calls: AtomicUsize::new(0),
        };
        for _ in 0..2 {
            assert!(matches!(
                sample(&model, &ctx, "truncated").await,
                Err(Error::ModelFailure(_))
            ));
        }
        let ledger = store.inspect(&scope).await.unwrap().unwrap();
        assert_eq!(model.calls.load(Ordering::SeqCst), 1);
        assert_eq!(ledger.reserved, BudgetCost::default());
        assert_eq!(ledger.active_operations, 0);
        if mode == 1 {
            assert_eq!(
                (
                    ledger.used.model_calls,
                    ledger.used.input_tokens,
                    ledger.used.output_tokens
                ),
                (1, 17, 9)
            );
            let events = sink.0.lock().unwrap();
            assert_eq!(events.len(), 1);
            assert!(matches!(
                events.values().next().unwrap(),
                crate::events::RunEvent::ModelUsage {
                    input_tokens: 17,
                    output_tokens: 9,
                    ..
                }
            ));
        } else {
            assert_eq!(
                (
                    ledger.used.model_calls,
                    ledger.used.input_tokens,
                    ledger.used.output_tokens
                ),
                (if mode == 2 { 2 } else { 1 }, 100, 50)
            );
            assert!(sink.0.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn parsed_completion_cancelled_before_delivery_keeps_usage_without_effects() {
    use crate::model::{ConfirmedFailureUsage, ModelDispatch};
    struct CancelBeforeDelivery(bool);
    #[async_trait::async_trait]
    impl Model for CancelBeforeDelivery {
        fn tracks_dispatch(&self) -> bool {
            true
        }
        async fn request_bound(
            &self,
            _: &ModelRequest,
            _: &RunContext,
        ) -> Result<crate::model::ModelRequestBound, Error> {
            Ok(crate::model::ModelRequestBound {
                max_calls: 2,
                max_input_tokens: Some(100),
                max_output_tokens: Some(50),
            })
        }
        async fn complete(
            &self,
            _: ModelRequest,
            context: &RunContext,
        ) -> Result<ModelResponse, Error> {
            let dispatch = context.capabilities.get::<ModelDispatch>().unwrap();
            dispatch.before_send()?;
            if self.0 {
                dispatch.confirm_completed_response_usage(ConfirmedFailureUsage {
                    input_tokens: 17,
                    output_tokens: 9,
                    physical_requests: 1,
                });
            }
            // The observer has not received the terminal response.
            context.cancel.cancel();
            std::future::pending().await
        }
    }
    #[derive(Default)]
    struct Sink(std::sync::Mutex<std::collections::BTreeMap<String, crate::events::RunEvent>>);
    #[async_trait::async_trait]
    impl crate::events::EventSink for Sink {
        async fn record(
            &self,
            _: crate::events::EventScope,
            _: crate::events::RunEvent,
        ) -> Result<(), Error> {
            panic!("stopped usage requires durable producer identity");
        }
        async fn record_once(
            &self,
            _: crate::events::EventScope,
            event: crate::events::RunEvent,
            key: &str,
        ) -> Result<(), Error> {
            self.0.lock().unwrap().entry(key.into()).or_insert(event);
            Ok(())
        }
    }
    for known in [false, true] {
        let (mut context, _, store, scope, _, _guard) = setup().await;
        let sink = Arc::new(Sink::default());
        context
            .capabilities
            .insert(crate::events::EventSinkBinding(sink.clone()));
        assert!(matches!(
            sample(
                &CancelBeforeDelivery(known),
                &context,
                "cancel-before-delivery"
            )
            .await,
            Err(Error::Cancelled)
        ));
        let ledger = store.inspect(&scope).await.unwrap().unwrap();
        assert_eq!(ledger.used.model_calls, 1);
        assert_eq!(
            (ledger.used.input_tokens, ledger.used.output_tokens),
            if known { (17, 9) } else { (100, 50) }
        );
        assert_eq!(ledger.reserved, BudgetCost::default());
        assert_eq!(ledger.active_operations, 0);
        let events = sink.0.lock().unwrap();
        assert_eq!(events.len(), usize::from(known));
        if known {
            assert!(matches!(
                events.values().next().unwrap(),
                crate::events::RunEvent::ModelUsage {
                    input_tokens: 17,
                    output_tokens: 9,
                    ..
                }
            ));
        }
    }
    // Closing the fence is atomic with receipt capture. Never revive a
    // canceled transport or overwrite its settled usage with late evidence.
    let dispatch = ModelDispatch::default();
    dispatch.before_send().unwrap();
    assert_eq!(dispatch.close_attempt().unwrap(), (1, None));
    dispatch.confirm_completed_response_usage(ConfirmedFailureUsage {
        input_tokens: 17,
        output_tokens: 9,
        physical_requests: 1,
    });
    assert_eq!(dispatch.close_attempt().unwrap(), (1, None));
    assert!(dispatch.before_send().is_err());
}

#[async_trait::async_trait]
impl Model for WaitingModel {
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
    async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
        if self.calls.fetch_add(1, Ordering::SeqCst) < self.known_failures {
            return Err(Error::Model("known provider rejection".into()));
        }
        self.started.notify_one();
        std::future::pending().await
    }
}
async fn setup() -> (
    RunContext,
    ModelRecovery,
    Arc<InMemoryBudgetStore>,
    BudgetScope,
    WaitingModel,
    super::super::super::runtime::RunBudgetGuard,
) {
    let store = Arc::new(InMemoryBudgetStore::default());
    let profile = Arc::new(
        GovernanceProfile::new(
            Arc::new(
                InstalledBudget::install(
                    store.clone(),
                    BudgetLimits::default(),
                    "model-evidence",
                    1,
                )
                .unwrap(),
            ),
            BudgetLimits {
                max_model_calls: Some(10),
                ..Default::default()
            },
            ModelRetryPolicy::default(),
        )
        .unwrap(),
    );
    let mut context = RunContext::new("thread", "run");
    let guard = runtime::prepare(std::slice::from_ref(&profile), &mut context, false)
        .await
        .unwrap();
    let scope = BudgetScope {
        root_run_id: "run".into(),
        identity: profile.identity().into(),
    };
    let journal = ModelRecovery::new(
        Arc::new(InMemoryCheckpointer::default()),
        "composition",
        &context,
    );
    context.capabilities.insert(journal.clone());
    (
        context,
        journal,
        store,
        scope,
        WaitingModel {
            known_failures: 0,
            calls: Arc::new(AtomicUsize::new(0)),
            started: Arc::new(tokio::sync::Notify::new()),
        },
        guard,
    )
}

#[tokio::test]
async fn evidence_selects_the_retry_generation_without_replacing_its_settled_failure() {
    let (context, journal, store, scope, mut model, _guard) = setup().await;
    model.known_failures = 1;
    assert!(matches!(
        sample(&model, &context, "operation").await,
        Err(Error::ModelFailure(_))
    ));
    let failure = journal.failure_ticket().await.unwrap().unwrap();
    journal
        .authorize(&ModelRetryCommand {
            command_id: "retry".into(),
            ticket: failure,
        })
        .await
        .unwrap();
    {
        let future = sample(&model, &context, "operation");
        tokio::pin!(future);
        tokio::select! {r=&mut future=>panic!("{r:?}"),_=model.started.notified()=>{}}
    }
    let target = journal.model_targets().await.unwrap().remove(0);
    assert_eq!(target.ticket.request.generation, 1);
    journal
        .accept_model_evidence(
            ModelReconciliation {
                ticket: target.ticket,
                result: ModelReconciliationResult::Completed {
                    response: response("retry-result"),
                },
            },
            true,
        )
        .await
        .unwrap();
    assert_eq!(
        sample(&model, &context, "operation").await.unwrap().output,
        "retry-result"
    );
    assert_eq!(model.calls.load(Ordering::SeqCst), 2);
    let summary = store.inspect(&scope).await.unwrap().unwrap();
    assert_eq!(summary.used.model_calls, 2);
    assert_eq!(
        (summary.used.input_tokens, summary.used.output_tokens),
        (13, 7)
    );
    assert_eq!(summary.reserved, BudgetCost::default());
}

#[tokio::test]
async fn evidence_reporting_more_than_the_bound_records_usage_and_blocks_the_original_budget() {
    let (context, journal, store, scope, model, _guard) = setup().await;
    {
        let future = sample(&model, &context, "operation");
        tokio::pin!(future);
        tokio::select! {r=&mut future=>panic!("{r:?}"),_=model.started.notified()=>{}}
    }
    let target = journal.model_targets().await.unwrap().remove(0);
    let mut output = response("over-bound");
    output.input_tokens = 20;
    journal
        .accept_model_evidence(
            ModelReconciliation {
                ticket: target.ticket,
                result: ModelReconciliationResult::Completed { response: output },
            },
            true,
        )
        .await
        .unwrap();
    assert!(matches!(
        sample(&model, &context, "operation").await,
        Err(Error::BudgetExceeded)
    ));
    let summary = store.inspect(&scope).await.unwrap().unwrap();
    assert_eq!(summary.used.input_tokens, 20);
    assert!(summary.blocked.is_some());
    assert_eq!(summary.reserved, BudgetCost::default());
    assert!(journal.model_targets().await.unwrap().is_empty());
    assert_eq!(model.calls.load(Ordering::SeqCst), 1);
}
fn request() -> ModelRequest {
    ModelRequest {
        messages: vec![],
        tools: vec![],
        settings: Value::Null,
    }
}
fn response(output: &str) -> ModelResponse {
    ModelResponse {
        output: output.into(),
        input_tokens: 3,
        output_tokens: 2,
        ..Default::default()
    }
}
async fn sample(
    model: &dyn Model,
    context: &RunContext,
    operation: &str,
) -> Result<ModelResponse, Error> {
    sample_model(model, request(), context, operation, true, |_| async {
        Ok(())
    })
    .await
}
#[tokio::test]
async fn legacy_claimed_intent_gets_a_ticket_and_consumes_evidence_without_new_io_or_free_usage() {
    let (context, journal, store, scope, model, _guard) = setup().await;
    let control = context.capabilities.get::<BudgetControl>().unwrap();
    let fingerprint = crate::governance::recovery::fingerprint(&request()).unwrap();
    let request = BudgetRequest {
        operation_id: serde_json::to_string(&("operation", 0u32)).unwrap(),
        fingerprint,
        reserve: BudgetCost {
            steps: 1,
            model_calls: 1,
            input_tokens: 10,
            output_tokens: 5,
            ..Default::default()
        },
        depth: 0,
        activity: BudgetActivity::Operation,
        unbounded_tokens: false,
    };
    let BudgetDecision::Granted(held) = store
        .reserve(&control.entries[0].spec, &request)
        .await
        .unwrap()
    else {
        panic!("fresh intent")
    };
    assert!(matches!(
        store.claim(&held).await.unwrap(),
        BudgetClaim::Dispatch
    ));
    assert!(matches!(
        sample(&model, &context, "operation").await,
        Err(Error::GovernancePaused(_))
    ));
    let targets = journal.model_targets().await.unwrap();
    assert_eq!(targets.len(), 1);
    let receipt = ModelReconciliation {
        ticket: targets[0].ticket.clone(),
        result: ModelReconciliationResult::Completed {
            response: response("operator-result"),
        },
    };
    for field in ["scope", "generation", "attempt", "fingerprint"] {
        let mut bad = receipt.clone();
        match field {
            "scope" => bad.ticket.request.operation_scope = Some("wrong".into()),
            "generation" => bad.ticket.request.generation = 1,
            "attempt" => bad.ticket.attempt = 1,
            _ => bad.ticket.request.request_fingerprint = "0".repeat(64),
        };
        assert!(journal.accept_model_evidence(bad, true).await.is_err());
    }
    assert!(
        journal
            .accept_model_evidence(receipt.clone(), false)
            .await
            .is_err()
    );
    journal
        .accept_model_evidence(receipt.clone(), true)
        .await
        .unwrap();
    journal
        .accept_model_evidence(receipt.clone(), false)
        .await
        .unwrap();
    assert!(journal.model_targets().await.unwrap()[0].evidence_accepted);
    assert_eq!(
        sample(&model, &context, "operation").await.unwrap().output,
        "operator-result"
    );
    assert_eq!(
        sample(&model, &context, "operation").await.unwrap().output,
        "operator-result"
    );
    let used = store.inspect(&scope).await.unwrap().unwrap();
    assert_eq!(
        used.used,
        BudgetCost {
            input_tokens: 3,
            output_tokens: 2,
            ..request.reserve
        }
    );
    assert_eq!(used.reserved, BudgetCost::default());
    assert_eq!(used.active_operations, 0);
    assert_eq!(model.calls.load(Ordering::SeqCst), 0);
    assert!(journal.model_targets().await.unwrap().is_empty());
    let mut changed = receipt;
    changed.result = ModelReconciliationResult::Completed {
        response: response("replacement"),
    };
    assert!(journal.accept_model_evidence(changed, true).await.is_err());
}
#[tokio::test]
async fn native_budget_receipt_wins_over_operator_evidence_after_a_lost_acknowledgement() {
    let (context, journal, store, _scope, model, _guard) = setup().await;
    {
        let future = sample(&model, &context, "operation");
        tokio::pin!(future);
        tokio::select! {r=&mut future=>panic!("{r:?}"),_=model.started.notified()=>{}}
    }
    let target = journal.model_targets().await.unwrap().remove(0);
    let receipt = ModelReconciliation {
        ticket: target.ticket.clone(),
        result: ModelReconciliationResult::Completed {
            response: response("operator-result"),
        },
    };
    journal.accept_model_evidence(receipt, true).await.unwrap();
    let control = context.capabilities.get::<BudgetControl>().unwrap();
    let request = BudgetRequest {
        operation_id: serde_json::to_string(&("operation", 0u32)).unwrap(),
        fingerprint: target.ticket.request.request_fingerprint,
        reserve: target.reserved,
        depth: 0,
        activity: BudgetActivity::Operation,
        unbounded_tokens: false,
    };
    let BudgetDecision::Uncertain(held) = store
        .reserve(&control.entries[0].spec, &request)
        .await
        .unwrap()
    else {
        panic!("claimed intent")
    };
    store
        .settle(
            &held,
            BudgetReceipt {
                used: BudgetCost {
                    steps: 1,
                    model_calls: 1,
                    input_tokens: 3,
                    output_tokens: 2,
                    ..Default::default()
                },
                value: json!({"outcome":"completed","response":response("native-result")}),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        sample(&model, &context, "operation").await.unwrap().output,
        "native-result"
    );
    assert!(journal.model_targets().await.unwrap().is_empty());
    assert_eq!(model.calls.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn parallel_scoped_intents_keep_distinct_tickets_without_lost_updates() {
    let (context, journal, _store, _scope, model, _guard) = setup().await;
    let first = operation_context(&context, "first-scope");
    let second = operation_context(&context, "second-scope");
    {
        let joined = async {
            tokio::join!(
                sample(&model, &first, "first"),
                sample(&model, &second, "second")
            )
        };
        tokio::pin!(joined);
        let observed = async {
            while model.calls.load(Ordering::SeqCst) < 2 {
                model.started.notified().await
            }
        };
        tokio::select! {r=&mut joined=>panic!("{r:?}"),_=observed=>{}}
    }
    let targets = journal.model_targets().await.unwrap();
    assert_eq!(targets.len(), 2);
    let target = targets
        .into_iter()
        .find(|t| t.ticket.request.operation_scope.as_deref() == Some("first-scope"))
        .unwrap();
    journal
        .accept_model_evidence(
            ModelReconciliation {
                ticket: target.ticket,
                result: ModelReconciliationResult::Completed {
                    response: response("first-result"),
                },
            },
            true,
        )
        .await
        .unwrap();
    assert_eq!(
        sample(&model, &first, "first").await.unwrap().output,
        "first-result"
    );
    assert_eq!(journal.model_targets().await.unwrap().len(), 1);
    assert_eq!(model.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn failure_evidence_settles_once_and_issues_the_original_explicit_retry_ticket() {
    let (context, journal, store, scope, model, _guard) = setup().await;
    {
        let future = sample(&model, &context, "operation");
        tokio::pin!(future);
        tokio::select! {r=&mut future=>panic!("{r:?}"),_=model.started.notified()=>{}}
    }
    let target = journal.model_targets().await.unwrap().remove(0);
    let receipt = ModelReconciliation {
        ticket: target.ticket.clone(),
        result: ModelReconciliationResult::Failed {
            failure: crate::model::ModelFailure {
                category: "auth".into(),
                message: "provider rejected the request".into(),
                status: Some(401),
                retryable: false,
                retry_after_ms: None,
                code: None,
                details: json!({"_model_runtime_failure_usage":{"input_tokens":99},"_model_runtime_partial_usage":{"dispatched_requests":8},"external":"observed"}),
            },
        },
    };
    journal
        .accept_model_evidence(receipt.clone(), true)
        .await
        .unwrap();
    for _ in 0..2 {
        assert!(
            matches!(sample(&model,&context,"operation").await,Err(Error::ModelFailure(failure)) if failure.status==Some(401) && failure.details==json!({"external":"observed"}))
        );
    }
    assert_eq!(model.calls.load(Ordering::SeqCst), 1);
    assert!(journal.model_targets().await.unwrap().is_empty());
    let failure = journal.failure_ticket().await.unwrap().unwrap();
    assert_eq!(failure, target.ticket.request);
    let summary = store.inspect(&scope).await.unwrap().unwrap();
    assert_eq!(summary.used, target.reserved);
    assert_eq!(summary.reserved, BudgetCost::default());
    let mut changed = receipt;
    changed.result = ModelReconciliationResult::Completed {
        response: response("forged-success"),
    };
    assert!(journal.accept_model_evidence(changed, true).await.is_err());
    journal
        .authorize(&ModelRetryCommand {
            command_id: "retry-after-evidence".into(),
            ticket: failure,
        })
        .await
        .unwrap();
    {
        let future = sample(&model, &context, "operation");
        tokio::pin!(future);
        tokio::select! {r=&mut future=>panic!("{r:?}"),_=model.started.notified()=>{}}
    }
    let retry = journal.model_targets().await.unwrap().remove(0);
    assert_eq!(retry.ticket.request.generation, 1);
    journal
        .accept_model_evidence(
            ModelReconciliation {
                ticket: retry.ticket,
                result: ModelReconciliationResult::Completed {
                    response: response("retried"),
                },
            },
            true,
        )
        .await
        .unwrap();
    assert_eq!(
        sample(&model, &context, "operation").await.unwrap().output,
        "retried"
    );
    assert_eq!(model.calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        store
            .inspect(&scope)
            .await
            .unwrap()
            .unwrap()
            .used
            .model_calls,
        2
    );
}

#[tokio::test]
async fn changed_model_bounds_replay_and_reconcile_old_dispatched_attempts_only() {
    struct UnknownBound(AtomicUsize);
    #[async_trait::async_trait]
    impl Model for UnknownBound {
        async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
            self.0.fetch_add(1, Ordering::SeqCst);
            panic!("an old claim or fresh unproven hard-bound request must not dispatch")
        }
    }
    let model = UnknownBound(AtomicUsize::new(0));
    let store = Arc::new(InMemoryBudgetStore::default());
    let profile = Arc::new(
        GovernanceProfile::new(
            Arc::new(
                InstalledBudget::install(
                    store.clone(),
                    BudgetLimits::default(),
                    "old-model-bound",
                    1,
                )
                .unwrap(),
            ),
            BudgetLimits {
                max_total_tokens: Some(100),
                ..Default::default()
            },
            ModelRetryPolicy::default(),
        )
        .unwrap(),
    );
    let mut context = RunContext::new("thread", "run");
    let _guard = runtime::prepare(std::slice::from_ref(&profile), &mut context, false)
        .await
        .unwrap();
    let journal = ModelRecovery::new(
        Arc::new(InMemoryCheckpointer::default()),
        "composition",
        &context,
    );
    context.capabilities.insert(journal.clone());
    let control = context.capabilities.get::<BudgetControl>().unwrap();
    let spec = &control.entries[0].spec;
    let old = |id: &str| BudgetRequest {
        operation_id: serde_json::to_string(&(id, 0u32)).unwrap(),
        fingerprint: recovery::fingerprint(&request()).unwrap(),
        reserve: BudgetCost {
            steps: 1,
            model_calls: 1,
            input_tokens: 10,
            output_tokens: 5,
            ..Default::default()
        },
        depth: 0,
        activity: BudgetActivity::Operation,
        unbounded_tokens: false,
    };
    let sample = |id: &'static str| {
        sample_model(&model, request(), &context, id, true, |_| async { Ok(()) })
    };
    let old_claim = old("pending");
    let BudgetGroupDecision::Ready(held) = store
        .admit_group(std::slice::from_ref(spec), &old_claim, false)
        .await
        .unwrap()
    else {
        panic!("old dispatched")
    };
    // First recover a crash between durable dispatch claim and recording its
    // reconciliation target. The target must use the old native bound.
    assert!(matches!(
        sample("pending").await,
        Err(Error::GovernancePaused(_))
    ));
    let targets = journal.model_targets().await.unwrap();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].reserved, old_claim.reserve);
    assert!(!targets[0].unbounded_tokens);
    // Exact operator evidence settles only this original claim, never IO.
    journal
        .accept_model_evidence(
            ModelReconciliation {
                ticket: targets[0].ticket.clone(),
                result: ModelReconciliationResult::Completed {
                    response: response("old result"),
                },
            },
            true,
        )
        .await
        .unwrap();
    assert_eq!(sample("pending").await.unwrap().output, "old result");
    assert_eq!(sample("pending").await.unwrap().output, "old result");
    let summary = store.inspect(&spec.scope).await.unwrap().unwrap();
    assert_eq!(
        (
            summary.used.model_calls,
            summary.used.input_tokens,
            summary.used.output_tokens
        ),
        (1, 3, 2)
    );
    assert_eq!(summary.reserved, BudgetCost::default());
    assert!(journal.model_targets().await.unwrap().is_empty());
    // Another old complete receipt whose primary checkpoint was lost.
    let completed = old("completed");
    let BudgetGroupDecision::Ready(cached) = store
        .admit_group(std::slice::from_ref(spec), &completed, false)
        .await
        .unwrap()
    else {
        panic!("old completed")
    };
    store
        .settle_group(
            &cached,
            BudgetReceipt {
                used: BudgetCost {
                    steps: 1,
                    model_calls: 1,
                    input_tokens: 3,
                    output_tokens: 2,
                    ..Default::default()
                },
                value: serde_json::to_value(CachedModel::Completed {
                    response: response("cached"),
                })
                .unwrap(),
            },
        )
        .await
        .unwrap();
    assert_eq!(sample("completed").await.unwrap().output, "cached");
    // No proof: neither a fresh operation nor an old unclaimed reservation
    // can be dispatched against a hard token ceiling.
    assert!(matches!(sample("fresh").await, Err(Error::Composition(_))));
    let unclaimed = old("unclaimed");
    let BudgetDecision::Granted(unclaimed_reservation) =
        store.reserve(spec, &unclaimed).await.unwrap()
    else {
        panic!("old unclaimed")
    };
    assert!(matches!(
        sample("unclaimed").await,
        Err(Error::Composition(_))
    ));
    assert!(
        matches!(
            store.claim(&unclaimed_reservation).await.unwrap(),
            BudgetClaim::Dispatch
        ),
        "new refusal did not claim old reservation"
    );
    // Original completed dispatch cannot be claimed again.
    assert!(matches!(
        store.claim(&held[0]).await.unwrap(),
        BudgetClaim::Replay(_)
    ));
    assert_eq!(model.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn native_prepared_settlement_recovers_without_reissuing_or_double_charging() {
    use crate::model::physical::PhysicalObservation;
    let (context, journal, store, scope, model, _guard) = setup().await;
    let fingerprint = recovery::fingerprint(&request()).unwrap();
    let operation = "native-write-ahead";
    let operation_key = serde_json::to_string(&(operation, 0u32)).unwrap();
    let reserve = BudgetCost {
        steps: 1,
        model_calls: 1,
        input_tokens: 10,
        output_tokens: 5,
        ..Default::default()
    };
    let held = runtime::reserve(
        &context,
        &operation_key,
        &fingerprint,
        reserve,
        BudgetActivity::Operation,
        false,
        false,
    )
    .await
    .unwrap();
    assert!(matches!(held, runtime::GroupAdmission::Ready(_)));
    let evidence = AttemptEvidence::new(
        Some(Arc::new(journal.clone())),
        &context,
        operation,
        &fingerprint,
        0,
        0,
        reserve,
        false,
    )
    .await
    .unwrap();
    evidence.note().await.unwrap();
    let transport = crate::model::ModelDispatch::journaled(evidence.physical_journal().unwrap());
    let physical = transport
        .before_physical_send("a".repeat(64), "b".repeat(64))
        .await
        .unwrap();
    physical
        .observe(PhysicalObservation::Usage {
            input_tokens: 3,
            output_tokens: 2,
        })
        .await
        .unwrap();
    let mut value = serde_json::to_value(CachedModel::Completed {
        response: response("native recovered"),
    })
    .unwrap();
    value["transport_dispatches"] = json!(1);
    value["physical_receipts"] =
        serde_json::to_value(transport.physical_receipts().await.unwrap()).unwrap();
    evidence
        .prepare_settlement(BudgetReceipt {
            used: BudgetCost {
                steps: 1,
                model_calls: 1,
                input_tokens: 3,
                output_tokens: 2,
                ..Default::default()
            },
            value,
        })
        .await
        .unwrap();
    // Crash BEFORE BudgetStore settlement; the next invocation must replay
    // the exact native result without opening the model adapter.
    drop(held);
    drop(transport);
    drop(evidence);
    assert_eq!(
        sample(&model, &context, operation).await.unwrap().output,
        "native recovered"
    );
    assert_eq!(
        sample(&model, &context, operation).await.unwrap().output,
        "native recovered"
    );
    let ledger = store.inspect(&scope).await.unwrap().unwrap();
    assert_eq!(
        (
            ledger.used.model_calls,
            ledger.used.input_tokens,
            ledger.used.output_tokens
        ),
        (1, 3, 2)
    );
    assert_eq!(ledger.reserved, BudgetCost::default());
    assert_eq!(model.calls.load(Ordering::SeqCst), 0);
    let ticket = journal
        .evidence_ticket(&context, operation, &fingerprint, 0, 0)
        .unwrap();
    let physical = journal.physical_journal(ticket).unwrap();
    assert!(physical.settlement().await.unwrap().is_none());
    assert_eq!(physical.receipts().await.unwrap().len(), 1);
    assert!(
        physical
            .claim(2, "c".repeat(64), "d".repeat(64))
            .await
            .is_err()
    );
}
#[tokio::test]
async fn ambiguous_native_transport_does_not_auto_retry_across_routes() {
    use crate::model::{ModelDispatch, ModelRequestBound, physical::PhysicalObservation};
    struct Gateway {
        route: char,
        fail: bool,
        defer: bool,
        accepted: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl Model for Gateway {
        fn tracks_dispatch(&self) -> bool {
            true
        }
        fn supports_deferred_accounting(&self) -> bool {
            self.defer
        }
        async fn request_bound(
            &self,
            _: &ModelRequest,
            _: &RunContext,
        ) -> Result<ModelRequestBound, Error> {
            Ok(ModelRequestBound {
                max_calls: 1,
                max_input_tokens: Some(10),
                max_output_tokens: Some(5),
            })
        }
        async fn complete(
            &self,
            _: ModelRequest,
            context: &RunContext,
        ) -> Result<ModelResponse, Error> {
            let dispatch = context.capabilities.get::<ModelDispatch>().unwrap();
            let physical = dispatch
                .before_physical_send(self.route.to_string().repeat(64), "e".repeat(64))
                .await?;
            self.accepted.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                // Provider accepted, but the transport connection disappeared.
                return Err(Error::ModelFailure(ModelFailure {
                    category: "transport".into(),
                    message: "lost answer".into(),
                    status: None,
                    retryable: true,
                    retry_after_ms: None,
                    code: Some("transport".into()),
                    details: Value::Null,
                }));
            }
            physical
                .observe(PhysicalObservation::Usage {
                    input_tokens: 3,
                    output_tokens: 2,
                })
                .await?;
            Ok(response("new logical work"))
        }
    }
    for defer in [false, true] {
        let (context, journal, store, scope, _, _guard) = setup().await;
        let a = Gateway {
            route: 'a',
            fail: true,
            defer,
            accepted: AtomicUsize::new(0),
        };
        let b = Gateway {
            route: 'b',
            fail: false,
            defer,
            accepted: AtomicUsize::new(0),
        };
        assert!(
            matches!(sample_model(&a,request(),&context,"uncertain",true, |_|async{Ok(())}).await,
        Err(Error::GovernancePaused(reason)) if reason["kind"]=="budget_uncertain" && reason["accounting_deferred"]==json!(defer))
        );
        let before = store.inspect(&scope).await.unwrap().unwrap();
        assert_eq!(before.active_operations, u32::from(!defer));
        assert_eq!(before.used.model_calls, 0);
        assert_eq!(before.reserved.model_calls, 1);
        assert!(
            matches!(sample_model(&b,request(),&context,"uncertain",true, |_|async{Ok(())}).await,
        Err(Error::GovernancePaused(reason)) if reason["kind"]=="budget_uncertain")
        );
        assert_eq!(a.accepted.load(Ordering::SeqCst), 1);
        assert_eq!(b.accepted.load(Ordering::SeqCst), 0);
        let target = journal.model_targets().await.unwrap().remove(0);
        let physical = journal
            .physical_journal(target.ticket.clone())
            .unwrap()
            .receipts()
            .await
            .unwrap();
        assert_eq!(physical.len(), 1);
        assert!(physical[0].observation.is_none());
        assert_eq!(physical[0].request.route, "a".repeat(64));
        assert_eq!(
            sample_model(&b, request(), &context, "fresh", true, |_| async { Ok(()) })
                .await
                .unwrap()
                .output,
            "new logical work"
        );
        assert_eq!(b.accepted.load(Ordering::SeqCst), 1);
        let summary = store.inspect(&scope).await.unwrap().unwrap();
        assert_eq!(summary.used.model_calls, 1);
        assert_eq!(summary.reserved.model_calls, 1);
        assert_eq!(summary.active_operations, u32::from(!defer));
        assert_eq!(
            journal
                .physical_journal(target.ticket.clone())
                .unwrap()
                .deferred_proof()
                .await
                .unwrap()
                .is_some(),
            defer
        );
        if defer {
            let rejected = journal
                .accept_model_evidence(
                    ModelReconciliation {
                        ticket: target.ticket.clone(),
                        result: ModelReconciliationResult::Completed {
                            response: response("must not become authoritative"),
                        },
                    },
                    true,
                )
                .await;
            assert!(rejected.is_err());
        }
    }
}

#[tokio::test]
async fn generation_only_successor_survives_lost_ack_and_keeps_original_accounting() {
    use crate::model::{
        ModelDispatch, ModelRequestBound, PhysicalDispatch,
        physical::{
            GenerationEffectAuthority, GenerationEffectAuthorityBinding, PhysicalObservation,
        },
    };
    struct Authority;
    impl GenerationEffectAuthority for Authority {
        fn certify_generation_only(&self, route: &str, body: &[u8]) -> Option<String> {
            (route == "a".repeat(64) && body == b"generation").then(|| "d".repeat(64))
        }
    }
    struct Gateway {
        calls: AtomicUsize,
        original: std::sync::Mutex<Option<PhysicalDispatch>>,
    }
    #[async_trait::async_trait]
    impl Model for Gateway {
        fn tracks_dispatch(&self) -> bool {
            true
        }
        fn supports_deferred_accounting(&self) -> bool {
            true
        }
        async fn request_bound(
            &self,
            _: &ModelRequest,
            _: &RunContext,
        ) -> Result<ModelRequestBound, Error> {
            Ok(ModelRequestBound {
                max_calls: 1,
                max_input_tokens: Some(10),
                max_output_tokens: Some(5),
            })
        }
        async fn stream(
            &self,
            request: ModelRequest,
            context: &RunContext,
        ) -> Result<crate::ModelStream, Error> {
            Ok(interrupted_candidate_fixture(
                self.complete(request, context).await,
            ))
        }
        async fn complete(
            &self,
            _: ModelRequest,
            context: &RunContext,
        ) -> Result<ModelResponse, Error> {
            let ordinal = self.calls.fetch_add(1, Ordering::SeqCst);
            let dispatch = context.capabilities.get::<ModelDispatch>().unwrap();
            let physical = dispatch
                .before_physical_send_with_body("a".repeat(64), b"generation")
                .await?;
            if ordinal == 0 {
                *self.original.lock().unwrap() = Some(physical);
                return Err(Error::ModelFailure(ModelFailure {
                    category: "transport".into(),
                    message: "lost response".into(),
                    status: Some(500),
                    retryable: true,
                    retry_after_ms: Some(0),
                    code: Some("transport".into()),
                    details: Value::Null,
                }));
            }
            physical
                .observe(PhysicalObservation::Usage {
                    input_tokens: 3,
                    output_tokens: 2,
                })
                .await?;
            let mut result = response("winner");
            result.input_tokens = 3;
            result.output_tokens = 2;
            Ok(result)
        }
    }
    for max_calls in [1, 2] {
        let store = Arc::new(InMemoryBudgetStore::default());
        let profile = Arc::new(
            GovernanceProfile::new(
                Arc::new(
                    InstalledBudget::install(
                        store.clone(),
                        BudgetLimits::default(),
                        "successor",
                        2,
                    )
                    .unwrap(),
                ),
                BudgetLimits {
                    max_model_calls: Some(max_calls),
                    max_concurrent_operations: Some(1),
                    ..Default::default()
                },
                ModelRetryPolicy {
                    max_attempts: 2,
                    base_delay_ms: 0,
                    max_delay_ms: 100,
                },
            )
            .unwrap(),
        );
        let mut context = RunContext::new("thread", "run");
        let _guard = runtime::prepare(std::slice::from_ref(&profile), &mut context, false)
            .await
            .unwrap();
        let scope = BudgetScope {
            root_run_id: "run".into(),
            identity: profile.identity().into(),
        };
        let checkpoints = Arc::new(InMemoryCheckpointer::default());
        let journal = ModelRecovery::new(checkpoints.clone(), "composition", &context);
        context.capabilities.insert(journal.clone());
        context
            .capabilities
            .insert(GenerationEffectAuthorityBinding(Arc::new(Authority)));
        let model = Gateway {
            calls: AtomicUsize::new(0),
            original: Default::default(),
        };
        // Fault injection exactly after durable retirement and native ledger deferral,
        // before the successor is allowed to acquire a new physical request.
        let mut first_events = Vec::new();
        assert!(matches!(
            sample_model(&model, request(), &context, "operation", true, |event| {
                let fail =
                    matches!(&event, ModelDelta::Status { name, .. } if name == "governance_retry");
                first_events.push(event);
                async move {
                    if fail {
                        Err(Error::Checkpoint("lost retry notification".into()))
                    } else {
                        Ok(())
                    }
                }
            })
            .await,
            Err(Error::Checkpoint(_))
        ));
        assert_attempt_trace(
            &first_events,
            &recovery::fingerprint(&request()).unwrap(),
            &[(0, "started"), (0, "stream_interrupted")],
        );
        assert!(first_events.iter().any(|event| matches!(event, ModelDelta::Status { name, data }
        if name == "adapter_status" && data["name"] == ATTEMPT_STATUS && data["data"]["attempt"] == 999)));
        assert!(first_events.iter().any(
            |event| matches!(event, ModelDelta::ToolCall { id: Some(id), .. } if id == "partial")
        ));
        let pending = journal.model_targets().await.unwrap().remove(0);
        let original = pending.physical_receipts[0].request.clone();
        let ledger = store.inspect(&scope).await.unwrap().unwrap();
        assert_eq!(
            (
                ledger.active_operations,
                ledger.used.model_calls,
                ledger.reserved.model_calls
            ),
            (0, 0, 1)
        );
        // Reconstruct the recovery authority from the persisted journal.
        context
            .capabilities
            .insert(ModelRecovery::new(checkpoints, "composition", &context));
        let mut winner_events = Vec::new();
        let next = sample_model(&model, request(), &context, "operation", true, |event| {
            winner_events.push(event);
            async { Ok(()) }
        })
        .await;
        if max_calls == 1 {
            assert!(
                matches!(next,Err(Error::GovernancePaused(reason)) if reason["kind"]=="budget_reservation_unresolved")
            );
            assert_eq!(model.calls.load(Ordering::SeqCst), 1);
            let ledger = store.inspect(&scope).await.unwrap().unwrap();
            assert_eq!(
                (
                    ledger.active_operations,
                    ledger.used.model_calls,
                    ledger.reserved.model_calls
                ),
                (0, 0, 1)
            );
            continue;
        }
        assert_eq!(next.unwrap().output, "winner");
        assert_attempt_trace(
            &winner_events,
            &recovery::fingerprint(&request()).unwrap(),
            &[(1, "started"), (1, "stream_completed"), (1, "selected")],
        );
        assert!(
            !winner_events
                .iter()
                .any(|event| matches!(event, ModelDelta::ToolCall { .. }))
        );

        assert_eq!(model.calls.load(Ordering::SeqCst), 2);
        let ledger = store.inspect(&scope).await.unwrap().unwrap();
        assert_eq!(
            (
                ledger.active_operations,
                ledger.used.model_calls,
                ledger.reserved.model_calls
            ),
            (0, 1, 1)
        );
        assert_eq!(journal.model_targets().await.unwrap().len(), 1);
        let fingerprint = recovery::fingerprint(&request()).unwrap();
        let successor = journal
            .evidence_ticket(&context, "operation", &fingerprint, 0, 1)
            .unwrap();
        let new = journal
            .physical_journal(successor)
            .unwrap()
            .receipts()
            .await
            .unwrap();
        assert_ne!(new[0].request.id, original.id);
        let retired = model.original.lock().unwrap().take().unwrap();
        retired
            .observe(PhysicalObservation::Usage {
                input_tokens: 4,
                output_tokens: 1,
            })
            .await
            .unwrap();
        let settled = super::super::retired::settle_retired_for_recovery(
            &journal,
            &pending.ticket,
            Some(store.as_ref()),
            None,
        )
        .await
        .unwrap();
        assert!(settled.settled && !settled.already_settled);
        assert_eq!(
            (
                settled.known_input_tokens,
                settled.known_output_tokens,
                settled.unknown_requests
            ),
            (4, 1, 0)
        );
        let again = super::super::retired::settle_retired_for_recovery(
            &journal,
            &pending.ticket,
            Some(store.as_ref()),
            None,
        )
        .await
        .unwrap();
        assert!(again.settled && again.already_settled);
        let mut replay_events = Vec::new();
        assert_eq!(
            sample_model(&model, request(), &context, "operation", true, |event| {
                replay_events.push(event);
                async { Ok(()) }
            })
            .await
            .unwrap()
            .output,
            "winner"
        );
        assert_attempt_trace(
            &replay_events,
            &recovery::fingerprint(&request()).unwrap(),
            &[(1, "selected")],
        );
        assert_eq!(model.calls.load(Ordering::SeqCst), 2);
        let ledger = store.inspect(&scope).await.unwrap().unwrap();
        assert_eq!(
            (
                ledger.active_operations,
                ledger.used.model_calls,
                ledger.reserved.model_calls
            ),
            (0, 2, 0)
        );
        assert_eq!(
            (ledger.used.input_tokens, ledger.used.output_tokens),
            (7, 3)
        );
        assert!(journal.model_targets().await.unwrap().is_empty());
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn orphaned_physical_claim_recovers_only_under_new_same_scope_fence() {
    use crate::durable::{Lease, SqliteStore};
    use crate::lease::LeaseAuthority;
    use crate::model::{
        ModelDispatch, ModelRequestBound,
        physical::{
            GenerationEffectAuthority, GenerationEffectAuthorityBinding, PhysicalObservation,
        },
    };
    struct Authority;
    impl GenerationEffectAuthority for Authority {
        fn certify_generation_only(&self, route: &str, body: &[u8]) -> Option<String> {
            (route == "b".repeat(64) && body == b"pure").then(|| "c".repeat(64))
        }
    }
    struct Gateway {
        calls: AtomicUsize,
        started: tokio::sync::Notify,
        pure: bool,
    }
    #[async_trait::async_trait]
    impl Model for Gateway {
        fn tracks_dispatch(&self) -> bool {
            true
        }
        fn supports_deferred_accounting(&self) -> bool {
            true
        }
        async fn request_bound(
            &self,
            _: &ModelRequest,
            _: &RunContext,
        ) -> Result<ModelRequestBound, Error> {
            Ok(ModelRequestBound {
                max_calls: 1,
                max_input_tokens: Some(10),
                max_output_tokens: Some(5),
            })
        }
        async fn complete(
            &self,
            _: ModelRequest,
            ctx: &RunContext,
        ) -> Result<ModelResponse, Error> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let dispatch = ctx.capabilities.get::<ModelDispatch>().unwrap();
            let physical = if self.pure {
                dispatch
                    .before_physical_send_with_body("b".repeat(64), b"pure")
                    .await?
            } else {
                dispatch
                    .before_physical_send("b".repeat(64), "d".repeat(64))
                    .await?
            };
            if n == 0 {
                self.started.notify_one();
                return std::future::pending().await;
            }
            physical
                .observe(PhysicalObservation::Usage {
                    input_tokens: 3,
                    output_tokens: 2,
                })
                .await?;
            Ok(response("successor"))
        }
    }
    fn ctx(store: &SqliteStore, lease: &Lease, spec: &BudgetSpec) -> (RunContext, ModelRecovery) {
        let guarded = Arc::new(store.fenced_state(lease).unwrap());
        let mut ctx = RunContext::new("thread", "run");
        ctx.capabilities.insert(BudgetControl {
            entries: vec![runtime::BudgetEntry {
                store: guarded.clone(),
                spec: spec.clone(),
            }],
            retry: ModelRetryPolicy {
                max_attempts: 2,
                base_delay_ms: 0,
                max_delay_ms: 100,
            },
            ..Default::default()
        });
        let journal = ModelRecovery::new(guarded, "composition", &ctx);
        ctx.capabilities.insert(journal.clone());
        ctx.capabilities
            .insert(GenerationEffectAuthorityBinding(Arc::new(Authority)));
        (ctx, journal)
    }
    for pure in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("runtime.db");
        let store = SqliteStore::open(&db).unwrap();
        let lease = store
            .acquire_lease(
                "scope".into(),
                "worker-a".into(),
                std::time::Duration::from_secs(60),
            )
            .await
            .unwrap();
        let spec = BudgetSpec {
            scope: BudgetScope {
                root_run_id: "run".into(),
                identity: "floor".into(),
            },
            limits: BudgetLimits {
                max_model_calls: Some(2),
                max_concurrent_operations: Some(1),
                ..Default::default()
            },
        };
        let (old, journal) = ctx(&store, &lease, &spec);
        let model = Gateway {
            calls: AtomicUsize::new(0),
            started: tokio::sync::Notify::new(),
            pure,
        };
        {
            let work = sample_model(&model, request(), &old, "orphan", true, |_| async {
                Ok(())
            });
            tokio::pin!(work);
            tokio::select! { result=&mut work=>panic!("{result:?}"), _=model.started.notified()=>{} }
        }
        let original = journal.model_targets().await.unwrap().remove(0);
        let physical = journal.physical_journal(original.ticket.clone()).unwrap();
        assert!(physical.orphaned_admission().await.unwrap().is_none());
        assert!(matches!(
            sample_model(&model, request(), &old, "orphan", true, |_| async {
                Ok(())
            })
            .await,
            Err(Error::GovernancePaused(_))
        ));
        assert_eq!(model.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            store
                .inspect(&spec.scope)
                .await
                .unwrap()
                .unwrap()
                .active_operations,
            1
        );
        store.release_lease(&lease).await.unwrap();
        drop(old);
        let reopened = SqliteStore::open(&db).unwrap();
        let foreign = reopened
            .acquire_lease(
                "foreign".into(),
                "foreign-worker".into(),
                std::time::Duration::from_secs(60),
            )
            .await
            .unwrap();
        let (_, wrong) = ctx(&reopened, &foreign, &spec);
        assert!(
            wrong
                .physical_journal(original.ticket.clone())
                .unwrap()
                .orphaned_admission()
                .await
                .unwrap()
                .is_none()
        );
        reopened.release_lease(&foreign).await.unwrap();
        let fresh = reopened
            .acquire_lease(
                "scope".into(),
                "worker-b".into(),
                std::time::Duration::from_secs(60),
            )
            .await
            .unwrap();
        let (new, recovery) = ctx(&reopened, &fresh, &spec);
        assert!(
            physical
                .claim(2, "b".repeat(64), "d".repeat(64))
                .await
                .is_err()
        );
        let orphan = recovery.physical_journal(original.ticket.clone()).unwrap();
        assert!(orphan.orphaned_admission().await.unwrap().is_some());
        let outcome = sample_model(&model, request(), &new, "orphan", true, |_| async {
            Ok(())
        })
        .await;
        if pure {
            assert_eq!(outcome.unwrap().output, "successor");
            assert_eq!(model.calls.load(Ordering::SeqCst), 2);
        } else {
            assert!(
                matches!(outcome,Err(Error::GovernancePaused(reason)) if reason["accounting_deferred"]==json!(true))
            );
            assert_eq!(model.calls.load(Ordering::SeqCst), 1);
        }
        let ledger = reopened.inspect(&spec.scope).await.unwrap().unwrap();
        assert_eq!(ledger.active_operations, 0);
        assert_eq!(ledger.used.model_calls, u64::from(pure));
        assert_eq!(ledger.reserved.model_calls, 1);
        assert!(orphan.deferred_proof().await.unwrap().is_some());
        assert!(
            orphan
                .claim(2, "b".repeat(64), "d".repeat(64))
                .await
                .is_err()
        );
        reopened.release_lease(&fresh).await.unwrap();
    }
}

#[tokio::test]
async fn sealed_semantic_outcome_keeps_unknown_billing_until_original_authority_settles() {
    use crate::model::{
        ModelDispatch, ModelRequestBound,
        physical::{
            AuthoritativeOutcome, AuthoritativeReceipt, PhysicalObservation, PhysicalRequest,
            ReceiptAuthority, ReceiptAuthorityBinding,
        },
    };
    use std::sync::atomic::AtomicBool;
    struct Authority(AtomicBool);
    #[async_trait::async_trait]
    impl ReceiptAuthority for Authority {
        fn identity_for_route(&self, route: &str) -> Option<String> {
            (route == "a".repeat(64)).then(|| "b".repeat(64))
        }
        async fn lookup(
            &self,
            request: &PhysicalRequest,
        ) -> Result<Option<AuthoritativeReceipt>, Error> {
            Ok(self.0.load(Ordering::SeqCst).then(|| AuthoritativeReceipt {
                request: request.clone(),
                authority: "b".repeat(64),
                receipt_id: "c".repeat(64),
                outcome: AuthoritativeOutcome::Usage {
                    input_tokens: 4,
                    output_tokens: 2,
                },
            }))
        }
    }
    struct Unknown {
        mode: u8,
        calls: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl Model for Unknown {
        fn tracks_dispatch(&self) -> bool {
            true
        }
        fn supports_deferred_accounting(&self) -> bool {
            true
        }
        async fn request_bound(
            &self,
            _: &ModelRequest,
            _: &RunContext,
        ) -> Result<ModelRequestBound, Error> {
            Ok(ModelRequestBound {
                max_calls: 1,
                max_input_tokens: Some(10),
                max_output_tokens: Some(5),
            })
        }
        async fn complete(
            &self,
            _: ModelRequest,
            ctx: &RunContext,
        ) -> Result<ModelResponse, Error> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let call = ctx
                .capabilities
                .get::<ModelDispatch>()
                .unwrap()
                .before_physical_send("a".repeat(64), "d".repeat(64))
                .await?;
            match self.mode {
                0 => {
                    call.observe(PhysicalObservation::CompletedWithoutUsage)
                        .await?;
                    Ok(response("confirmed semantic answer"))
                }
                1 => {
                    call.observe(PhysicalObservation::HttpStatus { status: 401 })
                        .await?;
                    Err(Error::ModelFailure(ModelFailure {
                        category: "auth".into(),
                        message: "provider rejected request".into(),
                        status: Some(401),
                        retryable: false,
                        retry_after_ms: None,
                        code: None,
                        details: Value::Null,
                    }))
                }
                _ => {
                    ctx.cancel.cancel();
                    std::future::pending().await
                }
            }
        }
    }
    fn check(mode: u8, result: Result<ModelResponse, Error>) {
        match mode {
            0 => {
                let result = result.unwrap();
                assert_eq!(result.output, "confirmed semantic answer");
                assert_eq!((result.input_tokens, result.output_tokens), (0, 0));
                assert_eq!(
                    result.info.provider["_nofy_physical_usage"]["unknown_requests"],
                    json!(1)
                );
            }
            1 => assert!(
                matches!(result,Err(Error::ModelFailure(failure)) if failure.status==Some(401))
            ),
            _ => assert!(matches!(result, Err(Error::Cancelled))),
        }
    }
    for mode in [0, 1, 2] {
        let (mut ctx, journal, store, scope, _, _guard) = setup().await;
        let authority = Arc::new(Authority(AtomicBool::new(false)));
        ctx.capabilities
            .insert(ReceiptAuthorityBinding(authority.clone()));
        let model = Unknown {
            mode,
            calls: AtomicUsize::new(0),
        };
        check(
            mode,
            sample_model(&model, request(), &ctx, "sealed", true, |_| async {
                Ok(())
            })
            .await,
        );
        ctx.cancel = tokio_util::sync::CancellationToken::new();
        let original = journal.model_targets().await.unwrap().remove(0);
        let ledger = store.inspect(&scope).await.unwrap().unwrap();
        assert_eq!(ledger.used.model_calls, 0);
        assert_eq!(
            (ledger.active_operations, ledger.reserved.model_calls),
            (0, 1)
        );
        assert_eq!(ledger.used.input_tokens, 0);
        check(
            mode,
            sample_model(&model, request(), &ctx, "sealed", true, |_| async {
                Ok(())
            })
            .await,
        );
        assert_eq!(model.calls.load(Ordering::SeqCst), 1);
        assert!(journal.failure_ticket().await.unwrap().is_none());
        authority.0.store(true, Ordering::SeqCst);
        let settled = super::super::retired::settle_retired_for_recovery(
            &journal,
            &original.ticket,
            Some(store.as_ref()),
            Some(authority.as_ref()),
        )
        .await
        .unwrap();
        assert!(settled.settled);
        assert_eq!(
            (settled.known_input_tokens, settled.known_output_tokens),
            (4, 2)
        );
        check(
            mode,
            sample_model(&model, request(), &ctx, "sealed", true, |_| async {
                Ok(())
            })
            .await,
        );
        assert_eq!(model.calls.load(Ordering::SeqCst), 1);
        let ledger = store.inspect(&scope).await.unwrap().unwrap();
        assert_eq!(
            (
                ledger.used.model_calls,
                ledger.used.input_tokens,
                ledger.used.output_tokens
            ),
            (1, 4, 2)
        );
        assert_eq!(ledger.reserved, BudgetCost::default());
        assert!(journal.model_targets().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn recovery_window_allows_more_than_five_safe_attempts_without_bypassing_hard_budget() {
    use crate::model::{
        ModelDispatch, ModelRequestBound,
        physical::{
            GenerationEffectAuthority, GenerationEffectAuthorityBinding, PhysicalObservation,
        },
    };
    struct Authority;
    impl GenerationEffectAuthority for Authority {
        fn certify_generation_only(&self, route: &str, body: &[u8]) -> Option<String> {
            (route == "a".repeat(64) && body == b"pure").then(|| "b".repeat(64))
        }
    }
    struct Gateway(AtomicUsize, u64);
    #[async_trait::async_trait]
    impl Model for Gateway {
        fn tracks_dispatch(&self) -> bool {
            true
        }
        fn supports_deferred_accounting(&self) -> bool {
            true
        }
        async fn request_bound(
            &self,
            _: &ModelRequest,
            _: &RunContext,
        ) -> Result<ModelRequestBound, Error> {
            Ok(ModelRequestBound {
                max_calls: 1,
                max_input_tokens: Some(10),
                max_output_tokens: Some(5),
            })
        }
        async fn complete(
            &self,
            _: ModelRequest,
            ctx: &RunContext,
        ) -> Result<ModelResponse, Error> {
            let n = self.0.fetch_add(1, Ordering::SeqCst);
            let dispatch = ctx
                .capabilities
                .get::<ModelDispatch>()
                .unwrap()
                .before_physical_send_with_body("a".repeat(64), b"pure")
                .await?;
            if n < 7 {
                return Err(Error::ModelFailure(ModelFailure {
                    category: "transport".into(),
                    message: "lost".into(),
                    status: Some(500),
                    retryable: true,
                    retry_after_ms: Some(self.1),
                    code: None,
                    details: Value::Null,
                }));
            }
            dispatch
                .observe(PhysicalObservation::Usage {
                    input_tokens: 3,
                    output_tokens: 2,
                })
                .await?;
            Ok(response("eighth attempt"))
        }
    }
    for (max_calls, delay, expected, wait_for_capacity) in [
        (8, 1, 8, false),
        (6, 1, 6, false),
        (8, 20_000, 1, false),
        (8, 1, 1, true),
    ] {
        let store = Arc::new(InMemoryBudgetStore::default());
        let window = ModelRecoveryWindow {
            max_elapsed_ms: if wait_for_capacity { 1_000 } else { 10_000 },
            base_delay_ms: 1,
            max_delay_ms: 10,
        };
        let profile = Arc::new(
            GovernanceProfile::new_windowed(
                Arc::new(
                    InstalledBudget::install_named_window(
                        store.clone(),
                        BudgetLimits::default(),
                        "test",
                        "window-v2",
                        window.clone(),
                    )
                    .unwrap(),
                ),
                BudgetLimits {
                    max_model_calls: Some(max_calls),
                    max_concurrent_operations: Some(1),
                    ..Default::default()
                },
                None,
            )
            .unwrap(),
        );
        let mut ctx = RunContext::new("thread", "run");
        let guard = runtime::prepare(std::slice::from_ref(&profile), &mut ctx, false)
            .await
            .unwrap();
        let checkpoint = Arc::new(InMemoryCheckpointer::default());
        let journal = ModelRecovery::new(checkpoint.clone(), "composition", &ctx);
        ctx.capabilities.insert(journal.clone());
        ctx.capabilities
            .insert(GenerationEffectAuthorityBinding(Arc::new(Authority)));
        let model = Gateway(AtomicUsize::new(0), delay);
        let result = sample_model(&model, request(), &ctx, "episode", true, |event| {
            let sibling = ctx.clone();
            async move {
                if wait_for_capacity && matches!(event, ModelDelta::Status { ref name, .. } if name == "governance_retry") {
                    let runtime::GroupAdmission::Ready(held) = runtime::reserve(
                        &sibling, "sibling", "sibling", BudgetCost { tool_calls: 1, ..Default::default() },
                        BudgetActivity::Operation, false, false,
                    ).await? else {
                        panic!("sibling should occupy the released capacity");
                    };
                    tokio::spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_millis(1300)).await;
                        runtime::settle(&held, BudgetReceipt {
                            used: BudgetCost { tool_calls: 1, ..Default::default() }, value: Value::Null,
                        }).await.unwrap();
                    });
                }
                Ok(())
            }
        }).await;
        if expected == 8 {
            assert_eq!(result.unwrap().output, "eighth attempt");
        } else if wait_for_capacity {
            assert!(
                matches!(result, Err(Error::ModelFailure(ref failure)) if failure.code.as_deref() == Some("recovery_window_elapsed")),
                "{result:?}"
            );
        } else {
            assert!(matches!(result, Err(Error::GovernancePaused(_))));
        }
        assert_eq!(model.0.load(Ordering::SeqCst), expected);
        let scope = BudgetScope {
            root_run_id: "run".into(),
            identity: profile.identity().into(),
        };
        let ledger = store.inspect(&scope).await.unwrap().unwrap();
        assert_eq!(ledger.active_operations, 0);
        assert_eq!(ledger.used.model_calls, u64::from(expected == 8));
        assert_eq!(
            ledger.reserved.model_calls,
            expected as u64 - u64::from(expected == 8)
        );
        let fingerprint = recovery::fingerprint(&request()).unwrap();
        let deadline = journal
            .window_deadline(&ctx, "episode", &fingerprint, 0, &window, now_ms(), false)
            .await
            .unwrap()
            .unwrap();
        let reopened = ModelRecovery::new(checkpoint, "composition", &ctx);
        assert_eq!(
            reopened
                .window_deadline(&ctx, "episode", &fingerprint, 0, &window, now_ms(), false)
                .await
                .unwrap(),
            Some(deadline)
        );
        assert!(
            reopened
                .window_deadline(
                    &ctx,
                    "episode",
                    &fingerprint,
                    0,
                    &window,
                    now_ms().saturating_sub(1000),
                    false
                )
                .await
                .is_err()
        );
        drop(guard);
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn generic_semantic_failure_projection_requires_exact_closed_durable_physical_receipts() {
    use crate::{
        context::ContextBinding,
        durable::SqliteStore,
        model::physical::PhysicalObservation,
        model::{CONFIRMED_FAILED_USAGE_KEY, ModelDispatch, ModelRequestBound},
        model_journal::ModelJournalBinding,
    };
    struct Semantic {
        calls: AtomicUsize,
        known: bool,
    }
    #[async_trait::async_trait]
    impl Model for Semantic {
        fn tracks_dispatch(&self) -> bool {
            true
        }
        fn supports_deferred_accounting(&self) -> bool {
            true
        }
        async fn request_bound(
            &self,
            _: &ModelRequest,
            _: &RunContext,
        ) -> Result<ModelRequestBound, Error> {
            Ok(ModelRequestBound {
                max_calls: 1,
                max_input_tokens: Some(100),
                max_output_tokens: Some(50),
            })
        }
        async fn complete(
            &self,
            _: ModelRequest,
            context: &RunContext,
        ) -> Result<ModelResponse, Error> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.known {
                let dispatch = context.capabilities.get::<ModelDispatch>().unwrap();
                let call = dispatch
                    .before_physical_send("a".repeat(64), "b".repeat(64))
                    .await?;
                call.observe(PhysicalObservation::Usage {
                    input_tokens: 17,
                    output_tokens: 9,
                })
                .await?;
            }
            Err(ModelFailure {
                category: "protocol".into(),
                message: "invalid schema output".into(),
                status: None,
                retryable: false,
                retry_after_ms: None,
                code: Some("structured_output_invalid".into()),
                details: json!({(CONFIRMED_FAILED_USAGE_KEY):{"version":1,"input_tokens":999999}}),
            }
            .into())
        }
    }
    for (metered, known) in [(true, true), (true, false), (false, true), (false, false)] {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(SqliteStore::open(&dir.path().join("proof.sqlite")).unwrap());
        let profile = Arc::new(
            GovernanceProfile::new(
                Arc::new(
                    InstalledBudget::install(
                        store.clone(),
                        BudgetLimits::default(),
                        "generic-proof",
                        1,
                    )
                    .unwrap(),
                ),
                BudgetLimits {
                    max_model_calls: Some(10),
                    ..Default::default()
                },
                ModelRetryPolicy::default(),
            )
            .unwrap(),
        );
        let mut ctx = RunContext::new("thread", "run");
        let _guard = if metered {
            Some(
                runtime::prepare(std::slice::from_ref(&profile), &mut ctx, false)
                    .await
                    .unwrap(),
            )
        } else {
            None
        };
        ModelJournalBinding.bind(&mut ctx).unwrap();
        ctx.capabilities
            .insert(ModelRecovery::new(store.clone(), "composition", &ctx));
        let model = Semantic {
            calls: AtomicUsize::new(0),
            known,
        };
        for _ in 0..2 {
            let result = sample_model(
                &model,
                request(),
                &ctx,
                "semantic-operation",
                true,
                |_| async { Ok(()) },
            )
            .await;
            let Err(Error::ModelFailure(failure)) = result else {
                panic!("expected model failure: {result:?}")
            };
            assert_eq!(failure.code.as_deref(), Some("structured_output_invalid"));
            if known {
                assert_eq!(
                    failure.details[CONFIRMED_FAILED_USAGE_KEY],
                    json!({"version":1,"operation_id":"semantic-operation","attempt":0,"generation":0,"input_tokens":17,"output_tokens":9,"physical_requests":1})
                );
            } else {
                assert!(failure.details.get(CONFIRMED_FAILED_USAGE_KEY).is_none());
            }
        }
        assert_eq!(model.calls.load(Ordering::SeqCst), 1);
        if metered {
            let scope = BudgetScope {
                root_run_id: "run".into(),
                identity: profile.identity().into(),
            };
            let ledger = store.inspect(&scope).await.unwrap().unwrap();
            assert_eq!(ledger.used.model_calls, u64::from(known));
            assert_eq!(ledger.used.input_tokens, if known { 17 } else { 0 });
            assert_eq!(ledger.used.output_tokens, if known { 9 } else { 0 });
            assert_eq!(ledger.reserved, BudgetCost::default());
        }
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn metered_optional_context_length_preserves_exact_budget_and_event_once_on_replay() {
    use crate::{
        context::ContextBinding, durable::SqliteStore, model::ModelDispatch,
        model::physical::PhysicalObservation, model_journal::ModelJournalBinding,
    };
    struct Length(AtomicUsize);
    #[async_trait::async_trait]
    impl Model for Length {
        fn tracks_dispatch(&self) -> bool {
            true
        }
        fn supports_deferred_accounting(&self) -> bool {
            true
        }
        fn supports_confirmed_length_discard(&self) -> bool {
            true
        }
        async fn request_bound(
            &self,
            _: &ModelRequest,
            _: &RunContext,
        ) -> Result<crate::model::ModelRequestBound, Error> {
            Ok(crate::model::ModelRequestBound {
                max_calls: 1,
                max_input_tokens: Some(100),
                max_output_tokens: Some(50),
            })
        }
        async fn complete(
            &self,
            _: ModelRequest,
            context: &RunContext,
        ) -> Result<ModelResponse, Error> {
            self.0.fetch_add(1, Ordering::SeqCst);
            let dispatch = context.capabilities.get::<ModelDispatch>().unwrap();
            let call = dispatch
                .before_physical_send("a".repeat(64), "b".repeat(64))
                .await?;
            call.observe(PhysicalObservation::Usage {
                input_tokens: 17,
                output_tokens: 9,
            })
            .await?;
            Err(Error::ModelFailure(ModelFailure {
                category: "protocol".into(),
                message: "length".into(),
                status: None,
                retryable: false,
                retry_after_ms: None,
                code: Some("completion_length".into()),
                details: Value::Null,
            }))
        }
    }
    #[derive(Default)]
    struct Sink(std::sync::Mutex<std::collections::BTreeMap<String, crate::events::RunEvent>>);
    #[async_trait::async_trait]
    impl crate::events::EventSink for Sink {
        async fn record(
            &self,
            _: crate::events::EventScope,
            _: crate::events::RunEvent,
        ) -> Result<(), Error> {
            panic!("discarded usage must use exact receipt identity")
        }
        async fn record_once(
            &self,
            _: crate::events::EventScope,
            event: crate::events::RunEvent,
            key: &str,
        ) -> Result<(), Error> {
            self.0.lock().unwrap().entry(key.into()).or_insert(event);
            Ok(())
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteStore::open(&dir.path().join("metered.sqlite")).unwrap());
    let profile = Arc::new(
        GovernanceProfile::new(
            Arc::new(
                InstalledBudget::install(
                    store.clone(),
                    BudgetLimits::default(),
                    "context-length",
                    1,
                )
                .unwrap(),
            ),
            BudgetLimits {
                max_model_calls: Some(10),
                ..Default::default()
            },
            ModelRetryPolicy::default(),
        )
        .unwrap(),
    );
    let scope = BudgetScope {
        root_run_id: "run".into(),
        identity: profile.identity().into(),
    };
    let mut ctx = RunContext::new("thread", "run");
    let _guard = runtime::prepare(std::slice::from_ref(&profile), &mut ctx, false)
        .await
        .unwrap();
    ModelJournalBinding.bind(&mut ctx).unwrap();
    ctx.capabilities
        .insert(ModelRecovery::new(store.clone(), "composition", &ctx));
    let sink = Arc::new(Sink::default());
    ctx.capabilities
        .insert(crate::events::EventSinkBinding(sink.clone()));
    let model = Length(AtomicUsize::new(0));
    let mut previous = None;
    for _ in 0..2 {
        let observer = Arc::new(ContextDiscardObservation::default());
        ctx.capabilities.insert_arc(observer.clone());
        let result =
            sample_context_model(&model, request(), &ctx, "ctx-compact", |_| async { Ok(()) })
                .await;
        assert!(matches!(result, Ok(ContextSampleOutcome::RetainOriginal)));
        let proof = observer.take().unwrap().unwrap();
        assert_eq!(
            proof.usage,
            ConfirmedFailureUsage {
                input_tokens: 17,
                output_tokens: 9,
                physical_requests: 1
            }
        );
        if let Some(prior) = previous.replace(proof.clone()) {
            assert_eq!(prior, proof);
        }
        let ledger = store.inspect(&scope).await.unwrap().unwrap();
        assert_eq!(
            (
                ledger.used.model_calls,
                ledger.used.input_tokens,
                ledger.used.output_tokens
            ),
            (1, 17, 9)
        );
        assert_eq!(ledger.reserved, BudgetCost::default());
        assert_eq!(ledger.active_operations, 0);
    }
    assert_eq!(model.0.load(Ordering::SeqCst), 1);
    let events = sink.0.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert!(matches!(
        events.values().next().unwrap(),
        crate::events::RunEvent::ModelUsage {
            input_tokens: 17,
            output_tokens: 9,
            ..
        }
    ));
}
