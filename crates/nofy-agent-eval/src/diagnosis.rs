//! Compact high-signal diagnosis pack (`nofy.eval_report/v1`, hard cap <= 8192 bytes).

use crate::{
    error::{EvalError, Result},
    spec::{DIAGNOSIS_MAX_BYTES, EVAL_REPORT_PROTOCOL},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvalVerdict {
    Running,
    Passed,
    Rejected,
    Aborted,
    Error,
}

impl EvalVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Passed => "passed",
            Self::Rejected => "rejected",
            Self::Aborted => "aborted",
            Self::Error => "error",
        }
    }

    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvalStage {
    Queued,
    PolicyCheck,
    Evaluating,
    GuardCheck,
    Completed,
}

impl EvalStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::PolicyCheck => "policy_check",
            Self::Evaluating => "evaluating",
            Self::GuardCheck => "guard_check",
            Self::Completed => "completed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    ChangePolicyViolation,
    VerifierTamperRejected,
    IsolationUnavailable,
    ZeroRegressionTagViolated,
    RegressionDetected,
    HardRedlineViolated,
    PassRateBelowThreshold,
    CostBoundExceeded,
    VerifierFailed,
    AssertionFailed,
    RunTimeout,
    UpstreamRequestFault,
    AgentSemanticStall,
    RunFailed,
    GuardCheckFailed,
    CaseContinuationBlocked,
}

impl FailureClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ChangePolicyViolation => "change_policy_violation",
            Self::VerifierTamperRejected => "verifier_tamper_rejected",
            Self::IsolationUnavailable => "isolation_unavailable",
            Self::ZeroRegressionTagViolated => "zero_regression_tag_violated",
            Self::RegressionDetected => "regression_detected",
            Self::HardRedlineViolated => "hard_redline_violated",
            Self::PassRateBelowThreshold => "pass_rate_below_threshold",
            Self::CostBoundExceeded => "cost_bound_exceeded",
            Self::VerifierFailed => "verifier_failed",
            Self::AssertionFailed => "assertion_failed",
            Self::RunTimeout => "run_timeout",
            Self::UpstreamRequestFault => "upstream_request_fault",
            Self::AgentSemanticStall => "agent_semantic_stall",
            Self::RunFailed => "run_failed",
            Self::GuardCheckFailed => "guard_check_failed",
            Self::CaseContinuationBlocked => "case_continuation_blocked",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseClassification {
    Improved,
    Preserved,
    Regressed,
    StillFailing,
    Incomparable,
}

impl CaseClassification {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Improved => "improved",
            Self::Preserved => "preserved",
            Self::Regressed => "regressed",
            Self::StillFailing => "still_failing",
            Self::Incomparable => "incomparable",
        }
    }

    pub fn from_results(
        baseline: Option<&CaseExecutionResult>,
        candidate: &CaseExecutionResult,
    ) -> Self {
        if (candidate.upstream_fault && !candidate.passed)
            || baseline.is_some_and(|row| row.upstream_fault && !row.passed)
        {
            Self::Incomparable
        } else {
            Self::from_pair(baseline.map(|row| row.passed), candidate.passed)
        }
    }

    pub fn from_pair(baseline_passed: Option<bool>, candidate_passed: bool) -> Self {
        match (baseline_passed, candidate_passed) {
            (Some(false), true) => Self::Improved,
            (Some(true), true) | (None, true) => Self::Preserved,
            (Some(true), false) => Self::Regressed,
            (Some(false), false) | (None, false) => Self::StillFailing,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CursorRange {
    pub start: u64,
    pub end: u64,
    pub count: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AggregateMetrics {
    pub confirmed_input_tokens: u64,
    pub confirmed_output_tokens: u64,
    pub total_confirmed_tokens: u64,
    pub steps: u64,
    pub tool_calls: u64,
    pub tool_errors: u64,
    pub malformed_tool_calls: u64,
    pub wall_ms: u64,
}

impl AggregateMetrics {
    pub fn add(&mut self, other: &Self) {
        self.confirmed_input_tokens = self
            .confirmed_input_tokens
            .saturating_add(other.confirmed_input_tokens);
        self.confirmed_output_tokens = self
            .confirmed_output_tokens
            .saturating_add(other.confirmed_output_tokens);
        self.total_confirmed_tokens = self
            .confirmed_input_tokens
            .saturating_add(self.confirmed_output_tokens);
        self.steps = self.steps.saturating_add(other.steps);
        self.tool_calls = self.tool_calls.saturating_add(other.tool_calls);
        self.tool_errors = self.tool_errors.saturating_add(other.tool_errors);
        self.malformed_tool_calls = self
            .malformed_tool_calls
            .saturating_add(other.malformed_tool_calls);
        self.wall_ms = self.wall_ms.saturating_add(other.wall_ms);
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct CostRatios {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_token_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_token_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wall_ms_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls_ratio: Option<f64>,
}

impl CostRatios {
    pub fn compute(candidate: &AggregateMetrics, baseline: &AggregateMetrics) -> Self {
        fn ratio(cand: u64, base: u64) -> Option<f64> {
            if base == 0 {
                if cand == 0 { Some(1.0) } else { None }
            } else {
                Some((cand as f64) / (base as f64))
            }
        }
        Self {
            token_ratio: ratio(
                candidate.total_confirmed_tokens,
                baseline.total_confirmed_tokens,
            ),
            input_token_ratio: ratio(
                candidate.confirmed_input_tokens,
                baseline.confirmed_input_tokens,
            ),
            output_token_ratio: ratio(
                candidate.confirmed_output_tokens,
                baseline.confirmed_output_tokens,
            ),
            wall_ms_ratio: ratio(candidate.wall_ms, baseline.wall_ms),
            steps_ratio: ratio(candidate.steps, baseline.steps),
            tool_calls_ratio: ratio(candidate.tool_calls, baseline.tool_calls),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct EvalSubject {
    pub system: String,
    pub program: String,
    pub candidate_release: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_release: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_modules: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct AbSummary {
    pub total_cases: usize,
    pub candidate_passed: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_passed: Option<usize>,
    pub candidate_pass_rate: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_pass_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pass_rate_delta: Option<f64>,
    pub improved: usize,
    pub preserved: usize,
    pub regressed: usize,
    #[serde(default)]
    pub zero_regression_violations: usize,
    pub still_failing: usize,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub incomparable: usize,
    #[serde(default, skip_serializing_if = "is_false")]
    pub baseline_cache_hit: bool,
    pub candidate_metrics: AggregateMetrics,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_metrics: Option<AggregateMetrics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_ratios: Option<CostRatios>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub threshold_breaches: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AssertionDiff {
    pub kind: String,
    pub expected: String,
    pub actual: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct VerifierOutcome {
    pub passed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_tests: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stderr_tail: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tampered_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub pycache_only_tamper: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub isolation_unavailable: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct VerifierFailureSummary {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tampered_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_tests: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stderr_tail: String,
}

impl From<&VerifierOutcome> for VerifierFailureSummary {
    fn from(outcome: &VerifierOutcome) -> Self {
        Self {
            exit_code: outcome.exit_code,
            signal: outcome.signal,
            tampered_paths: outcome.tampered_paths.clone(),
            failed_tests: outcome.failed_tests.clone(),
            score: outcome.score,
            stderr_tail: outcome.stderr_tail.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct FailedCaseDiagnosis {
    pub case_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub classification: CaseClassification,
    pub failure_class: FailureClass,
    pub candidate_run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_evidence: Option<crate::case_host::CaseEvidenceLocation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_cursor_range: Option<CursorRange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assertion_diffs: Vec<AssertionDiff>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verifier_failure: Option<VerifierFailureSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trace_anomalies: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actionable_hints: Vec<String>,
}

/// High-signal compact evaluation report guaranteed to serialize to <= 8192 bytes.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct EvalDiagnosis {
    pub protocol: String,
    pub eval_id: String,
    pub verdict: EvalVerdict,
    pub stage: EvalStage,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary_failure_class: Option<FailureClass>,
    pub subject: EvalSubject,
    /// An incomplete campaign is not a failed quality assertion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_continuation_block: Option<crate::CaseContinuationBlock>,
    pub ab_summary: AbSummary,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub policy_violations: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_cases: Vec<FailedCaseDiagnosis>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub omitted_failed_cases: usize,
}

impl EvalDiagnosis {
    pub fn pending(
        eval_id: String,
        stage: EvalStage,
        subject: EvalSubject,
        total_cases: usize,
    ) -> Self {
        Self {
            protocol: EVAL_REPORT_PROTOCOL.to_owned(),
            eval_id,
            verdict: EvalVerdict::Running,
            stage,
            primary_failure_class: None,
            subject,
            case_continuation_block: None,
            ab_summary: AbSummary {
                total_cases,
                ..AbSummary::default()
            },
            policy_violations: Vec::new(),
            failed_cases: Vec::new(),
            truncated: false,
            omitted_failed_cases: 0,
        }
    }

    /// Deterministically compact this diagnosis pack so its compact JSON encoding
    /// never exceeds [`DIAGNOSIS_MAX_BYTES`] (8192 bytes).
    pub fn compact_to_budget(mut self) -> Result<Self> {
        self.protocol = EVAL_REPORT_PROTOCOL.to_owned();
        // Prioritize regressions and tamper failures before still-failing cases.
        self.failed_cases.sort_by_key(|item| {
            let class_rank = match item.classification {
                CaseClassification::Regressed => 0u8,
                CaseClassification::Incomparable => 1,
                CaseClassification::StillFailing => 2,
                CaseClassification::Preserved => 3,
                CaseClassification::Improved => 4,
            };
            (class_rank, item.failure_class, item.case_id.clone())
        });

        if encoded_len(&self)? <= DIAGNOSIS_MAX_BYTES {
            return Ok(self);
        }

        // Pass 1: tighten per-case stderr tails progressively.
        for cap in [512usize, 256, 128, 64] {
            for case in &mut self.failed_cases {
                if let Some(vf) = &mut case.verifier_failure
                    && vf.stderr_tail.len() > cap
                {
                    vf.stderr_tail = truncate_utf8_tail(&vf.stderr_tail, cap);
                    self.truncated = true;
                }
            }
            if encoded_len(&self)? <= DIAGNOSIS_MAX_BYTES {
                return Ok(self);
            }
        }

        // Pass 2: cap per-case lists and string lengths.
        for case in &mut self.failed_cases {
            if case.assertion_diffs.len() > 3 {
                case.assertion_diffs.truncate(3);
                self.truncated = true;
            }
            for diff in &mut case.assertion_diffs {
                if diff.kind.len() > 64 {
                    diff.kind = truncate_utf8_prefix(&diff.kind, 64);
                    self.truncated = true;
                }
                if diff.expected.len() > 120 {
                    diff.expected = truncate_utf8_prefix(&diff.expected, 120);
                    self.truncated = true;
                }
                if diff.actual.len() > 120 {
                    diff.actual = truncate_utf8_prefix(&diff.actual, 120);
                    self.truncated = true;
                }
            }
            if case.trace_anomalies.len() > 3 {
                case.trace_anomalies.truncate(3);
                self.truncated = true;
            }
            for item in &mut case.trace_anomalies {
                if item.len() > 120 {
                    *item = truncate_utf8_prefix(item, 120);
                    self.truncated = true;
                }
            }
            if case.actionable_hints.len() > 2 {
                case.actionable_hints.truncate(2);
                self.truncated = true;
            }
            for hint in &mut case.actionable_hints {
                if hint.len() > 120 {
                    *hint = truncate_utf8_prefix(hint, 120);
                    self.truncated = true;
                }
            }
            if let Some(vf) = &mut case.verifier_failure {
                if vf.failed_tests.len() > 4 {
                    vf.failed_tests.truncate(4);
                    self.truncated = true;
                }
                for test_name in &mut vf.failed_tests {
                    if test_name.len() > 96 {
                        *test_name = truncate_utf8_prefix(test_name, 96);
                        self.truncated = true;
                    }
                }
                if vf.tampered_paths.len() > 8 {
                    vf.tampered_paths.truncate(8);
                    self.truncated = true;
                }
                for path in &mut vf.tampered_paths {
                    if path.len() > 96 {
                        *path = truncate_utf8_prefix(path, 96);
                        self.truncated = true;
                    }
                }
            }
        }
        if encoded_len(&self)? <= DIAGNOSIS_MAX_BYTES {
            return Ok(self);
        }

        // Pass 3: drop lowest-priority failed cases while counting omissions.
        while !self.failed_cases.is_empty() && encoded_len(&self)? > DIAGNOSIS_MAX_BYTES {
            self.failed_cases.pop();
            self.omitted_failed_cases = self.omitted_failed_cases.saturating_add(1);
            self.truncated = true;
        }
        if encoded_len(&self)? <= DIAGNOSIS_MAX_BYTES {
            return Ok(self);
        }

        // Pass 4: cap top-level subject/policy/breach lists as a final safety guarantee.
        trim_vec_strings(
            &mut self.subject.changed_modules,
            12,
            96,
            &mut self.truncated,
        );
        trim_vec_strings(&mut self.policy_violations, 8, 160, &mut self.truncated);
        trim_vec_strings(
            &mut self.ab_summary.threshold_breaches,
            8,
            160,
            &mut self.truncated,
        );
        while !self.subject.changed_modules.is_empty() && encoded_len(&self)? > DIAGNOSIS_MAX_BYTES
        {
            self.subject.changed_modules.pop();
            self.truncated = true;
        }
        while !self.policy_violations.is_empty() && encoded_len(&self)? > DIAGNOSIS_MAX_BYTES {
            self.policy_violations.pop();
            self.truncated = true;
        }
        while !self.ab_summary.threshold_breaches.is_empty()
            && encoded_len(&self)? > DIAGNOSIS_MAX_BYTES
        {
            self.ab_summary.threshold_breaches.pop();
            self.truncated = true;
        }

        Ok(self)
    }

    pub fn to_compact_json(&self) -> Result<String> {
        let bounded = self.clone().compact_to_budget()?;
        let encoded = serde_json::to_string(&bounded)
            .map_err(|e| EvalError::Storage(format!("serialize eval diagnosis: {e}")))?;
        if encoded.len() > DIAGNOSIS_MAX_BYTES {
            return Err(EvalError::Storage(
                "eval diagnosis exceeded 8192 byte hard ceiling after compaction".into(),
            ));
        }
        Ok(encoded)
    }
}

fn encoded_len(diagnosis: &EvalDiagnosis) -> Result<usize> {
    serde_json::to_vec(diagnosis)
        .map(|v| v.len())
        .map_err(|e| EvalError::Storage(format!("encode eval diagnosis: {e}")))
}

fn trim_vec_strings(
    items: &mut Vec<String>,
    max_items: usize,
    max_len: usize,
    truncated: &mut bool,
) {
    if items.len() > max_items {
        items.truncate(max_items);
        *truncated = true;
    }
    for item in items.iter_mut() {
        if item.len() > max_len {
            *item = truncate_utf8_prefix(item, max_len);
            *truncated = true;
        }
    }
}

pub fn truncate_utf8_prefix(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    text.get(..end).unwrap_or_default().to_owned()
}

pub fn truncate_utf8_tail(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut start = text.len().saturating_sub(max_bytes);
    while start < text.len() && !text.is_char_boundary(start) {
        start = start.saturating_add(1);
    }
    text.get(start..).unwrap_or_default().to_owned()
}

/// Version of the root-receipt and run-tree accounting rules used to score a case.
pub const SCORING_VERSION: u32 = 7;

/// Complete per-case evaluation result persisted in `eval_case_results` and `eval_baseline_cache`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CaseExecutionResult {
    #[serde(default)]
    pub scoring_version: u32,
    /// Point-in-time digests of inline fixture files after a deadline; independent of grading.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub timeout_workspace_files: std::collections::BTreeMap<String, String>,
    pub case_id: String,
    pub tags: Vec<String>,
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_evidence: Option<crate::case_host::CaseEvidenceLocation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_evidence_digest: Option<String>,
    /// Immutable fixture and effective directory binding of a retained case.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_workspace_identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_effective_release: Option<String>,
    /// True only when model starts have corresponding positive confirmed usage
    /// receipts and no reserved/unknown model usage was observed.
    #[serde(default)]
    pub usage_evidence_complete: bool,
    /// Count from the complete committed event trace; None on historical scores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_start_count: Option<u64>,
    /// Every committed usage event, including context compaction or zero counts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_usage_event_count: Option<u64>,
    /// Number of distinct runtime runs with model completion evidence; None for old reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distinct_model_runs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_handoff_evidence: Option<crate::WorkflowHandoffEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_result_evidence: Option<crate::DirectResultEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_overlap_evidence: Option<crate::model_overlap::ModelOverlapEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_failure_evidence: Option<crate::model_failure_evidence::ModelFailureEvidence>,
    /// Exact scope and cause of observed budget stops, not recovery authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_stop_evidence: Option<crate::budget_stop_evidence::BudgetStopEvidence>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_verifier_evidence: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_gate_observation: Option<crate::CaseGateObservation>,
    /// Native job disposition observed after joining the independent worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_runtime_observation: Option<crate::CaseRuntimeObservation>,
    /// Immutable provider-declared native ceiling, absent on legacy profiles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_case_budget_ceiling: Option<crate::NativeCaseBudgetCeiling>,
    pub status: String,
    pub passed: bool,
    /// A structured, terminal upstream request fault was observed. This is
    /// independent of business correctness and never proves provider billing.
    #[serde(default, skip_serializing_if = "is_false")]
    pub upstream_fault: bool,
    /// Compatibility lifecycle may be budget_exceeded, but the observed
    /// cause is semantic stagnation, not a resource-budget denial.
    #[serde(default, skip_serializing_if = "is_false")]
    pub semantic_stall: bool,
    /// None means the required business evidence was not obtained.
    #[serde(default)]
    pub business_passed: Option<bool>,
    /// None means the case has no tool requirements.
    #[serde(default)]
    pub tool_contract_passed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_class: Option<FailureClass>,
    pub metrics: AggregateMetrics,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_cursor_range: Option<CursorRange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assertion_diffs: Vec<AssertionDiff>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verifier: Option<VerifierOutcome>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trace_anomalies: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actionable_hints: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub output_excerpt: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnosis_compaction_enforces_8192_byte_hard_cap() {
        let mut failed_cases = Vec::new();
        for idx in 0..80 {
            failed_cases.push(FailedCaseDiagnosis {
                case_evidence: None,
                case_id: format!("case-{idx:03}"),
                tags: vec!["critical".into(), "regression".into()],
                classification: if idx % 2 == 0 {
                    CaseClassification::Regressed
                } else {
                    CaseClassification::StillFailing
                },
                failure_class: FailureClass::VerifierFailed,
                candidate_run_id: format!("eval-run-cand-{idx:03}"),
                baseline_run_id: Some(format!("eval-run-base-{idx:03}")),
                event_cursor_range: Some(CursorRange {
                    start: 1,
                    end: 6000,
                    count: 6000,
                }),
                assertion_diffs: vec![AssertionDiff {
                    kind: "output_contains".into(),
                    expected: "E".repeat(400),
                    actual: "A".repeat(400),
                }],
                verifier_failure: Some(VerifierFailureSummary {
                    exit_code: Some(1),
                    signal: None,
                    tampered_paths: vec![],
                    failed_tests: (0..10)
                        .map(|t| format!("test_long_name_{idx}_{t}"))
                        .collect(),
                    score: Some(0.0),
                    stderr_tail: "X".repeat(2048),
                }),
                trace_anomalies: vec!["anomaly ".repeat(40)],
                actionable_hints: vec!["hint ".repeat(40)],
            });
        }
        let diag = EvalDiagnosis {
            protocol: EVAL_REPORT_PROTOCOL.into(),
            eval_id: "eval-oversized".into(),
            verdict: EvalVerdict::Rejected,
            stage: EvalStage::Completed,
            primary_failure_class: Some(FailureClass::RegressionDetected),
            subject: EvalSubject {
                system: "demo".into(),
                program: "main".into(),
                candidate_release: "a".repeat(64),
                baseline_release: Some("b".repeat(64)),
                changed_modules: (0..100).map(|i| format!("module:long-name-{i}")).collect(),
            },
            case_continuation_block: None,
            ab_summary: AbSummary {
                total_cases: 80,
                candidate_passed: 0,
                baseline_passed: Some(40),
                candidate_pass_rate: 0.0,
                baseline_pass_rate: Some(0.5),
                pass_rate_delta: Some(-0.5),
                regressed: 40,
                still_failing: 40,
                threshold_breaches: vec!["breach".repeat(50)],
                ..AbSummary::default()
            },
            policy_violations: vec![],
            failed_cases,
            truncated: false,
            omitted_failed_cases: 0,
        };
        let encoded = diag.to_compact_json().unwrap();
        assert!(
            encoded.len() <= DIAGNOSIS_MAX_BYTES,
            "encoded diagnosis len {} exceeded 8192",
            encoded.len()
        );
        let parsed: EvalDiagnosis = serde_json::from_str(&encoded).unwrap();
        assert!(parsed.truncated);
        assert!(parsed.omitted_failed_cases > 0);
        // Regressed cases are prioritized over StillFailing.
        if let Some(first) = parsed.failed_cases.first() {
            assert_eq!(first.classification, CaseClassification::Regressed);
        }
    }

    #[test]
    fn multibyte_utf8_compaction_and_stderr_tail_respect_byte_limits() {
        let chinese_unit = "中文验证错误日志"; // 24 UTF-8 bytes
        let long_stderr = chinese_unit.repeat(200); // 4800 bytes
        let tail = truncate_utf8_tail(&long_stderr, crate::spec::STDERR_TAIL_MAX_BYTES);
        assert!(tail.len() <= crate::spec::STDERR_TAIL_MAX_BYTES);
        assert!(tail.is_char_boundary(0));
        assert!(tail.ends_with("错误日志"));

        let prefix = truncate_utf8_prefix(&long_stderr, 17);
        assert!(prefix.len() <= 17);
        assert_eq!(prefix, "中文验证错"); // 15 bytes (5 chars)

        let mut failed_cases = Vec::new();
        for idx in 0..24 {
            failed_cases.push(FailedCaseDiagnosis {
                case_evidence: None,
                case_id: format!("用例-{idx:02}"),
                tags: vec!["核心回归".into()],
                classification: CaseClassification::Regressed,
                failure_class: FailureClass::VerifierTamperRejected,
                candidate_run_id: format!("eval-cand-{idx:02}"),
                baseline_run_id: Some(format!("eval-base-{idx:02}")),
                event_cursor_range: Some(CursorRange {
                    start: 1,
                    end: 42,
                    count: 42,
                }),
                assertion_diffs: vec![AssertionDiff {
                    kind: format!("断言类型:{}", "嵌套路径".repeat(30)),
                    expected: "期望输出内容".repeat(40),
                    actual: "实际输出内容".repeat(40),
                }],
                verifier_failure: Some(VerifierFailureSummary {
                    exit_code: Some(1),
                    signal: None,
                    tampered_paths: (0..16)
                        .map(|p| format!("只读目录/子目录_{p}/{}", "被篡改文件".repeat(12)))
                        .collect(),
                    failed_tests: (0..8)
                        .map(|t| format!("测试函数_{t}_{}", "回归失败".repeat(12)))
                        .collect(),
                    score: Some(0.0),
                    stderr_tail: tail.clone(),
                }),
                trace_anomalies: vec!["追踪异常信息".repeat(40)],
                actionable_hints: vec!["请检查只读约束与输出格式".repeat(20)],
            });
        }
        let diag = EvalDiagnosis {
            protocol: EVAL_REPORT_PROTOCOL.into(),
            eval_id: "评测-中文多字节压缩".into(),
            verdict: EvalVerdict::Rejected,
            stage: EvalStage::Completed,
            primary_failure_class: Some(FailureClass::VerifierTamperRejected),
            subject: EvalSubject {
                system: "系统".into(),
                program: "主程序".into(),
                candidate_release: "c".repeat(64),
                baseline_release: Some("b".repeat(64)),
                changed_modules: (0..20)
                    .map(|i| format!("模块_{i}_{}", "变更".repeat(25)))
                    .collect(),
            },
            case_continuation_block: None,
            ab_summary: AbSummary {
                total_cases: 24,
                candidate_passed: 0,
                baseline_passed: Some(24),
                candidate_pass_rate: 0.0,
                baseline_pass_rate: Some(1.0),
                pass_rate_delta: Some(-1.0),
                regressed: 24,
                threshold_breaches: vec!["触发硬红线拦截".repeat(40)],
                ..AbSummary::default()
            },
            policy_violations: vec!["策略越权详情".repeat(40)],
            failed_cases,
            truncated: false,
            omitted_failed_cases: 0,
        };
        let encoded = diag.to_compact_json().unwrap();
        assert!(
            encoded.len() <= DIAGNOSIS_MAX_BYTES,
            "UTF-8 diagnosis len {} exceeded 8192",
            encoded.len()
        );
        let parsed: EvalDiagnosis = serde_json::from_str(&encoded).unwrap();
        assert!(parsed.truncated);
        if let Some(first) = parsed.failed_cases.first() {
            if let Some(diff) = first.assertion_diffs.first() {
                assert!(diff.kind.len() <= 64);
            }
            if let Some(vf) = &first.verifier_failure {
                assert!(vf.tampered_paths.len() <= 8);
                assert!(vf.tampered_paths.iter().all(|p| p.len() <= 96));
            }
        }
    }
}
