//! Media stage metadata lives in the same native SQL authority and is
//! updated under its transaction and original identity check.
use super::*;
use crate::media::{MediaStage, MediaStageCatalog, MediaStageCommand, MediaStageTicket};
use async_trait::async_trait;

impl NetworkRuntimeCore {
    pub(super) async fn ensure_media_schema(&self) -> Result<(), Error> {
        // Serialize migration using the original authority marker. MySQL
        // DDL commits its own connection so execute it on another pooled
        // connection while the metadata transaction retains its row lock.
        let mut tx = self.pool.begin().await.map_err(db_error)?;
        let marker = sqlx::query(
            "SELECT version,identity FROM nofy_runtime_authority_v1 WHERE slot=1 FOR UPDATE",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(db_error)?;
        if self.decode_identity(&marker)? != self.identity {
            return Err(invalid("selected media schema authority changed"));
        }
        self.check_binding(&mut tx).await?;
        let version: i64 = marker.try_get("version").map_err(db_error)?;
        if version == 1 {
            let ddl = self.query(
                concat!(
                    "CREATE TABLE IF NOT EXISTS nofy_runtime_media_objects_v1 (",
                    "incarnation VARCHAR(36) PRIMARY KEY, digest VARCHAR(64) NOT NULL, ",
                    "payload TEXT NOT NULL)"
                ),
                concat!(
                    "CREATE TABLE IF NOT EXISTS nofy_runtime_media_objects_v1 (",
                    "incarnation VARCHAR(36) CHARACTER SET ascii COLLATE ascii_bin PRIMARY KEY, ",
                    "digest VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin NOT NULL, ",
                    "payload LONGTEXT CHARACTER SET utf8mb4 NOT NULL) ENGINE=InnoDB"
                ),
            );
            sqlx::query(ddl)
                .execute(&self.pool)
                .await
                .map_err(db_error)?;
            if sqlx::query("SELECT incarnation FROM nofy_runtime_media_objects_v1 LIMIT 1")
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_error)?
                .is_some()
            {
                return Err(invalid("unmarked media catalog is populated"));
            }
            let changed = sqlx::query(
                "UPDATE nofy_runtime_authority_v1 SET version=2 WHERE slot=1 AND version=1",
            )
            .execute(&mut *tx)
            .await
            .map_err(db_error)?
            .rows_affected();
            if changed != 1 {
                return Err(invalid("media schema version changed concurrently"));
            }
        }
        // Once marked 2 never silently recreate a missing catalog.
        sqlx::query("SELECT incarnation,digest,payload FROM nofy_runtime_media_objects_v1 LIMIT 0")
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?;
        tx.commit().await.map_err(db_error)
    }

    fn verify_media_ticket(&self, ticket: &MediaStageTicket) -> Result<(), Error> {
        ticket.validate()?;
        if ticket.authority() != self.authority_identity() {
            return Err(invalid("media stage belongs to another authority"));
        }
        Ok(())
    }

    async fn media_stage_in_tx(
        &self,
        tx: &mut NativeTransaction<'_>,
        ticket: &MediaStageTicket,
        lock: bool,
    ) -> Result<Option<MediaStage>, Error> {
        let stmt = if lock {
            self.query(
                "SELECT digest,payload FROM nofy_runtime_media_objects_v1 WHERE incarnation=$1 FOR UPDATE",
                "SELECT digest,payload FROM nofy_runtime_media_objects_v1 WHERE incarnation=? FOR UPDATE",
            )
        } else {
            self.query(
                "SELECT digest,payload FROM nofy_runtime_media_objects_v1 WHERE incarnation=$1",
                "SELECT digest,payload FROM nofy_runtime_media_objects_v1 WHERE incarnation=?",
            )
        };
        let row = sqlx::query(stmt)
            .bind(ticket.incarnation().as_str())
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        row.map(|row| {
            let stage: MediaStage =
                decode(&row.try_get::<String, _>("payload").map_err(db_error)?)?;
            if crate::system::content_digest(&stage)?
                != row.try_get::<String, _>("digest").map_err(db_error)?
            {
                return Err(invalid("media stage record digest changed"));
            }
            stage.validate_for(ticket)?;
            Ok(stage)
        })
        .transpose()
    }
}

#[async_trait]
impl MediaStageCatalog for NetworkRuntimeCore {
    async fn mutate_media_stage(
        &self,
        ticket: &MediaStageTicket,
        command: MediaStageCommand,
    ) -> Result<MediaStage, Error> {
        self.verify_media_ticket(ticket)?;
        let mut tx = self.begin().await?;
        let prior = self.media_stage_in_tx(&mut tx, ticket, true).await?;
        let stage = command.apply(ticket, prior.clone())?;
        let committed = if prior.as_ref() == Some(&stage) {
            stage
        } else if let Some(prior) = prior {
            let stmt = self.query(
                "UPDATE nofy_runtime_media_objects_v1 SET digest=$2,payload=$3 WHERE incarnation=$1 AND digest=$4",
                "UPDATE nofy_runtime_media_objects_v1 SET digest=?,payload=? WHERE incarnation=? AND digest=?",
            );
            let previous = crate::system::content_digest(&prior)?;
            let digest = crate::system::content_digest(&stage)?;
            let payload = encode(&stage)?;
            let changed = match self.dialect {
                NetworkDialect::Postgres => sqlx::query(stmt)
                    .bind(ticket.incarnation().as_str())
                    .bind(digest)
                    .bind(payload)
                    .bind(previous),
                NetworkDialect::MySql => sqlx::query(stmt)
                    .bind(digest)
                    .bind(payload)
                    .bind(ticket.incarnation().as_str())
                    .bind(previous),
            }
            .execute(&mut *tx)
            .await
            .map_err(db_error)?
            .rows_affected();
            if changed != 1 {
                return Err(invalid("media stage changed concurrently"));
            }
            stage
        } else {
            let stmt = self.query(
                concat!(
                    "INSERT INTO nofy_runtime_media_objects_v1(incarnation,digest,payload) ",
                    "VALUES($1,$2,$3) ON CONFLICT(incarnation) DO NOTHING"
                ),
                concat!(
                    "INSERT INTO nofy_runtime_media_objects_v1(incarnation,digest,payload) ",
                    "VALUES(?,?,?) ON DUPLICATE KEY UPDATE incarnation=incarnation"
                ),
            );
            sqlx::query(stmt)
                .bind(ticket.incarnation().as_str())
                .bind(crate::system::content_digest(&stage)?)
                .bind(encode(&stage)?)
                .execute(&mut *tx)
                .await
                .map_err(db_error)?;
            // A competing first writer may have already admitted this exact
            // reservation. Only that same writer/source identity can replay.
            self.media_stage_in_tx(&mut tx, ticket, true)
                .await?
                .ok_or_else(|| invalid("reserved media stage missing"))?
        };
        tx.commit().await?;
        Ok(committed)
    }

    async fn media_stage(&self, ticket: &MediaStageTicket) -> Result<Option<MediaStage>, Error> {
        self.verify_media_ticket(ticket)?;
        let mut tx = self.begin().await?;
        let stage = self.media_stage_in_tx(&mut tx, ticket, false).await?;
        tx.commit().await?;
        Ok(stage)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{MediaStageState, catalog_contract};

    async fn contract(url: &str) {
        let store = NetworkRuntimeCore::connect(url).await.unwrap();
        let ticket = catalog_contract(&store, store.authority_identity()).await;
        drop(store);
        let reopened = NetworkRuntimeCore::connect(url).await.unwrap();
        assert!(matches!(
            reopened
                .media_stage(&ticket)
                .await
                .unwrap()
                .unwrap()
                .state(),
            MediaStageState::Abandoned { verified: Some(_) }
        ));
    }

    #[tokio::test]
    #[ignore = "requires dedicated disposable PostgreSQL runtime database"]
    async fn postgres_media_stage_contract() {
        contract(&std::env::var("NOFY_TEST_RUNTIME_POSTGRES_URL").unwrap()).await;
    }

    #[tokio::test]
    #[ignore = "requires dedicated disposable MySQL runtime database"]
    async fn mysql_media_stage_contract() {
        contract(&std::env::var("NOFY_TEST_RUNTIME_MYSQL_URL").unwrap()).await;
    }
}
