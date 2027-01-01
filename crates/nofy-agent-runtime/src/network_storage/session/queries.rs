use super::*;
fn page_limit(limit: usize) -> Result<i64, Error> {
    if !(1..=256).contains(&limit) {
        return Err(Error::Composition(
            "session page limit must be 1..=256".into(),
        ));
    }
    Ok(limit as i64)
}
impl NetworkRuntimeCore {
    pub async fn session(&self, id: &str) -> Result<Option<SessionView>, Error> {
        bounded_name(id)?;
        let mut tx = self.begin().await?;
        let result = if let Some(b) = self.lock_session(&mut tx, id).await? {
            let thread = self
                .lock_thread(&mut tx, &b.thread_key, false)
                .await?
                .ok_or_else(|| invalid("session thread missing"))?;
            Some(b.view((!thread.active.is_empty()).then_some(thread.active)))
        } else {
            None
        };
        tx.commit().await?;
        Ok(result)
    }
    pub async fn session_states(
        &self,
        after: &str,
        limit: usize,
        include_archived: bool,
    ) -> Result<Vec<SessionState>, Error> {
        if !after.is_empty() {
            bounded_name(after)?;
        }
        let limit = page_limit(limit)?;
        let mut tx = self.begin().await?;
        let stmt = self.query(
            concat!(
                "SELECT session_id FROM nofy_runtime_sessions_v1 WHERE ",
                "session_id COLLATE \"C\">$1 AND ($2=1 OR archived=0) ",
                "ORDER BY session_id COLLATE \"C\" LIMIT $3",
            ),
            concat!(
                "SELECT session_id FROM nofy_runtime_sessions_v1 WHERE ",
                "session_id>? AND (?=1 OR archived=0) ORDER BY ",
                "session_id LIMIT ?",
            ),
        );
        let ids = sqlx::query_scalar::<_, String>(stmt)
            .bind(after)
            .bind(i64::from(include_archived))
            .bind(limit)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_error)?;
        // Snapshot the bounded page in one read transaction. No thread lock is
        // held across multiple roots; each state is re-read independently.
        tx.commit().await?;
        let mut result = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(s) = self.session_state(&id).await?
                && (include_archived || !s.archived)
            {
                result.push(s);
            }
        }
        Ok(result)
    }
    pub async fn sessions(&self, after: &str, limit: usize) -> Result<Vec<SessionView>, Error> {
        let states = self.session_states(after, limit, true).await?;
        states
            .into_iter()
            .map(|s| decode(&s.native_view_json))
            .collect()
    }
    pub async fn session_turns(
        &self,
        id: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<SessionTurn>, Error> {
        let mut tx = self.begin().await?;
        let b = self
            .lock_session(&mut tx, id)
            .await?
            .ok_or_else(|| invalid("session not found"))?;
        let stmt = self.query(
            concat!(
                "SELECT run_id,job_seq,submission_digest,admitted_at_ms ",
                "FROM nofy_runtime_session_turns_v1 WHERE ",
                "session_hash=$1 AND job_seq>$2 ORDER BY job_seq LIMIT $3",
            ),
            concat!(
                "SELECT run_id,job_seq,submission_digest,admitted_at_ms ",
                "FROM nofy_runtime_session_turns_v1 WHERE session_hash=? ",
                "AND job_seq>? ORDER BY job_seq LIMIT ?",
            ),
        );
        let rows = sqlx::query(stmt)
            .bind(digest_key(id))
            .bind(db_integer(after)?)
            .bind(page_limit(limit)?)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_error)?;
        let mut result = Vec::with_capacity(rows.len());
        for row in rows {
            let run: String = row.try_get("run_id").map_err(db_error)?;
            let job = self
                .read_job(&mut tx, &run, false)
                .await?
                .ok_or_else(|| invalid("session turn job missing"))?;
            self.verify_session_member(&mut tx, &b, &job).await?;
            result.push(SessionTurn {
                sequence: job.sequence,
                run_id: run,
                submission_digest: job.digest,
                admitted_at_ms: u64::try_from(
                    row.try_get::<i64, _>("admitted_at_ms").map_err(db_error)?,
                )
                .map_err(|_| invalid("negative session admission time"))?,
                status: job.status,
            });
        }
        tx.commit().await?;
        Ok(result)
    }
    pub async fn session_command_request(
        &self,
        id: &str,
        command: &str,
    ) -> Result<Option<serde_json::Value>, Error> {
        bounded_name(id)?;
        bounded_name(command)?;
        let mut tx = self.begin().await?;
        let result = self
            .read_session_operation(&mut tx, command, false)
            .await?
            .filter(|op| op.receipt.session_id == id)
            .map(|op| op.request);
        tx.commit().await?;
        Ok(result)
    }

    pub async fn session_command_receipt(
        &self,
        id: &str,
        command: &str,
    ) -> Result<Option<SessionReceipt>, Error> {
        bounded_name(id)?;
        bounded_name(command)?;
        let mut tx = self.begin().await?;
        let r = self
            .read_session_operation(&mut tx, command, false)
            .await?
            .map(|o| o.receipt)
            .filter(|r| r.session_id == id);
        tx.commit().await?;
        Ok(r)
    }
    pub async fn session_turn_receipt(
        &self,
        id: &str,
        run: &str,
    ) -> Result<Option<SessionReceipt>, Error> {
        bounded_name(id)?;
        bounded_name(run)?;
        let mut tx = self.begin().await?;
        let stmt = self.query(
            concat!(
                "SELECT command_id FROM nofy_runtime_session_ops_v1 ",
                "WHERE session_hash=$1 AND run_hash=$2 LIMIT 1",
            ),
            concat!(
                "SELECT command_id FROM nofy_runtime_session_ops_v1 ",
                "WHERE session_hash=? AND run_hash=? LIMIT 1",
            ),
        );
        let command = sqlx::query_scalar::<_, String>(stmt)
            .bind(digest_key(id))
            .bind(digest_key(run))
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?;
        let r = if let Some(c) = command {
            self.read_session_operation(&mut tx, &c, false)
                .await?
                .map(|o| o.receipt)
                .filter(|o| o.session_id == id && o.run_id.as_deref() == Some(run))
        } else {
            None
        };
        tx.commit().await?;
        Ok(r)
    }
    pub async fn session_policy_view(&self, id: &str) -> Result<Option<serde_json::Value>, Error> {
        let backend = match self.dialect {
            NetworkDialect::Postgres => "postgres",
            NetworkDialect::MySql => "mysql",
        };
        Ok(self.session_state(id).await?.map(|s| {
            serde_json::json!({
                "session_id": s.session_id,
                "session_revision": s.session_revision,
                "policy_revision": s.policy_revision,
                "policy": s.policy,
                "runtime_store_json": serde_json::json!({
                    "logical_identity": self.authority_identity(),
                    "backend": backend,
                }).to_string(),
            })
        }))
    }
    pub async fn session_policy_admission(
        &self,
        id: &str,
        run: &str,
    ) -> Result<Option<serde_json::Value>, Error> {
        let mut tx = self.begin().await?;
        let i = self.read_admission_intent(&mut tx, run).await?;
        tx.commit().await?;
        Ok(i.filter(|i| i.session_id == id).map(|i| {
            let phase = match (&i.evaluation_error, &i.proposal) {
                (Some(_), _) => "evaluation_failed",
                (_, None) => "prepared",
                (_, Some(p)) if p.decision == policy::Decision::Allow => "allowed",
                _ => "rejected",
            };
            serde_json::json!({
                "protocol": "nofy.session.admission/v1",
                "session_id": i.session_id,
                "run_id": i.run_id,
                "job_digest": i.job_digest,
                "session_revision": i.input.session.as_ref().map(|s| s.session_revision.clone()).unwrap_or_else(|| "0".into()),
                "policy_revision": i.policy_revision.to_string(),
                "policy": i.policy.as_ref().map(|p| p.identity.clone()),
                "phase": phase,
                "proposal": i.proposal,
                "error": i.evaluation_error,
            })
        }))
    }
}
