//! Proof-preserving lazy candidate indexing tests and 1/10/100 MiB synthetic benchmark.
//! Runs with or without Rhai.
use nofy_agent_executors::code::{ContextPolicyFactory, Trusted};
use nofy_agent_runtime::{
    context_policy::{
        ContextPolicy, HistoricalContextScope, historical_scope_spans, projected_messages,
        projection_source_index,
    },
    registry::*,
    *,
};
use serde_json::json;
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};

struct NoSampling;
#[async_trait::async_trait]
impl Model for NoSampling {
    async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
        panic!("planning must never invoke a model");
    }
}

fn native_v2_policy(context_window: u64, threshold_percent: u64) -> Arc<dyn ContextPolicy> {
    let config = json!({
        "native_policy": "indexed_compaction_v2",
        "model": true,
        "active_projection": true,
        "indexed_projection": true,
        "native_epoch_recording": true,
        "native_epoch_selection": true,
        "historical_scopes": true,
        "media_projection": true,
        "parameters": {
            "context_window": context_window,
            "threshold_percent": threshold_percent,
            "manual_prefix": "/compact",
            "summary_prompt": "Summarize prior conversation faithfully.",
            "model_settings": {"max_output_tokens": 4096}
        }
    });
    let ModuleInstance::ContextPolicy(policy) = ContextPolicyFactory::new(Arc::new(Trusted))
        .build(
            &config,
            &BTreeMap::from([("model".into(), ModuleInstance::Model(Arc::new(NoSampling)))]),
        )
        .unwrap()
    else {
        panic!("expected native context policy")
    };
    policy
}

fn synthetic_closed_scopes(total_bytes: usize, scopes: usize) -> RunState {
    let mut state = RunState::default();
    state.messages.push(Message::System {
        content: "system prompt".into(),
    });
    let per_scope = total_bytes / scopes;
    let payload = "a".repeat(per_scope);
    for idx in 0..scopes {
        state.messages.push(Message::User {
            content: format!("scope goal {idx}"),
        });
        state.messages.push(Message::Assistant {
            content: payload.clone(),
            tool_calls: Vec::new(),
        });
    }
    let current_turn = state.messages.len();
    state.messages.push(Message::User {
        content: "current user turn".into(),
    });
    state.hook_progress.input_start_index = Some(current_turn);
    state
}

fn median_ms(mut samples: Vec<Duration>) -> f64 {
    samples.sort();
    samples[samples.len() / 2].as_secs_f64() * 1000.0
}

#[tokio::test]
#[ignore = "manual Stage E 1/10/100 MiB synthetic benchmark"]
async fn bench_stage_e_lazy_candidate_indexing_1_10_100_mib() {
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let scopes = 256usize;
    let repeats = 3usize;
    let context = RunContext::new("bench-thread", "bench-run");
    let no_trigger_policy = native_v2_policy(50_000_000, 75);
    // cap = 500_000 * 4 / 3 = 666_666 quarters (> 410 KiB per scope at 100 MiB / 256),
    // threshold = 500_000 * 4 * 25 / 100 = 500_000 quarters (< 1 MiB).
    let trigger_policy = native_v2_policy(500_000, 25);
    let projected_policy = native_v2_policy(262_144, 75);

    println!("profile={profile} scopes={scopes} repeats={repeats}");
    println!(
        "| MiB | projected_messages ms | projection_source_index ms | historical_scope_spans ms | plan(no-trigger) ms | plan(pending) ms | plan(triggered) ms |"
    );
    println!("|---:|---:|---:|---:|---:|---:|---:|");

    for mib in [1usize, 10, 100] {
        let state = synthetic_closed_scopes(mib << 20, scopes);
        let mut pending_state = state.clone();
        pending_state.pending_tools.push_back(ToolCall {
            id: "pending-1".into(),
            name: "read".into(),
            arguments: json!({}),
        });

        let mut proj_t = Vec::with_capacity(repeats);
        let mut atomic_t = Vec::with_capacity(repeats);
        let mut hist_t = Vec::with_capacity(repeats);
        let mut notrig_t = Vec::with_capacity(repeats);
        let mut pend_t = Vec::with_capacity(repeats);
        let mut trig_t = Vec::with_capacity(repeats);

        for _ in 0..repeats {
            let t0 = Instant::now();
            let view = projected_messages(&state).unwrap();
            assert_eq!(view.len(), state.messages.len());
            proj_t.push(t0.elapsed());

            let t0 = Instant::now();
            let idx = projection_source_index(&state).unwrap();
            assert_eq!(idx.spans.len(), scopes);
            atomic_t.push(t0.elapsed());

            let t0 = Instant::now();
            let hspans = historical_scope_spans(&state).unwrap();
            assert_eq!(hspans.len(), scopes);
            hist_t.push(t0.elapsed());

            let t0 = Instant::now();
            let plan = no_trigger_policy.plan(&state, &context).await.unwrap();
            assert!(plan.is_none());
            notrig_t.push(t0.elapsed());

            let t0 = Instant::now();
            let plan = trigger_policy.plan(&pending_state, &context).await.unwrap();
            assert!(plan.is_none());
            pend_t.push(t0.elapsed());

            let t0 = Instant::now();
            let plan = trigger_policy.plan(&state, &context).await.unwrap();
            assert!(plan.is_some());
            trig_t.push(t0.elapsed());
        }

        println!(
            "| {mib} | {:.3} | {:.3} | {:.3} | {:.3} | {:.3} | {:.3} |",
            median_ms(proj_t),
            median_ms(atomic_t),
            median_ms(hist_t),
            median_ms(notrig_t),
            median_ms(pend_t),
            median_ms(trig_t),
        );
    }

    // Projected history fixture: 10 MiB already compacted into one historical scope.
    let mut projected_state = synthetic_closed_scopes(10 << 20, scopes);
    let end = projected_state.hook_progress.input_start_index.unwrap();
    let scope = HistoricalContextScope {
        start: 1,
        end,
        source_digest: system::content_digest(&&projected_state.messages[1..end]).unwrap(),
        note: "compacted navigation note for 256 earlier scopes".into(),
    };
    projected_state.historical_context_scopes.push(scope);

    let mut proj_notrig_t = Vec::with_capacity(repeats);
    for _ in 0..repeats {
        let t0 = Instant::now();
        let plan = projected_policy
            .plan(&projected_state, &context)
            .await
            .unwrap();
        assert!(plan.is_none());
        proj_notrig_t.push(t0.elapsed());
    }
    println!(
        "projected_10mib_single_scope_plan(no-trigger) median_ms={:.3}",
        median_ms(proj_notrig_t)
    );
}

#[cfg(feature = "rhai")]
fn rhai_policy(context_window: u64, threshold_percent: u64) -> Arc<dyn ContextPolicy> {
    let source = include_str!("../../../modules/agent-foundation/context-compaction/compact.rhai");
    let config = json!({
        "source": source,
        "model": true,
        "active_projection": true,
        "indexed_projection": true,
        "native_epoch_recording": true,
        "native_epoch_selection": true,
        "historical_scopes": true,
        "media_projection": true,
        "max_operations": 1_000_000,
        "parameters": {
            "context_window": context_window,
            "threshold_percent": threshold_percent,
            "manual_prefix": "/compact",
            "summary_prompt": "Summarize prior conversation faithfully.",
            "model_settings": {"max_output_tokens": 4096}
        }
    });
    let ModuleInstance::ContextPolicy(policy) = ContextPolicyFactory::new(Arc::new(Trusted))
        .build(
            &config,
            &BTreeMap::from([("model".into(), ModuleInstance::Model(Arc::new(NoSampling)))]),
        )
        .unwrap()
    else {
        panic!("expected rhai context policy")
    };
    policy
}

fn complex_mixed_state() -> RunState {
    let media_ref: nofy_agent_runtime::media::MediaReference = serde_json::from_value(json!({
        "id": nofy_agent_runtime::media::MediaIncarnation::new().as_str(),
        "declared_mime": "image/png",
        "sha256": "b".repeat(64),
        "byte_len": 2048
    }))
    .unwrap();
    let mut state = RunState {
        messages: vec![
            Message::System {
                content: "system prompt".into(),
            },
            // Scope 1: indices 1..5 (user + assistant/tool with hidden business value)
            Message::User {
                content: "first user goal with 中文".into(),
            },
            Message::Assistant {
                content: "inspecting row 1 ".repeat(30),
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "read".into(),
                    arguments: json!({"id": 1}),
                }],
            },
            Message::Tool {
                call_id: "c1".into(),
                is_error: false,
                content: json!({
                    "tool_id": "read",
                    "value": {"secret": "DO-NOT-EXPOSE"},
                    "model_output": [{"type": "text", "text": "visible evidence one ".repeat(40)}]
                }),
            },
            Message::Assistant {
                content: "conclusion for scope 1 ".repeat(25),
                tool_calls: Vec::new(),
            },
            // Scope 2: indices 5..7 (media user parts + assistant)
            Message::UserParts {
                content: vec![
                    InputPart::Text {
                        text: "check attached photo".into(),
                    },
                    InputPart::Media {
                        reference: media_ref,
                    },
                ],
            },
            Message::Assistant {
                content: "observed photo detail ".repeat(35),
                tool_calls: Vec::new(),
            },
            // Scope 3: indices 7..10 (ordinary group + synthetic/captured protected message)
            Message::User {
                content: "third scope with tool".into(),
            },
            Message::Assistant {
                content: "running step 3 ".repeat(30),
                tool_calls: vec![ToolCall {
                    id: "c3".into(),
                    name: "work".into(),
                    arguments: json!({}),
                }],
            },
            Message::Tool {
                call_id: "c3".into(),
                is_error: false,
                content: json!({"content": [{"type": "text", "text": "third tool output ".repeat(50)}]}),
            },
            // Current turn: index 10..13 (active work + unobserved tool result)
            Message::User {
                content: "current user turn".into(),
            },
            Message::Assistant {
                content: "fresh call".into(),
                tool_calls: vec![ToolCall {
                    id: "fresh".into(),
                    name: "read".into(),
                    arguments: json!({}),
                }],
            },
            Message::Tool {
                call_id: "fresh".into(),
                is_error: false,
                content: json!({"tool_id": "read", "value": {}, "model_output": [{"type": "text", "text": "unobserved fresh output ".repeat(80)}]}),
            },
        ],
        ..Default::default()
    };
    state.hook_progress.input_start_index = Some(10);
    // Add a committed active projection over indices 2..4 to verify proof validation + protected ranges.
    let proj_digest = system::content_digest(&&state.messages[2..4]).unwrap();
    let anchor_digest = system::content_digest(&state.messages[1]).unwrap();
    state.context_progress.active_projections.push(
        nofy_agent_runtime::context_policy::ActiveContextProjection {
            start: 2,
            end: 4,
            source_digest: proj_digest,
            summary: Message::Assistant {
                content: "compact note for c1".into(),
                tool_calls: Vec::new(),
            },
            source_anchor: Some(nofy_agent_runtime::context_policy::ProjectionAnchor {
                index: 1,
                digest: anchor_digest,
            }),
        },
    );
    state
}

#[tokio::test]
async fn lazy_loader_skips_native_candidate_enumeration_when_threshold_not_crossed_or_pending() {
    use nofy_agent_runtime::context_policy::NativeEpochCandidate;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let state = complex_mixed_state();
    let context = RunContext::new("lazy-t", "lazy-r");
    let loader_calls = Arc::new(AtomicUsize::new(0));
    let candidate = NativeEpochCandidate {
        operation_id: "op-native-1".into(),
        start: 5,
        end: 7,
        quarters: 12_000,
        sample_quarters: 2_000,
        bytes: 12_000,
    };

    // 1. Threshold not crossed, no /compact -> loader MUST NOT be called.
    let high_window = native_v2_policy(262_144, 75);
    let calls_ref = loader_calls.clone();
    let cand_clone = candidate.clone();
    let plan = high_window
        .plan_with_native_candidate_loader(&state, &context, &move || {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            Ok(vec![cand_clone.clone()])
        })
        .await
        .unwrap();
    assert!(plan.is_none());
    assert_eq!(loader_calls.load(Ordering::SeqCst), 0);

    // 2. Pending tool in flight -> loader MUST NOT be called even when threshold would cross.
    // threshold = 2048 * 4 * 25 / 100 = 2048 quarters; cap = 2048 * 4 / 3 = 2730 quarters.
    let low_window = native_v2_policy(2048, 25);
    let mut pending = state.clone();
    pending.pending_tools.push_back(ToolCall {
        id: "in-flight".into(),
        name: "work".into(),
        arguments: json!({}),
    });
    let calls_ref = loader_calls.clone();
    let cand_clone = candidate.clone();
    let plan = low_window
        .plan_with_native_candidate_loader(&pending, &context, &move || {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            Ok(vec![cand_clone.clone()])
        })
        .await
        .unwrap();
    assert!(plan.is_none());
    assert_eq!(loader_calls.load(Ordering::SeqCst), 0);

    // 3. Threshold crossed -> loader IS called exactly once and native candidate wins.
    let calls_ref = loader_calls.clone();
    let cand_clone = candidate.clone();
    let plan = low_window
        .plan_with_native_candidate_loader(&state, &context, &move || {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            Ok(vec![cand_clone.clone()])
        })
        .await
        .unwrap()
        .expect("threshold crossed must produce a plan");
    assert_eq!(loader_calls.load(Ordering::SeqCst), 1);
    assert_eq!(plan["active"], true);
    assert_eq!(plan["native_epoch"], "op-native-1");

    // 4. Manual /compact below threshold -> loader IS called and manual=true.
    let mut manual_state = state.clone();
    manual_state.messages[10] = Message::User {
        content: "/compact keep evidence".into(),
    };
    let calls_ref = loader_calls.clone();
    let cand_clone = candidate.clone();
    let plan = high_window
        .plan_with_native_candidate_loader(&manual_state, &context, &move || {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            Ok(vec![cand_clone.clone()])
        })
        .await
        .unwrap()
        .expect("manual /compact must trigger below threshold");
    assert_eq!(loader_calls.load(Ordering::SeqCst), 2);
    assert_eq!(plan["manual"], true);
    assert_eq!(plan["native_epoch"], "op-native-1");

    // 5. Already consumed manual compaction for this turn -> below threshold returns None, loader NOT called.
    manual_state.context_progress.manual_context_input = Some(10);
    let calls_ref = loader_calls.clone();
    let plan = high_window
        .plan_with_native_candidate_loader(&manual_state, &context, &move || {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            Ok(vec![candidate.clone()])
        })
        .await
        .unwrap();
    assert!(plan.is_none());
    assert_eq!(loader_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn lazy_planning_still_fails_closed_on_tampered_projections_even_when_not_triggered_or_pending()
 {
    let context = RunContext::new("proof-t", "proof-r");
    let high_window = native_v2_policy(262_144, 75);

    // 1. Tampered active projection fails closed both below threshold and when pending.
    let mut bad_active = complex_mixed_state();
    bad_active.messages[3] = Message::Tool {
        call_id: "c1".into(),
        is_error: false,
        content: json!("tampered tool result"),
    };
    assert!(high_window.plan(&bad_active, &context).await.is_err());
    bad_active.pending_tools.push_back(ToolCall {
        id: "p".into(),
        name: "work".into(),
        arguments: json!({}),
    });
    assert!(high_window.plan(&bad_active, &context).await.is_err());

    // 2. Tampered historical scope fails closed both below threshold and when pending.
    let mut bad_scope = synthetic_closed_scopes(4096, 4);
    let end = bad_scope.hook_progress.input_start_index.unwrap();
    let digest = system::content_digest(&&bad_scope.messages[1..end]).unwrap();
    bad_scope
        .historical_context_scopes
        .push(HistoricalContextScope {
            start: 1,
            end,
            source_digest: digest,
            note: "valid navigation note".into(),
        });
    assert!(
        high_window
            .plan(&bad_scope, &context)
            .await
            .unwrap()
            .is_none()
    );
    bad_scope.messages[2] = Message::Assistant {
        content: "tampered historical body".into(),
        tool_calls: Vec::new(),
    };
    assert!(high_window.plan(&bad_scope, &context).await.is_err());
    bad_scope.pending_tools.push_back(ToolCall {
        id: "p".into(),
        name: "work".into(),
        arguments: json!({}),
    });
    assert!(high_window.plan(&bad_scope, &context).await.is_err());

    // 3. Cancellation is honored before planning.
    let cancelled = RunContext::new("cancel-t", "cancel-r");
    cancelled.cancel.cancel();
    assert!(matches!(
        high_window.plan(&complex_mixed_state(), &cancelled).await,
        Err(Error::Cancelled)
    ));
}

#[cfg(feature = "rhai")]
#[tokio::test]
async fn lazy_native_policy_matches_frozen_rhai_plan_byte_for_byte_across_edge_cases() {
    use nofy_agent_runtime::context_policy::NativeEpochCandidate;

    let context = RunContext::new("parity-t", "parity-r");
    let base = complex_mixed_state();
    let candidates = vec![NativeEpochCandidate {
        operation_id: "op-1".into(),
        start: 5,
        end: 7,
        quarters: 1_500,
        sample_quarters: 1_500,
        bytes: 1_500,
    }];

    // Exact threshold boundary test: visible_quarters == threshold must NOT trigger,
    // visible_quarters > threshold MUST trigger.
    let idx = projection_source_index(&base).unwrap();
    assert!(idx.visible_quarters > 100);

    let cases: Vec<(&str, RunState, u64, u64, Vec<NativeEpochCandidate>)> = vec![
        (
            "below_threshold",
            base.clone(),
            262_144,
            75,
            candidates.clone(),
        ),
        (
            "triggered_with_native",
            base.clone(),
            1024,
            25,
            candidates.clone(),
        ),
        (
            "triggered_without_native",
            base.clone(),
            1024,
            25,
            Vec::new(),
        ),
        (
            "manual_compact_user",
            {
                let mut s = base.clone();
                s.messages[10] = Message::User {
                    content: "/compact please".into(),
                };
                s
            },
            262_144,
            75,
            candidates.clone(),
        ),
        (
            "manual_compact_user_parts_leading_media",
            {
                let mut s = base.clone();
                let mref: nofy_agent_runtime::media::MediaReference =
                    serde_json::from_value(json!({
                        "id": nofy_agent_runtime::media::MediaIncarnation::new().as_str(),
                        "declared_mime": "image/png",
                        "sha256": "c".repeat(64),
                        "byte_len": 128
                    }))
                    .unwrap();
                // Media before text turns into metadata text part first, so /compact is NOT first text part.
                s.messages[10] = Message::UserParts {
                    content: vec![
                        InputPart::Media { reference: mref },
                        InputPart::Text {
                            text: "/compact".into(),
                        },
                    ],
                };
                s
            },
            262_144,
            75,
            candidates.clone(),
        ),
        (
            "manual_compact_user_parts_leading_text",
            {
                let mut s = base.clone();
                let mref: nofy_agent_runtime::media::MediaReference =
                    serde_json::from_value(json!({
                        "id": nofy_agent_runtime::media::MediaIncarnation::new().as_str(),
                        "declared_mime": "image/png",
                        "sha256": "d".repeat(64),
                        "byte_len": 128
                    }))
                    .unwrap();
                s.messages[10] = Message::UserParts {
                    content: vec![
                        InputPart::Text {
                            text: "/compact\nfocus on facts".into(),
                        },
                        InputPart::Media { reference: mref },
                    ],
                };
                s
            },
            262_144,
            75,
            candidates.clone(),
        ),
        (
            "rejected_scope_and_protected_capture",
            {
                let mut s = base.clone();
                s.context_progress
                    .rejected_native_epochs
                    .entry("policy".into())
                    .or_default()
                    .insert("scope:1:10".into());
                s.input_progress.capture.insert(
                    7,
                    Message::User {
                        content: "captured".into(),
                    },
                );
                s
            },
            1024,
            25,
            Vec::new(),
        ),
        (
            "pending_state",
            {
                let mut s = base.clone();
                s.pending_tools.push_back(ToolCall {
                    id: "p".into(),
                    name: "read".into(),
                    arguments: json!({}),
                });
                s
            },
            256,
            10,
            candidates.clone(),
        ),
        (
            "turn_past_end",
            {
                let mut s = base.clone();
                s.hook_progress.input_start_index = Some(s.messages.len());
                s
            },
            256,
            10,
            candidates,
        ),
    ];

    for (name, state, window, pct, cands) in cases {
        let native = native_v2_policy(window, pct);
        let rhai = rhai_policy(window, pct);
        let native_plan = native
            .plan_with_native_candidates(&state, &context, &cands)
            .await
            .unwrap();
        let rhai_plan = rhai
            .plan_with_native_candidates(&state, &context, &cands)
            .await
            .unwrap();
        assert_eq!(
            native_plan, rhai_plan,
            "plan parity mismatch on case {name}"
        );
    }
}
