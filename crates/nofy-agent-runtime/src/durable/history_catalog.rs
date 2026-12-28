//! Native SQLite catalog primitives. Root publication is coupled to the
//! caller's existing checkpoint CAS transaction, not a second write authority.
use super::db_error;
use crate::{
    Error, Message,
    context_policy::{
        StoredContextSource,
        history_catalog::{self as catalog, Blob, Head, Link, Node, RangeWalk, SlicePlan},
    },
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS agent_runtime_history_blobs_v1(
    digest TEXT PRIMARY KEY NOT NULL,
    byte_len INTEGER NOT NULL CHECK(byte_len > 0),
    message_count INTEGER NOT NULL CHECK(message_count > 0),
    payload TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS agent_runtime_history_nodes_v1(
    node_id TEXT PRIMARY KEY NOT NULL,
    lineage TEXT NOT NULL,
    logical_start INTEGER NOT NULL CHECK(logical_start >= 0),
    logical_end INTEGER NOT NULL CHECK(logical_end > logical_start),
    predecessor TEXT REFERENCES agent_runtime_history_nodes_v1(node_id) ON DELETE RESTRICT,
    predecessor_end INTEGER,
    blob_digest TEXT NOT NULL REFERENCES agent_runtime_history_blobs_v1(digest) ON DELETE RESTRICT,
    payload TEXT NOT NULL,
    CHECK((predecessor IS NULL AND predecessor_end IS NULL AND logical_start = 0)
       OR (predecessor IS NOT NULL AND predecessor_end IS NOT NULL AND predecessor_end = logical_start AND logical_start > 0)),
    UNIQUE(lineage,logical_start),
    UNIQUE(lineage,logical_end)
);
CREATE TABLE IF NOT EXISTS agent_runtime_history_roots_v1(
    checkpoint_key TEXT PRIMARY KEY NOT NULL REFERENCES agent_runtime_checkpoints(key) ON DELETE RESTRICT,
    revision INTEGER NOT NULL CHECK(revision >= 0),
    composition TEXT NOT NULL,
    lineage TEXT NOT NULL,
    head_node TEXT REFERENCES agent_runtime_history_nodes_v1(node_id) ON DELETE RESTRICT,
    visible_end INTEGER NOT NULL CHECK(visible_end >= 0),
    CHECK((head_node IS NULL AND visible_end = 0) OR (head_node IS NOT NULL AND visible_end > 0))
);
CREATE TRIGGER IF NOT EXISTS agent_runtime_history_blob_immutable_v1
BEFORE UPDATE ON agent_runtime_history_blobs_v1
BEGIN SELECT RAISE(ABORT,'immutable history blob'); END;
CREATE TRIGGER IF NOT EXISTS agent_runtime_history_node_immutable_v1
BEFORE UPDATE ON agent_runtime_history_nodes_v1
BEGIN SELECT RAISE(ABORT,'immutable history node'); END;
";

fn invalid(reason: &str) -> Error {
    Error::Checkpoint(format!("sqlite history catalog: {reason}"))
}
fn signed(n: u64) -> Result<i64, Error> {
    i64::try_from(n).map_err(|_| invalid("index exceeds durable range"))
}

pub(crate) fn require_foreign_keys(db: &Connection) -> Result<(), Error> {
    let enabled: i64 = db
        .pragma_query_value(None, "foreign_keys", |r| r.get(0))
        .map_err(db_error)?;
    if enabled != 1 {
        return Err(invalid("foreign reference enforcement is disabled"));
    }
    Ok(())
}

pub(crate) fn install(tx: &Transaction<'_>) -> Result<(), Error> {
    require_foreign_keys(tx)?;
    tx.execute_batch(SCHEMA).map_err(db_error)?;
    probe(tx)
}

/// Marked catalog must never be silently adopted from an old physical
/// checkpoint authority. DDL, the empty check and marker update share a tx.
pub(crate) fn install_empty(tx: &Transaction<'_>) -> Result<(), Error> {
    install(tx)?;
    let populated: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_runtime_history_blobs_v1) OR EXISTS(SELECT 1 FROM agent_runtime_history_nodes_v1) OR EXISTS(SELECT 1 FROM agent_runtime_history_roots_v1)", [], |r| r.get(0),
    ).map_err(db_error)?;
    if populated {
        return Err(invalid("unmarked history catalog is populated"));
    }
    Ok(())
}
pub(crate) fn require_unmarked_absent(db: &Connection) -> Result<(), Error> {
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name IN ('agent_runtime_history_blobs_v1','agent_runtime_history_nodes_v1','agent_runtime_history_roots_v1'))",
        [], |r| r.get(0),
    ).map_err(db_error)?;
    if exists {
        return Err(invalid(
            "unmarked history catalog present on read-only authority",
        ));
    }
    Ok(())
}
pub(crate) fn require_marked(db: &Connection) -> Result<u32, Error> {
    let (count, version): (u64, Option<u32>) = db
        .query_row(
            "SELECT count(*),min(version) FROM agent_runtime_schema",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(db_error)?;
    match (count, version) {
        (1, Some(version @ (5 | 6))) => Ok(version),
        _ => Err(invalid("history catalog authority is not marked")),
    }
}

pub(crate) fn probe(db: &Connection) -> Result<(), Error> {
    require_foreign_keys(db)?;
    // Probes never recreate a missing object on retained/read-only placement.
    for (table, cols) in [
        (
            "agent_runtime_history_blobs_v1",
            "digest,byte_len,message_count,payload",
        ),
        (
            "agent_runtime_history_nodes_v1",
            "node_id,lineage,logical_start,logical_end,predecessor,predecessor_end,blob_digest,payload",
        ),
        (
            "agent_runtime_history_roots_v1",
            "checkpoint_key,revision,composition,lineage,head_node,visible_end",
        ),
    ] {
        db.prepare(&format!("SELECT {cols} FROM {table} LIMIT 0"))
            .map_err(db_error)?;
    }
    // Native syntax is fixed by SCHEMA. Compare the stored table definitions
    // too, so probes detect dropped CHECK, NOT NULL or primary-key constraints
    // even when the columns and foreign references still look plausible.
    for ddl in SCHEMA
        .split(';')
        .map(str::trim)
        .filter(|s| s.starts_with("CREATE TABLE IF NOT EXISTS "))
    {
        let expected = ddl.replacen("CREATE TABLE IF NOT EXISTS ", "CREATE TABLE ", 1);
        let table = expected
            .strip_prefix("CREATE TABLE ")
            .and_then(|s| s.split_once('('))
            .map(|(name, _)| name)
            .ok_or_else(|| invalid("invalid catalog schema definition"))?;
        let actual: String = db
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name=?1",
                [table],
                |r| r.get(0),
            )
            .map_err(db_error)?;
        if actual != expected {
            return Err(invalid("catalog table constraints changed"));
        }
    }
    // Verify immutable trigger identities, not merely that a table exists.
    for (trigger, table, error) in [
        (
            "agent_runtime_history_blob_immutable_v1",
            "agent_runtime_history_blobs_v1",
            "immutable history blob",
        ),
        (
            "agent_runtime_history_node_immutable_v1",
            "agent_runtime_history_nodes_v1",
            "immutable history node",
        ),
    ] {
        let sql: String = db
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='trigger' AND name=?1 AND tbl_name=?2",
                params![trigger, table],
                |r| r.get(0),
            )
            .map_err(db_error)?;
        let expected = format!(
            "CREATE TRIGGER {trigger}\nBEFORE UPDATE ON {table}\nBEGIN SELECT RAISE(ABORT,'{error}'); END"
        );
        if sql.trim_end_matches(';') != expected {
            return Err(invalid("immutable trigger changed"));
        }
    }
    // Constraint list checks include predecessor, payload, and both root
    // references. A tampered schema with matching column names cannot pass.
    for (table, expected) in [
        (
            "agent_runtime_history_nodes_v1",
            vec![
                ("blob_digest", "agent_runtime_history_blobs_v1", "digest"),
                ("predecessor", "agent_runtime_history_nodes_v1", "node_id"),
            ],
        ),
        (
            "agent_runtime_history_roots_v1",
            vec![
                ("checkpoint_key", "agent_runtime_checkpoints", "key"),
                ("head_node", "agent_runtime_history_nodes_v1", "node_id"),
            ],
        ),
    ] {
        let mut stmt = db
            .prepare(&format!("PRAGMA foreign_key_list({table})"))
            .map_err(db_error)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(6)?,
                ))
            })
            .map_err(db_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_error)?;
        if rows.len() != expected.len()
            || expected.iter().any(|(from, target, to)| {
                !rows
                    .iter()
                    .any(|r| r.0 == *from && r.1 == *target && r.2 == *to && r.3 == "RESTRICT")
            })
        {
            return Err(invalid("positive history reference constraint changed"));
        }
    }
    let mut indexes = db.prepare("SELECT name FROM pragma_index_list('agent_runtime_history_nodes_v1') WHERE \"unique\"=1 AND partial=0").map_err(db_error)?;
    let names = indexes
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(db_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_error)?;
    let mut starts = false;
    let mut ends = false;
    for name in names {
        let mut info = db
            .prepare("SELECT name FROM pragma_index_info(?1) ORDER BY seqno")
            .map_err(db_error)?;
        let cols = info
            .query_map([name], |r| r.get::<_, String>(0))
            .map_err(db_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_error)?;
        starts |= cols == ["lineage", "logical_start"];
        ends |= cols == ["lineage", "logical_end"];
    }
    if !starts || !ends {
        return Err(invalid("linear range uniqueness index missing"));
    }
    Ok(())
}

const NODE_COLS: &str =
    "node_id,lineage,logical_start,logical_end,predecessor,predecessor_end,blob_digest,payload";
struct NodeRow {
    id: String,
    lineage: String,
    start: u64,
    end: u64,
    predecessor: Option<String>,
    predecessor_end: Option<u64>,
    blob: String,
    bytes: String,
}
impl NodeRow {
    fn from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get(0)?,
            lineage: r.get(1)?,
            start: r.get(2)?,
            end: r.get(3)?,
            predecessor: r.get(4)?,
            predecessor_end: r.get(5)?,
            blob: r.get(6)?,
            bytes: r.get(7)?,
        })
    }
    fn verify(self) -> Result<Node, Error> {
        let node = Node::decode(self.id, self.bytes)?;
        let predecessor = node.previous().map(|p| p.node.as_str());
        let predecessor_end = node.previous().map(|p| p.visible_end);
        if node.lineage() != self.lineage
            || node.start() != self.start
            || node.end() != self.end
            || predecessor != self.predecessor.as_deref()
            || predecessor_end != self.predecessor_end
            || node.blob() != self.blob
        {
            return Err(invalid("node index differs from immutable wire"));
        }
        Ok(node)
    }
}
fn node(tx: &Transaction<'_>, id: &str) -> Result<Node, Error> {
    let sql = format!("SELECT {NODE_COLS} FROM agent_runtime_history_nodes_v1 WHERE node_id=?1");
    tx.query_row(&sql, [id], NodeRow::from_row)
        .optional()
        .map_err(db_error)?
        .ok_or_else(|| invalid("referenced node missing"))?
        .verify()
}
fn first_node(tx: &Transaction<'_>, lineage: &str, end: u64) -> Result<Node, Error> {
    let sql = format!(
        "SELECT {NODE_COLS} FROM agent_runtime_history_nodes_v1 WHERE lineage=?1 AND logical_end<=?2 ORDER BY logical_start LIMIT 1"
    );
    tx.query_row(&sql, params![lineage, signed(end)?], NodeRow::from_row)
        .optional()
        .map_err(db_error)?
        .ok_or_else(|| invalid("lineage index missing"))?
        .verify()
}
fn range_nodes(tx: &Transaction<'_>, plan: &SlicePlan) -> Result<Vec<Node>, Error> {
    // Find the final intersecting node using the unique (lineage,end)
    // index. Then scan exactly its bounded end interval, not all later rows.
    let cover:u64=tx.query_row("SELECT logical_end FROM agent_runtime_history_nodes_v1 WHERE lineage=?1 AND logical_end>=?2 AND logical_end<=?3 ORDER BY logical_end LIMIT 1",
        params![plan.lineage,signed(plan.end)?,signed(plan.head_end)?], |r|r.get(0)).optional().map_err(db_error)?
        .ok_or_else(||invalid("range closing node missing"))?;
    let sql = format!(
        "SELECT {NODE_COLS} FROM agent_runtime_history_nodes_v1 WHERE lineage=?1 AND logical_end>?2 AND logical_end<=?3 ORDER BY logical_end"
    );
    let mut stmt = tx.prepare_cached(&sql).map_err(db_error)?;
    let rows = stmt
        .query_map(
            params![plan.lineage, signed(plan.start)?, signed(cover)?],
            NodeRow::from_row,
        )
        .map_err(db_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_error)?;
    let nodes = rows
        .into_iter()
        .map(NodeRow::verify)
        .collect::<Result<Vec<_>, _>>()?;
    plan.verify_nodes(&nodes)?;
    Ok(nodes)
}
pub(super) fn blob(tx: &Transaction<'_>, id: &str) -> Result<Blob, Error> {
    let (bytes,len,count):(String,u64,u64)=tx.query_row("SELECT payload,byte_len,message_count FROM agent_runtime_history_blobs_v1 WHERE digest=?1",
        [id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional().map_err(db_error)?
        .ok_or_else(||invalid("referenced chunk missing"))?;
    if u64::try_from(bytes.len()).ok() != Some(len) {
        return Err(invalid("chunk indexed length changed"));
    }
    Ok(Blob {
        id: id.into(),
        bytes,
        count,
    })
}

fn put_blob(tx: &Transaction<'_>, blob: &Blob) -> Result<(), Error> {
    let len = i64::try_from(blob.bytes.len())
        .map_err(|_| invalid("chunk length exceeds durable range"))?;
    let inserted = tx.execute("INSERT INTO agent_runtime_history_blobs_v1(digest,byte_len,message_count,payload) VALUES(?1,?2,?3,?4) ON CONFLICT(digest) DO NOTHING",
        params![blob.id,len,signed(blob.count)?,blob.bytes]).map_err(db_error)?;
    if inserted == 0 {
        let existing = self::blob(tx, &blob.id)?;
        if existing.count != blob.count || existing.bytes != blob.bytes {
            return Err(invalid("immutable chunk collision"));
        }
    }
    Ok(())
}
fn put_node(tx: &Transaction<'_>, node: &Node) -> Result<(), Error> {
    let predecessor = node.previous().map(|p| p.node.as_str());
    let bound = node.previous().map(|p| signed(p.visible_end)).transpose()?;
    let inserted = tx.execute("INSERT INTO agent_runtime_history_nodes_v1(node_id,lineage,logical_start,logical_end,predecessor,predecessor_end,blob_digest,payload) VALUES(?1,?2,?3,?4,?5,?6,?7,?8) ON CONFLICT(node_id) DO NOTHING",
        params![node.id,node.lineage(),signed(node.start())?,signed(node.end())?,predecessor,bound,node.blob(),node.bytes]).map_err(db_error)?;
    if inserted == 0 && self::node(tx, &node.id)?.bytes != node.bytes {
        return Err(invalid("immutable node collision"));
    }
    Ok(())
}

/// Caller supplies an already admitted root; the existing Runtime must fence
/// this transaction and advance the checkpoint root before publishing the head.
pub(crate) fn append(
    tx: &Transaction<'_>,
    head: &Head,
    messages: &[Message],
    proofs: Vec<StoredContextSource>,
) -> Result<Head, Error> {
    require_foreign_keys(tx)?;
    let predecessor = head
        .prefix
        .as_ref()
        .map(|p| node(tx, &p.node))
        .transpose()?;
    let (record, new_node, next) = catalog::append(head, predecessor.as_ref(), messages, proofs)?;
    // Verify the actual new bytes/proofs at admission, never old payloads.
    new_node.verify_blob(&record)?;
    put_blob(tx, &record)?;
    put_node(tx, &new_node)?;
    Ok(next)
}
#[cfg(test)]
pub(crate) fn fork(
    tx: &Transaction<'_>,
    head: &Head,
    lineage: String,
    through: u64,
) -> Result<Head, Error> {
    let predecessor = head
        .prefix
        .as_ref()
        .map(|p| node(tx, &p.node))
        .transpose()?;
    head.fork(predecessor.as_ref(), lineage, through)
}

fn checkpoint_revision(tx: &Transaction<'_>, key: &str, revision: u64) -> Result<(), Error> {
    let stored: Option<u64> = tx
        .query_row(
            "SELECT revision FROM agent_runtime_checkpoints WHERE key=?1",
            [key],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_error)?;
    if stored != Some(revision) {
        return Err(invalid("checkpoint root revision changed"));
    }
    Ok(())
}
pub(crate) fn require_no_root(tx: &Transaction<'_>, key: &str) -> Result<(), Error> {
    if tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_runtime_history_roots_v1 WHERE checkpoint_key=?1)",
            [key],
            |r| r.get::<_, bool>(0),
        )
        .map_err(db_error)?
    {
        return Err(invalid("unexpected catalog root"));
    }
    Ok(())
}
pub(crate) fn remove_root(tx: &Transaction<'_>, key: &str, old: u64) -> Result<(), Error> {
    require_foreign_keys(tx)?;
    let changed = tx
        .execute(
            "DELETE FROM agent_runtime_history_roots_v1 WHERE checkpoint_key=?1 AND revision=?2",
            params![key, signed(old)?],
        )
        .map_err(db_error)?;
    if changed != 1 {
        return Err(invalid("catalog root removal CAS lost"));
    }
    Ok(())
}
pub(crate) fn publish_root(
    tx: &Transaction<'_>,
    key: &str,
    expected: Option<u64>,
    revision: u64,
    composition: &str,
    head: &Head,
) -> Result<(), Error> {
    require_foreign_keys(tx)?;
    checkpoint_revision(tx, key, revision)?;
    let predecessor = head
        .prefix
        .as_ref()
        .map(|p| node(tx, &p.node))
        .transpose()?;
    head.verify_node(predecessor.as_ref())?;
    let id = head.prefix.as_ref().map(|p| p.node.as_str());
    let visible = signed(head.visible_end())?;
    let changed = match expected {
        None => tx.execute("INSERT INTO agent_runtime_history_roots_v1(checkpoint_key,revision,composition,lineage,head_node,visible_end) VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(checkpoint_key) DO NOTHING",
            params![key,signed(revision)?,composition,head.lineage,id,visible]),
        Some(old) => tx.execute("UPDATE agent_runtime_history_roots_v1 SET revision=?1,composition=?2,lineage=?3,head_node=?4,visible_end=?5 WHERE checkpoint_key=?6 AND revision=?7",
            params![signed(revision)?,composition,head.lineage,id,visible,key,signed(old)?]),
    }.map_err(db_error)?;
    if changed != 1 {
        return Err(invalid("catalog root CAS lost"));
    }
    Ok(())
}
/// Private receipt of the transaction's current root. A caller must have
/// already checked the actual Runtime lease/read authorization and envelope.
pub(crate) struct RootRead<'a, 'conn> {
    tx: &'a Transaction<'conn>,
    head: Head,
}
pub(crate) fn verify_root<'a, 'conn>(
    tx: &'a Transaction<'conn>,
    key: &str,
    revision: u64,
    composition: &str,
    expected: &Head,
) -> Result<RootRead<'a, 'conn>, Error> {
    require_foreign_keys(tx)?;
    checkpoint_revision(tx, key, revision)?;
    let row:(u64,String,String,Option<String>,u64)=tx.query_row("SELECT revision,composition,lineage,head_node,visible_end FROM agent_runtime_history_roots_v1 WHERE checkpoint_key=?1",
        [key],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).optional().map_err(db_error)?
        .ok_or_else(||invalid("catalog root missing"))?;
    let (rev, comp, lineage, id, visible) = row;
    let head = Head {
        lineage,
        prefix: id.map(|node| Link {
            node,
            visible_end: visible,
        }),
    };
    if rev != revision || comp != composition || &head != expected || head.visible_end() != visible
    {
        return Err(invalid("catalog root authority or head changed"));
    }
    let previous = head
        .prefix
        .as_ref()
        .map(|p| node(tx, &p.node))
        .transpose()?;
    head.verify_node(previous.as_ref())?;
    Ok(RootRead { tx, head })
}
#[derive(Default, Debug)]
pub(crate) struct ReadStats {
    pub(crate) metadata_queries: u64,
    pub(crate) nodes: u64,
    pub(crate) chunks: u64,
    pub(crate) payload_bytes: u64,
}
impl RootRead<'_, '_> {
    pub(crate) fn range(&self, start: u64, end: u64) -> Result<(Vec<Message>, ReadStats), Error> {
        let previous = self
            .head
            .prefix
            .as_ref()
            .map(|p| node(self.tx, &p.node))
            .transpose()?;
        let mut walk = RangeWalk::new(&self.head, previous.as_ref(), start, end)?;
        let mut spans = Vec::new();
        let mut stats = ReadStats {
            metadata_queries: u64::from(previous.is_some()),
            ..Default::default()
        };
        while let Some(link) = walk.next() {
            let current = node(self.tx, &link.node)?;
            let first = first_node(self.tx, current.lineage(), current.end())?;
            stats.metadata_queries += 2;
            if let Some(plan) = walk.descend(&current, &first)? {
                let nodes = range_nodes(self.tx, &plan)?;
                stats.metadata_queries += 2;
                stats.nodes += nodes.len() as u64;
                let mut messages = Vec::new();
                for node in nodes {
                    let blob = blob(self.tx, node.blob())?;
                    stats.chunks += 1;
                    stats.payload_bytes += u64::try_from(blob.bytes.len())
                        .map_err(|_| invalid("read byte count overflow"))?;
                    messages.extend(plan.select(&node, &blob)?);
                }
                spans.push(messages);
            }
        }
        let messages: Vec<_> = spans.into_iter().rev().flatten().collect();
        if u64::try_from(messages.len()).ok() != Some(end - start) {
            return Err(invalid("range coverage differs"));
        }
        Ok((messages, stats))
    }
}

#[cfg(test)]
mod tests;
