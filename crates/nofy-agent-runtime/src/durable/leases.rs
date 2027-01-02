//! SQLite lease acquisition, renewal, release, and fencing verification.
use super::{GuardedCheckpointer, SqliteStore, db_error, ensure_lease_authority};
use crate::Error;
use crate::lease::{Lease, LeaseAuthority};
use rusqlite::{OptionalExtension, Transaction, params};
use std::time::Duration;

impl SqliteStore {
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
            let now = clock.now_ms();
            let expiry = expiry(now, ttl)?;
            let current: Option<(i64, i64)> = tx
                .query_row(
                    "SELECT fence,expires_ms FROM agent_runtime_leases WHERE key=?1",
                    [&key],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(db_error)?;
            if current.is_some_and(|(_, expires)| expires > now as i64) {
                return Err(Error::Checkpoint("run already leased".into()));
            }
            let fence = current
                .map_or(Some(1), |(fence, _)| fence.checked_add(1))
                .ok_or_else(|| Error::Checkpoint("lease fence exhausted".into()))?;
            tx.execute(
                "INSERT INTO agent_runtime_leases(key,owner,fence,expires_ms) VALUES(?1,?2,?3,?4)
                ON CONFLICT(key) DO UPDATE SET owner=excluded.owner,fence=excluded.fence,expires_ms=excluded.expires_ms",
                params![key, owner, fence, expiry],
            )
            .map_err(db_error)?;
            Lease::issued(authority, key, owner, fence)
        })
        .await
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
