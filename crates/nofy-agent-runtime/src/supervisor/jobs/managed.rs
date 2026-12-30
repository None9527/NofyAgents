//! Durable management admission uses the existing job transaction and root
//! lease. A network request never owns the lifetime of a model/tool execution.
use super::*;
use crate::program::RunSnapshot;
mod abandonment;
pub(in crate::supervisor) mod actions;
pub use abandonment::Abandonment;
#[cfg(feature = "sqlite")]
pub(in crate::supervisor) use abandonment::ensure_thread_open;
#[cfg(feature = "workflow")]
mod human;
#[cfg(feature = "workflow")]
pub use human::{HumanRecoveryPage, HumanRecoveryTarget};
#[cfg(feature = "sqlite")]
mod query;
#[cfg(feature = "sqlite")]
pub(in crate::supervisor) use query::RUNNABLE_JOB;
pub(super) mod sessions;
use crate::system::{CompiledSystem, bounded_name, content_digest};

/// A system may add constraints beyond the host floor. Only accepted managed
/// jobs use this context; generic SDK snapshot restore retains exact matching.
pub(super) fn restore_scope(
    snapshot: &RunSnapshot,
    host: &crate::registry::ModuleRegistry,
) -> Result<crate::registry::ModuleRegistry, Error> {
    use crate::program::ProgramSnapshot;
    let (policies, governance) = match &snapshot.program {
        ProgramSnapshot::Agent { snapshot: s } => (&s.required_policies, &s.required_governance),
        ProgramSnapshot::Tool { snapshot: s, .. } => (&s.required_policies, &s.required_governance),
        ProgramSnapshot::Event { snapshot: s } => {
            (&s.host.required_policies, &s.host.required_governance)
        }
        #[cfg(feature = "workflow")]
        ProgramSnapshot::Workflow { snapshot: s, .. } => {
            (&s.required_policies, &s.required_governance)
        }
    };
    if !host
        .required_policies()
        .iter()
        .all(|r| policies.contains(r))
        || !host
            .required_governance()
            .iter()
            .all(|r| governance.contains(r))
    {
        return Err(Error::Composition(
            "managed snapshot is missing a current host floor".into(),
        ));
    }
    let mut scope = host.without_definitions();
    for reference in policies {
        scope.require_policy(reference.clone());
    }
    for reference in governance {
        scope.require_governance(reference.clone());
    }
    Ok(scope)
}

pub use crate::runtime_contract::{ManagedCommand, ManagedRun, ManagedRunRequest, RunCommand};

struct PreparedAction {
    #[cfg(feature = "workflow")]
    human: Option<Result<crate::workflow::compile::CompiledWorkflow, Error>>,
}

pub use crate::runtime_contract::{ManagedAction, ManagedActionRecord};

#[cfg(feature = "sqlite")]
use crate::runtime_contract::SavedActionResult as ActionResult;
pub(super) fn request_digest(request: &ManagedRunRequest) -> Result<String, Error> {
    crate::runtime_contract::managed_request_digest(request)
}

#[cfg(feature = "sqlite")]
const MANAGED_RUN_CAPACITY: u64 = 10_000;
#[cfg(feature = "sqlite")]
const MANAGED_RUN_PRUNE_BATCH: usize = 256;
#[cfg(feature = "sqlite")]
const MANAGED_RUN_PRUNE_SCAN_PAGE: i64 = 512;

#[cfg(feature = "sqlite")]
const PRUNABLE_MANAGED_RUNS_SQL: &str = "SELECT j.sequence, j.run_id, j.status,
    (
        SELECT p.payload
        FROM agent_runtime_threads t
        JOIN agent_runtime_checkpoints p ON p.key = t.key
        WHERE t.key = j.thread_key AND t.active_run = j.run_id
    ), j.thread_key
FROM agent_runtime_jobs j
WHERE j.managed_payload IS NOT NULL
  AND j.sequence > ?1
  AND (?2 IS NULL OR j.run_id != ?2)
  AND j.status IN ('closed', 'cancelled', 'abandoned', 'failed')
  AND NOT EXISTS (
      SELECT 1 FROM agent_runtime_runs r
      WHERE r.id = j.run_id
        AND json_valid(r.payload)
        AND json_extract(r.payload, '$.status') IN ('running', 'paused')
  )
  AND NOT EXISTS (
      SELECT 1 FROM agent_runtime_commands a
      WHERE a.scope = '' AND a.kind != 'cancel'
        AND a.run_id = j.run_id AND a.result IS NULL
  )
  AND NOT EXISTS (
      SELECT 1 FROM agent_runtime_approvals ap
      WHERE ap.decision IS NULL
        AND (
            ap.run_id = j.run_id
            OR EXISTS (
                SELECT 1 FROM agent_runtime_children c
                WHERE c.root_id = j.run_id AND c.mode = 'attached'
                  AND c.run_id = ap.run_id
            )
        )
  )
  AND NOT EXISTS (
      SELECT 1 FROM agent_runtime_commands k
      WHERE k.kind = 'cancel' AND k.acknowledged = 0
        AND json_valid(k.address)
        AND json_extract(k.address, '$.root_run_id') = j.run_id
  )
  AND NOT EXISTS (
      SELECT 1 FROM agent_runtime_children c
      WHERE c.root_id = j.run_id AND c.mode = 'attached'
        AND json_valid(c.payload)
        AND json_extract(c.payload, '$.status') IN ('running', 'paused')
  )
  AND NOT EXISTS (
      SELECT 1 FROM agent_runtime_leases l
      WHERE l.key = j.thread_key AND l.expires_ms > ?3
  )
  AND NOT EXISTS (
      SELECT 1 FROM agent_runtime_children w
      JOIN agent_runtime_jobs wj ON wj.run_id = w.run_id
      WHERE w.mode = 'background'
        AND (w.run_id = j.run_id OR w.origin_run_id = j.run_id)
        AND wj.status NOT IN ('closed', 'cancelled', 'abandoned', 'failed')
  )
ORDER BY j.sequence ASC
LIMIT ?4";

#[cfg(feature = "sqlite")]
pub(in crate::supervisor::jobs::managed) fn ensure_managed_run_capacity(
    tx: &rusqlite::Transaction<'_>,
    now: u64,
    protected_run: Option<&str>,
) -> Result<(), Error> {
    let count: u64 = tx
        .query_row(
            "SELECT COUNT(*) FROM agent_runtime_jobs WHERE managed_payload IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .map_err(db_error)?;
    if count < MANAGED_RUN_CAPACITY {
        return Ok(());
    }
    let needed = usize::try_from(count.saturating_sub(MANAGED_RUN_CAPACITY).saturating_add(1))
        .unwrap_or(usize::MAX);
    let target = needed.max(MANAGED_RUN_PRUNE_BATCH);
    let now_i64 = i64::try_from(now).map_err(db_error)?;
    let mut prunable = Vec::with_capacity(target.min(MANAGED_RUN_PRUNE_BATCH));
    let mut last_sequence = 0i64;
    let mut stmt = tx
        .prepare_cached(PRUNABLE_MANAGED_RUNS_SQL)
        .map_err(db_error)?;
    while prunable.len() < target {
        let batch = stmt
            .query_map(
                params![
                    last_sequence,
                    protected_run,
                    now_i64,
                    MANAGED_RUN_PRUNE_SCAN_PAGE
                ],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                },
            )
            .map_err(db_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_error)?;
        let exhausted = (batch.len() as i64) < MANAGED_RUN_PRUNE_SCAN_PAGE;
        for (sequence, run_id, status, active_checkpoint, thread_key) in batch {
            last_sequence = sequence;
            if status == "failed"
                && let Some(payload) = active_checkpoint
            {
                let settled = crate::durable::decode_checkpoint_payload(tx, &thread_key, &payload)
                    .is_ok_and(|cp| !cp.state.has_pending_work());
                if !settled {
                    continue;
                }
            }
            prunable.push(run_id);
            if prunable.len() >= target {
                break;
            }
        }
        if exhausted {
            break;
        }
    }
    drop(stmt);
    let mut clear_managed = tx
        .prepare_cached(
            "UPDATE agent_runtime_jobs SET managed_digest = NULL, managed_payload = NULL
             WHERE run_id = ?1 AND managed_payload IS NOT NULL",
        )
        .map_err(db_error)?;
    let mut delete_owner = tx
        .prepare_cached(
            "DELETE FROM agent_runtime_children WHERE mode = 'background' AND run_id = ?1",
        )
        .map_err(db_error)?;
    let mut pruned = 0u64;
    for run_id in &prunable {
        pruned = pruned.saturating_add(clear_managed.execute([run_id]).map_err(db_error)? as u64);
        delete_owner.execute([run_id]).map_err(db_error)?;
    }
    if count.saturating_sub(pruned) >= MANAGED_RUN_CAPACITY {
        return Err(Error::Checkpoint("managed run capacity exceeded".into()));
    }
    Ok(())
}

#[cfg(feature = "sqlite")]
pub(in crate::supervisor) fn read_request(
    tx: &rusqlite::Transaction<'_>,
    run: &str,
) -> Result<Option<ManagedRunRequest>, Error> {
    let row: Option<(Option<String>, Option<String>)> = tx
        .query_row(
            "SELECT managed_digest, managed_payload FROM agent_runtime_jobs WHERE run_id = ?1",
            [run],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(db_error)?;
    match row {
        Some((Some(hash), Some(payload))) => {
            let request: ManagedRunRequest = serde_json::from_str(&payload).map_err(db_error)?;
            if request.run_id != run || request_digest(&request)? != hash {
                return Err(Error::Checkpoint(
                    "managed run request identity changed".into(),
                ));
            }
            Ok(Some(request))
        }
        Some((None, None)) | None => Ok(None),
        Some(_) => Err(Error::Checkpoint(
            "managed run request metadata incomplete".into(),
        )),
    }
}

#[cfg(feature = "sqlite")]
pub(super) fn attach_managed_request(
    tx: &rusqlite::Transaction<'_>,
    request: &ManagedRunRequest,
    hash: &str,
) -> Result<(), Error> {
    let payload = serde_json::to_string(request).map_err(db_error)?;
    tx.execute(
        "UPDATE agent_runtime_jobs SET managed_digest = ?1, managed_payload = ?2
         WHERE run_id = ?3 AND managed_payload IS NULL",
        params![hash, payload, request.run_id],
    )
    .map_err(db_error)?;
    Ok(())
}

impl<A: RuntimeAuthority> RunSupervisor<A> {
    /// Both the exact public request and existing frozen Program job commit
    /// together. Existing IDs never select a newly activated release.
    pub async fn submit_managed(
        &self,
        request: ManagedRunRequest,
        system: &CompiledSystem,
    ) -> Result<ManagedRun, Error> {
        self.submit_owned_work(request, system, None)
            .await
            .map(|receipt| receipt.run)
    }

    pub(in crate::supervisor) async fn submit_owned_work(
        &self,
        request: ManagedRunRequest,
        system: &CompiledSystem,
        ownership: Option<crate::supervisor::work::WorkOwnership>,
    ) -> Result<ManagedAdmission, Error> {
        request_digest(&request)?;
        if request.system != system.bundle.document.name || request.release != system.bundle.digest
        {
            return Err(Error::Composition(
                "managed run release/system mismatch".into(),
            ));
        }
        let prior = if ownership.is_some() {
            self.store.execution_job(&request.run_id).await?
        } else {
            None
        };
        let submission = if let Some(prior) = prior {
            // Replay uses the exact previously accepted program; native
            // admission rechecks the original command, parent and request.
            prior.submission.without_resource_root()
        } else {
            let origin = if let Some(work) = &ownership {
                Some(
                    self.store
                        .execution_job(&work.origin)
                        .await?
                        .ok_or_else(|| Error::Checkpoint("background origin job missing".into()))?
                        .submission
                        .snapshot,
                )
            } else {
                None
            };
            let source = system.clone();
            let name = request.program.clone();
            let parameters = request.parameters.clone();
            let program = tokio::task::spawn_blocking(move || {
                if let Some(origin) = origin {
                    source.background_program(&name, parameters, &origin)
                } else {
                    source.program_with_parameters(&name, parameters)
                }
            })
            .await
            .map_err(|e| Error::Checkpoint(format!("run parameter binding failed: {e}")))??;
            ProgramSubmission::for_program(
                &program,
                &request.thread_id,
                &request.run_id,
                request.input.clone(),
            )?
        };
        self.store
            .enqueue_managed_job(request, submission, ownership)
            .await
    }
}

#[cfg(feature = "sqlite")]
impl SqliteStore {
    pub(super) async fn enqueue_managed_job_native(
        &self,
        request: ManagedRunRequest,
        submission: ProgramSubmission,
        ownership: Option<OwnedWorkAdmission<Lease>>,
    ) -> Result<ManagedAdmission, Error> {
        submission.require_unbound_resource_root()?;
        let hash = request_digest(&request)?;
        if submission.run_id != request.run_id
            || submission.thread_id != request.thread_id
            || submission.input != request.input
        {
            return Err(Error::Checkpoint(
                "prepared managed submission identity changed".into(),
            ));
        }
        if let Some(work) = &ownership {
            let digest =
                content_digest(&("nofy.background/v1", &work.session_id, &work.command_id))?;
            if work.work_id != format!("work:{digest}")
                || request.run_id != format!("work-run:{digest}")
                || request.thread_id != request.run_id
            {
                return Err(Error::Checkpoint("background work identity changed".into()));
            }
            let kind = match &submission.snapshot.program {
                crate::program::ProgramSnapshot::Agent { .. } => "agent",
                #[cfg(feature = "workflow")]
                crate::program::ProgramSnapshot::Workflow { .. } => "workflow",
                _ => {
                    return Err(Error::Composition(
                        "background work requires Agent or Workflow".into(),
                    ));
                }
            };
            if work.kind != kind {
                return Err(Error::Checkpoint("background work kind changed".into()));
            }
        }
        let clock = self.clock.clone();
        self.transaction(move |tx| {
            let now = clock.now_ms();
            let mut submission = submission;
            if let Some(ownership) = &ownership {
                ownership.admit(tx, &request, &hash, now)?;
                if let Some((_, _, old, _)) = load(tx, &request.run_id)? {
                    if let Some(root) = old.submission.resource_root_run_id() {
                        submission
                            .bind_resource_root(root.to_owned(), old.submission.resource_depth())?;
                    }
                } else {
                    let (_, _, origin, _) = load(tx, &ownership.origin)?
                        .ok_or_else(|| Error::Checkpoint("background origin job missing".into()))?;
                    submission
                        .snapshot
                        .verify_background_governance(&origin.submission.snapshot)?;
                    let depth = origin
                        .submission
                        .resource_depth()
                        .checked_add(1)
                        .ok_or_else(|| {
                            Error::Composition("background resource depth overflow".into())
                        })?;
                    submission.bind_resource_root(
                        sessions::resource_root_for_run(tx, &ownership.origin)?,
                        depth,
                    )?;
                }
            }
            if let Some(previous) = read_request(tx, &request.run_id)? {
                if request_digest(&previous)? != hash {
                    return Err(Error::Checkpoint(
                        "managed run ID reused with different request".into(),
                    ));
                }
            } else {
                ensure_managed_run_capacity(
                    tx,
                    now,
                    ownership.as_ref().map(|item| item.origin.as_str()),
                )?;
                // A pre-existing unmanaged job is never adopted by an API call.
                if load(tx, &request.run_id)?.is_some() {
                    return Err(Error::Checkpoint(
                        "run ID belongs to an unmanaged job".into(),
                    ));
                }
            }
            let job = insert(tx, Saved { submission }, now, false)?;
            attach_managed_request(tx, &request, &hash)?;
            let parent_work_id = ownership
                .as_ref()
                .map(|_| crate::supervisor::work::persisted_work_parent(tx, &request.run_id))
                .transpose()?;
            Ok(ManagedAdmission {
                run: ManagedRun {
                    sequence: job.sequence,
                    request,
                    status: job.status,
                },
                parent_work_id,
            })
        })
        .await
    }
}
