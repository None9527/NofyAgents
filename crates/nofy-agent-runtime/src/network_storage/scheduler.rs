//! One active scheduler generation per managed native authority. Ordinary
//! authorized producers may submit/read but cannot claim an execution lease.
use super::*;
pub(super) const KEY: &str = "nofy-runtime-managed-scheduler/v1";

/// Only this handle can renew or release the scheduler generation. The
/// associated Runtime core checks its generation in each SQL transaction.
#[derive(Clone)]
pub struct NativeScheduler {
    core: NetworkRuntimeCore,
    proof: Lease,
    ttl: Duration,
}
impl NativeScheduler {
    pub async fn renew(&self) -> Result<(), Error> {
        self.core.renew_lease(&self.proof, self.ttl).await
    }
    pub async fn release(&self) -> Result<(), Error> {
        self.core.release_lease(&self.proof).await
    }
}
impl NetworkRuntimeCore {
    pub async fn activate_scheduler(
        &self,
        ttl: Duration,
    ) -> Result<(Self, NativeScheduler), Error> {
        if self.managed.is_none()
            || self.scheduler.is_some()
            || !(Duration::from_millis(100)..=Duration::from_secs(120)).contains(&ttl)
        {
            return Err(invalid("invalid managed scheduler activation"));
        }
        let proof = self
            .acquire_lease_inner(KEY.into(), uuid::Uuid::new_v4().to_string(), ttl)
            .await?;
        let mut active = self.clone();
        active.scheduler = Some(proof.clone());
        Ok((
            active,
            NativeScheduler {
                core: self.clone(),
                proof,
                ttl,
            },
        ))
    }
    pub(super) async fn check_scheduler(
        &self,
        conn: &mut sqlx::AnyConnection,
        lock: bool,
    ) -> Result<(), Error> {
        let Some(proof) = &self.scheduler else {
            return Ok(());
        };
        let stmt = match (self.dialect, lock) {
            (NetworkDialect::Postgres, true) => {
                "SELECT original_key,owner,fence,expires_ms,CAST(FLOOR(EXTRACT(EPOCH FROM clock_timestamp())*1000) AS BIGINT) AS now_ms FROM nofy_runtime_leases_v1 WHERE key_hash=$1 FOR SHARE"
            }
            (NetworkDialect::Postgres, false) => {
                "SELECT original_key,owner,fence,expires_ms,CAST(FLOOR(EXTRACT(EPOCH FROM clock_timestamp())*1000) AS BIGINT) AS now_ms FROM nofy_runtime_leases_v1 WHERE key_hash=$1"
            }
            (NetworkDialect::MySql, true) => {
                "SELECT original_key,owner,fence,expires_ms,CAST(FLOOR(UNIX_TIMESTAMP(CURRENT_TIMESTAMP(3))*1000) AS SIGNED) AS now_ms FROM nofy_runtime_leases_v1 WHERE key_hash=? FOR SHARE"
            }
            (NetworkDialect::MySql, false) => {
                "SELECT original_key,owner,fence,expires_ms,CAST(FLOOR(UNIX_TIMESTAMP(CURRENT_TIMESTAMP(3))*1000) AS SIGNED) AS now_ms FROM nofy_runtime_leases_v1 WHERE key_hash=?"
            }
        };
        let row = sqlx::query(stmt)
            .bind(digest_key(KEY))
            .fetch_optional(conn)
            .await
            .map_err(db_error)?
            .ok_or_else(|| fence_lost("managed scheduler fence missing"))?;
        if row.try_get::<String, _>("original_key").map_err(db_error)? != KEY
            || row.try_get::<String, _>("owner").map_err(db_error)? != proof.owner()
            || row.try_get::<i64, _>("fence").map_err(db_error)? != proof.fence()
            || row.try_get::<i64, _>("expires_ms").map_err(db_error)?
                <= row.try_get::<i64, _>("now_ms").map_err(db_error)?
        {
            return Err(fence_lost("managed scheduler fence lost or expired"));
        }
        Ok(())
    }
}
