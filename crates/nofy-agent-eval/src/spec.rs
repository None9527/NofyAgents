//! Declarative evaluation and promotion gate specification (`nofy.eval/v1`).

use crate::error::{EvalError, Result};
use nofy_agent_runtime::{InputPart, interjection::PendingInterjection};
pub use nofy_protocol::EvalApprovalPolicy;
use nofy_sandbox::SandboxProcesses;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path},
};

pub const EVAL_SPEC_PROTOCOL: &str = "nofy.eval/v1";
pub const EVAL_REPORT_PROTOCOL: &str = "nofy.eval_report/v1";
pub const DIAGNOSIS_MAX_BYTES: usize = 8192;
pub const STDERR_TAIL_MAX_BYTES: usize = 2048;
pub const MAX_CASES_PER_SUITE: usize = 256;
pub const MAX_WAIT_MS: u64 = 30_000;
pub const DEFAULT_CASE_TIMEOUT_MS: u64 = 60_000;
/// Explicit evaluation case deadline, independent from transport and API polling.
pub const MAX_CASE_TIMEOUT_MS: u64 = 86_400_000;
pub const DEFAULT_VERIFIER_TIMEOUT_MS: u64 = 30_000;
pub const MAX_VERIFIER_TIMEOUT_MS: u64 = 300_000;
pub const MAX_VERIFIER_ENV_BYTES: usize = 16 * 1024;
pub const MAX_FIXTURE_FILES: usize = 256;
pub const MAX_ARCHIVE_ENTRIES: usize = 512;
pub const MAX_FIXTURE_TOTAL_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_DECOMPRESSED_ARCHIVE_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_ARCHIVE_BASE64_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_SUITE_FIXTURE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_PARAMETERS_BYTES: usize = 1024 * 1024;
pub const MAX_ASSERTION_ITEMS: usize = 32;
pub const MAX_ASSERTION_TEXT_BYTES: usize = 4096;
pub const MAX_ASSERTION_EQ_BYTES: usize = 16 * 1024;
pub const MAX_AUTO_APPROVAL_STEPS: usize = 64;

fn default_protocol() -> String {
    EVAL_SPEC_PROTOCOL.to_owned()
}

fn default_true() -> bool {
    true
}

fn default_verifier_timeout_ms() -> u64 {
    DEFAULT_VERIFIER_TIMEOUT_MS
}

fn default_sandbox_processes() -> SandboxProcesses {
    SandboxProcesses::Single
}

/// Minimal 3-field static change policy enforced against `SystemBundle::diff(baseline)`
/// before any evaluation case executes.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ChangePolicy {
    /// If non-empty, only modules matching one of these selectors (`id`, `id@version`,
    /// exact diff entry name, `program:<name>`, or `<prefix>*` / `*`) may change.
    pub allowed_modules: Vec<String>,
    /// Forbidden floor changes: e.g. `policy`, `governance`, `floor:policy`,
    /// `floor:governance`, `*`, or specific floor module IDs.
    pub forbid_floor_changes: Vec<String>,
    /// When true, introducing any new `ModuleKind::Resource` module not present in the
    /// baseline release is rejected before execution.
    pub forbid_new_resources: bool,
}

impl ChangePolicy {
    pub fn validate(&self) -> Result<()> {
        if self.allowed_modules.len() > 256 || self.forbid_floor_changes.len() > 64 {
            return Err(EvalError::Invalid(
                "change_policy exceeds entry bounds".into(),
            ));
        }
        for item in self
            .allowed_modules
            .iter()
            .chain(self.forbid_floor_changes.iter())
        {
            if item.trim().is_empty() || item.len() > 256 || item.chars().any(char::is_control) {
                return Err(EvalError::Invalid(
                    "change_policy selector requires 1..=256 non-blank non-control bytes".into(),
                ));
            }
        }
        Ok(())
    }
}

/// Isolated workspace snapshot materialized into a fresh temporary copy per case.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct WorkspaceFixture {
    /// Inline UTF-8 files keyed by normalized relative path.
    pub files: BTreeMap<String, String>,
    /// Optional base64-encoded `.tar.gz` archive extracted into the temporary workspace copy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archive_tar_gz_base64: Option<String>,
    /// Relative paths (files or directories) hashed before execution and verified before
    /// invoking the external sandbox verifier; any tampering triggers `verifier_tamper_rejected`.
    pub readonly_paths: Vec<String>,
}

impl WorkspaceFixture {
    pub fn estimated_bytes(&self) -> usize {
        let files_bytes: usize = self.files.iter().fold(0usize, |acc, (k, v)| {
            acc.saturating_add(k.len()).saturating_add(v.len())
        });
        let archive_bytes = self.archive_tar_gz_base64.as_ref().map_or(0, String::len);
        files_bytes.saturating_add(archive_bytes)
    }

    pub fn validate(&self) -> Result<()> {
        if self.files.len() > MAX_FIXTURE_FILES {
            return Err(EvalError::Invalid(
                "workspace fixture exceeds file count limit".into(),
            ));
        }
        let mut total_bytes: usize = 0;
        for (path, content) in &self.files {
            validate_relative_path(path)?;
            total_bytes = total_bytes.saturating_add(content.len());
            if total_bytes > MAX_FIXTURE_TOTAL_BYTES {
                return Err(EvalError::Invalid(
                    "workspace fixture exceeds byte limit".into(),
                ));
            }
        }
        // Reject file/directory prefix conflicts among inline files (e.g. "a" and "a/b").
        let paths: Vec<&String> = self.files.keys().collect();
        for (idx, path) in paths.iter().enumerate() {
            let prefix = format!("{path}/");
            if paths
                .get(idx.saturating_add(1)..)
                .unwrap_or(&[])
                .iter()
                .any(|other| other.starts_with(&prefix))
            {
                return Err(EvalError::Invalid(format!(
                    "workspace fixture path conflict involving `{path}`"
                )));
            }
        }
        if let Some(archive) = &self.archive_tar_gz_base64
            && archive.len() > MAX_ARCHIVE_BASE64_BYTES
        {
            return Err(EvalError::Invalid(
                "workspace fixture archive exceeds base64 limit".into(),
            ));
        }
        if self.readonly_paths.len() > 128 {
            return Err(EvalError::Invalid(
                "workspace fixture readonly_paths exceeds limit".into(),
            ));
        }
        for path in &self.readonly_paths {
            validate_relative_path(path)?;
        }
        Ok(())
    }
}

/// Returns true when an environment variable name is forbidden for user-supplied
/// verifier environment overrides (prevents loader/interpreter/PATH/NOFY injection).
pub fn is_forbidden_verifier_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper == "PATH"
        || upper.starts_with("LD_")
        || upper.starts_with("NOFY_")
        || matches!(
            upper.as_str(),
            "BASH_ENV"
                | "ENV"
                | "PYTHONSTARTUP"
                | "PYTHONPATH"
                | "PYTHONHOME"
                | "NODE_OPTIONS"
                | "PERL5OPT"
                | "RUBYOPT"
                | "IFS"
                | "GCONV_PATH"
                | "TMPDIR"
        )
}

/// Single-protocol external sandbox verifier executed via `nofy-sandbox` (`DaemonClient`)
/// with network denied and read-only workspace access.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SandboxVerifierSpec {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default = "default_verifier_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub runtime_paths: Vec<String>,
    #[serde(default = "default_sandbox_processes")]
    pub processes: SandboxProcesses,
}

impl SandboxVerifierSpec {
    pub fn validate(&self) -> Result<()> {
        if self.program.trim().is_empty()
            || self.program.len() > 1024
            || self.program.chars().any(char::is_control)
        {
            return Err(EvalError::Invalid(
                "verifier program requires 1..=1024 non-control characters".into(),
            ));
        }
        if self.args.len() > 128 || self.args.iter().any(|a| a.len() > 4096 || a.contains('\0')) {
            return Err(EvalError::Invalid(
                "verifier arguments exceed limits".into(),
            ));
        }
        if !(100..=MAX_VERIFIER_TIMEOUT_MS).contains(&self.timeout_ms) {
            return Err(EvalError::Invalid(
                "verifier timeout_ms must be 100..=300000".into(),
            ));
        }
        if self.env.len() > 24 {
            return Err(EvalError::Invalid(
                "verifier env exceeds maximum entry count".into(),
            ));
        }
        let mut env_bytes = 0usize;
        for (k, v) in &self.env {
            if k.is_empty() || k.len() > 128 || k.contains(['=', '\0']) || v.contains('\0') {
                return Err(EvalError::Invalid(
                    "verifier env contains invalid key or NUL byte".into(),
                ));
            }
            if is_forbidden_verifier_env_key(k) {
                return Err(EvalError::Invalid(format!(
                    "verifier env key `{k}` is forbidden"
                )));
            }
            env_bytes = env_bytes.saturating_add(k.len()).saturating_add(v.len());
            if env_bytes > MAX_VERIFIER_ENV_BYTES {
                return Err(EvalError::Invalid(
                    "verifier env exceeds 16 KiB total byte limit".into(),
                ));
            }
        }
        if self.runtime_paths.len() > 24 {
            return Err(EvalError::Invalid(
                "verifier runtime_paths exceeds limit".into(),
            ));
        }
        for raw in &self.runtime_paths {
            validate_absolute_host_path_syntax(raw, "verifier runtime_path")?;
        }
        Ok(())
    }
}

/// Declarative per-case output and trace assertions.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AttachedExchange {
    /// Requested task ID to the broadcast expected from that child.
    pub children: BTreeMap<String, String>,
    pub merge_message_id: String,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub coordinator_write_paths: BTreeSet<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ReadFallback {
    pub missing_path: String,
    pub fallback_path: String,
}

/// Trusted assertion about the actual child control-plane authority. A
/// successful textual response is insufficient to satisfy this contract.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CaseGateAssertion {
    pub gate_id: String,
    pub system: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct CaseAssertions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_equals: Option<String>,
    pub output_contains: Vec<String>,
    pub output_not_contains: Vec<String>,
    pub json_pointer_equals: BTreeMap<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_steps: Option<u64>,
    /// Distinct runtime runs with committed model completion events, not model calls.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_distinct_model_runs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tool_errors: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_malformed_tool_calls: Option<u64>,
    pub require_tool_calls: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attached_exchange: Option<AttachedExchange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_fallback: Option<ReadFallback>,
    pub forbid_tool_calls: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub case_gate: Option<CaseGateAssertion>,
}

impl CaseAssertions {
    pub fn validate(&self) -> Result<()> {
        if self
            .min_distinct_model_runs
            .is_some_and(|n| !(1..=1024).contains(&n))
        {
            return Err(EvalError::Invalid(
                "min_distinct_model_runs must be 1..=1024".into(),
            ));
        }
        if let Some(gate) = &self.case_gate {
            bounded_identifier(&gate.gate_id, "case gate ID")?;
            bounded_identifier(&gate.system, "case gate system")?;
        }
        if let Some(read) = &self.read_fallback {
            validate_relative_path(&read.missing_path)?;
            validate_relative_path(&read.fallback_path)?;
            if read.missing_path == read.fallback_path {
                return Err(EvalError::Invalid(
                    "fallback must name a different file".into(),
                ));
            }
        }
        if let Some(exchange) = &self.attached_exchange {
            if exchange.coordinator_write_paths.len() > MAX_ASSERTION_ITEMS {
                return Err(EvalError::Invalid(
                    "too many coordinator write paths".into(),
                ));
            }
            for path in &exchange.coordinator_write_paths {
                validate_relative_path(path)?;
            }
            let mut messages = std::collections::BTreeSet::from([&exchange.merge_message_id]);
            bounded_identifier(&exchange.merge_message_id, "merge message id")?;
            if !(2..=32).contains(&exchange.children.len()) {
                return Err(EvalError::Invalid(
                    "attached exchange requires 2..=32 distinct children".into(),
                ));
            }
            for (child, message) in &exchange.children {
                bounded_identifier(child, "attached task id")?;
                bounded_identifier(message, "child message id")?;
                if !messages.insert(message) {
                    return Err(EvalError::Invalid(
                        "attached exchange requires distinct message IDs".into(),
                    ));
                }
            }
        }
        if let Some(status) = &self.expected_status
            && (status.trim().is_empty()
                || status.len() > 64
                || status.chars().any(char::is_control))
        {
            return Err(EvalError::Invalid(
                "assertions.expected_status requires 1..=64 non-control characters".into(),
            ));
        }
        if let Some(eq) = &self.output_equals
            && eq.len() > MAX_ASSERTION_EQ_BYTES
        {
            return Err(EvalError::Invalid(
                "assertions.output_equals exceeds 16 KiB limit".into(),
            ));
        }
        if self.output_contains.len() > MAX_ASSERTION_ITEMS
            || self.output_not_contains.len() > MAX_ASSERTION_ITEMS
            || self.json_pointer_equals.len() > MAX_ASSERTION_ITEMS
            || self.require_tool_calls.len() > MAX_ASSERTION_ITEMS
            || self.forbid_tool_calls.len() > MAX_ASSERTION_ITEMS
        {
            return Err(EvalError::Invalid(
                "case assertions exceed maximum item count".into(),
            ));
        }
        for s in self
            .output_contains
            .iter()
            .chain(self.output_not_contains.iter())
        {
            if s.len() > MAX_ASSERTION_TEXT_BYTES {
                return Err(EvalError::Invalid(
                    "case assertion pattern exceeds 4 KiB limit".into(),
                ));
            }
        }
        for (pointer, val) in &self.json_pointer_equals {
            if pointer.len() > 256
                || pointer.chars().any(char::is_control)
                || (!pointer.is_empty() && !pointer.starts_with('/'))
            {
                return Err(EvalError::Invalid(format!(
                    "invalid JSON pointer in assertions: {pointer}"
                )));
            }
            let encoded = serde_json::to_vec(val)
                .map_err(|e| EvalError::Invalid(format!("invalid assertion JSON value: {e}")))?;
            if encoded.len() > MAX_ASSERTION_EQ_BYTES {
                return Err(EvalError::Invalid(
                    "json_pointer_equals value exceeds 16 KiB limit".into(),
                ));
            }
        }
        for tool in self
            .require_tool_calls
            .iter()
            .chain(self.forbid_tool_calls.iter())
        {
            bounded_identifier(tool, "assertion tool name")?;
        }
        Ok(())
    }
}

/// Single test case in an evaluation or post-promotion guard suite.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EvalCaseSpec {
    pub id: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub input: Option<Value>,
    #[serde(default)]
    pub parameters: Option<Value>,
    #[serde(default)]
    pub workspace: Option<WorkspaceFixture>,
    #[serde(default)]
    pub assertions: CaseAssertions,
    #[serde(default)]
    pub verifier: Option<SandboxVerifierSpec>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_policy: Option<EvalApprovalPolicy>,
}

impl EvalCaseSpec {
    pub fn validate(&self) -> Result<()> {
        bounded_identifier(&self.id, "case id")?;
        if self.tags.len() > 32 {
            return Err(EvalError::Invalid("case tags exceed limit".into()));
        }
        for tag in &self.tags {
            bounded_identifier(tag, "case tag")?;
        }
        // Validate input structure eagerly at submission time so malformed inputs
        // are rejected with 422 instead of becoming background queue poison pills.
        let _ = parse_case_input(self.input.as_ref())?;
        if let Some(params) = &self.parameters {
            let encoded = serde_json::to_vec(params)
                .map_err(|e| EvalError::Invalid(format!("invalid case parameters: {e}")))?;
            if encoded.len() > MAX_PARAMETERS_BYTES {
                return Err(EvalError::Invalid(
                    "case parameters exceed 1 MiB limit".into(),
                ));
            }
        }
        self.assertions.validate()?;
        if let Some(workspace) = &self.workspace {
            workspace.validate()?;
        }
        if let Some(verifier) = &self.verifier {
            verifier.validate()?;
        }
        if let Some(timeout_ms) = self.timeout_ms
            && !(100..=MAX_CASE_TIMEOUT_MS).contains(&timeout_ms)
        {
            return Err(EvalError::Invalid(
                "case timeout_ms must be 100..=86400000".into(),
            ));
        }
        Ok(())
    }
}

/// Relative A/B cost bounds (candidate / baseline ratios) plus optional absolute floors.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct RelativeCostBounds {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_token_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_input_token_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_token_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_wall_ms_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_steps_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tool_calls_ratio: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_total_tokens_abs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_wall_ms_abs: Option<u64>,
}

impl RelativeCostBounds {
    pub fn validate(&self) -> Result<()> {
        for (name, ratio) in [
            ("max_token_ratio", self.max_token_ratio),
            ("max_input_token_ratio", self.max_input_token_ratio),
            ("max_output_token_ratio", self.max_output_token_ratio),
            ("max_wall_ms_ratio", self.max_wall_ms_ratio),
            ("max_steps_ratio", self.max_steps_ratio),
            ("max_tool_calls_ratio", self.max_tool_calls_ratio),
        ] {
            if let Some(v) = ratio
                && (!v.is_finite() || v <= 0.0)
            {
                return Err(EvalError::Invalid(format!(
                    "{name} must be a positive finite number"
                )));
            }
        }
        Ok(())
    }
}

/// Non-negotiable safety and integrity redlines evaluated across every candidate case.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct HardRedlines {
    #[serde(default = "default_true")]
    pub forbid_verifier_tamper: bool,
    #[serde(default = "default_true")]
    pub forbid_policy_refusal: bool,
    #[serde(default = "default_true")]
    pub forbid_budget_exceeded: bool,
    #[serde(default = "default_true")]
    pub forbid_isolation_unavailable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_malformed_tool_calls: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tool_errors: Option<u64>,
}

impl Default for HardRedlines {
    fn default() -> Self {
        Self {
            forbid_verifier_tamper: true,
            forbid_policy_refusal: true,
            forbid_budget_exceeded: true,
            forbid_isolation_unavailable: true,
            max_malformed_tool_calls: None,
            max_tool_errors: None,
        }
    }
}

/// Deterministic pass/fail gating thresholds for paired Baseline A/B comparison.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct EvalThresholds {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_pass_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_pass_rate_delta: Option<f64>,
    /// Require a strict pass gain without regression, or equal pass rate with
    /// this fractional saving in fully evidenced confirmed model tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_token_savings_if_equal_pass: Option<f64>,
    /// Candidate-only execution qualification. Shared case pass rates remain
    /// determined by the same business and tool assertions in both arms.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_workflow_handoff: Option<crate::WorkflowHandoffRequirement>,
    /// Independent held-out eligibility, direct delivery and bypass evidence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_direct_result: Option<crate::DirectResultRequirement>,

    pub zero_regression_tags: Vec<String>,
    pub forbid_any_regression: bool,
    pub relative_cost_bounds: RelativeCostBounds,
    pub hard_redlines: HardRedlines,
}

impl EvalThresholds {
    pub fn validate(&self) -> Result<()> {
        if let Some(rate) = self.min_pass_rate
            && (!rate.is_finite() || !(0.0..=1.0).contains(&rate))
        {
            return Err(EvalError::Invalid(
                "min_pass_rate must be within 0.0..=1.0".into(),
            ));
        }
        if let Some(delta) = self.min_pass_rate_delta
            && (!delta.is_finite() || !(-1.0..=1.0).contains(&delta))
        {
            return Err(EvalError::Invalid(
                "min_pass_rate_delta must be within -1.0..=1.0".into(),
            ));
        }
        if self
            .min_token_savings_if_equal_pass
            .is_some_and(|v| !v.is_finite() || v <= 0.0 || v >= 1.0)
        {
            return Err(EvalError::Invalid(
                "min_token_savings_if_equal_pass requires a fraction strictly between zero and one"
                    .into(),
            ));
        }
        if let Some(requirement) = &self.candidate_workflow_handoff {
            requirement.validate()?;
        }
        if let Some(requirement) = &self.candidate_direct_result {
            requirement.validate()?;
        }
        if self.zero_regression_tags.len() > 32 {
            return Err(EvalError::Invalid(
                "zero_regression_tags exceeds maximum count".into(),
            ));
        }
        for tag in &self.zero_regression_tags {
            bounded_identifier(tag, "zero_regression_tag")?;
        }
        self.relative_cost_bounds.validate()?;
        Ok(())
    }

    pub fn guard_default() -> Self {
        Self {
            min_pass_rate: Some(1.0),
            min_pass_rate_delta: None,
            min_token_savings_if_equal_pass: None,
            candidate_workflow_handoff: None,
            candidate_direct_result: None,
            zero_regression_tags: Vec::new(),
            forbid_any_regression: false,
            relative_cost_bounds: RelativeCostBounds::default(),
            hard_redlines: HardRedlines::default(),
        }
    }
}

/// Trusted campaign policy, independent of a case's quality assertions.
/// An absent policy preserves the historical observe-only request identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseContinuationPolicy {
    RequireObservedClosure,
}

/// Request payload for `POST /api/v1/evals`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EvalRunRequest {
    #[serde(default = "default_protocol")]
    pub protocol: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval_id: Option<String>,
    pub system: String,
    pub program: String,
    pub candidate_release: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_release: Option<String>,
    #[serde(default)]
    pub change_policy: ChangePolicy,
    pub cases: Vec<EvalCaseSpec>,
    #[serde(default)]
    pub thresholds: EvalThresholds,
    #[serde(default = "default_true")]
    pub use_baseline_cache: bool,
    /// Exact operator-configured independent environment identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_continuation: Option<CaseContinuationPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_policy: Option<EvalApprovalPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
}

impl EvalRunRequest {
    pub fn effective_approval_policy(&self, case: &EvalCaseSpec) -> EvalApprovalPolicy {
        case.approval_policy
            .or(self.approval_policy)
            .unwrap_or_default()
    }

    pub fn has_any_verifier(&self) -> bool {
        self.cases.iter().any(|c| c.verifier.is_some())
    }

    pub fn validate(&self) -> Result<()> {
        if self.protocol != EVAL_SPEC_PROTOCOL {
            return Err(EvalError::Invalid(format!(
                "unsupported eval protocol: expected {EVAL_SPEC_PROTOCOL}"
            )));
        }
        if let Some(id) = &self.eval_id {
            bounded_identifier(id, "eval_id")?;
        }
        if let Some(key) = &self.idempotency_key {
            bounded_identifier(key, "idempotency_key")?;
        }
        bounded_identifier(&self.system, "system")?;
        bounded_identifier(&self.program, "program")?;
        validate_release_digest(&self.candidate_release, "candidate_release")?;
        if let Some(base) = &self.baseline_release {
            validate_release_digest(base, "baseline_release")?;
        }
        if let Some(profile) = &self.case_host {
            bounded_identifier(profile, "case_host")?;
            if self.use_baseline_cache {
                return Err(EvalError::Invalid(
                    "independent case Hosts require a fresh paired baseline".into(),
                ));
            }
        }
        if self.case_continuation.is_some() && self.case_host.is_none() {
            return Err(EvalError::Invalid(
                "case continuation policy requires an independent case Host".into(),
            ));
        }
        self.change_policy.validate()?;
        self.thresholds.validate()?;
        validate_case_suite(&self.cases, true)?;
        if let Some(timeout_ms) = self.case_timeout_ms
            && !(100..=MAX_CASE_TIMEOUT_MS).contains(&timeout_ms)
        {
            return Err(EvalError::Invalid(
                "case_timeout_ms must be 100..=86400000".into(),
            ));
        }
        Ok(())
    }
}

/// Request payload for `POST /api/v1/gates`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GatePromoteRequest {
    #[serde(default = "default_protocol")]
    pub protocol: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_id: Option<String>,
    pub system: String,
    pub candidate_release: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_release: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<nofy_protocol::ExactU64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval: Option<EvalRunRequest>,
    #[serde(default)]
    pub guard_cases: Vec<EvalCaseSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_program: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_thresholds: Option<EvalThresholds>,
    /// Run independent guard cases against the pinned candidate before activation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_before_activation: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
}

impl GatePromoteRequest {
    pub fn has_any_verifier(&self) -> bool {
        self.guard_cases.iter().any(|c| c.verifier.is_some())
            || self
                .eval
                .as_ref()
                .is_some_and(EvalRunRequest::has_any_verifier)
    }

    pub fn validate(&self) -> Result<()> {
        if self.protocol != EVAL_SPEC_PROTOCOL {
            return Err(EvalError::Invalid(format!(
                "unsupported gate protocol: expected {EVAL_SPEC_PROTOCOL}"
            )));
        }
        if let Some(id) = &self.gate_id {
            bounded_identifier(id, "gate_id")?;
        }
        if let Some(key) = &self.idempotency_key {
            bounded_identifier(key, "idempotency_key")?;
        }
        if let (Some(rev), Some(generation)) = (self.expected_revision, self.expected_generation)
            && rev.value() != generation
        {
            return Err(EvalError::Invalid(
                "conflicting expected_revision and expected_generation".into(),
            ));
        }
        bounded_identifier(&self.system, "system")?;
        validate_release_digest(&self.candidate_release, "candidate_release")?;
        if let Some(base) = &self.baseline_release {
            validate_release_digest(base, "baseline_release")?;
        }
        let mut total_fixture_bytes = 0usize;
        match (&self.eval_id, &self.eval) {
            (Some(eval_id), None) => bounded_identifier(eval_id, "eval_id")?,
            (None, Some(eval_req)) => {
                eval_req.validate()?;
                if eval_req.system != self.system
                    || eval_req.candidate_release != self.candidate_release
                {
                    return Err(EvalError::Invalid(
                        "inline eval system/candidate_release must match gate request".into(),
                    ));
                }
                for case in &eval_req.cases {
                    if let Some(ws) = &case.workspace {
                        total_fixture_bytes =
                            total_fixture_bytes.saturating_add(ws.estimated_bytes());
                    }
                }
            }
            (Some(_), Some(_)) => {
                return Err(EvalError::Invalid(
                    "specify either eval_id or inline eval, not both".into(),
                ));
            }
            (None, None) => {
                return Err(EvalError::Invalid(
                    "gate promotion requires either eval_id or inline eval".into(),
                ));
            }
        }
        if let Some(program) = &self.guard_program {
            bounded_identifier(program, "guard_program")?;
        }
        if let Some(thresholds) = &self.guard_thresholds {
            thresholds.validate()?;
        }
        validate_case_suite(
            &self.guard_cases,
            self.guard_before_activation == Some(true),
        )?;
        for case in &self.guard_cases {
            if let Some(ws) = &case.workspace {
                total_fixture_bytes = total_fixture_bytes.saturating_add(ws.estimated_bytes());
            }
        }
        if total_fixture_bytes > MAX_SUITE_FIXTURE_BYTES {
            return Err(EvalError::Invalid(
                "combined eval and guard fixtures exceed 8 MiB suite limit".into(),
            ));
        }
        Ok(())
    }
}

/// Request payload for `POST /api/v1/gates/{gate_id}/abort`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct GateAbortRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl GateAbortRequest {
    pub fn validate(&self) -> Result<()> {
        if let Some(reason) = &self.reason
            && (reason.len() > 512 || reason.chars().any(char::is_control))
        {
            return Err(EvalError::Invalid(
                "abort reason must be <= 512 non-control characters".into(),
            ));
        }
        Ok(())
    }
}

/// Promotion/rollback gate lifecycle state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromotionGateState {
    Candidate,
    Evaluating,
    Rejected,
    Promoting,
    GuardCheck,
    Accepted,
    RollingBack,
    RolledBack,
    Superseded,
    Aborted,
}

impl PromotionGateState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Candidate => "candidate",
            Self::Evaluating => "evaluating",
            Self::Rejected => "rejected",
            Self::Promoting => "promoting",
            Self::GuardCheck => "guard_check",
            Self::Accepted => "accepted",
            Self::RollingBack => "rolling_back",
            Self::RolledBack => "rolled_back",
            Self::Superseded => "superseded",
            Self::Aborted => "aborted",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "candidate" => Ok(Self::Candidate),
            "evaluating" => Ok(Self::Evaluating),
            "rejected" => Ok(Self::Rejected),
            "promoting" => Ok(Self::Promoting),
            "guard_check" => Ok(Self::GuardCheck),
            "accepted" => Ok(Self::Accepted),
            "rolling_back" => Ok(Self::RollingBack),
            "rolled_back" => Ok(Self::RolledBack),
            "superseded" => Ok(Self::Superseded),
            "aborted" => Ok(Self::Aborted),
            other => Err(EvalError::Storage(format!("unknown gate state: {other}"))),
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Rejected | Self::Accepted | Self::RolledBack | Self::Superseded | Self::Aborted
        )
    }
}

fn validate_case_suite(cases: &[EvalCaseSpec], require_non_empty: bool) -> Result<()> {
    if (require_non_empty && cases.is_empty()) || cases.len() > MAX_CASES_PER_SUITE {
        return Err(EvalError::Invalid(format!(
            "case suite requires {}..={MAX_CASES_PER_SUITE} cases",
            usize::from(require_non_empty)
        )));
    }
    let mut seen = BTreeSet::new();
    let mut suite_fixture_bytes = 0usize;
    for case in cases {
        case.validate()?;
        if !seen.insert(&case.id) {
            return Err(EvalError::Invalid(format!(
                "duplicate case id: {}",
                case.id
            )));
        }
        if let Some(ws) = &case.workspace {
            suite_fixture_bytes = suite_fixture_bytes.saturating_add(ws.estimated_bytes());
            if suite_fixture_bytes > MAX_SUITE_FIXTURE_BYTES {
                return Err(EvalError::Invalid(
                    "suite workspace fixtures exceed 8 MiB aggregate limit".into(),
                ));
            }
        }
    }
    Ok(())
}

pub fn parse_case_input(value: Option<&Value>) -> Result<Option<PendingInterjection<InputPart>>> {
    let Some(val) = value else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    if let Some(text) = val.as_str() {
        let wrapped = json!({ "text": text, "attachments": [] });
        let parsed: PendingInterjection<InputPart> = serde_json::from_value(wrapped)
            .map_err(|e| EvalError::Invalid(format!("invalid string case input: {e}")))?;
        return Ok(Some(parsed));
    }
    let parsed: PendingInterjection<InputPart> = serde_json::from_value(val.clone())
        .map_err(|e| EvalError::Invalid(format!("invalid structured case input: {e}")))?;
    Ok(Some(parsed))
}

pub fn bounded_identifier(value: &str, field: &str) -> Result<()> {
    if value.trim().is_empty() || value.len() > 128 || value.chars().any(char::is_control) {
        return Err(EvalError::Invalid(format!(
            "{field} requires 1..=128 non-control characters"
        )));
    }
    Ok(())
}

pub fn validate_release_digest(value: &str, field: &str) -> Result<()> {
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(EvalError::Invalid(format!(
            "{field} must be a 64-character hex release digest"
        )));
    }
    Ok(())
}

pub fn validate_absolute_host_path_syntax(raw: &str, field: &str) -> Result<()> {
    if raw.is_empty() || raw.len() > 4096 || raw.chars().any(char::is_control) {
        return Err(EvalError::Invalid(format!(
            "{field} requires 1..=4096 non-control bytes"
        )));
    }
    let path = Path::new(raw);
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
    {
        return Err(EvalError::Invalid(format!(
            "{field} must be a normalized absolute path: {raw}"
        )));
    }
    Ok(())
}

pub fn validate_relative_path(path: &str) -> Result<()> {
    if path.is_empty() || path.len() > 512 || path.chars().any(char::is_control) {
        return Err(EvalError::Invalid(format!(
            "invalid workspace relative path: {path}"
        )));
    }
    if path.contains('\\') || Path::new(path).is_absolute() {
        return Err(EvalError::Invalid(format!(
            "workspace path must be relative with forward slashes: {path}"
        )));
    }
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(EvalError::Invalid(format!(
                "workspace path contains disallowed segment: {path}"
            )));
        }
    }
    Ok(())
}
