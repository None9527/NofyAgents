//! Native managed request/command receipts. These methods use the same
//! run/job/thread transaction as Program admission and terminal settlement.
use super::*;
use crate::{
    RunOutcome,
    history::ExecutionRecord,
    runtime_contract::{
        ActionClaim, ActionReceiptIdentity, ApprovalMode, JobStatus, ManagedAction,
        ManagedActionRecord, ManagedAdmission, ManagedRun, ManagedRunRequest, ProgramSubmission,
        RunCommand, SavedActionResult, managed_action_digest, managed_request_digest,
    },
};

const ACTION_CAPACITY: i64 = 32768;
fn bounded_page(limit: usize) -> Result<i64, Error> {
    if !(1..=256).contains(&limit) {
        return Err(invalid("managed page limit must be 1..=256"));
    }
    Ok(limit as i64)
}
fn decode_request(row: &sqlx::any::AnyRow, run: &str) -> Result<Option<ManagedRunRequest>, Error> {
    let id: String = row.try_get("run_id").map_err(db_error)?;
    let hash: Option<String> = row.try_get("managed_digest").map_err(db_error)?;
    let payload: Option<String> = row.try_get("managed_payload").map_err(db_error)?;
    if id != run {
        return Err(invalid("managed run identity changed"));
    }
    match (hash, payload) {
        (Some(hash), Some(payload)) => {
            let request: ManagedRunRequest = decode(&payload)?;
            if request.run_id != run || managed_request_digest(&request)? != hash {
                return Err(invalid("managed run request identity changed"));
            }
            Ok(Some(request))
        }
        (None, None) => Ok(None),
        _ => Err(invalid("managed run request metadata incomplete")),
    }
}

impl NetworkRuntimeCore {
    pub(super) async fn managed_request_in_tx(
        &self,
        tx: &mut NativeTransaction<'_>,
        root: &str,
        locked: bool,
    ) -> Result<Option<ManagedRunRequest>, Error> {
        let stmt = match (self.dialect, locked) {
            (NetworkDialect::Postgres, true) => {
                concat!(
                    "SELECT run_id,managed_digest,managed_payload FROM ",
                    "nofy_runtime_jobs_v1 WHERE run_hash=$1 FOR UPDATE",
                )
            }
            (NetworkDialect::MySql, true) => {
                concat!(
                    "SELECT run_id,managed_digest,managed_payload FROM ",
                    "nofy_runtime_jobs_v1 WHERE run_hash=? FOR UPDATE",
                )
            }
            (NetworkDialect::Postgres, false) => {
                concat!(
                    "SELECT run_id,managed_digest,managed_payload FROM ",
                    "nofy_runtime_jobs_v1 WHERE run_hash=$1",
                )
            }
            (NetworkDialect::MySql, false) => {
                concat!(
                    "SELECT run_id,managed_digest,managed_payload FROM ",
                    "nofy_runtime_jobs_v1 WHERE run_hash=?",
                )
            }
        };
        let row = sqlx::query(stmt)
            .bind(digest_key(root))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        row.map(|row| decode_request(&row, root))
            .transpose()
            .map(Option::flatten)
    }
    /// Plain managed admission. Ownership/session enrollment are additional
    /// atomic callers of this shared job command, not a side database.
    pub async fn enqueue_managed_job(
        &self,
        request: ManagedRunRequest,
        submission: ProgramSubmission,
    ) -> Result<ManagedAdmission, Error> {
        submission.require_unbound_resource_root()?;
        let hash = managed_request_digest(&request)?;
        if submission.run_id != request.run_id
            || submission.thread_id != request.thread_id
            || submission.input != request.input
        {
            return Err(invalid("prepared managed submission identity changed"));
        }
        let mut tx = self.begin().await?;
        let job = self
            .enqueue_job_in_tx(&mut tx, submission, Some((&request, &hash)), false)
            .await?;
        tx.commit().await?;
        Ok(ManagedAdmission {
            run: ManagedRun {
                sequence: job.sequence,
                request,
                status: job.status,
            },
            parent_work_id: None,
        })
    }
    pub async fn managed_run(&self, id: &str) -> Result<Option<ManagedRun>, Error> {
        let mut tx = self.begin().await?;
        let stmt = self.query(
            concat!(
                "SELECT run_id,job_seq,status,managed_digest,managed_payl",
                "oad FROM nofy_runtime_jobs_v1 WHERE run_hash=$1",
            ),
            concat!(
                "SELECT run_id,job_seq,status,managed_digest,managed_payl",
                "oad FROM nofy_runtime_jobs_v1 WHERE run_hash=?",
            ),
        );
        let row = sqlx::query(stmt)
            .bind(digest_key(id))
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?;
        let run = row.map(|r| decode_managed(&r, id)).transpose()?.flatten();
        tx.commit().await?;
        Ok(run)
    }
    pub async fn managed_runs(&self, after: u64, limit: usize) -> Result<Vec<ManagedRun>, Error> {
        let limit = bounded_page(limit)?;
        let after = i64::try_from(after).map_err(|_| invalid("managed cursor out of range"))?;
        let mut tx = self.begin().await?;
        let stmt = self.query(
            concat!(
                "SELECT run_id,job_seq,status,managed_digest,managed_payl",
                "oad FROM nofy_runtime_jobs_v1 WHERE managed_payload IS ",
                "NOT NULL AND job_seq>$1 ORDER BY job_seq LIMIT $2",
            ),
            concat!(
                "SELECT run_id,job_seq,status,managed_digest,managed_payl",
                "oad FROM nofy_runtime_jobs_v1 WHERE managed_payload IS ",
                "NOT NULL AND job_seq>? ORDER BY job_seq LIMIT ?",
            ),
        );
        let rows = sqlx::query(stmt)
            .bind(after)
            .bind(limit)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_error)?;
        let mut values = Vec::new();
        let mut bytes = 0usize;
        for row in rows {
            let id: String = row.try_get("run_id").map_err(db_error)?;
            let item =
                decode_managed(&row, &id)?.ok_or_else(|| invalid("managed job disappeared"))?;
            bytes = bytes.saturating_add(encode(&item)?.len()).saturating_add(1);
            if bytes > 8 * 1024 * 1024 {
                break;
            }
            values.push(item);
        }
        tx.commit().await?;
        Ok(values)
    }
    pub async fn execution_approval_mode(
        &self,
        lease: &Lease,
        root: &str,
    ) -> Result<Option<ApprovalMode>, Error> {
        let mut tx = self.begin().await?;
        self.check_lease(&mut tx, lease).await?;
        let job = self.read_job(&mut tx, root, false).await?;
        if job
            .as_ref()
            .is_some_and(|job| job.submission.thread_key() != lease.key())
        {
            return Err(invalid("approval mode belongs to another thread"));
        }
        let mode = self
            .managed_request_in_tx(&mut tx, root, false)
            .await?
            .and_then(|request| request.approval_mode);
        self.check_lease(&mut tx, lease).await?;
        tx.commit().await?;
        Ok(mode)
    }

    pub(super) async fn read_action(
        &self,
        tx: &mut NativeTransaction<'_>,
        id: &str,
        locked: bool,
    ) -> Result<Option<ManagedActionRecord>, Error> {
        let stmt = match (self.dialect, locked) {
            (NetworkDialect::Postgres, true) => {
                concat!(
                    "SELECT scope_key,command_id,root_id,kind,command_seq,dig",
                    "est,payload,result FROM nofy_runtime_commands_v1 WHERE ",
                    "scope_hash=$1 AND command_hash=$2 AND kind!='cancel' ",
                    "FOR UPDATE",
                )
            }
            (NetworkDialect::MySql, true) => {
                concat!(
                    "SELECT scope_key,command_id,root_id,kind,command_seq,dig",
                    "est,payload,result FROM nofy_runtime_commands_v1 WHERE ",
                    "scope_hash=? AND command_hash=? AND kind!='cancel' FOR ",
                    "UPDATE",
                )
            }
            (NetworkDialect::Postgres, false) => {
                concat!(
                    "SELECT scope_key,command_id,root_id,kind,command_seq,dig",
                    "est,payload,result FROM nofy_runtime_commands_v1 WHERE ",
                    "scope_hash=$1 AND command_hash=$2 AND kind!='cancel'",
                )
            }
            (NetworkDialect::MySql, false) => {
                concat!(
                    "SELECT scope_key,command_id,root_id,kind,command_seq,dig",
                    "est,payload,result FROM nofy_runtime_commands_v1 WHERE ",
                    "scope_hash=? AND command_hash=? AND kind!='cancel'",
                )
            }
        };
        let row = sqlx::query(stmt)
            .bind(digest_key(""))
            .bind(digest_key(id))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        row.map(|row| decode_action(&row, id)).transpose()
    }

    pub async fn enqueue_work_action(
        &self,
        action: ManagedAction,
    ) -> Result<ManagedActionRecord, Error> {
        let mut tx = self.begin().await?;
        let result = self.enqueue_action_in_tx(&mut tx, action).await?;
        tx.commit().await?;
        Ok(result)
    }
    pub(super) async fn enqueue_action_in_tx(
        &self,
        tx: &mut NativeTransaction<'_>,
        action: ManagedAction,
    ) -> Result<ManagedActionRecord, Error> {
        let hash = managed_action_digest(&action)?;
        if let Some(old) = self.read_action(tx, &action.command_id, false).await? {
            if managed_action_digest(&old.action)? != hash {
                return Err(invalid("management command ID reused"));
            }
            return Ok(old);
        }
        let initial = self
            .read_job(tx, &action.run_id, false)
            .await?
            .ok_or_else(|| invalid("managed run not found"))?;
        self.lock_thread(tx, &initial.submission.thread_key(), false)
            .await?
            .ok_or_else(|| invalid("managed thread missing"))?;
        let job = self
            .read_job(tx, &action.run_id, true)
            .await?
            .ok_or_else(|| invalid("managed run not found"))?;
        if job.digest != initial.digest {
            return Err(invalid("managed job changed"));
        }
        if job.status == JobStatus::Abandoned
            && !matches!(action.command, RunCommand::Abandon { .. })
        {
            return Err(invalid("run was abandoned; its thread is sealed"));
        }
        if self.read_run(tx, &action.run_id, true).await?.is_none() {
            return Err(invalid("managed run has not initialized"));
        }
        let sequence = self.checked_sequence(tx, "command").await?;
        if let Some(old) = self.read_action(tx, &action.command_id, true).await? {
            if managed_action_digest(&old.action)? != hash {
                return Err(invalid("management command ID reused"));
            }
            // Replaying an accepted command creates no additional durable row.
            return Ok(old);
        }
        let scope = digest_key("");
        let count = self.query(
            concat!(
                "SELECT COUNT(*) FROM nofy_runtime_commands_v1 WHERE ",
                "scope_hash=$1 AND kind!='cancel'",
            ),
            concat!(
                "SELECT COUNT(*) FROM nofy_runtime_commands_v1 WHERE ",
                "scope_hash=? AND kind!='cancel'",
            ),
        );
        let count: i64 = sqlx::query_scalar(count)
            .bind(&scope)
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
        if count >= ACTION_CAPACITY {
            let need = count
                .saturating_sub(ACTION_CAPACITY)
                .saturating_add(1)
                .max(128);
            let stmt = self.query(
                concat!(
                    "SELECT command_hash FROM nofy_runtime_commands_v1 WHERE ",
                    "scope_hash=$1 AND kind!='cancel' AND result IS NOT NULL ",
                    "ORDER BY command_seq LIMIT $2 FOR UPDATE",
                ),
                concat!(
                    "SELECT command_hash FROM nofy_runtime_commands_v1 WHERE ",
                    "scope_hash=? AND kind!='cancel' AND result IS NOT NULL ",
                    "ORDER BY command_seq LIMIT ? FOR UPDATE",
                ),
            );
            let keys = sqlx::query_scalar::<_, String>(stmt)
                .bind(&scope)
                .bind(need)
                .fetch_all(&mut **tx)
                .await
                .map_err(db_error)?;
            let delete = self.query(
                concat!(
                    "DELETE FROM nofy_runtime_commands_v1 WHERE ",
                    "scope_hash=$1 AND command_hash=$2 AND result IS NOT NULL",
                ),
                concat!(
                    "DELETE FROM nofy_runtime_commands_v1 WHERE scope_hash=? ",
                    "AND command_hash=? AND result IS NOT NULL",
                ),
            );
            let mut pruned = 0i64;
            for key in keys {
                let result = sqlx::query(delete)
                    .bind(&scope)
                    .bind(key)
                    .execute(&mut **tx)
                    .await
                    .map_err(db_error)?;
                pruned = pruned.saturating_add(result.rows_affected() as i64);
            }
            if count.saturating_sub(pruned) >= ACTION_CAPACITY {
                return Err(invalid("management command capacity exceeded"));
            }
        }
        self.guard_reclaimed_action(tx, &action).await?;
        let stmt = self.query(
            concat!(
                "INSERT INTO nofy_runtime_commands_v1(scope_hash,scope_ke",
                "y,command_hash,command_id,root_hash,root_id,command_seq,",
                "kind,acknowledged,digest,payload) ",
                "VALUES($1,'',$2,$3,$4,$5,$6,$7,0,$8,$9)",
            ),
            concat!(
                "INSERT INTO nofy_runtime_commands_v1(scope_hash,scope_ke",
                "y,command_hash,command_id,root_hash,root_id,command_seq,",
                "kind,acknowledged,digest,payload) ",
                "VALUES(?,'',?,?,?,?,?,?,0,?,?)",
            ),
        );
        sqlx::query(stmt)
            .bind(scope)
            .bind(digest_key(&action.command_id))
            .bind(&action.command_id)
            .bind(digest_key(&action.run_id))
            .bind(&action.run_id)
            .bind(sequence)
            .bind(action.command.kind_str())
            .bind(&hash)
            .bind(encode(&action)?)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        let record = self
            .read_action(tx, &action.command_id, true)
            .await?
            .ok_or_else(|| invalid("management command disappeared"))?;
        tx.work_change(
            &action.run_id,
            action_target(&action),
            "command_accepted",
            None,
        )?;
        Ok(record)
    }
    pub async fn managed_action(&self, id: &str) -> Result<Option<ManagedActionRecord>, Error> {
        let mut tx = self.begin().await?;
        let action = self.read_action(&mut tx, id, false).await?;
        tx.commit().await?;
        Ok(action)
    }
    pub async fn managed_action_heads(
        &self,
        after: u64,
        limit: usize,
    ) -> Result<Vec<(u64, String, String)>, Error> {
        let limit = bounded_page(limit)?;
        let after =
            i64::try_from(after).map_err(|_| invalid("management action cursor out of range"))?;
        let mut tx = self.begin().await?;
        let records = self.ready_actions(&mut tx, after, limit).await?;
        tx.commit().await?;
        Ok(records
            .into_iter()
            .map(|r| (r.sequence, r.action.run_id, r.action.command_id))
            .collect())
    }
    pub async fn pending_managed_actions(
        &self,
        limit: usize,
    ) -> Result<Vec<ManagedActionRecord>, Error> {
        let limit = bounded_page(limit)?;
        let mut tx = self.begin().await?;
        let result = self.ready_actions(&mut tx, 0, limit).await?;
        tx.commit().await?;
        Ok(result)
    }
    async fn ready_actions(
        &self,
        tx: &mut NativeTransaction<'_>,
        after: i64,
        limit: i64,
    ) -> Result<Vec<ManagedActionRecord>, Error> {
        let stmt = self.query(
            concat!(
                "SELECT a.scope_key,a.command_id,a.root_id,a.kind,a.comma",
                "nd_seq,a.digest,a.payload,a.result FROM ",
                "nofy_runtime_commands_v1 a WHERE a.scope_hash=$1 AND ",
                "a.kind!='cancel' AND a.result IS NULL AND ",
                "a.command_seq>$2 AND NOT EXISTS(SELECT 1 FROM ",
                "nofy_runtime_commands_v1 p WHERE ",
                "p.scope_hash=a.scope_hash AND p.kind!='cancel' AND ",
                "p.root_hash=a.root_hash AND p.result IS NULL AND ",
                "p.command_id!=a.command_id AND ((a.kind='abandon' AND ",
                "p.kind='abandon' AND p.command_seq<a.command_seq) OR ",
                "(a.kind!='abandon' AND (p.command_seq<a.command_seq OR ",
                "p.kind='abandon')))) ORDER BY a.command_seq LIMIT $3",
            ),
            concat!(
                "SELECT a.scope_key,a.command_id,a.root_id,a.kind,a.comma",
                "nd_seq,a.digest,a.payload,a.result FROM ",
                "nofy_runtime_commands_v1 a WHERE a.scope_hash=? AND ",
                "a.kind!='cancel' AND a.result IS NULL AND ",
                "a.command_seq>? AND NOT EXISTS(SELECT 1 FROM ",
                "nofy_runtime_commands_v1 p WHERE ",
                "p.scope_hash=a.scope_hash AND p.kind!='cancel' AND ",
                "p.root_hash=a.root_hash AND p.result IS NULL AND ",
                "p.command_hash!=a.command_hash AND ((a.kind='abandon' ",
                "AND p.kind='abandon' AND p.command_seq<a.command_seq) ",
                "OR (a.kind!='abandon' AND (p.command_seq<a.command_seq ",
                "OR p.kind='abandon')))) ORDER BY a.command_seq LIMIT ?",
            ),
        );
        let rows = sqlx::query(stmt)
            .bind(digest_key(""))
            .bind(after)
            .bind(limit)
            .fetch_all(&mut **tx)
            .await
            .map_err(db_error)?;
        rows.iter()
            .map(|r| {
                let id: String = r.try_get("command_id").map_err(db_error)?;
                decode_action(r, &id)
            })
            .collect()
    }

    pub(super) async fn claim_action_in_tx(
        &self,
        tx: &mut NativeTransaction<'_>,
        lease: &Lease,
        id: &str,
    ) -> Result<ActionClaim, Error> {
        self.lock_thread(tx, lease.key(), false)
            .await?
            .ok_or_else(|| invalid("managed thread missing"))?;
        let current = self
            .read_action(tx, id, true)
            .await?
            .ok_or_else(|| invalid("management command disappeared"))?;
        let job = self
            .read_job(tx, &current.action.run_id, true)
            .await?
            .ok_or_else(|| invalid("managed job missing"))?;
        if job.submission.thread_key() != lease.key() {
            return Err(invalid(
                "management command lease belongs to another thread",
            ));
        }
        if current.finished {
            return Ok(ActionClaim {
                record: current,
                job_closed: false,
            });
        }
        let stmt = self.query(
            concat!(
                "SELECT command_seq FROM nofy_runtime_commands_v1 WHERE ",
                "scope_hash=$1 AND kind!='cancel' AND root_hash=$2 AND ",
                "(command_seq<$3 OR kind='abandon') AND result IS NULL ",
                "LIMIT 1",
            ),
            concat!(
                "SELECT command_seq FROM nofy_runtime_commands_v1 WHERE ",
                "scope_hash=? AND kind!='cancel' AND root_hash=? AND ",
                "(command_seq<? OR kind='abandon') AND result IS NULL ",
                "LIMIT 1",
            ),
        );
        let earlier = sqlx::query_scalar::<_, i64>(stmt)
            .bind(digest_key(""))
            .bind(digest_key(&current.action.run_id))
            .bind(
                i64::try_from(current.sequence)
                    .map_err(|_| invalid("management command sequence out of range"))?,
            )
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
            .is_some();
        if earlier {
            return Err(invalid("earlier management command is pending"));
        }
        Ok(ActionClaim {
            record: current,
            job_closed: job.status == JobStatus::Closed,
        })
    }
    pub async fn claim_managed_action(
        &self,
        lease: &Lease,
        id: &str,
    ) -> Result<ActionClaim, Error> {
        let mut tx = self.begin().await?;
        self.check_lease(&mut tx, lease).await?;
        let claim = self.claim_action_in_tx(&mut tx, lease, id).await?;
        self.check_lease(&mut tx, lease).await?;
        tx.commit().await?;
        Ok(claim)
    }

    async fn settle_action_in_tx(
        &self,
        tx: &mut NativeTransaction<'_>,
        lease: &Lease,
        identity: &ActionReceiptIdentity,
        outcome: Result<RunOutcome, String>,
    ) -> Result<ManagedActionRecord, Error> {
        let current = self
            .read_action(tx, &identity.command_id, true)
            .await?
            .ok_or_else(|| invalid("management command disappeared"))?;
        let job = self
            .read_job(tx, &identity.root_run_id, true)
            .await?
            .ok_or_else(|| invalid("managed job missing"))?;
        if current.finished
            || current.action.run_id != identity.root_run_id
            || managed_action_digest(&current.action)? != identity.request_digest
            || job.submission.thread_key() != lease.key()
        {
            return Err(invalid("management command receipt changed"));
        }
        let result = SavedActionResult::from_execution(outcome);
        self.write_action_result_in_tx(tx, &current, &result).await
    }
    pub(super) async fn write_action_result_in_tx(
        &self,
        tx: &mut NativeTransaction<'_>,
        current: &ManagedActionRecord,
        result: &SavedActionResult,
    ) -> Result<ManagedActionRecord, Error> {
        if current.finished {
            return Err(invalid("management command already settled"));
        }
        self.guard_reclaimed_outcome(tx, result.outcome.as_ref())
            .await?;
        let identity = ActionReceiptIdentity {
            root_run_id: current.action.run_id.clone(),
            command_id: current.action.command_id.clone(),
            request_digest: managed_action_digest(&current.action)?,
        };
        let stmt = self.query(
            concat!(
                "UPDATE nofy_runtime_commands_v1 SET result=$1 WHERE ",
                "scope_hash=$2 AND command_hash=$3 AND digest=$4 AND ",
                "root_hash=$5 AND result IS NULL",
            ),
            concat!(
                "UPDATE nofy_runtime_commands_v1 SET result=? WHERE ",
                "scope_hash=? AND command_hash=? AND digest=? AND ",
                "root_hash=? AND result IS NULL",
            ),
        );
        let changed = sqlx::query(stmt)
            .bind(encode(result)?)
            .bind(digest_key(""))
            .bind(digest_key(&identity.command_id))
            .bind(&identity.request_digest)
            .bind(digest_key(&identity.root_run_id))
            .execute(&mut **tx)
            .await
            .map_err(db_error)?
            .rows_affected();
        if changed != 1 {
            return Err(invalid("management command receipt changed"));
        }
        tx.work_change(
            &identity.root_run_id,
            action_target(&current.action),
            "command_finished",
            None,
        )?;
        self.read_action(tx, &identity.command_id, true)
            .await?
            .ok_or_else(|| invalid("management command disappeared"))
    }
    pub async fn settle_managed_action(
        &self,
        lease: &Lease,
        identity: ActionReceiptIdentity,
        outcome: Result<RunOutcome, String>,
    ) -> Result<ManagedActionRecord, Error> {
        let mut tx = self.begin().await?;
        self.check_lease(&mut tx, lease).await?;
        self.claim_action_in_tx(&mut tx, lease, &identity.command_id)
            .await?;
        let result = self
            .settle_action_in_tx(&mut tx, lease, &identity, outcome)
            .await?;
        self.check_lease(&mut tx, lease).await?;
        tx.commit().await?;
        Ok(result)
    }
    pub async fn finish_execution_with_action(
        &self,
        lease: &Lease,
        record: ExecutionRecord,
        identity: ActionReceiptIdentity,
        outcome: Result<RunOutcome, String>,
    ) -> Result<ManagedActionRecord, Error> {
        crate::runtime_contract::validate_action_outcome(&record, &outcome)?;
        let mut tx = self.begin().await?;
        self.check_lease(&mut tx, lease).await?;
        let claim = self
            .claim_action_in_tx(&mut tx, lease, &identity.command_id)
            .await?;
        crate::runtime_contract::validate_action_receipt(&record, &identity, &claim.record)?;
        self.finish_execution_in_tx(&mut tx, lease, record).await?;
        let result = self
            .settle_action_in_tx(&mut tx, lease, &identity, outcome)
            .await?;
        self.check_lease(&mut tx, lease).await?;
        tx.commit().await?;
        Ok(result)
    }
}

fn action_target(action: &ManagedAction) -> &str {
    match &action.command {
        #[cfg(feature = "workflow")]
        RunCommand::Human { target_run_id, .. } => target_run_id,
        _ => &action.run_id,
    }
}

fn decode_managed(row: &sqlx::any::AnyRow, id: &str) -> Result<Option<ManagedRun>, Error> {
    let sequence: i64 = row.try_get("job_seq").map_err(db_error)?;
    if sequence <= 0 {
        return Err(invalid("managed job sequence changed"));
    }
    let status = JobStatus::from_storage(&row.try_get::<String, _>("status").map_err(db_error)?)?;
    Ok(decode_request(row, id)?.map(|request| ManagedRun {
        sequence: sequence as u64,
        request,
        status,
    }))
}
fn decode_action(row: &sqlx::any::AnyRow, id: &str) -> Result<ManagedActionRecord, Error> {
    let scope: String = row.try_get("scope_key").map_err(db_error)?;
    let command: String = row.try_get("command_id").map_err(db_error)?;
    let root: String = row.try_get("root_id").map_err(db_error)?;
    let kind: String = row.try_get("kind").map_err(db_error)?;
    let sequence: i64 = row.try_get("command_seq").map_err(db_error)?;
    let hash: String = row.try_get("digest").map_err(db_error)?;
    let action: ManagedAction = decode(&row.try_get::<String, _>("payload").map_err(db_error)?)?;
    if !scope.is_empty()
        || command != id
        || action.command_id != id
        || root != action.run_id
        || kind != action.command.kind_str()
        || sequence <= 0
        || managed_action_digest(&action)? != hash
    {
        return Err(invalid("management action identity changed"));
    }
    let result: Option<String> = row.try_get("result").map_err(db_error)?;
    let result = result
        .map(|p| decode::<SavedActionResult>(&p))
        .transpose()?;
    Ok(ManagedActionRecord {
        sequence: sequence as u64,
        action,
        finished: result.is_some(),
        outcome: result.as_ref().and_then(|r| r.outcome.clone()),
        error: result.as_ref().and_then(|r| r.error.clone()),
        abandonment: result.and_then(|r| r.abandonment),
    })
}
