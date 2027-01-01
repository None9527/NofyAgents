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
    events::{EventEnvelope, EventHistoryReader, RunEvent, RunStatus, read_history_page},
    history::ExecutionRecord,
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
    pub last_event_ms: Option<u64>,
    pub root_evidence_digest: Option<String>,
    pub usage_evidence_complete: bool,
    pub model_start_count: Option<u64>,
    pub model_usage_event_count: Option<u64>,
    #[doc(hidden)]
    pub confirmed_usage_receipts: u64,
    #[doc(hidden)]
    pub usage_incomplete: bool,
    #[doc(hidden)]
    pub model_start_steps: BTreeSet<(String, usize)>,
    #[doc(hidden)]
    pub confirmed_model_attempts: BTreeMap<(String, String, u64), BTreeSet<u64>>,
    #[doc(hidden)]
    pub legacy_usage_by_run: BTreeMap<String, u64>,
    pub model_completed_runs: BTreeSet<String>,
    #[doc(hidden)]
    pub workflow_node_facts: Vec<EventEnvelope>,
    pub workflow_handoff_evidence: Option<crate::WorkflowHandoffEvidence>,
    pub direct_result_evidence: Option<crate::DirectResultEvidence>,
    pub model_overlap_evidence: Option<crate::model_overlap::ModelOverlapEvidence>,
    pub model_failure_evidence: Option<crate::model_failure_evidence::ModelFailureEvidence>,
    pub budget_stop_evidence: Option<crate::budget_stop_evidence::BudgetStopEvidence>,

    pub tool_names: BTreeSet<String>,
    pub successful_tools: BTreeSet<String>,
    pub successful_root_tools: BTreeSet<String>,
    pub attached_exchange_errors: Option<Vec<String>>,
    pub read_fallback_passed: Option<bool>,
    pub anomalies: Vec<String>,
    pub error_message: Option<String>,
    pub upstream_fault: bool,
    pub semantic_stall: bool,
}

impl ExtractedTrace {
    fn has_complete_model_usage(&self) -> bool {
        if self.usage_incomplete || self.model_start_steps.is_empty() {
            return false;
        }
        let mut starts = BTreeMap::<String, u64>::new();
        for (run, _) in &self.model_start_steps {
            *starts.entry(run.clone()).or_default() += 1;
        }
        let mut operations = BTreeMap::<(String, String), BTreeSet<u64>>::new();
        for ((run, operation, generation), attempts) in &self.confirmed_model_attempts {
            // A later confirmed retry does not cover a missing earlier
            // attempt. Repeated ModelStarted events after recovery are not
            // separate physical charges.
            if attempts.first() != Some(&1)
                || attempts.last().copied() != Some(attempts.len() as u64)
            {
                return false;
            }
            operations
                .entry((run.clone(), operation.clone()))
                .or_default()
                .insert(*generation);
        }
        let mut delivered = self.legacy_usage_by_run.clone();
        for ((run, _), generations) in operations {
            if generations.first() != Some(&0)
                || generations.last().copied() != Some(generations.len() as u64 - 1)
            {
                return false;
            }
            *delivered.entry(run).or_default() += 1;
        }
        delivered == starts
    }

    fn confirm_model_usage(&mut self, env: &EventEnvelope, provider: &Value) {
        if let Some(gov) = provider.get("governance") {
            let valid = (|| {
                let operation = gov.get("operation_id")?.as_str()?;
                let parsed: Value = serde_json::from_str(operation).ok()?;
                let parts = parsed.as_array()?;
                if parts.len() != 4
                    || parts.first()?.as_str() != Some("model")
                    || parts.get(1)?.as_str() != Some(&env.scope.thread_id)
                    || parts.get(2)?.as_str() != Some(&env.scope.run_id)
                    || parts.get(3)?.as_u64().is_none_or(|n| n == 0)
                {
                    return None;
                }
                let attempt = gov.get("attempts")?.as_u64()?;
                let generation = gov
                    .get("user_retry_generation")
                    .map_or(Some(0), Value::as_u64)?;
                (attempt > 0).then_some((operation.to_owned(), generation, attempt))
            })();
            let Some((operation, generation, attempt)) = valid else {
                self.usage_incomplete = true;
                return;
            };
            if !self
                .confirmed_model_attempts
                .entry((env.scope.run_id.clone(), operation, generation))
                .or_default()
                .insert(attempt)
            {
                self.usage_incomplete = true;
            }
        } else {
            *self
                .legacy_usage_by_run
                .entry(env.scope.run_id.clone())
                .or_default() += 1;
        }
    }
}

/// Paginate committed root history to complete exhaustion and
/// combine with `ExecutionRecord` to extract exact confirmed metrics.
pub async fn extract_run_trace(
    store: &dyn EventHistoryReader,
    run_id: &str,
    execution: Option<&ExecutionRecord>,
    measured_wall_ms: u64,
) -> Result<ExtractedTrace> {
    extract_run_trace_with_evidence(store, run_id, execution, measured_wall_ms, false).await
}

pub async fn extract_run_trace_with_evidence(
    store: &dyn EventHistoryReader,
    run_id: &str,
    execution: Option<&ExecutionRecord>,
    measured_wall_ms: u64,
    preserve_evidence: bool,
) -> Result<ExtractedTrace> {
    use sha2::{Digest, Sha256};
    let mut evidence = preserve_evidence.then(|| {
        let mut hash = Sha256::new();
        hash.update(b"nofy-case-root-evidence/v1");
        hash
    });
    let mut trace = ExtractedTrace {
        model_usage_event_count: Some(0),
        ..Default::default()
    };
    let mut overlap = preserve_evidence.then(crate::model_overlap::ModelOverlapTracker::default);
    let mut direct_result = preserve_evidence.then(crate::direct_result::Tracker::default);
    let mut failures = preserve_evidence.then(crate::model_failure_evidence::Tracker::default);
    let mut budget_stops = preserve_evidence.then(crate::budget_stop_evidence::Tracker::default);
    let observe_handoff = preserve_evidence
        && execution.is_some_and(|e| {
            crate::workflow_handoff::eligible_snapshot(e)
                || crate::workflow_handoff::eligible_fan_in(e)
        });
    let mut after: u64 = 0;
    let mut first_ts: Option<u64> = None;
    let mut last_ts: Option<u64> = None;
    let mut first_cursor: Option<u64> = None;
    let mut last_cursor: u64 = 0;
    let mut total_events: u64 = 0;
    let mut model_started_count: u64 = 0;
    let mut max_step_seen: u64 = 0;
    let mut malformed_from_events: u64 = 0;
    let mut pending_tools = BTreeMap::new();

    loop {
        let page = read_history_page(store, run_id, after, EVENT_PAGE_SIZE).await?;
        if page.is_empty() {
            break;
        }
        let page_len = page.len();
        for env in &page {
            if let Some(hash) = &mut evidence {
                hash.update(nofy_agent_runtime::system::content_digest(env)?.as_bytes());
            }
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

            // Exact direct handoff or two-input fan-in shapes only. Retain
            // at most nine facts (the ninth proves noncanonical repetition);
            // never persist raw task/plan/output values in the projection.
            if observe_handoff
                && trace.workflow_node_facts.len() < 9
                && env.scope.run_id == run_id
                && matches!(&env.event, RunEvent::Workflow{name,..} if name=="node_start" || name=="node_end")
            {
                trace.workflow_node_facts.push(env.clone());
            }
            if let Some(tracker) = &mut overlap {
                tracker.observe(env);
            }
            if let Some(tracker) = &mut direct_result {
                tracker.observe(env);
            }
            if let Some(tracker) = &mut failures {
                tracker.observe(env);
            }
            if let Some(tracker) = &mut budget_stops {
                tracker.observe(env);
            }
            observe_event(
                env,
                &mut trace,
                &mut model_started_count,
                &mut max_step_seen,
                &mut malformed_from_events,
                &mut pending_tools,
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
        trace.status.clone_from(&exec.status);
        trace.error_message.clone_from(&exec.error);
        if let Some(outcome) = &exec.outcome {
            let state = outcome_state(outcome);
            // The root receipt owns the answer, including an intentionally empty result.
            trace.output = match outcome {
                RunOutcome::Completed { output, .. } => output.clone(),
                _ => state.output.clone(),
            };
            trace
                .structured_output
                .clone_from(&state.completion_info.structured_output);
            trace.refusal.clone_from(&state.completion_info.refusal);
            max_step_seen = max_step_seen.max(state.steps as u64);
            if let Some(reason) = state.recipe_progress.halt_reason() {
                trace.anomalies.push(format!(
                    "recipe halted: {}",
                    truncate_utf8_prefix(reason, 256)
                ));
            }
            malformed_from_state = count_malformed_tool_messages(&state.messages);
        }
    }

    trace.model_start_count = Some(model_started_count);
    trace.usage_evidence_complete = trace.has_complete_model_usage();
    trace.metrics.steps = model_started_count.max(max_step_seen);
    trace.metrics.malformed_tool_calls = malformed_from_events.max(malformed_from_state);
    trace.metrics.total_confirmed_tokens = trace
        .metrics
        .confirmed_input_tokens
        .saturating_add(trace.metrics.confirmed_output_tokens);

    trace.last_event_ms = last_ts;
    if let Some(mut hash) = evidence {
        hash.update(nofy_agent_runtime::system::content_digest(&execution)?.as_bytes());
        trace.root_evidence_digest = Some(format!("{:x}", hash.finalize()));
    }
    if let (Some(tracker), Some(root_digest), Some(outcome)) = (
        direct_result,
        trace.root_evidence_digest.as_deref(),
        execution.and_then(|e| e.outcome.as_ref()),
    ) {
        trace.direct_result_evidence = tracker.finish(run_id, root_digest, outcome);
    }
    if let (Some(tracker), Some(root_digest)) = (overlap, trace.root_evidence_digest.as_deref()) {
        trace.model_overlap_evidence = tracker.finish(root_digest);
    }
    if let (Some(tracker), Some(digest)) = (failures, trace.root_evidence_digest.as_deref()) {
        trace.model_failure_evidence = Some(tracker.finish(digest));
    }
    if let (Some(tracker), Some(digest)) = (budget_stops, trace.root_evidence_digest.as_deref()) {
        trace.budget_stop_evidence = tracker.finish(digest);
    }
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
    pending_tools: &mut BTreeMap<(String, String), String>,
) {
    let is_root = env.scope.run_id == env.scope.root_run_id;
    match &env.event {
        RunEvent::ModelStarted { step } => {
            *model_started_count = model_started_count.saturating_add(1);
            trace
                .model_start_steps
                .insert((env.scope.run_id.clone(), *step));
            *max_step_seen = (*max_step_seen).max(*step as u64);
        }
        RunEvent::ModelCompleted { output } => {
            trace.model_completed_runs.insert(env.scope.run_id.clone());
            if is_root {
                trace.output = output.clone();
            }
        }
        RunEvent::ModelUsage {
            input_tokens,
            output_tokens,
            info,
        } => {
            if let Some(count) = &mut trace.model_usage_event_count {
                *count = count.saturating_add(1);
            }
            if info
                .provider
                .get("_nofy_physical_usage")
                .and_then(|v| v.get("unknown_requests"))
                .and_then(Value::as_u64)
                .is_some_and(|n| n > 0)
            {
                trace.usage_incomplete = true;
                trace
                    .anomalies
                    .push("physical provider usage partially unknown".into());
            }
            // Strictly exclude unconfirmed `reserved_upper_bound` reservations.
            match classify_fallback_usage(&info.provider) {
                FallbackUsageHandling::Confirmed => {
                    if *input_tokens == 0 && *output_tokens == 0 {
                        trace.usage_incomplete = true;
                    }
                    if info.provider.get("purpose").and_then(Value::as_str)
                        != Some("context_compaction")
                    {
                        trace.confirmed_usage_receipts =
                            trace.confirmed_usage_receipts.saturating_add(1);
                        trace.confirm_model_usage(env, &info.provider);
                    }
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
                    trace.usage_incomplete = true;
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
                    trace.usage_incomplete = true;
                    trace.anomalies.push(format!(
                        "excluded unseparated {source} reserved_upper_bound usage from confirmed tokens"
                    ));
                }
            }
            if is_root {
                trace.structured_output.clone_from(&info.structured_output);
                trace.refusal.clone_from(&info.refusal);
            }
        }
        RunEvent::ToolStarted { call } => {
            trace.metrics.tool_calls = trace.metrics.tool_calls.saturating_add(1);
            trace.tool_names.insert(call.name.clone());
            pending_tools.insert(
                (env.scope.run_id.clone(), call.id.clone()),
                call.name.clone(),
            );
        }
        RunEvent::ToolResumed { call } => {
            trace.tool_names.insert(call.name.clone());
            pending_tools.insert(
                (env.scope.run_id.clone(), call.id.clone()),
                call.name.clone(),
            );
        }
        RunEvent::ToolCompleted {
            call_id,
            result,
            is_error,
        } => {
            let value = result.get("value");
            let operation_failed = value.is_some_and(|v| {
                v.get("ok") == Some(&Value::Bool(false))
                    && v.get("error").is_some_and(Value::is_object)
            });
            if let Some(name) = pending_tools.remove(&(env.scope.run_id.clone(), call_id.clone()))
                && !is_error
                && !operation_failed
                && value.is_some()
                && result.get("tool_id").and_then(Value::as_str) == Some(&name)
            {
                if is_root {
                    trace.successful_root_tools.insert(name.clone());
                }
                trace.successful_tools.insert(name);
            }
            if *is_error || operation_failed {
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
        RunEvent::Terminated { status, reason } if is_root => {
            trace.status = run_status_str(status).to_owned();
            trace.upstream_fault = matches!(status, RunStatus::Failed | RunStatus::Paused)
                && reason.as_ref().is_some_and(|reason| {
                    reason
                        .get("model_failure")
                        .or_else(|| reason.get("transport_failure"))
                        .is_some_and(upstream_request_fault)
                });
            trace.semantic_stall = *status == RunStatus::BudgetExceeded
                && reason
                    .as_ref()
                    .and_then(|r| r.get("budget_stop"))
                    .and_then(|r| {
                        serde_json::from_value::<nofy_agent_runtime::governance::BudgetStopReason>(
                            r.clone(),
                        )
                        .ok()
                    })
                    .is_some_and(|r| {
                        matches!(
                            &r,
                            nofy_agent_runtime::governance::BudgetStopReason::RecipeStalled { .. }
                        ) && r.is_valid_evidence()
                    });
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

// Do not classify model semantic failures (length, malformed JSON, empty
// response, etc.) as an upstream request fault merely because the result
// failed. Only structured transport/HTTP boundaries are evidence here.
fn upstream_request_fault(value: &Value) -> bool {
    value
        .get("status")
        .and_then(Value::as_u64)
        .is_some_and(|s| (400..=599).contains(&s))
        || matches!(
            value.get("category").and_then(Value::as_str),
            Some("authentication" | "rate_limit" | "http" | "transport" | "timeout")
        )
}

enum FallbackUsageHandling {
    Confirmed,
    SubtractExplicit { reserved_in: u64, reserved_out: u64 },
    ExcludeUnseparated(&'static str),
}

fn classify_fallback_usage(provider: &Value) -> FallbackUsageHandling {
    if provider
        .pointer("/_nofy_physical_usage/receipt_coverage_complete")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return FallbackUsageHandling::Confirmed;
    }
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
            failure_class = Some(if trace.upstream_fault {
                FailureClass::UpstreamRequestFault
            } else if trace.semantic_stall {
                FailureClass::AgentSemanticStall
            } else {
                FailureClass::RunFailed
            });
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

    if trace.model_failure_evidence.as_ref().is_some_and(|proof| {
        proof.receipts.iter().any(|row| {
            row.category == "protocol" && row.code.as_deref() == Some("completion_length")
        })
    }) {
        hints.push("provider output limit prevented an admissible completion; reduce per-step output or emit one smaller complete tool call at a time".into());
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

    let missing_verifier = case.verifier.is_some()
        && verifier.as_ref().is_none_or(|v| {
            !v.isolation_unavailable
                && v.tampered_paths.is_empty()
                && v.exit_code.is_none()
                && v.signal.is_none()
        });
    if !timed_out && missing_verifier {
        failure_class.get_or_insert(FailureClass::VerifierFailed);
        hints.push("required sandbox verifier has no process exit receipt".into());
    }
    if failure_class.is_none() && !diffs.is_empty() {
        failure_class = Some(FailureClass::AssertionFailed);
    }

    let tool_diff = |d: &AssertionDiff| {
        matches!(
            d.kind.as_str(),
            "require_tool_calls"
                | "forbid_tool_calls"
                | "attached_exchange"
                | "read_fallback"
                | "max_tool_errors"
                | "max_malformed_tool_calls"
                | "min_distinct_model_runs"
        )
    };
    let a = &case.assertions;
    let tool_contract_passed = (!a.require_tool_calls.is_empty()
        || !a.forbid_tool_calls.is_empty()
        || a.attached_exchange.is_some()
        || a.read_fallback.is_some()
        || a.max_tool_errors.is_some()
        || a.max_malformed_tool_calls.is_some()
        || a.min_distinct_model_runs.is_some())
    .then(|| !diffs.iter().any(tool_diff));
    let business_passed = if case.verifier.is_some() {
        verifier
            .as_ref()
            .filter(|v| !v.isolation_unavailable && (v.exit_code.is_some() || v.signal.is_some()))
            .map(|v| v.passed && v.tampered_paths.is_empty())
    } else {
        (!timed_out && !trace.upstream_fault)
            .then(|| !diffs.iter().any(|d| !tool_diff(d) && d.kind != "max_steps"))
    };
    let verifier_ok = verifier.as_ref().map_or(case.verifier.is_none(), |v| {
        v.passed && v.tampered_paths.is_empty() && !v.isolation_unavailable
    });
    let passed = !timed_out && diffs.is_empty() && verifier_ok && !missing_verifier;

    CaseExecutionResult {
        case_evidence: None,
        case_evidence_digest: trace.root_evidence_digest,
        case_workspace_identity: None,
        case_effective_release: None,
        usage_evidence_complete: trace.usage_evidence_complete,
        model_start_count: trace.model_start_count,
        model_usage_event_count: trace.model_usage_event_count,
        distinct_model_runs: Some(trace.model_completed_runs.len() as u64),
        workflow_handoff_evidence: trace.workflow_handoff_evidence,
        direct_result_evidence: trace.direct_result_evidence,
        model_overlap_evidence: trace.model_overlap_evidence,
        model_failure_evidence: trace.model_failure_evidence,
        budget_stop_evidence: trace.budget_stop_evidence,
        case_verifier_evidence: None,
        case_gate_observation: None,
        case_runtime_observation: None,
        native_case_budget_ceiling: None,
        timeout_workspace_files: BTreeMap::new(),
        scoring_version: crate::diagnosis::SCORING_VERSION,
        case_id: case.id.clone(),
        tags: case.tags.clone(),
        run_id,
        status: if timed_out {
            "timeout".into()
        } else {
            trace.status
        },
        passed,
        upstream_fault: trace.upstream_fault,
        semantic_stall: trace.semantic_stall,
        business_passed,
        tool_contract_passed,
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
    if let Some(min_runs) = assertions.min_distinct_model_runs
        && (trace.model_completed_runs.len() as u64) < min_runs
    {
        diffs.push(AssertionDiff {
            kind: "min_distinct_model_runs".into(),
            expected: format!(">= {min_runs}"),
            actual: trace.model_completed_runs.len().to_string(),
        });
        hints.push("verify workflow reaches distinct model-backed runs".into());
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
    let receipts = if assertions.attached_exchange.is_some() {
        &trace.successful_root_tools
    } else {
        &trace.successful_tools
    };
    for req_tool in &assertions.require_tool_calls {
        if !receipts.contains(req_tool) {
            diffs.push(AssertionDiff {
                kind: "require_tool_calls".into(),
                expected: req_tool.clone(),
                actual: "no successful call receipt".into(),
            });
        }
    }
    if let Some(contract) = &assertions.read_fallback
        && trace.read_fallback_passed != Some(true)
    {
        diffs.push(AssertionDiff {
            kind: "read_fallback".into(),
            expected: format!(
                "root read_file: ENOENT on {}, then successful read of {}",
                contract.missing_path, contract.fallback_path
            ),
            actual: "missing ordered file receipts".into(),
        });
    }
    if assertions.attached_exchange.is_some() {
        for error in trace
            .attached_exchange_errors
            .as_deref()
            .unwrap_or(&["missing exchange evidence".into()])
        {
            diffs.push(AssertionDiff {
                kind: "attached_exchange".into(),
                expected: "correlated successful attached receipts".into(),
                actual: error.clone(),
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
    let mut zero_regression_violations = 0usize;
    let mut still_failing = 0usize;
    let mut incomparable = 0usize;

    let mut cand_metrics = AggregateMetrics::default();
    let mut base_metrics = AggregateMetrics::default();
    let mut classifications = BTreeMap::new();
    let mut failed_cases = Vec::new();
    let mut breaches = Vec::new();
    let mut primary_failure: Option<FailureClass> = None;

    // Missing evidence is neither a successful case nor evidence of a
    // baseline failure. Terminal scoring requires the exact case set in
    // every required arm, even when a low pass threshold would otherwise
    // permit failures. Suppress relative statistics if either arm is partial.
    let complete = |arm: &BTreeMap<String, CaseExecutionResult>| {
        arm.len() == total_cases && cases.iter().all(|case| arm.contains_key(&case.id))
    };
    let candidate_complete = complete(candidate_results);
    // Guard reports also carry baseline *activation* identity for the
    // rollback receipt, but the guard suite intentionally tests only the
    // chosen candidate. It is not a paired comparison.
    let baseline_expected = baseline_results.is_some()
        || (stage != EvalStage::GuardCheck && subject.baseline_release.is_some());
    let baseline_complete = !baseline_expected || baseline_results.is_some_and(complete);
    if !candidate_complete {
        breaches.push("candidate case receipt set is incomplete or mismatched".into());
        primary_failure = pick_primary(primary_failure, FailureClass::RunFailed);
    }
    if !baseline_complete {
        breaches.push("baseline case receipt set is incomplete or mismatched".into());
        primary_failure = pick_primary(primary_failure, FailureClass::RunFailed);
    }

    // Independent candidate topology qualification is deliberately not a
    // shared per-case assertion: a correct one-Agent comparator passes the
    // same task criteria. Missing or mismatched proof rejects promotion
    // without rewriting either arm's task pass numerator.
    if let Some(requirement) = &thresholds.candidate_workflow_handoff {
        let missing = cases
            .iter()
            .filter(|case| {
                candidate_results.get(&case.id).is_none_or(|row| {
                    row.workflow_handoff_evidence.as_ref().is_none_or(|proof| {
                        !requirement.matches(
                            proof,
                            &row.run_id,
                            row.case_evidence_digest.as_deref(),
                        )
                    })
                })
            })
            .count();
        if missing > 0 {
            breaches.push(format!("candidate_workflow_handoff: {missing} of {total_cases} cases lack linked execution evidence"));
            primary_failure = pick_primary(primary_failure, FailureClass::HardRedlineViolated);
        }
    }

    if let Some(requirement) = &thresholds.candidate_direct_result {
        let eligible = cases
            .iter()
            .any(|c| c.tags.contains(&requirement.eligible_tag));
        let missing = cases
            .iter()
            .filter(|case| {
                candidate_results
                    .get(&case.id)
                    .is_none_or(|row| !requirement.matches(case, row, &subject.candidate_release))
            })
            .count();
        let bypass = cases
            .iter()
            .any(|c| c.tags.contains(&requirement.bypass_tag));
        if !eligible || (stage != EvalStage::GuardCheck && !bypass) || missing != 0 {
            breaches.push(format!("candidate_direct_result: {missing} of {total_cases} cases lack independent business or direct/bypass proof; eligible={eligible}, bypass={bypass}"));
            primary_failure = pick_primary(primary_failure, FailureClass::HardRedlineViolated);
        }
    }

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
                case_evidence: None,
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
        if cand.status == "budget_exceeded" && !cand.semantic_stall {
            budget_exceeded_count = budget_exceeded_count.saturating_add(1);
        }

        let base = baseline_results.and_then(|map| map.get(&case.id));
        if let Some(b) = base {
            if b.passed {
                baseline_passed = baseline_passed.saturating_add(1);
            }
            base_metrics.add(&b.metrics);
        }

        let class = CaseClassification::from_results(base, cand);
        classifications.insert(case.id.clone(), class);
        match class {
            CaseClassification::Improved => improved = improved.saturating_add(1),
            CaseClassification::Preserved => preserved = preserved.saturating_add(1),
            CaseClassification::Regressed => regressed = regressed.saturating_add(1),
            CaseClassification::StillFailing => still_failing = still_failing.saturating_add(1),
            CaseClassification::Incomparable => incomparable = incomparable.saturating_add(1),
        }

        if !cand.passed {
            let mut fclass = cand.failure_class.unwrap_or(FailureClass::AssertionFailed);
            if class == CaseClassification::Regressed {
                let tag_hit =
                    zero_reg_all || case.tags.iter().any(|t| zero_reg_tags.contains(t.as_str()));
                if tag_hit {
                    zero_regression_violations += 1;
                }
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
                case_evidence: cand.case_evidence.clone(),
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

    if incomparable > 0 {
        breaches.push(format!(
            "upstream_request_fault: {incomparable} case(s) cannot establish a quality comparison"
        ));
        primary_failure = pick_primary(primary_failure, FailureClass::UpstreamRequestFault);
    }
    let cand_pass_rate = if total_cases == 0 {
        1.0
    } else {
        (candidate_passed as f64) / (total_cases as f64)
    };
    let (base_passed_opt, base_pass_rate_opt, delta_opt, base_metrics_opt, cost_ratios) =
        if baseline_results.is_some()
            && candidate_complete
            && baseline_complete
            && incomparable == 0
        {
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
        && incomparable == 0
        && cand_pass_rate + f64::EPSILON < min_rate
    {
        breaches.push(format!(
            "candidate_pass_rate {cand_pass_rate:.4} < min_pass_rate {min_rate:.4}"
        ));
        primary_failure = pick_primary(primary_failure, FailureClass::PassRateBelowThreshold);
    }
    if incomparable == 0 && thresholds.min_pass_rate_delta.is_some() && delta_opt.is_none() {
        breaches.push("min_pass_rate_delta requires paired baseline results".into());
        primary_failure = pick_primary(primary_failure, FailureClass::RegressionDetected);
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

    if let Some(min_savings) = thresholds.min_token_savings_if_equal_pass
        && incomparable == 0
    {
        let paired = baseline_results.is_some()
            && baseline_complete
            && candidate_complete
            && incomparable == 0;
        let improved_pass = paired && regressed == 0 && candidate_passed > baseline_passed;
        let equal_pass = paired && regressed == 0 && candidate_passed == baseline_passed;
        let measured = baseline_results.is_some_and(|base| {
            cases.iter().all(|c| {
                base.get(&c.id).is_some_and(|v| v.usage_evidence_complete)
                    && candidate_results
                        .get(&c.id)
                        .is_some_and(|v| v.usage_evidence_complete)
            })
        });
        let cheaper = equal_pass
            && measured
            && cand_metrics.total_confirmed_tokens > 0
            && base_metrics.total_confirmed_tokens > 0
            && cost_ratios
                .as_ref()
                .and_then(|r| r.token_ratio)
                .is_some_and(|ratio| ratio <= 1.0 - min_savings + f64::EPSILON);
        if !improved_pass && !cheaper {
            breaches.push(format!("improvement requires a paired pass gain without regression or equal pass rate with at least {min_savings:.3} fully evidenced token savings"));
            primary_failure = pick_primary(primary_failure, FailureClass::CostBoundExceeded);
        }
    }

    // Relative cost bounds.
    let cb = &thresholds.relative_cost_bounds;
    if incomparable == 0 {
        let ratios = cost_ratios.clone().unwrap_or_default();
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
        zero_regression_violations,
        still_failing,
        incomparable,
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
        case_continuation_block: None,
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
    let Some(max_ratio) = limit else { return };
    match actual {
        Some(ratio) if ratio <= max_ratio + f64::EPSILON => return,
        Some(ratio) => breaches.push(format!("{label} {ratio:.3} > max {max_ratio:.3}")),
        None => breaches.push(format!(
            "{label} cannot satisfy max {max_ratio:.3}: missing or zero baseline"
        )),
    }
    *primary = pick_primary(*primary, FailureClass::CostBoundExceeded);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::{HardRedlines, RelativeCostBounds};
    use nofy_agent_runtime::{CompletionInfo, events::EventScope};
    use serde_json::json;

    #[test]
    fn usage_qualification_groups_exact_attempts_instead_of_counting_logical_starts() {
        let mut trace = ExtractedTrace::default();
        trace.model_start_steps.insert(("run".into(), 1));
        let key = ("run".to_owned(), "logical".to_owned(), 0);
        trace
            .confirmed_model_attempts
            .insert(key.clone(), [1, 2].into_iter().collect());
        assert!(
            trace.has_complete_model_usage(),
            "two proven attempts for one logical start"
        );
        trace
            .confirmed_model_attempts
            .get_mut(&key)
            .unwrap()
            .remove(&1);
        assert!(
            !trace.has_complete_model_usage(),
            "missing earlier provider usage"
        );
        trace
            .confirmed_model_attempts
            .get_mut(&key)
            .unwrap()
            .insert(1);
        trace.usage_incomplete = true;
        assert!(
            !trace.has_complete_model_usage(),
            "unknown physical observation cannot qualify"
        );
        trace.usage_incomplete = false;
        trace.model_start_steps.insert(("another-run".into(), 1));
        assert!(
            !trace.has_complete_model_usage(),
            "sibling receipt cannot substitute"
        );
    }

    #[test]
    fn structured_command_failure_is_an_error_even_when_dispatch_completed() {
        let mut trace = ExtractedTrace::default();
        let mut pending = BTreeMap::new();
        let (mut calls, mut steps, mut malformed) = (0, 0, 0);
        for (i, result) in [
            json!({"tool_id":"run_command","value":{"ok":false,"error":{"code":"spawn_failed","effect":"none","message":"Command did not start (errno 2)"}}}),
            json!({"tool_id":"other","value":{"ok":true,"result":{}}}),
            json!({"tool_id":"run_command"}),
            json!({"tool_id":"run_command","value":{"ok":true,"result":{"exit_code":0}}}),
        ].into_iter().enumerate() {
            for event in [
                json!({"type":"tool_started","call":{"id":"call","name":"run_command","arguments":{}}}),
                json!({"type":"tool_completed","call_id":"call","is_error":false,"result":result}),
            ] {
                let env = serde_json::from_value(json!({"version":1,"cursor":1,"timestamp_ms":1,
                    "scope":{"root_run_id":"root","run_id":"root","thread_id":"thread","parent_run_id":null,"node_id":null,"agent":"main"},"event":event})).unwrap();
                observe_event(&env,&mut trace,&mut calls,&mut steps,&mut malformed,&mut pending);
            }
            assert_eq!(trace.successful_root_tools.contains("run_command"),i==3);
            assert_eq!(trace.metrics.tool_errors, 1);
        }
    }

    #[tokio::test]
    async fn full_cursor_pagination_reads_beyond_5000_events_and_excludes_reserved_upper_bound() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("rt.sqlite");
        let store = nofy_agent_runtime::durable::SqliteStore::open(&db_path).unwrap();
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
    fn root_terminal_attribution_uses_structured_fault_not_message() {
        let mut trace = ExtractedTrace::default();
        let scope = EventScope {
            root_run_id: "root".into(),
            run_id: "root".into(),
            thread_id: "root".into(),
            parent_run_id: None,
            node_id: None,
            agent: "agent".into(),
        };
        let mut event = EventEnvelope {
            version: 1,
            cursor: 1,
            timestamp_ms: 0,
            scope,
            event: RunEvent::Terminated {
                status: RunStatus::Failed,
                reason: Some(json!({"error":"HTTP 503", "model_failure":{
                    "category":"http","status":503,"code":"http"
                }})),
            },
        };
        let mut starts = 0;
        let mut steps = 0;
        let mut malformed = 0;
        let mut pending = BTreeMap::new();
        let mut apply = |event: &EventEnvelope, trace: &mut ExtractedTrace| {
            observe_event(
                event,
                trace,
                &mut starts,
                &mut steps,
                &mut malformed,
                &mut pending,
            )
        };
        apply(&event, &mut trace);
        assert!(trace.upstream_fault);
        event.cursor += 1;
        event.event = RunEvent::Terminated {
            status: RunStatus::Failed,
            reason: Some(json!({"error":"HTTP 503 in model text","model_failure":{
                "category":"protocol","code":"completion_length"
            }})),
        };
        apply(&event, &mut trace);
        assert!(!trace.upstream_fault);
        event.event = RunEvent::Terminated {
            status: RunStatus::Paused,
            reason: Some(json!({"kind":"budget_uncertain","transport_failure":{
                "category":"transport","code":"timeout"
            }})),
        };
        apply(&event, &mut trace);
        assert!(trace.upstream_fault);
        event.event = RunEvent::Terminated {
            status: RunStatus::BudgetExceeded,
            reason: Some(json!({"budget_stop":{"kind":"recipe_stalled","cause":{
                "kind":"repeated_action","tool":"read_file","attempts":12
            }}})),
        };
        apply(&event, &mut trace);
        assert!(trace.semantic_stall);
        assert!(!trace.upstream_fault);
        event.event = RunEvent::Terminated {
            status: RunStatus::BudgetExceeded,
            reason: Some(
                json!({"budget_stop":{"kind":"agent_step_limit","steps":12,"max_steps":12}}),
            ),
        };
        apply(&event, &mut trace);
        assert!(!trace.semantic_stall);
        event.event = RunEvent::Terminated {
            status: RunStatus::Completed,
            reason: None,
        };
        apply(&event, &mut trace);
        assert!(!trace.upstream_fault);
    }

    #[test]
    fn upstream_fault_is_not_model_weakness_in_paired_gate() {
        assert!(upstream_request_fault(
            &json!({"category":"rate_limit","status":429})
        ));
        assert!(upstream_request_fault(
            &json!({"category":"http","status":503})
        ));
        assert!(upstream_request_fault(&json!({"category":"transport"})));
        assert!(!upstream_request_fault(
            &json!({"category":"protocol","code":"completion_length"})
        ));
        assert!(!upstream_request_fault(
            &json!({"category":"model_protocol","code":"empty_response"})
        ));
        let case = EvalCaseSpec {
            id: "case".into(),
            tags: vec![],
            input: None,
            parameters: None,
            workspace: None,
            assertions: Default::default(),
            verifier: None,
            timeout_ms: None,
            approval_policy: None,
        };
        let score = |status: &str, upstream_fault: bool, name: &str| {
            score_case_execution(
                &case,
                name.into(),
                ExtractedTrace {
                    status: status.into(),
                    upstream_fault,
                    ..Default::default()
                },
                None,
                false,
            )
        };
        let candidate = score("completed", false, "candidate");
        let baseline = score("failed", true, "baseline");
        assert_eq!(baseline.business_passed, None);
        assert_eq!(
            baseline.failure_class,
            Some(FailureClass::UpstreamRequestFault)
        );
        let candidates = BTreeMap::from([("case".into(), candidate)]);
        let baselines = BTreeMap::from([("case".into(), baseline)]);
        let subject = EvalSubject {
            system: "sys".into(),
            program: "main".into(),
            candidate_release: "a".repeat(64),
            baseline_release: Some("b".repeat(64)),
            changed_modules: vec![],
        };
        let threshold = EvalThresholds {
            min_pass_rate: Some(1.0),
            min_pass_rate_delta: Some(0.0),
            ..Default::default()
        };
        let (diag, classes) = evaluate_ab_gate(
            "upstream".into(),
            EvalStage::Completed,
            subject,
            &[case],
            &candidates,
            Some(&baselines),
            false,
            &threshold,
        )
        .unwrap();
        assert_eq!(diag.verdict, EvalVerdict::Rejected);
        assert_eq!(classes["case"], CaseClassification::Incomparable);
        assert_eq!(diag.ab_summary.incomparable, 1);
        assert_eq!(
            diag.primary_failure_class,
            Some(FailureClass::UpstreamRequestFault)
        );
        assert_eq!(diag.ab_summary.improved, 0);
        assert_eq!(diag.ab_summary.pass_rate_delta, None);
        assert_eq!(diag.ab_summary.cost_ratios, None);
        let mut actual_quality_failure = baselines["case"].clone();
        actual_quality_failure.upstream_fault = false;
        actual_quality_failure.failure_class = Some(FailureClass::AssertionFailed);
        assert_eq!(
            CaseClassification::from_results(Some(&actual_quality_failure), &candidates["case"]),
            CaseClassification::Improved
        );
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
                case_evidence: None,
                case_evidence_digest: None,
                case_workspace_identity: None,
                case_effective_release: None,
                usage_evidence_complete: false,
                model_start_count: None,
                model_usage_event_count: None,
                distinct_model_runs: None,
                workflow_handoff_evidence: None,
                direct_result_evidence: None,
                model_overlap_evidence: None,
                model_failure_evidence: None,
                budget_stop_evidence: None,
                case_verifier_evidence: None,
                case_gate_observation: None,
                case_runtime_observation: None,
                native_case_budget_ceiling: None,
                case_id: "c1".into(),
                tags: vec!["core".into()],
                timeout_workspace_files: BTreeMap::new(),
                scoring_version: crate::diagnosis::SCORING_VERSION,
                run_id: "r-base".into(),
                business_passed: Some(true),
                tool_contract_passed: None,
                status: "completed".into(),
                passed: true,
                upstream_fault: false,
                semantic_stall: false,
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
                case_evidence: None,
                case_evidence_digest: None,
                case_workspace_identity: None,
                case_effective_release: None,
                usage_evidence_complete: false,
                model_start_count: None,
                model_usage_event_count: None,
                distinct_model_runs: None,
                workflow_handoff_evidence: None,
                direct_result_evidence: None,
                model_overlap_evidence: None,
                model_failure_evidence: None,
                budget_stop_evidence: None,
                case_verifier_evidence: None,
                case_gate_observation: None,
                case_runtime_observation: None,
                native_case_budget_ceiling: None,
                case_id: "c1".into(),
                tags: vec!["core".into()],
                timeout_workspace_files: BTreeMap::new(),
                scoring_version: crate::diagnosis::SCORING_VERSION,
                run_id: "r-cand".into(),
                business_passed: Some(true),
                tool_contract_passed: None,
                status: "completed".into(),
                passed: true,
                upstream_fault: false,
                semantic_stall: false,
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
            min_token_savings_if_equal_pass: None,
            candidate_workflow_handoff: None,
            candidate_direct_result: None,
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
        let store = nofy_agent_runtime::durable::SqliteStore::open(&db_path).unwrap();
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

            let usage: Vec<RunEvent> =
                serde_json::from_str(include_str!("../tests/fixtures/fallback_usage.json"))
                    .unwrap();
            for event in usage {
                insert_event(event);
            }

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
