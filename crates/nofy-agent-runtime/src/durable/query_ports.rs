//! SQLite implementation of the whole read surface.
use super::SqliteStore;
use crate::{
    Error,
    governance::BudgetScope,
    mailbox::{InputAddress, MailDelivery, MailboxSender},
    runtime_contract::*,
};
use serde_json::Value;
use std::time::Duration;

#[async_trait::async_trait]
impl RunQueries for SqliteStore {
    async fn managed_run(&self, run_id: &str) -> Result<Option<ManagedRun>, Error> {
        SqliteStore::managed_run(self, run_id).await
    }
    async fn managed_runs(&self, after: u64, limit: usize) -> Result<Vec<ManagedRun>, Error> {
        SqliteStore::managed_runs(self, after, limit).await
    }
    async fn managed_queue_heads(
        &self,
        after: u64,
        limit: usize,
    ) -> Result<Vec<(u64, String)>, Error> {
        SqliteStore::managed_queue_heads(self, after, limit).await
    }
    async fn runnable_managed(&self, limit: usize) -> Result<Vec<ManagedRun>, Error> {
        SqliteStore::runnable_managed(self, limit).await
    }
    async fn execution_job(&self, run_id: &str) -> Result<Option<ExecutionJobRecord>, Error> {
        SqliteStore::execution_job(self, run_id).await
    }
    async fn execution_status(&self, run: &str) -> Result<Value, Error> {
        SqliteStore::execution_status(self, run).await
    }
    async fn execution_result_snapshot(
        &self,
        run: &str,
    ) -> Result<Option<RunResultSnapshot>, Error> {
        SqliteStore::execution_result_snapshot(self, run).await
    }
    async fn managed_action(&self, id: &str) -> Result<Option<ManagedActionRecord>, Error> {
        SqliteStore::managed_action(self, id).await
    }
    async fn managed_action_heads(
        &self,
        after: u64,
        limit: usize,
    ) -> Result<Vec<(u64, String, String)>, Error> {
        SqliteStore::managed_action_heads(self, after, limit).await
    }
    async fn pending_managed_actions(
        &self,
        limit: usize,
    ) -> Result<Vec<ManagedActionRecord>, Error> {
        SqliteStore::pending_managed_actions(self, limit).await
    }
    async fn abandonment(&self, run_id: &str) -> Result<Option<Abandonment>, Error> {
        SqliteStore::abandonment(self, run_id).await
    }
    async fn root_recovery_target(&self, root: &str) -> Result<Option<RootRecoveryTarget>, Error> {
        SqliteStore::root_recovery_target(self, root).await
    }
    async fn child_recovery_targets(
        &self,
        root: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<ChildRecoveryPage, Error> {
        SqliteStore::child_recovery_targets(self, root, after, limit).await
    }
    async fn input_status(
        &self,
        address: &InputAddress,
        input_id: &str,
    ) -> Result<Option<MailDelivery>, Error> {
        MailboxSender::input_status(self, address, input_id).await
    }
}

#[async_trait::async_trait]
impl SessionQueries for SqliteStore {
    async fn session(&self, id: &str) -> Result<Option<SessionView>, Error> {
        SqliteStore::session(self, id).await
    }
    async fn sessions(&self, after: &str, limit: usize) -> Result<Vec<SessionView>, Error> {
        SqliteStore::sessions(self, after, limit).await
    }
    async fn session_state(&self, id: &str) -> Result<Option<SessionState>, Error> {
        SqliteStore::session_state(self, id).await
    }
    async fn session_states(
        &self,
        after: &str,
        limit: usize,
        include_archived: bool,
    ) -> Result<Vec<SessionState>, Error> {
        SqliteStore::session_states(self, after, limit, include_archived).await
    }
    async fn session_turns(
        &self,
        id: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<SessionTurn>, Error> {
        SqliteStore::session_turns(self, id, after, limit).await
    }
    async fn session_latest_release(&self, id: &str) -> Result<Option<String>, Error> {
        SqliteStore::session_latest_release(self, id).await
    }
    async fn session_turn_receipt(
        &self,
        session: &str,
        run: &str,
    ) -> Result<Option<SessionReceipt>, Error> {
        SqliteStore::session_turn_receipt(self, session, run).await
    }
    async fn session_command_receipt(
        &self,
        session: &str,
        id: &str,
    ) -> Result<Option<SessionReceipt>, Error> {
        SqliteStore::session_command_receipt(self, session, id).await
    }
    async fn session_command_request(
        &self,
        session: &str,
        id: &str,
    ) -> Result<Option<Value>, Error> {
        SqliteStore::session_command_request(self, session, id).await
    }
    async fn session_tree(&self, session: &str) -> Result<Value, Error> {
        SqliteStore::session_tree(self, session).await
    }
    async fn session_policy_view(&self, id: &str) -> Result<Option<Value>, Error> {
        SqliteStore::session_policy_view(self, id).await
    }
    async fn session_policy_admission(
        &self,
        session: &str,
        run: &str,
    ) -> Result<Option<Value>, Error> {
        SqliteStore::session_policy_admission(self, session, run).await
    }
    async fn project_session_titles(
        &self,
        rows: Vec<SessionState>,
    ) -> Result<Vec<SessionState>, Error> {
        SqliteStore::project_session_titles(self, rows).await
    }
    async fn session_title_is_current(&self, session: &str) -> Result<bool, Error> {
        SqliteStore::session_title_is_current(self, session).await
    }
}

#[async_trait::async_trait]
impl WorkQueries for SqliteStore {
    async fn work_scope_allows(&self, caller: &str, root: &str) -> Result<bool, Error> {
        SqliteStore::work_scope_allows(self, caller, root).await
    }
    async fn work_can_control(&self, caller: &str, target_root: &str) -> Result<bool, Error> {
        SqliteStore::work_can_control(self, caller, target_root).await
    }
    async fn work_root_run(&self, id: &str) -> Result<String, Error> {
        SqliteStore::work_root_run(self, id).await
    }
    async fn work_session(&self, run: &str) -> Result<Option<String>, Error> {
        SqliteStore::work_session(self, run).await
    }
    async fn locate_work(&self, id: &str) -> Result<Option<String>, Error> {
        SqliteStore::locate_work(self, id).await
    }
    async fn work_list(
        &self,
        root: &str,
        after: Option<String>,
        limit: usize,
    ) -> Result<Option<WorkPage>, Error> {
        SqliteStore::work_list(self, root, after, limit).await
    }
    async fn session_work_list(
        &self,
        session: &str,
        after: Option<String>,
        limit: usize,
    ) -> Result<SessionWorkPage, Error> {
        SqliteStore::session_work_list(self, session, after, limit).await
    }
    async fn work_inspect(&self, root: &str, work: &str) -> Result<Option<WorkNode>, Error> {
        SqliteStore::work_inspect(self, root, work).await
    }
    async fn wait_work(
        &self,
        session_scope: bool,
        scope: &str,
        after: Option<String>,
        work_ids: Vec<String>,
        limit: usize,
        timeout: Duration,
    ) -> Result<WorkChanges, Error> {
        SqliteStore::wait_work(self, session_scope, scope, after, work_ids, limit, timeout).await
    }
}

#[async_trait::async_trait]
impl GovernanceQueries for SqliteStore {
    async fn pending_approvals(&self, run_id: &str) -> Result<Vec<ApprovalRequest>, Error> {
        SqliteStore::pending_approvals(self, run_id).await
    }
    async fn pending_approval_options(&self, run_id: &str) -> Result<Vec<PendingApproval>, Error> {
        SqliteStore::pending_approval_options(self, run_id).await
    }
    async fn recorded_approvals(
        &self,
        run_id: &str,
    ) -> Result<Vec<(ApprovalRequest, Option<bool>, String, Option<String>)>, Error> {
        SqliteStore::recorded_approvals(self, run_id).await
    }
    async fn approval_grants(
        &self,
        after: &str,
        limit: usize,
        include_revoked: bool,
    ) -> Result<Vec<ApprovalGrant>, Error> {
        SqliteStore::approval_grants(self, after, limit, include_revoked).await
    }
    async fn budget_page(&self, after: &str, limit: usize) -> Result<BudgetPage, Error> {
        SqliteStore::budget_page(self, after, limit).await
    }
    async fn budget_operation_page(
        &self,
        scope: BudgetScope,
        after: String,
        limit: usize,
    ) -> Result<Value, Error> {
        SqliteStore::budget_operation_page(self, scope, after, limit).await
    }
}
