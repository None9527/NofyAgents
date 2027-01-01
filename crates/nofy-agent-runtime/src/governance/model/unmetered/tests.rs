use super::*;
use crate::{InMemoryCheckpointer, context::ContextBinding, model_journal::ModelJournalBinding};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
struct Waiting {
    calls: Arc<AtomicUsize>,
    started: Arc<tokio::sync::Notify>,
}
#[async_trait::async_trait]
impl Model for Waiting {
    async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.started.notify_one();
        std::future::pending().await
    }
}
fn setup() -> (RunContext, ModelRecovery, Waiting) {
    let mut ctx = RunContext::new("thread", "run");
    ModelJournalBinding.bind(&mut ctx).unwrap();
    let journal = ModelRecovery::new(
        Arc::new(InMemoryCheckpointer::default()),
        "composition",
        &ctx,
    );
    ctx.capabilities.insert(journal.clone());
    (
        ctx,
        journal,
        Waiting {
            calls: Arc::new(AtomicUsize::new(0)),
            started: Arc::new(tokio::sync::Notify::new()),
        },
    )
}
async fn invoke(model: &Waiting, ctx: &RunContext, id: &str) -> Result<ModelResponse, Error> {
    sample_model(
        model,
        ModelRequest {
            messages: vec![],
            tools: vec![],
            settings: Value::Null,
        },
        ctx,
        id,
        true,
        |_| async { Ok(()) },
    )
    .await
}
fn response(output: &str) -> ModelResponse {
    ModelResponse {
        output: output.into(),
        input_tokens: 3,
        output_tokens: 2,
        info: crate::CompletionInfo {
            provider: json!({"native":true}),
            ..Default::default()
        },
        ..Default::default()
    }
}
#[tokio::test]
async fn native_unmetered_deferral_preserves_unknown_until_original_receipt_arrives() {
    use crate::model::{ModelDispatch, physical::PhysicalObservation};
    struct Lost(AtomicUsize);
    #[async_trait::async_trait]
    impl Model for Lost {
        fn tracks_dispatch(&self) -> bool {
            true
        }
        fn supports_deferred_accounting(&self) -> bool {
            true
        }
        async fn complete(
            &self,
            _: ModelRequest,
            ctx: &RunContext,
        ) -> Result<ModelResponse, Error> {
            let dispatch = ctx.capabilities.get::<ModelDispatch>().unwrap();
            dispatch
                .before_physical_send("a".repeat(64), "b".repeat(64))
                .await?;
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(Error::ModelFailure(ModelFailure {
                category: "transport".into(),
                message: "lost".into(),
                status: None,
                retryable: true,
                retry_after_ms: None,
                code: Some("transport".into()),
                details: Value::Null,
            }))
        }
    }
    let (ctx, journal, _) = setup();
    let model = Lost(AtomicUsize::new(0));
    let req = ModelRequest {
        messages: vec![],
        tools: vec![],
        settings: Value::Null,
    };
    for _ in 0..2 {
        assert!(
            matches!(sample_model(&model,req.clone(),&ctx,"lost",true, |_|async{Ok(())}).await,
            Err(Error::GovernancePaused(reason)) if reason["accounting_deferred"]==json!(true))
        );
    }
    assert_eq!(model.0.load(Ordering::SeqCst), 1);
    let target = journal.model_targets().await.unwrap().remove(0);
    let physical = journal.physical_journal(target.ticket.clone()).unwrap();
    let receipts = physical.receipts().await.unwrap();
    assert!(receipts[0].observation.is_none());
    let initial = physical
        .deferred_proof()
        .await
        .unwrap()
        .unwrap()
        .evidence_digest()
        .to_owned();
    physical
        .observe(
            &receipts[0].request,
            PhysicalObservation::Usage {
                input_tokens: 3,
                output_tokens: 2,
            },
        )
        .await
        .unwrap();
    for _ in 0..2 {
        assert!(
            matches!(sample_model(&model,req.clone(),&ctx,"lost",true, |_|async{Ok(())}).await,
            Err(Error::ModelFailure(failure)) if failure.code.as_deref()==Some("lost_native_response") && !failure.retryable)
        );
    }
    assert_eq!(model.0.load(Ordering::SeqCst), 1);
    assert!(journal.model_targets().await.unwrap().is_empty());
    assert_eq!(
        physical
            .deferred_proof()
            .await
            .unwrap()
            .unwrap()
            .evidence_digest(),
        initial
    );
}
#[tokio::test]
async fn unknown_unmetered_intent_waits_for_exact_evidence_and_never_reissues_the_request() {
    let (ctx, journal, model) = setup();
    {
        let future = invoke(&model, &ctx, "operation");
        tokio::pin!(future);
        tokio::select! {r=&mut future=>panic!("{r:?}"),_=model.started.notified()=>{}}
    }
    assert!(matches!(
        invoke(&model, &ctx, "operation").await,
        Err(Error::GovernancePaused(_))
    ));
    let target = journal.model_targets().await.unwrap().remove(0);
    assert!(target.unmetered);
    assert_eq!(target.reserved, BudgetCost::default());
    assert!(!is_governed(&ctx));
    let receipt = ModelReconciliation {
        ticket: target.ticket,
        result: ModelReconciliationResult::Completed {
            response: response("recovered"),
        },
    };
    let mut bad = receipt.clone();
    bad.ticket.request.generation = 1;
    assert!(journal.accept_model_evidence(bad, true).await.is_err());
    journal
        .accept_model_evidence(receipt.clone(), true)
        .await
        .unwrap();
    for _ in 0..2 {
        let result = invoke(&model, &ctx, "operation").await.unwrap();
        assert_eq!(result.output, "recovered");
        assert_eq!((result.input_tokens, result.output_tokens), (3, 2));
        assert_eq!(result.info.provider, json!({"native":true}));
    }
    assert_eq!(model.calls.load(Ordering::SeqCst), 1);
    assert!(journal.model_targets().await.unwrap().is_empty());
    let mut changed = receipt;
    changed.result = ModelReconciliationResult::Completed {
        response: response("replacement"),
    };
    assert!(journal.accept_model_evidence(changed, true).await.is_err());
}
#[tokio::test]
async fn unmetered_native_result_wins_when_operator_evidence_arrived_after_a_lost_ack() {
    let (ctx, journal, model) = setup();
    {
        let future = invoke(&model, &ctx, "operation");
        tokio::pin!(future);
        tokio::select! {r=&mut future=>panic!("{r:?}"),_=model.started.notified()=>{}}
    }
    let target = journal.model_targets().await.unwrap().remove(0);
    journal
        .settle_unmetered(
            &target,
            CachedModel::Completed {
                response: response("native-result"),
            },
        )
        .await
        .unwrap();
    journal
        .accept_model_evidence(
            ModelReconciliation {
                ticket: target.ticket,
                result: ModelReconciliationResult::Completed {
                    response: response("operator-result"),
                },
            },
            true,
        )
        .await
        .unwrap();
    assert_eq!(
        invoke(&model, &ctx, "operation").await.unwrap().output,
        "native-result"
    );
    assert_eq!(model.calls.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn parallel_unmetered_scopes_preserve_each_armed_intent_and_result() {
    let (ctx, journal, model) = setup();
    let a = operation_context(&ctx, "a");
    let b = operation_context(&ctx, "b");
    {
        let joined = async { tokio::join!(invoke(&model, &a, "a"), invoke(&model, &b, "b")) };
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
    for target in targets {
        journal
            .accept_model_evidence(
                ModelReconciliation {
                    ticket: target.ticket,
                    result: ModelReconciliationResult::Completed {
                        response: response("scope-result"),
                    },
                },
                true,
            )
            .await
            .unwrap();
    }
    assert_eq!(
        invoke(&model, &a, "a").await.unwrap().output,
        "scope-result"
    );
    assert_eq!(
        invoke(&model, &b, "b").await.unwrap().output,
        "scope-result"
    );
    assert!(journal.model_targets().await.unwrap().is_empty());
    assert_eq!(model.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn generation_only_unmetered_successor_preserves_original_and_replays_winner() {
    use crate::model::{
        ModelDispatch, PhysicalDispatch,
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
    struct ModelFixture(AtomicUsize, std::sync::Mutex<Option<PhysicalDispatch>>);
    #[async_trait::async_trait]
    impl Model for ModelFixture {
        fn tracks_dispatch(&self) -> bool {
            true
        }
        fn supports_deferred_accounting(&self) -> bool {
            true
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
            let n = self.0.fetch_add(1, Ordering::SeqCst);
            let claim = context
                .capabilities
                .get::<ModelDispatch>()
                .unwrap()
                .before_physical_send_with_body("a".repeat(64), b"pure")
                .await?;
            if n == 0 {
                *self.1.lock().unwrap() = Some(claim);
                return Err(Error::ModelFailure(ModelFailure {
                    category: "transport".into(),
                    message: "lost".into(),
                    status: None,
                    retryable: true,
                    retry_after_ms: Some(0),
                    code: None,
                    details: Value::Null,
                }));
            }
            claim
                .observe(PhysicalObservation::Usage {
                    input_tokens: 3,
                    output_tokens: 2,
                })
                .await?;
            Ok(response("winner"))
        }
    }
    let (mut ctx, journal, _) = setup();
    ctx.capabilities
        .insert(GenerationEffectAuthorityBinding(Arc::new(Authority)));
    ctx.capabilities.insert(ModelRetryPolicy {
        max_attempts: 2,
        base_delay_ms: 0,
        max_delay_ms: 100,
    });
    let model = ModelFixture(AtomicUsize::new(0), Default::default());
    let req = ModelRequest {
        messages: vec![],
        tools: vec![],
        settings: Value::Null,
    };
    let mut first_events = Vec::new();
    assert!(matches!(
        sample_model(&model, req.clone(), &ctx, "operation", true, |event| {
            let fail =
                matches!(&event, ModelDelta::Status { name, .. } if name == "governance_retry");
            first_events.push(event);
            async move {
                if fail {
                    Err(Error::Checkpoint("lost retry ack".into()))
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
        &recovery::fingerprint(&req.clone()).unwrap(),
        &[(0, "started"), (0, "stream_interrupted")],
    );
    assert!(first_events.iter().any(|event| matches!(event, ModelDelta::Status { name, data }
        if name == "adapter_status" && data["name"] == ATTEMPT_STATUS && data["data"]["attempt"] == 999)));
    assert!(first_events.iter().any(
        |event| matches!(event, ModelDelta::ToolCall { id: Some(id), .. } if id == "partial")
    ));
    assert_eq!(model.0.load(Ordering::SeqCst), 1);
    let pending = journal.model_targets().await.unwrap();
    assert_eq!(pending.len(), 1);
    let first = pending[0].physical_receipts[0].request.id.clone();
    let mut winner_events = Vec::new();
    assert_eq!(
        sample_model(&model, req.clone(), &ctx, "operation", true, |event| {
            winner_events.push(event);
            async { Ok(()) }
        })
        .await
        .unwrap()
        .output,
        "winner"
    );
    assert_eq!(model.0.load(Ordering::SeqCst), 2);
    assert_attempt_trace(
        &winner_events,
        &recovery::fingerprint(&req.clone()).unwrap(),
        &[(1, "started"), (1, "stream_completed"), (1, "selected")],
    );
    assert!(
        !winner_events
            .iter()
            .any(|event| matches!(event, ModelDelta::ToolCall { .. }))
    );

    assert_eq!(journal.model_targets().await.unwrap().len(), 1);
    let ticket = journal
        .evidence_ticket(
            &ctx,
            "operation",
            &recovery::fingerprint(&req).unwrap(),
            0,
            1,
        )
        .unwrap();
    let new = journal
        .physical_journal(ticket)
        .unwrap()
        .receipts()
        .await
        .unwrap();
    assert_ne!(new[0].request.id, first);
    let old = model.1.lock().unwrap().take().unwrap();
    old.observe(PhysicalObservation::Usage {
        input_tokens: 4,
        output_tokens: 1,
    })
    .await
    .unwrap();
    let untouched = InMemoryBudgetStore::default();
    let settlement = super::super::retired::settle_retired_for_recovery(
        &journal,
        &pending[0].ticket,
        Some(&untouched),
        None,
    )
    .await
    .unwrap();
    assert!(settlement.settled && !settlement.already_settled);
    assert_eq!(
        (
            settlement.known_input_tokens,
            settlement.known_output_tokens
        ),
        (4, 1)
    );
    let mut replay_events = Vec::new();
    assert_eq!(
        sample_model(&model, req.clone(), &ctx, "operation", true, |event| {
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
        &recovery::fingerprint(&req.clone()).unwrap(),
        &[(1, "selected")],
    );
    assert_eq!(model.0.load(Ordering::SeqCst), 2);
    assert!(journal.model_targets().await.unwrap().is_empty());
}

#[tokio::test]
async fn unmetered_completed_semantic_is_replayable_before_actual_usage() {
    use crate::model::{
        ModelDispatch,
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
    struct Unknown(AtomicUsize);
    #[async_trait::async_trait]
    impl Model for Unknown {
        fn tracks_dispatch(&self) -> bool {
            true
        }
        fn supports_deferred_accounting(&self) -> bool {
            true
        }
        async fn complete(
            &self,
            _: ModelRequest,
            ctx: &RunContext,
        ) -> Result<ModelResponse, Error> {
            self.0.fetch_add(1, Ordering::SeqCst);
            let call = ctx
                .capabilities
                .get::<ModelDispatch>()
                .unwrap()
                .before_physical_send("a".repeat(64), "d".repeat(64))
                .await?;
            call.observe(PhysicalObservation::CompletedWithoutUsage)
                .await?;
            Ok(response("sealed semantic"))
        }
    }
    let (mut ctx, journal, _) = setup();
    let source = Arc::new(Authority(AtomicBool::new(false)));
    ctx.capabilities
        .insert(ReceiptAuthorityBinding(source.clone()));
    let model = Unknown(AtomicUsize::new(0));
    let req = ModelRequest {
        messages: vec![],
        tools: vec![],
        settings: Value::Null,
    };
    for _ in 0..2 {
        let answer = sample_model(
            &model,
            req.clone(),
            &ctx,
            "unmetered-seal",
            true,
            |_| async { Ok(()) },
        )
        .await
        .unwrap();
        assert_eq!(answer.output, "sealed semantic");
        assert_eq!(
            answer.info.provider["_nofy_physical_usage"]["unknown_requests"],
            json!(1)
        );
        assert_eq!((answer.input_tokens, answer.output_tokens), (0, 0));
    }
    assert_eq!(model.0.load(Ordering::SeqCst), 1);
    let pending = journal.model_targets().await.unwrap();
    assert_eq!(pending.len(), 1);
    source.0.store(true, Ordering::SeqCst);
    let settled = super::super::retired::settle_retired_for_recovery(
        &journal,
        &pending[0].ticket,
        None,
        Some(source.as_ref()),
    )
    .await
    .unwrap();
    assert!(settled.settled);
    assert_eq!(
        (settled.known_input_tokens, settled.known_output_tokens),
        (4, 2)
    );
    assert_eq!(
        sample_model(&model, req, &ctx, "unmetered-seal", true, |_| async {
            Ok(())
        })
        .await
        .unwrap()
        .output,
        "sealed semantic"
    );
    assert_eq!(model.0.load(Ordering::SeqCst), 1);
    assert!(journal.model_targets().await.unwrap().is_empty());
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn optional_context_length_needs_durable_local_usage_and_replays_without_dispatch() {
    use crate::model::{ModelDispatch, physical::PhysicalObservation};
    struct Length {
        calls: AtomicUsize,
        observe: bool,
        claim: bool,
        native: bool,
    }
    #[async_trait::async_trait]
    impl Model for Length {
        fn tracks_dispatch(&self) -> bool {
            true
        }
        fn supports_deferred_accounting(&self) -> bool {
            self.native
        }
        fn supports_confirmed_length_discard(&self) -> bool {
            self.native
        }
        async fn complete(
            &self,
            _: ModelRequest,
            ctx: &RunContext,
        ) -> Result<ModelResponse, Error> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.claim {
                let dispatch = ctx.capabilities.get::<ModelDispatch>().unwrap();
                let call = dispatch
                    .before_physical_send("a".repeat(64), "b".repeat(64))
                    .await?;
                if self.observe {
                    call.observe(PhysicalObservation::Usage {
                        input_tokens: 9,
                        output_tokens: 7,
                    })
                    .await?;
                }
            }
            Err(Error::ModelFailure(ModelFailure {
                category: "protocol".into(),
                message: "length".into(),
                status: None,
                retryable: false,
                retry_after_ms: None,
                code: Some("completion_length".into()),
                details: json!({"_model_runtime_failure_usage":{"input_tokens":999,"output_tokens":999,"physical_requests":999}}),
            }))
        }
    }
    for (mode, claim, observe, native, settings, expected) in [
        ("verified", true, true, true, json!({}), true),
        ("missing-use", true, false, true, json!({}), false),
        ("provider-claim-only", false, false, true, json!({}), false),
        ("non-native", true, true, false, json!({}), false),
        (
            "hosted",
            true,
            true,
            true,
            json!({"hosted_tools":true}),
            false,
        ),
        ("stored", true, true, true, json!({"store":true}), false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.sqlite");
        let model = Length {
            calls: AtomicUsize::new(0),
            observe,
            claim,
            native,
        };
        let request = ModelRequest {
            messages: vec![],
            tools: vec![],
            settings,
        };
        let mut previous = None;
        // Reopen durable storage between exact replay attempts, with a fresh
        // private observer as an interrupted context transaction would do.
        for _ in 0..if expected { 2 } else { 1 } {
            let mut ctx = RunContext::new("thread", mode);
            ModelJournalBinding.bind(&mut ctx).unwrap();
            let store = Arc::new(crate::durable::SqliteStore::open(&path).unwrap());
            ctx.capabilities
                .insert(ModelRecovery::new(store, "composition", &ctx));
            let observer = Arc::new(ContextDiscardObservation::default());
            ctx.capabilities.insert_arc(observer.clone());
            let result =
                sample_context_model(&model, request.clone(), &ctx, "compact", |_| async {
                    Ok(())
                })
                .await;
            let proof = observer.take().unwrap();
            if expected {
                assert!(matches!(result, Ok(ContextSampleOutcome::RetainOriginal)));
                let proof = proof.unwrap();
                assert_eq!(
                    proof.usage,
                    ConfirmedFailureUsage {
                        input_tokens: 9,
                        output_tokens: 7,
                        physical_requests: 1
                    }
                );
                if let Some(prior) = previous.replace(proof.clone()) {
                    assert_eq!(prior, proof);
                }
            } else {
                assert!(result.is_err(), "{mode} was not a verified local discard");
                assert!(proof.is_none(), "{mode} must not close a context discard");
            }
        }
        assert_eq!(
            model.calls.load(Ordering::SeqCst),
            1,
            "{mode}: never reissue a closed/native attempt"
        );
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn optional_context_does_not_turn_http_status_or_cancel_into_confirmed_discard() {
    use crate::model::{ModelDispatch, physical::PhysicalObservation};
    struct StatusFailure {
        calls: AtomicUsize,
        status: u16,
        cancel: bool,
    }
    #[async_trait::async_trait]
    impl Model for StatusFailure {
        fn tracks_dispatch(&self) -> bool {
            true
        }
        fn supports_deferred_accounting(&self) -> bool {
            true
        }
        fn supports_confirmed_length_discard(&self) -> bool {
            true
        }
        async fn complete(
            &self,
            _: ModelRequest,
            ctx: &RunContext,
        ) -> Result<ModelResponse, Error> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let dispatch = ctx.capabilities.get::<ModelDispatch>().unwrap();
            let claimed = dispatch
                .before_physical_send("a".repeat(64), "b".repeat(64))
                .await?;
            if self.cancel {
                // A claimed but unobserved cancellation is not NoEffect.
                ctx.cancel.cancel();
                return Err(Error::Cancelled);
            }
            claimed
                .observe(PhysicalObservation::HttpStatus {
                    status: self.status,
                })
                .await?;
            Err(Error::ModelFailure(ModelFailure {
                category: if self.status == 429 {
                    "rate_limit"
                } else {
                    "http"
                }
                .into(),
                message: "HTTP status is not independent usage or effect evidence".into(),
                status: Some(self.status),
                retryable: false,
                retry_after_ms: (self.status == 429).then_some(1000),
                code: Some(format!("http_{}", self.status)),
                details: Value::Null,
            }))
        }
    }
    for (status, cancel) in [(429, false), (503, false), (503, true)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context-status.sqlite");
        let model = StatusFailure {
            calls: AtomicUsize::new(0),
            status,
            cancel,
        };
        let mut ctx = RunContext::new("thread", "optional-context");
        ModelJournalBinding.bind(&mut ctx).unwrap();
        ctx.capabilities.insert(ModelRecovery::new(
            Arc::new(crate::durable::SqliteStore::open(&path).unwrap()),
            "composition",
            &ctx,
        ));
        let observer = Arc::new(ContextDiscardObservation::default());
        ctx.capabilities.insert_arc(observer.clone());
        let result = sample_context_model(
            &model,
            ModelRequest {
                messages: vec![],
                tools: vec![],
                settings: json!({}),
            },
            &ctx,
            "compact-status",
            |_| async { Ok(()) },
        )
        .await;
        assert!(
            result.is_err(),
            "{status} cancel={cancel}: no proof to waive failure"
        );
        if let Err(Error::ModelFailure(failure)) = &result {
            assert_eq!(failure.status, Some(status));
            assert!(!cancel);
        } else {
            assert!(
                matches!(result, Err(Error::GovernancePaused(_) | Error::Cancelled)),
                "{status}: unexpected compact failure category"
            );
        }
        assert!(observer.take().unwrap().is_none());
        assert_eq!(model.calls.load(Ordering::SeqCst), 1);
    }
}
