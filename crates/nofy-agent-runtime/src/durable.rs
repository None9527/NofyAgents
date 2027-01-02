//! Explicit SQLite persistence. Default runtime users do not load SQLite or
//! discover a database. Checkpoints and lease fences commit in one transaction.
use crate::Error;
#[cfg(test)]
use crate::{Checkpoint, Checkpointer};
mod checkpoints;
pub(crate) mod history_catalog;
mod leases;
pub mod placement;
pub mod retention;
mod schema;
pub mod transport;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

pub use crate::lease::{Clock, SystemClock};
pub use checkpoints::GuardedCheckpointer;
pub(crate) use checkpoints::{decode_checkpoint_payload, save_full_checkpoint};
pub(crate) use leases::check_lease;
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
            schema::initialize_existing_placement(&mut connection, placement.as_deref())?;
        } else if writable {
            schema::initialize_writable_schema(
                &mut connection,
                &effective,
                admission.as_deref(),
                placement.as_deref(),
            )?;
        } else {
            schema::verify_readonly_schema(&connection, admission.is_some())?;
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
                    schema::initialize_retention_temp(&db, !location.writable)?;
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
mod tests;
