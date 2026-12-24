//! A quality score and the authority to dispatch another case are independent.
//! The policy uses frozen evidence, never a live process probe or a claim of
//! external settlement. A retained case is preserved, not resumed or abandoned.
use crate::{
    CaseContinuationPolicy, CaseExecutionResult, CaseJobObservationState, RecoveryObservation,
};
use nofy_agent_runtime::runtime_contract::JobStatus;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseBoundaryReason {
    MissingOrUnboundObservation,
    RetainedJob,
    ScoredRecordNotClosed,
    ToolRecoveryPresent,
    ToolRecoveryUnknown,
    NativeBudgetUnknown,
    NativeReservationsPresent,
    ModelUsageUnknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseContinuationBlock {
    pub arm: String,
    pub case_id: String,
    pub authority: Option<String>,
    pub reason: CaseBoundaryReason,
    /// The original score is immutable; even an intentional pause can pass.
    pub quality_passed: bool,
}

impl CaseContinuationBlock {
    pub fn assess(
        policy: Option<CaseContinuationPolicy>,
        arm: &str,
        result: &CaseExecutionResult,
    ) -> Option<Self> {
        let CaseContinuationPolicy::RequireObservedClosure = policy?;
        let reason = boundary_reason(result)?;
        Some(Self {
            arm: arm.into(),
            case_id: result.case_id.clone(),
            authority: result.case_evidence.as_ref().map(|e| e.authority.clone()),
            reason,
            quality_passed: result.passed,
        })
    }

    /// Scan all projected scores before any new dispatch, even if a previous
    /// process died between archiving a score and marking the campaign blocked.
    pub(crate) fn archived(
        policy: Option<CaseContinuationPolicy>,
        arm: &str,
        results: &BTreeMap<String, CaseExecutionResult>,
    ) -> Option<Self> {
        results
            .values()
            .find_map(|result| Self::assess(policy, arm, result))
    }
}

fn boundary_reason(result: &CaseExecutionResult) -> Option<CaseBoundaryReason> {
    use CaseBoundaryReason::*;
    let (Some(evidence), Some(observation)) =
        (&result.case_evidence, &result.case_runtime_observation)
    else {
        return Some(MissingOrUnboundObservation);
    };
    if observation.state != CaseJobObservationState::Bound
        || observation.authority != evidence.authority
        || observation.run_id != result.run_id
        || observation.run_id != evidence.run_id()
        || result.case_evidence_digest.as_deref()
            != Some(observation.scored_root_evidence_digest.as_str())
        || observation.scored_root_evidence_digest.is_empty()
        || observation.job_sequence.is_none()
        || result
            .event_cursor_range
            .as_ref()
            .is_none_or(|range| range.count == 0)
    {
        return Some(MissingOrUnboundObservation);
    }
    match observation.job_status {
        Some(JobStatus::Closed) => {}
        Some(_) => return Some(RetainedJob),
        None => return Some(MissingOrUnboundObservation),
    }
    if !observation.closed_at_scored_record() {
        return Some(ScoredRecordNotClosed);
    }
    let recovery = [
        observation.root_tool_recovery,
        observation.attached_tool_recovery,
    ];
    if recovery.contains(&RecoveryObservation::Present) {
        return Some(ToolRecoveryPresent);
    }
    if recovery.contains(&RecoveryObservation::Unknown) {
        return Some(ToolRecoveryUnknown);
    }
    let Some(budget) = &observation.native_budget else {
        return Some(NativeBudgetUnknown);
    };
    if !budget.page_exhausted {
        return Some(NativeBudgetUnknown);
    }
    if !budget.no_native_reservations_observed() {
        return Some(NativeReservationsPresent);
    }
    // A completed model usage receipt does not account for a separate
    // failed physical request. Retain unknown/omitted failure evidence.
    let Some(failures) = &result.model_failure_evidence else {
        return Some(ModelUsageUnknown);
    };
    if failures.root_evidence_digest != observation.scored_root_evidence_digest
        || failures.omitted != 0
        || failures.receipts.iter().any(|receipt| {
            receipt
                .partial_response_usage
                .as_ref()
                .is_some_and(|partial| partial.unclassified_requests > 0)
                || receipt.confirmed_response_usage.is_none()
        })
    {
        return Some(ModelUsageUnknown);
    }
    // Zero confirmed tokens alone is not evidence of zero dispatch. A newer
    // complete trace can prove no observed model starts or usage events;
    // old missing counts cannot. This is not external provider settlement.
    let no_model_activity = result.model_start_count == Some(0)
        && result.model_usage_event_count == Some(0)
        && result.metrics.total_confirmed_tokens == 0
        && failures.receipts.is_empty();
    if !result.usage_evidence_complete && !no_model_activity {
        return Some(ModelUsageUnknown);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CaseEvidenceLocation, CaseRuntimeObservation, CursorRange, EvalCaseSpec,
        NativeBudgetObservation,
        model_failure_evidence::ModelFailureEvidence,
        trace::{ExtractedTrace, score_case_execution},
    };

    #[test]
    fn strict_native_boundary_is_not_quality_or_external_settlement() {
        let case: EvalCaseSpec =
            serde_json::from_value(serde_json::json!({"id":"case","input":"x"})).unwrap();
        let evidence = CaseEvidenceLocation {
            profile: "a".repeat(64),
            authority: "b".repeat(64),
            release: "c".repeat(64),
        };
        let root = "d".repeat(64);
        let run = evidence.run_id();
        let trace = ExtractedTrace {
            status: "completed".into(),
            cursor_range: Some(CursorRange {
                start: 1,
                end: 2,
                count: 2,
            }),
            root_evidence_digest: Some(root.clone()),
            model_start_count: Some(0),
            model_usage_event_count: Some(0),
            model_failure_evidence: Some(ModelFailureEvidence {
                root_evidence_digest: root.clone(),
                receipts: vec![],
                omitted: 0,
            }),
            ..Default::default()
        };
        let mut score = score_case_execution(&case, run.clone(), trace, None, false);
        score.case_evidence = Some(evidence.clone());
        score.case_runtime_observation = Some(CaseRuntimeObservation {
            state: CaseJobObservationState::Bound,
            authority: evidence.authority,
            run_id: run,
            scored_root_evidence_digest: root,
            scored_execution_record_digest: Some("e".repeat(64)),
            observed_execution_record_digest: Some("e".repeat(64)),
            job_sequence: Some(1),
            job_submission_digest: Some("f".repeat(64)),
            job_status: Some(JobStatus::Closed),
            root_tool_recovery: RecoveryObservation::NotObserved,
            attached_tool_recovery: RecoveryObservation::NotObserved,
            native_budget: Some(NativeBudgetObservation {
                page_exhausted: true,
                root_ledgers: vec![],
            }),
        });
        let policy = Some(CaseContinuationPolicy::RequireObservedClosure);
        assert!(score.passed);
        assert!(CaseContinuationBlock::assess(policy, "candidate", &score).is_none());
        score.model_usage_event_count = None;
        assert_eq!(
            CaseContinuationBlock::assess(policy, "candidate", &score)
                .unwrap()
                .reason,
            CaseBoundaryReason::ModelUsageUnknown
        );
        assert!(CaseContinuationBlock::assess(None, "candidate", &score).is_none());
        score.case_runtime_observation.as_mut().unwrap().job_status = Some(JobStatus::Waiting);
        let blocked = CaseContinuationBlock::assess(policy, "candidate", &score).unwrap();
        assert_eq!(blocked.reason, CaseBoundaryReason::RetainedJob);
        assert!(blocked.quality_passed);
    }
}
