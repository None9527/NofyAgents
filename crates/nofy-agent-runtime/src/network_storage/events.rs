//! Native committed root event journal. Per-root allocation occurs under the
//! same root/thread transaction, so no sequence can appear committed out of
//! order; stable keys preserve their original digest across worker restarts.
use super::*;
use crate::{
    agent::RunEvent,
    events::{EventEnvelope, EventHistoryReader, EventScope},
    runtime_contract::EventBatch,
};

impl NetworkRuntimeCore {
    pub(super) async fn append_events_in_tx(
        &self,
        tx: &mut NativeTransaction<'_>,
        root: &str,
        events: Vec<(EventEnvelope, Option<(String, String)>)>,
    ) -> Result<Vec<u64>, Error> {
        if events.is_empty() {
            return Ok(Vec::new());
        }
        let hash = digest_key(root);
        let insert = self.query(
            concat!(
                "INSERT INTO nofy_runtime_event_heads_v1(root_hash,root_i",
                "d,event_cursor) VALUES($1,$2,0) ON CONFLICT(root_hash) ",
                "DO NOTHING",
            ),
            concat!(
                "INSERT INTO nofy_runtime_event_heads_v1(root_hash,root_i",
                "d,event_cursor) VALUES(?,?,0) ON DUPLICATE KEY UPDATE ",
                "root_hash=root_hash",
            ),
        );
        sqlx::query(insert)
            .bind(&hash)
            .bind(root)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        let select = self.query(
            concat!(
                "SELECT root_id,event_cursor FROM ",
                "nofy_runtime_event_heads_v1 WHERE root_hash=$1 FOR ",
                "UPDATE",
            ),
            concat!(
                "SELECT root_id,event_cursor FROM ",
                "nofy_runtime_event_heads_v1 WHERE root_hash=? FOR UPDATE",
            ),
        );
        let head = sqlx::query(select)
            .bind(&hash)
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
        let original: String = head.try_get("root_id").map_err(db_error)?;
        let mut cursor: i64 = head.try_get("event_cursor").map_err(db_error)?;
        if original != root || cursor < 0 {
            return Err(invalid("event journal identity changed"));
        }
        let original_cursor = cursor;
        let mut cursors = Vec::with_capacity(events.len());
        for (mut envelope, stable) in events {
            if envelope.version != 1 || envelope.cursor != 0 || envelope.scope.root_run_id != root {
                return Err(invalid("event root/version changed"));
            }
            let (key, key_hash, digest) = if let Some((key, digest)) = stable {
                if key.is_empty() || key.len() > 16384 {
                    return Err(invalid("stable event key must fit 16 KiB"));
                }
                let key_hash = digest_key(&key);
                let stmt = self.query(
                    concat!(
                        "SELECT original_key,digest,event_seq FROM ",
                        "nofy_runtime_events_v1 WHERE root_hash=$1 AND ",
                        "key_hash=$2",
                    ),
                    concat!(
                        "SELECT original_key,digest,event_seq FROM ",
                        "nofy_runtime_events_v1 WHERE root_hash=? AND key_hash=?",
                    ),
                );
                if let Some(old) = sqlx::query(stmt)
                    .bind(&hash)
                    .bind(&key_hash)
                    .fetch_optional(&mut **tx)
                    .await
                    .map_err(db_error)?
                {
                    let original: Option<String> = old.try_get("original_key").map_err(db_error)?;
                    let previous: Option<String> = old.try_get("digest").map_err(db_error)?;
                    let sequence: i64 = old.try_get("event_seq").map_err(db_error)?;
                    if original.as_deref() != Some(&key)
                        || previous.as_deref() != Some(&digest)
                        || sequence <= 0
                        || sequence > cursor
                    {
                        return Err(invalid(
                            "stable event key reused with changed scope/payload",
                        ));
                    }
                    cursors.push(sequence as u64);
                    continue;
                }
                (Some(key), Some(key_hash), Some(digest))
            } else {
                (None, None, None)
            };
            cursor = cursor
                .checked_add(1)
                .ok_or_else(|| invalid("root event cursor exhausted"))?;
            envelope.cursor = cursor as u64;
            self.guard_reclaimed_event(tx, &envelope.event).await?;
            let stmt = self.query(
                concat!(
                    "INSERT INTO nofy_runtime_events_v1(root_hash,event_seq,k",
                    "ey_hash,original_key,digest,payload) ",
                    "VALUES($1,$2,$3,$4,$5,$6)",
                ),
                concat!(
                    "INSERT INTO nofy_runtime_events_v1(root_hash,event_seq,k",
                    "ey_hash,original_key,digest,payload) VALUES(?,?,?,?,?,?)",
                ),
            );
            sqlx::query(stmt)
                .bind(&hash)
                .bind(cursor)
                .bind(key_hash)
                .bind(key)
                .bind(digest)
                .bind(encode(&envelope)?)
                .execute(&mut **tx)
                .await
                .map_err(db_error)?;
            cursors.push(cursor as u64);
        }
        if cursor != original_cursor {
            let stmt = self.query(
                concat!(
                    "UPDATE nofy_runtime_event_heads_v1 SET event_cursor=$1 ",
                    "WHERE root_hash=$2 AND event_cursor=$3",
                ),
                concat!(
                    "UPDATE nofy_runtime_event_heads_v1 SET event_cursor=? ",
                    "WHERE root_hash=? AND event_cursor=?",
                ),
            );
            let changed = sqlx::query(stmt)
                .bind(cursor)
                .bind(&hash)
                .bind(original_cursor)
                .execute(&mut **tx)
                .await
                .map_err(db_error)?
                .rows_affected();
            if changed != 1 {
                return Err(invalid("root event cursor changed"));
            }
            tx.note_event(root);
        }
        Ok(cursors)
    }

    pub async fn append_event_batch(
        &self,
        lease: &Lease,
        root: &str,
        events: EventBatch,
    ) -> Result<Vec<u64>, Error> {
        let mut tx = self.begin().await?;
        self.check_root(&mut tx, lease, root).await?;
        let envelopes = events
            .into_iter()
            .map(|(mut scope, event, timestamp_ms)| {
                scope.root_run_id = root.into();
                (
                    EventEnvelope {
                        version: 1,
                        cursor: 0,
                        timestamp_ms,
                        scope,
                        event,
                    },
                    None,
                )
            })
            .collect();
        let cursors = self.append_events_in_tx(&mut tx, root, envelopes).await?;
        self.check_lease(&mut tx, lease).await?;
        tx.commit().await?;
        Ok(cursors)
    }

    pub async fn append_stable_event(
        &self,
        lease: &Lease,
        root: &str,
        mut scope: EventScope,
        event: RunEvent,
        key: String,
        timestamp_ms: u64,
    ) -> Result<(), Error> {
        scope.root_run_id = root.into();
        let digest = format!(
            "{:x}",
            Sha256::digest(
                serde_json::to_vec(&(&scope, &event))
                    .map_err(|_| invalid("stable event serialization"))?
            )
        );
        let mut tx = self.begin().await?;
        self.check_root(&mut tx, lease, root).await?;
        self.append_events_in_tx(
            &mut tx,
            root,
            vec![(
                EventEnvelope {
                    version: 1,
                    cursor: 0,
                    timestamp_ms,
                    scope,
                    event,
                },
                Some((key, digest)),
            )],
        )
        .await?;
        self.check_lease(&mut tx, lease).await?;
        tx.commit().await
    }
}

#[async_trait::async_trait]
impl EventHistoryReader for NetworkRuntimeCore {
    async fn read_page(
        &self,
        root: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<EventEnvelope>, Error> {
        if !(1..=1000).contains(&limit) {
            return Err(invalid("event page limit must be 1..=1000"));
        }
        let after = i64::try_from(after).map_err(|_| invalid("event cursor out of range"))?;
        let limit = i64::try_from(limit).map_err(|_| invalid("event limit out of range"))?;
        let mut tx = self.begin().await?;
        let stmt = self.query(
            concat!(
                "SELECT event_seq,payload FROM nofy_runtime_events_v1 ",
                "WHERE root_hash=$1 AND event_seq>$2 ORDER BY event_seq ",
                "LIMIT $3",
            ),
            concat!(
                "SELECT event_seq,payload FROM nofy_runtime_events_v1 ",
                "WHERE root_hash=? AND event_seq>? ORDER BY event_seq ",
                "LIMIT ?",
            ),
        );
        let rows = sqlx::query(stmt)
            .bind(digest_key(root))
            .bind(after)
            .bind(limit)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_error)?;
        let mut events = Vec::with_capacity(rows.len());
        let mut previous = after;
        for row in rows {
            let cursor: i64 = row.try_get("event_seq").map_err(db_error)?;
            let envelope: EventEnvelope =
                decode(&row.try_get::<String, _>("payload").map_err(db_error)?)?;
            if cursor <= previous
                || envelope.version != 1
                || envelope.scope.root_run_id != root
                || i64::try_from(envelope.cursor).ok() != Some(cursor)
            {
                return Err(invalid("event journal cursor or scope changed"));
            }
            previous = cursor;
            events.push(envelope);
        }
        tx.commit().await?;
        Ok(events)
    }
}
