use super::*;
use crate::runtime_contract::session_title::normalize;

impl NetworkRuntimeCore {
    pub(super) async fn register_session_title(
        &self,
        tx: &mut NativeTransaction<'_>,
        b: &SessionBinding,
        job: &ProgramJobRecord,
        automatic: bool,
    ) -> Result<bool, Error> {
        let Some(input) = &job.submission.input else {
            return Ok(false);
        };
        let stmt = self.query(
            "SELECT title_run_id FROM nofy_runtime_sessions_v1 WHERE session_hash=$1",
            "SELECT title_run_id FROM nofy_runtime_sessions_v1 WHERE session_hash=?",
        );
        let existing = sqlx::query_scalar::<_, Option<String>>(stmt)
            .bind(digest_key(&b.session.id))
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
        if existing.is_some() {
            return Ok(true);
        }
        let fallback = normalize(&input.text, 5, 40)?;
        if fallback.is_empty() {
            return Ok(false);
        }
        let stmt = self.query(
            concat!(
                "UPDATE nofy_runtime_sessions_v1 SET ",
                "title_run_id=$1,title_text=$2,title_pending=$3 WHERE ",
                "session_hash=$4 AND title_run_id IS NULL",
            ),
            concat!(
                "UPDATE nofy_runtime_sessions_v1 SET ",
                "title_run_id=?,title_text=?,title_pending=? WHERE ",
                "session_hash=? AND title_run_id IS NULL",
            ),
        );
        sqlx::query(stmt)
            .bind(&job.submission.run_id)
            .bind(fallback)
            .bind(i64::from(automatic && b.branch.is_none()))
            .bind(digest_key(&b.session.id))
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        tx.note_session();
        Ok(true)
    }
    pub async fn project_session_titles(
        &self,
        mut rows: Vec<SessionState>,
    ) -> Result<Vec<SessionState>, Error> {
        if rows.iter().all(|s| s.display_name.is_some()) {
            return Ok(rows);
        }
        let mut tx = self.begin().await?;
        let stmt = self.query(
            concat!(
                "SELECT session_id,title_text FROM ",
                "nofy_runtime_sessions_v1 WHERE session_hash=$1",
            ),
            "SELECT session_id,title_text FROM nofy_runtime_sessions_v1 WHERE session_hash=?",
        );
        for r in &mut rows {
            if r.display_name.is_none()
                && let Some(row) = sqlx::query(stmt)
                    .bind(digest_key(&r.session_id))
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(db_error)?
            {
                if row.try_get::<String, _>("session_id").map_err(db_error)? != r.session_id {
                    return Err(invalid("session title identity changed"));
                }
                r.display_name = row.try_get("title_text").map_err(db_error)?;
            }
        }
        tx.commit().await?;
        Ok(rows)
    }
    pub async fn backfill_titles(&self, after: String) -> Result<Option<String>, Error> {
        let mut tx = self.begin().await?;
        let stmt = self.query(
            concat!(
                "SELECT session_id FROM nofy_runtime_sessions_v1 WHERE ",
                "session_id COLLATE \"C\">$1 AND title_run_id IS NULL ",
                "AND display_name IS NULL ORDER BY session_id COLLATE ",
                "\"C\" LIMIT 64",
            ),
            concat!(
                "SELECT session_id FROM nofy_runtime_sessions_v1 WHERE ",
                "session_id>? AND title_run_id IS NULL AND display_name ",
                "IS NULL ORDER BY session_id LIMIT 64",
            ),
        );
        let ids = sqlx::query_scalar::<_, String>(stmt)
            .bind(after)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_error)?;
        tx.commit().await?;
        for id in &ids {
            let mut tx = self.begin().await?;
            if let Some(b) = self.lock_session(&mut tx, id).await? {
                let stmt = self.query(
                    concat!(
                        "SELECT run_id FROM nofy_runtime_session_turns_v1 WHERE ",
                        "session_hash=$1 ORDER BY job_seq",
                    ),
                    concat!(
                        "SELECT run_id FROM nofy_runtime_session_turns_v1 WHERE ",
                        "session_hash=? ORDER BY job_seq",
                    ),
                );
                let runs = sqlx::query_scalar::<_, String>(stmt)
                    .bind(digest_key(id))
                    .fetch_all(&mut *tx)
                    .await
                    .map_err(db_error)?;
                for run in runs {
                    if let Some(job) = self.read_job(&mut tx, &run, false).await?
                        && self
                            .register_session_title(&mut tx, &b, &job, false)
                            .await?
                    {
                        break;
                    }
                }
            }
            tx.commit().await?;
        }
        Ok(ids.into_iter().last())
    }
    pub async fn claim_title(&self) -> Result<(Option<(String, String)>, bool), Error> {
        let mut tx = self.begin().await?;
        // No thread locks follow this advisory title-only claim. JSON is
        // inspected in native SQL, correlated to the original root id.
        let stmt = self.query(
            concat!(
                "SELECT session_id,title_run_id FROM ",
                "nofy_runtime_sessions_v1 s WHERE title_pending=1 AND ",
                "display_name IS NULL AND title_run_id IS NOT NULL AND ",
                "EXISTS(SELECT 1 FROM nofy_runtime_events_v1 e WHERE ",
                "e.root_hash=encode(sha256(convert_to(s.title_run_id,'UTF",
                "8')),'hex') AND (e.payload::jsonb #>> ",
                "'{scope,run_id}')=s.title_run_id AND (e.payload::jsonb ",
                "#>> '{event,type}')='model_completed') ORDER BY ",
                "session_id COLLATE \"C\" LIMIT 1 FOR UPDATE",
            ),
            concat!(
                "SELECT session_id,title_run_id FROM ",
                "nofy_runtime_sessions_v1 s WHERE title_pending=1 AND ",
                "display_name IS NULL AND title_run_id IS NOT NULL AND ",
                "EXISTS(SELECT 1 FROM nofy_runtime_events_v1 e WHERE ",
                "e.root_hash=SHA2(s.title_run_id,256) AND BINARY ",
                "JSON_UNQUOTE(JSON_EXTRACT(e.payload,'$.scope.run_id'))=B",
                "INARY s.title_run_id AND ",
                "JSON_UNQUOTE(JSON_EXTRACT(e.payload,'$.event.type'))='mo",
                "del_completed') ORDER BY session_id LIMIT 1 FOR UPDATE",
            ),
        );
        let row = sqlx::query(stmt)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?;
        let claim = if let Some(row) = row {
            let id: String = row.try_get("session_id").map_err(db_error)?;
            let run: String = row.try_get("title_run_id").map_err(db_error)?;
            let stmt = self.query(
                concat!(
                    "UPDATE nofy_runtime_sessions_v1 SET title_pending=0 ",
                    "WHERE session_hash=$1 AND title_pending=1",
                ),
                concat!(
                    "UPDATE nofy_runtime_sessions_v1 SET title_pending=0 ",
                    "WHERE session_hash=? AND title_pending=1",
                ),
            );
            let count = sqlx::query(stmt)
                .bind(digest_key(&id))
                .execute(&mut *tx)
                .await
                .map_err(db_error)?
                .rows_affected();
            if count != 1 {
                return Err(invalid("session title claim changed"));
            }
            tx.note_session();
            Some((id, run))
        } else {
            None
        };
        let waiting = if claim.is_none() {
            let stmt = self.query(
                concat!(
                    "SELECT COUNT(*) FROM nofy_runtime_sessions_v1 s WHERE ",
                    "s.title_pending=1 AND s.display_name IS NULL AND ",
                    "EXISTS(SELECT 1 FROM nofy_runtime_jobs_v1 j WHERE ",
                    "j.run_hash=encode(sha256(convert_to(s.title_run_id,'UTF8",
                    "')),'hex') AND j.status IN('queued','running'))",
                ),
                concat!(
                    "SELECT COUNT(*) FROM nofy_runtime_sessions_v1 s WHERE ",
                    "s.title_pending=1 AND s.display_name IS NULL AND ",
                    "EXISTS(SELECT 1 FROM nofy_runtime_jobs_v1 j WHERE ",
                    "j.run_hash=SHA2(s.title_run_id,256) AND j.status ",
                    "IN('queued','running'))",
                ),
            );
            sqlx::query_scalar::<_, i64>(stmt)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_error)?
                > 0
        } else {
            false
        };
        tx.commit().await?;
        Ok((claim, waiting))
    }
    pub async fn session_title_is_current(&self, id: &str) -> Result<bool, Error> {
        let mut tx = self.begin().await?;
        let stmt = self.query(
            concat!(
                "SELECT COUNT(*) FROM nofy_runtime_sessions_v1 WHERE ",
                "session_hash=$1 AND title_run_id IS NOT NULL AND ",
                "display_name IS NULL",
            ),
            concat!(
                "SELECT COUNT(*) FROM nofy_runtime_sessions_v1 WHERE ",
                "session_hash=? AND title_run_id IS NOT NULL AND ",
                "display_name IS NULL",
            ),
        );
        let exists = sqlx::query_scalar::<_, i64>(stmt)
            .bind(digest_key(id))
            .fetch_one(&mut *tx)
            .await
            .map_err(db_error)?
            != 0;
        tx.commit().await?;
        Ok(exists)
    }
    pub async fn finish_title(&self, id: String, run: String, title: String) -> Result<(), Error> {
        let mut tx = self.begin().await?;
        let stmt = self.query(
            concat!(
                "UPDATE nofy_runtime_sessions_v1 SET title_text=$1 WHERE ",
                "session_hash=$2 AND title_run_id=$3 AND display_name IS ",
                "NULL",
            ),
            concat!(
                "UPDATE nofy_runtime_sessions_v1 SET title_text=? WHERE ",
                "session_hash=? AND BINARY title_run_id=BINARY ? AND ",
                "display_name IS NULL",
            ),
        );
        let changed = sqlx::query(stmt)
            .bind(title)
            .bind(digest_key(&id))
            .bind(run)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?
            .rows_affected();
        if changed > 0 {
            tx.note_session();
        }
        tx.commit().await
    }
}
