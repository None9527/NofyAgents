//! Read-only lifecycle evidence from the retained independent authority.
//! A scored result describes the earlier execution observation; joining the
//! worker does not settle reservations, close a job, or abandon a run.
use super::CaseEvidenceLocation;
use nofy_agent_runtime::{
    governance::{BudgetCost, BudgetLimits},
    history::ExecutionRecord,
    runtime_contract::{
        ExecutionJobRecord, JobStatus, RuntimeQueries, stored_run_outcome_status_matches,
        validate_job_run,
    },
    system::content_digest,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseJobObservationState {
    Bound,
    JobMissing,
    QueryUnavailable,
    IdentityMismatch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryObservation {
    Present,
    NotObserved,
    Unknown,
}

/// Native authority ledger evidence only. Do not sum reservations across
/// overlapping governance scopes or infer external BudgetStore state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeBudgetReservation {
    pub scope_digest: String,
    pub reserved: BudgetCost,
    /// Per-scope native accounting may charge a conservative unknown bound.
    /// Never sum overlapping scopes or call these confirmed provider tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charged_used: Option<BudgetCost>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_limits: Option<BudgetLimits>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amended: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<bool>,
    pub active_operations: u32,
    pub active_children: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeBudgetObservation {
    /// True when the bounded native page had no continuation.
    pub page_exhausted: bool,
    pub root_ledgers: Vec<NativeBudgetReservation>,
}
impl NativeBudgetObservation {
    /// No reservations observed within this exhausted native page. This is
    /// deliberately not an all-backend or external effect settlement proof.
    pub fn no_native_reservations_observed(&self) -> bool {
        self.page_exhausted
            && self.root_ledgers.iter().all(|ledger| {
                ledger.reserved == BudgetCost::default()
                    && ledger.active_operations == 0
                    && ledger.active_children == 0
            })
    }
}

/// Point-in-time observations after the independent worker joins. Queries
/// are advisory reads, not an atomic settlement or permission to delete
/// the authority. No raw checkpoint/tool input, error or credential is stored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseRuntimeObservation {
    pub state: CaseJobObservationState,
    pub authority: String,
    pub run_id: String,
    pub scored_root_evidence_digest: String,
    pub scored_execution_record_digest: Option<String>,
    pub observed_execution_record_digest: Option<String>,
    pub job_sequence: Option<u64>,
    pub job_submission_digest: Option<String>,
    pub job_status: Option<JobStatus>,
    pub root_tool_recovery: RecoveryObservation,
    pub attached_tool_recovery: RecoveryObservation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_budget: Option<NativeBudgetObservation>,
}

impl CaseRuntimeObservation {
    fn new(
        evidence: &CaseEvidenceLocation,
        scored_root_evidence_digest: String,
        scored_execution_record_digest: Option<String>,
    ) -> Self {
        Self {
            state: CaseJobObservationState::QueryUnavailable,
            authority: evidence.authority.clone(),
            run_id: evidence.run_id(),
            scored_root_evidence_digest,
            scored_execution_record_digest,
            observed_execution_record_digest: None,
            job_sequence: None,
            job_submission_digest: None,
            job_status: None,
            root_tool_recovery: RecoveryObservation::Unknown,
            attached_tool_recovery: RecoveryObservation::Unknown,
            native_budget: None,
        }
    }

    /// Job-closure evidence only, not proof of process exit, external effect
    /// settlement, or permission for administrative abandonment.
    pub fn closed_at_scored_record(&self) -> bool {
        self.state == CaseJobObservationState::Bound
            && self.job_status == Some(JobStatus::Closed)
            && self
                .job_submission_digest
                .as_ref()
                .is_some_and(|digest| !digest.is_empty())
            && self
                .scored_execution_record_digest
                .as_ref()
                .is_some_and(|digest| !digest.is_empty())
            && self.scored_execution_record_digest == self.observed_execution_record_digest
    }

    fn bind(
        &mut self,
        evidence: &CaseEvidenceLocation,
        job: ExecutionJobRecord,
        record: Option<ExecutionRecord>,
    ) {
        if job.submission.run_id != self.run_id
            || job.submission.thread_id != evidence.thread_id()
            || record.as_ref().is_some_and(|record| {
                validate_job_run(record, &job.submission, &job.digest).is_err()
            })
            || (job.status == JobStatus::Closed
                && record.as_ref().is_none_or(|record| {
                    record.error.is_some()
                        || record.outcome.as_ref().is_none_or(|outcome| {
                            !stored_run_outcome_status_matches(outcome, &record.status)
                        })
                }))
        {
            self.state = CaseJobObservationState::IdentityMismatch;
            return;
        }
        self.observed_execution_record_digest =
            match record.as_ref().map(content_digest).transpose() {
                Ok(digest) => digest,
                Err(_) => return,
            };
        self.job_sequence = Some(job.sequence);
        self.job_submission_digest = Some(job.digest);
        self.job_status = Some(job.status);
        self.state = CaseJobObservationState::Bound;
    }
}

pub(super) async fn observe(
    queries: &dyn RuntimeQueries,
    evidence: &CaseEvidenceLocation,
    scored_root_evidence_digest: String,
    scored_execution_record_digest: Option<String>,
) -> CaseRuntimeObservation {
    let mut observation = CaseRuntimeObservation::new(
        evidence,
        scored_root_evidence_digest,
        scored_execution_record_digest,
    );
    let job = match queries.execution_job(&observation.run_id).await {
        Ok(Some(job)) => job,
        Ok(None) => {
            observation.state = CaseJobObservationState::JobMissing;
            return observation;
        }
        Err(_) => return observation,
    };
    let record = match queries.execution_record(&observation.run_id).await {
        Ok(record) => record,
        Err(_) => return observation,
    };
    observation.bind(evidence, job, record);
    if observation.state != CaseJobObservationState::Bound {
        return observation;
    }
    observation.root_tool_recovery = match queries.root_recovery_target(&observation.run_id).await {
        Ok(Some(_)) => RecoveryObservation::Present,
        Ok(None) => RecoveryObservation::NotObserved,
        Err(_) => RecoveryObservation::Unknown,
    };
    // The page scans attached children, not just recovery targets. An empty
    // page with a continuation is inconclusive. Never scan an unbounded tree.
    observation.attached_tool_recovery = match queries
        .child_recovery_targets(&observation.run_id, None, 32)
        .await
    {
        Ok(page) if !page.targets.is_empty() => RecoveryObservation::Present,
        Ok(page) if page.next.is_none() => RecoveryObservation::NotObserved,
        Ok(_) | Err(_) => RecoveryObservation::Unknown,
    };
    if let Ok(page) = queries.budget_page("", 32).await {
        let root_ledgers = page
            .ledgers
            .into_iter()
            .filter(|ledger| ledger.spec.scope.root_run_id == observation.run_id)
            .map(|ledger| {
                Ok(NativeBudgetReservation {
                    scope_digest: content_digest(&ledger.spec.scope)?,
                    reserved: ledger.reserved,
                    charged_used: Some(ledger.used),
                    effective_limits: Some(ledger.spec.limits),
                    amended: Some(ledger.amended),
                    blocked: Some(ledger.blocked.is_some()),
                    active_operations: ledger.active_operations,
                    active_children: ledger.active_children,
                })
            })
            .collect::<Result<Vec<_>, nofy_agent_runtime::Error>>();
        if let Ok(root_ledgers) = root_ledgers {
            observation.native_budget = Some(NativeBudgetObservation {
                page_exhausted: page.next.is_none(),
                root_ledgers,
            });
        }
    }
    observation
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closure_requires_bound_job_and_matching_nonempty_record_observations() {
        let evidence = CaseEvidenceLocation {
            profile: "profile".into(),
            authority: "authority".into(),
            release: "release".into(),
        };
        let mut observed =
            CaseRuntimeObservation::new(&evidence, "root".into(), Some("recordA".into()));
        observed.job_status = Some(JobStatus::Closed);
        observed.job_submission_digest = Some("submission".into());
        assert!(!observed.closed_at_scored_record());
        observed.state = CaseJobObservationState::Bound;
        observed.observed_execution_record_digest = Some("recordB".into());
        assert!(!observed.closed_at_scored_record());
        observed.observed_execution_record_digest = Some("recordA".into());
        assert!(observed.closed_at_scored_record());
        observed.job_status = Some(JobStatus::Waiting);
        assert!(!observed.closed_at_scored_record());
        observed.job_status = Some(JobStatus::Failed);
        assert!(!observed.closed_at_scored_record());
        observed.job_status = Some(JobStatus::Abandoned);
        assert!(!observed.closed_at_scored_record());
    }

    #[test]
    fn an_incomplete_native_page_never_proves_absence_of_reservation() {
        let mut observed = NativeBudgetObservation {
            page_exhausted: false,
            root_ledgers: vec![],
        };
        assert!(!observed.no_native_reservations_observed());
        observed.page_exhausted = true;
        assert!(observed.no_native_reservations_observed());
        observed.root_ledgers.push(NativeBudgetReservation {
            scope_digest: "scope".into(),
            reserved: BudgetCost::default(),
            charged_used: None,
            effective_limits: None,
            amended: None,
            blocked: None,
            active_operations: 0,
            active_children: 1,
        });
        assert!(!observed.no_native_reservations_observed());
        observed.root_ledgers[0].active_children = 0;
        observed.root_ledgers[0].reserved.tool_calls = 2;
        assert!(!observed.no_native_reservations_observed());
    }
}
