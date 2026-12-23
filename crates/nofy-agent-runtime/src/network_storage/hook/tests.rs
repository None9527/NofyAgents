use super::*;
use crate::{
    Checkpointer, RunContext, RunState,
    governance::{
        BudgetActivity, BudgetClaim, BudgetCost, BudgetDecision, BudgetLimits, BudgetReceipt,
        BudgetRequest, BudgetReservation, BudgetScope, BudgetSpec, BudgetStore,
    },
    history::ExecutionRecord,
    hooks::{
        EventCatalog,
        primitive::{HookReconciliation, HookRecoveryKind, HookResolution},
        runtime_owner,
    },
};
struct Fixture {
    core: NetworkRuntimeCore,
    state: NetworkFencedState,
    lease: Lease,
    intent: Intent,
    reservations: Vec<BudgetReservation>,
}
async fn fixture(url: &str, floors: usize, claimed: usize) -> Fixture {
    let core = NetworkRuntimeCore::connect(url).await.unwrap();
    let compiled = crate::network_storage::test_fixture::compiled_program();
    let base = format!("native-hook-{}", uuid::Uuid::new_v4());
    let root = format!("{base}-root");
    let thread = format!("{base}-thread");
    let lease = core
        .acquire_lease(
            compiled.checkpoint_key(&thread),
            "hook-worker".into(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    let record = ExecutionRecord {
        submission: None,
        run_id: root.clone(),
        thread_id: thread.clone(),
        snapshot: compiled.snapshot.clone(),
        composition: compiled.composition_identity().into(),
        status: "running".into(),
        outcome: None,
        error: None,
        model_failure: None,
    };
    core.begin_execution(&lease, record.clone(), false)
        .await
        .unwrap();
    let state = core.fenced_state(&lease).unwrap();
    let event = HookEvent {
        version: 1,
        id: serde_json::to_string(&(&thread, &root, runtime_owner(), "before_stop", "stop:1"))
            .unwrap(),
        name: "before_stop".into(),
        owner: runtime_owner(),
        scope: crate::events::EventScope::new(
            compiled.snapshot.name(),
            &RunContext::new(&thread, &root),
        ),
        payload: json!({}),
    };
    state
        .save(
            lease.key(),
            None,
            Checkpoint {
                version: 1,
                revision: 1,
                composition: record.composition.clone(),
                state: RunState {
                    execution_run_id: Some(root.clone()),
                    ..Default::default()
                },
            },
        )
        .await
        .unwrap();
    let source = state
        .resolve_hook_source(
            root.clone(),
            record.composition.clone(),
            event.clone(),
            None,
        )
        .await
        .unwrap();
    let mut reservations = vec![];
    for idx in 0..floors {
        let spec = BudgetSpec {
            scope: BudgetScope {
                root_run_id: root.clone(),
                identity: format!("floor-{idx}"),
            },
            limits: BudgetLimits {
                max_tool_calls: Some(1),
                ..Default::default()
            },
        };
        let req = BudgetRequest {
            operation_id: "hook-call".into(),
            fingerprint: "a".repeat(64),
            reserve: BudgetCost {
                tool_calls: 1,
                ..Default::default()
            },
            depth: 0,
            activity: BudgetActivity::Operation,
            unbounded_tokens: false,
        };
        let BudgetDecision::Granted(reservation) = state.reserve(&spec, &req).await.unwrap() else {
            panic!("original reservation")
        };
        if idx < claimed {
            assert!(matches!(
                state.claim(&reservation).await.unwrap(),
                BudgetClaim::Dispatch
            ));
        }
        reservations.push(reservation);
    }
    let journal_key = format!("test-native-hook-fault:{base}");
    let intent = Intent {
        id: effect_id(&event.id, "subscription", &journal_key),
        root,
        root_composition: record.composition,
        event_id: event.id.clone(),
        event_digest: content_digest(&event).unwrap(),
        bus: "bus".into(),
        hook: "subscription".into(),
        journal_key,
        declaration: EventCatalog::runtime().get("before_stop").unwrap().clone(),
        source,
        tool: "effect".into(),
        operation: "hook-call".into(),
        fingerprint: "a".repeat(64),
        scopes: reservations.iter().map(|r| r.scope().clone()).collect(),
        authority: "native-hook-test-authority".into(),
    };
    let saved = Saved {
        event,
        hook: intent.hook.clone(),
        decision: None,
        error: None,
        resolved: false,
        controller: None,
        resume: Some(intent.authority.clone()),
    };
    state
        .save(
            &intent.journal_key,
            None,
            Checkpoint {
                version: 1,
                revision: 1,
                composition: intent.bus.clone(),
                state: RunState {
                    data: serde_json::to_value(saved).unwrap(),
                    ..Default::default()
                },
            },
        )
        .await
        .unwrap();
    state.begin_hook_effect(intent.clone()).await.unwrap();
    Fixture {
        core,
        state,
        lease,
        intent,
        reservations,
    }
}
async fn snapshots(f: &Fixture) -> (Value, Value, Vec<governance::BudgetSummary>) {
    let effect = f
        .state
        .load(&frame::effect_key(&f.intent.id))
        .await
        .unwrap()
        .unwrap();
    let outer = f.state.load(&f.intent.journal_key).await.unwrap().unwrap();
    let mut floors = vec![];
    for r in &f.reservations {
        floors.push(f.core.inspect(r.scope()).await.unwrap().unwrap());
    }
    (
        serde_json::to_value(effect).unwrap(),
        serde_json::to_value(outer).unwrap(),
        floors,
    )
}
async fn fault(f: &Fixture, enable: bool) {
    // This named trigger lives only in the explicitly disposable fixture DB
    // and forces a post-ledger-write failure on this fixture's outer journal.
    match (f.core.dialect, enable) {
        (NetworkDialect::Postgres, true) => {
            sqlx::raw_sql("DROP TRIGGER IF EXISTS nofy_test_native_hook_fault ON nofy_runtime_checkpoints_v1; CREATE OR REPLACE FUNCTION nofy_test_native_hook_fault() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF OLD.original_key LIKE 'test-native-hook-fault:%' AND NEW.revision>1 THEN RAISE EXCEPTION 'injected native hook receipt failure'; END IF; RETURN NEW; END; $$; CREATE TRIGGER nofy_test_native_hook_fault BEFORE UPDATE ON nofy_runtime_checkpoints_v1 FOR EACH ROW EXECUTE FUNCTION nofy_test_native_hook_fault()").execute(&f.core.pool).await.unwrap();
        }
        (NetworkDialect::Postgres, false) => {
            sqlx::raw_sql("DROP TRIGGER IF EXISTS nofy_test_native_hook_fault ON nofy_runtime_checkpoints_v1; DROP FUNCTION IF EXISTS nofy_test_native_hook_fault()").execute(&f.core.pool).await.unwrap();
        }
        (NetworkDialect::MySql, true) => {
            sqlx::raw_sql("DROP TRIGGER IF EXISTS nofy_test_native_hook_fault")
                .execute(&f.core.pool)
                .await
                .unwrap();
            sqlx::raw_sql("CREATE TRIGGER nofy_test_native_hook_fault BEFORE UPDATE ON nofy_runtime_checkpoints_v1 FOR EACH ROW SET NEW.revision=IF(OLD.original_key LIKE 'test-native-hook-fault:%' AND NEW.revision>1,NULL,NEW.revision)").execute(&f.core.pool).await.unwrap();
        }
        (NetworkDialect::MySql, false) => {
            sqlx::raw_sql("DROP TRIGGER IF EXISTS nofy_test_native_hook_fault")
                .execute(&f.core.pool)
                .await
                .unwrap();
        }
    }
}
async fn hook_contract(url: &str) {
    let f = fixture(url, 2, 1).await;
    let peer = NetworkRuntimeCore::connect(url).await.unwrap();
    let other = peer.fenced_state(&f.lease).unwrap();
    assert!(matches!(
        other.replay_hook_effect(f.intent.clone()).await.unwrap(),
        HookEffectReplay::Pause(_)
    ));
    let page = peer
        .list_hook_recovery(&f.intent.root, None, 10)
        .await
        .unwrap();
    assert_eq!(page.targets.len(), 1);
    let target = page.targets.first().unwrap();
    assert_eq!(target.ticket.kind, HookRecoveryKind::Effect);
    peer.hook_recovery_target(&f.intent.root, &target.ticket)
        .await
        .unwrap();
    let resolve = HookReconciliation {
        ticket: target.ticket.clone(),
        resolution: HookResolution::Decision {
            decision: HookDecision::Pause {
                reason: json!({"wait":"operator"}),
            },
        },
    };
    let before = snapshots(&f).await;
    let foreign = peer
        .acquire_lease(
            format!("{}-foreign", f.intent.root),
            "foreign".into(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    assert!(
        peer.accept_hook_evidence(
            &foreign,
            &f.intent.root,
            &f.intent.root_composition,
            "resolve",
            resolve.clone()
        )
        .await
        .is_err()
    );
    let mut stale = resolve.clone();
    stale.ticket.hook_revision += 1;
    assert!(
        peer.accept_hook_evidence(
            &f.lease,
            &f.intent.root,
            &f.intent.root_composition,
            "resolve",
            stale
        )
        .await
        .is_err()
    );
    assert!(
        other
            .complete_hook_effect(f.intent.clone(), json!({"wrong":true}))
            .await
            .is_err()
    );
    assert_eq!(snapshots(&f).await, before);
    fault(&f, true).await;
    let failed = peer
        .accept_hook_evidence(
            &f.lease,
            &f.intent.root,
            &f.intent.root_composition,
            "resolve",
            resolve.clone(),
        )
        .await;
    fault(&f, false).await;
    assert!(
        failed.is_err(),
        "injected fault must roll back both native floors and checkpoint"
    );
    assert_eq!(snapshots(&f).await, before);
    let (x, y) = tokio::join!(
        f.core.accept_hook_evidence(
            &f.lease,
            &f.intent.root,
            &f.intent.root_composition,
            "resolve",
            resolve.clone()
        ),
        peer.accept_hook_evidence(
            &f.lease,
            &f.intent.root,
            &f.intent.root_composition,
            "resolve",
            resolve.clone()
        )
    );
    x.unwrap();
    y.unwrap();
    let completed = snapshots(&f).await;
    for summary in &completed.2 {
        assert_eq!(summary.used.tool_calls, 1);
        assert_eq!(summary.reserved, BudgetCost::default());
        assert_eq!(summary.active_operations, 0);
        assert_eq!(summary.operation_count, 1);
    }
    assert!(
        peer.hook_evidence_accepted(&f.intent.root, "resolve", &resolve)
            .await
            .unwrap()
    );
    assert_eq!(
        f.state
            .hook_reconciliation_id(f.intent.id.clone())
            .await
            .unwrap()
            .as_deref(),
        Some("resolve")
    );
    let mut altered = resolve.clone();
    altered.resolution = HookResolution::Error {
        message: "replacement".into(),
    };
    assert!(
        peer.accept_hook_evidence(
            &f.lease,
            &f.intent.root,
            &f.intent.root_composition,
            "resolve",
            altered
        )
        .await
        .is_err()
    );
    assert_eq!(snapshots(&f).await, completed);
    let page = peer
        .list_hook_recovery(&f.intent.root, None, 10)
        .await
        .unwrap();
    let gate = page.targets.first().unwrap();
    assert_eq!(gate.ticket.kind, HookRecoveryKind::Gate);
    let finish = HookReconciliation {
        ticket: gate.ticket.clone(),
        resolution: HookResolution::Decision {
            decision: HookDecision::Continue,
        },
    };
    peer.accept_hook_evidence(
        &f.lease,
        &f.intent.root,
        &f.intent.root_composition,
        "gate",
        finish,
    )
    .await
    .unwrap();
    assert!(
        peer.list_hook_recovery(&f.intent.root, None, 10)
            .await
            .unwrap()
            .targets
            .is_empty()
    );
    assert!(matches!(
        other.replay_hook_effect(f.intent.clone()).await.unwrap(),
        HookEffectReplay::Result(_)
    ));
    f.core.release_lease(&f.lease).await.unwrap();
    peer.release_lease(&foreign).await.unwrap();

    // Recorded partial settlement wins over operator replacement. Reconcile
    // the remaining already-dispatched floor without charging either twice.
    let f = fixture(url, 2, 2).await;
    let original = BudgetReceipt {
        used: BudgetCost {
            tool_calls: 1,
            ..Default::default()
        },
        value: frame::result_value(
            &f.intent,
            &HookResolution::Decision {
                decision: HookDecision::Continue,
            },
        )
        .unwrap(),
    };
    f.state
        .settle(f.reservations.first().unwrap(), original.clone())
        .await
        .unwrap();
    let p = f
        .core
        .list_hook_recovery(&f.intent.root, None, 10)
        .await
        .unwrap();
    let target = p.targets.first().unwrap();
    assert_eq!(target.ticket.kind, HookRecoveryKind::Recorded);
    let replace = HookReconciliation {
        ticket: target.ticket.clone(),
        resolution: HookResolution::Error {
            message: "wrong".into(),
        },
    };
    assert!(
        f.core
            .accept_hook_evidence(
                &f.lease,
                &f.intent.root,
                &f.intent.root_composition,
                "replace",
                replace
            )
            .await
            .is_err()
    );
    let resolve = HookReconciliation {
        ticket: target.ticket.clone(),
        resolution: HookResolution::Recorded,
    };
    f.core
        .accept_hook_evidence(
            &f.lease,
            &f.intent.root,
            &f.intent.root_composition,
            "recorded",
            resolve,
        )
        .await
        .unwrap();
    assert!(
        matches!(f.state.replay_hook_effect(f.intent.clone()).await.unwrap(),HookEffectReplay::Result(v) if v==original.value)
    );
    for r in &f.reservations {
        let summary = f.core.inspect(r.scope()).await.unwrap().unwrap();
        assert_eq!(summary.used.tool_calls, 1);
        assert_eq!(summary.reserved, BudgetCost::default());
    }
    f.core.release_lease(&f.lease).await.unwrap();

    // Reserved but never dispatched is not an uncertain effect. Unmetered
    // original frame, in contrast, is a recoverable uncertain effect.
    let f = fixture(url, 1, 0).await;
    assert!(
        f.core
            .list_hook_recovery(&f.intent.root, None, 10)
            .await
            .unwrap()
            .targets
            .is_empty()
    );
    assert!(matches!(
        f.state.replay_hook_effect(f.intent.clone()).await.unwrap(),
        HookEffectReplay::Empty
    ));
    f.core.release_lease(&f.lease).await.unwrap();
    let f = fixture(url, 0, 0).await;
    assert!(matches!(
        f.state.replay_hook_effect(f.intent.clone()).await.unwrap(),
        HookEffectReplay::Pause(_)
    ));
    let p = f
        .core
        .list_hook_recovery(&f.intent.root, None, 10)
        .await
        .unwrap();
    let resolve = HookReconciliation {
        ticket: p.targets.first().unwrap().ticket.clone(),
        resolution: HookResolution::Decision {
            decision: HookDecision::Continue,
        },
    };
    f.core
        .accept_hook_evidence(
            &f.lease,
            &f.intent.root,
            &f.intent.root_composition,
            "unmetered",
            resolve,
        )
        .await
        .unwrap();
    assert!(
        f.core
            .list_hook_recovery(&f.intent.root, None, 10)
            .await
            .unwrap()
            .targets
            .is_empty()
    );
    f.core.release_lease(&f.lease).await.unwrap();
}
#[tokio::test]
#[ignore = "requires disposable native PostgreSQL server"]
async fn postgres_hook_contract() {
    hook_contract(&std::env::var("NOFY_TEST_RUNTIME_POSTGRES_URL").unwrap()).await;
}
#[tokio::test]
#[ignore = "requires disposable native MySQL server"]
async fn mysql_hook_contract() {
    hook_contract(&std::env::var("NOFY_TEST_RUNTIME_MYSQL_URL").unwrap()).await;
}
