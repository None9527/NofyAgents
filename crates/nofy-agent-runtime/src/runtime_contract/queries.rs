//! Read-facing domain ports. A deployed Host binds every port to the same
//! authoritative runtime instance; these are not independently selectable databases.
//! All projections are bounded by the native contract and do not authorize mutations.
use super::*;
use crate::{
    Error,
    governance::BudgetScope,
    history::ExecutionHistoryReader,
    mailbox::{InputAddress, MailDelivery},
};
use serde_json::Value;
use std::time::Duration;

/// One committed read of the job lifecycle, execution result and child
/// summary. Reading these independently can publish a terminal result with
/// the preceding running status across a worker commit.
#[derive(Clone, Debug)]
pub struct RunResultSnapshot {
    pub job_status: JobStatus,
    pub record: Option<crate::history::ExecutionRecord>,
    pub children_by_status: std::collections::BTreeMap<String, u64>,
}

#[async_trait::async_trait]
pub trait RunQueries: Send + Sync {
    async fn managed_run(&self, run_id: &str) -> Result<Option<ManagedRun>, Error>;
    async fn managed_runs(&self, after: u64, limit: usize) -> Result<Vec<ManagedRun>, Error>;
    async fn managed_queue_heads(
        &self,
        after: u64,
        limit: usize,
    ) -> Result<Vec<(u64, String)>, Error>;
    async fn runnable_managed(&self, limit: usize) -> Result<Vec<ManagedRun>, Error>;
    async fn execution_job(&self, run_id: &str) -> Result<Option<ExecutionJobRecord>, Error>;
    async fn execution_status(&self, run: &str) -> Result<Value, Error>;
    async fn execution_result_snapshot(
        &self,
        run: &str,
    ) -> Result<Option<RunResultSnapshot>, Error>;
    async fn managed_action(&self, id: &str) -> Result<Option<ManagedActionRecord>, Error>;
    async fn managed_action_heads(
        &self,
        after: u64,
        limit: usize,
    ) -> Result<Vec<(u64, String, String)>, Error>;
    async fn pending_managed_actions(
        &self,
        limit: usize,
    ) -> Result<Vec<ManagedActionRecord>, Error>;
    async fn abandonment(&self, run_id: &str) -> Result<Option<Abandonment>, Error>;
    async fn root_recovery_target(&self, root: &str) -> Result<Option<RootRecoveryTarget>, Error>;
    async fn child_recovery_targets(
        &self,
        root: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<ChildRecoveryPage, Error>;
    async fn input_status(
        &self,
        address: &InputAddress,
        input_id: &str,
    ) -> Result<Option<MailDelivery>, Error>;
}

#[async_trait::async_trait]
pub trait SessionQueries: Send + Sync {
    async fn session(&self, id: &str) -> Result<Option<SessionView>, Error>;
    async fn sessions(&self, after: &str, limit: usize) -> Result<Vec<SessionView>, Error>;
    async fn session_state(&self, id: &str) -> Result<Option<SessionState>, Error>;
    async fn session_states(
        &self,
        after: &str,
        limit: usize,
        include_archived: bool,
    ) -> Result<Vec<SessionState>, Error>;
    /// Admitted execution members in original job sequence order. The
    /// enrolled session root is present before execution begins; later jobs
    /// become members when the fenced execution begins after policy allow.
    /// Unstarted denied/failed/queued jobs are not entries in this history.
    /// Their original job and session_policy_admission remain inspectable.
    async fn session_turns(
        &self,
        id: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<SessionTurn>, Error>;
    async fn session_latest_release(&self, id: &str) -> Result<Option<String>, Error>;
    async fn session_turn_receipt(
        &self,
        session: &str,
        run: &str,
    ) -> Result<Option<SessionReceipt>, Error>;
    async fn session_command_receipt(
        &self,
        session: &str,
        id: &str,
    ) -> Result<Option<SessionReceipt>, Error>;
    /// The original verified canonical command, used solely for exact replay
    /// of implicit selectors without resolving a newer active release.
    async fn session_command_request(
        &self,
        _session: &str,
        _id: &str,
    ) -> Result<Option<Value>, Error> {
        Err(Error::Checkpoint(
            "session command request query unsupported by this authority".into(),
        ))
    }
    async fn session_tree(&self, session: &str) -> Result<Value, Error>;
    async fn session_policy_view(&self, id: &str) -> Result<Option<Value>, Error>;
    async fn session_policy_admission(
        &self,
        session: &str,
        run: &str,
    ) -> Result<Option<Value>, Error>;
    async fn project_session_titles(
        &self,
        rows: Vec<SessionState>,
    ) -> Result<Vec<SessionState>, Error>;
    async fn session_title_is_current(&self, session: &str) -> Result<bool, Error>;
}

#[async_trait::async_trait]
pub trait WorkQueries: Send + Sync {
    async fn work_scope_allows(&self, caller: &str, root: &str) -> Result<bool, Error>;
    async fn work_can_control(&self, caller: &str, target_root: &str) -> Result<bool, Error>;
    async fn work_root_run(&self, id: &str) -> Result<String, Error>;
    async fn work_session(&self, run: &str) -> Result<Option<String>, Error>;
    async fn locate_work(&self, id: &str) -> Result<Option<String>, Error>;
    async fn work_list(
        &self,
        root: &str,
        after: Option<String>,
        limit: usize,
    ) -> Result<Option<WorkPage>, Error>;
    async fn session_work_list(
        &self,
        session: &str,
        after: Option<String>,
        limit: usize,
    ) -> Result<SessionWorkPage, Error>;
    async fn work_inspect(&self, root: &str, work: &str) -> Result<Option<WorkNode>, Error>;
    async fn wait_work(
        &self,
        session_scope: bool,
        scope: &str,
        after: Option<String>,
        work_ids: Vec<String>,
        limit: usize,
        timeout: Duration,
    ) -> Result<WorkChanges, Error>;
}

#[async_trait::async_trait]
pub trait GovernanceQueries: Send + Sync {
    async fn pending_approvals(&self, run_id: &str) -> Result<Vec<ApprovalRequest>, Error>;
    async fn pending_approval_options(&self, run_id: &str) -> Result<Vec<PendingApproval>, Error>;
    async fn recorded_approvals(
        &self,
        run_id: &str,
    ) -> Result<Vec<(ApprovalRequest, Option<bool>, String, Option<String>)>, Error>;
    async fn approval_grants(
        &self,
        after: &str,
        limit: usize,
        include_revoked: bool,
    ) -> Result<Vec<ApprovalGrant>, Error>;
    async fn budget_page(&self, after: &str, limit: usize) -> Result<BudgetPage, Error>;
    async fn budget_operation_page(
        &self,
        scope: BudgetScope,
        after: String,
        limit: usize,
    ) -> Result<Value, Error>;
}

/// The Host-facing read port is an intersection over one store, not a routing layer.
pub trait RuntimeQueries:
    ExecutionHistoryReader + RunQueries + SessionQueries + WorkQueries + GovernanceQueries
{
}
impl<
    T: ExecutionHistoryReader + RunQueries + SessionQueries + WorkQueries + GovernanceQueries + ?Sized,
> RuntimeQueries for T
{
}
