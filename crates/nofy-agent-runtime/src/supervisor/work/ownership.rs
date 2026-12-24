//! Unified `ChildWork` background ownership stored directly in `agent_runtime_children` (`mode = 'background'`).
use super::*;
use crate::{
    program::ProgramSnapshot,
    system::{CompiledSystem, bounded_name, content_digest},
};

pub use crate::runtime_contract::WorkAdmission;

pub(in crate::supervisor) type WorkOwnership = crate::runtime_contract::OwnedWorkAdmission<Lease>;

const WORK_OWNER_CAPACITY: u64 = 64;
const WORK_OWNER_PRUNE_BATCH: i64 = 16;

const PRUNE_TERMINAL_WORK_OWNERS_SQL: &str = "DELETE FROM agent_runtime_children
WHERE key IN (
    SELECT w.key
    FROM agent_runtime_children w
    JOIN agent_runtime_jobs j ON j.run_id = w.run_id
    WHERE w.mode = 'background'
      AND w.session_id = ?1
      AND w.run_id != ?2
      AND j.status IN ('closed', 'cancelled', 'abandoned')
      AND NOT EXISTS (
          SELECT 1 FROM agent_runtime_runs r
          WHERE r.id = w.run_id
            AND json_valid(r.payload)
            AND json_extract(r.payload, '$.status') IN ('running', 'paused')
      )
      AND NOT EXISTS (
          SELECT 1 FROM agent_runtime_commands a
          WHERE a.scope = '' AND a.kind != 'cancel'
            AND a.run_id = w.run_id AND a.result IS NULL
      )
      AND NOT EXISTS (
          SELECT 1 FROM agent_runtime_approvals ap
          WHERE ap.decision IS NULL
            AND (
                ap.run_id = w.run_id
                OR EXISTS (
                    SELECT 1 FROM agent_runtime_children c
                    WHERE c.root_id = w.run_id AND c.mode = 'attached'
                      AND c.run_id = ap.run_id
                )
            )
      )
      AND NOT EXISTS (
          SELECT 1 FROM agent_runtime_commands k
          WHERE k.kind = 'cancel' AND k.acknowledged = 0
            AND json_valid(k.address)
            AND json_extract(k.address, '$.root_run_id') = w.run_id
      )
      AND NOT EXISTS (
          SELECT 1 FROM agent_runtime_children c
          WHERE c.root_id = w.run_id AND c.mode = 'attached'
            AND json_valid(c.payload)
            AND json_extract(c.payload, '$.status') IN ('running', 'paused')
      )
      AND NOT EXISTS (
          SELECT 1 FROM agent_runtime_leases l
          WHERE l.key = j.thread_key AND l.expires_ms > ?3
      )
      AND NOT EXISTS (
          SELECT 1 FROM agent_runtime_children child
          JOIN agent_runtime_jobs cj ON cj.run_id = child.run_id
          WHERE child.mode = 'background'
            AND child.origin_run_id = w.run_id
            AND cj.status NOT IN ('closed', 'cancelled', 'abandoned')
      )
    ORDER BY j.sequence ASC
    LIMIT ?4
)";

fn background_key(work_id: &str) -> String {
    format!("bg:{work_id}")
}

impl crate::runtime_contract::OwnedWorkAdmission<Lease> {
    pub(in crate::supervisor) fn admit(
        &self,
        tx: &rusqlite::Transaction<'_>,
        request: &jobs::ManagedRunRequest,
        hash: &str,
        now: u64,
    ) -> Result<(), Error> {
        if let Some(caller) = &self.caller {
            if caller.root_run_id != self.origin {
                return Err(Error::Checkpoint(
                    "work caller proof does not match origin".into(),
                ));
            }
            check_work_caller(tx, caller, now)?;
        }
        if session_of(tx, &self.origin)?.as_deref() != Some(&self.session_id) {
            return Err(Error::Composition(
                "work origin is outside the session".into(),
            ));
        }
        let stored: Option<(String, String, String)> = tx
            .query_row(
                "SELECT run_id, request_digest, origin_run_id FROM agent_runtime_children
                 WHERE mode = 'background' AND session_id = ?1 AND command_id = ?2",
                params![self.session_id, self.command_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(db_error)?;
        if let Some((run, digest, origin)) = stored {
            if run != request.run_id || digest != hash || origin != self.origin {
                return Err(Error::Checkpoint(
                    "work command ID reused with different input".into(),
                ));
            }
            if jobs::read_managed_request(tx, &run)?.is_none() {
                return Err(Error::Checkpoint(
                    "work is missing its original admission".into(),
                ));
            }
            return Ok(());
        }
        let (system, release): (String, String) = tx
            .query_row(
                "SELECT json_extract(managed_payload, '$.system'),
                        json_extract(managed_payload, '$.release')
                 FROM agent_runtime_jobs
                 WHERE run_id = ?1 AND managed_payload IS NOT NULL",
                [&self.origin],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(db_error)?;
        if request.system != system || request.release != release {
            return Err(Error::Checkpoint(
                "work target is outside the origin release".into(),
            ));
        }
        if jobs::read_managed_request(tx, &request.run_id)?.is_some() {
            return Err(Error::Checkpoint(
                "background work capacity or run identity conflict".into(),
            ));
        }
        let count: u64 = tx
            .query_row(
                "SELECT COUNT(*) FROM agent_runtime_children
                 WHERE mode = 'background' AND session_id = ?1",
                [&self.session_id],
                |row| row.get(0),
            )
            .map_err(db_error)?;
        if count >= WORK_OWNER_CAPACITY {
            let needed = i64::try_from(count.saturating_sub(WORK_OWNER_CAPACITY).saturating_add(1))
                .unwrap_or(i64::MAX);
            let limit = needed.max(WORK_OWNER_PRUNE_BATCH);
            let now_i64 = i64::try_from(now).map_err(db_error)?;
            let pruned = tx
                .execute(
                    PRUNE_TERMINAL_WORK_OWNERS_SQL,
                    params![&self.session_id, &self.origin, now_i64, limit],
                )
                .map_err(db_error)?;
            if count.saturating_sub(pruned as u64) >= WORK_OWNER_CAPACITY {
                return Err(Error::Checkpoint(
                    "background work capacity or run identity conflict".into(),
                ));
            }
        }
        let active: u64 = tx
            .query_row(
                "SELECT COUNT(*) FROM agent_runtime_children w
                 JOIN agent_runtime_jobs j ON j.run_id = w.run_id
                 WHERE w.mode = 'background'
                   AND w.session_id = ?1
                   AND j.status NOT IN ('closed', 'cancelled', 'abandoned')",
                [&self.session_id],
                |row| row.get(0),
            )
            .map_err(db_error)?;
        if active >= 4 {
            return Err(Error::Composition(
                "session already owns four unsettled background runs".into(),
            ));
        }
        tx.execute(
            "INSERT INTO agent_runtime_children(
                 key, root_id, mode, work_id, run_id, session_id, origin_run_id, command_id, request_digest, kind, payload
             ) VALUES(?1, ?2, 'background', ?3, ?2, ?4, ?5, ?6, ?7, ?8, '{}')",
            params![
                background_key(&self.work_id),
                request.run_id,
                self.work_id,
                self.session_id,
                self.origin,
                self.command_id,
                hash,
                self.kind,
            ],
        )
        .map_err(db_error)?;
        Ok(())
    }
}

pub(super) fn session_of(
    tx: &rusqlite::Transaction<'_>,
    run: &str,
) -> Result<Option<String>, Error> {
    tx.query_row(
        "SELECT session_id FROM agent_runtime_session_turns WHERE run_id = ?1
         UNION ALL
         SELECT session_id FROM agent_runtime_children WHERE mode = 'background' AND run_id = ?1",
        [run],
        |row| row.get(0),
    )
    .optional()
    .map_err(db_error)
}

pub(super) fn logical_id(tx: &rusqlite::Transaction<'_>, run: &str) -> Result<String, Error> {
    let work: Option<String> = tx
        .query_row(
            "SELECT work_id FROM agent_runtime_children WHERE mode = 'background' AND run_id = ?1",
            [run],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_error)?;
    Ok(work.unwrap_or_else(|| run.to_owned()))
}

pub(super) fn resolve_run(tx: &rusqlite::Transaction<'_>, id: &str) -> Result<String, Error> {
    let run: Option<String> = tx
        .query_row(
            "SELECT run_id FROM agent_runtime_children WHERE mode = 'background' AND work_id = ?1",
            [id],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_error)?;
    Ok(run.unwrap_or_else(|| id.to_owned()))
}

impl SqliteStore {
    pub async fn work_session(&self, run: &str) -> Result<Option<String>, Error> {
        bounded_name(run)?;
        let run = run.to_owned();
        self.read_transaction(move |tx| session_of(tx, &run)).await
    }

    pub async fn work_root_run(&self, id: &str) -> Result<String, Error> {
        bounded_name(id)?;
        let id = id.to_owned();
        self.read_transaction(move |tx| resolve_run(tx, &id)).await
    }

    pub async fn locate_work(&self, id: &str) -> Result<Option<String>, Error> {
        if id.is_empty() || id.len() > 1024 {
            return Err(Error::Composition("invalid work identity".into()));
        }
        let id = id.to_owned();
        self.read_transaction(move |tx| {
            let root = resolve_run(tx, &id)?;
            let exists: bool = tx
                .query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM agent_runtime_jobs
                        WHERE run_id = ?1 AND managed_payload IS NOT NULL
                    )",
                    [&root],
                    |row| row.get(0),
                )
                .map_err(db_error)?;
            if exists {
                return Ok(Some(root));
            }
            let mut stmt = tx
                .prepare(
                    "SELECT root_id FROM agent_runtime_children
                     WHERE mode = 'attached' AND run_id = ?1
                     LIMIT 2",
                )
                .map_err(db_error)?;
            let matches = stmt
                .query_map([id], |row| row.get::<_, String>(0))
                .map_err(db_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_error)?;
            if matches.len() > 1 {
                return Err(Error::Composition(
                    "work identity is ambiguous; specify its root run".into(),
                ));
            }
            Ok(matches.into_iter().next())
        })
        .await
    }
}

impl<A: RuntimeAuthority> RunSupervisor<A> {
    pub async fn start_work(
        &self,
        session: &str,
        origin: &str,
        command_id: &str,
        mut request: jobs::ManagedRunRequest,
        system: &CompiledSystem,
        caller: Option<WorkCaller>,
    ) -> Result<WorkAdmission, Error> {
        for field in [session, origin, command_id] {
            bounded_name(field)?;
        }
        if caller
            .as_ref()
            .is_some_and(|caller| caller.run_id() != origin)
        {
            return Err(Error::Composition(
                "work authority does not match origin".into(),
            ));
        }
        let digest = content_digest(&("nofy.background/v1", session, command_id))?;
        let work_id = format!("work:{digest}");
        let run_id = format!("work-run:{digest}");
        request.run_id.clone_from(&run_id);
        request.thread_id.clone_from(&run_id);
        let kind = match &system.program(&request.program)?.snapshot.program {
            ProgramSnapshot::Agent { .. } => "agent",
            #[cfg(feature = "workflow")]
            ProgramSnapshot::Workflow { .. } => "workflow",
            _ => {
                return Err(Error::Composition(
                    "background work requires Agent or Workflow".into(),
                ));
            }
        };
        let ownership = WorkOwnership {
            work_id: work_id.clone(),
            origin: origin.into(),
            session_id: session.into(),
            command_id: command_id.into(),
            kind: kind.into(),
            caller: caller.map(WorkCaller::into_proof),
        };
        let receipt = self
            .submit_owned_work(request, system, Some(ownership))
            .await?;
        let parent_work_id = receipt
            .parent_work_id
            .ok_or_else(|| Error::Checkpoint("background work parent receipt missing".into()))?;
        let receipt = receipt.run;
        Ok(WorkAdmission {
            work_id,
            run_id,
            session_id: session.into(),
            parent_work_id,
            command_id: command_id.into(),
            release: receipt.request.release,
            program: receipt.request.program,
            kind: kind.into(),
            sequence: receipt.sequence,
        })
    }
}

pub(in crate::supervisor) fn persisted_work_parent(
    tx: &rusqlite::Transaction<'_>,
    run_id: &str,
) -> Result<String, Error> {
    let origin: String = tx.query_row(
        "SELECT origin_run_id FROM agent_runtime_children WHERE mode = 'background' AND run_id = ?1",
        [run_id], |row| row.get(0),
    ).map_err(db_error)?;
    logical_id(tx, &origin)
}
