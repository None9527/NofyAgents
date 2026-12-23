use nofy_agent_eval::{
    AggregateMetrics, CaseAssertions, CaseExecutionResult, EvalCaseSpec, EvalDiagnosis, EvalStage,
    EvalSubject, EvalThresholds, EvalVerdict,
    trace::{ExtractedTrace, evaluate_ab_gate, extract_run_trace, score_case_execution},
};
use nofy_agent_runtime::{RunOutcome, RunState, durable::SqliteStore, supervisor::ExecutionRecord};
use serde_json::json;
use std::collections::BTreeMap;

#[test]
fn business_verifier_and_successful_tool_receipts_score_independently() {
    let suite: serde_json::Value = serde_json::from_str(include_str!(
        "../../../benchmarks/live/suites/s2-l1-coding-sandbox.eval.json"
    ))
    .unwrap();
    let mut spec: EvalCaseSpec = serde_json::from_value(suite["cases"][0].clone()).unwrap();
    spec.assertions = CaseAssertions {
        require_tool_calls: vec!["edit_file".into()],
        ..Default::default()
    };
    for (business, tool, expected) in [
        (true, false, false),
        (false, true, false),
        (true, true, true),
        (false, false, false),
    ] {
        let mut trace = ExtractedTrace {
            status: "completed".into(),
            ..Default::default()
        };
        trace.tool_names.insert("edit_file".into());
        if tool {
            trace.successful_tools.insert("edit_file".into());
        }
        let verifier = nofy_agent_eval::VerifierOutcome {
            passed: business,
            exit_code: Some(i32::from(!business)),
            ..Default::default()
        };
        let result = score_case_execution(&spec, "root".into(), trace, Some(verifier), false);
        assert_eq!(
            (
                result.business_passed,
                result.tool_contract_passed,
                result.passed
            ),
            (Some(business), Some(tool), expected)
        );
    }
    let absent = score_case_execution(&spec, "root".into(), ExtractedTrace::default(), None, true);
    assert_eq!((absent.business_passed, absent.passed), (None, false));
    for receipt in [
        None,
        Some(nofy_agent_eval::VerifierOutcome {
            passed: true,
            ..Default::default()
        }),
    ] {
        let mut trace = ExtractedTrace {
            status: "completed".into(),
            ..Default::default()
        };
        trace.successful_tools.insert("edit_file".into());
        let scored = score_case_execution(&spec, "root".into(), trace, receipt, false);
        assert_eq!(
            (
                scored.business_passed,
                scored.tool_contract_passed,
                scored.passed
            ),
            (None, Some(true), false)
        );
        assert_eq!(
            scored.failure_class,
            Some(nofy_agent_eval::FailureClass::VerifierFailed)
        );
    }
    let collab: serde_json::Value = serde_json::from_str(include_str!(
        "../../../benchmarks/live/suites/s4-l3-multi-agent.eval.json"
    ))
    .unwrap();
    spec.assertions.attached_exchange =
        serde_json::from_value(collab["cases"][0]["assertions"]["attached_exchange"].clone())
            .unwrap();
    let mut trace = ExtractedTrace {
        status: "completed".into(),
        attached_exchange_errors: Some(vec![]),
        ..Default::default()
    };
    trace.successful_tools.insert("edit_file".into());
    let result = score_case_execution(&spec, "root".into(), trace, None, false);
    assert_eq!(result.tool_contract_passed, Some(false));
    assert!(
        result
            .assertion_diffs
            .iter()
            .any(|diff| diff.kind == "require_tool_calls" && diff.expected == "edit_file")
    );
}

fn case(id: String) -> EvalCaseSpec {
    EvalCaseSpec {
        id,
        tags: vec![],
        input: None,
        parameters: None,
        workspace: None,
        assertions: CaseAssertions {
            output_equals: Some("done".into()),
            ..Default::default()
        },
        verifier: None,
        timeout_ms: None,
        approval_policy: None,
    }
}

fn arm(cases: &[EvalCaseSpec], output: &str, calls: u64) -> BTreeMap<String, CaseExecutionResult> {
    cases
        .iter()
        .map(|c| {
            let trace = ExtractedTrace {
                status: "completed".into(),
                output: output.into(),
                metrics: AggregateMetrics {
                    tool_calls: calls,
                    ..Default::default()
                },
                ..Default::default()
            };
            (
                c.id.clone(),
                score_case_execution(c, format!("case-{}", c.id), trace, None, false),
            )
        })
        .collect()
}

fn measure(
    label: &str,
    cases: &[EvalCaseSpec],
    candidate: (&str, u64),
    baseline: Option<(&str, u64)>,
    thresholds: EvalThresholds,
) -> EvalDiagnosis {
    thresholds.validate().unwrap();
    let cmp = baseline.map(|(output, calls)| arm(cases, output, calls));
    let (diag, _) = evaluate_ab_gate(
        label.into(),
        EvalStage::Completed,
        EvalSubject::default(),
        cases,
        &arm(cases, candidate.0, candidate.1),
        cmp.as_ref(),
        false,
        &thresholds,
    )
    .unwrap();
    diag
}

#[test]
fn relative_bounds_require_a_measurable_baseline() {
    let cases = [case("answer".into())];
    let bound = EvalThresholds {
        relative_cost_bounds: nofy_agent_eval::RelativeCostBounds {
            max_tool_calls_ratio: Some(1.0),
            ..Default::default()
        },
        ..Default::default()
    };
    for (base, candidate, expected) in [
        (Some(0), 0, EvalVerdict::Passed),
        (Some(0), 1, EvalVerdict::Rejected),
        (Some(1), 2, EvalVerdict::Rejected),
        (Some(2), 1, EvalVerdict::Passed),
        (None, 1, EvalVerdict::Rejected),
    ] {
        let diag = measure(
            "cost",
            &cases,
            ("done", candidate),
            base.map(|n| ("done", n)),
            bound.clone(),
        );
        assert_eq!(diag.verdict, expected, "{diag:?}");
    }
    let improvement = EvalThresholds {
        min_pass_rate_delta: Some(0.5),
        ..Default::default()
    };
    assert_eq!(
        measure("delta", &cases, ("done", 0), None, improvement).verdict,
        EvalVerdict::Rejected
    );
}

#[test]
fn compaction_preserves_all_regression_counts() {
    let cases: Vec<_> = (0..96).map(|n| case(format!("case-{n}"))).collect();
    let diag = measure(
        "compact",
        &cases,
        ("wrong", 0),
        Some(("done", 0)),
        EvalThresholds {
            forbid_any_regression: true,
            ..Default::default()
        },
    );
    assert_eq!(diag.verdict, EvalVerdict::Rejected);
    assert_eq!(diag.ab_summary.zero_regression_violations, cases.len());
    assert!(diag.omitted_failed_cases > 0);
    assert_eq!(diag.ab_summary.candidate_passed, 0);
    assert_eq!(
        diag.failed_cases.len() + diag.omitted_failed_cases,
        cases.len()
    );
}

#[tokio::test]
async fn only_the_root_receipt_decides_the_answer_but_all_descendants_contribute_usage() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("runtime.sqlite");
    let store = SqliteStore::open(&database).unwrap();
    let module = json!({"id":"audit","version":"1"});
    let snapshot = serde_json::from_value(json!({
        "version":2, "program":{"kind":"agent","snapshot":{"version":1,
        "agent":{"name":"main","model":module,"prompt":module},"modules":[]}}
    }))
    .unwrap();
    let mut record = ExecutionRecord {
        submission: None,
        run_id: "parent".into(),
        thread_id: "parent-thread".into(),
        snapshot,
        composition: "audit".into(),
        status: "completed".into(),
        outcome: None,
        error: None,
        model_failure: None,
    };
    let case = EvalCaseSpec {
        id: "root-output".into(),
        tags: vec![],
        input: None,
        parameters: None,
        workspace: None,
        assertions: CaseAssertions {
            output_equals: Some("approved-value".into()),
            ..Default::default()
        },
        verifier: None,
        timeout_ms: None,
        approval_policy: None,
    };
    let conn = nofy_sqlite_journal::JournalMode::for_db_path(&database)
        .open_exact(&database)
        .unwrap();
    for (root, last_model, parent_final) in [
        ("control", "approved-value", "approved-value"),
        ("different-child", "intermediate-value", "approved-value"),
        ("different-parent", "approved-value", "other-value"),
        ("empty-root", "approved-value", ""),
    ] {
        record.run_id = root.into();
        let state = RunState {
            output: parent_final.into(),
            ..Default::default()
        };
        record.outcome = Some(RunOutcome::Completed {
            output: parent_final.into(),
            state,
        });
        for (child_event, event) in [
            (true, json!({"type":"model_completed","output":last_model})),
            (
                true,
                json!({"type":"model_usage","input_tokens":6,"output_tokens":3,
                          "info":{"structured_output":{"child":true},"refusal":"child refusal"}}),
            ),
            (
                false,
                json!({"type":"terminated","status":"completed","reason":null}),
            ),
            (
                true,
                json!({"type":"terminated","status":"failed","reason":"child failure"}),
            ),
        ] {
            let scope = if child_event {
                json!({"root_run_id":root,"run_id":format!("{root}-child"),"thread_id":"child-thread",
                       "parent_run_id":root,"node_id":null,"agent":"child"})
            } else {
                json!({"root_run_id":root,"run_id":root,"thread_id":"parent-thread",
                       "parent_run_id":null,"node_id":null,"agent":"main"})
            };
            let cursor: i64 = conn
                .query_row(
                    "SELECT COALESCE(MAX(id), 0) + 1 FROM agent_runtime_events",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            let envelope = json!({"version":1,"cursor":cursor,"timestamp_ms":cursor,"scope":scope,"event":event});
            conn.execute(
                "INSERT INTO agent_runtime_events(id, root_id, payload) VALUES(?1, ?2, ?3)",
                (cursor, root, envelope.to_string()),
            )
            .unwrap();
        }
        let trace = extract_run_trace(&store, root, Some(&record), 1)
            .await
            .unwrap();
        assert_eq!(trace.output, parent_final);
        assert_eq!(trace.status, "completed");
        assert_eq!(trace.structured_output, None);
        assert_eq!(trace.refusal, None);
        assert_eq!(trace.metrics.total_confirmed_tokens, 9);
        let events_only = extract_run_trace(&store, root, None, 1).await.unwrap();
        assert_eq!(events_only.status, "completed");
        assert!(events_only.output.is_empty());
        let result = score_case_execution(&case, root.into(), trace, None, false);
        assert_eq!(result.passed, parent_final == "approved-value");
    }
}

#[test]
fn improvement_requires_pass_gain_or_complete_evidenced_token_savings() {
    let cases = [case("one".into()), case("two".into())];
    let thresholds = EvalThresholds {
        min_pass_rate: Some(1.0),
        min_token_savings_if_equal_pass: Some(0.1),
        ..Default::default()
    };
    let evaluate = |candidate: &BTreeMap<String, CaseExecutionResult>,
                    baseline: Option<&BTreeMap<String, CaseExecutionResult>>| {
        evaluate_ab_gate(
            "or".into(),
            EvalStage::Completed,
            EvalSubject::default(),
            &cases,
            candidate,
            baseline,
            false,
            &thresholds,
        )
        .unwrap()
        .0
        .verdict
    };
    let mut base = arm(&cases, "done", 0);
    let mut cand = arm(&cases, "done", 0);
    for r in base.values_mut() {
        r.usage_evidence_complete = true;
        r.metrics.confirmed_input_tokens = 100;
        r.metrics.total_confirmed_tokens = 100;
    }
    for r in cand.values_mut() {
        r.usage_evidence_complete = true;
        r.metrics.confirmed_input_tokens = 80;
        r.metrics.total_confirmed_tokens = 80;
    }
    assert_eq!(evaluate(&cand, Some(&base)), EvalVerdict::Passed);
    cand.get_mut("one").unwrap().usage_evidence_complete = false;
    assert_eq!(evaluate(&cand, Some(&base)), EvalVerdict::Rejected);
    assert_eq!(evaluate(&cand, None), EvalVerdict::Rejected);
    let worse = arm(&cases, "wrong", 0);
    assert_eq!(evaluate(&cand, Some(&worse)), EvalVerdict::Passed);
    assert_eq!(evaluate(&worse, Some(&base)), EvalVerdict::Rejected);
}

#[test]
fn distinct_model_runs_are_not_model_call_count() {
    let mut spec = case("structural".into());
    spec.assertions.min_distinct_model_runs = Some(2);
    let mut trace = ExtractedTrace {
        status: "completed".into(),
        output: "done".into(),
        metrics: AggregateMetrics {
            steps: 10,
            ..Default::default()
        },
        model_completed_runs: ["same-agent".into()].into(),
        ..Default::default()
    };
    let rejected = score_case_execution(&spec, "root".into(), trace.clone(), None, false);
    assert!(rejected.business_passed == Some(true));
    assert_eq!(rejected.tool_contract_passed, Some(false));
    assert_eq!(rejected.distinct_model_runs, Some(1));
    assert!(!rejected.passed);
    trace.model_completed_runs.insert("second-agent".into());
    let accepted = score_case_execution(&spec, "root".into(), trace, None, false);
    assert!(accepted.passed);
    assert_eq!(accepted.distinct_model_runs, Some(2));
}

#[test]
fn partial_case_receipts_cannot_count_as_comparator_failure_or_improvement() {
    let cases = [case("one".into()), case("two".into())];
    let base = arm(&cases, "done", 1);
    let candidate = arm(&cases, "done", 1);
    let mut partial_base = base.clone();
    partial_base.remove("two");
    let mut partial_candidate = candidate.clone();
    partial_candidate.remove("two");
    let subject = EvalSubject {
        baseline_release: Some("explicit-baseline".into()),
        ..Default::default()
    };
    for (cand, comparator, hint) in [
        (&candidate, Some(&partial_base), "baseline case receipt set"),
        (
            &partial_candidate,
            Some(&base),
            "candidate case receipt set",
        ),
        (&candidate, None, "baseline case receipt set"),
    ] {
        let (d, _) = evaluate_ab_gate(
            "partial".into(),
            EvalStage::Completed,
            subject.clone(),
            &cases,
            cand,
            comparator,
            false,
            &EvalThresholds {
                min_pass_rate: Some(0.5),
                min_pass_rate_delta: Some(0.1),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(d.verdict, EvalVerdict::Rejected);
        assert!(
            d.ab_summary
                .threshold_breaches
                .iter()
                .any(|b| b.contains(hint))
        );
        assert!(d.ab_summary.baseline_pass_rate.is_none());
        assert!(d.ab_summary.pass_rate_delta.is_none());
        assert!(d.ab_summary.cost_ratios.is_none());
    }
    // A final guard carries the previous active release for rollback, but
    // must never be compared to or require a baseline arm.
    let (guard, _) = evaluate_ab_gate(
        "guard".into(),
        EvalStage::GuardCheck,
        subject,
        &cases,
        &candidate,
        None,
        false,
        &EvalThresholds {
            min_pass_rate: Some(1.0),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(guard.verdict, EvalVerdict::Passed);
    assert!(guard.ab_summary.cost_ratios.is_none());
    // Missing candidate evidence is also a fault without a comparator, not
    // a valid unsuccessful business case under a relaxed pass threshold.
    let (d, _) = evaluate_ab_gate(
        "formation-partial".into(),
        EvalStage::Completed,
        EvalSubject::default(),
        &cases,
        &partial_candidate,
        None,
        false,
        &EvalThresholds {
            min_pass_rate: Some(0.5),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(d.verdict, EvalVerdict::Rejected);
    assert!(
        d.ab_summary
            .threshold_breaches
            .iter()
            .any(|b| b.contains("candidate case receipt set"))
    );
}
