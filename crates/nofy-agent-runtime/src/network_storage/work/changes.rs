//! The native journal is the authoritative cross-process observation path;
//! database notifications may later wake readers, but cannot replace it.
use super::*;
use crate::runtime_contract::{WorkChange, WorkChanges};
pub(super) fn cursor(kind: &str, scope: &str, value: i64) -> String {
    serde_json::json!([1, kind, scope, value.to_string()]).to_string()
}
fn parse_cursor(value: &str, kind: &str, scope: &str) -> Result<i64, Error> {
    let (version, mode, owner, seq): (u8, String, String, String) = decode(value)?;
    let index = seq
        .parse::<i64>()
        .map_err(|_| invalid("bad work cursor position"))?;
    if version != 1 || mode != kind || owner != scope || index < 0 || index.to_string() != seq {
        return Err(Error::Composition(
            "work cursor belongs to another scope or is malformed".into(),
        ));
    }
    Ok(index)
}
impl NetworkRuntimeCore {
    async fn work_changes_page(
        &self,
        session: bool,
        scope: &str,
        after: i64,
        ids: &[String],
        limit: usize,
    ) -> Result<(Vec<WorkChange>, i64, bool), Error> {
        let mut tx = self.begin().await?;
        let max = self.work_watermark(&mut tx).await?;
        if after > max {
            return Err(Error::Composition(
                "work change cursor is ahead of journal".into(),
            ));
        }
        // Scope is selected only by a fixed native SQL constant, never by
        // external interpolation. Bound both the high watermark and filters.
        let stmt = match (self.dialect, session) {
            (NetworkDialect::Postgres, false) => {
                "SELECT c.change_seq,c.root_hash,c.root_id,c.run_hash,c.run_id,c.change_kind,c.native_status,w.work_id FROM nofy_runtime_work_changes_v1 c LEFT JOIN nofy_runtime_children_v1 w ON w.root_hash=c.run_hash AND w.child_hash=c.run_hash AND w.mode='background' WHERE c.root_hash=$1 AND c.change_seq>$2 AND c.change_seq<=$3 AND ($4::jsonb='[]'::jsonb OR COALESCE(w.work_id,c.run_id) IN (SELECT jsonb_array_elements_text($4::jsonb))) ORDER BY c.change_seq LIMIT $5"
            }
            (NetworkDialect::Postgres, true) => {
                "SELECT c.change_seq,c.root_hash,c.root_id,c.run_hash,c.run_id,c.change_kind,c.native_status,w.work_id FROM nofy_runtime_work_changes_v1 c LEFT JOIN nofy_runtime_children_v1 w ON w.root_hash=c.run_hash AND w.child_hash=c.run_hash AND w.mode='background' WHERE (EXISTS(SELECT 1 FROM nofy_runtime_session_turns_v1 t WHERE t.run_hash=c.root_hash AND t.session_hash=$1) OR EXISTS(SELECT 1 FROM nofy_runtime_children_v1 b WHERE b.root_hash=c.root_hash AND b.child_hash=c.root_hash AND b.mode='background' AND b.session_hash=$1)) AND c.change_seq>$2 AND c.change_seq<=$3 AND ($4::jsonb='[]'::jsonb OR COALESCE(w.work_id,c.run_id) IN (SELECT jsonb_array_elements_text($4::jsonb))) ORDER BY c.change_seq LIMIT $5"
            }
            (NetworkDialect::MySql, false) => {
                "SELECT c.change_seq,c.root_hash,c.root_id,c.run_hash,c.run_id,c.change_kind,c.native_status,w.work_id FROM nofy_runtime_work_changes_v1 c LEFT JOIN nofy_runtime_children_v1 w ON w.root_hash=c.run_hash AND w.child_hash=c.run_hash AND w.mode='background' WHERE c.root_hash=? AND c.change_seq>? AND c.change_seq<=? AND (?='[]' OR JSON_CONTAINS(?,JSON_QUOTE(COALESCE(w.work_id,c.run_id)))) ORDER BY c.change_seq LIMIT ?"
            }
            (NetworkDialect::MySql, true) => {
                "SELECT c.change_seq,c.root_hash,c.root_id,c.run_hash,c.run_id,c.change_kind,c.native_status,w.work_id FROM nofy_runtime_work_changes_v1 c LEFT JOIN nofy_runtime_children_v1 w ON w.root_hash=c.run_hash AND w.child_hash=c.run_hash AND w.mode='background' WHERE (EXISTS(SELECT 1 FROM nofy_runtime_session_turns_v1 t WHERE t.run_hash=c.root_hash AND t.session_hash=?) OR EXISTS(SELECT 1 FROM nofy_runtime_children_v1 b WHERE b.root_hash=c.root_hash AND b.child_hash=c.root_hash AND b.mode='background' AND b.session_hash=?)) AND c.change_seq>? AND c.change_seq<=? AND (?='[]' OR JSON_CONTAINS(?,JSON_QUOTE(COALESCE(w.work_id,c.run_id)))) ORDER BY c.change_seq LIMIT ?"
            }
        };
        let filter = encode(&ids)?;
        let mut q = sqlx::query(stmt).bind(digest_key(scope));
        if session && self.dialect == NetworkDialect::MySql {
            q = q.bind(digest_key(scope));
        }
        q = q.bind(after).bind(max).bind(&filter);
        if self.dialect == NetworkDialect::MySql {
            q = q.bind(&filter);
        }
        let rows = q
            .bind((limit + 1) as i64)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_error)?;
        let mode = if session { "session" } else { "root" };
        let mut result = Vec::new();
        let mut last = after;
        for row in rows {
            if result.len() == limit {
                tx.commit().await?;
                return Ok((result, last, true));
            }
            let seq: i64 = row.try_get("change_seq").map_err(db_error)?;
            let root: String = row.try_get("root_id").map_err(db_error)?;
            let run: String = row.try_get("run_id").map_err(db_error)?;
            if row.try_get::<String, _>("root_hash").map_err(db_error)? != digest_key(&root)
                || row.try_get::<String, _>("run_hash").map_err(db_error)? != digest_key(&run)
                || seq <= last
                || seq > max
                || !session && root != scope
            {
                return Err(invalid("work change identity/cursor changed"));
            }
            if session
                && self
                    .work_membership(&mut tx, &root)
                    .await?
                    .as_ref()
                    .map(|m| m.0.as_str())
                    != Some(scope)
            {
                return Err(invalid("work change session membership changed"));
            }
            let work = row
                .try_get::<Option<String>, _>("work_id")
                .map_err(db_error)?
                .unwrap_or(run);
            if !ids.is_empty() && !ids.contains(&work) {
                return Err(invalid("work change filter changed"));
            }
            last = seq;
            result.push(WorkChange {
                cursor: cursor(mode, scope, seq),
                work_id: work,
                root_run_id: root,
                kind: row.try_get("change_kind").map_err(db_error)?,
                native_status: row.try_get("native_status").map_err(db_error)?,
            });
        }
        tx.commit().await?;
        Ok((result, max, false))
    }
    pub async fn wait_work(
        &self,
        session: bool,
        scope: &str,
        after: Option<String>,
        ids: Vec<String>,
        limit: usize,
        timeout: Duration,
    ) -> Result<WorkChanges, Error> {
        bounded_name(scope)?;
        if !(1..=64).contains(&limit)
            || ids.len() > 16
            || timeout > Duration::from_secs(30)
            || ids.iter().any(|id| id.is_empty() || id.len() > 1024)
        {
            return Err(Error::Composition("invalid work wait bounds".into()));
        }
        let mode = if session { "session" } else { "root" };
        let mut after = after
            .as_deref()
            .map(|v| parse_cursor(v, mode, scope))
            .transpose()?
            .unwrap_or(0);
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let (changes, latest, more) = self
                .work_changes_page(session, scope, after, &ids, limit)
                .await?;
            after = latest;
            if !changes.is_empty() || tokio::time::Instant::now() >= deadline {
                return Ok(WorkChanges {
                    changes,
                    watermark: cursor(mode, scope, after),
                    more,
                });
            }
            tokio::time::sleep_until(
                deadline.min(tokio::time::Instant::now() + Duration::from_millis(200)),
            )
            .await;
        }
    }
}
