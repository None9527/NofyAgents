//! Durable state ledger for the unified memory model.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nofy_sqlite_journal::JournalMode;
use rusqlite::{Connection, OptionalExtension, params};
use thiserror::Error;

use crate::atomic_file;
use crate::model::{
    Observation, ObservationId, ObservationStatus, ObservationView, OperationId, OperationPhase,
};
use crate::schema::{
    UNIFIED_META_SCHEMA_SQL, UNIFIED_SCOPE_SCHEMA_SQL, UNIFIED_STATE_SCHEMA_VERSION,
};

mod durable;
#[cfg(feature = "agent-runtime")]
mod experience;
#[cfg(feature = "agent-runtime")]
pub(crate) use experience::ExperienceIntent;

#[derive(Debug, Error)]
pub enum StateError {
    #[error("memory state I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("memory state database failed: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("observation {0} is immutable and its content hash changed")]
    ImmutableObservation(String),
    #[error("capture lease is stale or already finished")]
    StaleCaptureLease,
    #[error("operation lease is stale or no longer owned by this worker")]
    StaleOperationLease,
    #[error("invalid persisted observation status: {0}")]
    InvalidObservationStatus(String),
    #[error("invalid persisted operation phase: {0}")]
    InvalidOperationPhase(String),
    #[error("injected state failure at {0:?}")]
    Injected(StateKillPoint),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateKillPoint {
    DatabaseBeforeCommit,
    DatabaseAfterCommit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureJobClaim {
    pub job_id: String,
    pub worker_id: String,
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationClaim {
    pub operation_id: OperationId,
    pub worker_id: String,
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseSettings {
    pub journal_mode: String,
    pub foreign_keys: bool,
    pub busy_timeout_ms: u64,
    pub schema_version: u32,
}

/// Owns the global capture queue and one scope's canonical state connection.
pub struct UnifiedState {
    meta: Connection,
    scope: Connection,
}

pub(crate) fn increment_snapshot_generation(meta: &Connection) -> rusqlite::Result<u64> {
    meta.query_row(
        "INSERT INTO metadata(key, value) VALUES ('snapshot_generation', '1')
         ON CONFLICT(key) DO UPDATE SET value = CAST(CAST(metadata.value AS INTEGER) + 1 AS TEXT)
         RETURNING CAST(value AS INTEGER)",
        [],
        |row| row.get(0),
    )
}

impl UnifiedState {
    pub fn open(meta_database: PathBuf, scope_database: PathBuf) -> Result<Self, StateError> {
        let meta = open_database(&meta_database, UNIFIED_META_SCHEMA_SQL)?;
        let scope = open_database(&scope_database, UNIFIED_SCOPE_SCHEMA_SQL)?;
        let state = Self { meta, scope };
        state.recover_interrupted_operations()?;
        Ok(state)
    }

    pub fn meta_settings(&self) -> Result<DatabaseSettings, StateError> {
        database_settings(&self.meta)
    }

    pub fn scope_settings(&self) -> Result<DatabaseSettings, StateError> {
        database_settings(&self.scope)
    }

    pub fn enqueue_capture_job(
        &self,
        job_id: &str,
        payload: &str,
        now: i64,
    ) -> Result<(), StateError> {
        let timeout = Duration::from_millis(self.meta.pragma_query_value(
            None,
            "busy_timeout",
            |row| row.get(0),
        )?);
        // SQLite may start a new busy wait at another lock in the same statement.
        // Share one deadline across all attempts of this atomic insert.
        self.meta.busy_timeout(Duration::ZERO)?;
        let start = Instant::now();
        let inserted = loop {
            let result = self.meta.execute(
                "INSERT OR IGNORE INTO capture_jobs
                 (id, payload, state, generation, created_at, updated_at)
                 VALUES (?1, ?2, 'queued', 0, ?3, ?3)",
                params![job_id, payload, now],
            );
            let remaining = timeout.saturating_sub(start.elapsed());
            let busy = result.as_ref().is_err_and(|error| {
                error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
            });
            if !busy || remaining.is_zero() {
                break result;
            }
            std::thread::sleep(remaining.min(Duration::from_millis(20)));
        };
        let restored = self.meta.busy_timeout(timeout);
        inserted?;
        restored?;
        Ok(())
    }

    /// Claim one queued, retryable, or expired job. The incremented generation fences
    /// every older worker, even when it continues running after lease expiry.
    pub fn claim_capture_job(
        &self,
        worker_id: &str,
        now: i64,
        lease_secs: i64,
    ) -> Result<Option<CaptureJobClaim>, StateError> {
        let lease_until = now.saturating_add(lease_secs.max(1));
        let claim = self
            .meta
            .query_row(
                "UPDATE capture_jobs
                 SET state = 'leased', worker_id = ?1,
                     generation = generation + 1, lease_until = ?2, updated_at = ?3
                 WHERE id = (
                     SELECT id FROM capture_jobs
                     WHERE state IN ('queued', 'retryable')
                        OR (state = 'leased' AND lease_until <= ?3)
                     ORDER BY created_at, id LIMIT 1
                 )
                 RETURNING id, generation",
                params![worker_id, lease_until, now],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?)),
            )
            .optional()?;
        Ok(claim.map(|(job_id, generation)| CaptureJobClaim {
            job_id,
            worker_id: worker_id.to_owned(),
            generation,
        }))
    }

    /// Claim only the named task. Inline handlers must never consume another
    /// turn or project's pending capture while completing their own receipt.
    pub fn claim_capture_job_by_id(
        &self,
        job_id: &str,
        worker_id: &str,
        now: i64,
        lease_secs: i64,
    ) -> Result<Option<CaptureJobClaim>, StateError> {
        let claim = self
            .meta
            .query_row(
                "UPDATE capture_jobs SET state='leased',worker_id=?2,
                 generation=generation+1,lease_until=?4,updated_at=?3
             WHERE id=?1 AND (state IN ('queued','retryable')
                 OR (state='leased' AND lease_until<=?3))
             RETURNING generation",
                params![
                    job_id,
                    worker_id,
                    now,
                    now.saturating_add(lease_secs.max(1))
                ],
                |row| row.get(0),
            )
            .optional()?;
        Ok(claim.map(|generation| CaptureJobClaim {
            job_id: job_id.to_owned(),
            worker_id: worker_id.to_owned(),
            generation,
        }))
    }

    /// Original admission time remains stable across process recovery.
    pub fn capture_created_at(&self, job_id: &str) -> Result<Option<i64>, StateError> {
        Ok(self
            .meta
            .query_row(
                "SELECT created_at FROM capture_jobs WHERE id=?1",
                [job_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn complete_capture_job(
        &self,
        claim: &CaptureJobClaim,
        outcome: &str,
        now: i64,
    ) -> Result<(), StateError> {
        self.finish_capture_claim(claim, "succeeded", outcome, now)
    }

    pub fn capture_outcome(&self, job_id: &str) -> Result<Option<String>, StateError> {
        Ok(self
            .meta
            .query_row(
                "SELECT outcome FROM capture_outcomes
                 WHERE job_id = ?1 ORDER BY generation DESC LIMIT 1",
                [job_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn capture_payload(&self, job_id: &str) -> Result<Option<String>, StateError> {
        Ok(self
            .meta
            .query_row(
                "SELECT payload FROM capture_jobs WHERE id = ?1",
                [job_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn capture_job_state(&self, job_id: &str) -> Result<Option<String>, StateError> {
        Ok(self
            .meta
            .query_row(
                "SELECT state FROM capture_jobs WHERE id = ?1",
                [job_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn succeed_capture_job(
        &self,
        claim: &CaptureJobClaim,
        outcome: &str,
        now: i64,
    ) -> Result<(), StateError> {
        self.finish_capture_claim(claim, "succeeded", outcome, now)
    }

    pub fn retry_capture_job(
        &self,
        claim: &CaptureJobClaim,
        outcome: &str,
        terminal: bool,
        now: i64,
    ) -> Result<(), StateError> {
        self.finish_capture_claim(
            claim,
            if terminal { "terminal" } else { "retryable" },
            outcome,
            now,
        )
    }

    fn finish_capture_claim(
        &self,
        claim: &CaptureJobClaim,
        state: &str,
        outcome: &str,
        now: i64,
    ) -> Result<(), StateError> {
        let transaction = self.meta.unchecked_transaction()?;
        let changed = transaction.execute(
            "UPDATE capture_jobs
             SET state = ?4, lease_until = NULL, updated_at = ?5
             WHERE id = ?1 AND state = 'leased' AND worker_id = ?2 AND generation = ?3",
            params![claim.job_id, claim.worker_id, claim.generation, state, now],
        )?;
        if changed != 1 {
            return Err(StateError::StaleCaptureLease);
        }
        transaction.execute(
            "INSERT INTO capture_outcomes(job_id, generation, outcome, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![claim.job_id, claim.generation, outcome, now],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// Startup reconciliation makes every expired lease claimable again.
    pub fn reconcile_capture_jobs(&self, now: i64) -> Result<usize, StateError> {
        Ok(self.meta.execute(
            "UPDATE capture_jobs
             SET state = 'retryable', worker_id = NULL, lease_until = NULL, updated_at = ?1
             WHERE state = 'leased' AND lease_until <= ?1",
            [now],
        )?)
    }

    pub fn quarantine_capture(
        &self,
        record_id: Option<&str>,
        reason: &str,
        payload: &str,
        now: i64,
    ) -> Result<(), StateError> {
        self.scope.execute(
            "INSERT INTO quarantine(record_kind, record_id, reason, payload, created_at)
             VALUES ('capture', ?1, ?2, ?3, ?4)",
            params![record_id, reason, payload, now],
        )?;
        Ok(())
    }

    pub fn register_operation(
        &self,
        operation_id: OperationId,
        kind: &str,
        now: i64,
    ) -> Result<(), StateError> {
        self.scope.execute(
            "INSERT OR IGNORE INTO operations
             (id, kind, phase, created_at, updated_at)
             VALUES (?1, ?2, 'planned', ?3, ?3)",
            params![operation_id.as_uuid().to_string(), kind, now],
        )?;
        Ok(())
    }

    pub fn register_forget_operation(
        &self,
        operation_id: OperationId,
        target_id: &str,
        expected_hash: &str,
        now: i64,
    ) -> Result<(), StateError> {
        self.scope.execute(
            "INSERT OR IGNORE INTO operations
             (id, kind, phase, target_path, expected_hash, created_at, updated_at)
             VALUES (?1, 'forget', 'planned', ?2, ?3, ?4, ?4)",
            params![
                operation_id.as_uuid().to_string(),
                target_id,
                expected_hash,
                now
            ],
        )?;
        Ok(())
    }

    pub fn claim_operation(
        &self,
        operation_id: OperationId,
        worker_id: &str,
        now: i64,
        lease_secs: i64,
    ) -> Result<Option<OperationClaim>, StateError> {
        let lease_until = now.saturating_add(lease_secs.max(1));
        let generation = self
            .scope
            .query_row(
                "INSERT INTO operation_claims(operation_id, worker_id, generation, lease_until)
                 VALUES (?1, ?2, 1, ?3)
                 ON CONFLICT(operation_id) DO UPDATE SET
                     worker_id = excluded.worker_id,
                     generation = operation_claims.generation + 1,
                     lease_until = excluded.lease_until
                 WHERE operation_claims.lease_until <= ?4
                 RETURNING generation",
                params![
                    operation_id.as_uuid().to_string(),
                    worker_id,
                    lease_until,
                    now
                ],
                |row| row.get::<_, u64>(0),
            )
            .optional()?;
        Ok(generation.map(|generation| OperationClaim {
            operation_id,
            worker_id: worker_id.to_owned(),
            generation,
        }))
    }

    pub fn advance_operation(
        &self,
        claim: &OperationClaim,
        phase: OperationPhase,
        now: i64,
    ) -> Result<(), StateError> {
        let changed = self.scope.execute(
            "UPDATE operations SET phase = ?2, updated_at = ?3
             WHERE id = ?1 AND EXISTS (
                 SELECT 1 FROM operation_claims
                 WHERE operation_id = ?1 AND worker_id = ?4
                   AND generation = ?5 AND lease_until > ?3
             )",
            params![
                claim.operation_id.as_uuid().to_string(),
                operation_phase_name(phase),
                now,
                claim.worker_id,
                claim.generation
            ],
        )?;
        if changed != 1 {
            return Err(StateError::StaleOperationLease);
        }
        Ok(())
    }

    pub fn renew_operation_lease(
        &self,
        claim: &OperationClaim,
        now: i64,
        lease_secs: i64,
    ) -> Result<(), StateError> {
        let lease_until = now.saturating_add(lease_secs.max(1));
        let changed = self.scope.execute(
            "UPDATE operation_claims
             SET lease_until = ?4
             WHERE operation_id = ?1 AND worker_id = ?2 AND generation = ?3",
            params![
                claim.operation_id.as_uuid().to_string(),
                claim.worker_id,
                claim.generation,
                lease_until
            ],
        )?;
        if changed != 1 {
            return Err(StateError::StaleOperationLease);
        }
        Ok(())
    }

    pub fn remove_file_record(&self, path: &Path) -> Result<(), StateError> {
        let path = path.to_string_lossy();
        self.scope
            .execute("DELETE FROM files WHERE path = ?1", [path.as_ref()])?;
        Ok(())
    }

    /// Register an immutable observation file without storing a second copy of
    /// its statement or `supersedes` relation in SQLite.
    pub fn record_observation_file(
        &self,
        observation: &Observation,
        relative_path: &str,
    ) -> Result<(), StateError> {
        observation.validate().map_err(|error| {
            StateError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, error))
        })?;
        let id = observation.id.as_uuid().to_string();
        let now = observation.created_at.timestamp();
        let transaction = self.scope.unchecked_transaction()?;
        transaction.execute(
            "INSERT OR IGNORE INTO files
             (id, path, kind, content_hash, immutable, created_at, updated_at)
             VALUES (?1, ?2, 'observation', ?3, 1, ?4, ?4)",
            params![id, relative_path, observation.content_hash.as_str(), now],
        )?;
        let stored_hash: String = transaction.query_row(
            "SELECT content_hash FROM files WHERE id = ?1",
            [&id],
            |row| row.get(0),
        )?;
        if stored_hash != observation.content_hash.as_str() {
            return Err(StateError::ImmutableObservation(id));
        }
        transaction.execute(
            "INSERT OR IGNORE INTO observation_states
             (observation_id, file_id, status, resolved_by, updated_at)
             VALUES (?1, ?1, 'active', NULL, ?2)",
            params![id, now],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn set_observation_status(
        &self,
        observation_id: ObservationId,
        status: ObservationStatus,
        resolved_by: Option<ObservationId>,
    ) -> Result<(), StateError> {
        self.scope.execute(
            "UPDATE observation_states
             SET status = ?2, resolved_by = ?3, updated_at = unixepoch()
             WHERE observation_id = ?1",
            params![
                observation_id.as_uuid().to_string(),
                observation_status_name(status),
                resolved_by.map(|id| id.as_uuid().to_string())
            ],
        )?;
        Ok(())
    }

    /// Commit an opaque tombstone before any recoverable copy is destroyed.
    pub fn record_forget_tombstone(
        &self,
        target_id: &str,
        salted_previous_hash: &str,
        reason: &str,
        now: i64,
        retention_deadline: i64,
    ) -> Result<(), StateError> {
        let tombstone_id = blake3::hash(format!("forget:{target_id}").as_bytes())
            .to_hex()
            .to_string();
        let transaction = self.scope.unchecked_transaction()?;
        transaction.execute(
            "INSERT OR IGNORE INTO tombstones
             (id, target_kind, target_id, previous_hash, reason, created_at, retention_deadline)
             VALUES (?1, 'memory', ?2, ?3, ?4, ?5, ?6)",
            params![
                tombstone_id,
                target_id,
                salted_previous_hash,
                reason,
                now,
                retention_deadline,
            ],
        )?;
        transaction.execute(
            "UPDATE task_experience_receipts_v1 SET phase='revoked',receipt=NULL WHERE observation_id=?1",
            [target_id],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn finalize_forgotten_observation(
        &self,
        observation_id: ObservationId,
    ) -> Result<(), StateError> {
        let observation_id = observation_id.as_uuid().to_string();
        let transaction = self.scope.unchecked_transaction()?;
        transaction.execute(
            "DELETE FROM observation_states WHERE observation_id = ?1",
            [&observation_id],
        )?;
        transaction.execute("DELETE FROM files WHERE id = ?1", [&observation_id])?;
        transaction.execute(
            "UPDATE task_experience_receipts_v1 SET phase='revoked',receipt=NULL WHERE observation_id=?1",
            [&observation_id],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn observations_superseded_by(
        &self,
        resolver_id: ObservationId,
    ) -> Result<Vec<ObservationId>, StateError> {
        let mut statement = self
            .scope
            .prepare("SELECT observation_id FROM observation_states WHERE resolved_by = ?1")?;
        let rows = statement
            .query_map([resolver_id.as_uuid().to_string()], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut ids = Vec::with_capacity(rows.len());
        for raw in rows {
            if let Ok(uuid) = uuid::Uuid::parse_str(&raw)
                && let Ok(id) = ObservationId::try_from(uuid)
            {
                ids.push(id);
            }
        }
        Ok(ids)
    }

    pub fn complete_forget_operations(&self, target_id: &str, now: i64) -> Result<(), StateError> {
        self.scope.execute(
            "UPDATE operations SET phase = 'completed', updated_at = ?2
             WHERE kind = 'forget' AND target_path = ?1 AND phase NOT IN ('completed', 'failed')",
            params![target_id, now],
        )?;
        Ok(())
    }

    pub fn incomplete_operation_targets(&self) -> Result<HashSet<String>, StateError> {
        let mut statement = self.scope.prepare(
            "SELECT target_path FROM operations
             WHERE phase NOT IN ('completed', 'failed') AND target_path IS NOT NULL",
        )?;
        Ok(statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<HashSet<_>, _>>()?)
    }

    pub fn delete_expired_tombstones(
        &self,
        now: i64,
        protected_targets: &HashSet<String>,
    ) -> Result<usize, StateError> {
        let mut statement = self
            .scope
            .prepare("SELECT id, target_id FROM tombstones WHERE retention_deadline <= ?1")?;
        let candidates = statement
            .query_map([now], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        drop(statement);
        let transaction = self.scope.unchecked_transaction()?;
        let mut deleted = 0;
        for (id, target_id) in candidates {
            if !protected_targets.contains(&target_id) {
                deleted += transaction.execute("DELETE FROM tombstones WHERE id = ?1", [id])?;
            }
        }
        transaction.commit()?;
        Ok(deleted)
    }

    pub fn snapshot_generation(&self) -> Result<u64, StateError> {
        let value = self
            .meta
            .query_row(
                "SELECT value FROM metadata WHERE key = 'snapshot_generation'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(value.and_then(|value| value.parse().ok()).unwrap_or(0))
    }

    pub fn bump_snapshot_generation(&self) -> Result<u64, StateError> {
        Ok(increment_snapshot_generation(&self.meta)?)
    }

    pub fn observation_view(
        &self,
        observation: Observation,
    ) -> Result<ObservationView, StateError> {
        let (status, resolved_by): (String, Option<String>) = self.scope.query_row(
            "SELECT status, resolved_by FROM observation_states WHERE observation_id = ?1",
            [observation.id.as_uuid().to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let resolved_by = resolved_by
            .map(|id| uuid::Uuid::parse_str(&id))
            .transpose()
            .map_err(|error| {
                StateError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, error))
            })?
            .map(ObservationId::try_from)
            .transpose()
            .map_err(|error| {
                StateError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, error))
            })?;
        Ok(ObservationView {
            observation,
            status: parse_observation_status(&status)?,
            resolved_by,
        })
    }

    pub fn replace_canonical_file(
        &self,
        operation_id: OperationId,
        path: &Path,
        contents: &[u8],
        kill_point: Option<StateKillPoint>,
    ) -> Result<(), StateError> {
        let id = operation_id.as_uuid().to_string();
        let target = path.to_string_lossy().into_owned();
        let hash = blake3::hash(contents).to_hex().to_string();
        let now = chrono::Utc::now().timestamp();
        self.scope.execute(
            "INSERT OR IGNORE INTO operations
             (id, kind, phase, target_path, expected_hash, created_at, updated_at)
             VALUES (?1, 'canonical_replace', 'planned', ?2, ?3, ?4, ?4)",
            params![id, target, hash, now],
        )?;

        atomic_file::replace(path, contents)?;
        #[cfg(test)]
        atomic_file::undo_test_exit("replace_written");
        inject(kill_point, StateKillPoint::DatabaseBeforeCommit)?;

        let transaction = self.scope.unchecked_transaction()?;
        transaction.execute(
            "INSERT INTO files
             (id, path, kind, content_hash, immutable, created_at, updated_at)
             VALUES (?1, ?2, 'topic', ?3, 0, ?4, ?4)
             ON CONFLICT(path) DO UPDATE SET
                 content_hash = excluded.content_hash,
                 updated_at = excluded.updated_at",
            params![id, target, hash, now],
        )?;
        transaction.execute(
            "UPDATE operations SET phase = 'canonical_committed', updated_at = ?2 WHERE id = ?1",
            params![id, now],
        )?;
        transaction.commit()?;
        inject(kill_point, StateKillPoint::DatabaseAfterCommit)?;
        Ok(())
    }

    pub fn operation_phase(
        &self,
        operation_id: OperationId,
    ) -> Result<Option<OperationPhase>, StateError> {
        self.scope
            .query_row(
                "SELECT phase FROM operations WHERE id = ?1",
                [operation_id.as_uuid().to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .map(|phase| parse_operation_phase(&phase))
            .transpose()
    }

    #[cfg(feature = "agent-runtime")]
    pub(crate) fn proves_topic_creation(
        &self,
        id: OperationId,
        target: &str,
        topic_path: &str,
        expected_hash: &str,
    ) -> Result<bool, StateError> {
        Ok(self.scope.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM operations o JOIN topic_changes c ON c.operation_id = o.id
                 WHERE o.id = ?1 AND o.kind = 'canonical_replace' AND o.phase = 'completed'
                   AND o.target_path = ?2 AND o.expected_hash = ?4
                   AND c.topic_id = ?3 AND c.previous_hash IS NULL AND c.next_hash = ?4
             )",
            params![id.as_uuid().to_string(), target, topic_path, expected_hash],
            |row| row.get(0),
        )?)
    }

    pub fn complete_topic_change(
        &self,
        operation_id: OperationId,
        topic_path: &str,
        previous_hash: Option<&str>,
        next_hash: Option<&str>,
        now: i64,
    ) -> Result<(), StateError> {
        let transaction = self.scope.unchecked_transaction()?;
        transaction.execute(
            "INSERT INTO topic_changes
             (operation_id, topic_id, previous_hash, next_hash, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                operation_id.as_uuid().to_string(),
                topic_path,
                previous_hash,
                next_hash,
                now
            ],
        )?;
        transaction.execute(
            "UPDATE operations SET phase = 'completed', updated_at = ?2 WHERE id = ?1",
            params![operation_id.as_uuid().to_string(), now],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn complete_topic_rename(
        &self,
        operation_id: OperationId,
        previous_path: &Path,
        next_path: &Path,
        content_hash: &str,
        now: i64,
    ) -> Result<(), StateError> {
        let previous = previous_path.to_string_lossy();
        let next = next_path.to_string_lossy();
        let transaction = self.scope.unchecked_transaction()?;
        let changed = transaction.execute(
            "UPDATE files SET path = ?2, updated_at = ?3 WHERE path = ?1",
            params![previous.as_ref(), next.as_ref(), now],
        )?;
        if changed == 0 {
            transaction.execute(
                "INSERT INTO files
                 (id, path, kind, content_hash, immutable, created_at, updated_at)
                 VALUES (?1, ?2, 'topic', ?3, 0, ?4, ?4)",
                params![
                    operation_id.as_uuid().to_string(),
                    next.as_ref(),
                    content_hash,
                    now
                ],
            )?;
        }
        transaction.execute(
            "INSERT INTO topic_changes
             (operation_id, topic_id, previous_hash, next_hash, created_at)
             VALUES (?1, ?2, ?3, ?3, ?4)",
            params![
                operation_id.as_uuid().to_string(),
                next.as_ref(),
                content_hash,
                now
            ],
        )?;
        transaction.execute(
            "UPDATE operations SET phase = 'completed', updated_at = ?2 WHERE id = ?1",
            params![operation_id.as_uuid().to_string(), now],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn complete_topic_delete(
        &self,
        operation_id: OperationId,
        path: &Path,
        previous_hash: &str,
        now: i64,
    ) -> Result<(), StateError> {
        let path = path.to_string_lossy();
        let transaction = self.scope.unchecked_transaction()?;
        transaction.execute("DELETE FROM files WHERE path = ?1", [path.as_ref()])?;
        transaction.execute(
            "INSERT INTO topic_changes
             (operation_id, topic_id, previous_hash, next_hash, created_at)
             VALUES (?1, ?2, ?3, NULL, ?4)",
            params![
                operation_id.as_uuid().to_string(),
                path.as_ref(),
                previous_hash,
                now
            ],
        )?;
        transaction.execute(
            "UPDATE operations SET phase = 'completed', updated_at = ?2 WHERE id = ?1",
            params![operation_id.as_uuid().to_string(), now],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn mark_operation_failed(
        &self,
        operation_id: OperationId,
        error: &str,
        now: i64,
    ) -> Result<(), StateError> {
        self.scope.execute(
            "UPDATE operations SET phase = 'failed', error = ?2, updated_at = ?3 WHERE id = ?1",
            params![operation_id.as_uuid().to_string(), error, now],
        )?;
        Ok(())
    }

    pub fn record_operation_phase(
        &self,
        operation_id: OperationId,
        phase: OperationPhase,
        now: i64,
    ) -> Result<(), StateError> {
        self.scope.execute(
            "UPDATE operations SET phase = ?2, updated_at = ?3 WHERE id = ?1",
            params![
                operation_id.as_uuid().to_string(),
                operation_phase_name(phase),
                now
            ],
        )?;
        Ok(())
    }

    fn recover_interrupted_operations(&self) -> Result<(), StateError> {
        let candidates = {
            let mut statement = self.scope.prepare(
                "SELECT id, target_path, expected_hash FROM operations
                 WHERE phase = 'planned' AND kind = 'canonical_replace'",
            )?;
            statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?
        };

        for (id, target_path, expected_hash) in candidates {
            let Ok(contents) = std::fs::read(&target_path) else {
                continue;
            };
            let actual_hash = blake3::hash(&contents).to_hex().to_string();
            if actual_hash != expected_hash {
                continue;
            }
            let now = chrono::Utc::now().timestamp();
            let transaction = self.scope.unchecked_transaction()?;
            transaction.execute(
                "INSERT INTO files
                 (id, path, kind, content_hash, immutable, created_at, updated_at)
                 VALUES (?1, ?2, 'topic', ?3, 0, ?4, ?4)
                 ON CONFLICT(path) DO UPDATE SET
                     content_hash = excluded.content_hash,
                     updated_at = excluded.updated_at",
                params![id, target_path, expected_hash, now],
            )?;
            transaction.execute(
                "UPDATE operations SET phase = 'canonical_committed', updated_at = ?2
                 WHERE id = ?1 AND phase = 'planned'",
                params![id, now],
            )?;
            transaction.commit()?;
        }
        Ok(())
    }
}

fn open_database(path: &Path, schema: &str) -> Result<Connection, StateError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let connection = JournalMode::for_db_path(path).open_exact(path)?;
    connection.pragma_update(None, "foreign_keys", true)?;
    connection.execute_batch(schema)?;
    connection.pragma_update(None, "user_version", UNIFIED_STATE_SCHEMA_VERSION)?;
    connection.execute(
        "INSERT OR REPLACE INTO metadata(key, value) VALUES ('schema_version', ?1)",
        [UNIFIED_STATE_SCHEMA_VERSION.to_string()],
    )?;
    Ok(connection)
}

fn database_settings(connection: &Connection) -> Result<DatabaseSettings, StateError> {
    Ok(DatabaseSettings {
        journal_mode: connection.query_row("PRAGMA journal_mode", [], |row| row.get(0))?,
        foreign_keys: connection
            .query_row("PRAGMA foreign_keys", [], |row| row.get::<_, i64>(0))?
            != 0,
        busy_timeout_ms: connection
            .query_row("PRAGMA busy_timeout", [], |row| row.get::<_, u64>(0))?,
        schema_version: connection.query_row("PRAGMA user_version", [], |row| row.get(0))?,
    })
}

fn inject(configured: Option<StateKillPoint>, current: StateKillPoint) -> Result<(), StateError> {
    if configured == Some(current) {
        return Err(StateError::Injected(current));
    }
    Ok(())
}

fn observation_status_name(status: ObservationStatus) -> &'static str {
    match status {
        ObservationStatus::Active => "active",
        ObservationStatus::Superseded => "superseded",
        ObservationStatus::Disputed => "disputed",
    }
}

fn parse_observation_status(value: &str) -> Result<ObservationStatus, StateError> {
    match value {
        "active" => Ok(ObservationStatus::Active),
        "superseded" => Ok(ObservationStatus::Superseded),
        "disputed" => Ok(ObservationStatus::Disputed),
        other => Err(StateError::InvalidObservationStatus(other.to_owned())),
    }
}

fn parse_operation_phase(value: &str) -> Result<OperationPhase, StateError> {
    match value {
        "planned" => Ok(OperationPhase::Planned),
        "evidence_claimed" => Ok(OperationPhase::EvidenceClaimed),
        "canonical_committed" => Ok(OperationPhase::CanonicalCommitted),
        "derivatives_rebuilt" => Ok(OperationPhase::DerivativesRebuilt),
        "evidence_archived" => Ok(OperationPhase::EvidenceArchived),
        "completed" => Ok(OperationPhase::Completed),
        "failed" => Ok(OperationPhase::Failed),
        other => Err(StateError::InvalidOperationPhase(other.to_owned())),
    }
}

fn operation_phase_name(phase: OperationPhase) -> &'static str {
    match phase {
        OperationPhase::Planned => "planned",
        OperationPhase::EvidenceClaimed => "evidence_claimed",
        OperationPhase::CanonicalCommitted => "canonical_committed",
        OperationPhase::DerivativesRebuilt => "derivatives_rebuilt",
        OperationPhase::EvidenceArchived => "evidence_archived",
        OperationPhase::Completed => "completed",
        OperationPhase::Failed => "failed",
    }
}
