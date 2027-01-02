//! SQLite runtime schema initialization, additive migrations, and read-only verification.
use super::{
    db_error, history_catalog, media_handoff, media_read, media_stage, placement, retention,
};
use crate::Error;
use rusqlite::{Connection, Transaction, TransactionBehavior};
use std::path::Path;

pub(super) fn initialize_existing_placement(
    connection: &mut Connection,
    placement: Option<&dyn placement::SqlitePlacement>,
) -> Result<(), Error> {
    let owner = placement.ok_or_else(|| db_error("missing retained placement"))?;
    let versions = connection
        .prepare("SELECT version FROM agent_runtime_schema")
        .map_err(db_error)?
        .query_map([], |r| r.get::<_, u32>(0))
        .map_err(db_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_error)?;
    if !matches!(versions.as_slice(), [1] | [2] | [3] | [4] | [5] | [6])
        || !matches!(placement::fence::state(connection)?, Some((identity, true, None)) if identity == owner.authority())
    {
        return Err(db_error(
            "retained runtime placement identity or schema changed",
        ));
    }
    placement::fence::owned_objects(connection)?;
    if matches!(versions.as_slice(), [2] | [3] | [4] | [5] | [6]) {
        media_stage::probe(connection)?;
    }
    if matches!(versions.as_slice(), [3] | [4] | [5] | [6]) {
        media_read::probe(connection)?;
    }
    if matches!(versions.as_slice(), [4] | [5] | [6]) {
        media_handoff::probe(connection)?;
    }
    if matches!(versions.as_slice(), [5] | [6]) {
        history_catalog::probe(connection)?;
        if versions == [6] {
            media_stage::probe_reclamation_guards(connection)?;
        }
    } else {
        history_catalog::require_unmarked_absent(connection)?;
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
    Ok(())
}

pub(super) fn initialize_writable_schema(
    connection: &mut Connection,
    effective: &Path,
    admission: Option<&dyn crate::admission::CommitAdmission>,
    placement: Option<&dyn placement::SqlitePlacement>,
) -> Result<(), Error> {
    connection
        .pragma_update(None, "synchronous", "FULL")
        .map_err(db_error)?;
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    let had_admission_marker = crate::admission::marker::present(effective)?;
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
    tx.execute_batch(include_str!("../supervisor/work/schema.sql"))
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
    crate::admission::marker::check_full(effective, admission)?;
    if admission.is_some()
        && (!had_admission_marker || retention::commit::needs_composition_backfill(&tx)?)
    {
        retention::commit::backfill_composition_digests(&tx)?;
    }
    if let Some(policy) = admission {
        retention::commit::initialize(&tx)?;
        crate::admission::marker::install(effective, policy)?;
    }
    if let Some(location) = placement {
        placement::fence::ensure(&tx, location.authority())?;
        placement::install(effective, location)?;
    }
    tx.commit().map_err(db_error)?;
    Ok(())
}

pub(super) fn verify_readonly_schema(
    connection: &Connection,
    has_admission: bool,
) -> Result<(), Error> {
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
        media_stage::probe(connection)?;
    }
    if matches!(versions.as_slice(), [3] | [4] | [5] | [6]) {
        media_read::probe(connection)?;
    }
    if matches!(versions.as_slice(), [4] | [5] | [6]) {
        media_handoff::probe(connection)?;
    }
    if matches!(versions.as_slice(), [5] | [6]) {
        history_catalog::probe(connection)?;
        if versions == [6] {
            media_stage::probe_reclamation_guards(connection)?;
        }
    } else {
        history_catalog::require_unmarked_absent(connection)?;
    }
    placement::fence::owned_objects(connection)?;
    if has_admission {
        initialize_retention_temp(connection, true)?;
    }
    Ok(())
}

pub(super) fn initialize_retention_temp(db: &Connection, read_only: bool) -> Result<(), Error> {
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
