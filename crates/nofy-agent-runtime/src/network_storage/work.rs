//! Background work uses the same managed-job admission transaction and native
//! child ownership rail. A session turn is not a parent/supervisor thread.
use super::*;
mod changes;
mod contracts;
mod control;
mod projection;
use crate::{
    runtime_contract::{
        ManagedAdmission, ManagedRun, ManagedRunRequest, OwnedWorkAdmission, ProgramJobRecord,
        ProgramSubmission, managed_request_digest,
    },
    system::{bounded_name, content_digest},
};
#[derive(Clone)]
struct BackgroundOwner {
    run: String,
    work: String,
    session: String,
    origin: String,
    command: String,
    request_digest: String,
    kind: String,
}
fn validate_background(row: &sqlx::any::AnyRow) -> Result<BackgroundOwner, Error> {
    let read = |name| row.try_get::<String, _>(name).map_err(db_error);
    let owner = BackgroundOwner {
        run: read("child_id")?,
        work: read("work_id")?,
        session: read("session_id")?,
        origin: read("origin_id")?,
        command: read("command_id")?,
        request_digest: read("request_digest")?,
        kind: read("kind")?,
    };
    let identity = content_digest(&("nofy.background/v1", &owner.session, &owner.command))?;
    if owner.work != format!("work:{identity}")
        || owner.run != format!("work-run:{identity}")
        || read("root_id")? != owner.run
        || read("root_hash")? != digest_key(&owner.run)
        || read("child_hash")? != digest_key(&owner.run)
        || read("work_hash")? != digest_key(&owner.work)
        || read("session_hash")? != digest_key(&owner.session)
        || read("origin_hash")? != digest_key(&owner.origin)
        || read("mode")? != "background"
        || !matches!(owner.kind.as_str(), "agent" | "workflow")
        || read("payload")? != "{}"
    {
        return Err(invalid("background ownership identity changed"));
    }
    Ok(owner)
}
impl NetworkRuntimeCore {
    async fn background_by_run(
        &self,
        tx: &mut NativeTransaction<'_>,
        run: &str,
    ) -> Result<Option<BackgroundOwner>, Error> {
        let stmt = self.query(
            concat!(
                "SELECT * FROM nofy_runtime_children_v1 WHERE ",
                "root_hash=$1 AND child_hash=$2 AND mode='background'",
            ),
            concat!(
                "SELECT * FROM nofy_runtime_children_v1 WHERE ",
                "root_hash=? AND child_hash=? AND mode='background'",
            ),
        );
        let row = sqlx::query(stmt)
            .bind(digest_key(run))
            .bind(digest_key(run))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        let Some(row) = row else { return Ok(None) };
        let owner = validate_background(&row)?;
        if owner.run != run {
            return Err(invalid("background run identity changed"));
        }
        let request = self
            .managed_request_in_tx(tx, run, false)
            .await?
            .ok_or_else(|| invalid("background work is missing original managed request"))?;
        if managed_request_digest(&request)? != owner.request_digest || request.thread_id != run {
            return Err(invalid("background managed request proof changed"));
        }
        Ok(Some(owner))
    }
    async fn work_membership(
        &self,
        tx: &mut NativeTransaction<'_>,
        run: &str,
    ) -> Result<Option<(String, Option<u64>)>, Error> {
        let stmt = self.query(
            "SELECT session_id FROM nofy_runtime_session_turns_v1 WHERE run_hash=$1",
            "SELECT session_id FROM nofy_runtime_session_turns_v1 WHERE run_hash=?",
        );
        let session = sqlx::query_scalar::<_, String>(stmt)
            .bind(digest_key(run))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        let background = self.background_by_run(tx, run).await?;
        if let Some(id) = session {
            if background.is_some() {
                return Err(invalid(
                    "run cannot belong to session as both turn and background work",
                ));
            }
            let binding = self
                .session_by_id(tx, &id)
                .await?
                .ok_or_else(|| invalid("work session missing"))?;
            let job = self
                .read_job(tx, run, false)
                .await?
                .ok_or_else(|| invalid("session member job missing"))?;
            self.verify_session_member(tx, &binding, &job).await?;
            return Ok(Some((id, Some(job.sequence))));
        }
        if let Some(owner) = background {
            if self.session_by_id(tx, &owner.session).await?.is_none() {
                return Err(invalid("background work owning session missing"));
            }
            return Ok(Some((owner.session, None)));
        }
        Ok(None)
    }

    /// This command commits the checked caller proof, work ownership and
    /// immutable managed submission together. A background branch has a
    /// distinct thread/root, even though its owner is a session.
    pub async fn enqueue_owned_managed_job(
        &self,
        request: ManagedRunRequest,
        submission: ProgramSubmission,
        ownership: Option<OwnedWorkAdmission<Lease>>,
    ) -> Result<ManagedAdmission, Error> {
        submission.require_unbound_resource_root()?;
        let Some(work) = ownership else {
            return self.enqueue_managed_job(request, submission).await;
        };
        let mut submission = submission;
        for id in [&work.session_id, &work.origin, &work.command_id] {
            bounded_name(id)?;
        }
        let identity = content_digest(&("nofy.background/v1", &work.session_id, &work.command_id))?;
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
        if work.work_id != format!("work:{identity}")
            || request.run_id != format!("work-run:{identity}")
            || request.thread_id != request.run_id
            || submission.run_id != request.run_id
            || submission.thread_id != request.thread_id
            || submission.input != request.input
            || work.kind != kind
        {
            return Err(invalid("background work submission identity changed"));
        }
        submission.validate()?;
        let hash = managed_request_digest(&request)?;
        let mut tx = self.begin().await?;
        if let Some(caller) = &work.caller {
            if caller.root_run_id != work.origin {
                return Err(invalid("work caller proof does not match origin"));
            }
            self.check_root(&mut tx, &caller.lease, &caller.root_run_id)
                .await?;
        } else {
            let origin = self
                .read_job(&mut tx, &work.origin, false)
                .await?
                .ok_or_else(|| invalid("work origin job missing"))?;
            self.lock_thread(&mut tx, &origin.submission.thread_key(), false)
                .await?
                .ok_or_else(|| invalid("work origin thread missing"))?;
        }
        // Serialize owner admission for the same session, including distinct
        // background callers, without locking any other caller's lease.
        let stmt = self.query(
            concat!(
                "SELECT session_id FROM nofy_runtime_sessions_v1 WHERE ",
                "session_hash=$1 FOR UPDATE",
            ),
            "SELECT session_id FROM nofy_runtime_sessions_v1 WHERE session_hash=? FOR UPDATE",
        );
        let id = sqlx::query_scalar::<_, String>(stmt)
            .bind(digest_key(&work.session_id))
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?;
        if id.as_deref() != Some(work.session_id.as_str())
            || self
                .work_membership(&mut tx, &work.origin)
                .await?
                .as_ref()
                .map(|m| m.0.as_str())
                != Some(work.session_id.as_str())
        {
            return Err(Error::Composition(
                "work origin is outside the session".into(),
            ));
        }
        if let Some(old) = self.background_by_run(&mut tx, &request.run_id).await? {
            if old.work != work.work_id
                || old.command != work.command_id
                || old.session != work.session_id
                || old.origin != work.origin
                || old.request_digest != hash
            {
                return Err(invalid("work command ID reused with different input"));
            }
            let job = self
                .read_job(&mut tx, &request.run_id, false)
                .await?
                .ok_or_else(|| invalid("background original job missing"))?;
            if let Some(root) = job.submission.resource_root_run_id() {
                submission.bind_resource_root(root.to_owned())?;
            }
            if (crate::runtime_contract::SavedJobSubmission {
                submission: submission.clone(),
            })
            .digest()?
                != job.digest
            {
                return Err(invalid("background job submission changed"));
            }
            let parent = self
                .background_by_run(&mut tx, &old.origin)
                .await?
                .map_or(old.origin, |p| p.work);
            if let Some(caller) = &work.caller {
                self.check_lease(&mut tx, &caller.lease).await?;
            }
            tx.commit().await?;
            return Ok(ManagedAdmission {
                run: ManagedRun {
                    sequence: job.sequence,
                    request,
                    status: job.status,
                },
                parent_work_id: Some(parent),
            });
        }
        let origin = self
            .managed_request_in_tx(&mut tx, &work.origin, false)
            .await?
            .ok_or_else(|| invalid("work origin managed request missing"))?;
        if origin.system != request.system
            || origin.release != request.release
            || self
                .read_job(&mut tx, &request.run_id, false)
                .await?
                .is_some()
        {
            return Err(invalid(
                "work target is outside origin release or run identity already used",
            ));
        }
        let stmt = self.query(
            concat!(
                "SELECT COUNT(*) FROM nofy_runtime_children_v1 WHERE ",
                "session_hash=$1 AND mode='background'",
            ),
            concat!(
                "SELECT COUNT(*) FROM nofy_runtime_children_v1 WHERE ",
                "session_hash=? AND mode='background'",
            ),
        );
        let count: i64 = sqlx::query_scalar(stmt)
            .bind(digest_key(&work.session_id))
            .fetch_one(&mut *tx)
            .await
            .map_err(db_error)?;
        if count < 0 {
            return Err(invalid("invalid background owner capacity"));
        }
        if count >= 64 {
            let needed = count.saturating_sub(64).saturating_add(1).max(16);
            let pruned = self
                .prune_background_owners(&mut tx, &work.session_id, &work.origin, needed)
                .await?;
            if count.saturating_sub(pruned) >= 64 {
                return Err(invalid(
                    "background owner capacity exceeded; all remaining work referenced, unsettled or leased",
                ));
            }
        }
        let stmt = self.query(
            concat!(
                "SELECT COUNT(*) FROM nofy_runtime_children_v1 w JOIN ",
                "nofy_runtime_jobs_v1 j ON j.run_hash=w.child_hash WHERE ",
                "w.session_hash=$1 AND w.mode='background' AND j.status ",
                "NOT IN('closed','cancelled','abandoned')",
            ),
            concat!(
                "SELECT COUNT(*) FROM nofy_runtime_children_v1 w JOIN ",
                "nofy_runtime_jobs_v1 j ON j.run_hash=w.child_hash WHERE ",
                "w.session_hash=? AND w.mode='background' AND j.status ",
                "NOT IN('closed','cancelled','abandoned')",
            ),
        );
        let active: i64 = sqlx::query_scalar(stmt)
            .bind(digest_key(&work.session_id))
            .fetch_one(&mut *tx)
            .await
            .map_err(db_error)?;
        if !(0..4).contains(&active) {
            return Err(Error::Composition(
                "session already owns four unsettled background runs".into(),
            ));
        }
        let origin_job = self
            .read_job(&mut tx, &work.origin, false)
            .await?
            .ok_or_else(|| invalid("background origin job missing"))?;
        submission
            .snapshot
            .verify_background_governance(&origin_job.submission.snapshot)?;
        let resource_root = self.resource_root_for_run(&mut tx, &work.origin).await?;
        submission.bind_resource_root(resource_root)?;
        let job: ProgramJobRecord = self
            .enqueue_job_in_tx(&mut tx, submission, Some((&request, &hash)), false)
            .await?;
        let run = &request.run_id;
        let stmt = self.query(
            concat!(
                "INSERT INTO nofy_runtime_children_v1(root_hash,root_id,c",
                "hild_hash,child_id,mode,work_hash,work_id,session_hash,s",
                "ession_id,origin_hash,origin_id,command_id,request_diges",
                "t,kind,payload) VALUES($1,$2,$3,$4,'background',$5,$6,$7",
                ",$8,$9,$10,$11,$12,$13,'{}')",
            ),
            concat!(
                "INSERT INTO nofy_runtime_children_v1(root_hash,root_id,c",
                "hild_hash,child_id,mode,work_hash,work_id,session_hash,s",
                "ession_id,origin_hash,origin_id,command_id,request_diges",
                "t,kind,payload) VALUES(?,?,?,?,'background',?,?,?,?,?,?,",
                "?,?,?, '{}')",
            ),
        );
        sqlx::query(stmt)
            .bind(digest_key(run))
            .bind(run)
            .bind(digest_key(run))
            .bind(run)
            .bind(digest_key(&work.work_id))
            .bind(&work.work_id)
            .bind(digest_key(&work.session_id))
            .bind(&work.session_id)
            .bind(digest_key(&work.origin))
            .bind(&work.origin)
            .bind(&work.command_id)
            .bind(hash)
            .bind(kind)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?;
        let parent = self
            .background_by_run(&mut tx, &work.origin)
            .await?
            .map_or(work.origin, |p| p.work);
        if let Some(caller) = &work.caller {
            self.check_lease(&mut tx, &caller.lease).await?;
        }
        tx.commit().await?;
        Ok(ManagedAdmission {
            run: ManagedRun {
                sequence: job.sequence,
                request,
                status: job.status,
            },
            parent_work_id: Some(parent),
        })
    }
    async fn prune_background_owners(
        &self,
        tx: &mut NativeTransaction<'_>,
        session: &str,
        protected: &str,
        needed: i64,
    ) -> Result<i64, Error> {
        let stmt = self.query(
            concat!(
                "SELECT w.child_id FROM nofy_runtime_children_v1 w JOIN ",
                "nofy_runtime_jobs_v1 j ON j.run_hash=w.child_hash WHERE ",
                "w.session_hash=$1 AND w.mode='background' AND ",
                "w.child_hash<>$2 AND j.status ",
                "IN('closed','cancelled','abandoned') ORDER BY j.job_seq ",
                "LIMIT 64",
            ),
            concat!(
                "SELECT w.child_id FROM nofy_runtime_children_v1 w JOIN ",
                "nofy_runtime_jobs_v1 j ON j.run_hash=w.child_hash WHERE ",
                "w.session_hash=? AND w.mode='background' AND ",
                "w.child_hash<>? AND j.status ",
                "IN('closed','cancelled','abandoned') ORDER BY j.job_seq ",
                "LIMIT 64",
            ),
        );
        let candidates = sqlx::query_scalar::<_, String>(stmt)
            .bind(digest_key(session))
            .bind(digest_key(protected))
            .fetch_all(&mut **tx)
            .await
            .map_err(db_error)?;
        let mut pruned = 0i64;
        for run in candidates {
            if self
                .settled_retention_candidate(tx, &run, false)
                .await?
                .is_none()
            {
                continue;
            }
            let owner = self
                .background_by_run(tx, &run)
                .await?
                .ok_or_else(|| invalid("background retention owner disappeared"))?;
            if owner.session != session || run == protected {
                return Err(invalid("background retention scope changed"));
            }
            let stmt = self.query(
                concat!(
                    "DELETE FROM nofy_runtime_children_v1 WHERE root_hash=$1 ",
                    "AND child_hash=$2 AND mode='background' AND ",
                    "session_hash=$3",
                ),
                concat!(
                    "DELETE FROM nofy_runtime_children_v1 WHERE root_hash=? ",
                    "AND child_hash=? AND mode='background' AND ",
                    "session_hash=?",
                ),
            );
            pruned = pruned.saturating_add(
                sqlx::query(stmt)
                    .bind(digest_key(&run))
                    .bind(digest_key(&run))
                    .bind(digest_key(session))
                    .execute(&mut **tx)
                    .await
                    .map_err(db_error)?
                    .rows_affected() as i64,
            );
            if pruned >= needed {
                break;
            }
        }
        Ok(pruned)
    }
    pub async fn work_session(&self, run: &str) -> Result<Option<String>, Error> {
        bounded_name(run)?;
        let mut tx = self.begin().await?;
        let result = self.work_membership(&mut tx, run).await?.map(|m| m.0);
        tx.commit().await?;
        Ok(result)
    }
    pub async fn work_root_run(&self, id: &str) -> Result<String, Error> {
        bounded_name(id)?;
        let mut tx = self.begin().await?;
        let stmt = self.query(
            "SELECT * FROM nofy_runtime_children_v1 WHERE work_hash=$1 AND mode='background'",
            "SELECT * FROM nofy_runtime_children_v1 WHERE work_hash=? AND mode='background'",
        );
        let row = sqlx::query(stmt)
            .bind(digest_key(id))
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?;
        let root = if let Some(row) = row {
            let owner = validate_background(&row)?;
            if owner.work != id || self.background_by_run(&mut tx, &owner.run).await?.is_none() {
                return Err(invalid("work locator identity changed"));
            }
            owner.run
        } else {
            id.into()
        };
        tx.commit().await?;
        Ok(root)
    }
    pub async fn work_scope_allows(&self, caller: &str, root: &str) -> Result<bool, Error> {
        bounded_name(caller)?;
        bounded_name(root)?;
        if caller == root {
            return Ok(true);
        }
        let mut tx = self.begin().await?;
        let here = self.work_membership(&mut tx, caller).await?;
        let there = self.work_membership(&mut tx, root).await?;
        let allows = match (here, there) {
            (Some((a, seq)), Some((b, target))) if a == b => match (seq, target) {
                (_, None) | (None, Some(_)) => true,
                (Some(a), Some(b)) => b < a,
            },
            _ => false,
        };
        tx.commit().await?;
        Ok(allows)
    }
    pub(super) async fn can_control_work_in_tx(
        &self,
        tx: &mut NativeTransaction<'_>,
        caller: &str,
        target: &str,
    ) -> Result<bool, Error> {
        if caller == target {
            return Ok(false);
        }
        let Some(target_owner) = self.background_by_run(tx, target).await? else {
            return Ok(false);
        };
        let Some((session, seq)) = self.work_membership(tx, caller).await? else {
            return Ok(false);
        };
        if target_owner.session != session {
            return Ok(false);
        }
        if seq.is_some() {
            return Ok(true);
        }
        let mut current = target_owner.origin;
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..64 {
            if current == caller {
                return Ok(true);
            }
            if !seen.insert(current.clone()) {
                return Err(invalid("background ownership contains cycle"));
            }
            let Some(owner) = self.background_by_run(tx, &current).await? else {
                return Ok(false);
            };
            if owner.session != session {
                return Err(invalid("background ancestry crosses session"));
            }
            current = owner.origin;
        }
        Err(invalid("background ancestry exceeds authority capacity"))
    }
    pub async fn work_can_control(&self, caller: &str, target: &str) -> Result<bool, Error> {
        bounded_name(caller)?;
        bounded_name(target)?;
        let mut tx = self.begin().await?;
        let result = self.can_control_work_in_tx(&mut tx, caller, target).await?;
        tx.commit().await?;
        Ok(result)
    }
}
