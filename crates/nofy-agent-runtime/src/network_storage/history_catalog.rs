//! Native PostgreSQL/MySQL representation of the same immutable history
//! catalog and range contract as SQLite. Private to Runtime authority.
use super::*;
use crate::{
    Message,
    context_policy::{
        StoredContextSource,
        history_catalog::{self as catalog, Blob, Head, Link, Node, RangeWalk, SlicePlan},
    },
};

const PG_DDL: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS nofy_runtime_history_blobs_v1 (digest VARCHAR(64) PRIMARY KEY, byte_len BIGINT NOT NULL CHECK(byte_len>0), message_count BIGINT NOT NULL CHECK(message_count>0), payload TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS nofy_runtime_history_nodes_v1 (node_id VARCHAR(64) PRIMARY KEY, lineage VARCHAR(64) NOT NULL, logical_start BIGINT NOT NULL CHECK(logical_start>=0), logical_end BIGINT NOT NULL, predecessor VARCHAR(64) REFERENCES nofy_runtime_history_nodes_v1(node_id) ON DELETE RESTRICT, predecessor_end BIGINT, blob_digest VARCHAR(64) NOT NULL REFERENCES nofy_runtime_history_blobs_v1(digest) ON DELETE RESTRICT, payload TEXT NOT NULL, CHECK(logical_end>logical_start), CHECK((predecessor IS NULL AND predecessor_end IS NULL AND logical_start=0) OR (predecessor IS NOT NULL AND predecessor_end IS NOT NULL AND predecessor_end=logical_start AND logical_start>0)), UNIQUE(lineage,logical_start), UNIQUE(lineage,logical_end))",
    "CREATE TABLE IF NOT EXISTS nofy_runtime_history_roots_v1 (checkpoint_hash VARCHAR(64) PRIMARY KEY REFERENCES nofy_runtime_checkpoints_v1(key_hash) ON DELETE RESTRICT, checkpoint_owner TEXT NOT NULL, revision BIGINT NOT NULL CHECK(revision>=0), composition TEXT NOT NULL, lineage VARCHAR(64) NOT NULL, head_node VARCHAR(64) REFERENCES nofy_runtime_history_nodes_v1(node_id) ON DELETE RESTRICT, visible_end BIGINT NOT NULL CHECK(visible_end>=0), CHECK((head_node IS NULL AND visible_end=0) OR (head_node IS NOT NULL AND visible_end>0)))",
];
const MYSQL_DDL: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS nofy_runtime_history_blobs_v1 (digest VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin PRIMARY KEY, byte_len BIGINT NOT NULL CHECK(byte_len>0), message_count BIGINT NOT NULL CHECK(message_count>0), payload LONGTEXT CHARACTER SET utf8mb4 NOT NULL) ENGINE=InnoDB",
    "CREATE TABLE IF NOT EXISTS nofy_runtime_history_nodes_v1 (node_id VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin PRIMARY KEY, lineage VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin NOT NULL, logical_start BIGINT NOT NULL CHECK(logical_start>=0), logical_end BIGINT NOT NULL, predecessor VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin, predecessor_end BIGINT, blob_digest VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin NOT NULL, payload LONGTEXT CHARACTER SET utf8mb4 NOT NULL, CHECK(logical_end>logical_start), CHECK((predecessor IS NULL AND predecessor_end IS NULL AND logical_start=0) OR (predecessor IS NOT NULL AND predecessor_end IS NOT NULL AND predecessor_end=logical_start AND logical_start>0)), FOREIGN KEY(predecessor) REFERENCES nofy_runtime_history_nodes_v1(node_id) ON DELETE RESTRICT, FOREIGN KEY(blob_digest) REFERENCES nofy_runtime_history_blobs_v1(digest) ON DELETE RESTRICT, UNIQUE(lineage,logical_start), UNIQUE(lineage,logical_end)) ENGINE=InnoDB",
    "CREATE TABLE IF NOT EXISTS nofy_runtime_history_roots_v1 (checkpoint_hash VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin PRIMARY KEY, checkpoint_owner LONGTEXT CHARACTER SET utf8mb4 NOT NULL, revision BIGINT NOT NULL CHECK(revision>=0), composition LONGTEXT CHARACTER SET utf8mb4 NOT NULL, lineage VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin NOT NULL, head_node VARCHAR(64) CHARACTER SET ascii COLLATE ascii_bin, visible_end BIGINT NOT NULL CHECK(visible_end>=0), CHECK((head_node IS NULL AND visible_end=0) OR (head_node IS NOT NULL AND visible_end>0)), FOREIGN KEY(checkpoint_hash) REFERENCES nofy_runtime_checkpoints_v1(key_hash) ON DELETE RESTRICT, FOREIGN KEY(head_node) REFERENCES nofy_runtime_history_nodes_v1(node_id) ON DELETE RESTRICT) ENGINE=InnoDB",
];
const PROBES: &[&str] = &[
    "SELECT digest,byte_len,message_count,payload FROM nofy_runtime_history_blobs_v1 LIMIT 0",
    "SELECT node_id,lineage,logical_start,logical_end,predecessor,predecessor_end,blob_digest,payload FROM nofy_runtime_history_nodes_v1 LIMIT 0",
    "SELECT checkpoint_hash,checkpoint_owner,revision,composition,lineage,head_node,visible_end FROM nofy_runtime_history_roots_v1 LIMIT 0",
];
const IMMUTABLE_BODY: &str = "BEGIN RAISE EXCEPTION 'immutable history record'; END;";
fn signed(n: u64) -> Result<i64, Error> {
    i64::try_from(n).map_err(|_| invalid("history index exceeds durable range"))
}
fn unsigned(n: i64) -> Result<u64, Error> {
    u64::try_from(n).map_err(|_| invalid("negative history index"))
}

impl NetworkRuntimeCore {
    /// Serialize the additive migration using the existing Runtime authority.
    /// MySQL DDL auto-commits, so only a separate connection performs DDL;
    /// no catalog is usable before the original authority marker is committed.
    pub(super) async fn ensure_history_schema(&self) -> Result<(), Error> {
        let mut tx = self.pool.begin().await.map_err(db_error)?;
        let marker = sqlx::query(
            "SELECT version,identity FROM nofy_runtime_authority_v1 WHERE slot=1 FOR UPDATE",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(db_error)?;
        if self.decode_identity(&marker)? != self.identity {
            return Err(invalid("history catalog authority changed"));
        }
        self.check_binding(&mut tx).await?;
        match marker.try_get::<i64, _>("version").map_err(db_error)? {
            4 => {
                self.install_history_catalog().await?;
                // Partial DDL from a failed migration can be probed/reused,
                // but never bless a catalog already containing data.
                for stmt in [
                    "SELECT digest FROM nofy_runtime_history_blobs_v1 LIMIT 1",
                    "SELECT node_id FROM nofy_runtime_history_nodes_v1 LIMIT 1",
                    "SELECT checkpoint_hash FROM nofy_runtime_history_roots_v1 LIMIT 1",
                ] {
                    if sqlx::query(stmt)
                        .fetch_optional(&mut *tx)
                        .await
                        .map_err(db_error)?
                        .is_some()
                    {
                        return Err(invalid("unmarked history catalog is populated"));
                    }
                }
                let changed = sqlx::query(
                    "UPDATE nofy_runtime_authority_v1 SET version=5 WHERE slot=1 AND version=4",
                )
                .execute(&mut *tx)
                .await
                .map_err(db_error)?
                .rows_affected();
                if changed != 1 {
                    return Err(invalid("history catalog schema migration lost"));
                }
            }
            5 | 6 => self.probe_history_catalog().await?,
            _ => return Err(invalid("unrecognized history catalog schema")),
        }
        tx.commit().await.map_err(db_error)
    }

    /// Called only during guarded additive schema admission (not read/reopen).
    /// The production migration marker is advanced only after all probes pass.
    async fn install_history_catalog(&self) -> Result<(), Error> {
        let ddl = match self.dialect {
            NetworkDialect::Postgres => PG_DDL,
            NetworkDialect::MySql => MYSQL_DDL,
        };
        for stmt in ddl {
            sqlx::query(*stmt)
                .execute(&self.pool)
                .await
                .map_err(db_error)?;
        }
        if self.dialect == NetworkDialect::Postgres {
            let body = sqlx::query("SELECT p.prosrc FROM pg_proc p JOIN pg_namespace n ON p.pronamespace=n.oid WHERE n.nspname=current_schema() AND p.proname='nofy_history_immutable_guard_v1' AND p.pronargs=0")
                .fetch_optional(&self.pool).await.map_err(db_error)?;
            match body {
                None => {
                    sqlx::query("CREATE FUNCTION nofy_history_immutable_guard_v1() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN RAISE EXCEPTION 'immutable history record'; END;$$")
                    .execute(&self.pool).await.map_err(db_error)?;
                }
                Some(row) => {
                    if row.try_get::<String, _>("prosrc").map_err(db_error)?.trim()
                        != IMMUTABLE_BODY
                    {
                        return Err(invalid("history immutable function changed"));
                    }
                }
            }
        }
        for (trigger, table, pg, mysql) in [
            (
                "nofy_history_blob_immutable_v1",
                "nofy_runtime_history_blobs_v1",
                "CREATE TRIGGER nofy_history_blob_immutable_v1 BEFORE UPDATE ON nofy_runtime_history_blobs_v1 FOR EACH ROW EXECUTE FUNCTION nofy_history_immutable_guard_v1()",
                "CREATE TRIGGER nofy_history_blob_immutable_v1 BEFORE UPDATE ON nofy_runtime_history_blobs_v1 FOR EACH ROW SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT='immutable history record'",
            ),
            (
                "nofy_history_node_immutable_v1",
                "nofy_runtime_history_nodes_v1",
                "CREATE TRIGGER nofy_history_node_immutable_v1 BEFORE UPDATE ON nofy_runtime_history_nodes_v1 FOR EACH ROW EXECUTE FUNCTION nofy_history_immutable_guard_v1()",
                "CREATE TRIGGER nofy_history_node_immutable_v1 BEFORE UPDATE ON nofy_runtime_history_nodes_v1 FOR EACH ROW SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT='immutable history record'",
            ),
        ] {
            if !self.history_trigger_exists(trigger, table).await? {
                // MySQL CREATE TRIGGER is not supported by the prepared-statement
                // protocol. These are static, dialect-specific DDL statements.
                sqlx::raw_sql(self.query(pg, mysql))
                    .execute(&self.pool)
                    .await
                    .map_err(db_error)?;
            }
        }
        self.probe_history_catalog().await
    }
    async fn history_trigger_exists(&self, trigger: &str, table: &str) -> Result<bool, Error> {
        // Both dialects need explicit metadata aliases and canonical text
        // types: MySQL reports INFORMATION_SCHEMA column names in uppercase.
        let stmt = self.query(
            "SELECT CAST(event_manipulation AS TEXT) AS event_manipulation,CAST(action_timing AS TEXT) AS action_timing,CAST(action_statement AS TEXT) AS action_statement FROM information_schema.triggers WHERE trigger_schema=current_schema() AND trigger_name=$1 AND event_object_table=$2",
            "SELECT CAST(event_manipulation AS CHAR CHARACTER SET utf8mb4) AS event_manipulation,CAST(action_timing AS CHAR CHARACTER SET utf8mb4) AS action_timing,CAST(action_statement AS CHAR CHARACTER SET utf8mb4) AS action_statement FROM information_schema.triggers WHERE trigger_schema=DATABASE() AND trigger_name=? AND event_object_table=?",
        );
        let Some(row) = sqlx::query(stmt)
            .bind(trigger)
            .bind(table)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_error)?
        else {
            return Ok(false);
        };
        let event: String = row.try_get("event_manipulation").map_err(db_error)?;
        let timing: String = row.try_get("action_timing").map_err(db_error)?;
        let statement: String = row.try_get("action_statement").map_err(db_error)?;
        let body_matches = match self.dialect {
            NetworkDialect::Postgres => statement.contains("nofy_history_immutable_guard_v1()"),
            NetworkDialect::MySql => {
                statement.to_ascii_lowercase().contains("signal sqlstate")
                    && statement.contains("immutable history record")
            }
        };
        if event != "UPDATE" || timing != "BEFORE" || !body_matches {
            return Err(invalid("history immutable trigger changed"));
        }
        if self.dialect == NetworkDialect::Postgres {
            let enabled = sqlx::query(
                "SELECT CAST(t.tgenabled AS TEXT) AS enabled FROM pg_trigger t JOIN pg_class c ON t.tgrelid=c.oid JOIN pg_namespace n ON c.relnamespace=n.oid WHERE n.nspname=current_schema() AND c.relname=$1 AND t.tgname=$2 AND NOT t.tgisinternal",
            ).bind(table).bind(trigger).fetch_one(&self.pool).await.map_err(db_error)?;
            let enabled: String = enabled.try_get("enabled").map_err(db_error)?;
            if !matches!(enabled.as_str(), "O" | "A") {
                return Err(invalid("history immutable trigger disabled"));
            }
        }
        Ok(true)
    }
    pub(super) async fn probe_history_catalog(&self) -> Result<(), Error> {
        for stmt in PROBES {
            sqlx::query(*stmt)
                .fetch_optional(&self.pool)
                .await
                .map_err(db_error)?;
        }
        if self.dialect == NetworkDialect::Postgres {
            let row = sqlx::query("SELECT p.prosrc FROM pg_proc p JOIN pg_namespace n ON p.pronamespace=n.oid WHERE n.nspname=current_schema() AND p.proname='nofy_history_immutable_guard_v1' AND p.pronargs=0")
                .fetch_one(&self.pool).await.map_err(db_error)?;
            if row.try_get::<String, _>("prosrc").map_err(db_error)?.trim() != IMMUTABLE_BODY {
                return Err(invalid("history immutable function changed"));
            }
        }
        for (name, table) in [
            (
                "nofy_history_blob_immutable_v1",
                "nofy_runtime_history_blobs_v1",
            ),
            (
                "nofy_history_node_immutable_v1",
                "nofy_runtime_history_nodes_v1",
            ),
        ] {
            if !self.history_trigger_exists(name, table).await? {
                return Err(invalid("history immutable trigger missing"));
            }
        }
        let stmt = self.query(
            "SELECT CAST(tc.table_name AS TEXT) AS table_name,CAST(kcu.column_name AS TEXT) AS column_name,CAST(ccu.table_name AS TEXT) AS referenced_table_name,CAST(ccu.column_name AS TEXT) AS referenced_column_name,CAST(rc.delete_rule AS TEXT) AS delete_rule FROM information_schema.table_constraints tc JOIN information_schema.key_column_usage kcu ON tc.constraint_name=kcu.constraint_name AND tc.constraint_schema=kcu.constraint_schema AND tc.table_name=kcu.table_name JOIN information_schema.referential_constraints rc ON tc.constraint_name=rc.constraint_name AND tc.constraint_schema=rc.constraint_schema JOIN information_schema.constraint_column_usage ccu ON tc.constraint_name=ccu.constraint_name AND tc.constraint_schema=ccu.constraint_schema WHERE tc.constraint_type='FOREIGN KEY' AND tc.table_schema=current_schema() AND tc.table_name IN ('nofy_runtime_history_nodes_v1','nofy_runtime_history_roots_v1')",
            "SELECT CAST(k.table_name AS CHAR CHARACTER SET utf8mb4) AS table_name,CAST(k.column_name AS CHAR CHARACTER SET utf8mb4) AS column_name,CAST(k.referenced_table_name AS CHAR CHARACTER SET utf8mb4) AS referenced_table_name,CAST(k.referenced_column_name AS CHAR CHARACTER SET utf8mb4) AS referenced_column_name,CAST(r.delete_rule AS CHAR CHARACTER SET utf8mb4) AS delete_rule FROM information_schema.key_column_usage k JOIN information_schema.referential_constraints r ON k.constraint_schema=r.constraint_schema AND k.constraint_name=r.constraint_name AND k.table_name=r.table_name WHERE k.table_schema=DATABASE() AND k.referenced_table_name IS NOT NULL AND k.table_name IN ('nofy_runtime_history_nodes_v1','nofy_runtime_history_roots_v1')",
        );
        let rows = sqlx::query(stmt)
            .fetch_all(&self.pool)
            .await
            .map_err(db_error)?;
        let mut found = std::collections::BTreeSet::new();
        for r in rows {
            let rule: String = r.try_get("delete_rule").map_err(db_error)?;
            if rule != "RESTRICT" {
                return Err(invalid("history deletion reference changed"));
            }
            found.insert((
                r.try_get::<String, _>("table_name").map_err(db_error)?,
                r.try_get::<String, _>("column_name").map_err(db_error)?,
                r.try_get::<String, _>("referenced_table_name")
                    .map_err(db_error)?,
                r.try_get::<String, _>("referenced_column_name")
                    .map_err(db_error)?,
            ));
        }
        let expected = [
            (
                "nofy_runtime_history_nodes_v1",
                "predecessor",
                "nofy_runtime_history_nodes_v1",
                "node_id",
            ),
            (
                "nofy_runtime_history_nodes_v1",
                "blob_digest",
                "nofy_runtime_history_blobs_v1",
                "digest",
            ),
            (
                "nofy_runtime_history_roots_v1",
                "checkpoint_hash",
                "nofy_runtime_checkpoints_v1",
                "key_hash",
            ),
            (
                "nofy_runtime_history_roots_v1",
                "head_node",
                "nofy_runtime_history_nodes_v1",
                "node_id",
            ),
        ]
        .into_iter()
        .map(|(a, b, c, d)| (a.into(), b.into(), c.into(), d.into()))
        .collect();
        if found != expected {
            return Err(invalid("history positive reference constraints changed"));
        }
        let stmt = self.query(
            "SELECT CAST(tc.constraint_name AS TEXT) AS constraint_name,CAST(kcu.column_name AS TEXT) AS column_name,CAST(kcu.ordinal_position AS BIGINT) AS ordinal_position FROM information_schema.table_constraints tc JOIN information_schema.key_column_usage kcu ON tc.constraint_name=kcu.constraint_name AND tc.constraint_schema=kcu.constraint_schema AND tc.table_name=kcu.table_name WHERE tc.table_schema=current_schema() AND tc.table_name='nofy_runtime_history_nodes_v1' AND tc.constraint_type='UNIQUE' ORDER BY tc.constraint_name,kcu.ordinal_position",
            "SELECT CAST(tc.constraint_name AS CHAR CHARACTER SET utf8mb4) AS constraint_name,CAST(kcu.column_name AS CHAR CHARACTER SET utf8mb4) AS column_name,CAST(kcu.ordinal_position AS SIGNED) AS ordinal_position FROM information_schema.table_constraints tc JOIN information_schema.key_column_usage kcu ON tc.constraint_name=kcu.constraint_name AND tc.constraint_schema=kcu.constraint_schema AND tc.table_name=kcu.table_name WHERE tc.table_schema=DATABASE() AND tc.table_name='nofy_runtime_history_nodes_v1' AND tc.constraint_type='UNIQUE' ORDER BY tc.constraint_name,kcu.ordinal_position",
        );
        let mut unique: std::collections::BTreeMap<String, Vec<String>> =
            std::collections::BTreeMap::new();
        for row in sqlx::query(stmt)
            .fetch_all(&self.pool)
            .await
            .map_err(db_error)?
        {
            unique
                .entry(row.try_get("constraint_name").map_err(db_error)?)
                .or_default()
                .push(row.try_get("column_name").map_err(db_error)?);
        }
        if !unique.values().any(|v| v == &["lineage", "logical_start"])
            || !unique.values().any(|v| v == &["lineage", "logical_end"])
        {
            return Err(invalid("history linear range uniqueness index missing"));
        }
        Ok(())
    }
}

fn verify_node_row(row: sqlx::any::AnyRow) -> Result<Node, Error> {
    let node = Node::decode(
        row.try_get("node_id").map_err(db_error)?,
        row.try_get("payload").map_err(db_error)?,
    )?;
    let lineage: String = row.try_get("lineage").map_err(db_error)?;
    let start = unsigned(row.try_get("logical_start").map_err(db_error)?)?;
    let end = unsigned(row.try_get("logical_end").map_err(db_error)?)?;
    let predecessor: Option<String> = row.try_get("predecessor").map_err(db_error)?;
    let predecessor_end = row
        .try_get::<Option<i64>, _>("predecessor_end")
        .map_err(db_error)?
        .map(unsigned)
        .transpose()?;
    let blob: String = row.try_get("blob_digest").map_err(db_error)?;
    if node.lineage() != lineage
        || node.start() != start
        || node.end() != end
        || node.previous().map(|p| p.node.as_str()) != predecessor.as_deref()
        || node.previous().map(|p| p.visible_end) != predecessor_end
        || node.blob() != blob
    {
        return Err(invalid("history node index differs from immutable wire"));
    }
    Ok(node)
}

impl NetworkRuntimeCore {
    async fn history_node(&self, tx: &mut NativeTransaction<'_>, id: &str) -> Result<Node, Error> {
        self.history_node_at(tx, id, false).await
    }
    async fn history_node_at(
        &self,
        tx: &mut NativeTransaction<'_>,
        id: &str,
        locked: bool,
    ) -> Result<Node, Error> {
        let stmt = if locked {
            self.query(
            "SELECT node_id,lineage,logical_start,logical_end,predecessor,predecessor_end,blob_digest,payload FROM nofy_runtime_history_nodes_v1 WHERE node_id=$1 FOR UPDATE",
            "SELECT node_id,lineage,logical_start,logical_end,predecessor,predecessor_end,blob_digest,payload FROM nofy_runtime_history_nodes_v1 WHERE node_id=? FOR UPDATE")
        } else {
            self.query(
            "SELECT node_id,lineage,logical_start,logical_end,predecessor,predecessor_end,blob_digest,payload FROM nofy_runtime_history_nodes_v1 WHERE node_id=$1",
            "SELECT node_id,lineage,logical_start,logical_end,predecessor,predecessor_end,blob_digest,payload FROM nofy_runtime_history_nodes_v1 WHERE node_id=?")
        };
        verify_node_row(
            sqlx::query(stmt)
                .bind(id)
                .fetch_optional(&mut **tx)
                .await
                .map_err(db_error)?
                .ok_or_else(|| invalid("history referenced node missing"))?,
        )
    }
    async fn history_first(
        &self,
        tx: &mut NativeTransaction<'_>,
        lineage: &str,
        end: u64,
    ) -> Result<Node, Error> {
        let stmt = self.query(
            "SELECT node_id,lineage,logical_start,logical_end,predecessor,predecessor_end,blob_digest,payload FROM nofy_runtime_history_nodes_v1 WHERE lineage=$1 AND logical_end<=$2 ORDER BY logical_start LIMIT 1",
            "SELECT node_id,lineage,logical_start,logical_end,predecessor,predecessor_end,blob_digest,payload FROM nofy_runtime_history_nodes_v1 WHERE lineage=? AND logical_end<=? ORDER BY logical_start LIMIT 1");
        verify_node_row(
            sqlx::query(stmt)
                .bind(lineage)
                .bind(signed(end)?)
                .fetch_optional(&mut **tx)
                .await
                .map_err(db_error)?
                .ok_or_else(|| invalid("history lineage index missing"))?,
        )
    }
    async fn history_nodes(
        &self,
        tx: &mut NativeTransaction<'_>,
        plan: &SlicePlan,
    ) -> Result<Vec<Node>, Error> {
        let stmt = self.query(
            "SELECT logical_end FROM nofy_runtime_history_nodes_v1 WHERE lineage=$1 AND logical_end>=$2 AND logical_end<=$3 ORDER BY logical_end LIMIT 1",
            "SELECT logical_end FROM nofy_runtime_history_nodes_v1 WHERE lineage=? AND logical_end>=? AND logical_end<=? ORDER BY logical_end LIMIT 1");
        let cover: i64 = sqlx::query(stmt)
            .bind(&plan.lineage)
            .bind(signed(plan.end)?)
            .bind(signed(plan.head_end)?)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
            .ok_or_else(|| invalid("history range closing node missing"))?
            .try_get("logical_end")
            .map_err(db_error)?;
        let stmt = self.query(
            "SELECT node_id,lineage,logical_start,logical_end,predecessor,predecessor_end,blob_digest,payload FROM nofy_runtime_history_nodes_v1 WHERE lineage=$1 AND logical_end>$2 AND logical_end<=$3 ORDER BY logical_end",
            "SELECT node_id,lineage,logical_start,logical_end,predecessor,predecessor_end,blob_digest,payload FROM nofy_runtime_history_nodes_v1 WHERE lineage=? AND logical_end>? AND logical_end<=? ORDER BY logical_end");
        let nodes = sqlx::query(stmt)
            .bind(&plan.lineage)
            .bind(signed(plan.start)?)
            .bind(cover)
            .fetch_all(&mut **tx)
            .await
            .map_err(db_error)?
            .into_iter()
            .map(verify_node_row)
            .collect::<Result<Vec<_>, _>>()?;
        plan.verify_nodes(&nodes)?;
        Ok(nodes)
    }
    pub(super) async fn history_blob(
        &self,
        tx: &mut NativeTransaction<'_>,
        id: &str,
    ) -> Result<Blob, Error> {
        self.history_blob_at(tx, id, false).await
    }
    async fn history_blob_at(
        &self,
        tx: &mut NativeTransaction<'_>,
        id: &str,
        locked: bool,
    ) -> Result<Blob, Error> {
        let stmt = if locked {
            self.query(
            "SELECT payload,byte_len,message_count FROM nofy_runtime_history_blobs_v1 WHERE digest=$1 FOR UPDATE",
            "SELECT payload,byte_len,message_count FROM nofy_runtime_history_blobs_v1 WHERE digest=? FOR UPDATE")
        } else {
            self.query(
            "SELECT payload,byte_len,message_count FROM nofy_runtime_history_blobs_v1 WHERE digest=$1",
            "SELECT payload,byte_len,message_count FROM nofy_runtime_history_blobs_v1 WHERE digest=?")
        };
        let row = sqlx::query(stmt)
            .bind(id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
            .ok_or_else(|| invalid("history chunk missing"))?;
        let bytes: String = row.try_get("payload").map_err(db_error)?;
        let len = unsigned(row.try_get("byte_len").map_err(db_error)?)?;
        let count = unsigned(row.try_get("message_count").map_err(db_error)?)?;
        if u64::try_from(bytes.len()).ok() != Some(len) {
            return Err(invalid("history indexed chunk length changed"));
        }
        Ok(Blob {
            id: id.into(),
            bytes,
            count,
        })
    }
    async fn history_put_blob(
        &self,
        tx: &mut NativeTransaction<'_>,
        blob: &Blob,
    ) -> Result<(), Error> {
        let stmt = self.query(
            "INSERT INTO nofy_runtime_history_blobs_v1(digest,byte_len,message_count,payload) VALUES($1,$2,$3,$4) ON CONFLICT(digest) DO NOTHING",
            "INSERT IGNORE INTO nofy_runtime_history_blobs_v1(digest,byte_len,message_count,payload) VALUES(?,?,?,?)");
        let changed = sqlx::query(stmt)
            .bind(&blob.id)
            .bind(
                i64::try_from(blob.bytes.len())
                    .map_err(|_| invalid("history blob length overflow"))?,
            )
            .bind(signed(blob.count)?)
            .bind(&blob.bytes)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?
            .rows_affected();
        // MySQL INSERT IGNORE can suppress more than duplicates. Verify
        // every actual stored row, including successfully inserted bytes.
        if changed != 1 || self.dialect == NetworkDialect::MySql {
            let existing = self.history_blob_at(tx, &blob.id, true).await?;
            if existing.count != blob.count || existing.bytes != blob.bytes {
                return Err(invalid("history immutable chunk collision"));
            }
        }
        Ok(())
    }
    async fn history_put_node(
        &self,
        tx: &mut NativeTransaction<'_>,
        node: &Node,
    ) -> Result<(), Error> {
        let stmt = self.query(
            "INSERT INTO nofy_runtime_history_nodes_v1(node_id,lineage,logical_start,logical_end,predecessor,predecessor_end,blob_digest,payload) VALUES($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT(node_id) DO NOTHING",
            "INSERT IGNORE INTO nofy_runtime_history_nodes_v1(node_id,lineage,logical_start,logical_end,predecessor,predecessor_end,blob_digest,payload) VALUES(?,?,?,?,?,?,?,?)");
        let changed = sqlx::query(stmt)
            .bind(&node.id)
            .bind(node.lineage())
            .bind(signed(node.start())?)
            .bind(signed(node.end())?)
            .bind(node.previous().map(|p| p.node.as_str()))
            .bind(node.previous().map(|p| signed(p.visible_end)).transpose()?)
            .bind(node.blob())
            .bind(&node.bytes)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?
            .rows_affected();
        if (changed != 1 || self.dialect == NetworkDialect::MySql)
            && self.history_node_at(tx, &node.id, true).await?.bytes != node.bytes
        {
            return Err(invalid("history immutable node collision"));
        }
        Ok(())
    }
    pub(super) async fn history_append(
        &self,
        tx: &mut NativeTransaction<'_>,
        head: &Head,
        messages: &[Message],
        proofs: Vec<StoredContextSource>,
    ) -> Result<Head, Error> {
        self.require_history_foreign_keys(tx).await?;
        let prior = match &head.prefix {
            Some(p) => Some(self.history_node(tx, &p.node).await?),
            None => None,
        };
        let (blob, node, next) = catalog::append(head, prior.as_ref(), messages, proofs)?;
        node.verify_blob(&blob)?;
        self.history_put_blob(tx, &blob).await?;
        self.history_put_node(tx, &node).await?;
        Ok(next)
    }
    #[cfg(test)]
    pub(super) async fn history_fork(
        &self,
        tx: &mut NativeTransaction<'_>,
        head: &Head,
        lineage: String,
        through: u64,
    ) -> Result<Head, Error> {
        self.require_history_foreign_keys(tx).await?;
        let prior = match &head.prefix {
            Some(p) => Some(self.history_node(tx, &p.node).await?),
            None => None,
        };
        head.fork(prior.as_ref(), lineage, through)
    }
    async fn require_history_foreign_keys(
        &self,
        tx: &mut NativeTransaction<'_>,
    ) -> Result<(), Error> {
        if self.dialect == NetworkDialect::MySql {
            let row = sqlx::query("SELECT CAST(@@SESSION.foreign_key_checks AS SIGNED) AS enabled")
                .fetch_one(&mut **tx)
                .await
                .map_err(db_error)?;
            if row.try_get::<i64, _>("enabled").map_err(db_error)? != 1 {
                return Err(invalid("history foreign reference enforcement disabled"));
            }
        }
        Ok(())
    }
    async fn history_checkpoint_revision(
        &self,
        tx: &mut NativeTransaction<'_>,
        key: &str,
        revision: u64,
        locked: bool,
    ) -> Result<(), Error> {
        self.require_history_foreign_keys(tx).await?;
        let stmt = if locked {
            self.query("SELECT original_key,revision FROM nofy_runtime_checkpoints_v1 WHERE key_hash=$1 FOR UPDATE",
                "SELECT original_key,revision FROM nofy_runtime_checkpoints_v1 WHERE key_hash=? FOR UPDATE")
        } else {
            self.query(
                "SELECT original_key,revision FROM nofy_runtime_checkpoints_v1 WHERE key_hash=$1",
                "SELECT original_key,revision FROM nofy_runtime_checkpoints_v1 WHERE key_hash=?",
            )
        };
        let row = sqlx::query(stmt)
            .bind(digest_key(key))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
            .ok_or_else(|| invalid("history checkpoint missing"))?;
        if row.try_get::<String, _>("original_key").map_err(db_error)? != key
            || unsigned(row.try_get("revision").map_err(db_error)?)? != revision
        {
            return Err(invalid("history checkpoint revision or owner changed"));
        }
        Ok(())
    }
    pub(super) async fn history_require_no_root(
        &self,
        tx: &mut NativeTransaction<'_>,
        key: &str,
    ) -> Result<(), Error> {
        let stmt = self.query(
            "SELECT checkpoint_owner FROM nofy_runtime_history_roots_v1 WHERE checkpoint_hash=$1",
            "SELECT checkpoint_owner FROM nofy_runtime_history_roots_v1 WHERE checkpoint_hash=?",
        );
        if sqlx::query(stmt)
            .bind(digest_key(key))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
            .is_some()
        {
            return Err(invalid("unexpected history catalog root"));
        }
        Ok(())
    }
    pub(super) async fn history_remove_root(
        &self,
        tx: &mut NativeTransaction<'_>,
        key: &str,
        old: u64,
    ) -> Result<(), Error> {
        self.require_history_foreign_keys(tx).await?;
        let stmt = self.query(
            "DELETE FROM nofy_runtime_history_roots_v1 WHERE checkpoint_hash=$1 AND checkpoint_owner=$2 AND revision=$3",
            "DELETE FROM nofy_runtime_history_roots_v1 WHERE checkpoint_hash=? AND checkpoint_owner=? AND revision=?");
        let changed = sqlx::query(stmt)
            .bind(digest_key(key))
            .bind(key)
            .bind(signed(old)?)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?
            .rows_affected();
        if changed != 1 {
            return Err(invalid("history catalog root removal CAS lost"));
        }
        Ok(())
    }
    pub(super) async fn history_publish_root(
        &self,
        tx: &mut NativeTransaction<'_>,
        key: &str,
        expected: Option<u64>,
        revision: u64,
        composition: &str,
        head: &Head,
    ) -> Result<(), Error> {
        self.history_checkpoint_revision(tx, key, revision, true)
            .await?;
        let prior = match &head.prefix {
            Some(p) => Some(self.history_node(tx, &p.node).await?),
            None => None,
        };
        head.verify_node(prior.as_ref())?;
        let id = head.prefix.as_ref().map(|p| p.node.as_str());
        let changed = if let Some(old) = expected {
            let stmt = self.query(
                "UPDATE nofy_runtime_history_roots_v1 SET revision=$1,composition=$2,lineage=$3,head_node=$4,visible_end=$5 WHERE checkpoint_hash=$6 AND revision=$7 AND checkpoint_owner=$8",
                "UPDATE nofy_runtime_history_roots_v1 SET revision=?,composition=?,lineage=?,head_node=?,visible_end=? WHERE checkpoint_hash=? AND revision=? AND checkpoint_owner=?");
            sqlx::query(stmt)
                .bind(signed(revision)?)
                .bind(composition)
                .bind(&head.lineage)
                .bind(id)
                .bind(signed(head.visible_end())?)
                .bind(digest_key(key))
                .bind(signed(old)?)
                .bind(key)
                .execute(&mut **tx)
                .await
                .map_err(db_error)?
                .rows_affected()
        } else {
            let stmt = self.query(
                "INSERT INTO nofy_runtime_history_roots_v1(checkpoint_hash,checkpoint_owner,revision,composition,lineage,head_node,visible_end) VALUES($1,$2,$3,$4,$5,$6,$7)",
                "INSERT INTO nofy_runtime_history_roots_v1(checkpoint_hash,checkpoint_owner,revision,composition,lineage,head_node,visible_end) VALUES(?,?,?,?,?,?,?)");
            sqlx::query(stmt)
                .bind(digest_key(key))
                .bind(key)
                .bind(signed(revision)?)
                .bind(composition)
                .bind(&head.lineage)
                .bind(id)
                .bind(signed(head.visible_end())?)
                .execute(&mut **tx)
                .await
                .map_err(db_error)?
                .rows_affected()
        };
        if changed != 1 {
            return Err(invalid("history catalog root CAS lost"));
        }
        Ok(())
    }
    #[cfg(test)]
    pub(super) async fn verify_history_root<'a, 'conn>(
        &'a self,
        tx: &'a mut NativeTransaction<'conn>,
        key: &str,
        revision: u64,
        composition: &str,
        expected: &Head,
    ) -> Result<RootRead<'a, 'conn>, Error> {
        self.verify_history_root_with_lock(tx, key, revision, composition, expected, true)
            .await
    }
    pub(super) async fn verify_history_root_with_lock<'a, 'conn>(
        &'a self,
        tx: &'a mut NativeTransaction<'conn>,
        key: &str,
        revision: u64,
        composition: &str,
        expected: &Head,
        locked: bool,
    ) -> Result<RootRead<'a, 'conn>, Error> {
        self.history_checkpoint_revision(tx, key, revision, locked)
            .await?;
        let stmt = if locked {
            self.query(
                "SELECT checkpoint_owner,revision,composition,lineage,head_node,visible_end FROM nofy_runtime_history_roots_v1 WHERE checkpoint_hash=$1 FOR UPDATE",
                "SELECT checkpoint_owner,revision,composition,lineage,head_node,visible_end FROM nofy_runtime_history_roots_v1 WHERE checkpoint_hash=? FOR UPDATE")
        } else {
            self.query(
                "SELECT checkpoint_owner,revision,composition,lineage,head_node,visible_end FROM nofy_runtime_history_roots_v1 WHERE checkpoint_hash=$1",
                "SELECT checkpoint_owner,revision,composition,lineage,head_node,visible_end FROM nofy_runtime_history_roots_v1 WHERE checkpoint_hash=?")
        };
        let row = sqlx::query(stmt)
            .bind(digest_key(key))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
            .ok_or_else(|| invalid("history catalog root missing"))?;
        let owner: String = row.try_get("checkpoint_owner").map_err(db_error)?;
        let rev = unsigned(row.try_get("revision").map_err(db_error)?)?;
        let comp: String = row.try_get("composition").map_err(db_error)?;
        let lineage: String = row.try_get("lineage").map_err(db_error)?;
        let id: Option<String> = row.try_get("head_node").map_err(db_error)?;
        let visible = unsigned(row.try_get("visible_end").map_err(db_error)?)?;
        let head = Head {
            lineage,
            prefix: id.map(|node| Link {
                node,
                visible_end: visible,
            }),
        };
        if owner != key
            || rev != revision
            || comp != composition
            || &head != expected
            || head.visible_end() != visible
        {
            return Err(invalid("history catalog root authority changed"));
        }
        let prior = match &head.prefix {
            Some(p) => Some(self.history_node(tx, &p.node).await?),
            None => None,
        };
        head.verify_node(prior.as_ref())?;
        Ok(RootRead {
            core: self,
            tx,
            head,
        })
    }
}

pub(super) struct RootRead<'a, 'conn> {
    core: &'a NetworkRuntimeCore,
    tx: &'a mut NativeTransaction<'conn>,
    head: Head,
}
#[derive(Default, Debug)]
pub(super) struct ReadStats {
    pub(super) metadata_queries: u64,
    pub(super) nodes: u64,
    pub(super) chunks: u64,
    pub(super) payload_bytes: u64,
}
impl RootRead<'_, '_> {
    pub(super) async fn range(
        &mut self,
        start: u64,
        end: u64,
    ) -> Result<(Vec<Message>, ReadStats), Error> {
        let previous = match &self.head.prefix {
            Some(p) => Some(self.core.history_node(self.tx, &p.node).await?),
            None => None,
        };
        let mut walk = RangeWalk::new(&self.head, previous.as_ref(), start, end)?;
        let mut spans = Vec::new();
        let mut stats = ReadStats {
            metadata_queries: u64::from(previous.is_some()),
            ..Default::default()
        };
        while let Some(link) = walk.next() {
            let current = self.core.history_node(self.tx, &link.node).await?;
            let first = self
                .core
                .history_first(self.tx, current.lineage(), current.end())
                .await?;
            stats.metadata_queries += 2;
            if let Some(plan) = walk.descend(&current, &first)? {
                let nodes = self.core.history_nodes(self.tx, &plan).await?;
                stats.metadata_queries += 2;
                stats.nodes += nodes.len() as u64;
                let mut messages = Vec::new();
                for node in nodes {
                    let blob = self.core.history_blob(self.tx, node.blob()).await?;
                    stats.chunks += 1;
                    stats.payload_bytes += u64::try_from(blob.bytes.len())
                        .map_err(|_| invalid("history read bytes overflow"))?;
                    messages.extend(plan.select(&node, &blob)?);
                }
                spans.push(messages);
            }
        }
        let messages: Vec<_> = spans.into_iter().rev().flatten().collect();
        if u64::try_from(messages.len()).ok() != Some(end - start) {
            return Err(invalid("history range coverage differs"));
        }
        Ok((messages, stats))
    }
}

#[cfg(test)]
mod tests;
