//! Explicit SQLite persistence. Default runtime users do not load SQLite or
//! discover a database. Checkpoints and lease fences commit in one transaction.
use crate::{Checkpoint, Checkpointer, Error};
pub(crate) mod history_catalog;
pub mod placement;
pub mod retention;
pub mod transport;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

pub use crate::lease::{Clock, SystemClock};
pub(crate) fn db_error(error: impl std::fmt::Display + 'static) -> Error {
    // The legacy helper also accepts domain diagnostics and serde errors.
    // Only actual SQLite driver errors are classified here.
    if let Some(driver) = (&error as &dyn std::any::Any).downcast_ref::<rusqlite::Error>() {
        return classify_db_error(driver, crate::StoragePhase::Operation);
    }
    Error::Checkpoint(format!("sqlite: {error}"))
}

fn commit_error(error: rusqlite::Error) -> Error {
    classify_db_error(&error, crate::StoragePhase::Commit)
}

fn classify_db_error(error: &rusqlite::Error, phase: crate::StoragePhase) -> Error {
    use crate::StorageFailureKind::{Busy, CommitUnknown, Fault, Unavailable};
    use rusqlite::ErrorCode::*;
    let (kind, diagnostic) = match error {
        rusqlite::Error::SqliteFailure(native, _) => {
            let kind = match native.code {
                DatabaseBusy | DatabaseLocked => Busy,
                SystemIoFailure if phase == crate::StoragePhase::Commit => CommitUnknown,
                SystemIoFailure | CannotOpen | FileLockingProtocolFailed => Unavailable,
                _ => Fault,
            };
            // Driver-provided error text may contain caller-controlled input.
            (
                kind,
                format!("SQLite code {} ({:?})", native.extended_code, native.code),
            )
        }
        _ => (Fault, "SQLite value or database operation failed".into()),
    };
    let mut fault = crate::StorageFailure::new(kind, phase, "sqlite", diagnostic);
    if let rusqlite::Error::SqliteFailure(native, _) = error {
        fault = fault.with_native_code(native.extended_code.to_string());
    }
    fault.into()
}

/// Decode the logical checkpoint inside the same storage transaction as a
/// supervisor/query/recovery read. The raw source may be stored separately.
pub(crate) fn decode_checkpoint_payload(
    tx: &Transaction<'_>,
    key: &str,
    payload: &str,
) -> Result<Checkpoint, Error> {
    use crate::context_policy::{history_segments, storage};
    let root = history_segments::Root::parse(payload)?;
    if let Some(head) = root.history_head.clone() {
        let prefix = load_history_prefix(tx, key, &root.checkpoint.composition, head)?;
        return root.restore(prefix);
    }
    if let Some(head) = root.history_catalog_head.as_ref() {
        history_catalog::require_marked(tx)?;
        let read = history_catalog::verify_root(
            tx,
            key,
            root.checkpoint.revision,
            &root.checkpoint.composition,
            head,
        )?;
        let (messages, _) = read.range(0, head.visible_end())?;
        return root.restore_catalog(messages);
    }
    let mut checkpoint = root.checkpoint;
    let mut proofs = Vec::new();
    for (source, archive_key) in storage::sources(key, &checkpoint)? {
        let record: Option<(u64, String)> = tx
            .query_row(
                "SELECT revision,payload FROM agent_runtime_checkpoints WHERE key=?1",
                [&archive_key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(db_error)?;
        let (revision, payload) =
            record.ok_or_else(|| Error::Checkpoint("context source archive missing".into()))?;
        let archive: Checkpoint = serde_json::from_str(&payload).map_err(db_error)?;
        if revision != archive.revision {
            return Err(Error::Checkpoint(
                "context source archive revision changed".into(),
            ));
        }
        proofs.push(storage::restore_source(
            key,
            &mut checkpoint,
            &source,
            archive,
        )?);
    }
    storage::finish_restore(checkpoint, proofs)
}

fn load_history_prefix(
    tx: &Transaction<'_>,
    key: &str,
    composition: &str,
    head: crate::context_policy::history_segments::Head,
) -> Result<crate::context_policy::history_segments::VerifiedPrefix, Error> {
    use crate::context_policy::history_segments::Chain;
    let mut chain = Chain::new(head);
    while let Some(next) = chain.next() {
        let segment_key = next.key(key, composition);
        let row: Option<(u64, String)> = tx
            .query_row(
                "SELECT revision,payload FROM agent_runtime_checkpoints WHERE key=?1",
                [&segment_key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(db_error)?;
        let (revision, payload) =
            row.ok_or_else(|| Error::Checkpoint("history segment missing".into()))?;
        chain.accept(key, composition, revision, &payload)?;
    }
    chain.finish()
}

/// Shared full logical checkpoint writer, including supervisor/hook writes.
/// Publication of the root envelope and relational reference is one CAS.
pub(crate) fn save_full_checkpoint(
    tx: &Transaction<'_>,
    key: &str,
    expected: Option<u64>,
    checkpoint: Checkpoint,
    epoch: Option<crate::state::CheckpointEpoch>,
) -> Result<Option<crate::context_policy::history_segments::NativeHistorySeal>, Error> {
    use crate::context_policy::history_segments::{self, Root};
    let storage_version = history_catalog::require_marked(tx)?;
    if key.starts_with("history-segment-v1:") {
        return Err(db_error("immutable history segment address is reserved"));
    }
    let prior: Option<(u64,String)> = tx.query_row(
        "SELECT revision,payload FROM agent_runtime_checkpoints WHERE key=?1 AND json_extract(payload,'$.version') IN (2,3)",
        [key], |r| Ok((r.get(0)?,r.get(1)?)),
    ).optional().map_err(db_error)?;
    let mut old_catalog = None;
    let previous = if let Some((rev, payload)) = prior {
        let root = Root::parse(&payload)?;
        if Some(rev) != expected || root.checkpoint.revision != rev {
            return Err(db_error("concurrent history root update"));
        }
        if let Some(head) = root.history_catalog_head {
            let read =
                history_catalog::verify_root(tx, key, rev, &root.checkpoint.composition, &head)?;
            let messages = read.range(0, head.visible_end())?.0;
            old_catalog = Some(rev);
            Some((Some(head), messages))
        } else if let Some(head) = root.history_head {
            history_catalog::require_no_root(tx, key)?;
            // Legacy physical bytes are verified exactly before migration,
            // even when the new turn adopts a different composition.
            let prefix = load_history_prefix(tx, key, &root.checkpoint.composition, head)?;
            Some((None, prefix.messages))
        } else {
            None
        }
    } else {
        history_catalog::require_no_root(tx, key)?;
        None
    };
    let plan = history_segments::plan_catalog(key, checkpoint, previous)?;
    save_catalog_plan(tx, key, expected, old_catalog, plan, epoch, storage_version)
}

fn save_catalog_plan(
    tx: &Transaction<'_>,
    key: &str,
    expected: Option<u64>,
    old_catalog: Option<u64>,
    mut plan: crate::context_policy::history_segments::CatalogPlan,
    epoch: Option<crate::state::CheckpointEpoch>,
    storage_version: u32,
) -> Result<Option<crate::context_policy::history_segments::NativeHistorySeal>, Error> {
    use crate::context_policy::storage;
    if storage_version == 6 {
        media_stage::guard_reclaimed_history(tx, &plan)?;
    }
    let next = expected
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| db_error("checkpoint revision exhausted"))?;
    if next != plan.root.checkpoint.revision {
        return Err(db_error("checkpoint revision must advance exactly once"));
    }
    let revision = i64::try_from(next).map_err(db_error)?;
    let expected_db = expected.map(i64::try_from).transpose().map_err(db_error)?;
    let (payload, head, receipt, composition) =
        if let Some(mut head) = plan.root.history_catalog_head.clone() {
            for chunk in std::mem::take(&mut plan.chunks) {
                let proofs = plan.chunk_proofs(head.visible_end(), chunk.len())?;
                head = history_catalog::append(tx, &head, &chunk, proofs)?;
            }
            plan.finish(head.clone())?;
            let payload = serde_json::to_string(&plan.root).map_err(db_error)?;
            let receipt = epoch.and_then(|epoch| plan.seal(key, epoch, &payload));
            (
                payload,
                Some(head),
                receipt,
                plan.root.checkpoint.composition,
            )
        } else {
            let (encoded, archives) = storage::pack(key, plan.root.checkpoint)?;
            for (archive_key, archive) in archives {
                insert_immutable_checkpoint(tx, &archive_key, &archive, None)?;
            }
            (
                serde_json::to_string(&encoded).map_err(db_error)?,
                None,
                None,
                encoded.composition,
            )
        };
    let changed = if let Some(expected) = expected_db {
        tx.execute("UPDATE agent_runtime_checkpoints SET revision=?1,payload=?2 WHERE key=?3 AND revision=?4",params![revision,payload,key,expected]).map_err(db_error)?
    } else {
        tx.execute("INSERT INTO agent_runtime_checkpoints(key,revision,payload) VALUES(?1,?2,?3) ON CONFLICT(key) DO NOTHING",params![key,revision,payload]).map_err(db_error)?
    };
    if changed != 1 {
        return Err(db_error("concurrent thread update"));
    }
    if let Some(head) = head {
        history_catalog::publish_root(tx, key, old_catalog, next, &composition, &head)?;
    } else if let Some(old) = old_catalog {
        history_catalog::remove_root(tx, key, old)?;
    }
    Ok(receipt)
}

fn insert_immutable_checkpoint(
    tx: &Transaction<'_>,
    key: &str,
    archive: &Checkpoint,
    exact_payload: Option<String>,
) -> Result<(), Error> {
    use crate::context_policy::storage;
    let saved: Option<(u64, String)> = tx
        .query_row(
            "SELECT revision,payload FROM agent_runtime_checkpoints WHERE key=?1",
            [key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(db_error)?;
    let exact = exact_payload.is_some();
    let expected_payload = match exact_payload {
        Some(payload) => payload,
        None => serde_json::to_string(archive).map_err(db_error)?,
    };
    if let Some((revision, payload)) = saved {
        if exact {
            if revision != archive.revision || payload != expected_payload {
                return Err(Error::Checkpoint(
                    "immutable history segment changed".into(),
                ));
            }
        } else {
            storage::verify_immutable_payload(revision, &payload, archive, &expected_payload)?;
        }
    } else {
        let payload = expected_payload;
        const INSERT_ARCHIVE: &str = "INSERT INTO agent_runtime_checkpoints(key,revision,payload) VALUES(?1,1,?2) ON CONFLICT(key) DO NOTHING";
        let changed = tx
            .execute(INSERT_ARCHIVE, params![key, payload])
            .map_err(db_error)?;
        if changed != 1 {
            return Err(Error::Checkpoint(
                "context source archive changed concurrently".into(),
            ));
        }
    }
    Ok(())
}

#[derive(Clone)]
pub struct SqliteStore {
    connection: Arc<Mutex<PlacedConnection>>,
    read_connection: Arc<Mutex<PlacedConnection>>,
    path: PathBuf,
    identity: String,
    placement: Option<Arc<dyn placement::SqlitePlacement>>,
    pub(crate) clock: Arc<dyn Clock>,
    retention_work: Arc<tokio::sync::Semaphore>,
    admission: Option<Arc<dyn crate::admission::CommitAdmission>>,
    require_admission_marker: bool,
    observer: Arc<observe::Observer>,
    #[cfg(test)]
    committed_writes: Arc<std::sync::atomic::AtomicU64>,
}
pub(crate) mod media_handoff;
pub(crate) mod media_read;
pub(crate) mod media_stage;
mod observe;
mod query_ports;
pub use crate::events::WorkspaceChanges;
struct PlacedConnection {
    db: Connection,
    path: PathBuf,
    read_only: bool,
    schema: i64,
}
pub(super) fn open_readonly_exact(path: &Path) -> Result<Connection, Error> {
    let db = nofy_sqlite_journal::JournalMode::for_db_path(path)
        .open_readonly_exact(path)
        .map_err(db_error)?;
    db.pragma_update(None, "foreign_keys", true)
        .map_err(db_error)?;
    history_catalog::require_foreign_keys(&db)?;
    Ok(db)
}

pub(super) fn connect(path: &Path, writable: bool, create: bool) -> Result<Connection, Error> {
    if !writable {
        return open_readonly_exact(path);
    }
    let mode = nofy_sqlite_journal::JournalMode::for_db_path(path);
    let db = if create {
        mode.open_exact(path).map_err(db_error)?
    } else {
        mode.open_exact_existing(path).map_err(db_error)?
    };
    db.pragma_update(None, "foreign_keys", true)
        .map_err(db_error)?;
    history_catalog::require_foreign_keys(&db)?;
    Ok(db)
}

pub use crate::lease::Lease;
use crate::lease::LeaseAuthority;

// Register on every runtime connection, including relocated read/write handles.
// The logical identity is stable across an authorized placement transfer.
fn bind_lease_authority(db: &Connection, authority: &str) -> Result<(), Error> {
    let authority = authority.to_owned();
    db.create_scalar_function(
        "nofy_lease_authority",
        0,
        rusqlite::functions::FunctionFlags::SQLITE_UTF8
            | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC
            | rusqlite::functions::FunctionFlags::SQLITE_DIRECTONLY,
        move |_| Ok(authority.clone()),
    )
    .map_err(db_error)?;
    db.create_scalar_function(
        "nofy_media_reclamation_protocol_v6",
        0,
        rusqlite::functions::FunctionFlags::SQLITE_UTF8
            | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC
            | rusqlite::functions::FunctionFlags::SQLITE_INNOCUOUS,
        |_| Ok(6_i64),
    )
    .map_err(db_error)
}
fn ensure_lease_authority(tx: &Transaction<'_>, lease: &Lease) -> Result<(), Error> {
    let identity: String = tx
        .query_row("SELECT nofy_lease_authority()", [], |row| row.get(0))
        .map_err(db_error)?;
    if identity != lease.authority() {
        return Err(Error::Checkpoint(
            "lease belongs to a different storage authority".into(),
        ));
    }
    Ok(())
}

#[derive(Clone)]
pub struct GuardedCheckpointer {
    pub(crate) store: SqliteStore,
    pub(crate) lease: Lease,
}

impl SqliteStore {
    pub fn open(path: &Path) -> Result<Self, Error> {
        Self::open_with_clock(path, Arc::new(SystemClock))
    }
    pub fn open_with_clock(path: &Path, clock: Arc<dyn Clock>) -> Result<Self, Error> {
        Self::open_inner(path, clock, None, None, false)
    }
    pub fn open_with_admission(
        path: &Path,
        admission: Arc<dyn crate::admission::CommitAdmission>,
    ) -> Result<Self, Error> {
        Self::open_inner(path, Arc::new(SystemClock), Some(admission), None, false)
    }
    pub fn open_placed(
        path: &Path,
        placement: Arc<dyn placement::SqlitePlacement>,
        admission: Option<Arc<dyn crate::admission::CommitAdmission>>,
    ) -> Result<Self, Error> {
        Self::open_inner(
            path,
            Arc::new(SystemClock),
            admission,
            Some(placement),
            false,
        )
    }
    pub fn open_placed_with_clock(
        path: &Path,
        placement: Arc<dyn placement::SqlitePlacement>,
        admission: Option<Arc<dyn crate::admission::CommitAdmission>>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, Error> {
        Self::open_inner(path, clock, admission, Some(placement), false)
    }
    /// Reopen an already initialized writable placed authority without
    /// creating schema, marker, placement triggers or backfilling history.
    /// Used by the narrow retained administration rail, not normal startup.
    pub fn open_existing_placed(
        path: &Path,
        placement: Arc<dyn placement::SqlitePlacement>,
        admission: Arc<dyn crate::admission::CommitAdmission>,
    ) -> Result<Self, Error> {
        Self::open_inner(
            path,
            Arc::new(SystemClock),
            Some(admission),
            Some(placement),
            true,
        )
    }

    fn open_inner(
        path: &Path,
        clock: Arc<dyn Clock>,
        admission: Option<Arc<dyn crate::admission::CommitAdmission>>,
        placement: Option<Arc<dyn placement::SqlitePlacement>>,
        existing_only: bool,
    ) -> Result<Self, Error> {
        let _permit = admission.as_ref().map(|p| p.enter()).transpose()?;
        if !path.is_absolute() {
            return Err(Error::Checkpoint(
                "an explicit absolute SQLite path is required".into(),
            ));
        }
        let anchor = path.to_path_buf();
        placement::check(&anchor, placement.as_deref(), false)?;
        let permit = placement.as_ref().map(|p| p.acquire()).transpose()?;
        let effective = permit
            .as_ref()
            .map_or_else(|| anchor.clone(), |p| p.path.clone());
        let writable = permit.as_ref().is_none_or(|p| p.writable);
        let create = permit.as_ref().is_none_or(|p| p.create);
        if existing_only {
            if create || !writable || !placement::managed(&effective)? {
                return Err(db_error(
                    "retained runtime storage is not an initialized writable placement",
                ));
            }
            crate::admission::marker::check_required(&effective, admission.as_deref())?;
        }
        if placement::managed(&effective)? && !effective.try_exists().map_err(db_error)? {
            return Err(db_error("sealed runtime database is missing"));
        }
        if !create && !effective.try_exists().map_err(db_error)? {
            return Err(db_error("placed runtime database is missing"));
        }
        placement::check(
            &effective,
            placement.as_deref(),
            placement.is_some() && !create,
        )?;
        if create && let Some(parent) = effective.parent() {
            std::fs::create_dir_all(parent).map_err(db_error)?;
        }
        crate::admission::marker::check_full(&effective, admission.as_deref())?;
        let mut connection = connect(&effective, writable, create)?;
        if existing_only {
            let owner = placement
                .as_ref()
                .ok_or_else(|| db_error("missing retained placement"))?;
            let versions = connection
                .prepare("SELECT version FROM agent_runtime_schema")
                .map_err(db_error)?
                .query_map([], |r| r.get::<_, u32>(0))
                .map_err(db_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_error)?;
            if !matches!(versions.as_slice(), [1] | [2] | [3] | [4] | [5] | [6])
                || !matches!(placement::fence::state(&connection)?, Some((identity, true, None)) if identity == owner.authority())
            {
                return Err(db_error(
                    "retained runtime placement identity or schema changed",
                ));
            }
            placement::fence::owned_objects(&connection)?;
            if matches!(versions.as_slice(), [2] | [3] | [4] | [5] | [6]) {
                media_stage::probe(&connection)?;
            }
            if matches!(versions.as_slice(), [3] | [4] | [5] | [6]) {
                media_read::probe(&connection)?;
            }
            if matches!(versions.as_slice(), [4] | [5] | [6]) {
                media_handoff::probe(&connection)?;
            }
            if matches!(versions.as_slice(), [5] | [6]) {
                history_catalog::probe(&connection)?;
                if versions == [6] {
                    media_stage::probe_reclamation_guards(&connection)?;
                }
            } else {
                history_catalog::require_unmarked_absent(&connection)?;
            }
            connection
                .pragma_update(None, "synchronous", "FULL")
                .map_err(db_error)?;
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Deferred)
                .map_err(db_error)?;
            if retention::commit::needs_composition_backfill(&tx)? {
                return Err(db_error(
                    "retained runtime storage requires normal schema maintenance",
                ));
            }
            retention::commit::initialize(&tx)?;
            tx.commit().map_err(db_error)?;
        } else if writable {
            connection
                .pragma_update(None, "synchronous", "FULL")
                .map_err(db_error)?;
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            let had_admission_marker = crate::admission::marker::present(&effective)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS agent_runtime_schema(version INTEGER NOT NULL);
                CREATE TABLE IF NOT EXISTS agent_runtime_checkpoints(
                    key TEXT PRIMARY KEY,
                    revision INTEGER NOT NULL,
                    payload TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS agent_runtime_leases(
                    key TEXT PRIMARY KEY,
                    owner TEXT NOT NULL,
                    fence INTEGER NOT NULL,
                    expires_ms INTEGER NOT NULL
                );
                CREATE TABLE IF NOT EXISTS agent_runtime_runs(
                    id TEXT PRIMARY KEY,
                    thread_key TEXT NOT NULL,
                    payload TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS agent_runtime_threads(
                    key TEXT PRIMARY KEY,
                    active_run TEXT NOT NULL DEFAULT '',
                    abandoned_run_id TEXT UNIQUE,
                    abandoned_payload TEXT
                );
                CREATE TABLE IF NOT EXISTS agent_runtime_children(
                    key TEXT PRIMARY KEY,
                    root_id TEXT NOT NULL,
                    mode TEXT NOT NULL DEFAULT 'attached',
                    work_id TEXT UNIQUE,
                    run_id TEXT,
                    session_id TEXT,
                    origin_run_id TEXT,
                    command_id TEXT,
                    request_digest TEXT,
                    kind TEXT,
                    payload TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS agent_runtime_events(
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    root_id TEXT NOT NULL,
                    event_key TEXT,
                    digest TEXT,
                    payload TEXT NOT NULL,
                    UNIQUE(root_id, event_key)
                );
                CREATE INDEX IF NOT EXISTS agent_runtime_events_root_cursor
                    ON agent_runtime_events(root_id, id);
                CREATE TABLE IF NOT EXISTS agent_runtime_budget_roots(
                    key TEXT PRIMARY KEY,
                    payload TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS agent_runtime_budget_operations(
                    root_key TEXT NOT NULL,
                    operation_key TEXT NOT NULL,
                    payload TEXT NOT NULL,
                    PRIMARY KEY(root_key, operation_key)
                );
                CREATE TABLE IF NOT EXISTS agent_runtime_budget_events(
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    root_key TEXT NOT NULL,
                    payload TEXT NOT NULL
                );
                CREATE INDEX IF NOT EXISTS agent_runtime_budget_event_cursor
                    ON agent_runtime_budget_events(root_key, id);
                CREATE TABLE IF NOT EXISTS agent_runtime_mailbox(
                    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
                    address TEXT NOT NULL,
                    input_id TEXT NOT NULL,
                    digest TEXT NOT NULL,
                    payload TEXT NOT NULL,
                    status TEXT NOT NULL,
                    reason TEXT,
                    UNIQUE(address, input_id)
                );
                CREATE INDEX IF NOT EXISTS agent_runtime_mailbox_fifo
                    ON agent_runtime_mailbox(address, status, sequence);
                CREATE TABLE IF NOT EXISTS agent_runtime_reconciliations(
                    key TEXT PRIMARY KEY,
                    root_id TEXT NOT NULL,
                    child_id TEXT NOT NULL,
                    call_id TEXT NOT NULL,
                    payload TEXT NOT NULL,
                    rejection TEXT
                );
                CREATE TABLE IF NOT EXISTS agent_runtime_jobs(
                    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
                    run_id TEXT NOT NULL UNIQUE,
                    thread_key TEXT NOT NULL,
                    digest TEXT NOT NULL,
                    payload TEXT NOT NULL,
                    status TEXT NOT NULL,
                    managed_digest TEXT,
                    managed_payload TEXT,
                    admission_digest TEXT,
                    admission_payload TEXT
                );
                CREATE INDEX IF NOT EXISTS agent_runtime_jobs_fifo
                    ON agent_runtime_jobs(thread_key, sequence);
                CREATE TABLE IF NOT EXISTS agent_runtime_approvals(
                    key TEXT PRIMARY KEY,
                    run_id TEXT NOT NULL,
                    call_json TEXT NOT NULL,
                    payload TEXT NOT NULL,
                    decision INTEGER
                );
                CREATE TABLE IF NOT EXISTS agent_runtime_approval_grants(
                    grant_id TEXT PRIMARY KEY,
                    anchor TEXT NOT NULL,
                    policy_id TEXT NOT NULL,
                    rule_key TEXT NOT NULL,
                    active INTEGER NOT NULL,
                    digest TEXT NOT NULL,
                    payload TEXT NOT NULL
                );
                CREATE INDEX IF NOT EXISTS agent_runtime_approval_grants_match
                    ON agent_runtime_approval_grants(anchor, policy_id, rule_key, active);
                CREATE TABLE IF NOT EXISTS agent_runtime_commands(
                    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
                    scope TEXT NOT NULL DEFAULT '',
                    command_id TEXT NOT NULL,
                    run_id TEXT NOT NULL,
                    kind TEXT NOT NULL,
                    address TEXT,
                    acknowledged INTEGER NOT NULL DEFAULT 0,
                    digest TEXT NOT NULL,
                    payload TEXT NOT NULL,
                    result TEXT,
                    UNIQUE(scope, command_id)
                );
                CREATE TABLE IF NOT EXISTS agent_runtime_sessions(
                    id TEXT PRIMARY KEY,
                    thread_key TEXT NOT NULL UNIQUE,
                    active_release TEXT NOT NULL,
                    pin_mode TEXT NOT NULL DEFAULT 'follow_active',
                    parent_session_id TEXT,
                    fork_turn_id TEXT,
                    fork_msg_idx INTEGER,
                    revision INTEGER NOT NULL DEFAULT 0,
                    lifecycle TEXT NOT NULL DEFAULT 'open',
                    archived INTEGER NOT NULL DEFAULT 0,
                    display_name TEXT,
                    title_run_id TEXT,
                    title_text TEXT,
                    title_pending INTEGER NOT NULL DEFAULT 0,
                    labels TEXT NOT NULL DEFAULT '{}',
                    policy_json TEXT,
                    digest TEXT NOT NULL,
                    payload TEXT NOT NULL
                );
                CREATE INDEX IF NOT EXISTS agent_runtime_sessions_parent
                    ON agent_runtime_sessions(parent_session_id, id)
                    WHERE parent_session_id IS NOT NULL;
                CREATE INDEX IF NOT EXISTS agent_runtime_sessions_title_pending
                    ON agent_runtime_sessions(id)
                    WHERE title_pending = 1;
                CREATE TABLE IF NOT EXISTS agent_runtime_session_turns(
                    run_id TEXT PRIMARY KEY,
                    session_id TEXT NOT NULL,
                    sequence INTEGER NOT NULL UNIQUE,
                    submission_digest TEXT NOT NULL,
                    admitted_at_ms INTEGER NOT NULL
                );
                CREATE INDEX IF NOT EXISTS agent_runtime_session_turns_page
                    ON agent_runtime_session_turns(session_id, sequence);
                CREATE TABLE IF NOT EXISTS agent_runtime_session_ops(
                    command_id TEXT PRIMARY KEY,
                    session_id TEXT NOT NULL,
                    digest TEXT NOT NULL,
                    payload TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS agent_runtime_retained_owners(
                    version INTEGER NOT NULL DEFAULT 1,
                    kind TEXT NOT NULL,
                    key TEXT NOT NULL,
                    root_id TEXT NOT NULL,
                    composition_digest TEXT NOT NULL,
                    PRIMARY KEY(kind, key)
                );
                CREATE TABLE IF NOT EXISTS agent_runtime_work_changes(
                    cursor INTEGER PRIMARY KEY AUTOINCREMENT,
                    root_id TEXT NOT NULL,
                    run_id TEXT NOT NULL,
                    change_kind TEXT NOT NULL,
                    native_status TEXT
                );",
            )
            .map_err(db_error)?;
            tx.execute_batch(include_str!("supervisor/work/schema.sql"))
                .map_err(db_error)?;
            let versions = tx
                .prepare("SELECT version FROM agent_runtime_schema")
                .map_err(db_error)?
                .query_map([], |row| row.get::<_, i64>(0))
                .map_err(db_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_error)?;
            match versions.as_slice() {
                [] | [1] => {
                    // Additive authority migration in the same transaction.
                    // The version is written last so a failed migration cannot
                    // make an empty replacement media catalog authoritative.
                    media_stage::install(&tx)?;
                    media_read::install(&tx)?;
                    media_handoff::install(&tx)?;
                    if versions.is_empty() {
                        tx.execute("INSERT INTO agent_runtime_schema(version) VALUES(4)", [])
                            .map_err(db_error)?;
                    } else {
                        tx.execute(
                            "UPDATE agent_runtime_schema SET version=4 WHERE version=1",
                            [],
                        )
                        .map_err(db_error)?;
                    }
                }
                [2] => {
                    media_stage::probe(&tx)?;
                    media_read::install(&tx)?;
                    media_handoff::install(&tx)?;
                    tx.execute(
                        "UPDATE agent_runtime_schema SET version=4 WHERE version=2",
                        [],
                    )
                    .map_err(db_error)?;
                }
                [3] => {
                    media_stage::probe(&tx)?;
                    media_read::probe(&tx)?;
                    media_handoff::install(&tx)?;
                    tx.execute(
                        "UPDATE agent_runtime_schema SET version=4 WHERE version=3",
                        [],
                    )
                    .map_err(db_error)?;
                }
                [4] | [5] | [6] => {
                    media_stage::probe(&tx)?;
                    media_read::probe(&tx)?;
                    media_handoff::probe(&tx)?;
                }
                _ => {
                    return Err(Error::Checkpoint(
                        "unsupported runtime database schema".into(),
                    ));
                }
            }
            if matches!(versions.as_slice(), [5] | [6]) {
                history_catalog::probe(&tx)?;
                if versions == [6] {
                    media_stage::probe_reclamation_guards(&tx)?;
                }
            } else {
                history_catalog::install_empty(&tx)?;
                let changed = tx
                    .execute(
                        "UPDATE agent_runtime_schema SET version=5 WHERE version=4",
                        [],
                    )
                    .map_err(db_error)?;
                if changed != 1 {
                    return Err(db_error("history catalog schema migration lost"));
                }
            }
            crate::admission::marker::check_full(&effective, admission.as_deref())?;
            if admission.is_some()
                && (!had_admission_marker || retention::commit::needs_composition_backfill(&tx)?)
            {
                retention::commit::backfill_composition_digests(&tx)?;
            }
            if let Some(policy) = &admission {
                retention::commit::initialize(&tx)?;
                crate::admission::marker::install(&effective, policy.as_ref())?;
            }
            if let Some(location) = &placement {
                placement::fence::ensure(&tx, location.authority())?;
                placement::install(&effective, location.as_ref())?;
            }
            tx.commit().map_err(db_error)?;
        } else {
            let versions = connection
                .prepare("SELECT version FROM agent_runtime_schema")
                .map_err(db_error)?
                .query_map([], |r| r.get::<_, u32>(0))
                .map_err(db_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_error)?;
            if !matches!(versions.as_slice(), [1] | [2] | [3] | [4] | [5] | [6]) {
                return Err(db_error("unsupported placed runtime database schema"));
            }
            if matches!(versions.as_slice(), [2] | [3] | [4] | [5] | [6]) {
                media_stage::probe(&connection)?;
            }
            if matches!(versions.as_slice(), [3] | [4] | [5] | [6]) {
                media_read::probe(&connection)?;
            }
            if matches!(versions.as_slice(), [4] | [5] | [6]) {
                media_handoff::probe(&connection)?;
            }
            if matches!(versions.as_slice(), [5] | [6]) {
                history_catalog::probe(&connection)?;
                if versions == [6] {
                    media_stage::probe_reclamation_guards(&connection)?;
                }
            } else {
                history_catalog::require_unmarked_absent(&connection)?;
            }
            placement::fence::owned_objects(&connection)?;
            if admission.is_some() {
                initialize_retention_temp(&connection, true)?;
            }
        }
        let identity = placement.as_ref().map_or_else(
            || anchor.to_string_lossy().into_owned(),
            |p| p.logical_identity().to_owned(),
        );
        if identity.is_empty() || identity.len() > 16384 {
            return Err(db_error("invalid logical runtime storage identity"));
        }
        bind_lease_authority(&connection, &identity)?;
        let schema = connection
            .pragma_query_value(None, "schema_version", |r| r.get(0))
            .map_err(db_error)?;
        let require_admission_marker =
            admission.is_some() && (writable || crate::admission::marker::present(&effective)?);
        let read_db = connect(&effective, false, false)?;
        bind_lease_authority(&read_db, &identity)?;
        let read_schema = read_db
            .pragma_query_value(None, "schema_version", |r| r.get(0))
            .map_err(db_error)?;
        let observer = Arc::new(observe::Observer::new());
        observer.attach(&connection);
        Ok(Self {
            connection: Arc::new(Mutex::new(PlacedConnection {
                db: connection,
                path: effective.clone(),
                read_only: !writable,
                schema,
            })),
            read_connection: Arc::new(Mutex::new(PlacedConnection {
                db: read_db,
                path: effective,
                read_only: true,
                schema: read_schema,
            })),
            path: anchor,
            observer,
            identity,
            placement,
            clock,
            retention_work: Arc::new(tokio::sync::Semaphore::new(2)),
            admission,
            require_admission_marker,
            #[cfg(test)]
            committed_writes: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        })
    }
    /// Current physical path snapshot, distinct from the durable identity.
    pub fn path(&self) -> Result<PathBuf, Error> {
        self.location().map(|p| p.path)
    }
    pub fn logical_identity(&self) -> &str {
        &self.identity
    }
    pub fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }
    fn location(&self) -> Result<placement::PlacementPermit, Error> {
        placement::check(&self.path, self.placement.as_deref(), false)?;
        let permit = match &self.placement {
            Some(p) => p.acquire()?,
            None => placement::PlacementPermit::new(self.path.clone(), true, false, Box::new(()))?,
        };
        placement::check(
            &permit.path,
            self.placement.as_deref(),
            self.placement.is_some(),
        )?;
        Ok(permit)
    }
    /// Install the same admission and placement authority on a completed copy.
    /// This does not publish the destination or authorize a second writer.
    pub fn protect_snapshot(&self, path: &Path) -> Result<(), Error> {
        let meta = path.symlink_metadata().map_err(db_error)?;
        if !path.is_absolute() || !meta.is_file() || meta.file_type().is_symlink() {
            return Err(db_error("invalid runtime snapshot binding"));
        }
        if let Some(policy) = &self.admission {
            crate::admission::marker::install(path, policy.as_ref())?;
        }
        if let Some(placement) = &self.placement {
            let db = open_readonly_exact(path)?;
            placement::fence::owned_objects(&db)?;
            if !matches!(placement::fence::state(&db)?,Some((owner,true,None)) if owner==placement.authority())
            {
                return Err(db_error(
                    "runtime copy must retain the original writable placement authority",
                ));
            }
            placement::install(path, placement.as_ref())?;
        }
        Ok(())
    }
    fn check_admission_marker(&self, path: &Path) -> Result<(), Error> {
        if self.require_admission_marker {
            crate::admission::marker::check_required(path, self.admission.as_deref())
        } else {
            crate::admission::marker::check(path, self.admission.as_deref())
        }
    }
    pub(crate) async fn transaction<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        self.transaction_scoped(None, f).await
    }
    pub(crate) async fn transaction_owned<T: Send + 'static>(
        &self,
        lease: Lease,
        f: impl FnOnce(&Transaction<'_>) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        self.transaction_scoped(Some(lease), f).await
    }
    /// Execute a pure read-only query on the dedicated `query_only` read connection
    /// using `TransactionBehavior::Deferred`, without contending for write locks.
    pub(crate) async fn read_transaction<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let connection = self.read_connection.clone();
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            let location = store.location()?;
            let mut placed = connection
                .lock()
                .map_err(|_| Error::Checkpoint("SQLite read connection poisoned".into()))?;
            if placed.path != location.path {
                let db = connect(&location.path, false, false)?;
                bind_lease_authority(&db, store.logical_identity())?;
                let schema = db
                    .pragma_query_value(None, "schema_version", |r| r.get(0))
                    .map_err(db_error)?;
                *placed = PlacedConnection {
                    db,
                    path: location.path.clone(),
                    read_only: true,
                    schema,
                };
            }
            placed
                .db
                .pragma_update(None, "query_only", true)
                .map_err(db_error)?;
            let tx = placed
                .db
                .transaction_with_behavior(TransactionBehavior::Deferred)
                .map_err(db_error)?;
            store.check_admission_marker(&location.path)?;
            let result = f(&tx)?;
            tx.commit().map_err(db_error)?;
            Ok(result)
        })
        .await
        .map_err(db_error)?
    }
    async fn transaction_scoped<T: Send + 'static>(
        &self,
        owner: Option<Lease>,
        f: impl FnOnce(&Transaction<'_>) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let connection = self.connection.clone();
        let admission = self.admission.clone();
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            let location = store.location()?;
            let mut placed = connection
                .lock()
                .map_err(|_| Error::Checkpoint("SQLite connection poisoned".into()))?;
            if placed.path != location.path || location.writable && placed.read_only {
                let db = connect(&location.path, location.writable, false)?;
                bind_lease_authority(&db, store.logical_identity())?;
                db.pragma_update(None, "synchronous", "FULL")
                    .map_err(db_error)?;
                if admission.is_some() {
                    initialize_retention_temp(&db, !location.writable)?;
                }
                let schema = db
                    .pragma_query_value(None, "schema_version", |r| r.get(0))
                    .map_err(db_error)?;
                store.observer.attach(&db);
                *placed = PlacedConnection {
                    db,
                    path: location.path.clone(),
                    read_only: !location.writable,
                    schema,
                };
            }
            placed
                .db
                .pragma_update(None, "query_only", !location.writable)
                .map_err(db_error)?;
            let known_schema = placed.schema;
            store.observer.clear();
            let tx = placed
                .db
                .transaction_with_behavior(if location.writable {
                    TransactionBehavior::Immediate
                } else {
                    TransactionBehavior::Deferred
                })
                .map_err(db_error)?;
            store.check_admission_marker(&location.path)?;
            if let Some(owner) = owner.as_ref() {
                ensure_lease_authority(&tx, owner)?;
            }
            let result =
                f(&tx).map_err(|error| placement::classify_operation_failure(&location, error))?;
            let mut schema: i64 = tx
                .pragma_query_value(None, "schema_version", |r| r.get(0))
                .map_err(db_error)?;
            if location.writable
                && schema != known_schema
                && let Some(owner) = &store.placement
            {
                placement::fence::ensure(&tx, owner.authority())?;
                schema = tx
                    .pragma_query_value(None, "schema_version", |r| r.get(0))
                    .map_err(db_error)?;
            }
            // Only declaration-bearing commits contend with maintenance. Read
            // views, receipts, budget settlement and cancellation must remain
            // available while a persistent deletion is being recovered.
            let _permit = if let Some(policy) = admission.as_deref()
                && retention::commit::needed(&tx)?
            {
                let inherited = retention::commit::inherited_scope(&tx, owner.as_ref(), policy)?;
                let permit = if inherited.is_none() {
                    Some(policy.enter()?)
                } else {
                    None
                };
                retention::commit::validate(
                    &tx,
                    permit.as_deref(),
                    owner.as_ref(),
                    inherited.as_deref(),
                    policy,
                )?;
                permit
            } else {
                None
            };
            placement::check(
                &location.path,
                store.placement.as_deref(),
                store.placement.is_some(),
            )?;
            let event_roots = store.observer.resolve_event_roots(&tx)?;
            tx.commit().map_err(commit_error)?;
            #[cfg(test)]
            if location.writable {
                store
                    .committed_writes
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            placed.schema = schema;
            if let Err(error) = store.observer.committed(event_roots) {
                eprintln!("SQLite runtime observation hint unavailable: {error}");
            }
            Ok(result)
        })
        .await
        .map_err(db_error)?
    }
    /// Workspace invalidations (sessions and runs only), quiet during event streams.
    pub fn observe_workspace(&self) -> tokio::sync::watch::Receiver<WorkspaceChanges> {
        self.observer.subscribe_workspace()
    }
    /// Event stream invalidations scoped to a single root run.
    pub fn watch_run(&self, run_id: &str) -> Result<tokio::sync::watch::Receiver<u64>, Error> {
        self.observer.watch_run(run_id)
    }
    #[cfg(test)]
    pub(crate) fn committed_write_transactions(&self) -> u64 {
        self.committed_writes
            .load(std::sync::atomic::Ordering::Relaxed)
    }
    pub async fn acquire(
        &self,
        key: impl Into<String>,
        owner: impl Into<String>,
        ttl: Duration,
    ) -> Result<Lease, Error> {
        let key = key.into();
        let owner = owner.into();
        let authority = self.logical_identity().to_owned();
        let clock = self.clock.clone();
        expiry(0, ttl)?;
        if key.is_empty() || owner.is_empty() {
            return Err(Error::Checkpoint("lease key/owner required".into()));
        }
        self.transaction(move |tx| {
            let now=clock.now_ms();let expiry=expiry(now,ttl)?;
            let current:Option<(i64,i64)>=tx.query_row("SELECT fence,expires_ms FROM agent_runtime_leases WHERE key=?1",[&key],|row|Ok((row.get(0)?,row.get(1)?))).optional().map_err(db_error)?;
            if current.is_some_and(|(_,expires)|expires>now as i64) {return Err(Error::Checkpoint("run already leased".into()));}
            let fence=current.map_or(Some(1),|(fence,_)| fence.checked_add(1)).ok_or_else(|| Error::Checkpoint("lease fence exhausted".into()))?;
            tx.execute("INSERT INTO agent_runtime_leases(key,owner,fence,expires_ms) VALUES(?1,?2,?3,?4)
                ON CONFLICT(key) DO UPDATE SET owner=excluded.owner,fence=excluded.fence,expires_ms=excluded.expires_ms",params![key,owner,fence,expiry]).map_err(db_error)?;
            Lease::issued(authority,key,owner,fence)
        }).await
    }
    pub async fn renew(&self, lease: &Lease, ttl: Duration) -> Result<(), Error> {
        let lease = lease.clone();
        let clock = self.clock.clone();
        expiry(0, ttl)?;
        self.transaction(move |tx| {
            let now = clock.now_ms();
            let expiry = expiry(now, ttl)?;
            check_lease(tx, &lease, now)?;
            tx.execute(
                "UPDATE agent_runtime_leases SET expires_ms=?1 WHERE key=?2",
                params![expiry, lease.key],
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await
    }
    pub async fn release(&self, lease: &Lease) -> Result<(), Error> {
        let lease = lease.clone();
        self.transaction(move |tx| release_lease(tx, &lease)).await
    }
    pub fn guarded(&self, lease: &Lease) -> GuardedCheckpointer {
        GuardedCheckpointer {
            store: self.clone(),
            lease: lease.clone(),
        }
    }
    fn load_checkpoint_in_tx(tx: &Transaction<'_>, key: &str) -> Result<Option<Checkpoint>, Error> {
        let mut statement = tx
            .prepare_cached("SELECT revision,payload FROM agent_runtime_checkpoints WHERE key=?1")
            .map_err(db_error)?;
        let row: Option<(i64, String)> = statement
            .query_row([key], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()
            .map_err(db_error)?;
        row.map(|(revision, payload)| {
            let checkpoint = decode_checkpoint_payload(tx, key, &payload)?;
            if i64::try_from(checkpoint.revision).ok() != Some(revision) {
                return Err(Error::Checkpoint(
                    "checkpoint revision metadata mismatch".into(),
                ));
            }
            Ok(checkpoint)
        })
        .transpose()
    }
    async fn load_guarded(
        &self,
        key: &str,
        lease: Option<Lease>,
    ) -> Result<Option<Checkpoint>, Error> {
        let key = key.to_string();
        let clock = self.clock.clone();
        self.read_transaction(move |tx| {
            if let Some(lease) = &lease {
                check_lease(tx, lease, clock.now_ms())?;
            }
            Self::load_checkpoint_in_tx(tx, &key)
        })
        .await
    }
    async fn load_batch_guarded(
        &self,
        keys: &[String],
        lease: Option<Lease>,
    ) -> Result<Vec<Option<Checkpoint>>, Error> {
        let keys = keys.to_vec();
        let clock = self.clock.clone();
        self.read_transaction(move |tx| {
            if let Some(lease) = &lease {
                check_lease(tx, lease, clock.now_ms())?;
            }
            let results = keys
                .iter()
                .map(|key| Self::load_checkpoint_in_tx(tx, key))
                .collect::<Result<Vec<_>, _>>()?;
            if let Some(lease) = &lease {
                check_lease(tx, lease, clock.now_ms())?;
            }
            Ok(results)
        })
        .await
    }
    async fn save_batch_guarded(
        &self,
        writes: Vec<crate::state::CheckpointWrite>,
        lease: Option<Lease>,
    ) -> Result<(), Error> {
        let writes = crate::state::prepare_checkpoint_batch(writes)?;
        let clock = self.clock.clone();
        self.transaction_scoped(lease.clone(), move |tx| {
            if let Some(lease) = &lease {
                check_lease(tx, lease, clock.now_ms())?;
            }
            let epoch = lease.as_ref().map(Lease::checkpoint_epoch);
            for write in writes {
                save_full_checkpoint(
                    tx,
                    &write.key,
                    write.expected,
                    write.checkpoint,
                    epoch.clone(),
                )?;
            }
            if let Some(lease) = &lease {
                check_lease(tx, lease, clock.now_ms())?;
            }
            Ok(())
        })
        .await
    }
    async fn save_frozen_snapshot_batch_guarded(
        &self,
        snapshot: crate::state::FrozenSnapshotWrite,
        writes: Vec<crate::state::CheckpointWrite>,
        lease: Lease,
    ) -> Result<(), Error> {
        let writes = crate::state::prepare_checkpoint_batch(writes)?;
        let (source, _, _) = snapshot.source_binding();
        if writes
            .iter()
            .any(|row| row.key == snapshot.key || row.key == source)
        {
            return Err(db_error("frozen snapshot batch key conflicts"));
        }
        let clock = self.clock.clone();
        self.transaction_scoped(Some(lease.clone()), move |tx| {
            check_lease(tx, &lease, clock.now_ms())?;
            let epoch = lease.checkpoint_epoch();
            let (source, revision, composition) = snapshot.source_binding();
            let (stored_revision, payload): (u64, String) = tx
                .query_row(
                    "SELECT revision,payload FROM agent_runtime_checkpoints WHERE key=?1",
                    [source],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(db_error)?;
            let root = crate::context_policy::history_segments::Root::parse(&payload)?;
            snapshot.validate_source(&root, &payload, stored_revision, &epoch)?;
            let head = snapshot.source.catalog_head();
            history_catalog::verify_root(tx, source, revision, composition, head)?;
            let lineage =
                crate::context_policy::history_catalog::lineage_id(&snapshot.key, 1, "frozen-task");
            let fork = history_catalog::fork(tx, head, lineage, head.visible_end())?;
            let plan = snapshot.plan(root, fork)?;
            let version = history_catalog::require_marked(tx)?;
            save_catalog_plan(tx, &snapshot.key, None, None, plan, None, version)?;
            for write in writes {
                save_full_checkpoint(
                    tx,
                    &write.key,
                    write.expected,
                    write.checkpoint,
                    Some(epoch.clone()),
                )?;
            }
            check_lease(tx, &lease, clock.now_ms())?;
            Ok(())
        })
        .await
    }
    async fn save_guarded(
        &self,
        key: &str,
        expected: Option<u64>,
        checkpoint: Checkpoint,
        lease: Option<Lease>,
        media: Option<crate::media::ToolMediaCommit>,
    ) -> Result<(), Error> {
        use crate::context_policy::history_segments::NativeHistoryWrite;
        self.save_guarded_native(
            key,
            expected,
            NativeHistoryWrite::full(checkpoint),
            lease,
            media,
        )
        .await
        .map(|_| ())
    }
    async fn save_guarded_native(
        &self,
        key: &str,
        expected: Option<u64>,
        write: crate::context_policy::history_segments::NativeHistoryWrite,
        lease: Option<Lease>,
        media: Option<crate::media::ToolMediaCommit>,
    ) -> Result<Option<crate::context_policy::history_segments::NativeHistorySeal>, Error> {
        use crate::context_policy::history_segments::{Root, WriteMode};
        if key.starts_with("history-segment-v1:") {
            return Err(Error::Checkpoint(
                "immutable history segment address is reserved".into(),
            ));
        }
        let next = expected
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| Error::Checkpoint("checkpoint revision exhausted".into()))?;
        let mode = write.into_mode();
        let supplied = match &mode {
            WriteMode::Full(cp) => cp.revision,
            WriteMode::Delta { plan, .. } => plan.root.checkpoint.revision,
        };
        if next != supplied {
            return Err(Error::Checkpoint(
                "checkpoint revision must advance exactly once".into(),
            ));
        }
        let expected_db = expected.map(i64::try_from).transpose().map_err(db_error)?;
        let key = key.to_string();
        let clock = self.clock.clone();
        self.transaction_scoped(lease.clone(), move |tx| {
            let now = clock.now_ms();
            if let Some(lease) = &lease {
                check_lease(tx, lease, now)?;
            }
            let epoch = lease.as_ref().map(Lease::checkpoint_epoch);
            match mode {
                WriteMode::Full(checkpoint) => {
                    if let Some(media) = &media {
                        let lease = lease.as_ref().ok_or_else(|| {
                            db_error("tool media requires a fenced checkpoint writer")
                        })?;
                        media_stage::publish_tool_media(
                            tx,
                            lease,
                            &key,
                            expected_db,
                            &checkpoint,
                            media,
                        )?;
                    }
                    save_full_checkpoint(tx, &key, expected, *checkpoint, epoch)
                }
                WriteMode::Delta { seal, plan } => {
                    if media.is_some() {
                        return Err(db_error("native history delta cannot publish tool media"));
                    }
                    let epoch = epoch.ok_or_else(|| {
                        db_error("native history delta requires a fenced checkpoint writer")
                    })?;
                    seal.validate_binding(
                        &key,
                        expected,
                        &plan.root.checkpoint.composition,
                        &epoch,
                    )?;
                    let row: Option<(u64, String)> = tx
                        .query_row(
                            "SELECT revision,payload FROM agent_runtime_checkpoints WHERE key=?1",
                            [&key],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .optional()
                        .map_err(db_error)?;
                    let (old, root) = row.ok_or_else(|| db_error("native history root missing"))?;
                    let root = Root::parse(&root)?;
                    seal.validate_root(&root, old)?;
                    let storage_version = history_catalog::require_marked(tx)?;
                    // The current immutable head and its positive FK edges
                    // replace the old per-segment membership scan.
                    history_catalog::verify_root(
                        tx,
                        &key,
                        old,
                        &root.checkpoint.composition,
                        seal.catalog_head(),
                    )?;
                    save_catalog_plan(
                        tx,
                        &key,
                        expected,
                        Some(old),
                        *plan,
                        Some(epoch),
                        storage_version,
                    )
                }
            }
        })
        .await
    }
}

fn initialize_retention_temp(db: &Connection, read_only: bool) -> Result<(), Error> {
    if read_only {
        db.pragma_update(None, "query_only", false)
            .map_err(db_error)?;
    }
    let result = (|| {
        let tx = Transaction::new_unchecked(db, TransactionBehavior::Deferred).map_err(db_error)?;
        retention::commit::initialize(&tx)?;
        tx.commit().map_err(db_error)?;
        Ok(())
    })();
    if read_only {
        let restore = db.pragma_update(None, "query_only", true).map_err(db_error);
        if result.is_ok() {
            restore?;
        }
    }
    result
}

fn expiry(now: u64, ttl: Duration) -> Result<i64, Error> {
    let ttl = u64::try_from(ttl.as_millis()).map_err(db_error)?;
    if ttl == 0 {
        return Err(Error::Checkpoint("positive lease TTL required".into()));
    }
    i64::try_from(
        now.checked_add(ttl)
            .ok_or_else(|| Error::Checkpoint("lease expiry overflow".into()))?,
    )
    .map_err(db_error)
}
fn release_lease(tx: &Transaction<'_>, lease: &Lease) -> Result<(), Error> {
    ensure_lease_authority(tx, lease)?;
    let changed = tx
        .execute(
            "UPDATE agent_runtime_leases SET expires_ms=0 WHERE key=?1 AND owner=?2 AND fence=?3",
            params![lease.key, lease.owner, lease.fence],
        )
        .map_err(db_error)?;
    if changed != 1 {
        return Err(Error::Checkpoint("lease fence lost".into()));
    }
    Ok(())
}

pub(crate) fn check_lease(tx: &Transaction<'_>, lease: &Lease, now: u64) -> Result<(), Error> {
    let valid: Option<bool> = tx
        .query_row(
            "SELECT CASE WHEN nofy_lease_authority() <> ?1 THEN NULL ELSE
         EXISTS(SELECT 1 FROM agent_runtime_leases
                WHERE key=?2 AND owner=?3 AND fence=?4 AND expires_ms>?5) END",
            params![
                lease.authority(),
                lease.key,
                lease.owner,
                lease.fence,
                i64::try_from(now).map_err(db_error)?
            ],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    match valid {
        Some(true) => Ok(()),
        Some(false) => Err(Error::Checkpoint("lease fence lost or expired".into())),
        None => Err(Error::Checkpoint(
            "lease belongs to a different storage authority".into(),
        )),
    }
}

#[async_trait::async_trait]
impl LeaseAuthority for SqliteStore {
    type Proof = Lease;
    type State = GuardedCheckpointer;
    fn authority_identity(&self) -> &str {
        self.logical_identity()
    }
    async fn acquire_lease(
        &self,
        key: String,
        owner: String,
        ttl: Duration,
    ) -> Result<Lease, Error> {
        self.acquire(key, owner, ttl).await
    }
    async fn renew_lease(&self, lease: &Lease, ttl: Duration) -> Result<(), Error> {
        self.renew(lease, ttl).await
    }
    async fn release_lease(&self, lease: &Lease) -> Result<(), Error> {
        self.release(lease).await
    }
    fn fenced_state(&self, lease: &Lease) -> Result<Self::State, Error> {
        if lease.authority() != self.logical_identity() {
            return Err(Error::Checkpoint(
                "lease belongs to a different storage authority".into(),
            ));
        }
        Ok(self.guarded(lease))
    }
}

#[async_trait::async_trait]
impl Checkpointer for SqliteStore {
    fn supports_atomic_batch(&self) -> bool {
        true
    }
    async fn load_batch(&self, keys: &[String]) -> Result<Vec<Option<Checkpoint>>, Error> {
        self.load_batch_guarded(keys, None).await
    }
    async fn save_batch(&self, writes: Vec<crate::state::CheckpointWrite>) -> Result<(), Error> {
        self.save_batch_guarded(writes, None).await
    }
    fn is_durable(&self) -> bool {
        true
    }
    async fn load(&self, key: &str) -> Result<Option<Checkpoint>, Error> {
        self.load_guarded(key, None).await
    }
    async fn save(
        &self,
        key: &str,
        expected: Option<u64>,
        checkpoint: Checkpoint,
    ) -> Result<(), Error> {
        self.save_guarded(key, expected, checkpoint, None, None)
            .await
    }
}
#[async_trait::async_trait]
impl Checkpointer for GuardedCheckpointer {
    fn supports_frozen_snapshot_batch(&self) -> bool {
        true
    }
    async fn save_frozen_snapshot_batch(
        &self,
        snapshot: crate::state::FrozenSnapshotWrite,
        writes: Vec<crate::state::CheckpointWrite>,
    ) -> Result<(), Error> {
        self.store
            .save_frozen_snapshot_batch_guarded(snapshot, writes, self.lease.clone())
            .await
    }

    fn supports_atomic_batch(&self) -> bool {
        true
    }
    async fn load_batch(&self, keys: &[String]) -> Result<Vec<Option<Checkpoint>>, Error> {
        self.store
            .load_batch_guarded(keys, Some(self.lease.clone()))
            .await
    }
    async fn save_batch(&self, writes: Vec<crate::state::CheckpointWrite>) -> Result<(), Error> {
        self.store
            .save_batch_guarded(writes, Some(self.lease.clone()))
            .await
    }
    fn fencing_epoch(&self) -> Option<crate::state::CheckpointEpoch> {
        Some(self.lease.checkpoint_epoch())
    }
    fn is_durable(&self) -> bool {
        true
    }
    async fn load(&self, key: &str) -> Result<Option<Checkpoint>, Error> {
        self.store.load_guarded(key, Some(self.lease.clone())).await
    }
    async fn save(
        &self,
        key: &str,
        expected: Option<u64>,
        checkpoint: Checkpoint,
    ) -> Result<(), Error> {
        self.store
            .save_guarded(key, expected, checkpoint, Some(self.lease.clone()), None)
            .await
    }
    async fn save_native(
        &self,
        key: &str,
        expected: Option<u64>,
        write: crate::context_policy::history_segments::NativeHistoryWrite,
    ) -> Result<Option<crate::context_policy::history_segments::NativeHistorySeal>, Error> {
        self.store
            .save_guarded_native(key, expected, write, Some(self.lease.clone()), None)
            .await
    }
    async fn save_tool_media(
        &self,
        key: &str,
        expected: Option<u64>,
        checkpoint: Checkpoint,
        commit: crate::media::ToolMediaCommit,
    ) -> Result<(), Error> {
        self.store
            .save_guarded(
                key,
                expected,
                checkpoint,
                Some(self.lease.clone()),
                Some(commit),
            )
            .await
    }
}

pub(crate) fn is_transient_renew_error(error: &Error) -> bool {
    if error.transient_storage_failure() {
        return true;
    }
    let Error::Checkpoint(message) = error else {
        return false;
    };
    let Some(sqlite_message) = message.strip_prefix("sqlite: ") else {
        return false;
    };
    let lower = sqlite_message.to_ascii_lowercase();
    lower.contains("database is locked")
        || lower.contains("database table is locked")
        || lower.contains("database file is locked")
        || lower.contains("database is busy")
        || lower.contains("sqlite_busy")
        || lower.contains("sqlite_locked")
        || lower.contains("locking protocol")
}

impl crate::runtime_contract::RuntimeAuthorityPort for SqliteStore {
    fn media_catalog(&self) -> Option<&dyn crate::media::MediaCatalog> {
        Some(self)
    }
    fn event_clock(&self) -> Arc<dyn Clock> {
        self.clock.clone()
    }
    fn retryable_renew_error(&self, error: &Error) -> bool {
        is_transient_renew_error(error)
    }
}

impl crate::runtime_contract::RuntimeNotifications for SqliteStore {
    fn observe_workspace(&self) -> tokio::sync::watch::Receiver<WorkspaceChanges> {
        SqliteStore::observe_workspace(self)
    }
    fn watch_run(&self, run: &str) -> Result<tokio::sync::watch::Receiver<u64>, Error> {
        SqliteStore::watch_run(self, run)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readonly_connect_sets_busy_timeout_and_rejects_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.sqlite");
        let store = SqliteStore::open(&path).unwrap();
        let physical = store.path().unwrap();

        let conn = connect(&physical, false, false).unwrap();
        let timeout: i64 = conn
            .pragma_query_value(None, "busy_timeout", |row| row.get(0))
            .unwrap();
        assert!(
            timeout >= 5000,
            "readonly connection must configure busy_timeout, got {timeout}ms"
        );
        assert!(
            conn.execute(
                "INSERT INTO agent_runtime_leases(key, owner, fence, expires_ms) VALUES('k', 'o', 1, 1)",
                [],
            )
            .is_err(),
            "readonly connection must reject SQL writes"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn read_transaction_rejects_writes_and_runs_while_writer_holds_immediate_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.sqlite");
        let store = SqliteStore::open(&path).unwrap();
        let initial = Checkpoint {
            version: 1,
            revision: 1,
            composition: "comp".into(),
            state: crate::RunState::default(),
        };
        store.save("thread-1", None, initial).await.unwrap();

        let write_attempt = store
            .read_transaction(|tx| {
                tx.execute(
                    "INSERT INTO agent_runtime_leases(key, owner, fence, expires_ms) VALUES('ro', 'o', 1, 1)",
                    [],
                )
                .map_err(db_error)?;
                Ok(())
            })
            .await;
        assert!(
            write_attempt.is_err(),
            "read_transaction must execute on a query_only connection"
        );

        // Hold an active BEGIN IMMEDIATE write transaction and verify pure reads
        // still complete on the separate read connection without blocking.
        let entered = Arc::new(tokio::sync::Notify::new());
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let writer_store = store.clone();
        let entered_writer = entered.clone();
        let writer = tokio::spawn(async move {
            writer_store
                .transaction(move |tx| {
                    tx.execute(
                        "INSERT INTO agent_runtime_leases(key, owner, fence, expires_ms) VALUES('w', 'owner', 1, 9999)",
                        [],
                    )
                    .map_err(db_error)?;
                    entered_writer.notify_one();
                    release_rx
                        .recv_timeout(Duration::from_secs(5))
                        .map_err(|_| Error::Checkpoint("writer release timed out".into()))?;
                    Ok(())
                })
                .await
        });

        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();

        let loaded = tokio::time::timeout(Duration::from_secs(2), store.load("thread-1"))
            .await
            .expect("load must not block behind an active write transaction")
            .unwrap()
            .unwrap();
        assert_eq!(loaded.revision, 1);

        let lease_count = tokio::time::timeout(
            Duration::from_secs(2),
            store.read_transaction(|tx| {
                tx.query_row("SELECT COUNT(*) FROM agent_runtime_leases", [], |r| {
                    r.get::<_, i64>(0)
                })
                .map_err(db_error)
            }),
        )
        .await
        .expect("read_transaction must not block behind an active write transaction")
        .unwrap();
        assert_eq!(lease_count, 0);

        release_tx.send(()).unwrap();
        writer.await.unwrap().unwrap();

        let after_commit = store
            .read_transaction(|tx| {
                tx.query_row("SELECT COUNT(*) FROM agent_runtime_leases", [], |r| {
                    r.get::<_, i64>(0)
                })
                .map_err(db_error)
            })
            .await
            .unwrap();
        assert_eq!(after_commit, 1);
    }

    #[tokio::test]
    async fn consolidated_indexes_are_recreated_and_used_by_query_planner() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("indexed.sqlite");
        let store = SqliteStore::open(&path).unwrap();
        store
            .transaction(|tx| {
                tx.execute_batch(
                    "DROP INDEX IF EXISTS idx_agent_runtime_children_run_id;
                     DROP INDEX IF EXISTS idx_agent_runtime_commands_cancel_unack;",
                )
                .map_err(db_error)?;
                Ok(())
            })
            .await
            .unwrap();
        drop(store);

        let reopened = SqliteStore::open(&path).unwrap();
        reopened
            .transaction(|tx| {
                tx.execute(
                    "INSERT INTO agent_runtime_children(key, root_id, mode, run_id, payload)
                     VALUES('root:child-1', 'root-1', 'attached', 'child-1', '{\"run_id\":\"child-1\",\"status\":\"running\"}')",
                    [],
                )
                .map_err(db_error)?;
                tx.execute(
                    "INSERT INTO agent_runtime_commands(scope, command_id, run_id, kind, address, acknowledged, digest, payload)
                     VALUES('addr-1', 'cmd-1', 'root-1', 'cancel', '{\"root_run_id\":\"root-1\",\"run_id\":\"child-1\",\"thread_id\":\"t\",\"agent\":\"a\"}', 0, '', '{}')",
                    [],
                )
                .map_err(db_error)?;
                Ok(())
            })
            .await
            .unwrap();

        let (child_plan, cancel_plan) = reopened
            .read_transaction(|tx| {
                let explain = |sql: &str| -> Result<Vec<String>, Error> {
                    let mut stmt = tx.prepare(sql).map_err(db_error)?;
                    let rows = stmt
                        .query_map([], |row| row.get::<_, String>(3))
                        .map_err(db_error)?
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(db_error)?;
                    Ok(rows)
                };
                let child = explain(
                    "EXPLAIN QUERY PLAN SELECT root_id FROM agent_runtime_children
                     WHERE run_id = 'child-1'",
                )?;
                let cancel = explain(
                    "EXPLAIN QUERY PLAN SELECT EXISTS(
                         SELECT 1 FROM agent_runtime_commands
                         WHERE kind = 'cancel'
                           AND acknowledged = 0
                           AND json_extract(address, '$.run_id') = 'child-1'
                           AND json_extract(address, '$.root_run_id') = 'root-1'
                     )",
                )?;
                Ok((child.join("\n"), cancel.join("\n")))
            })
            .await
            .unwrap();

        assert!(
            child_plan.contains("idx_agent_runtime_children_run_id"),
            "expected child query to use idx_agent_runtime_children_run_id, got:\n{child_plan}"
        );
        assert!(
            cancel_plan.contains("idx_agent_runtime_commands_cancel_unack"),
            "expected cancel query to use idx_agent_runtime_commands_cancel_unack, got:\n{cancel_plan}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_children_and_work_wait_avoid_sqlite_busy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stress.sqlite");
        let store = SqliteStore::open(&path).unwrap();

        let root_id = "root-stress".to_string();
        let release = crate::system::content_digest(&"rel").unwrap();
        let req = crate::supervisor::jobs::ManagedRunRequest {
            approval_mode: None,
            run_id: root_id.clone(),
            thread_id: root_id.clone(),
            system: "sys".into(),
            release,
            program: "agent".into(),
            input: None,
            parameters: None,
        };
        let digest = crate::system::content_digest(&req).unwrap();
        let req_json = serde_json::to_string(&req).unwrap();
        let root_tx = root_id.clone();
        store
            .transaction(move |tx| {
                tx.execute(
                    "INSERT INTO agent_runtime_jobs(run_id, thread_key, digest, payload, status, managed_digest, managed_payload)
                     VALUES(?1, ?1, ?2, '{}', 'running', ?2, ?3)",
                    params![root_tx, digest, req_json],
                )
                .map_err(db_error)?;
                Ok(())
            })
            .await
            .unwrap();

        let initial_page = store.work_list(&root_id, None, 16).await.unwrap().unwrap();
        let watermark = initial_page.watermark;

        let mut writers = Vec::new();
        for worker_idx in 0..6 {
            let store = store.clone();
            let root = root_id.clone();
            writers.push(tokio::spawn(async move {
                for step in 0..12 {
                    let child_id = format!("child-{worker_idx}-{step}");
                    let key = format!("{root}:{child_id}");
                    let record = crate::supervisor::ChildRunRecord {
                        root_run_id: root.clone(),
                        parent_run_id: root.clone(),
                        run_id: child_id.clone(),
                        thread_id: format!("thread-{child_id}"),
                        agent_name: "worker".into(),
                        kind: Some("agent".into()),
                        checkpoint_key: None,
                        node_id: None,
                        workflow_ref: None,
                        composition: "comp".into(),
                        status: if step % 2 == 0 {
                            "running"
                        } else {
                            "completed"
                        }
                        .into(),
                        error: None,
                    };
                    let payload = serde_json::to_string(&record).unwrap();
                    let root_for_tx = root.clone();
                    let run_id_for_tx = record.run_id.clone();
                    store
                        .transaction(move |tx| {
                            tx.execute(
                                "INSERT INTO agent_runtime_children(key, root_id, mode, run_id, payload)
                                 VALUES(?1, ?2, 'attached', ?3, ?4)
                                 ON CONFLICT(key) DO UPDATE SET payload = excluded.payload",
                                params![key, root_for_tx, run_id_for_tx, payload],
                            )
                            .map_err(db_error)?;
                            Ok(())
                        })
                        .await?;
                }
                Ok::<_, Error>(())
            }));
        }

        let mut readers = Vec::new();
        for _ in 0..4 {
            let store = store.clone();
            let root = root_id.clone();
            let mut cursor = Some(watermark.clone());
            readers.push(tokio::spawn(async move {
                for _ in 0..10 {
                    let page = store.work_list(&root, None, 32).await?;
                    assert!(page.is_some());
                    let changes = store
                        .wait_work(
                            false,
                            &root,
                            cursor.clone(),
                            Vec::new(),
                            32,
                            Duration::from_millis(250),
                        )
                        .await?;
                    cursor = Some(changes.watermark);
                }
                Ok::<_, Error>(())
            }));
        }

        for task in writers {
            task.await.unwrap().unwrap();
        }
        for task in readers {
            task.await.unwrap().unwrap();
        }
        let final_page = store.work_list(&root_id, None, 64).await.unwrap().unwrap();
        assert_eq!(final_page.items.len(), 64);
    }

    #[tokio::test]
    async fn read_transaction_tracks_placed_path_migration_and_admission_marker_removal() {
        use placement::SqlitePlacement;
        use std::sync::RwLock;

        struct SwitchablePlacement {
            state: RwLock<(PathBuf, bool, bool)>,
        }

        impl placement::SqlitePlacement for SwitchablePlacement {
            fn authority(&self) -> &str {
                "read-tx-placement-test"
            }
            fn logical_identity(&self) -> &str {
                "read-tx-logical-id"
            }
            fn acquire(&self) -> Result<placement::PlacementPermit, Error> {
                let guard = self.state.read().unwrap();
                placement::PlacementPermit::new(guard.0.clone(), guard.1, guard.2, Box::new(()))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let origin = dir.path().join("origin.sqlite");
        let target = dir.path().join("target.sqlite");
        let policy = Arc::new(crate::admission::tests::Policy::default());
        let location = Arc::new(SwitchablePlacement {
            state: RwLock::new((origin.clone(), true, true)),
        });

        let store =
            SqliteStore::open_placed(&origin, location.clone(), Some(policy.clone())).unwrap();
        location.state.write().unwrap().2 = false;

        store
            .transaction(|tx| {
                tx.execute(
                    "INSERT INTO agent_runtime_events(root_id, payload) VALUES('placed-run', '{\"seq\":1}')",
                    [],
                )
                .map_err(db_error)?;
                Ok(())
            })
            .await
            .unwrap();
        let count_origin: i64 = store
            .read_transaction(|tx| {
                tx.query_row(
                    "SELECT COUNT(*) FROM agent_runtime_events WHERE root_id='placed-run'",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_error)
            })
            .await
            .unwrap();
        assert_eq!(count_origin, 1);

        let snap = transport::inspect_snapshot(&origin).unwrap();
        transport::copy_snapshot(&origin, &target, &snap).unwrap();
        store.protect_snapshot(&target).unwrap();
        transport::retire_snapshot(&origin, &snap, location.authority(), "migrate", 0).unwrap();

        *location.state.write().unwrap() = (target.clone(), true, false);
        // Prime read_transaction on migrated target, then commit another row and read back.
        let count_before: i64 = store
            .read_transaction(|tx| {
                tx.query_row(
                    "SELECT COUNT(*) FROM agent_runtime_events WHERE root_id='placed-run'",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_error)
            })
            .await
            .unwrap();
        assert_eq!(count_before, 1);

        store
            .transaction(|tx| {
                tx.execute(
                    "INSERT INTO agent_runtime_events(root_id, payload) VALUES('placed-run', '{\"seq\":2}')",
                    [],
                )
                .map_err(db_error)?;
                Ok(())
            })
            .await
            .unwrap();
        let count_after: i64 = store
            .read_transaction(|tx| {
                tx.query_row(
                    "SELECT COUNT(*) FROM agent_runtime_events WHERE root_id='placed-run'",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_error)
            })
            .await
            .unwrap();
        assert_eq!(count_after, 2);

        // Reopening a prepared read-only placed store with admission must initialize temp
        // retention triggers cleanly while still enforcing query_only on SQL writes.
        let readonly_location = Arc::new(SwitchablePlacement {
            state: RwLock::new((target.clone(), false, false)),
        });
        let readonly_store =
            SqliteStore::open_placed(&target, readonly_location, Some(policy.clone())).unwrap();
        let readonly_count: i64 = readonly_store
            .read_transaction(|tx| {
                tx.query_row(
                    "SELECT COUNT(*) FROM agent_runtime_events WHERE root_id='placed-run'",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_error)
            })
            .await
            .unwrap();
        assert_eq!(readonly_count, 2);
        assert!(
            readonly_store
                .transaction(|tx| {
                    tx.execute(
                        "INSERT INTO agent_runtime_events(root_id, payload) VALUES('placed-run', '{}')",
                        [],
                    )
                    .map_err(db_error)?;
                    Ok(())
                })
                .await
                .is_err(),
            "prepared read-only placed store must reject SQL writes"
        );

        // Removing the admission marker on target must immediately fail closed on read_transaction.
        let mut marker_name = target.as_os_str().to_owned();
        marker_name.push(".admission");
        std::fs::remove_file(PathBuf::from(marker_name)).unwrap();
        assert!(
            store
                .read_transaction(|tx| {
                    tx.query_row("SELECT COUNT(*) FROM agent_runtime_events", [], |r| {
                        r.get::<_, i64>(0)
                    })
                    .map_err(db_error)
                })
                .await
                .is_err(),
            "read_transaction must fail closed when admission marker is deleted"
        );
    }
}

#[cfg(test)]
mod storage_error_tests {
    use super::*;
    use crate::{StorageFailureKind as Kind, StoragePhase};
    #[test]
    fn sqlite_lock_and_commit_io_are_not_business_conflicts() {
        let failure = |code| {
            rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(code),
                Some("private fixture".into()),
            )
        };
        for (error, kind, phase) in [
            (
                db_error(failure(rusqlite::ffi::SQLITE_BUSY)),
                Kind::Busy,
                StoragePhase::Operation,
            ),
            (
                commit_error(failure(rusqlite::ffi::SQLITE_IOERR)),
                Kind::CommitUnknown,
                StoragePhase::Commit,
            ),
            (
                db_error(failure(rusqlite::ffi::SQLITE_CORRUPT)),
                Kind::Fault,
                StoragePhase::Operation,
            ),
        ] {
            let Error::Storage(failure) = error else {
                panic!("not a storage failure")
            };
            assert_eq!(failure.kind, kind);
            assert_eq!(failure.phase, phase);
            assert!(!failure.to_string().contains("private fixture"));
        }
    }
    #[test]
    fn readonly_permit_does_not_hide_extended_native_storage_fault() {
        let path = tempfile::tempdir().unwrap().path().canonicalize().unwrap();
        let permit = placement::PlacementPermit::new(path, false, false, Box::new(())).unwrap();
        let error = db_error(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_READONLY_CANTLOCK),
            None,
        ));
        let error = placement::classify_operation_failure(&permit, error);
        assert!(
            matches!(&error, Error::Storage(failure)
            if failure.kind == Kind::Fault
                && failure.native_code.as_deref() == Some("520")),
            "{error}"
        );
    }

    #[tokio::test]
    async fn actual_readonly_with_writable_authority_remains_storage_fault() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&dir.path().join("runtime.sqlite")).unwrap();
        // Fault injection on the physical connection, while the logical
        // placement permit is still writable; do not alter global READONLY
        // classification or mistake this for a maintenance conflict.
        let error = store
            .transaction(|tx| {
                tx.pragma_update(None, "query_only", true)
                    .map_err(db_error)?;
                tx.execute(
                    "INSERT INTO agent_runtime_events(root_id,payload) VALUES('readonly','{}')",
                    [],
                )
                .map_err(db_error)?;
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(
            matches!(&error, Error::Storage(failure)
            if failure.kind == Kind::Fault
                && failure.phase == StoragePhase::Operation
                && failure.native_code.as_deref() == Some("8")),
            "{error}"
        );
        let count: u64 = store
            .read_transaction(|tx| {
                tx.query_row(
                    "SELECT COUNT(*) FROM agent_runtime_events WHERE root_id='readonly'",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_error)
            })
            .await
            .unwrap();
        assert_eq!(count, 0);
        // The next transaction restores query_only from the writable permit.
        store
            .transaction(|tx| {
                tx.execute(
                    "INSERT INTO agent_runtime_events(root_id,payload) VALUES('readonly','{}')",
                    [],
                )
                .map_err(db_error)?;
                Ok(())
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn actual_sqlite_contention_is_typed_and_retryable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.sqlite");
        let store = SqliteStore::open(&path).unwrap();
        // Reduce wait only in this isolated fixture; no production timeout.
        store
            .connection
            .lock()
            .unwrap()
            .db
            .busy_timeout(Duration::from_millis(20))
            .unwrap();
        let peer = Connection::open(&path).unwrap();
        peer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let error = store.transaction(|_| Ok(())).await.unwrap_err();
        assert!(matches!(&error, Error::Storage(failure) if failure.kind == Kind::Busy));
        assert!(error.transient_storage_failure());
        peer.execute_batch("ROLLBACK").unwrap();
        store.transaction(|_| Ok(())).await.unwrap();
    }
}
