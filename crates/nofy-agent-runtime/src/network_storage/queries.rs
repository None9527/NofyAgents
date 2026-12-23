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
            let stmt=self.query("SELECT j.run_id,j.job_seq FROM nofy_runtime_jobs_v1 j WHERE j.managed_payload IS NOT NULL AND j.job_seq>$1 AND j.status IN('queued','running','waiting') AND NOT EXISTS(SELECT 1 FROM nofy_runtime_jobs_v1 p WHERE p.thread_hash=j.thread_hash AND p.job_seq<j.job_seq AND p.status NOT IN('closed','cancelled','abandoned')) ORDER BY j.job_seq LIMIT 256","SELECT j.run_id,j.job_seq FROM nofy_runtime_jobs_v1 j WHERE j.managed_payload IS NOT NULL AND j.job_seq>? AND j.status IN('queued','running','waiting') AND NOT EXISTS(SELECT 1 FROM nofy_runtime_jobs_v1 p WHERE p.thread_hash=j.thread_hash AND p.job_seq<j.job_seq AND p.status NOT IN('closed','cancelled','abandoned')) ORDER BY j.job_seq LIMIT 256");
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
    pub async fn execution_status(&self, run: &str) -> Result<Value, Error> {
        crate::system::bounded_name(run)?;
        let mut tx = self.begin().await?;
        let stmt=self.query(
            "SELECT payload::jsonb->>'run_id' AS owner,payload::jsonb->>'status' AS status,LEFT(payload::jsonb->>'error',4096) AS error_preview,CAST(OCTET_LENGTH(payload::jsonb->>'error') AS BIGINT) AS error_bytes,LEFT(payload::jsonb #>> '{outcome,Completed,output}',4096) AS output_preview,CAST(OCTET_LENGTH(payload::jsonb #>> '{outcome,Completed,output}') AS BIGINT) AS output_bytes,(payload::jsonb->'model_failure')::text AS model_failure FROM nofy_runtime_runs_v1 WHERE run_hash=$1",
            "SELECT JSON_UNQUOTE(JSON_EXTRACT(payload,'$.run_id')) AS owner,JSON_UNQUOTE(JSON_EXTRACT(payload,'$.status')) AS status,CASE WHEN JSON_TYPE(JSON_EXTRACT(payload,'$.error'))='NULL' THEN NULL ELSE LEFT(JSON_UNQUOTE(JSON_EXTRACT(payload,'$.error')),4096) END AS error_preview,CASE WHEN JSON_TYPE(JSON_EXTRACT(payload,'$.error'))='NULL' THEN NULL ELSE CAST(OCTET_LENGTH(JSON_UNQUOTE(JSON_EXTRACT(payload,'$.error'))) AS SIGNED) END AS error_bytes,LEFT(JSON_UNQUOTE(JSON_EXTRACT(payload,'$.outcome.Completed.output')),4096) AS output_preview,CAST(OCTET_LENGTH(JSON_UNQUOTE(JSON_EXTRACT(payload,'$.outcome.Completed.output'))) AS SIGNED) AS output_bytes,JSON_UNQUOTE(JSON_EXTRACT(payload,'$.model_failure')) AS model_failure FROM nofy_runtime_runs_v1 WHERE run_hash=?");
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
        let stmt=self.query("SELECT payload::jsonb->>'status' AS status,COUNT(*) AS n FROM nofy_runtime_children_v1 WHERE root_hash=$1 AND mode='attached' GROUP BY payload::jsonb->>'status'","SELECT JSON_UNQUOTE(JSON_EXTRACT(payload,'$.status')) AS status,COUNT(*) AS n FROM nofy_runtime_children_v1 WHERE root_hash=? AND mode='attached' GROUP BY JSON_UNQUOTE(JSON_EXTRACT(payload,'$.status'))");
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
