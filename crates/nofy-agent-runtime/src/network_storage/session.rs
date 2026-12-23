//! Native session binding and immutable command identity. Thread ownership
//! serializes all binding/turn updates with producer and worker admission.
use super::*;
use crate::{
    runtime_contract::*,
    session_policy as policy,
    system::{bounded_name, content_digest},
};
mod admission;
mod branches;
mod commands;
mod contracts;
mod queries;
mod start;
mod titles;
mod turns;

fn db_integer(n: u64) -> Result<i64, Error> {
    i64::try_from(n).map_err(|_| invalid("session integer out of range"))
}
fn fork_index(b: &SessionBinding) -> Result<Option<i64>, Error> {
    b.branch
        .as_ref()
        .map(|v| i64::try_from(v.through_message).map_err(|_| invalid("branch index out of range")))
        .transpose()
}
fn verify_binding_row(row: &sqlx::any::AnyRow, id: &str) -> Result<SessionBinding, Error> {
    let b: SessionBinding = decode(&row.try_get::<String, _>("payload").map_err(db_error)?)?;
    let s = &b.session;
    let p = &b.profile;
    let parent = b.branch.as_ref().map(|x| x.parent_session_id.clone());
    let source = b.branch.as_ref().map(|x| x.source_run_id.clone());
    if s.protocol != "nofy.session/v1"
        || p.protocol != "nofy.session-profile/v1"
        || p.session_id != s.id
        || s.id != id
        || !matches!(p.lifecycle.as_str(), "open" | "closed")
        || s.budget_root_run_id != s.root_run_id
        || b.thread_key != crate::state::checkpoint_key(&s.agent_name, &s.thread_id)
        || row.try_get::<String, _>("session_id").map_err(db_error)? != s.id
        || row.try_get::<String, _>("thread_key").map_err(db_error)? != b.thread_key
        || row.try_get::<String, _>("thread_hash").map_err(db_error)? != digest_key(&b.thread_key)
        || row
            .try_get::<String, _>("active_release")
            .map_err(db_error)?
            != s.release
        || row.try_get::<String, _>("pin_mode").map_err(db_error)? != s.pin_mode.column_value()
        || row
            .try_get::<Option<String>, _>("parent_session_id")
            .map_err(db_error)?
            != parent
        || row
            .try_get::<Option<String>, _>("fork_turn_id")
            .map_err(db_error)?
            != source
        || row
            .try_get::<Option<i64>, _>("fork_msg_idx")
            .map_err(db_error)?
            != fork_index(&b)?
        || row.try_get::<i64, _>("revision").map_err(db_error)? != db_integer(p.revision)?
        || row.try_get::<String, _>("lifecycle").map_err(db_error)? != p.lifecycle
        || row.try_get::<i64, _>("archived").map_err(db_error)? != i64::from(p.archived)
        || row
            .try_get::<Option<String>, _>("display_name")
            .map_err(db_error)?
            != p.display_name
        || row.try_get::<String, _>("labels").map_err(db_error)? != encode(&p.labels)?
        || row
            .try_get::<Option<String>, _>("policy_json")
            .map_err(db_error)?
            != p.policy.as_ref().map(encode).transpose()?
        || row.try_get::<String, _>("digest").map_err(db_error)? != content_digest(&b)?
    {
        return Err(invalid("session binding identity changed"));
    }
    bounded_name(&s.id)?;
    s.pin_mode.validate()?;
    validate_session_labels(&p.labels)?;
    Ok(b)
}

impl NetworkRuntimeCore {
    pub(super) async fn session_by_id(
        &self,
        tx: &mut NativeTransaction<'_>,
        id: &str,
    ) -> Result<Option<SessionBinding>, Error> {
        let stmt = self.query(
            "SELECT * FROM nofy_runtime_sessions_v1 WHERE session_hash=$1",
            "SELECT * FROM nofy_runtime_sessions_v1 WHERE session_hash=?",
        );
        let row = sqlx::query(stmt)
            .bind(digest_key(id))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        let Some(row) = row else { return Ok(None) };
        let b = verify_binding_row(&row, id)?;
        let origin = self
            .read_job(tx, &b.session.root_run_id, false)
            .await?
            .ok_or_else(|| invalid("session origin job missing"))?;
        let managed = self
            .managed_request_in_tx(tx, &b.session.root_run_id, false)
            .await?
            .ok_or_else(|| invalid("session origin request missing"))?;
        if origin.digest != b.submission_digest
            || origin.submission.thread_key() != b.thread_key
            || origin.submission.composition_digest != b.composition_digest
            || content_digest(&origin.submission.snapshot)? != b.snapshot_digest
            || managed.system != b.session.system
            || managed.program != b.session.program
        {
            return Err(invalid("session origin proof changed"));
        }
        let p = &b.profile;
        if p.policy_revision == 0 && b.branch.is_none() {
            let a = policy::agent_snapshot(&origin.submission.snapshot)
                .ok_or_else(|| invalid("session origin not Agent"))?;
            if encode(&policy::Frozen::from_snapshot(a, &managed.release)?)? != encode(&p.policy)?
                || p.last_policy_command.is_some()
            {
                return Err(invalid("initial session policy origin changed"));
            }
        } else if p.policy_revision > 0 {
            let command = p
                .last_policy_command
                .as_ref()
                .ok_or_else(|| invalid("session policy command missing"))?;
            let op = self
                .read_session_operation(tx, command, false)
                .await?
                .ok_or_else(|| invalid("session policy receipt missing"))?;
            if op.receipt.phase != "applied"
                || op.receipt.operation != "session.reconfigure"
                || op.receipt.session_id != id
                || op.receipt.policy_revision.as_deref()
                    != Some(p.policy_revision.to_string().as_str())
                || encode(&p.policy.as_ref().map(|x| &x.identity))?
                    != encode(&op.receipt.session.as_ref().and_then(|s| s.policy.as_ref()))?
            {
                return Err(invalid("session policy receipt changed"));
            }
        } else {
            let branch = b
                .branch
                .as_ref()
                .ok_or_else(|| invalid("session branch missing"))?;
            let op = self
                .read_session_operation(tx, &branch.command_id, false)
                .await?
                .ok_or_else(|| invalid("branch receipt missing"))?;
            let prep = op
                .prepared
                .as_ref()
                .ok_or_else(|| invalid("branch preparation missing"))?;
            let seed = prep
                .branch
                .as_ref()
                .ok_or_else(|| invalid("branch seed missing"))?;
            if branch.protocol != "nofy.session-branch/v1"
                || branch.session_id != id
                || branch.root_run_id != b.session.root_run_id
                || op.receipt.session_id != id
                || !matches!(op.receipt.phase.as_str(), "applied" | "prepared")
                || !matches!(
                    op.receipt.operation.as_str(),
                    "session.fork" | "session.rewind"
                )
                || encode(&seed.policy)? != encode(&p.policy)?
                || encode(&prep.policy)? != encode(&seed.policy)?
                || p.last_policy_command.is_some()
            {
                return Err(invalid("session branch lineage changed"));
            }
        }
        Ok(Some(b))
    }

    pub(super) async fn session_on_thread(
        &self,
        tx: &mut NativeTransaction<'_>,
        key: &str,
    ) -> Result<Option<SessionBinding>, Error> {
        let stmt = self.query(
            "SELECT session_id FROM nofy_runtime_sessions_v1 WHERE thread_hash=$1",
            "SELECT session_id FROM nofy_runtime_sessions_v1 WHERE thread_hash=?",
        );
        if let Some(id) = sqlx::query_scalar::<_, String>(stmt)
            .bind(digest_key(key))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
        {
            let b = self
                .session_by_id(tx, &id)
                .await?
                .ok_or_else(|| invalid("session disappeared"))?;
            if b.thread_key != key {
                return Err(invalid("session thread identity changed"));
            }
            return Ok(Some(b));
        }
        Ok(None)
    }

    async fn lock_session(
        &self,
        tx: &mut NativeTransaction<'_>,
        id: &str,
    ) -> Result<Option<SessionBinding>, Error> {
        let stmt = self.query(
            "SELECT thread_key FROM nofy_runtime_sessions_v1 WHERE session_hash=$1",
            "SELECT thread_key FROM nofy_runtime_sessions_v1 WHERE session_hash=?",
        );
        let Some(key) = sqlx::query_scalar::<_, String>(stmt)
            .bind(digest_key(id))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
        else {
            return Ok(None);
        };
        self.lock_thread(tx, &key, false)
            .await?
            .ok_or_else(|| invalid("session thread missing"))?;
        let b = self
            .session_by_id(tx, id)
            .await?
            .ok_or_else(|| invalid("session disappeared"))?;
        if b.thread_key != key {
            return Err(invalid("session thread changed"));
        }
        Ok(Some(b))
    }

    async fn insert_session(
        &self,
        tx: &mut NativeTransaction<'_>,
        b: &SessionBinding,
    ) -> Result<(), Error> {
        let s = &b.session;
        if tx.managed() {
            tx.stage_declaration("session", &s.id, &encode(b)?)?;
        }
        let p = &b.profile;
        let stmt = self.query(
            concat!(
                "INSERT INTO nofy_runtime_sessions_v1(session_hash,sessio",
                "n_id,thread_hash,thread_key,active_release,pin_mode,pare",
                "nt_session_id,fork_turn_id,fork_msg_idx,revision,lifecyc",
                "le,archived,display_name,labels,policy_json,digest,paylo",
                "ad) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$1",
                "4,$15,$16,$17)",
            ),
            concat!(
                "INSERT INTO nofy_runtime_sessions_v1(session_hash,sessio",
                "n_id,thread_hash,thread_key,active_release,pin_mode,pare",
                "nt_session_id,fork_turn_id,fork_msg_idx,revision,lifecyc",
                "le,archived,display_name,labels,policy_json,digest,paylo",
                "ad) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            ),
        );
        sqlx::query(stmt)
            .bind(digest_key(&s.id))
            .bind(&s.id)
            .bind(digest_key(&b.thread_key))
            .bind(&b.thread_key)
            .bind(&s.release)
            .bind(s.pin_mode.column_value())
            .bind(b.branch.as_ref().map(|x| &x.parent_session_id))
            .bind(b.branch.as_ref().map(|x| &x.source_run_id))
            .bind(fork_index(b)?)
            .bind(db_integer(p.revision)?)
            .bind(&p.lifecycle)
            .bind(i64::from(p.archived))
            .bind(&p.display_name)
            .bind(encode(&p.labels)?)
            .bind(p.policy.as_ref().map(encode).transpose()?)
            .bind(content_digest(b)?)
            .bind(encode(b)?)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        tx.note_session();
        Ok(())
    }
    async fn update_session(
        &self,
        tx: &mut NativeTransaction<'_>,
        b: &SessionBinding,
    ) -> Result<(), Error> {
        let p = &b.profile;
        let s = &b.session;
        if tx.managed() {
            let stmt = self.query(
                "SELECT policy_json FROM nofy_runtime_sessions_v1 WHERE session_hash=$1",
                "SELECT policy_json FROM nofy_runtime_sessions_v1 WHERE session_hash=?",
            );
            let old = sqlx::query_scalar::<_, Option<String>>(stmt)
                .bind(digest_key(&s.id))
                .fetch_one(&mut **tx)
                .await
                .map_err(db_error)?;
            let new = p.policy.as_ref().map(encode).transpose()?;
            if old != new {
                tx.stage_declaration("session", &s.id, &encode(b)?)?;
            }
        }
        let stmt = self.query(
            concat!(
                "UPDATE nofy_runtime_sessions_v1 SET ",
                "active_release=$1,pin_mode=$2,revision=$3,lifecycle=$4,a",
                "rchived=$5,display_name=$6,labels=$7,policy_json=$8,dige",
                "st=$9,payload=$10 WHERE session_hash=$11",
            ),
            concat!(
                "UPDATE nofy_runtime_sessions_v1 SET ",
                "active_release=?,pin_mode=?,revision=?,lifecycle=?,archi",
                "ved=?,display_name=?,labels=?,policy_json=?,digest=?,pay",
                "load=? WHERE session_hash=?",
            ),
        );
        sqlx::query(stmt)
            .bind(&s.release)
            .bind(s.pin_mode.column_value())
            .bind(db_integer(p.revision)?)
            .bind(&p.lifecycle)
            .bind(i64::from(p.archived))
            .bind(&p.display_name)
            .bind(encode(&p.labels)?)
            .bind(p.policy.as_ref().map(encode).transpose()?)
            .bind(content_digest(b)?)
            .bind(encode(b)?)
            .bind(digest_key(&s.id))
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        tx.note_session();
        Ok(())
    }
    async fn session_state_in_tx(
        &self,
        tx: &mut NativeTransaction<'_>,
        b: &SessionBinding,
    ) -> Result<SessionState, Error> {
        let thread = self
            .lock_thread(tx, &b.thread_key, false)
            .await?
            .ok_or_else(|| invalid("session thread missing"))?;
        let active = if thread.active.is_empty() {
            None
        } else {
            Some(thread.active)
        };
        let busy = if let Some(id) = &active {
            let r = self
                .read_run(tx, id, false)
                .await?
                .ok_or_else(|| invalid("active session run missing"))?;
            if r.thread != b.thread_key {
                return Err(invalid("active session run changed"));
            }
            matches!(r.record.status.as_str(), "running" | "paused")
        } else {
            false
        };
        let pending = self.job_on_thread(tx, &b.thread_key, true).await?.is_some();
        b.state(active, busy, pending)
    }
    pub async fn session_state(&self, id: &str) -> Result<Option<SessionState>, Error> {
        let mut tx = self.begin().await?;
        let state = if let Some(b) = self.lock_session(&mut tx, id).await? {
            Some(self.session_state_in_tx(&mut tx, &b).await?)
        } else {
            None
        };
        tx.commit().await?;
        Ok(state)
    }
    pub async fn session_now_ms(&self) -> Result<u64, Error> {
        let mut tx = self.begin().await?;
        let now = self.now(&mut tx).await?;
        tx.commit().await?;
        u64::try_from(now).map_err(|_| invalid("negative database time"))
    }
}
