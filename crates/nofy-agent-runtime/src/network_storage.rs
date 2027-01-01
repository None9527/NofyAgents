//! PostgreSQL/MySQL native RuntimeAuthority. Host assembly remains gated on
//! matching admission, maintenance and the full backend acceptance suite.
use crate::{Checkpoint, Checkpointer, Error, lease::Lease};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use sqlx::{AnyPool, Row, any::AnyPoolOptions};
use std::time::Duration;
mod abandonment;
mod admission;
mod approval;
mod budget;
mod events;
mod execution;
mod history_catalog;
mod hook;
mod inventory;
mod mailbox;
mod managed;
mod media_handoff;
mod media_read;
mod media_stage;
mod observe;
mod queries;
mod recovery;
mod retention;
mod scheduler;
mod schema;
mod session;
#[cfg(test)]
mod test_fixture;
mod transaction;
mod work;
pub use admission::NativeRetirementToken;
pub use scheduler::NativeScheduler;
pub(crate) use transaction::NativeTransaction;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetworkDialect {
    Postgres,
    MySql,
}
impl NetworkDialect {
    fn from_url(url: &str) -> Result<Self, Error> {
        if url.starts_with("postgres://") || url.starts_with("postgresql://") {
            Ok(Self::Postgres)
        } else if url.starts_with("mysql://") {
            Ok(Self::MySql)
        } else {
            Err(invalid("requires a PostgreSQL or MySQL URL"))
        }
    }

    fn choose(self, postgres: &'static str, mysql: &'static str) -> &'static str {
        match self {
            Self::Postgres => postgres,
            Self::MySql => mysql,
        }
    }
}

pub(crate) fn invalid(message: &str) -> Error {
    Error::Checkpoint(format!("network runtime: {message}"))
}

/// Never echo DSNs, SQL values, credential-bearing driver messages or source material.
pub(crate) fn db_error(error: sqlx::Error) -> Error {
    classify_db_error(error, crate::StoragePhase::Operation)
}

pub(crate) fn commit_error(error: sqlx::Error) -> Error {
    classify_db_error(error, crate::StoragePhase::Commit)
}

fn database_connection_failure(code: &str) -> bool {
    code.starts_with("08") || matches!(code, "57P01" | "57P02" | "57P03")
}

fn classify_db_error(error: sqlx::Error, phase: crate::StoragePhase) -> Error {
    use crate::StorageFailureKind::{Busy, CommitUnknown, Fault, Unavailable};
    let (mut kind, detail) = match &error {
        sqlx::Error::Database(e) => {
            let code = e.code();
            let mysql = e
                .try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>()
                .map(|e| e.number());
            // Serialization failure / deadlock / lock timeout from a server is
            // an explicit negative response, not a missing COMMIT acknowledgement.
            let kind = if matches!(code.as_deref(), Some("40001" | "40P01" | "55P03"))
                || matches!(mysql, Some(1205 | 1213))
            {
                Busy
            } else if code.as_deref().is_some_and(database_connection_failure) {
                Unavailable
            } else {
                Fault
            };
            let detail = if let Some(number) = mysql {
                format!(
                    "database code {} ({number})",
                    code.as_deref().unwrap_or("unknown")
                )
            } else {
                format!("database code {}", code.as_deref().unwrap_or("unknown"))
            };
            (kind, detail)
        }
        sqlx::Error::PoolTimedOut => (Busy, "pool timeout".into()),
        sqlx::Error::PoolClosed => (Unavailable, "pool closed".into()),
        sqlx::Error::Io(_) => (Unavailable, "connection I/O".into()),
        sqlx::Error::Configuration(_) => (Fault, "connection configuration".into()),
        sqlx::Error::Tls(_) => (Unavailable, "TLS operation failed".into()),
        sqlx::Error::Protocol(_) => (Fault, "database protocol error".into()),
        sqlx::Error::ColumnNotFound(_) => (Fault, "expected database column missing".into()),
        sqlx::Error::ColumnIndexOutOfBounds { .. } => {
            (Fault, "database column index out of bounds".into())
        }
        sqlx::Error::TypeNotFound { .. } => (Fault, "database type missing".into()),
        sqlx::Error::ColumnDecode { .. } => (Fault, "database column decode failed".into()),
        sqlx::Error::Decode(_) => (Fault, "database value decode failed".into()),
        sqlx::Error::Encode(_) => (Fault, "database value encode failed".into()),
        sqlx::Error::AnyDriverError(_) => (Fault, "database driver mapping failed".into()),
        sqlx::Error::RowNotFound => (Fault, "expected database row missing".into()),
        _ => (Fault, "database operation failed".into()),
    };
    // After the COMMIT was attempted, a lost connection or protocol
    // response does not prove that the database rejected the write.
    if phase == crate::StoragePhase::Commit
        && (matches!(
            &error,
            sqlx::Error::Io(_) | sqlx::Error::Tls(_) | sqlx::Error::Protocol(_)
        ) || matches!(&error, sqlx::Error::Database(e) if e.code().as_deref().is_some_and(database_connection_failure)))
    {
        kind = CommitUnknown;
    }
    let mut fault = crate::StorageFailure::new(kind, phase, "network", detail);
    if let sqlx::Error::Database(e) = &error {
        if let Some(mysql) = e.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>() {
            fault = fault.with_native_code(mysql.number().to_string());
        } else if let Some(code) = e.code() {
            fault = fault.with_native_code(code.into_owned());
        }
    }
    fault.into()
}

pub(crate) fn fence_lost(message: &'static str) -> Error {
    crate::StorageFailure::new(
        crate::StorageFailureKind::FenceLost,
        crate::StoragePhase::Operation,
        "network",
        message,
    )
    .into()
}
pub(crate) fn session_conflict(message: &'static str) -> Error {
    crate::StorageFailure::new(
        crate::StorageFailureKind::Conflict,
        crate::StoragePhase::Operation,
        "network",
        message,
    )
    .into()
}

pub(crate) fn encode<T: Serialize>(value: &T) -> Result<String, Error> {
    serde_json::to_string(value).map_err(|_| {
        crate::StorageFailure::new(
            crate::StorageFailureKind::Fault,
            crate::StoragePhase::Operation,
            "network",
            "encode durable data",
        )
        .into()
    })
}
pub(crate) fn decode<T: DeserializeOwned>(payload: &str) -> Result<T, Error> {
    serde_json::from_str(payload).map_err(|_| {
        crate::StorageFailure::new(
            crate::StorageFailureKind::Fault,
            crate::StoragePhase::Operation,
            "network",
            "invalid durable data",
        )
        .into()
    })
}
pub(crate) fn digest_key(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}
fn expiry(now: i64, ttl: Duration) -> Result<i64, Error> {
    let ttl = i64::try_from(ttl.as_millis()).map_err(|_| invalid("lease TTL overflow"))?;
    if ttl <= 0 {
        return Err(invalid("positive lease TTL required"));
    }
    now.checked_add(ttl)
        .ok_or_else(|| invalid("lease expiry overflow"))
}

/// Open only in a dedicated, explicitly selected database/schema. The durable
/// randomly issued authority ID is independent of host credentials and pool.
#[derive(Clone)]
pub struct NetworkRuntimeCore {
    pub(crate) pool: AnyPool,
    pub(crate) dialect: NetworkDialect,
    identity: String,
    managed: Option<admission::Managed>,
    scheduler: Option<Lease>,
    observer: std::sync::Arc<observe::Observer>,
    inventory_work: std::sync::Arc<tokio::sync::Semaphore>,
}

#[derive(Clone)]
pub struct NetworkFencedState {
    pub(crate) core: NetworkRuntimeCore,
    pub(crate) proof: Lease,
}

struct LeaseRow {
    key: String,
    owner: String,
    fence: i64,
    expires_ms: i64,
}

impl NetworkRuntimeCore {
    pub async fn connect(url: &str) -> Result<Self, Error> {
        Self::open(url, None, None).await
    }

    /// Bind a fresh native runtime to one durable deployment and the exact
    /// commit admission policy. Reconnecting requires the same identities.
    pub async fn connect_managed(
        url: &str,
        deployment: String,
        policy: std::sync::Arc<dyn crate::admission::CommitAdmission>,
    ) -> Result<Self, Error> {
        let managed = admission::Managed::new(deployment, policy)?;
        Self::open(url, Some(managed), None).await
    }

    /// Reopen only the previously selected authority. An unavailable/missing
    /// database must not create a replacement runtime on this path.
    pub async fn reopen_managed(
        url: &str,
        deployment: String,
        policy: std::sync::Arc<dyn crate::admission::CommitAdmission>,
        expected: &str,
    ) -> Result<Self, Error> {
        let managed = admission::Managed::new(deployment, policy)?;
        Self::open(url, Some(managed), Some(expected)).await
    }
    async fn open(
        url: &str,
        managed: Option<admission::Managed>,
        expected: Option<&str>,
    ) -> Result<Self, Error> {
        let dialect = NetworkDialect::from_url(url)?;
        sqlx::any::install_default_drivers();
        let pool = AnyPoolOptions::new()
            .max_connections(8)
            .acquire_timeout(Duration::from_secs(10))
            .after_connect(move |connection, _metadata| {
                Box::pin(async move {
                    // Producer lookup may precede the thread lock. Its later
                    // reads must observe committed state after that lock.
                    let stmt = dialect.choose(
                        "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED",
                        "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED",
                    );
                    sqlx::query(stmt).execute(connection).await?;
                    Ok(())
                })
            })
            .connect(url)
            .await
            .map_err(db_error)?;
        let mut core = Self {
            pool,
            dialect,
            identity: String::new(),
            managed,
            scheduler: None,
            observer: std::sync::Arc::new(observe::Observer::new()),
            inventory_work: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
        };
        core.initialize(expected).await?;
        core.bind_admission().await?;
        core.ensure_media_schema().await?;
        core.ensure_history_schema().await?;
        Ok(core)
    }

    pub fn authority_identity(&self) -> &str {
        &self.identity
    }
    pub fn network_dialect(&self) -> NetworkDialect {
        self.dialect
    }

    pub(crate) fn query(&self, pg: &'static str, mysql: &'static str) -> &'static str {
        self.dialect.choose(pg, mysql)
    }

    async fn initialize(&mut self, expected: Option<&str>) -> Result<(), Error> {
        let ddl: &[&str] = match self.dialect {
            NetworkDialect::Postgres => &[
                "CREATE TABLE IF NOT EXISTS nofy_runtime_authority_v1 (slot BIGINT PRIMARY KEY, version BIGINT NOT NULL, identity VARCHAR(36) NOT NULL)",
                "CREATE TABLE IF NOT EXISTS nofy_runtime_leases_v1 (key_hash VARCHAR(64) PRIMARY KEY, original_key TEXT NOT NULL, owner TEXT NOT NULL, fence BIGINT NOT NULL, expires_ms BIGINT NOT NULL)",
                "CREATE TABLE IF NOT EXISTS nofy_runtime_checkpoints_v1 (key_hash VARCHAR(64) PRIMARY KEY, original_key TEXT NOT NULL, revision BIGINT NOT NULL, payload TEXT NOT NULL)",
                "CREATE TABLE IF NOT EXISTS nofy_runtime_budget_roots_v1 (key_hash VARCHAR(64) PRIMARY KEY, original_key TEXT NOT NULL, payload TEXT NOT NULL, event_cursor BIGINT NOT NULL)",
                "CREATE TABLE IF NOT EXISTS nofy_runtime_budget_operations_v1 (root_hash VARCHAR(64) NOT NULL REFERENCES nofy_runtime_budget_roots_v1(key_hash), operation_hash VARCHAR(64) NOT NULL, original_id TEXT NOT NULL, payload TEXT NOT NULL, PRIMARY KEY(root_hash,operation_hash))",
                "CREATE TABLE IF NOT EXISTS nofy_runtime_budget_events_v1 (root_hash VARCHAR(64) NOT NULL REFERENCES nofy_runtime_budget_roots_v1(key_hash), event_seq BIGINT NOT NULL, payload TEXT NOT NULL, PRIMARY KEY(root_hash,event_seq))",
            ],
            NetworkDialect::MySql => &[
                "CREATE TABLE IF NOT EXISTS nofy_runtime_authority_v1 (slot BIGINT PRIMARY KEY, version BIGINT NOT NULL, identity VARCHAR(36) CHARACTER SET ascii COLLATE ascii_bin NOT NULL) ENGINE=InnoDB",
                "CREATE TABLE IF NOT EXISTS nofy_runtime_leases_v1 (key_hash VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin PRIMARY KEY, original_key LONGTEXT CHARACTER SET utf8mb4 NOT NULL, owner LONGTEXT CHARACTER SET utf8mb4 NOT NULL, fence BIGINT NOT NULL, expires_ms BIGINT NOT NULL) ENGINE=InnoDB",
                "CREATE TABLE IF NOT EXISTS nofy_runtime_checkpoints_v1 (key_hash VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin PRIMARY KEY, original_key LONGTEXT CHARACTER SET utf8mb4 NOT NULL, revision BIGINT NOT NULL, payload LONGTEXT CHARACTER SET utf8mb4 NOT NULL) ENGINE=InnoDB",
                "CREATE TABLE IF NOT EXISTS nofy_runtime_budget_roots_v1 (key_hash VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin PRIMARY KEY, original_key LONGTEXT CHARACTER SET utf8mb4 NOT NULL, payload LONGTEXT CHARACTER SET utf8mb4 NOT NULL, event_cursor BIGINT NOT NULL) ENGINE=InnoDB",
                "CREATE TABLE IF NOT EXISTS nofy_runtime_budget_operations_v1 (root_hash VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin NOT NULL, operation_hash VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin NOT NULL, original_id LONGTEXT CHARACTER SET utf8mb4 NOT NULL, payload LONGTEXT CHARACTER SET utf8mb4 NOT NULL, PRIMARY KEY(root_hash,operation_hash), FOREIGN KEY(root_hash) REFERENCES nofy_runtime_budget_roots_v1(key_hash)) ENGINE=InnoDB",
                "CREATE TABLE IF NOT EXISTS nofy_runtime_budget_events_v1 (root_hash VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin NOT NULL, event_seq BIGINT NOT NULL, payload LONGTEXT CHARACTER SET utf8mb4 NOT NULL, PRIMARY KEY(root_hash,event_seq), FOREIGN KEY(root_hash) REFERENCES nofy_runtime_budget_roots_v1(key_hash)) ENGINE=InnoDB",
            ],
        };
        // The marker is initialized last. A persisted marker with missing
        // tables is not an empty database and must never be silently rebuilt.
        let (meta_ddl, domain_ddl) = ddl
            .split_first()
            .ok_or_else(|| invalid("missing schema definition"))?;
        if expected.is_none() {
            sqlx::query(*meta_ddl)
                .execute(&self.pool)
                .await
                .map_err(db_error)?;
        }
        let marker =
            sqlx::query("SELECT version,identity FROM nofy_runtime_authority_v1 WHERE slot=1")
                .fetch_optional(&self.pool)
                .await
                .map_err(db_error)?;
        if let Some(marker) = marker {
            self.identity = self.decode_identity(&marker)?;
            if expected.is_some_and(|id| id != self.identity) {
                return Err(invalid("selected runtime authority changed"));
            }
            for stmt in [
                "SELECT key_hash FROM nofy_runtime_leases_v1 LIMIT 0",
                "SELECT key_hash FROM nofy_runtime_checkpoints_v1 LIMIT 0",
                "SELECT key_hash FROM nofy_runtime_budget_roots_v1 LIMIT 0",
                "SELECT root_hash FROM nofy_runtime_budget_operations_v1 LIMIT 0",
                "SELECT root_hash FROM nofy_runtime_budget_events_v1 LIMIT 0",
            ]
            .into_iter()
            .chain(schema::PROBE_EMPTY.iter().copied())
            {
                sqlx::query(stmt)
                    .execute(&self.pool)
                    .await
                    .map_err(db_error)?;
            }
            return Ok(());
        }
        if expected.is_some() {
            return Err(invalid("previous runtime authority is missing"));
        }
        let execution_ddl = match self.dialect {
            NetworkDialect::Postgres => schema::PG,
            NetworkDialect::MySql => schema::MYSQL,
        };
        for stmt in domain_ddl.iter().chain(execution_ddl) {
            sqlx::query(*stmt)
                .execute(&self.pool)
                .await
                .map_err(db_error)?;
        }
        for stmt in [
            "SELECT key_hash FROM nofy_runtime_leases_v1 LIMIT 1",
            "SELECT key_hash FROM nofy_runtime_checkpoints_v1 LIMIT 1",
            "SELECT key_hash FROM nofy_runtime_budget_roots_v1 LIMIT 1",
            "SELECT root_hash FROM nofy_runtime_budget_operations_v1 LIMIT 1",
            "SELECT root_hash FROM nofy_runtime_budget_events_v1 LIMIT 1",
        ]
        .into_iter()
        .chain(schema::PROBE_POPULATED.iter().copied())
        {
            if sqlx::query(stmt)
                .fetch_optional(&self.pool)
                .await
                .map_err(db_error)?
                .is_some()
                && sqlx::query(
                    "SELECT version,identity FROM nofy_runtime_authority_v1 WHERE slot=1",
                )
                .fetch_optional(&self.pool)
                .await
                .map_err(db_error)?
                .is_none()
            {
                return Err(invalid(
                    "runtime authority marker missing from populated storage",
                ));
            }
        }
        let init = self.query(
            "INSERT INTO nofy_runtime_authority_v1(slot,version,identity) VALUES(1,1,$1) ON CONFLICT(slot) DO NOTHING",
            "INSERT INTO nofy_runtime_authority_v1(slot,version,identity) VALUES(1,1,?) ON DUPLICATE KEY UPDATE slot=slot",
        );
        sqlx::query(init)
            .bind(uuid::Uuid::new_v4().to_string())
            .execute(&self.pool)
            .await
            .map_err(db_error)?;
        let row =
            sqlx::query("SELECT version,identity FROM nofy_runtime_authority_v1 WHERE slot=1")
                .fetch_one(&self.pool)
                .await
                .map_err(db_error)?;
        self.identity = self.decode_identity(&row)?;
        Ok(())
    }

    fn decode_identity(&self, row: &sqlx::any::AnyRow) -> Result<String, Error> {
        let version: i64 = row.try_get("version").map_err(db_error)?;
        let id: String = row.try_get("identity").map_err(db_error)?;
        if !matches!(version, 1..=6) || uuid::Uuid::parse_str(&id).is_err() {
            return Err(invalid("unsupported or invalid authority identity"));
        }
        Ok(format!(
            "nofy-runtime/{}/{}",
            match self.dialect {
                NetworkDialect::Postgres => "postgres",
                NetworkDialect::MySql => "mysql",
            },
            id
        ))
    }

    /// Metadata is shared-locked for the lifetime of a native transaction.
    /// All lease/checkpoint commands use this path, including dedicated reads.
    pub(crate) async fn begin(&self) -> Result<NativeTransaction<'_>, Error> {
        self.begin_authority(false).await
    }

    async fn begin_authority(&self, exclusive: bool) -> Result<NativeTransaction<'_>, Error> {
        let mut tx = self.pool.begin().await.map_err(db_error)?;
        // The maintenance cut locks the authority exclusively before any
        // domain reads. It never upgrades a shared transaction's lock.
        let stmt = if exclusive {
            "SELECT version,identity FROM nofy_runtime_authority_v1 WHERE slot=1 FOR UPDATE"
        } else {
            "SELECT version,identity FROM nofy_runtime_authority_v1 WHERE slot=1 FOR SHARE"
        };
        let row = sqlx::query(stmt)
            .fetch_one(&mut *tx)
            .await
            .map_err(db_error)?;
        let version: i64 = row.try_get("version").map_err(db_error)?;
        if self.decode_identity(&row)? != self.identity || !matches!(version, 5 | 6) {
            return Err(invalid("authority identity/schema changed"));
        }
        self.check_binding(&mut tx).await?;
        self.check_scheduler(&mut tx, true).await?;
        Ok(NativeTransaction::new(self, tx, version))
    }

    pub(crate) async fn now(&self, tx: &mut NativeTransaction<'_>) -> Result<i64, Error> {
        let stmt = self.query(
            "SELECT CAST(FLOOR(EXTRACT(EPOCH FROM clock_timestamp())*1000) AS BIGINT) AS now_ms",
            "SELECT CAST(FLOOR(UNIX_TIMESTAMP(CURRENT_TIMESTAMP(3))*1000) AS SIGNED) AS now_ms",
        );
        let value: i64 = sqlx::query_scalar(stmt)
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
        if value < 0 {
            return Err(invalid("invalid database clock"));
        }
        Ok(value)
    }

    async fn lock_lease(
        &self,
        tx: &mut NativeTransaction<'_>,
        key: &str,
    ) -> Result<Option<LeaseRow>, Error> {
        let stmt = self.query(
            "SELECT original_key,owner,fence,expires_ms FROM nofy_runtime_leases_v1 WHERE key_hash=$1 FOR UPDATE",
            "SELECT original_key,owner,fence,expires_ms FROM nofy_runtime_leases_v1 WHERE key_hash=? FOR UPDATE",
        );
        let row = sqlx::query(stmt)
            .bind(digest_key(key))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        row.map(|row| {
            let row = LeaseRow {
                key: row.try_get("original_key").map_err(db_error)?,
                owner: row.try_get("owner").map_err(db_error)?,
                fence: row.try_get("fence").map_err(db_error)?,
                expires_ms: row.try_get("expires_ms").map_err(db_error)?,
            };
            if row.key != key || row.fence < 0 || row.expires_ms < 0 {
                return Err(invalid("lease key or metadata changed"));
            }
            Ok(row)
        })
        .transpose()
    }

    pub(crate) async fn check_lease(
        &self,
        tx: &mut NativeTransaction<'_>,
        proof: &Lease,
    ) -> Result<(), Error> {
        if proof.authority() != self.identity {
            return Err(invalid("lease belongs to a different storage authority"));
        }
        if self.managed.is_some() && self.scheduler.is_none() && proof.key() != scheduler::KEY {
            return Err(invalid("managed execution requires an active scheduler"));
        }
        let row = self
            .lock_lease(tx, proof.key())
            .await?
            .ok_or_else(|| fence_lost("lease fence lost or expired"))?;
        if row.owner != proof.owner()
            || row.fence != proof.fence()
            || row.expires_ms <= self.now(tx).await?
        {
            return Err(fence_lost("lease fence lost or expired"));
        }
        tx.record_proof(proof);
        Ok(())
    }

    pub async fn acquire_lease(
        &self,
        key: String,
        owner: String,
        ttl: Duration,
    ) -> Result<Lease, Error> {
        if key == scheduler::KEY || self.managed.is_some() && self.scheduler.is_none() {
            return Err(invalid("managed execution requires an active scheduler"));
        }
        self.acquire_lease_inner(key, owner, ttl).await
    }
    async fn acquire_lease_inner(
        &self,
        key: String,
        owner: String,
        ttl: Duration,
    ) -> Result<Lease, Error> {
        if key.is_empty() || owner.is_empty() {
            return Err(invalid("lease key/owner required"));
        }
        expiry(0, ttl)?;
        let mut tx = self.begin().await?;
        let insert = self.query(
            "INSERT INTO nofy_runtime_leases_v1(key_hash,original_key,owner,fence,expires_ms) VALUES($1,$2,'',0,0) ON CONFLICT(key_hash) DO NOTHING",
            "INSERT INTO nofy_runtime_leases_v1(key_hash,original_key,owner,fence,expires_ms) VALUES(?,?,'',0,0) ON DUPLICATE KEY UPDATE key_hash=key_hash",
        );
        sqlx::query(insert)
            .bind(digest_key(&key))
            .bind(&key)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?;
        let row = self
            .lock_lease(&mut tx, &key)
            .await?
            .ok_or_else(|| invalid("lease row missing"))?;
        if row.expires_ms > self.now(&mut tx).await? {
            return Err(invalid("run already leased"));
        }
        // If this key already has an execution thread, acquiring a fresh
        // lease must also pass its ownership lock. Retention can then hold
        // that thread even when no committed lease row previously existed.
        self.lock_thread(&mut tx, &key, false).await?;
        let now = self.now(&mut tx).await?;
        if row.expires_ms > now {
            return Err(invalid("run already leased"));
        }
        let fence = row
            .fence
            .checked_add(1)
            .ok_or_else(|| invalid("lease fence exhausted"))?;
        let update = self.query(
            "UPDATE nofy_runtime_leases_v1 SET owner=$1,fence=$2,expires_ms=$3 WHERE key_hash=$4",
            "UPDATE nofy_runtime_leases_v1 SET owner=?,fence=?,expires_ms=? WHERE key_hash=?",
        );
        let changed = sqlx::query(update)
            .bind(&owner)
            .bind(fence)
            .bind(expiry(now, ttl)?)
            .bind(digest_key(&key))
            .execute(&mut *tx)
            .await
            .map_err(db_error)?
            .rows_affected();
        if changed != 1 {
            return Err(invalid("lease acquisition changed"));
        }
        let proof = Lease::issued(self.identity.clone(), key, owner, fence)?;
        self.check_lease(&mut tx, &proof).await?;
        tx.commit().await?;
        Ok(proof)
    }

    pub async fn renew_lease(&self, proof: &Lease, ttl: Duration) -> Result<(), Error> {
        expiry(0, ttl)?;
        let mut tx = self.begin().await?;
        self.check_lease(&mut tx, proof).await?;
        let expires = expiry(self.now(&mut tx).await?, ttl)?;
        let update = self.query(
            "UPDATE nofy_runtime_leases_v1 SET expires_ms=$1 WHERE key_hash=$2 AND expires_ms>CAST(FLOOR(EXTRACT(EPOCH FROM clock_timestamp())*1000) AS BIGINT)",
            "UPDATE nofy_runtime_leases_v1 SET expires_ms=? WHERE key_hash=? AND expires_ms>CAST(FLOOR(UNIX_TIMESTAMP(CURRENT_TIMESTAMP(3))*1000) AS SIGNED)",
        );
        // Same-millisecond refresh can be a no-op on MySQL. The locked row,
        // validated immediately before and after, is the authoritative proof.
        sqlx::query(update)
            .bind(expires)
            .bind(digest_key(proof.key()))
            .execute(&mut *tx)
            .await
            .map_err(db_error)?;
        self.check_lease(&mut tx, proof).await?;
        tx.commit().await
    }

    pub async fn release_lease(&self, proof: &Lease) -> Result<(), Error> {
        if self.managed.is_some() && self.scheduler.is_none() && proof.key() != scheduler::KEY {
            return Err(invalid("managed execution requires an active scheduler"));
        }
        if proof.authority() != self.identity {
            return Err(invalid("lease belongs to a different storage authority"));
        }
        let mut tx = self.begin().await?;
        let row = self
            .lock_lease(&mut tx, proof.key())
            .await?
            .ok_or_else(|| fence_lost("lease fence lost"))?;
        if row.owner != proof.owner() || row.fence != proof.fence() {
            return Err(fence_lost("lease fence lost"));
        }
        let update = self.query(
            "UPDATE nofy_runtime_leases_v1 SET expires_ms=0 WHERE key_hash=$1",
            "UPDATE nofy_runtime_leases_v1 SET expires_ms=0 WHERE key_hash=?",
        );
        sqlx::query(update)
            .bind(digest_key(proof.key()))
            .execute(&mut *tx)
            .await
            .map_err(db_error)?;
        tx.commit().await
    }

    pub fn fenced_state(&self, proof: &Lease) -> Result<NetworkFencedState, Error> {
        if proof.authority() != self.identity {
            return Err(invalid("lease belongs to a different storage authority"));
        }
        Ok(NetworkFencedState {
            core: self.clone(),
            proof: proof.clone(),
        })
    }

    pub(crate) async fn load_checkpoint(
        &self,
        tx: &mut NativeTransaction<'_>,
        key: &str,
        locked: bool,
    ) -> Result<Option<Checkpoint>, Error> {
        use crate::context_policy::{history_segments, storage};
        let Some((revision, payload)) = self.load_checkpoint_payload(tx, key, locked).await? else {
            return Ok(None);
        };
        let root = history_segments::Root::parse(&payload)?;
        if i64::try_from(root.checkpoint.revision).ok() != Some(revision)
            || (revision == 0
                && (root.checkpoint.version != 1
                    || root.checkpoint.state.has_pending_work()
                    || root.checkpoint.state.execution_run_id.is_some()
                    || root.checkpoint.state.input_progress.initial.is_some()))
        {
            return Err(invalid("checkpoint key or revision metadata mismatch"));
        }
        if let Some(head) = root.history_head.clone() {
            let prefix = self
                .load_history_prefix(tx, key, &root.checkpoint.composition, head, locked)
                .await?;
            return Ok(Some(root.restore(prefix)?));
        }
        if let Some(head) = root.history_catalog_head.as_ref() {
            let mut read = self
                .verify_history_root_with_lock(
                    tx,
                    key,
                    root.checkpoint.revision,
                    &root.checkpoint.composition,
                    head,
                    locked,
                )
                .await?;
            let (messages, _) = read.range(0, head.visible_end()).await?;
            return Ok(Some(root.restore_catalog(messages)?));
        }
        let mut checkpoint = root.checkpoint;
        let mut proofs = Vec::new();
        for (source, archive_key) in storage::sources(key, &checkpoint)? {
            let archive = self
                .load_checkpoint_raw(tx, &archive_key, locked)
                .await?
                .ok_or_else(|| invalid("context source archive missing"))?;
            proofs.push(storage::restore_source(
                key,
                &mut checkpoint,
                &source,
                archive,
            )?);
        }
        Ok(Some(storage::finish_restore(checkpoint, proofs)?))
    }

    async fn load_history_prefix(
        &self,
        tx: &mut NativeTransaction<'_>,
        key: &str,
        composition: &str,
        head: crate::context_policy::history_segments::Head,
        locked: bool,
    ) -> Result<crate::context_policy::history_segments::VerifiedPrefix, Error> {
        use crate::context_policy::history_segments::Chain;
        let mut chain = Chain::new(head);
        while let Some(next) = chain.next() {
            let (revision, payload) = self
                .load_checkpoint_payload(tx, &next.key(key, composition), locked)
                .await?
                .ok_or_else(|| invalid("history segment missing"))?;
            let revision =
                u64::try_from(revision).map_err(|_| invalid("history segment revision changed"))?;
            chain.accept(key, composition, revision, &payload)?;
        }
        chain.finish()
    }

    async fn load_checkpoint_raw(
        &self,
        tx: &mut NativeTransaction<'_>,
        key: &str,
        locked: bool,
    ) -> Result<Option<Checkpoint>, Error> {
        self.load_checkpoint_payload(tx, key, locked)
            .await?
            .map(|(revision, payload)| {
                let cp: Checkpoint = decode(&payload)?;
                if i64::try_from(cp.revision).ok() != Some(revision)
                    || (revision == 0
                        && (cp.version != 1
                            || cp.state.has_pending_work()
                            || cp.state.execution_run_id.is_some()
                            || cp.state.input_progress.initial.is_some()))
                {
                    return Err(invalid("checkpoint key or revision metadata mismatch"));
                }
                Ok(cp)
            })
            .transpose()
    }

    async fn load_checkpoint_payload(
        &self,
        tx: &mut NativeTransaction<'_>,
        key: &str,
        locked: bool,
    ) -> Result<Option<(i64, String)>, Error> {
        let stmt = match (self.dialect, locked) {
            (NetworkDialect::Postgres, true) => {
                "SELECT original_key,revision,payload FROM nofy_runtime_checkpoints_v1 WHERE key_hash=$1 FOR UPDATE"
            }
            (NetworkDialect::MySql, true) => {
                "SELECT original_key,revision,payload FROM nofy_runtime_checkpoints_v1 WHERE key_hash=? FOR UPDATE"
            }
            (NetworkDialect::Postgres, false) => {
                "SELECT original_key,revision,payload FROM nofy_runtime_checkpoints_v1 WHERE key_hash=$1"
            }
            (NetworkDialect::MySql, false) => {
                "SELECT original_key,revision,payload FROM nofy_runtime_checkpoints_v1 WHERE key_hash=?"
            }
        };
        let row = sqlx::query(stmt)
            .bind(digest_key(key))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        row.map(|row| {
            let original: String = row.try_get("original_key").map_err(db_error)?;
            let revision: i64 = row.try_get("revision").map_err(db_error)?;
            let payload: String = row.try_get("payload").map_err(db_error)?;
            if original != key || revision < 0 {
                return Err(invalid("checkpoint key or revision metadata mismatch"));
            }
            Ok((revision, payload))
        })
        .transpose()
    }

    pub(crate) async fn save_checkpoint(
        &self,
        tx: &mut NativeTransaction<'_>,
        key: &str,
        expected: Option<u64>,
        cp: Checkpoint,
    ) -> Result<(), Error> {
        self.save_checkpoint_full(tx, key, expected, cp, None)
            .await
            .map(|_| ())
    }
    async fn save_checkpoint_full(
        &self,
        tx: &mut NativeTransaction<'_>,
        key: &str,
        expected: Option<u64>,
        cp: Checkpoint,
        epoch: Option<crate::state::CheckpointEpoch>,
    ) -> Result<Option<crate::context_policy::history_segments::NativeHistorySeal>, Error> {
        use crate::context_policy::history_segments::{self, Root};
        if key.starts_with("history-segment-v1:") {
            return Err(invalid("immutable history segment address is reserved"));
        }
        let mut old_catalog = None;
        let previous = if let Some(expected) = expected {
            let (rev, payload) = self
                .load_checkpoint_payload(tx, key, true)
                .await?
                .ok_or_else(|| invalid("concurrent thread update"))?;
            let root = Root::parse(&payload)?;
            if u64::try_from(rev).ok() != Some(expected) || root.checkpoint.revision != expected {
                return Err(invalid("concurrent history root update"));
            }
            if let Some(head) = root.history_catalog_head {
                let mut read = self
                    .verify_history_root_with_lock(
                        tx,
                        key,
                        expected,
                        &root.checkpoint.composition,
                        &head,
                        true,
                    )
                    .await?;
                let messages = read.range(0, head.visible_end()).await?.0;
                old_catalog = Some(expected);
                Some((Some(head), messages))
            } else if let Some(head) = root.history_head {
                self.history_require_no_root(tx, key).await?;
                let prefix = self
                    .load_history_prefix(tx, key, &root.checkpoint.composition, head, true)
                    .await?;
                Some((None, prefix.messages))
            } else {
                self.history_require_no_root(tx, key).await?;
                None
            }
        } else {
            self.history_require_no_root(tx, key).await?;
            None
        };
        let plan = history_segments::plan_catalog(key, cp, previous)?;
        self.save_catalog_plan(tx, key, expected, old_catalog, plan, epoch)
            .await
    }

    async fn save_catalog_plan(
        &self,
        tx: &mut NativeTransaction<'_>,
        key: &str,
        expected: Option<u64>,
        old_catalog: Option<u64>,
        mut plan: crate::context_policy::history_segments::CatalogPlan,
        epoch: Option<crate::state::CheckpointEpoch>,
    ) -> Result<Option<crate::context_policy::history_segments::NativeHistorySeal>, Error> {
        use crate::context_policy::storage;
        self.guard_reclaimed_history(tx, &plan).await?;
        if let Some(mut head) = plan.root.history_catalog_head.clone() {
            for chunk in std::mem::take(&mut plan.chunks) {
                let proofs = plan.chunk_proofs(head.visible_end(), chunk.len())?;
                head = self.history_append(tx, &head, &chunk, proofs).await?;
            }
            plan.finish(head.clone())?;
            let payload = encode(&plan.root)?;
            let receipt = epoch.and_then(|epoch| plan.seal(key, epoch, &payload));
            let revision = plan.root.checkpoint.revision;
            let composition = plan.root.checkpoint.composition.clone();
            self.save_checkpoint_encoded(tx, key, expected, plan.root.checkpoint, payload)
                .await?;
            self.history_publish_root(tx, key, old_catalog, revision, &composition, &head)
                .await?;
            Ok(receipt)
        } else {
            let (encoded, archives) = storage::pack(key, plan.root.checkpoint)?;
            for (archive_key, archive) in archives {
                self.insert_immutable_checkpoint(tx, &archive_key, archive, None)
                    .await?;
            }
            self.save_checkpoint_raw(tx, key, expected, encoded).await?;
            if let Some(old) = old_catalog {
                self.history_remove_root(tx, key, old).await?;
            }
            Ok(None)
        }
    }

    async fn save_checkpoint_delta(
        &self,
        tx: &mut NativeTransaction<'_>,
        key: &str,
        expected: Option<u64>,
        epoch: crate::state::CheckpointEpoch,
        seal: crate::context_policy::history_segments::NativeHistorySeal,
        plan: crate::context_policy::history_segments::CatalogPlan,
    ) -> Result<Option<crate::context_policy::history_segments::NativeHistorySeal>, Error> {
        use crate::context_policy::history_segments::Root;
        if key.starts_with("history-segment-v1:") {
            return Err(invalid("immutable history segment address is reserved"));
        }
        seal.validate_binding(key, expected, &plan.root.checkpoint.composition, &epoch)?;
        let (old, payload) = self
            .load_checkpoint_payload(tx, key, true)
            .await?
            .ok_or_else(|| invalid("native history root missing"))?;
        let old = u64::try_from(old).map_err(|_| invalid("negative native history revision"))?;
        let root = Root::parse(&payload)?;
        seal.validate_root(&root, old)?;
        self.verify_history_root_with_lock(
            tx,
            key,
            old,
            &root.checkpoint.composition,
            seal.catalog_head(),
            true,
        )
        .await?;
        self.save_catalog_plan(tx, key, expected, Some(old), plan, Some(epoch))
            .await
    }

    async fn insert_immutable_checkpoint(
        &self,
        tx: &mut NativeTransaction<'_>,
        key: &str,
        archive: Checkpoint,
        exact_payload: Option<String>,
    ) -> Result<(), Error> {
        use crate::context_policy::storage;
        if let Some((revision, payload)) = self.load_checkpoint_payload(tx, key, true).await? {
            let revision = u64::try_from(revision)
                .map_err(|_| invalid("checkpoint revision metadata mismatch"))?;
            let exact = exact_payload.is_some();
            let expected = match exact_payload {
                Some(payload) => payload,
                None => encode(&archive)?,
            };
            if exact {
                if revision != archive.revision || payload != expected {
                    return Err(invalid("immutable history segment changed"));
                }
            } else {
                storage::verify_immutable_payload(revision, &payload, &archive, &expected)?;
            }
        } else if let Some(payload) = exact_payload {
            self.save_checkpoint_encoded(tx, key, None, archive, payload)
                .await?;
        } else {
            self.save_checkpoint_raw(tx, key, None, archive).await?;
        }
        Ok(())
    }

    async fn save_checkpoint_raw(
        &self,
        tx: &mut NativeTransaction<'_>,
        key: &str,
        expected: Option<u64>,
        cp: Checkpoint,
    ) -> Result<(), Error> {
        let payload = encode(&cp)?;
        self.save_checkpoint_encoded(tx, key, expected, cp, payload)
            .await
    }

    async fn save_checkpoint_encoded(
        &self,
        tx: &mut NativeTransaction<'_>,
        key: &str,
        expected: Option<u64>,
        cp: Checkpoint,
        payload: String,
    ) -> Result<(), Error> {
        let revision = expected
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| invalid("checkpoint revision exhausted"))?;
        if cp.revision != revision {
            return Err(invalid("checkpoint revision must advance exactly once"));
        }
        let next = i64::try_from(revision)
            .map_err(|_| invalid("checkpoint revision exceeds durable range"))?;
        let hash = digest_key(key);
        if let Some(expected) = expected {
            let existing = self.load_checkpoint_raw(tx, key, true).await?;
            if existing.as_ref().map(|p| p.revision) != Some(expected) {
                return Err(invalid("concurrent thread update"));
            }
            if existing
                .as_ref()
                .is_some_and(|old| old.composition != cp.composition)
            {
                tx.stage_identity("checkpoint", key, &cp.composition, None)?;
            }
            let stmt = self.query(
                "UPDATE nofy_runtime_checkpoints_v1 SET revision=$1,payload=$2 WHERE key_hash=$3 AND revision=$4",
                "UPDATE nofy_runtime_checkpoints_v1 SET revision=?,payload=? WHERE key_hash=? AND revision=?",
            );
            let expected = i64::try_from(expected)
                .map_err(|_| invalid("checkpoint revision exceeds durable range"))?;
            let changed = sqlx::query(stmt)
                .bind(next)
                .bind(payload)
                .bind(hash)
                .bind(expected)
                .execute(&mut **tx)
                .await
                .map_err(db_error)?
                .rows_affected();
            if changed != 1 {
                return Err(invalid("concurrent thread update"));
            }
        } else {
            tx.stage_identity("checkpoint", key, &cp.composition, None)?;
            let stmt = self.query(
                "INSERT INTO nofy_runtime_checkpoints_v1(key_hash,original_key,revision,payload) VALUES($1,$2,$3,$4)",
                "INSERT INTO nofy_runtime_checkpoints_v1(key_hash,original_key,revision,payload) VALUES(?,?,?,?)",
            );
            match sqlx::query(stmt)
                .bind(hash)
                .bind(key)
                .bind(next)
                .bind(payload)
                .execute(&mut **tx)
                .await
            {
                Ok(result) if result.rows_affected() == 1 => {}
                Ok(_) => return Err(invalid("concurrent thread update")),
                Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
                    return Err(invalid("concurrent thread update"));
                }
                Err(error) => return Err(db_error(error)),
            }
        }
        Ok(())
    }

    async fn load_bound(
        &self,
        key: &str,
        proof: Option<&Lease>,
    ) -> Result<Option<Checkpoint>, Error> {
        let mut tx = self.begin().await?;
        if let Some(proof) = proof {
            self.check_lease(&mut tx, proof).await?;
        }
        let cp = self.load_checkpoint(&mut tx, key, proof.is_some()).await?;
        if let Some(proof) = proof {
            self.check_lease(&mut tx, proof).await?;
        }
        tx.commit().await?;
        Ok(cp)
    }

    async fn load_batch_bound(
        &self,
        keys: &[String],
        proof: Option<&Lease>,
    ) -> Result<Vec<Option<Checkpoint>>, Error> {
        let mut tx = self.begin().await?;
        if let Some(proof) = proof {
            self.check_lease(&mut tx, proof).await?;
        }
        let mut results = Vec::with_capacity(keys.len());
        for key in keys {
            results.push(self.load_checkpoint(&mut tx, key, proof.is_some()).await?);
        }
        if let Some(proof) = proof {
            self.check_lease(&mut tx, proof).await?;
        }
        tx.commit().await?;
        Ok(results)
    }

    async fn save_batch_bound(
        &self,
        writes: Vec<crate::state::CheckpointWrite>,
        proof: Option<&Lease>,
    ) -> Result<(), Error> {
        let writes = crate::state::prepare_checkpoint_batch(writes)?;
        let mut tx = self.begin().await?;
        if let Some(proof) = proof {
            self.check_lease(&mut tx, proof).await?;
        }
        let epoch = proof.map(Lease::checkpoint_epoch);
        for write in writes {
            self.save_checkpoint_full(
                &mut tx,
                &write.key,
                write.expected,
                write.checkpoint,
                epoch.clone(),
            )
            .await?;
        }
        if let Some(proof) = proof {
            self.check_lease(&mut tx, proof).await?;
        }
        tx.commit().await
    }

    async fn save_frozen_snapshot_batch_bound(
        &self,
        snapshot: crate::state::FrozenSnapshotWrite,
        writes: Vec<crate::state::CheckpointWrite>,
        proof: &Lease,
    ) -> Result<(), Error> {
        let writes = crate::state::prepare_checkpoint_batch(writes)?;
        let (source, _, _) = snapshot.source_binding();
        if writes
            .iter()
            .any(|row| row.key == snapshot.key || row.key == source)
        {
            return Err(invalid("frozen snapshot batch key conflicts"));
        }
        let mut tx = self.begin().await?;
        self.check_lease(&mut tx, proof).await?;
        let epoch = proof.checkpoint_epoch();
        let (source, revision, composition) = snapshot.source_binding();
        let (stored_revision, payload) = self
            .load_checkpoint_payload(&mut tx, source, true)
            .await?
            .ok_or_else(|| invalid("frozen source checkpoint missing"))?;
        let root = crate::context_policy::history_segments::Root::parse(&payload)?;
        snapshot.validate_source(
            &root,
            &payload,
            u64::try_from(stored_revision)
                .map_err(|_| invalid("invalid frozen source revision"))?,
            &epoch,
        )?;
        let head = snapshot.source.catalog_head();
        self.verify_history_root_with_lock(&mut tx, source, revision, composition, head, true)
            .await?;
        let lineage =
            crate::context_policy::history_catalog::lineage_id(&snapshot.key, 1, "frozen-task");
        let fork = self
            .history_fork(&mut tx, head, lineage, head.visible_end())
            .await?;
        let plan = snapshot.plan(root, fork)?;
        self.save_catalog_plan(&mut tx, &snapshot.key, None, None, plan, None)
            .await?;
        for write in writes {
            self.save_checkpoint_full(
                &mut tx,
                &write.key,
                write.expected,
                write.checkpoint,
                Some(epoch.clone()),
            )
            .await?;
        }
        self.check_lease(&mut tx, proof).await?;
        tx.commit().await
    }
    async fn save_bound(
        &self,
        key: &str,
        expected: Option<u64>,
        cp: Checkpoint,
        proof: Option<&Lease>,
        media: Option<crate::media::ToolMediaCommit>,
    ) -> Result<(), Error> {
        use crate::context_policy::history_segments::NativeHistoryWrite;
        self.save_bound_native(key, expected, NativeHistoryWrite::full(cp), proof, media)
            .await
            .map(|_| ())
    }
    async fn save_bound_native(
        &self,
        key: &str,
        expected: Option<u64>,
        write: crate::context_policy::history_segments::NativeHistoryWrite,
        proof: Option<&Lease>,
        media: Option<crate::media::ToolMediaCommit>,
    ) -> Result<Option<crate::context_policy::history_segments::NativeHistorySeal>, Error> {
        use crate::context_policy::history_segments::WriteMode;
        let mut tx = self.begin().await?;
        if let Some(proof) = proof {
            self.check_lease(&mut tx, proof).await?;
        }
        let epoch = proof.map(Lease::checkpoint_epoch);
        let receipt = match write.into_mode() {
            WriteMode::Full(cp) => {
                if let Some(media) = &media {
                    let proof = proof
                        .ok_or_else(|| invalid("tool media requires fenced checkpoint writer"))?;
                    self.publish_tool_media(&mut tx, proof, key, expected, &cp, media)
                        .await?;
                }
                self.save_checkpoint_full(&mut tx, key, expected, *cp, epoch)
                    .await?
            }
            WriteMode::Delta { seal, plan } => {
                if media.is_some() {
                    return Err(invalid("native history delta cannot publish tool media"));
                }
                let epoch = epoch.ok_or_else(|| {
                    invalid("native history delta requires fenced checkpoint writer")
                })?;
                self.save_checkpoint_delta(&mut tx, key, expected, epoch, seal, *plan)
                    .await?
            }
        };
        if let Some(proof) = proof {
            self.check_lease(&mut tx, proof).await?;
        }
        tx.commit().await?;
        Ok(receipt)
    }
}

#[async_trait::async_trait]
impl Checkpointer for NetworkRuntimeCore {
    fn supports_atomic_batch(&self) -> bool {
        true
    }
    async fn load_batch(&self, keys: &[String]) -> Result<Vec<Option<Checkpoint>>, Error> {
        self.load_batch_bound(keys, None).await
    }
    async fn save_batch(&self, writes: Vec<crate::state::CheckpointWrite>) -> Result<(), Error> {
        self.save_batch_bound(writes, None).await
    }
    fn is_durable(&self) -> bool {
        true
    }
    async fn load(&self, key: &str) -> Result<Option<Checkpoint>, Error> {
        self.load_bound(key, None).await
    }
    async fn save(&self, key: &str, expected: Option<u64>, cp: Checkpoint) -> Result<(), Error> {
        self.save_bound(key, expected, cp, None, None).await
    }
}
#[async_trait::async_trait]
impl Checkpointer for NetworkFencedState {
    fn supports_frozen_snapshot_batch(&self) -> bool {
        true
    }
    async fn save_frozen_snapshot_batch(
        &self,
        snapshot: crate::state::FrozenSnapshotWrite,
        writes: Vec<crate::state::CheckpointWrite>,
    ) -> Result<(), Error> {
        self.core
            .save_frozen_snapshot_batch_bound(snapshot, writes, &self.proof)
            .await
    }

    fn supports_atomic_batch(&self) -> bool {
        true
    }
    async fn load_batch(&self, keys: &[String]) -> Result<Vec<Option<Checkpoint>>, Error> {
        self.core.load_batch_bound(keys, Some(&self.proof)).await
    }
    async fn save_batch(&self, writes: Vec<crate::state::CheckpointWrite>) -> Result<(), Error> {
        self.core.save_batch_bound(writes, Some(&self.proof)).await
    }
    fn fencing_epoch(&self) -> Option<crate::state::CheckpointEpoch> {
        Some(self.proof.checkpoint_epoch())
    }
    fn is_durable(&self) -> bool {
        true
    }
    async fn load(&self, key: &str) -> Result<Option<Checkpoint>, Error> {
        self.core.load_bound(key, Some(&self.proof)).await
    }
    async fn save(&self, key: &str, expected: Option<u64>, cp: Checkpoint) -> Result<(), Error> {
        self.core
            .save_bound(key, expected, cp, Some(&self.proof), None)
            .await
    }
    async fn save_native(
        &self,
        key: &str,
        expected: Option<u64>,
        write: crate::context_policy::history_segments::NativeHistoryWrite,
    ) -> Result<Option<crate::context_policy::history_segments::NativeHistorySeal>, Error> {
        self.core
            .save_bound_native(key, expected, write, Some(&self.proof), None)
            .await
    }
    async fn save_tool_media(
        &self,
        key: &str,
        expected: Option<u64>,
        cp: Checkpoint,
        commit: crate::media::ToolMediaCommit,
    ) -> Result<(), Error> {
        self.core
            .save_bound(key, expected, cp, Some(&self.proof), Some(commit))
            .await
    }
}

#[async_trait::async_trait]
impl crate::lease::LeaseAuthority for NetworkRuntimeCore {
    type Proof = Lease;
    type State = NetworkFencedState;
    fn authority_identity(&self) -> &str {
        NetworkRuntimeCore::authority_identity(self)
    }
    async fn acquire_lease(
        &self,
        key: String,
        owner: String,
        ttl: Duration,
    ) -> Result<Lease, Error> {
        NetworkRuntimeCore::acquire_lease(self, key, owner, ttl).await
    }
    async fn renew_lease(&self, proof: &Lease, ttl: Duration) -> Result<(), Error> {
        NetworkRuntimeCore::renew_lease(self, proof, ttl).await
    }
    async fn release_lease(&self, proof: &Lease) -> Result<(), Error> {
        NetworkRuntimeCore::release_lease(self, proof).await
    }
    fn fenced_state(&self, proof: &Lease) -> Result<NetworkFencedState, Error> {
        NetworkRuntimeCore::fenced_state(self, proof)
    }
}

#[cfg(test)]
mod database_error_tests {
    use super::*;
    use crate::{StorageFailureKind as Kind, StoragePhase};
    #[test]
    fn read_disconnect_and_commit_disconnect_have_different_certainty() {
        let disconnected = || {
            sqlx::Error::Io(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "do not reveal credential fixture",
            ))
        };
        for (error, kind, phase) in [
            (
                db_error(disconnected()),
                Kind::Unavailable,
                StoragePhase::Operation,
            ),
            (
                commit_error(disconnected()),
                Kind::CommitUnknown,
                StoragePhase::Commit,
            ),
            (
                db_error(sqlx::Error::PoolTimedOut),
                Kind::Busy,
                StoragePhase::Operation,
            ),
            (
                db_error(sqlx::Error::RowNotFound),
                Kind::Fault,
                StoragePhase::Operation,
            ),
        ] {
            let Error::Storage(failure) = error else {
                panic!("not a storage failure")
            };
            assert_eq!(failure.kind, kind);
            assert_eq!(failure.phase, phase);
            assert!(!failure.to_string().contains("credential fixture"));
        }
    }
}
