//! Bounded Host run reads over the same native authority. Queue heads are
//! advisory: actual dispatch still requires the original fenced claim.
use super::*;
use crate::{
    mailbox::{InputAddress, MailDelivery, MailboxSender},
    runtime_contract::*,
};
use serde_json::{Value, json};

fn page_limit(n: usize) -> Result<usize, Error> {
    if !(1..=256).contains(&n) {
        return Err(Error::Composition(
            "managed page limit must be 1..=256".into(),
        ));
    }
    Ok(n)
}
impl NetworkRuntimeCore {
    pub async fn input_status(
        &self,
        address: &InputAddress,
        input_id: &str,
    ) -> Result<Option<MailDelivery>, Error> {
        MailboxSender::input_status(self, address, input_id).await
    }
    pub async fn managed_queue_heads(
        &self,
        after: u64,
        limit: usize,
    ) -> Result<Vec<(u64, String)>, Error> {
        let limit = page_limit(limit)?;
        let mut after = i64::try_from(after).map_err(|_| invalid("managed cursor exhausted"))?;
        let mut result = vec![];
        loop {
            let mut tx = self.begin().await?;
            let stmt = self.query(
                concat!(
                    "SELECT j.run_id,j.job_seq FROM nofy_runtime_jobs_v1 j ",
                    "WHERE j.managed_payload IS NOT NULL AND j.job_seq>$1 ",
                    "AND j.status IN('queued','running','waiting') AND NOT ",
                    "EXISTS(SELECT 1 FROM nofy_runtime_jobs_v1 p WHERE ",
                    "p.thread_hash=j.thread_hash AND p.job_seq<j.job_seq AND ",
                    "p.status NOT IN('closed','cancelled','abandoned')) ",
                    "ORDER BY j.job_seq LIMIT 256",
                ),
                concat!(
                    "SELECT j.run_id,j.job_seq FROM nofy_runtime_jobs_v1 j ",
                    "WHERE j.managed_payload IS NOT NULL AND j.job_seq>? AND ",
                    "j.status IN('queued','running','waiting') AND NOT ",
                    "EXISTS(SELECT 1 FROM nofy_runtime_jobs_v1 p WHERE ",
                    "p.thread_hash=j.thread_hash AND p.job_seq<j.job_seq AND ",
                    "p.status NOT IN('closed','cancelled','abandoned')) ",
                    "ORDER BY j.job_seq LIMIT 256",
                ),
            );
            let rows = sqlx::query(stmt)
                .bind(after)
                .fetch_all(&mut *tx)
                .await
                .map_err(db_error)?;
            tx.commit().await?;
            let exhausted = rows.len() < 256;
            for row in rows {
                let run: String = row.try_get("run_id").map_err(db_error)?;
                after = row.try_get("job_seq").map_err(db_error)?;
                let mut tx = self.begin().await?;
                if let Some(before) = self.read_job(&mut tx, &run, false).await? {
                    let key = before.submission.thread_key();
                    let thread = self
                        .lock_thread(&mut tx, &key, false)
                        .await?
                        .ok_or_else(|| invalid("managed queue thread missing"))?;
                    let head = self.job_on_thread(&mut tx, &key, true).await?;
                    if let Some(job) = head
                        && job.submission.run_id == run
                        && job.digest == before.digest
                        && thread.abandoned.is_none()
                        && self
                            .managed_request_in_tx(&mut tx, &run, false)
                            .await?
                            .is_some()
                        && (matches!(job.status, JobStatus::Queued | JobStatus::Running)
                            || job.status == JobStatus::Waiting
                                && self.paused_root_runnable(&mut tx, &thread, &run).await?)
                    {
                        result.push((job.sequence, run));
                    }
                }
                tx.commit().await?;
                if result.len() == limit {
                    return Ok(result);
                }
            }
            if exhausted {
                return Ok(result);
            }
        }
    }
    pub async fn runnable_managed(&self, limit: usize) -> Result<Vec<ManagedRun>, Error> {
        let ids = self.managed_queue_heads(0, limit).await?;
        let mut values = vec![];
        let mut bytes = 0usize;
        for (_, run) in ids {
            if let Some(item) = self.managed_run(&run).await? {
                bytes = bytes.saturating_add(encode(&item)?.len()).saturating_add(1);
                if bytes > 8 * 1024 * 1024 {
                    break;
                }
                values.push(item);
            }
        }
        Ok(values)
    }
    pub async fn execution_result_snapshot(
        &self,
        run: &str,
    ) -> Result<Option<crate::runtime_contract::RunResultSnapshot>, Error> {
        crate::system::bounded_name(run)?;
        // One statement: PostgreSQL READ COMMITTED and MySQL must see a
        // single MVCC snapshot even when a worker finishes between requests.
        let mut tx = self.begin().await?;
        let stmt = self.query(
            concat!(
                "SELECT j.run_id,j.status,r.payload, ",
                "COALESCE((SELECT jsonb_object_agg(s.status,s.n)::text FROM ",
                "(SELECT payload::jsonb->>'status' AS status,COUNT(*) AS n ",
                "FROM nofy_runtime_children_v1 WHERE root_hash=$1 AND mode='attached' ",
                "GROUP BY payload::jsonb->>'status') s),'{}') AS children ",
                "FROM nofy_runtime_jobs_v1 j LEFT JOIN nofy_runtime_runs_v1 r ",
                "ON r.run_hash=j.run_hash WHERE j.run_hash=$2"
            ),
            concat!(
                "SELECT j.run_id,j.status,r.payload, ",
                "COALESCE((SELECT CAST(JSON_OBJECTAGG(s.status,s.n) AS CHAR) FROM ",
                "(SELECT JSON_UNQUOTE(JSON_EXTRACT(payload,'$.status')) AS status,COUNT(*) AS n ",
                "FROM nofy_runtime_children_v1 WHERE root_hash=? AND mode='attached' ",
                "GROUP BY JSON_UNQUOTE(JSON_EXTRACT(payload,'$.status'))) s),'{}') AS children ",
                "FROM nofy_runtime_jobs_v1 j LEFT JOIN nofy_runtime_runs_v1 r ",
                "ON r.run_hash=j.run_hash WHERE j.run_hash=?"
            ),
        );
        let row = sqlx::query(stmt)
            .bind(digest_key(run))
            .bind(digest_key(run))
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?;
        let result = if let Some(r) = row {
            let owner: String = r.try_get("run_id").map_err(db_error)?;
            let payload: Option<String> = r.try_get("payload").map_err(db_error)?;
            let record: Option<crate::history::ExecutionRecord> =
                payload.as_deref().map(decode).transpose()?;
            if owner != run || record.as_ref().is_some_and(|r| r.run_id != run) {
                return Err(invalid("execution result owner changed"));
            }
            Some(crate::runtime_contract::RunResultSnapshot {
                job_status: JobStatus::from_storage(
                    &r.try_get::<String, _>("status").map_err(db_error)?,
                )?,
                record,
                children_by_status: decode(&r.try_get::<String, _>("children").map_err(db_error)?)?,
            })
        } else {
            None
        };
        tx.commit().await?;
        Ok(result)
    }
    pub async fn execution_status(&self, run: &str) -> Result<Value, Error> {
        crate::system::bounded_name(run)?;
        let mut tx = self.begin().await?;
        let stmt = self.query(
            concat!(
                "SELECT payload::jsonb->>'run_id' AS ",
                "owner,payload::jsonb->>'status' AS ",
                "status,LEFT(payload::jsonb->>'error',4096) AS ",
                "error_preview,CAST(OCTET_LENGTH(payload::jsonb->>'error'",
                ") AS BIGINT) AS error_bytes,LEFT(payload::jsonb #>> ",
                "'{outcome,Completed,output}',4096) AS ",
                "output_preview,CAST(OCTET_LENGTH(payload::jsonb #>> ",
                "'{outcome,Completed,output}') AS BIGINT) AS ",
                "output_bytes,(payload::jsonb->'model_failure')::text AS ",
                "model_failure FROM nofy_runtime_runs_v1 WHERE ",
                "run_hash=$1",
            ),
            concat!(
                "SELECT JSON_UNQUOTE(JSON_EXTRACT(payload,'$.run_id')) ",
                "AS owner,JSON_UNQUOTE(JSON_EXTRACT(payload,'$.status')) ",
                "AS status,CASE WHEN JSON_TYPE(JSON_EXTRACT(payload,'$.er",
                "ror'))='NULL' THEN NULL ELSE ",
                "LEFT(JSON_UNQUOTE(JSON_EXTRACT(payload,'$.error')),4096)",
                " END AS error_preview,CASE WHEN ",
                "JSON_TYPE(JSON_EXTRACT(payload,'$.error'))='NULL' THEN ",
                "NULL ELSE CAST(OCTET_LENGTH(JSON_UNQUOTE(JSON_EXTRACT(pa",
                "yload,'$.error'))) AS SIGNED) END AS ",
                "error_bytes,LEFT(JSON_UNQUOTE(JSON_EXTRACT(payload,'$.ou",
                "tcome.Completed.output')),4096) AS ",
                "output_preview,CAST(OCTET_LENGTH(JSON_UNQUOTE(JSON_EXTRA",
                "CT(payload,'$.outcome.Completed.output'))) AS SIGNED) ",
                "AS output_bytes,JSON_UNQUOTE(JSON_EXTRACT(payload,'$.mod",
                "el_failure')) AS model_failure FROM ",
                "nofy_runtime_runs_v1 WHERE run_hash=?",
            ),
        );
        let row = sqlx::query(stmt)
            .bind(digest_key(run))
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?;
        let execution = if let Some(row) = row {
            let owner: String = row.try_get("owner").map_err(db_error)?;
            if owner != run {
                return Err(invalid("execution status owner changed"));
            }
            let error: Option<String> = row.try_get("error_preview").map_err(db_error)?;
            let error_bytes: Option<i64> = row.try_get("error_bytes").map_err(db_error)?;
            let preview: Option<String> = row.try_get("output_preview").map_err(db_error)?;
            let bytes: Option<i64> = row.try_get("output_bytes").map_err(db_error)?;
            let mut v = json!({"run_id":owner,"status":row.try_get::<String,_>("status").map_err(db_error)?,"error":error,"error_bytes":error_bytes,
              "error_truncated":error_bytes.is_some_and(|n|n>error.as_ref().map_or(0,|s|s.len() as i64)),
              "output":preview.as_ref().map(|s|json!({"preview":s,"bytes":bytes,"truncated":bytes.is_some_and(|n|n>s.len() as i64)}))});
            if let Some(f) = row
                .try_get::<Option<String>, _>("model_failure")
                .map_err(db_error)?
            {
                let failure: Value = decode(&f)?;
                if !failure.is_null()
                    && let Some(m) = v.as_object_mut()
                {
                    m.insert("model_failure".into(), failure);
                }
            }
            Some(v)
        } else {
            None
        };
        let stmt = self.query(
            concat!(
                "SELECT payload::jsonb->>'status' AS status,COUNT(*) AS ",
                "n FROM nofy_runtime_children_v1 WHERE root_hash=$1 AND ",
                "mode='attached' GROUP BY payload::jsonb->>'status'",
            ),
            concat!(
                "SELECT JSON_UNQUOTE(JSON_EXTRACT(payload,'$.status')) ",
                "AS status,COUNT(*) AS n FROM nofy_runtime_children_v1 ",
                "WHERE root_hash=? AND mode='attached' GROUP BY ",
                "JSON_UNQUOTE(JSON_EXTRACT(payload,'$.status'))",
            ),
        );
        let rows = sqlx::query(stmt)
            .bind(digest_key(run))
            .fetch_all(&mut *tx)
            .await
            .map_err(db_error)?;
        let mut counts = std::collections::BTreeMap::new();
        for r in rows {
            counts.insert(
                r.try_get::<String, _>("status").map_err(db_error)?,
                r.try_get::<i64, _>("n").map_err(db_error)?,
            );
        }
        tx.commit().await?;
        Ok(
            json!({"execution":execution,"live":Value::Null,"children_summary":{"by_status":counts}}),
        )
    }
}

#[async_trait::async_trait]
impl RunQueries for NetworkRuntimeCore {
    async fn managed_run(&self, run_id: &str) -> Result<Option<ManagedRun>, Error> {
        NetworkRuntimeCore::managed_run(self, run_id).await
    }
    async fn managed_runs(&self, after: u64, limit: usize) -> Result<Vec<ManagedRun>, Error> {
        NetworkRuntimeCore::managed_runs(self, after, limit).await
    }
    async fn managed_queue_heads(
        &self,
        after: u64,
        limit: usize,
    ) -> Result<Vec<(u64, String)>, Error> {
        NetworkRuntimeCore::managed_queue_heads(self, after, limit).await
    }
    async fn runnable_managed(&self, limit: usize) -> Result<Vec<ManagedRun>, Error> {
        NetworkRuntimeCore::runnable_managed(self, limit).await
    }
    async fn execution_job(&self, run_id: &str) -> Result<Option<ExecutionJobRecord>, Error> {
        NetworkRuntimeCore::execution_job(self, run_id).await
    }
    async fn execution_status(&self, run: &str) -> Result<Value, Error> {
        NetworkRuntimeCore::execution_status(self, run).await
    }
    async fn execution_result_snapshot(
        &self,
        run: &str,
    ) -> Result<Option<crate::runtime_contract::RunResultSnapshot>, Error> {
        NetworkRuntimeCore::execution_result_snapshot(self, run).await
    }
    async fn managed_action(&self, id: &str) -> Result<Option<ManagedActionRecord>, Error> {
        NetworkRuntimeCore::managed_action(self, id).await
    }
    async fn managed_action_heads(
        &self,
        after: u64,
        limit: usize,
    ) -> Result<Vec<(u64, String, String)>, Error> {
        NetworkRuntimeCore::managed_action_heads(self, after, limit).await
    }
    async fn pending_managed_actions(
        &self,
        limit: usize,
    ) -> Result<Vec<ManagedActionRecord>, Error> {
        NetworkRuntimeCore::pending_managed_actions(self, limit).await
    }
    async fn abandonment(&self, run_id: &str) -> Result<Option<Abandonment>, Error> {
        NetworkRuntimeCore::abandonment(self, run_id).await
    }
    async fn root_recovery_target(&self, root: &str) -> Result<Option<RootRecoveryTarget>, Error> {
        NetworkRuntimeCore::root_recovery_target(self, root).await
    }
    async fn child_recovery_targets(
        &self,
        root: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<ChildRecoveryPage, Error> {
        NetworkRuntimeCore::child_recovery_targets(self, root, after, limit).await
    }
    async fn input_status(
        &self,
        address: &InputAddress,
        input_id: &str,
    ) -> Result<Option<MailDelivery>, Error> {
        MailboxSender::input_status(self, address, input_id).await
    }
}

impl NetworkRuntimeCore {
    /// Read only the original ledger ownership for numeric model evidence.
    /// Do not lock run/child rows while a budget floor is already locked.
    async fn read_ledger_anchor(
        &self,
        tx: &mut NativeTransaction<'_>,
        run: &str,
    ) -> Result<Option<String>, Error> {
        let Some(row) = self.read_run(tx, run, false).await? else {
            return Ok(None);
        };
        if let Some(b) = self.session_on_thread(tx, &row.thread).await? {
            let job = self
                .read_job(tx, run, false)
                .await?
                .ok_or_else(|| invalid("budget view original session job missing"))?;
            self.verify_session_member(tx, &b, &job).await?;
            Ok(Some(self.admitted_resource_root(&b, &job)))
        } else {
            Ok(Some(self.resource_root_for_run(tx, run).await?))
        }
    }
    pub(crate) async fn recovered_model_usage_in_tx(
        &self,
        tx: &mut NativeTransaction<'_>,
        ledger_root: &str,
        id: &str,
        fingerprint: Option<&str>,
    ) -> Result<Value, Error> {
        let attempt: Value = serde_json::from_str(id).unwrap_or(Value::Null);
        let Some(logical) = attempt.get(0).and_then(Value::as_str) else {
            return Ok(Value::Null);
        };
        let target: Value = serde_json::from_str(logical).unwrap_or(Value::Null);
        let (Some(thread), Some(run), Some(fingerprint), Some(attempt_no)) = (
            target.get(1).and_then(Value::as_str),
            target.get(2).and_then(Value::as_str),
            fingerprint,
            attempt.get(1).and_then(Value::as_u64),
        ) else {
            return Ok(Value::Null);
        };
        let generation = attempt.get(2).and_then(Value::as_u64).unwrap_or(0);
        let mut compositions = std::collections::BTreeSet::new();
        if let Some(row) = self.read_run(tx, run, false).await?
            && row.record.thread_id == thread
            && self.read_ledger_anchor(tx, run).await?.as_deref() == Some(ledger_root)
        {
            compositions.insert(row.record.composition);
        }
        let stmt = self.query(
            concat!(
                "SELECT root_id,child_id,kind,payload FROM ",
                "nofy_runtime_children_v1 WHERE child_hash=$1 AND ",
                "mode='attached' LIMIT 257",
            ),
            concat!(
                "SELECT root_id,child_id,kind,payload FROM ",
                "nofy_runtime_children_v1 WHERE child_hash=? AND ",
                "mode='attached' LIMIT 257",
            ),
        );
        let rows = sqlx::query(stmt)
            .bind(digest_key(run))
            .fetch_all(&mut **tx)
            .await
            .map_err(db_error)?;
        if rows.len() > 256 {
            return Ok(Value::Null);
        }
        for r in rows {
            let child: crate::history::ChildRunRecord =
                decode(&r.try_get::<String, _>("payload").map_err(db_error)?)?;
            if child.run_id != run
                || r.try_get::<String, _>("child_id").map_err(db_error)? != run
                || r.try_get::<String, _>("root_id").map_err(db_error)? != child.root_run_id
            {
                return Err(invalid("budget usage child identity changed"));
            }
            if child.thread_id == thread
                && self
                    .read_ledger_anchor(tx, &child.root_run_id)
                    .await?
                    .as_deref()
                    == Some(ledger_root)
            {
                compositions.insert(child.composition);
            }
        }
        if compositions.len() != 1 {
            return Ok(Value::Null);
        }
        let Some(composition) = compositions.into_iter().next() else {
            return Ok(Value::Null);
        };
        let recovery = crate::identity::key_hash("model-recovery-v1", &[&composition, thread, run]);
        let journal = crate::identity::key_hash("model-evidence-v1", &[&recovery]);
        let Some(cp) = self.load_checkpoint(tx, &journal, false).await? else {
            return Ok(Value::Null);
        };
        if cp.version != 1 || cp.composition != composition {
            return Err(invalid("budget model evidence composition changed"));
        }
        let Some(receipts) = cp.state.data.get("receipts").and_then(Value::as_object) else {
            return Ok(Value::Null);
        };
        let mut usage = None;
        for receipt in receipts.values() {
            let ticket = receipt.get("ticket").unwrap_or(&Value::Null);
            let req = ticket.get("request").unwrap_or(&Value::Null);
            let result = receipt.get("result").unwrap_or(&Value::Null);
            if req.get("operation_id").and_then(Value::as_str) == Some(logical)
                && req.get("request_fingerprint").and_then(Value::as_str) == Some(fingerprint)
                && ticket.get("attempt").and_then(Value::as_u64) == Some(attempt_no)
                && req.get("generation").and_then(Value::as_u64) == Some(generation)
                && result.get("kind").and_then(Value::as_str) == Some("completed")
            {
                let response = result
                    .get("response")
                    .ok_or_else(|| invalid("completed model evidence response missing"))?;
                let numbers = (
                    response
                        .get("input_tokens")
                        .and_then(Value::as_u64)
                        .ok_or_else(|| invalid("model input usage missing"))?,
                    response
                        .get("output_tokens")
                        .and_then(Value::as_u64)
                        .ok_or_else(|| invalid("model output usage missing"))?,
                );
                if usage.is_some_and(|old| old != numbers) {
                    return Err(invalid("model evidence usage changed"));
                }
                usage = Some(numbers);
            }
        }
        Ok(json!(usage))
    }
}

use crate::governance::BudgetScope;
#[async_trait::async_trait]
impl GovernanceQueries for NetworkRuntimeCore {
    async fn pending_approvals(&self, run_id: &str) -> Result<Vec<ApprovalRequest>, Error> {
        NetworkRuntimeCore::pending_approvals(self, run_id).await
    }
    async fn pending_approval_options(&self, run_id: &str) -> Result<Vec<PendingApproval>, Error> {
        NetworkRuntimeCore::pending_approval_options(self, run_id).await
    }
    async fn recorded_approvals(
        &self,
        run_id: &str,
    ) -> Result<Vec<(ApprovalRequest, Option<bool>, String, Option<String>)>, Error> {
        NetworkRuntimeCore::recorded_approvals(self, run_id).await
    }
    async fn approval_grants(
        &self,
        after: &str,
        limit: usize,
        include_revoked: bool,
    ) -> Result<Vec<ApprovalGrant>, Error> {
        NetworkRuntimeCore::approval_grants(self, after, limit, include_revoked).await
    }
    async fn budget_page(&self, after: &str, limit: usize) -> Result<BudgetPage, Error> {
        NetworkRuntimeCore::budget_page(self, after, limit).await
    }
    async fn budget_operation_page(
        &self,
        scope: BudgetScope,
        after: String,
        limit: usize,
    ) -> Result<Value, Error> {
        NetworkRuntimeCore::budget_operation_page(self, scope, after, limit).await
    }
}
