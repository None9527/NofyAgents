//! SQLite checkpoint serialization, CAS writes, immutable history archival, and Checkpointer impls.
use super::{SqliteStore, check_lease, db_error, history_catalog, media_stage};
use crate::lease::Lease;
use crate::{Checkpoint, Checkpointer, Error};
use rusqlite::{OptionalExtension, Transaction, params};

#[derive(Clone)]
pub struct GuardedCheckpointer {
    pub(crate) store: SqliteStore,
    pub(crate) lease: Lease,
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

impl SqliteStore {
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
