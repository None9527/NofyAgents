//! Reference-safe retention of admission metadata and settled work owners.
//! Original jobs, execution evidence, events and budget facts are never
//! deleted here. A candidate with uncertain state or a competing owner is
//! retained. Admission holds the job rail; candidate locks must not wait.
use super::*;
use crate::{
    governance::{BudgetCost, BudgetSummary},
    history::ChildRunRecord,
    runtime_contract::{JobStatus, ProgramJobRecord},
};

impl NetworkRuntimeCore {
    async fn try_retention_thread(
        &self,
        tx: &mut NativeTransaction<'_>,
        key: &str,
    ) -> Result<bool, Error> {
        let hash = digest_key(key);
        let read = self.query(
            "SELECT original_key,expires_ms FROM nofy_runtime_leases_v1 WHERE key_hash=$1",
            "SELECT original_key,expires_ms FROM nofy_runtime_leases_v1 WHERE key_hash=?",
        );
        if let Some(row) = sqlx::query(read)
            .bind(&hash)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
        {
            if row.try_get::<String, _>("original_key").map_err(db_error)? != key {
                return Err(invalid("retention lease identity changed"));
            }
            if row.try_get::<i64, _>("expires_ms").map_err(db_error)? > self.now(tx).await? {
                return Ok(false);
            }
        }
        // Lease before thread, but do not wait on an already-held row after
        // admission has acquired its job/session serialization rail.
        let lock = self.query(
            concat!(
                "SELECT original_key,expires_ms FROM ",
                "nofy_runtime_leases_v1 WHERE key_hash=$1 FOR UPDATE ",
                "SKIP LOCKED",
            ),
            concat!(
                "SELECT original_key,expires_ms FROM ",
                "nofy_runtime_leases_v1 WHERE key_hash=? FOR UPDATE SKIP ",
                "LOCKED",
            ),
        );
        let owned = sqlx::query(lock)
            .bind(&hash)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        if let Some(row) = owned {
            if row.try_get::<String, _>("original_key").map_err(db_error)? != key {
                return Err(invalid("retention lease identity changed"));
            }
            if row.try_get::<i64, _>("expires_ms").map_err(db_error)? > self.now(tx).await? {
                return Ok(false);
            }
        } else if sqlx::query(read)
            .bind(&hash)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
            .is_some()
        {
            return Ok(false);
        }
        let stmt = self.query(
            concat!(
                "SELECT original_key FROM nofy_runtime_threads_v1 WHERE ",
                "key_hash=$1 FOR UPDATE SKIP LOCKED",
            ),
            concat!(
                "SELECT original_key FROM nofy_runtime_threads_v1 WHERE ",
                "key_hash=? FOR UPDATE SKIP LOCKED",
            ),
        );
        let row = sqlx::query_scalar::<_, String>(stmt)
            .bind(&hash)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        if row.as_deref() != Some(key) {
            return Ok(false);
        }
        // Fresh lease acquisition locks an existing thread before setting an
        // active expiry. Re-read after the thread lock to cover a formerly
        // absent or newly inserted lease row, without taking another lock.
        if let Some(row) = sqlx::query(read)
            .bind(&hash)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
        {
            if row.try_get::<String, _>("original_key").map_err(db_error)? != key {
                return Err(invalid("retention lease identity changed"));
            }
            if row.try_get::<i64, _>("expires_ms").map_err(db_error)? > self.now(tx).await? {
                return Ok(false);
            }
        }
        Ok(true)
    }
    pub(super) async fn settled_retention_candidate(
        &self,
        tx: &mut NativeTransaction<'_>,
        run: &str,
        allow_failed: bool,
    ) -> Result<Option<ProgramJobRecord>, Error> {
        let Some(before) = self.read_job(tx, run, false).await? else {
            return Ok(None);
        };
        let eligible = |s| {
            matches!(
                s,
                JobStatus::Closed | JobStatus::Cancelled | JobStatus::Abandoned
            ) || allow_failed && s == JobStatus::Failed
        };
        if !eligible(before.status)
            || !self
                .try_retention_thread(tx, &before.submission.thread_key())
                .await?
        {
            return Ok(None);
        }
        let job = self
            .read_job(tx, run, true)
            .await?
            .ok_or_else(|| invalid("retention job disappeared"))?;
        if job.digest != before.digest || !eligible(job.status) {
            return Ok(None);
        }
        if self
            .read_run(tx, run, false)
            .await?
            .is_some_and(|r| matches!(r.record.status.as_str(), "running" | "paused"))
        {
            return Ok(None);
        }
        let stmt = self.query(
            "SELECT active_run FROM nofy_runtime_threads_v1 WHERE key_hash=$1",
            "SELECT active_run FROM nofy_runtime_threads_v1 WHERE key_hash=?",
        );
        let owner: String = sqlx::query_scalar(stmt)
            .bind(digest_key(&job.submission.thread_key()))
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
        if owner == run
            && self
                .load_checkpoint(tx, &job.submission.thread_key(), false)
                .await?
                .is_some_and(|cp| cp.state.has_pending_work())
        {
            return Ok(None);
        }
        let hash = digest_key(run);
        let stmt = self.query(
            concat!(
                "SELECT COUNT(*) FROM nofy_runtime_commands_v1 WHERE ",
                "root_hash=$1 AND ((scope_hash=$2 AND kind!='cancel' AND ",
                "result IS NULL) OR (kind='cancel' AND acknowledged=0))",
            ),
            concat!(
                "SELECT COUNT(*) FROM nofy_runtime_commands_v1 WHERE ",
                "root_hash=? AND ((scope_hash=? AND kind!='cancel' AND ",
                "result IS NULL) OR (kind='cancel' AND acknowledged=0))",
            ),
        );
        let unresolved: i64 = sqlx::query_scalar(stmt)
            .bind(&hash)
            .bind(digest_key(""))
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
        if unresolved != 0 {
            return Ok(None);
        }
        let stmt = self.query(
            concat!(
                "SELECT COUNT(*) FROM nofy_runtime_approvals_v1 WHERE ",
                "root_hash=$1 AND decision IS NULL",
            ),
            concat!(
                "SELECT COUNT(*) FROM nofy_runtime_approvals_v1 WHERE ",
                "root_hash=? AND decision IS NULL",
            ),
        );
        if sqlx::query_scalar::<_, i64>(stmt)
            .bind(&hash)
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?
            != 0
        {
            return Ok(None);
        }
        let stmt = self.query(
            concat!(
                "SELECT child_id,payload FROM nofy_runtime_children_v1 ",
                "WHERE root_hash=$1 AND mode='attached' LIMIT 4097",
            ),
            concat!(
                "SELECT child_id,payload FROM nofy_runtime_children_v1 ",
                "WHERE root_hash=? AND mode='attached' LIMIT 4097",
            ),
        );
        let children = sqlx::query(stmt)
            .bind(&hash)
            .fetch_all(&mut **tx)
            .await
            .map_err(db_error)?;
        if children.len() > 4096 {
            return Ok(None);
        }
        for row in children {
            let child: ChildRunRecord =
                decode(&row.try_get::<String, _>("payload").map_err(db_error)?)?;
            if child.root_run_id != run
                || row.try_get::<String, _>("child_id").map_err(db_error)? != child.run_id
            {
                return Err(invalid("retention child identity changed"));
            }
            if matches!(child.status.as_str(), "running" | "paused" | "waiting") {
                return Ok(None);
            }
            if let Some(key) = child.checkpoint_key.as_ref()
                && self
                    .load_checkpoint(tx, key, false)
                    .await?
                    .is_some_and(|cp| cp.state.has_pending_work())
            {
                return Ok(None);
            }
        }
        let stmt = self.query(
            "SELECT COUNT(*) FROM nofy_runtime_reconciliations_v1 WHERE root_hash=$1",
            "SELECT COUNT(*) FROM nofy_runtime_reconciliations_v1 WHERE root_hash=?",
        );
        if sqlx::query_scalar::<_, i64>(stmt)
            .bind(&hash)
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?
            != 0
        {
            return Ok(None);
        }
        // Any recorded background descendant is a lineage reference, not
        // merely a currently active slot. Prune leaves before their parents.
        let stmt = self.query(
            concat!(
                "SELECT COUNT(*) FROM nofy_runtime_children_v1 WHERE ",
                "origin_hash=$1 AND mode='background'",
            ),
            concat!(
                "SELECT COUNT(*) FROM nofy_runtime_children_v1 WHERE ",
                "origin_hash=? AND mode='background'",
            ),
        );
        if sqlx::query_scalar::<_, i64>(stmt)
            .bind(&hash)
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?
            != 0
        {
            return Ok(None);
        }
        let stmt = self.query(
            concat!(
                "SELECT original_key,payload FROM ",
                "nofy_runtime_budget_roots_v1 WHERE (payload::jsonb #>> ",
                "'{spec,scope,root_run_id}')=$1 LIMIT 4097",
            ),
            concat!(
                "SELECT original_key,payload FROM ",
                "nofy_runtime_budget_roots_v1 WHERE BINARY ",
                "JSON_UNQUOTE(JSON_EXTRACT(payload,'$.spec.scope.root_run",
                "_id'))=BINARY ? LIMIT 4097",
            ),
        );
        let roots = sqlx::query(stmt)
            .bind(run)
            .fetch_all(&mut **tx)
            .await
            .map_err(db_error)?;
        if roots.len() > 4096 {
            return Ok(None);
        }
        for row in roots {
            let b: BudgetSummary = decode(&row.try_get::<String, _>("payload").map_err(db_error)?)?;
            if b.spec.scope.root_run_id != run
                || row.try_get::<String, _>("original_key").map_err(db_error)? != b.spec.scope.key()
            {
                return Err(invalid("retention budget identity changed"));
            }
            if b.active_children != 0
                || b.active_operations != 0
                || b.reserved != BudgetCost::default()
            {
                return Ok(None);
            }
        }
        Ok(Some(job))
    }
    pub(super) async fn ensure_managed_capacity(
        &self,
        tx: &mut NativeTransaction<'_>,
        capacity: i64,
    ) -> Result<(), Error> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM nofy_runtime_jobs_v1 WHERE managed_payload IS NOT NULL",
        )
        .fetch_one(&mut **tx)
        .await
        .map_err(db_error)?;
        if count < 0 || capacity < 1 {
            return Err(invalid("invalid managed capacity"));
        }
        if count < capacity {
            return Ok(());
        }
        let needed = count.saturating_sub(capacity).saturating_add(1).max(256);
        let mut pruned = 0i64;
        let mut after = 0i64;
        // Session-associated jobs (including never-admitted turns) and all
        // unresolved ownership references must remain complete.
        let stmt = self.query(
            concat!(
                "SELECT j.run_id,j.job_seq FROM nofy_runtime_jobs_v1 j ",
                "WHERE j.managed_payload IS NOT NULL AND j.job_seq>$1 ",
                "AND j.status IN('closed','cancelled','abandoned','failed",
                "') AND NOT EXISTS(SELECT 1 FROM ",
                "nofy_runtime_sessions_v1 s WHERE ",
                "s.thread_hash=j.thread_hash) AND NOT EXISTS(SELECT 1 ",
                "FROM nofy_runtime_session_ops_v1 s WHERE ",
                "s.run_hash=j.run_hash) AND NOT EXISTS(SELECT 1 FROM ",
                "nofy_runtime_children_v1 w WHERE w.mode='background' ",
                "AND (w.child_hash=j.run_hash OR ",
                "w.origin_hash=j.run_hash)) ORDER BY j.job_seq LIMIT 512",
            ),
            concat!(
                "SELECT j.run_id,j.job_seq FROM nofy_runtime_jobs_v1 j ",
                "WHERE j.managed_payload IS NOT NULL AND j.job_seq>? AND ",
                "j.status IN('closed','cancelled','abandoned','failed') ",
                "AND NOT EXISTS(SELECT 1 FROM nofy_runtime_sessions_v1 s ",
                "WHERE s.thread_hash=j.thread_hash) AND NOT ",
                "EXISTS(SELECT 1 FROM nofy_runtime_session_ops_v1 s ",
                "WHERE s.run_hash=j.run_hash) AND NOT EXISTS(SELECT 1 ",
                "FROM nofy_runtime_children_v1 w WHERE ",
                "w.mode='background' AND (w.child_hash=j.run_hash OR ",
                "w.origin_hash=j.run_hash)) ORDER BY j.job_seq LIMIT 512",
            ),
        );
        while pruned < needed {
            let rows = sqlx::query(stmt)
                .bind(after)
                .fetch_all(&mut **tx)
                .await
                .map_err(db_error)?;
            if rows.is_empty() {
                break;
            }
            let exhausted = rows.len() < 512;
            for row in rows {
                let run: String = row.try_get("run_id").map_err(db_error)?;
                after = row.try_get("job_seq").map_err(db_error)?;
                let Some(job) = self.settled_retention_candidate(tx, &run, true).await? else {
                    continue;
                };
                // Original candidate may have enrolled in a session or been
                // assigned as background work before taking its lock.
                let stmt = self.query(
                    concat!(
                        "UPDATE nofy_runtime_jobs_v1 j SET ",
                        "managed_digest=NULL,managed_payload=NULL WHERE ",
                        "j.run_hash=$1 AND j.digest=$2 AND j.managed_payload IS ",
                        "NOT NULL AND NOT EXISTS(SELECT 1 FROM ",
                        "nofy_runtime_sessions_v1 s WHERE ",
                        "s.thread_hash=j.thread_hash) AND NOT EXISTS(SELECT 1 ",
                        "FROM nofy_runtime_session_ops_v1 s WHERE ",
                        "s.run_hash=j.run_hash) AND NOT EXISTS(SELECT 1 FROM ",
                        "nofy_runtime_children_v1 w WHERE w.mode='background' ",
                        "AND (w.child_hash=j.run_hash OR ",
                        "w.origin_hash=j.run_hash))",
                    ),
                    concat!(
                        "UPDATE nofy_runtime_jobs_v1 j SET ",
                        "managed_digest=NULL,managed_payload=NULL WHERE ",
                        "j.run_hash=? AND j.digest=? AND j.managed_payload IS ",
                        "NOT NULL AND NOT EXISTS(SELECT 1 FROM ",
                        "nofy_runtime_sessions_v1 s WHERE ",
                        "s.thread_hash=j.thread_hash) AND NOT EXISTS(SELECT 1 ",
                        "FROM nofy_runtime_session_ops_v1 s WHERE ",
                        "s.run_hash=j.run_hash) AND NOT EXISTS(SELECT 1 FROM ",
                        "nofy_runtime_children_v1 w WHERE w.mode='background' ",
                        "AND (w.child_hash=j.run_hash OR ",
                        "w.origin_hash=j.run_hash))",
                    ),
                );
                pruned = pruned.saturating_add(
                    sqlx::query(stmt)
                        .bind(digest_key(&run))
                        .bind(&job.digest)
                        .execute(&mut **tx)
                        .await
                        .map_err(db_error)?
                        .rows_affected() as i64,
                );
                if pruned >= needed {
                    break;
                }
            }
            if exhausted {
                break;
            }
        }
        if count.saturating_sub(pruned) >= capacity {
            return Err(invalid(
                "managed run capacity exceeded; all remaining roots are referenced, unsettled or leased",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        governance::{
            BudgetActivity, BudgetDecision, BudgetLimits, BudgetRequest, BudgetScope, BudgetSpec,
            BudgetStore,
        },
        interjection::PendingInterjection,
        runtime_contract::{ManagedRunRequest, ProgramSubmission},
    };
    async fn check_retention(url: &str) {
        let a = NetworkRuntimeCore::connect(url).await.unwrap();
        let b = NetworkRuntimeCore::connect(url).await.unwrap();
        let compiled = crate::network_storage::test_fixture::compiled_program();
        let prefix = format!("retention-{}", uuid::Uuid::new_v4());
        let mut runs = vec![];
        for i in 0..4 {
            let run = format!("{prefix}-{i}");
            let input = Some(PendingInterjection {
                text: "retention".into(),
                attachments: vec![],
            });
            let req = ManagedRunRequest {
                run_id: run.clone(),
                thread_id: run.clone(),
                system: "retention".into(),
                release: "f".repeat(64),
                program: "chat".into(),
                input: input.clone(),
                parameters: None,
                approval_mode: None,
            };
            a.enqueue_managed_job(
                req,
                ProgramSubmission::for_program(&compiled, &run, &run, input).unwrap(),
            )
            .await
            .unwrap();
            if i < 3 {
                a.cancel_queued_job(&run).await.unwrap();
            }
            runs.push(run);
        }
        let old = runs.first().unwrap();
        let leased = runs.get(1).unwrap();
        let budgeted = runs.get(2).unwrap();
        let queued = runs.get(3).unwrap();
        let lease_key = b
            .execution_job(leased)
            .await
            .unwrap()
            .unwrap()
            .submission
            .thread_key();
        let live = b
            .acquire_lease(lease_key, "retention-live".into(), Duration::from_secs(60))
            .await
            .unwrap();
        let scope = BudgetScope {
            root_run_id: budgeted.clone(),
            identity: "unsettled".into(),
        };
        let spec = BudgetSpec {
            scope,
            limits: BudgetLimits::default(),
        };
        let request = BudgetRequest {
            operation_id: "pending".into(),
            fingerprint: "a".repeat(64),
            reserve: BudgetCost {
                model_calls: 1,
                ..Default::default()
            },
            depth: 0,
            activity: BudgetActivity::Operation,
            unbounded_tokens: false,
        };
        assert!(matches!(
            a.reserve(&spec, &request).await.unwrap(),
            BudgetDecision::Granted(_)
        ));
        // A candidate held by a competing thread must be skipped, never
        // waited on while the global admission rail is locked.
        let old_key = b
            .execution_job(old)
            .await
            .unwrap()
            .unwrap()
            .submission
            .thread_key();
        let mut blocking = b.begin().await.unwrap();
        b.lock_thread(&mut blocking, &old_key, false)
            .await
            .unwrap()
            .unwrap();
        let mut attempt = a.begin().await.unwrap();
        a.checked_sequence(&mut attempt, "job").await.unwrap();
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM nofy_runtime_jobs_v1 WHERE managed_payload IS NOT NULL",
        )
        .fetch_one(&mut *attempt)
        .await
        .unwrap();
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            a.ensure_managed_capacity(&mut attempt, count),
        )
        .await
        .expect("retention must skip competing locks");
        drop(attempt);
        blocking.commit().await.unwrap();
        assert!(b.managed_run(old).await.unwrap().is_some());
        let mut tx = a.begin().await.unwrap();
        a.checked_sequence(&mut tx, "job").await.unwrap();
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM nofy_runtime_jobs_v1 WHERE managed_payload IS NOT NULL",
        )
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        a.ensure_managed_capacity(&mut tx, count).await.unwrap();
        tx.commit().await.unwrap();
        assert!(b.managed_run(old).await.unwrap().is_none());
        assert!(b.execution_job(old).await.unwrap().is_some());
        for run in [leased, budgeted, queued] {
            assert!(
                b.managed_run(run).await.unwrap().is_some(),
                "protected managed root must survive"
            );
        }
        b.release_lease(&live).await.unwrap();
    }
    #[tokio::test]
    #[ignore = "requires dedicated disposable PostgreSQL test database"]
    async fn postgres_managed_retention_contract() {
        check_retention(&std::env::var("NOFY_TEST_RUNTIME_POSTGRES_URL").unwrap()).await;
    }
    #[tokio::test]
    #[ignore = "requires dedicated disposable MySQL test database"]
    async fn mysql_managed_retention_contract() {
        check_retention(&std::env::var("NOFY_TEST_RUNTIME_MYSQL_URL").unwrap()).await;
    }
}
