//! Shared storage codec, row-projection, capacity, idempotency, and gate
//! transition validation helpers shared by SQLite and network Eval backends.

use super::{EvalRunRecord, MAX_ACTIVE_GATES, MAX_PENDING_EVALS, PromotionGateRecord};
#[cfg(feature = "network-storage")]
use crate::diagnosis::EvalStage;
use crate::{
    diagnosis::{EvalDiagnosis, EvalVerdict},
    error::{EvalError, Result},
    spec::{EvalRunRequest, GatePromoteRequest, PromotionGateState},
};
use nofy_agent_runtime::control::ApplyReceipt;
use serde::{Serialize, de::DeserializeOwned};

pub(super) const DEFAULT_ABORT_AFTER_ACTIVATION_MSG: &str =
    "aborted after activation; initiating rollback";

/// Outcome of validating a `gate.abort` transition against the current persisted gate row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GateAbortDecision {
    /// Gate is already `Aborted` or `RolledBack`; return idempotently without modifying state.
    AlreadyTerminated,
    /// Gate is eligible to record `abort_requested = true`.
    Proceed,
}

pub(super) fn encode_timestamp_ms(ms: u64) -> i64 {
    i64::try_from(ms).unwrap_or(i64::MAX)
}

pub(super) fn decode_timestamp_ms(raw: i64) -> u64 {
    u64::try_from(raw).unwrap_or(0)
}

pub(super) fn decode_generation_opt(raw: Option<i64>) -> Option<u64> {
    raw.and_then(|v| u64::try_from(v).ok())
}

pub(super) fn encode_generation_i64(value: u64) -> Result<i64> {
    i64::try_from(value)
        .map_err(|_| EvalError::Storage("generation exceeds durable integer range".into()))
}

pub(super) fn encode_generation_opt_i64(value: Option<u64>) -> Result<Option<i64>> {
    value.map(encode_generation_i64).transpose()
}

pub(super) fn ensure_matching_request_digest(
    existing_digest: &str,
    incoming_digest: &str,
    entity_label: &str,
) -> Result<()> {
    if existing_digest != incoming_digest {
        return Err(EvalError::Conflict(format!(
            "{entity_label} already exists with a different request"
        )));
    }
    Ok(())
}

pub(super) fn validate_pending_eval_capacity(pending: i64) -> Result<()> {
    if usize::try_from(pending).unwrap_or(usize::MAX) >= MAX_PENDING_EVALS {
        return Err(EvalError::Unavailable(format!(
            "evaluation queue capacity exceeded (max {MAX_PENDING_EVALS} pending)"
        )));
    }
    Ok(())
}

pub(super) fn validate_active_gate_capacity(active: i64) -> Result<()> {
    if usize::try_from(active).unwrap_or(usize::MAX) >= MAX_ACTIVE_GATES {
        return Err(EvalError::Unavailable(format!(
            "promotion gate queue capacity exceeded (max {MAX_ACTIVE_GATES} active)"
        )));
    }
    Ok(())
}

/// Shared fail-closed abort precondition check for SQLite and network backends.
pub(super) fn validate_gate_abort(
    gate_id: &str,
    existing: &PromotionGateRecord,
) -> Result<GateAbortDecision> {
    if matches!(
        existing.state,
        PromotionGateState::Aborted | PromotionGateState::RolledBack
    ) {
        return Ok(GateAbortDecision::AlreadyTerminated);
    }
    // After first-release guards pass, activation is the commit point.
    // There is no previous activation to restore after a committed apply.
    if existing.state == PromotionGateState::Promoting
        && existing.expected_generation.is_none()
        && (existing.request.guard_cases.is_empty()
            || existing
                .guard_diagnosis
                .as_ref()
                .is_some_and(|d| d.verdict == EvalVerdict::Passed))
    {
        return Err(EvalError::Conflict("first activation is committing".into()));
    }
    if existing.state.is_terminal() {
        return Err(EvalError::Conflict(format!(
            "gate {gate_id} is already in terminal state {}",
            existing.state.as_str()
        )));
    }
    Ok(GateAbortDecision::Proceed)
}

pub(super) fn encode_json<T: Serialize>(value: &T, label: &str) -> Result<String> {
    serde_json::to_string(value).map_err(|e| EvalError::Storage(format!("serialize {label}: {e}")))
}

pub(super) fn decode_json<T: DeserializeOwned>(raw: &str, label: &str) -> Result<T> {
    serde_json::from_str(raw).map_err(|e| EvalError::Storage(format!("decode {label}: {e}")))
}

pub(super) fn decode_optional_json<T: DeserializeOwned>(
    raw: Option<&str>,
    label: &str,
) -> Result<Option<T>> {
    raw.map(|payload| decode_json(payload, label)).transpose()
}

pub(super) struct RawEvalRow {
    pub(super) eval_id: String,
    pub(super) request_digest: String,
    pub(super) system: String,
    pub(super) program: String,
    pub(super) candidate_release: String,
    pub(super) baseline_release: Option<String>,
    pub(super) status: String,
    pub(super) verdict: Option<String>,
    pub(super) stage: String,
    pub(super) primary_failure_class: Option<String>,
    pub(super) request_json: String,
    pub(super) diagnosis_json: Option<String>,
    pub(super) error_message: Option<String>,
    pub(super) created_at_ms: i64,
    pub(super) updated_at_ms: i64,
}

pub(super) fn project_eval_row(raw: RawEvalRow) -> Result<EvalRunRecord> {
    let request: EvalRunRequest = decode_json(&raw.request_json, "eval request")?;
    let diagnosis = decode_optional_json(raw.diagnosis_json.as_deref(), "eval diagnosis")?;
    Ok(EvalRunRecord {
        eval_id: raw.eval_id,
        request_digest: raw.request_digest,
        system: raw.system,
        program: raw.program,
        candidate_release: raw.candidate_release,
        baseline_release: raw.baseline_release,
        status: raw.status,
        verdict: raw.verdict,
        stage: raw.stage,
        primary_failure_class: raw.primary_failure_class,
        request,
        diagnosis,
        error_message: raw.error_message,
        created_at_ms: decode_timestamp_ms(raw.created_at_ms),
        updated_at_ms: decode_timestamp_ms(raw.updated_at_ms),
    })
}

pub(super) struct RawGateRow {
    pub(super) gate_id: String,
    pub(super) request_digest: String,
    pub(super) system: String,
    pub(super) candidate_release: String,
    pub(super) baseline_release: Option<String>,
    pub(super) expected_generation: Option<i64>,
    pub(super) promoted_generation: Option<i64>,
    pub(super) rolled_back_generation: Option<i64>,
    pub(super) eval_id: Option<String>,
    pub(super) owns_eval: i64,
    pub(super) state: String,
    pub(super) abort_requested: i64,
    pub(super) abort_reason: Option<String>,
    pub(super) request_json: String,
    pub(super) apply_receipt_json: Option<String>,
    pub(super) rollback_receipt_json: Option<String>,
    pub(super) guard_diagnosis_json: Option<String>,
    pub(super) error_message: Option<String>,
    pub(super) created_at_ms: i64,
    pub(super) updated_at_ms: i64,
}

pub(super) fn project_gate_row(raw: RawGateRow) -> Result<PromotionGateRecord> {
    let request: GatePromoteRequest = decode_json(&raw.request_json, "gate request")?;
    let apply_receipt: Option<ApplyReceipt> =
        decode_optional_json(raw.apply_receipt_json.as_deref(), "apply receipt")?;
    let rollback_receipt: Option<ApplyReceipt> =
        decode_optional_json(raw.rollback_receipt_json.as_deref(), "rollback receipt")?;
    let guard_diagnosis: Option<EvalDiagnosis> =
        decode_optional_json(raw.guard_diagnosis_json.as_deref(), "guard diagnosis")?;
    Ok(PromotionGateRecord {
        gate_id: raw.gate_id,
        request_digest: raw.request_digest,
        system: raw.system,
        candidate_release: raw.candidate_release,
        baseline_release: raw.baseline_release,
        expected_generation: decode_generation_opt(raw.expected_generation),
        promoted_generation: decode_generation_opt(raw.promoted_generation),
        rolled_back_generation: decode_generation_opt(raw.rolled_back_generation),
        eval_id: raw.eval_id,
        owns_eval: raw.owns_eval != 0,
        state: PromotionGateState::parse(&raw.state)?,
        abort_requested: raw.abort_requested != 0,
        abort_reason: raw.abort_reason,
        request,
        apply_receipt,
        rollback_receipt,
        guard_diagnosis,
        error_message: raw.error_message,
        created_at_ms: decode_timestamp_ms(raw.created_at_ms),
        updated_at_ms: decode_timestamp_ms(raw.updated_at_ms),
    })
}

#[cfg(feature = "network-storage")]
pub(super) fn encode_redacted<T: Serialize>(value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(|_| EvalError::Storage("encode evaluation data".into()))
}

#[cfg(feature = "network-storage")]
pub(super) fn decode_redacted<T: DeserializeOwned>(value: &str) -> Result<T> {
    serde_json::from_str(value).map_err(|_| EvalError::Storage("decode evaluation data".into()))
}

#[cfg(feature = "network-storage")]
pub(super) fn compact_diagnosis(value: &EvalDiagnosis) -> Result<EvalDiagnosis> {
    decode_redacted(&value.to_compact_json()?)
}

#[cfg(feature = "network-storage")]
pub(super) fn build_initial_eval_record(
    eval_id: String,
    request_digest: String,
    baseline_release: Option<String>,
    request: EvalRunRequest,
    diagnosis: EvalDiagnosis,
    now_ms: u64,
) -> Result<EvalRunRecord> {
    Ok(EvalRunRecord {
        eval_id,
        request_digest,
        system: request.system.clone(),
        program: request.program.clone(),
        candidate_release: request.candidate_release.clone(),
        baseline_release,
        status: "queued".into(),
        verdict: Some(EvalVerdict::Running.as_str().into()),
        stage: EvalStage::Queued.as_str().into(),
        primary_failure_class: None,
        request,
        diagnosis: Some(compact_diagnosis(&diagnosis)?),
        error_message: None,
        created_at_ms: now_ms,
        updated_at_ms: now_ms,
    })
}

#[cfg(feature = "network-storage")]
pub(super) struct NewGateParams {
    pub(super) gate_id: String,
    pub(super) request_digest: String,
    pub(super) baseline_release: Option<String>,
    pub(super) expected_generation: Option<u64>,
    pub(super) eval_id: Option<String>,
    pub(super) owns_eval: bool,
    pub(super) state: PromotionGateState,
    pub(super) request: GatePromoteRequest,
    pub(super) now_ms: u64,
}

#[cfg(feature = "network-storage")]
pub(super) fn build_initial_gate_record(params: NewGateParams) -> Result<PromotionGateRecord> {
    let _ = encode_generation_opt_i64(params.expected_generation)?;
    Ok(PromotionGateRecord {
        gate_id: params.gate_id,
        request_digest: params.request_digest,
        system: params.request.system.clone(),
        candidate_release: params.request.candidate_release.clone(),
        baseline_release: params.baseline_release,
        expected_generation: params.expected_generation,
        promoted_generation: None,
        rolled_back_generation: None,
        eval_id: params.eval_id,
        owns_eval: params.owns_eval,
        state: params.state,
        abort_requested: false,
        abort_reason: None,
        request: params.request,
        apply_receipt: None,
        rollback_receipt: None,
        guard_diagnosis: None,
        error_message: None,
        created_at_ms: params.now_ms,
        updated_at_ms: params.now_ms,
    })
}

#[cfg(feature = "network-storage")]
pub(super) fn next_promoted_gate_state(
    row: &PromotionGateRecord,
    first_activation: bool,
) -> PromotionGateState {
    if first_activation {
        PromotionGateState::Accepted
    } else if row.abort_requested {
        PromotionGateState::RollingBack
    } else if row.request.guard_before_activation == Some(true) {
        if row
            .guard_diagnosis
            .as_ref()
            .is_some_and(|d| d.verdict == EvalVerdict::Passed)
        {
            PromotionGateState::Accepted
        } else {
            PromotionGateState::RollingBack
        }
    } else {
        PromotionGateState::GuardCheck
    }
}
