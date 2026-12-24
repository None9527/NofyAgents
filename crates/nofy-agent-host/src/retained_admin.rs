//! Trusted operator-only administrative access to an existing placed runtime.
//! No KernelHost, Loader, catalog, model registry construction, process-session
//! recovery or normal worker is opened here.
use crate::{HostError, Result, loader};
use nofy_agent_runtime::{
    durable::SqliteStore,
    history::ExecutionHistoryReader,
    registry::ModuleRegistry,
    runtime_contract::{
        Abandonment, JobStatus, ManagedAction, ManagedActionRecord, RunCommand, RunQueries,
        RuntimeHandle, RuntimeQueries, WorkLifecycle, managed_action_digest, validate_job_run,
    },
    supervisor::RunSupervisor,
    system::content_digest,
};
use serde::{Deserialize, Serialize};
use std::{path::Path, sync::Arc};

/// The original observed native record, independently bound to the managed
/// release and exact queued job. This is not permission to settle effects.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetainedRunBinding {
    pub run_id: String,
    pub thread_id: String,
    pub effective_release: String,
    pub job_sequence: u64,
    pub submission_digest: String,
    pub execution_record_digest: String,
    pub status: JobStatus,
}

pub struct RetainedRuntimeAdmin {
    runtime: RuntimeHandle,
    _execution_guard: loader::runtime_history::HistoryLease,
    _directory_guard: nofy_fs::private::PrivateDirGuard,
}
fn changed() -> HostError {
    HostError::Invalid("retained native run identity or recorded disposition changed".into())
}
fn forbidden() -> HostError {
    HostError::Invalid(
        "retained administration requires an explicit acknowledged abandonment".into(),
    )
}
impl RetainedRuntimeAdmin {
    /// The caller is a trusted operator/provider that already owns the case
    /// guard. Network runtime state requires a separately bound provider; do
    /// not rediscover it or fall back to a new local SQLite authority.
    pub async fn open_existing(state_dir: &Path) -> Result<Self> {
        let path = state_dir.to_owned();
        tokio::task::spawn_blocking(move || {
            let directory_guard = nofy_fs::private::verify_private_dir(&path)
                .map_err(|e| HostError::Unavailable(format!("retained runtime directory: {e}")))?;
            let path = std::fs::canonicalize(&path)
                .map_err(|e| HostError::Unavailable(format!("retained runtime directory: {e}")))?;
            if loader::Loader::network_binding_exists(&path)? {
                return Err(HostError::Invalid(
                    "retained network runtime requires its original provider".into(),
                ));
            }
            let origin = path.join("runtime.sqlite");
            let history = Arc::new(loader::runtime_history::Control::open_retained(
                &path, &origin,
            )?);
            let execution_guard = history.exclusive_execution()?;
            if !history.view()?.writable {
                return Err(changed());
            }
            let admission = Arc::new(loader::admission::LoaderAdmission::open_existing(&path)?);
            let store = SqliteStore::open_existing_placed(&origin, history, admission)?;
            Ok(Self {
                runtime: RuntimeHandle::erase(store),
                _execution_guard: execution_guard,
                _directory_guard: directory_guard,
            })
        })
        .await
        .map_err(|e| HostError::Unavailable(e.to_string()))?
    }

    /// Advisory native observation only; not a mutable authority handle.
    pub fn queries(&self) -> &dyn RuntimeQueries {
        &self.runtime
    }

    async fn check_job(&self, binding: &RetainedRunBinding) -> Result<JobStatus> {
        if !matches!(binding.status, JobStatus::Waiting | JobStatus::Failed) {
            return Err(forbidden());
        }
        let job = self
            .runtime
            .execution_job(&binding.run_id)
            .await?
            .ok_or_else(changed)?;
        let managed = self
            .runtime
            .managed_run(&binding.run_id)
            .await?
            .ok_or_else(changed)?;
        let record = self
            .runtime
            .execution_record(&binding.run_id)
            .await?
            .ok_or_else(changed)?;
        if job.submission.run_id != binding.run_id
            || job.submission.thread_id != binding.thread_id
            || managed.request.run_id != binding.run_id
            || managed.request.thread_id != binding.thread_id
            || managed.request.release != binding.effective_release
            || managed.sequence != job.sequence
            || job.sequence != binding.job_sequence
            || job.digest != binding.submission_digest
            || managed.status != job.status
        {
            return Err(changed());
        }
        validate_job_run(&record, &job.submission, &job.digest)?;
        if job.status != JobStatus::Abandoned
            && (job.status != binding.status
                || content_digest(&record)? != binding.execution_record_digest)
        {
            return Err(changed());
        }
        Ok(job.status)
    }

    /// Exactly one explicit native command. A finished receipt is accepted
    /// only if it is also the authority's stored Abandonment for the same
    /// run, original submission, reason and command identifier.
    pub async fn abandon_exact(
        &self,
        binding: &RetainedRunBinding,
        action: ManagedAction,
    ) -> Result<Abandonment> {
        let RunCommand::Abandon {
            reason,
            acknowledge_unresolved: true,
        } = &action.command
        else {
            return Err(forbidden());
        };
        if action.run_id != binding.run_id {
            return Err(changed());
        }
        let digest = managed_action_digest(&action)?;
        let status = self.check_job(binding).await?;
        let existing = self.runtime.managed_action(&action.command_id).await?;
        if let Some(existing) = &existing
            && managed_action_digest(&existing.action)? != digest
        {
            return Err(changed());
        }
        let record = if status == JobStatus::Abandoned {
            existing.filter(|r| r.finished).ok_or_else(changed)?
        } else {
            // The exclusive execution guard prevents normal Host dispatch.
            // Existing native enqueue and lease-fenced administrative action
            // still arbitrate idempotence and root ownership.
            self.runtime.enqueue_work_action(action.clone()).await?;
            RunSupervisor::new(self.runtime.clone())
                .execute_managed_action(&ModuleRegistry::default(), &action.command_id)
                .await?
        };
        let receipt = exact_receipt(binding, &action, &record, reason)?;
        let native = self
            .runtime
            .abandonment(&binding.run_id)
            .await?
            .ok_or_else(changed)?;
        if content_digest(&native)? != content_digest(&receipt)?
            || self.check_job(binding).await? != JobStatus::Abandoned
        {
            return Err(changed());
        }
        Ok(receipt)
    }
}

fn exact_receipt(
    binding: &RetainedRunBinding,
    action: &ManagedAction,
    record: &ManagedActionRecord,
    reason: &str,
) -> Result<Abandonment> {
    let receipt = record.abandonment.as_ref().ok_or_else(changed)?;
    if !record.finished
        || record.error.is_some()
        || record.outcome.is_some()
        || managed_action_digest(&record.action)? != managed_action_digest(action)?
        || receipt.schema_version != 1
        || receipt.command_id != action.command_id
        || receipt.run_id != binding.run_id
        || receipt.thread_id != binding.thread_id
        || receipt.submission_digest != binding.submission_digest
        || receipt.reason != reason
    {
        return Err(changed());
    }
    Ok(receipt.clone())
}
