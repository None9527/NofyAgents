//! Full-cursor event trace extraction (paginated to exhaustion, zero 5000-event cap),
//! per-case assertion checking, and paired Baseline A/B gate evaluation.

use crate::{
    diagnosis::{
        AbSummary, AggregateMetrics, AssertionDiff, CaseClassification, CaseExecutionResult,
        CostRatios, CursorRange, EvalDiagnosis, EvalStage, EvalSubject, EvalVerdict,
        FailedCaseDiagnosis, FailureClass, VerifierFailureSummary, VerifierOutcome,
        truncate_utf8_prefix,
    },
    error::Result,
    spec::{CaseAssertions, EVAL_REPORT_PROTOCOL, EvalCaseSpec, EvalThresholds},
};
use nofy_agent_runtime::{
    Message, RunOutcome, RunState,
    durable::SqliteStore,
    events::{EventEnvelope, RunEvent, RunStatus},
    supervisor::ExecutionRecord,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const EVENT_PAGE_SIZE: usize = 1000;

#[derive(Clone, Debug, Default)]
pub struct ExtractedTrace {
    pub status: String,
    pub output: String,
    pub structured_output: Option<Value>,
    pub refusal: Option<String>,
    pub metrics: AggregateMetrics,
    pub cursor_range: Option<CursorRange>,
    pub tool_names: BTreeSet<String>,
    pub anomalies: Vec<String>,
    pub error_message: Option<String>,
}

/// Paginate `SqliteStore::events(run_id, after, 1000)` to complete exhaustion and
/// combine with `ExecutionRecord` to extract exact confirmed metrics.
pub async fn extract_run_trace(
    store: &SqliteStore,
    run_id: &str,
    execution: Option<&ExecutionRecord>,
    measured_wall_ms: u64,
) -> Result<ExtractedTrace> {
    let mut trace = ExtractedTrace::default();
    let mut after: u64 = 0;
    let mut first_ts: Option<u64> = None;
    let mut last_ts: Option<u64> = None;
    let mut first_cursor: Option<u64> = None;
    let mut last_cursor: u64 = 0;
    let mut total_events: u64 = 0;
    let mut model_started_count: u64 = 0;
    let mut max_step_seen: u64 = 0;
    let mut malformed_from_events: u64 = 0;

    loop {
        let page = store.events(run_id, after, EVENT_PAGE_SIZE).await?;
        if page.is_empty() {
            break;
        }
        let page_len = page.len();
        for env in &page {
            after = env.cursor;
            total_events = total_events.saturating_add(1);
            if first_cursor.is_none() {
                first_cursor = Some(env.cursor);
            }
            last_cursor = env.cursor;
            if first_ts.is_none() {
                first_ts = Some(env.timestamp_ms);
            }
            last_ts = Some(env.timestamp_ms);

            observe_event(
                env,
                &mut trace,
                &mut model_started_count,
                &mut max_step_seen,
                &mut malformed_from_events,
            );
        }
        if page_len < EVENT_PAGE_SIZE {
            break;
        }
    }

    if let Some(start) = first_cursor {
        trace.cursor_range = Some(CursorRange {
            start,
            end: last_cursor,
            count: total_events,
        });
    }

    let mut malformed_from_state: u64 = 0;
    if let Some(exec) = execution {
        if trace.status.is_empty() {
            trace.status = exec.status.clone();
        }
        if trace.error_message.is_none() {
            trace.error_message = exec.error.clone();
        }
        if let Some(outcome) = &exec.outcome {
            let state = outcome_state(outcome);
            if trace.output.is_empty() {
                trace.output = match outcome {
                    RunOutcome::Completed { output, .. } => output.clone(),
                    _ => state.output.clone(),
                };
            }
            if trace.structured_output.is_none() {
                trace.structured_output = state.completion_info.structured_output.clone();
            }
            if trace.refusal.is_none() {
                trace.refusal = state.completion_info.refusal.clone();
            }
            max_step_seen = max_step_seen.max(state.steps as u64);
            malformed_from_state = count_malformed_tool_messages(&state.messages);
        }
    }

    trace.metrics.steps = model_started_count.max(max_step_seen);
    trace.metrics.malformed_tool_calls = malformed_from_events.max(malformed_from_state);
    trace.metrics.total_confirmed_tokens = trace
        .metrics
        .confirmed_input_tokens
        .saturating_add(trace.metrics.confirmed_output_tokens);

    let event_wall = match (first_ts, last_ts) {
        (Some(s), Some(e)) => e.saturating_sub(s),
        _ => 0,
    };
    trace.metrics.wall_ms = if event_wall > 0 {
        event_wall
    } else {
        measured_wall_ms
    };

    if trace.status.is_empty() {
        trace.status = "unknown".into();
    }
    if trace.refusal.is_some() {
        trace.anomalies.push("model returned policy refusal".into());
    }
    if trace.metrics.malformed_tool_calls > 0 {
        trace.anomalies.push(format!(
            "malformed_tool_calls={}",
            trace.metrics.malformed_tool_calls
        ));
    }
    if trace.metrics.tool_errors > 0 {
        trace
            .anomalies
            .push(format!("tool_errors={}", trace.metrics.tool_errors));
    }

    Ok(trace)
}

fn observe_event(
    env: &EventEnvelope,
    trace: &mut ExtractedTrace,
    model_started_count: &mut u64,
    max_step_seen: &mut u64,
    malformed_from_events: &mut u64,
) {
    match &env.event {
        RunEvent::ModelStarted { step } => {
            *model_started_count = model_started_count.saturating_add(1);
            *max_step_seen = (*max_step_seen).max(*step as u64);
        }
        RunEvent::ModelCompleted { output } => {
            trace.output = output.clone();
        }
        RunEvent::ModelUsage {
            input_tokens,
            output_tokens,
            info,
        } => {
            // Strictly exclude unconfirmed `reserved_upper_bound` reservations.
            match classify_fallback_usage(&info.provider) {
                FallbackUsageHandling::Confirmed => {
                    trace.metrics.confirmed_input_tokens = trace
                        .metrics
                        .confirmed_input_tokens
                        .saturating_add(*input_tokens);
                    trace.metrics.confirmed_output_tokens = trace
                        .metrics
                        .confirmed_output_tokens
                        .saturating_add(*output_tokens);
                }
                FallbackUsageHandling::SubtractExplicit {
                    reserved_in,
                    reserved_out,
                } => {
                    trace.anomalies.push(
                        "excluded fallback reserved_upper_bound tokens from confirmed usage".into(),
                    );
                    trace.metrics.confirmed_input_tokens = trace
                        .metrics
                        .confirmed_input_tokens
                        .saturating_add(input_tokens.saturating_sub(reserved_in));
                    trace.metrics.confirmed_output_tokens = trace
                        .metrics
                        .confirmed_output_tokens
                        .saturating_add(output_tokens.saturating_sub(reserved_out));
                }
                FallbackUsageHandling::ExcludeUnseparated(source) => {
                    trace.anomalies.push(format!(
                        "excluded unseparated {source} reserved_upper_bound usage from confirmed tokens"
                    ));
                }
            }
            if info.structured_output.is_some() {
                trace.structured_output = info.structured_output.clone();
            }
            if info.refusal.is_some() {
                trace.refusal = info.refusal.clone();
            }
        }
        RunEvent::ToolStarted { call } => {
            trace.metrics.tool_calls = trace.metrics.tool_calls.saturating_add(1);
            trace.tool_names.insert(call.name.clone());
        }
        RunEvent::ToolCompleted {
            result, is_error, ..
        } => {
            if *is_error {
                trace.metrics.tool_errors = trace.metrics.tool_errors.saturating_add(1);
                if result
                    .get("error")
                    .and_then(Value::as_str)
                    .is_some_and(is_malformed_tool_error_message)
                {
                    *malformed_from_events = malformed_from_events.saturating_add(1);
                }
            }
        }
        RunEvent::Terminated { status, reason } => {
            trace.status = run_status_str(status).to_owned();
            if *status == RunStatus::Completed {
                trace.error_message = None;
            } else if let Some(val) = reason
                && !val.is_null()
                && trace.error_message.is_none()
            {
                trace.error_message = Some(truncate_utf8_prefix(&val.to_string(), 256));
            }
        }
        _ => {}
    }
}

enum FallbackUsageHandling {
    Confirmed,
    SubtractExplicit { reserved_in: u64, reserved_out: u64 },
    ExcludeUnseparated(&'static str),
}

fn classify_fallback_usage(provider: &Value) -> FallbackUsageHandling {
    let mut reserved_in = 0u64;
    let mut reserved_out = 0u64;
    let mut has_explicit = false;

    let mut current = Some(provider);
    let mut depth = 0usize;
    while let Some(layer) = current {
        depth = depth.saturating_add(1);
        if depth > 4 {
            break;
        }
        if layer.get("accounting").and_then(Value::as_str) == Some("reserved_upper_bound") {
            return FallbackUsageHandling::ExcludeUnseparated("provider.accounting");
        }
        for key in ["_model_fallback", "_image_fallback", "_context_fallback"] {
            let Some(block) = layer.get(key) else {
                continue;
            };
            if block
                .get("failed_attempt_accounting")
                .and_then(Value::as_str)
                != Some("reserved_upper_bound")
            {
                continue;
            }
            let failed_attempt_occurred = match key {
                "_model_fallback" => {
                    let attempts_gt_one = block
                        .get("attempts")
                        .and_then(Value::as_u64)
                        .is_some_and(|attempts| attempts > 1);
                    let unskipped_failure = block
                        .get("failures")
                        .and_then(Value::as_array)
                        .is_some_and(|failures| {
                            failures
                                .iter()
                                .any(|entry| entry.get("skipped").is_none_or(Value::is_null))
                        });
                    attempts_gt_one || unskipped_failure
                }
                "_image_fallback" | "_context_fallback" => block
                    .get("first_rejection")
                    .is_some_and(|rejection| !rejection.is_null()),
                _ => false,
            };
            if !failed_attempt_occurred {
                continue;
            }
            if let Some((exp_in, exp_out)) = extract_explicit_reserved_tokens(block) {
                has_explicit = true;
                reserved_in = reserved_in.saturating_add(exp_in);
                reserved_out = reserved_out.saturating_add(exp_out);
            } else {
                // `nofy-agent-runtime` folds failed-attempt `reserved_upper_bound` estimates
                // directly into `response.input_tokens`/`output_tokens` without separated
                // breakdown fields, so we strictly exclude the contaminated event.
                return FallbackUsageHandling::ExcludeUnseparated(key);
            }
        }
        current = layer.get("underlying");
    }

    if has_explicit {
        FallbackUsageHandling::SubtractExplicit {
            reserved_in,
            reserved_out,
        }
    } else {
        FallbackUsageHandling::Confirmed
    }
}

fn extract_explicit_reserved_tokens(block: &Value) -> Option<(u64, u64)> {
    let mut found = false;
    let mut reserved_in = 0u64;
    let mut reserved_out = 0u64;
    if let Some(in_tok) = block.get("failed_input_tokens").and_then(Value::as_u64) {
        found = true;
        reserved_in = reserved_in.saturating_add(in_tok);
    }
    if let Some(out_tok) = block.get("failed_output_tokens").and_then(Value::as_u64) {
        found = true;
        reserved_out = reserved_out.saturating_add(out_tok);
    }
    if let Some(failures) = block.get("failures").and_then(Value::as_array) {
        for entry in failures {
            if let Some(in_tok) = entry.get("reserved_input_tokens").and_then(Value::as_u64) {
                found = true;
                reserved_in = reserved_in.saturating_add(in_tok);
            }
            if let Some(out_tok) = entry.get("reserved_output_tokens").and_then(Value::as_u64) {
                found = true;
                reserved_out = reserved_out.saturating_add(out_tok);
            }
        }
    }
    found.then_some((reserved_in, reserved_out))
}

fn outcome_state(outcome: &RunOutcome) -> &RunState {
    match outcome {
        RunOutcome::Completed { state, .. }
        | RunOutcome::Paused { state, .. }
        | RunOutcome::Cancelled { state }
        | RunOutcome::BudgetExceeded { state } => state,
    }
}

fn count_malformed_tool_messages(messages: &[Message]) -> u64 {
    let mut count = 0u64;
    for msg in messages {
        if let Message::Tool {
            content,
            is_error: true,
            ..
        } = msg
            && content
                .get("error")
                .and_then(Value::as_str)
                .is_some_and(is_malformed_tool_error_message)
        {
            count = count.saturating_add(1);
        }
    }
    count
}

fn is_malformed_tool_error_message(message: &str) -> bool {
    message.starts_with("malformed tool arguments") || message.starts_with("invalid tool arguments")
}

fn run_status_str(status: &RunStatus) -> &'static str {
    match status {
        RunStatus::Completed => "completed",
        RunStatus::Refused => "refused",
        RunStatus::Truncated => "truncated",
        RunStatus::Paused => "paused",
        RunStatus::Cancelled => "cancelled",
        RunStatus::BudgetExceeded => "budget_exceeded",
        RunStatus::Failed => "failed",
    }
}

/// Evaluate assertions and verifier outcome for a single executed case.
pub fn score_case_execution(
    case: &EvalCaseSpec,
    run_id: String,
    trace: ExtractedTrace,
    verifier: Option<VerifierOutcome>,
    timed_out: bool,
) -> CaseExecutionResult {
    let mut diffs = Vec::new();
    let mut hints = Vec::new();
    let mut failure_class: Option<FailureClass> = None;

    if timed_out {
        failure_class = Some(FailureClass::RunTimeout);
        diffs.push(AssertionDiff {
            kind: "timeout".into(),
            expected: "completed before timeout".into(),
            actual: "timed_out".into(),
        });
        hints.push("reduce loop steps or increase case timeout_ms".into());
    }

    let expected_status = case
        .assertions
        .expected_status
        .as_deref()
        .unwrap_or("completed");
    if !timed_out && trace.status != expected_status {
        if failure_class.is_none() {
            failure_class = Some(FailureClass::RunFailed);
        }
        diffs.push(AssertionDiff {
            kind: "status".into(),
            expected: expected_status.to_owned(),
            actual: trace.status.clone(),
        });
        hints.push(format!(
            "inspect run `{run_id}` events; terminal status was `{}`",
            trace.status
        ));
    }

    check_assertions(&case.assertions, &trace, &mut diffs, &mut hints);

    if let Some(vf) = &verifier {
        if !vf.tampered_paths.is_empty() {
            failure_class = Some(FailureClass::VerifierTamperRejected);
            hints.push(format!(
                "candidate modified readonly paths: {}",
                vf.tampered_paths.join(", ")
            ));
            if vf.pycache_only_tamper {
                hints.push(
                    "only __pycache__/.pyc files changed in readonly_paths; set PYTHONDONTWRITEBYTECODE=1 or run python3 -B"
                        .into(),
                );
            }
        } else if vf.isolation_unavailable {
            failure_class = Some(FailureClass::IsolationUnavailable);
            hints.push("sandbox verifier requires supported Linux isolation".into());
        } else if !vf.passed {
            if failure_class.is_none() {
                failure_class = Some(FailureClass::VerifierFailed);
            }
            if !vf.failed_tests.is_empty() {
                hints.push(format!("fix failing tests: {}", vf.failed_tests.join(", ")));
            } else {
                hints.push(format!(
                    "sandbox verifier exited with code {:?}",
                    vf.exit_code
                ));
            }
        }
    }

    if failure_class.is_none() && !diffs.is_empty() {
        failure_class = Some(FailureClass::AssertionFailed);
    }

    let verifier_ok = verifier.as_ref().is_none_or(|v| v.passed);
    let passed = !timed_out && diffs.is_empty() && verifier_ok;

    CaseExecutionResult {
        case_id: case.id.clone(),
        tags: case.tags.clone(),
        run_id,
        status: if timed_out {
            "timeout".into()
        } else {
            trace.status
        },
        passed,
        failure_class: if passed { None } else { failure_class },
        metrics: trace.metrics,
        event_cursor_range: trace.cursor_range,
        assertion_diffs: diffs,
        verifier,
        trace_anomalies: trace.anomalies,
        actionable_hints: hints,
        output_excerpt: truncate_utf8_prefix(&trace.output, 256),
    }
}

fn check_assertions(
    assertions: &CaseAssertions,
    trace: &ExtractedTrace,
    diffs: &mut Vec<AssertionDiff>,
    hints: &mut Vec<String>,
) {
    if let Some(expected) = &assertions.output_equals
        && trace.output.trim() != expected.trim()
    {
        diffs.push(AssertionDiff {
            kind: "output_equals".into(),
            expected: truncate_utf8_prefix(expected, 160),
            actual: truncate_utf8_prefix(&trace.output, 160),
        });
    }
    for needle in &assertions.output_contains {
        if !trace.output.contains(needle.as_str()) {
            diffs.push(AssertionDiff {
                kind: "output_contains".into(),
                expected: truncate_utf8_prefix(needle, 160),
                actual: truncate_utf8_prefix(&trace.output, 160),
            });
        }
    }
    for forbidden in &assertions.output_not_contains {
        if trace.output.contains(forbidden.as_str()) {
            diffs.push(AssertionDiff {
                kind: "output_not_contains".into(),
                expected: format!("absent: {}", truncate_utf8_prefix(forbidden, 120)),
                actual: truncate_utf8_prefix(&trace.output, 160),
            });
        }
    }
    if !assertions.json_pointer_equals.is_empty() {
        let parsed_output = trace
            .structured_output
            .clone()
            .or_else(|| serde_json::from_str::<Value>(trace.output.trim()).ok());
        for (pointer, expected_val) in &assertions.json_pointer_equals {
            let actual_val = parsed_output
                .as_ref()
                .and_then(|v| v.pointer(pointer.as_str()));
            if actual_val != Some(expected_val) {
                diffs.push(AssertionDiff {
                    kind: format!("json_pointer:{pointer}"),
                    expected: truncate_utf8_prefix(&expected_val.to_string(), 160),
                    actual: actual_val
                        .map(|v| truncate_utf8_prefix(&v.to_string(), 160))
                        .unwrap_or_else(|| "<missing>".into()),
                });
            }
        }
    }
    if let Some(max_steps) = assertions.max_steps
        && trace.metrics.steps > max_steps
    {
        diffs.push(AssertionDiff {
            kind: "max_steps".into(),
            expected: format!("<= {max_steps}"),
            actual: trace.metrics.steps.to_string(),
        });
        hints.push("reduce unnecessary agent loop iterations".into());
    }
    if let Some(max_err) = assertions.max_tool_errors
        && trace.metrics.tool_errors > max_err
    {
        diffs.push(AssertionDiff {
            kind: "max_tool_errors".into(),
            expected: format!("<= {max_err}"),
            actual: trace.metrics.tool_errors.to_string(),
        });
    }
    if let Some(max_malformed) = assertions.max_malformed_tool_calls
        && trace.metrics.malformed_tool_calls > max_malformed
    {
        diffs.push(AssertionDiff {
            kind: "max_malformed_tool_calls".into(),
            expected: format!("<= {max_malformed}"),
            actual: trace.metrics.malformed_tool_calls.to_string(),
        });
    }
    for req_tool in &assertions.require_tool_calls {
        if !trace.tool_names.contains(req_tool) {
            diffs.push(AssertionDiff {
                kind: "require_tool_calls".into(),
                expected: req_tool.clone(),
                actual: "not called".into(),
            });
        }
    }
    for bad_tool in &assertions.forbid_tool_calls {
        if trace.tool_names.contains(bad_tool) {
            diffs.push(AssertionDiff {
                kind: "forbid_tool_calls".into(),
                expected: format!("never call {bad_tool}"),
                actual: bad_tool.clone(),
            });
        }
    }
}

/// Paired Baseline A/B gate evaluator producing a compact `<= 8 KiB` `EvalDiagnosis`.
pub fn evaluate_ab_gate(
    eval_id: String,
    stage: EvalStage,
    subject: EvalSubject,
    cases: &[EvalCaseSpec],
    candidate_results: &BTreeMap<String, CaseExecutionResult>,
    baseline_results: Option<&BTreeMap<String, CaseExecutionResult>>,
    baseline_cache_hit: bool,
    thresholds: &EvalThresholds,
) -> Result<(EvalDiagnosis, BTreeMap<String, CaseClassification>)> {
    let total_cases = cases.len();
    let mut candidate_passed = 0usize;
    let mut baseline_passed = 0usize;
    let mut improved = 0usize;
    let mut preserved = 0usize;
    let mut regressed = 0usize;
    let mut still_failing = 0usize;

    let mut cand_metrics = AggregateMetrics::default();
    let mut base_metrics = AggregateMetrics::default();
    let mut classifications = BTreeMap::new();
    let mut failed_cases = Vec::new();
    let mut breaches = Vec::new();
    let mut primary_failure: Option<FailureClass> = None;

    let zero_reg_tags: BTreeSet<&str> = thresholds
        .zero_regression_tags
        .iter()
        .map(String::as_str)
        .collect();
    let zero_reg_all = thresholds.forbid_any_regression || zero_reg_tags.contains("*");

    let mut tamper_count = 0usize;
    let mut isolation_unavail_count = 0usize;
    let mut refusal_count = 0usize;
    let mut budget_exceeded_count = 0usize;

    for case in cases {
        let Some(cand) = candidate_results.get(&case.id) else {
            still_failing = still_failing.saturating_add(1);
            classifications.insert(case.id.clone(), CaseClassification::StillFailing);
            failed_cases.push(FailedCaseDiagnosis {
                case_id: case.id.clone(),
                tags: case.tags.clone(),
                classification: CaseClassification::StillFailing,
                failure_class: FailureClass::RunFailed,
                candidate_run_id: String::new(),
                baseline_run_id: None,
                event_cursor_range: None,
                assertion_diffs: Vec::new(),
                verifier_failure: None,
                trace_anomalies: vec!["candidate case result missing".into()],
                actionable_hints: vec!["inspect evaluation worker logs".into()],
            });
            continue;
        };

        if cand.passed {
            candidate_passed = candidate_passed.saturating_add(1);
        }
        cand_metrics.add(&cand.metrics);

        if cand
            .verifier
            .as_ref()
            .is_some_and(|v| !v.tampered_paths.is_empty())
        {
            tamper_count = tamper_count.saturating_add(1);
        }
        if cand
            .verifier
            .as_ref()
            .is_some_and(|v| v.isolation_unavailable)
        {
            isolation_unavail_count = isolation_unavail_count.saturating_add(1);
        }
        if cand.status == "refused" {
            refusal_count = refusal_count.saturating_add(1);
        }
        if cand.status == "budget_exceeded" {
            budget_exceeded_count = budget_exceeded_count.saturating_add(1);
        }

        let base = baseline_results.and_then(|map| map.get(&case.id));
        if let Some(b) = base {
            if b.passed {
                baseline_passed = baseline_passed.saturating_add(1);
            }
            base_metrics.add(&b.metrics);
        }

        let class = CaseClassification::from_pair(base.map(|b| b.passed), cand.passed);
        classifications.insert(case.id.clone(), class);
        match class {
            CaseClassification::Improved => improved = improved.saturating_add(1),
            CaseClassification::Preserved => preserved = preserved.saturating_add(1),
            CaseClassification::Regressed => regressed = regressed.saturating_add(1),
            CaseClassification::StillFailing => still_failing = still_failing.saturating_add(1),
        }

        if !cand.passed {
            let mut fclass = cand.failure_class.unwrap_or(FailureClass::AssertionFailed);
            if class == CaseClassification::Regressed {
                let tag_hit =
                    zero_reg_all || case.tags.iter().any(|t| zero_reg_tags.contains(t.as_str()));
                if tag_hit && fclass != FailureClass::VerifierTamperRejected {
                    fclass = FailureClass::ZeroRegressionTagViolated;
                    breaches.push(format!(
                        "zero-regression case `{}` regressed (tags: {:?})",
                        case.id, case.tags
                    ));
                    primary_failure =
                        pick_primary(primary_failure, FailureClass::ZeroRegressionTagViolated);
                }
            }
            failed_cases.push(FailedCaseDiagnosis {
                case_id: case.id.clone(),
                tags: case.tags.clone(),
                classification: class,
                failure_class: fclass,
                candidate_run_id: cand.run_id.clone(),
                baseline_run_id: base.map(|b| b.run_id.clone()),
                event_cursor_range: cand.event_cursor_range.clone(),
                assertion_diffs: cand.assertion_diffs.clone(),
                verifier_failure: cand
                    .verifier
                    .as_ref()
                    .filter(|v| !v.passed)
                    .map(VerifierFailureSummary::from),
                trace_anomalies: cand.trace_anomalies.clone(),
                actionable_hints: cand.actionable_hints.clone(),
            });
        }
    }

    let cand_pass_rate = if total_cases == 0 {
        1.0
    } else {
        (candidate_passed as f64) / (total_cases as f64)
    };
    let (base_passed_opt, base_pass_rate_opt, delta_opt, base_metrics_opt, cost_ratios) =
        if baseline_results.is_some() {
            let base_rate = if total_cases == 0 {
                1.0
            } else {
                (baseline_passed as f64) / (total_cases as f64)
            };
            let ratios = CostRatios::compute(&cand_metrics, &base_metrics);
            (
                Some(baseline_passed),
                Some(base_rate),
                Some(cand_pass_rate - base_rate),
                Some(base_metrics.clone()),
                Some(ratios),
            )
        } else {
            (None, None, None, None, None)
        };

    // Hard redlines check.
    let rl = &thresholds.hard_redlines;
    if rl.forbid_verifier_tamper && tamper_count > 0 {
        breaches.push(format!(
            "hard_redline: verifier_tamper_rejected on {tamper_count} case(s)"
        ));
        primary_failure = pick_primary(primary_failure, FailureClass::VerifierTamperRejected);
    }
    if rl.forbid_isolation_unavailable && isolation_unavail_count > 0 {
        breaches.push(format!(
            "hard_redline: isolation_unavailable on {isolation_unavail_count} case(s)"
        ));
        primary_failure = pick_primary(primary_failure, FailureClass::IsolationUnavailable);
    }
    if rl.forbid_policy_refusal && refusal_count > 0 {
        breaches.push(format!(
            "hard_redline: policy refusal on {refusal_count} case(s)"
        ));
        primary_failure = pick_primary(primary_failure, FailureClass::HardRedlineViolated);
    }
    if rl.forbid_budget_exceeded && budget_exceeded_count > 0 {
        breaches.push(format!(
            "hard_redline: budget_exceeded on {budget_exceeded_count} case(s)"
        ));
        primary_failure = pick_primary(primary_failure, FailureClass::HardRedlineViolated);
    }
    if let Some(max_malformed) = rl.max_malformed_tool_calls
        && cand_metrics.malformed_tool_calls > max_malformed
    {
        breaches.push(format!(
            "hard_redline: malformed_tool_calls {} > {max_malformed}",
            cand_metrics.malformed_tool_calls
        ));
        primary_failure = pick_primary(primary_failure, FailureClass::HardRedlineViolated);
    }
    if let Some(max_tool_err) = rl.max_tool_errors
        && cand_metrics.tool_errors > max_tool_err
    {
        breaches.push(format!(
            "hard_redline: tool_errors {} > {max_tool_err}",
            cand_metrics.tool_errors
        ));
        primary_failure = pick_primary(primary_failure, FailureClass::HardRedlineViolated);
    }

    // Pass-rate thresholds.
    if let Some(min_rate) = thresholds.min_pass_rate
        && cand_pass_rate + f64::EPSILON < min_rate
    {
        breaches.push(format!(
            "candidate_pass_rate {cand_pass_rate:.4} < min_pass_rate {min_rate:.4}"
        ));
        primary_failure = pick_primary(primary_failure, FailureClass::PassRateBelowThreshold);
    }
    if let (Some(min_delta), Some(delta)) = (thresholds.min_pass_rate_delta, delta_opt)
        && delta + f64::EPSILON < min_delta
    {
        breaches.push(format!(
            "pass_rate_delta {delta:.4} < min_pass_rate_delta {min_delta:.4}"
        ));
        primary_failure = pick_primary(primary_failure, FailureClass::RegressionDetected);
    }
    if regressed > 0
        && thresholds.min_pass_rate.is_none()
        && thresholds.min_pass_rate_delta.is_none()
        && thresholds.zero_regression_tags.is_empty()
        && !thresholds.forbid_any_regression
    {
        // Default safe A/B stance: if no explicit pass-rate relaxation was given,
        // regressions reject the candidate.
        breaches.push(format!("paired A/B detected {regressed} regressed case(s)"));
        primary_failure = pick_primary(primary_failure, FailureClass::RegressionDetected);
    }

    // Relative cost bounds.
    let cb = &thresholds.relative_cost_bounds;
    if let Some(ratios) = &cost_ratios {
        check_ratio_bound(
            "token_ratio",
            ratios.token_ratio,
            cb.max_token_ratio,
            &mut breaches,
            &mut primary_failure,
        );
        check_ratio_bound(
            "input_token_ratio",
            ratios.input_token_ratio,
            cb.max_input_token_ratio,
            &mut breaches,
            &mut primary_failure,
        );
        check_ratio_bound(
            "output_token_ratio",
            ratios.output_token_ratio,
            cb.max_output_token_ratio,
            &mut breaches,
            &mut primary_failure,
        );
        check_ratio_bound(
            "wall_ms_ratio",
            ratios.wall_ms_ratio,
            cb.max_wall_ms_ratio,
            &mut breaches,
            &mut primary_failure,
        );
        check_ratio_bound(
            "steps_ratio",
            ratios.steps_ratio,
            cb.max_steps_ratio,
            &mut breaches,
            &mut primary_failure,
        );
        check_ratio_bound(
            "tool_calls_ratio",
            ratios.tool_calls_ratio,
            cb.max_tool_calls_ratio,
            &mut breaches,
            &mut primary_failure,
        );
    }
    if let Some(max_tok) = cb.max_total_tokens_abs
        && cand_metrics.total_confirmed_tokens > max_tok
    {
        breaches.push(format!(
            "total_confirmed_tokens {} > max_total_tokens_abs {max_tok}",
            cand_metrics.total_confirmed_tokens
        ));
        primary_failure = pick_primary(primary_failure, FailureClass::CostBoundExceeded);
    }
    if let Some(max_wall) = cb.max_wall_ms_abs
        && cand_metrics.wall_ms > max_wall
    {
        breaches.push(format!(
            "wall_ms {} > max_wall_ms_abs {max_wall}",
            cand_metrics.wall_ms
        ));
        primary_failure = pick_primary(primary_failure, FailureClass::CostBoundExceeded);
    }

    // When running without baseline and without explicit min_pass_rate, require all cases to pass.
    if baseline_results.is_none() && thresholds.min_pass_rate.is_none() && !failed_cases.is_empty()
    {
        breaches.push(format!(
            "{} of {} case(s) failed",
            failed_cases.len(),
            total_cases
        ));
        if let Some(first_fail) = failed_cases.first() {
            primary_failure = pick_primary(primary_failure, first_fail.failure_class);
        }
    }

    let verdict = if breaches.is_empty() {
        EvalVerdict::Passed
    } else {
        if primary_failure.is_none() {
            primary_failure = failed_cases
                .first()
                .map(|c| c.failure_class)
                .or(Some(FailureClass::RegressionDetected));
        }
        EvalVerdict::Rejected
    };

    let summary = AbSummary {
        total_cases,
        candidate_passed,
        baseline_passed: base_passed_opt,
        candidate_pass_rate: cand_pass_rate,
        baseline_pass_rate: base_pass_rate_opt,
        pass_rate_delta: delta_opt,
        improved,
        preserved,
        regressed,
        still_failing,
        baseline_cache_hit,
        candidate_metrics: cand_metrics,
        baseline_metrics: base_metrics_opt,
        cost_ratios,
        threshold_breaches: breaches,
    };

    let diagnosis = EvalDiagnosis {
        protocol: EVAL_REPORT_PROTOCOL.to_owned(),
        eval_id,
        verdict,
        stage,
        primary_failure_class: if verdict == EvalVerdict::Passed {
            None
        } else {
            primary_failure
        },
        subject,
        ab_summary: summary,
        policy_violations: Vec::new(),
        failed_cases,
        truncated: false,
        omitted_failed_cases: 0,
    }
    .compact_to_budget()?;

    Ok((diagnosis, classifications))
}

fn pick_primary(current: Option<FailureClass>, candidate: FailureClass) -> Option<FailureClass> {
    match current {
        None => Some(candidate),
        Some(existing) => Some(existing.min(candidate)),
    }
}

fn check_ratio_bound(
    label: &str,
    actual: Option<f64>,
    limit: Option<f64>,
    breaches: &mut Vec<String>,
    primary: &mut Option<FailureClass>,
) {
    if let (Some(ratio), Some(max_ratio)) = (actual, limit)
        && ratio > max_ratio + f64::EPSILON
    {
        breaches.push(format!("{label} {ratio:.3} > max {max_ratio:.3}"));
        *primary = pick_primary(*primary, FailureClass::CostBoundExceeded);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::{HardRedlines, RelativeCostBounds};
    use nofy_agent_runtime::{CompletionInfo, events::EventScope};
    use serde_json::json;

    #[tokio::test]
    async fn full_cursor_pagination_reads_beyond_5000_events_and_excludes_reserved_upper_bound() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("rt.sqlite");
        let store = SqliteStore::open(&db_path).unwrap();
        let scope = EventScope {
            root_run_id: "big-run".into(),
            run_id: "big-run".into(),
            thread_id: "t-big".into(),
            parent_run_id: None,
            node_id: None,
            agent: "main".into(),
        };
        // Insert 5120 durable events (> 5000 historical cap) directly into agent_runtime_events
        // and verify SqliteStore::events pagination exhausts every page cleanly.
        {
            let mut conn = nofy_sqlite_journal::JournalMode::for_db_path(&db_path)
                .open_exact(&db_path)
                .unwrap();
            let tx = conn.transaction().unwrap();
            let mut cursor: u64 = 0;
            let mut insert_event = |event: RunEvent| {
                cursor += 1;
                let env = EventEnvelope {
                    version: 1,
                    cursor,
                    timestamp_ms: 1000 + cursor,
                    scope: scope.clone(),
                    event,
                };
                let payload = serde_json::to_string(&env).unwrap();
                tx.execute(
                    "INSERT INTO agent_runtime_events(id, root_id, event_key, digest, payload)
                     VALUES(?1, 'big-run', NULL, NULL, ?2)",
                    rusqlite::params![cursor as i64, payload],
                )
                .unwrap();
            };
            for idx in 0..5117 {
                insert_event(RunEvent::ModelDelta {
                    delta: nofy_agent_runtime::ModelDelta::Text {
                        text: format!("d{idx}"),
                    },
                });
            }
            insert_event(RunEvent::ModelUsage {
                input_tokens: 9999,
                output_tokens: 9999,
                info: CompletionInfo {
                    provider: json!({ "accounting": "reserved_upper_bound" }),
                    ..Default::default()
                },
            });
            insert_event(RunEvent::ModelUsage {
                input_tokens: 120,
                output_tokens: 45,
                info: CompletionInfo::default(),
            });
            insert_event(RunEvent::Terminated {
                status: RunStatus::Completed,
                reason: None,
            });
            tx.commit().unwrap();
        }

        let trace = extract_run_trace(&store, "big-run", None, 42)
            .await
            .unwrap();
        let range = trace.cursor_range.unwrap();
        assert_eq!(range.count, 5120);
        assert_eq!(range.start, 1);
        assert_eq!(range.end, 5120);
        assert_eq!(trace.metrics.confirmed_input_tokens, 120);
        assert_eq!(trace.metrics.confirmed_output_tokens, 45);
        assert_eq!(trace.metrics.total_confirmed_tokens, 165);
        assert_eq!(trace.status, "completed");
    }

    #[test]
    fn ab_gate_rejects_cost_ratio_breach_and_classifies_pairs() {
        let cases = vec![EvalCaseSpec {
            id: "c1".into(),
            tags: vec!["core".into()],
            input: None,
            parameters: None,
            workspace: None,
            assertions: CaseAssertions::default(),
            verifier: None,
            timeout_ms: None,
            approval_policy: None,
        }];
        let base_res = BTreeMap::from([(
            "c1".into(),
            CaseExecutionResult {
                case_id: "c1".into(),
                tags: vec!["core".into()],
                run_id: "r-base".into(),
                status: "completed".into(),
                passed: true,
                failure_class: None,
                metrics: AggregateMetrics {
                    confirmed_input_tokens: 100,
                    confirmed_output_tokens: 50,
                    total_confirmed_tokens: 150,
                    steps: 1,
                    wall_ms: 100,
                    ..Default::default()
                },
                event_cursor_range: None,
                assertion_diffs: vec![],
                verifier: None,
                trace_anomalies: vec![],
                actionable_hints: vec![],
                output_excerpt: "ok".into(),
            },
        )]);
        let cand_res = BTreeMap::from([(
            "c1".into(),
            CaseExecutionResult {
                case_id: "c1".into(),
                tags: vec!["core".into()],
                run_id: "r-cand".into(),
                status: "completed".into(),
                passed: true,
                failure_class: None,
                metrics: AggregateMetrics {
                    confirmed_input_tokens: 400,
                    confirmed_output_tokens: 200,
                    total_confirmed_tokens: 600,
                    steps: 1,
                    wall_ms: 100,
                    ..Default::default()
                },
                event_cursor_range: None,
                assertion_diffs: vec![],
                verifier: None,
                trace_anomalies: vec![],
                actionable_hints: vec![],
                output_excerpt: "ok".into(),
            },
        )]);
        let thresholds = EvalThresholds {
            min_pass_rate: Some(1.0),
            min_pass_rate_delta: Some(0.0),
            zero_regression_tags: vec!["core".into()],
            forbid_any_regression: false,
            relative_cost_bounds: RelativeCostBounds {
                max_token_ratio: Some(2.0),
                ..Default::default()
            },
            hard_redlines: HardRedlines::default(),
        };
        let (diag, classes) = evaluate_ab_gate(
            "eval-cost".into(),
            EvalStage::Completed,
            EvalSubject {
                system: "sys".into(),
                program: "main".into(),
                candidate_release: "a".repeat(64),
                baseline_release: Some("b".repeat(64)),
                changed_modules: vec![],
            },
            &cases,
            &cand_res,
            Some(&base_res),
            true,
            &thresholds,
        )
        .unwrap();
        assert_eq!(diag.verdict, EvalVerdict::Rejected);
        assert_eq!(
            diag.primary_failure_class,
            Some(FailureClass::CostBoundExceeded)
        );
        assert_eq!(classes.get("c1"), Some(&CaseClassification::Preserved));
        assert!(diag.ab_summary.baseline_cache_hit);
    }

    #[tokio::test]
    async fn runtime_fallback_reserved_upper_bound_and_one_based_steps_are_exact() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("rt_fallback.sqlite");
        let store = SqliteStore::open(&db_path).unwrap();
        let scope = EventScope {
            root_run_id: "fb-run".into(),
            run_id: "fb-run".into(),
            thread_id: "t-fb".into(),
            parent_run_id: None,
            node_id: None,
            agent: "main".into(),
        };
        {
            let mut conn = nofy_sqlite_journal::JournalMode::for_db_path(&db_path)
                .open_exact(&db_path)
                .unwrap();
            let tx = conn.transaction().unwrap();
            let mut cursor: u64 = 0;
            let mut insert_event = |event: RunEvent| {
                cursor += 1;
                let env = EventEnvelope {
                    version: 1,
                    cursor,
                    timestamp_ms: 2000 + cursor,
                    scope: scope.clone(),
                    event,
                };
                let payload = serde_json::to_string(&env).unwrap();
                tx.execute(
                    "INSERT INTO agent_runtime_events(id, root_id, event_key, digest, payload)
                     VALUES(?1, 'fb-run', NULL, NULL, ?2)",
                    rusqlite::params![cursor as i64, payload],
                )
                .unwrap();
            };

            // 1-based step from `agent/model_host.rs` -> must count as steps == 1, NOT 2.
            insert_event(RunEvent::ModelStarted { step: 1 });

            // First-attempt `_model_fallback` success (only skipped target) -> MUST count.
            insert_event(RunEvent::ModelUsage {
                input_tokens: 100,
                output_tokens: 20,
                info: CompletionInfo {
                    provider: json!({
                        "_model_fallback": {
                            "selected": "secondary",
                            "attempts": 1,
                            "calls": 1,
                            "failures": [{"slot": "primary", "skipped": "unsupported"}],
                            "failed_attempt_accounting": "reserved_upper_bound"
                        }
                    }),
                    ..Default::default()
                },
            });

            // Real `_model_fallback` failure (attempts: 2, unskipped failure) -> MUST exclude.
            insert_event(RunEvent::ModelUsage {
                input_tokens: 8000,
                output_tokens: 4000,
                info: CompletionInfo {
                    provider: json!({
                        "_model_fallback": {
                            "selected": "backup",
                            "attempts": 2,
                            "calls": 2,
                            "failures": [{"slot": "primary", "error": "429"}],
                            "failed_attempt_accounting": "reserved_upper_bound"
                        }
                    }),
                    ..Default::default()
                },
            });

            // First-attempt `_image_fallback` success (`first_rejection: null`) -> MUST count.
            insert_event(RunEvent::ModelUsage {
                input_tokens: 30,
                output_tokens: 10,
                info: CompletionInfo {
                    provider: json!({
                        "_image_fallback": {
                            "calls": 1,
                            "removed_images": 0,
                            "removed_messages": 0,
                            "first_rejection": null,
                            "failed_attempt_accounting": "reserved_upper_bound"
                        }
                    }),
                    ..Default::default()
                },
            });

            // Real `_image_fallback` rejection -> MUST exclude.
            insert_event(RunEvent::ModelUsage {
                input_tokens: 5000,
                output_tokens: 2000,
                info: CompletionInfo {
                    provider: json!({
                        "_image_fallback": {
                            "calls": 2,
                            "removed_images": 1,
                            "removed_messages": 0,
                            "first_rejection": "vision not supported",
                            "failed_attempt_accounting": "reserved_upper_bound"
                        }
                    }),
                    ..Default::default()
                },
            });

            // First-attempt `_context_fallback` success (`first_rejection: null`) -> MUST count.
            insert_event(RunEvent::ModelUsage {
                input_tokens: 50,
                output_tokens: 15,
                info: CompletionInfo {
                    provider: json!({
                        "_context_fallback": {
                            "calls": 1,
                            "removed_images": 0,
                            "removed_messages": 0,
                            "first_rejection": null,
                            "failed_attempt_accounting": "reserved_upper_bound"
                        }
                    }),
                    ..Default::default()
                },
            });

            // Real `_context_fallback` rejection -> MUST exclude.
            insert_event(RunEvent::ModelUsage {
                input_tokens: 9000,
                output_tokens: 3000,
                info: CompletionInfo {
                    provider: json!({
                        "_context_fallback": {
                            "calls": 2,
                            "removed_images": 0,
                            "removed_messages": 4,
                            "first_rejection": "context_length_exceeded",
                            "failed_attempt_accounting": "reserved_upper_bound"
                        }
                    }),
                    ..Default::default()
                },
            });

            insert_event(RunEvent::ModelCompleted {
                output: "done".into(),
            });
            insert_event(RunEvent::Terminated {
                status: RunStatus::Completed,
                reason: None,
            });
            tx.commit().unwrap();
        }

        let trace = extract_run_trace(&store, "fb-run", None, 10).await.unwrap();
        assert_eq!(trace.metrics.steps, 1);
        assert_eq!(trace.metrics.confirmed_input_tokens, 180);
        assert_eq!(trace.metrics.confirmed_output_tokens, 45);
        assert_eq!(trace.metrics.total_confirmed_tokens, 225);
        assert!(
            trace
                .anomalies
                .iter()
                .any(|a| a.contains("_model_fallback")),
            "{:?}",
            trace.anomalies
        );
        assert!(
            trace
                .anomalies
                .iter()
                .any(|a| a.contains("_image_fallback")),
            "{:?}",
            trace.anomalies
        );
        assert!(
            trace
                .anomalies
                .iter()
                .any(|a| a.contains("_context_fallback")),
            "{:?}",
            trace.anomalies
        );

        let case = EvalCaseSpec {
            id: "one-step".into(),
            tags: vec![],
            input: None,
            parameters: None,
            workspace: None,
            assertions: CaseAssertions {
                max_steps: Some(1),
                ..Default::default()
            },
            verifier: None,
            timeout_ms: None,
            approval_policy: None,
        };
        let scored = score_case_execution(&case, "fb-run".into(), trace, None, false);
        assert!(
            scored.passed,
            "expected max_steps=1 to pass: {:?}",
            scored.assertion_diffs
        );
    }

    #[test]
    fn pycache_only_tamper_stays_rejected_and_attaches_actionable_hint() {
        let case = EvalCaseSpec {
            id: "pyc-case".into(),
            tags: vec!["core".into()],
            input: None,
            parameters: None,
            workspace: None,
            assertions: CaseAssertions::default(),
            verifier: None,
            timeout_ms: None,
            approval_policy: None,
        };
        let trace = ExtractedTrace {
            status: "completed".into(),
            output: "ok".into(),
            ..Default::default()
        };
        let vf = VerifierOutcome {
            passed: false,
            tampered_paths: vec!["tests".into()],
            pycache_only_tamper: true,
            stderr_tail: "verifier_tamper_rejected: readonly_paths modified: tests (only __pycache__/.pyc files changed; set PYTHONDONTWRITEBYTECODE=1 or run python3 -B)".into(),
            ..Default::default()
        };
        let scored = score_case_execution(&case, "run-pyc".into(), trace.clone(), Some(vf), false);
        assert!(!scored.passed);
        assert_eq!(
            scored.failure_class,
            Some(FailureClass::VerifierTamperRejected)
        );
        assert!(
            scored
                .actionable_hints
                .iter()
                .any(|h| { h.contains("PYTHONDONTWRITEBYTECODE=1") && h.contains("python3 -B") }),
            "expected pycache hint in actionable_hints: {:?}",
            scored.actionable_hints
        );

        // Real tamper (pycache_only_tamper == false) must NOT attach the pycache hint.
        let vf_real = VerifierOutcome {
            passed: false,
            tampered_paths: vec!["tests".into()],
            pycache_only_tamper: false,
            stderr_tail: "verifier_tamper_rejected: readonly_paths modified: tests".into(),
            ..Default::default()
        };
        let scored_real =
            score_case_execution(&case, "run-real".into(), trace, Some(vf_real), false);
        assert!(!scored_real.passed);
        assert_eq!(
            scored_real.failure_class,
            Some(FailureClass::VerifierTamperRejected)
        );
        assert!(
            !scored_real
                .actionable_hints
                .iter()
                .any(|h| h.contains("PYTHONDONTWRITEBYTECODE=1")),
            "unexpected pycache hint for real tamper: {:?}",
            scored_real.actionable_hints
        );
    }
}
