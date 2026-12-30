use crate::{Checkpoint, Checkpointer, Error, RunState};
use serde::{Serialize, de::DeserializeOwned};
use std::sync::Arc;

pub(super) struct Journal<T> {
    pub value: T,
    store: Option<Arc<dyn Checkpointer>>,
    key: String,
    composition: String,
    revision: Option<u64>,
}
impl<T: Default + Serialize + DeserializeOwned> Journal<T> {
    pub async fn open(
        store: Option<Arc<dyn Checkpointer>>,
        key: String,
        composition: String,
    ) -> Result<Self, Error> {
        let checkpoint = if let Some(store) = &store {
            store.load(&key).await?
        } else {
            None
        };
        if checkpoint
            .as_ref()
            .is_some_and(|c| c.version != 1 || c.composition != composition)
        {
            return Err(Error::Checkpoint(
                "collaboration journal composition mismatch".into(),
            ));
        }
        let revision = checkpoint.as_ref().map(|c| c.revision);
        let value = checkpoint
            .map(|c| serde_json::from_value(c.state.data))
            .transpose()
            .map_err(|e| Error::Checkpoint(e.to_string()))?
            .unwrap_or_default();
        Ok(Self {
            value,
            store,
            key,
            composition,
            revision,
        })
    }
    pub async fn commit(&mut self) -> Result<(), Error> {
        let Some(store) = &self.store else {
            return Ok(());
        };
        let next =
            self.revision.unwrap_or(0).checked_add(1).ok_or_else(|| {
                Error::Checkpoint("collaboration journal revision exhausted".into())
            })?;
        store
            .save(
                &self.key,
                self.revision,
                Checkpoint {
                    version: 1,
                    revision: next,
                    composition: self.composition.clone(),
                    state: RunState {
                        data: serde_json::to_value(&self.value)
                            .map_err(|e| Error::Checkpoint(e.to_string()))?,
                        complete: true,
                        ..Default::default()
                    },
                },
            )
            .await?;
        self.revision = Some(next);
        Ok(())
    }
}

// Native row collections keep the legacy checkpoint key as a small CAS
// marker. All associated records are ordinary authority checkpoints.
use crate::state::CheckpointWrite;
use tokio::sync::Notify;

pub(super) struct NativeJournal {
    store: Arc<dyn Checkpointer>,
    key: String,
    composition: String,
    format: &'static str,
    revision: Option<u64>,
    failure: Option<String>,
}
impl NativeJournal {
    pub async fn open<M: Default + DeserializeOwned, L: DeserializeOwned>(
        store: Arc<dyn Checkpointer>,
        key: String,
        composition: String,
        format: &'static str,
    ) -> Result<(Self, M, Option<L>), Error> {
        let checkpoint = store.load(&key).await?;
        let mut journal = Self {
            store,
            key,
            composition,
            format,
            revision: None,
            failure: None,
        };
        let Some(cp) = checkpoint else {
            return Ok((journal, M::default(), None));
        };
        journal.validate(&cp)?;
        journal.revision = Some(cp.revision);
        let data = cp.state.data;
        if data.get("format").is_some() {
            if data.get("format").and_then(serde_json::Value::as_str) != Some(format) {
                return Err(Error::Checkpoint(
                    "collaboration journal format mismatch".into(),
                ));
            }
            let header = serde_json::from_value(
                data.get("header")
                    .cloned()
                    .ok_or_else(|| Error::Checkpoint("collaboration header missing".into()))?,
            )
            .map_err(codec)?;
            Ok((journal, header, None))
        } else {
            Ok((
                journal,
                M::default(),
                Some(serde_json::from_value(data).map_err(codec)?),
            ))
        }
    }
    pub fn check(&self) -> Result<(), Error> {
        if let Some(error) = &self.failure {
            Err(Error::Checkpoint(error.clone()))
        } else {
            Ok(())
        }
    }
    pub fn poison(&mut self, error: String) {
        self.failure = Some(error);
    }
    pub fn key(&self, kind: &str, id: &str) -> String {
        crate::identity::key_hash(
            "collaboration-record-v2",
            &[&self.key, &self.composition, kind, id],
        )
    }
    fn validate(&self, cp: &Checkpoint) -> Result<(), Error> {
        if cp.version != 1 || cp.composition != self.composition || cp.revision == 0 {
            return Err(Error::Checkpoint(
                "collaboration checkpoint identity changed".into(),
            ));
        }
        Ok(())
    }
    pub async fn load(&self, key: &str) -> Result<Option<Checkpoint>, Error> {
        self.load_batch(&[key.to_owned()])
            .await?
            .pop()
            .ok_or_else(|| codec("collaboration batch record missing"))
    }
    pub async fn load_batch(&self, keys: &[String]) -> Result<Vec<Option<Checkpoint>>, Error> {
        self.check()?;
        let mut request = Vec::with_capacity(keys.len() + 1);
        request.extend_from_slice(keys);
        request.push(self.key.clone());
        let mut rows = self.store.load_batch(&request).await?;
        if rows.len() != request.len() {
            return Err(Error::Checkpoint(
                "collaboration batch response cardinality changed".into(),
            ));
        }
        let marker = rows
            .pop()
            .ok_or_else(|| codec("collaboration batch marker missing"))?;
        if marker.as_ref().map(|cp| cp.revision) != self.revision {
            return Err(Error::Checkpoint(
                "collaboration ownership changed; reopen required".into(),
            ));
        }
        if let Some(marker) = marker {
            self.validate(&marker)?;
        }
        for row in rows.iter().flatten() {
            self.validate(row)?;
        }
        Ok(rows)
    }
    pub fn write<T: Serialize>(
        &self,
        key: String,
        expected: Option<u64>,
        value: &T,
    ) -> Result<CheckpointWrite, Error> {
        self.write_state(
            key,
            expected,
            RunState {
                data: serde_json::to_value(value).map_err(codec)?,
                complete: true,
                ..Default::default()
            },
        )
    }
    pub fn write_state(
        &self,
        key: String,
        expected: Option<u64>,
        state: RunState,
    ) -> Result<CheckpointWrite, Error> {
        let revision = expected
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| Error::Checkpoint("collaboration revision exhausted".into()))?;
        Ok(CheckpointWrite {
            key,
            expected,
            checkpoint: Checkpoint {
                version: 1,
                revision,
                composition: self.composition.clone(),
                state,
            },
        })
    }
    pub async fn commit<M: Serialize>(
        &mut self,
        header: &M,
        writes: Vec<CheckpointWrite>,
        notify: &Notify,
    ) -> Result<(), Error> {
        self.commit_using(header, writes, notify, |store, writes| async move {
            store.save_batch(writes).await
        })
        .await
    }
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub fn supports_frozen_snapshot(&self) -> bool {
        self.store.supports_frozen_snapshot_batch()
    }
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub fn frozen_write(
        &self,
        key: String,
        source: &crate::context::FrozenToolHistorySource,
    ) -> crate::state::FrozenSnapshotWrite {
        crate::state::FrozenSnapshotWrite {
            source: source.seal.clone(),
            key,
            composition: self.composition.clone(),
        }
    }
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub async fn commit_frozen<M: Serialize>(
        &mut self,
        header: &M,
        writes: Vec<CheckpointWrite>,
        notify: &Notify,
        snapshot: crate::state::FrozenSnapshotWrite,
    ) -> Result<(), Error> {
        self.commit_using(header, writes, notify, |store, writes| async move {
            store.save_frozen_snapshot_batch(snapshot, writes).await
        })
        .await
    }
    async fn commit_using<M, F, Fut>(
        &mut self,
        header: &M,
        mut writes: Vec<CheckpointWrite>,
        notify: &Notify,
        persist: F,
    ) -> Result<(), Error>
    where
        M: Serialize,
        F: FnOnce(Arc<dyn Checkpointer>, Vec<CheckpointWrite>) -> Fut,
        Fut: std::future::Future<Output = Result<(), Error>>,
    {
        self.check()?;
        let marker = self.write(
            self.key.clone(),
            self.revision,
            &serde_json::json!({"format":self.format,"header":header}),
        )?;
        let revision = marker.checkpoint.revision;
        writes.push(marker);
        self.failure = Some(
            "collaboration persistence interrupted before acknowledgement; reopen required".into(),
        );
        struct Wake<'a>(&'a Notify);
        impl Drop for Wake<'_> {
            fn drop(&mut self) {
                self.0.notify_waiters();
            }
        }
        let _wake = Wake(notify);
        match persist(self.store.clone(), writes).await {
            Ok(()) => {
                self.revision = Some(revision);
                self.failure = None;
                Ok(())
            }
            Err(error) => {
                self.failure = Some(error.to_string());
                Err(error)
            }
        }
    }
}
pub(super) fn codec(error: impl std::fmt::Display) -> Error {
    Error::Checkpoint(format!("collaboration record: {error}"))
}
pub(super) fn required(cp: Option<Checkpoint>) -> Result<Checkpoint, Error> {
    cp.ok_or_else(|| Error::Checkpoint("collaboration record missing".into()))
}
pub(super) fn decode<T: DeserializeOwned>(cp: Checkpoint) -> Result<T, Error> {
    serde_json::from_value(cp.state.data).map_err(codec)
}
pub(super) fn decode_immutable<T: DeserializeOwned>(cp: Checkpoint) -> Result<T, Error> {
    if cp.revision != 1 {
        return Err(codec("immutable collaboration record revision changed"));
    }
    decode(cp)
}
pub(super) fn page_bounds(
    after: u64,
    end: u64,
    limit: usize,
) -> Result<std::ops::RangeInclusive<u64>, Error> {
    if limit == 0 || limit > 256 {
        return Err(Error::Tool("page limit must be 1..256".into()));
    }
    if after >= end {
        return Ok(std::ops::RangeInclusive::new(1, 0));
    }
    Ok(after + 1..=end.min(after.saturating_add(limit as u64)))
}
