//! Streaming private-directory backend. Atomic durable create uses nofy-fs
//! platform helpers; no Linux-specific file semantics or path from a model.
use super::*;
use futures::{StreamExt, stream};
use sha2::{Digest, Sha256};
use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

#[derive(Clone)]
pub struct LocalMediaBlobStore {
    directory: PathBuf,
    _guard: Arc<nofy_fs::private::PrivateDirGuard>,
}
fn storage(error: io::Error) -> Error {
    Error::Checkpoint(format!("media blob storage: {:?}", error.kind()))
}
fn join(error: tokio::task::JoinError) -> Error {
    Error::Checkpoint(format!("media blob worker: {error}"))
}
impl LocalMediaBlobStore {
    pub fn open(directory: &Path) -> Result<Self, Error> {
        let guard = nofy_fs::private::ensure_private_dir(directory).map_err(storage)?;
        let directory = directory.canonicalize().map_err(storage)?;
        Ok(Self {
            directory,
            _guard: Arc::new(guard),
        })
    }
    /// Open a Host-managed store with an independent, durable physical identity.
    /// The identity travels with the directory during an intentional media
    /// migration. Neither the Runtime database identity nor its path names it.
    pub fn open_managed(directory: &Path) -> Result<(Self, String), Error> {
        let store = Self::open(directory)?;
        let identity = store.load_or_create_identity()?;
        Ok((store, identity))
    }

    fn load_or_create_identity(&self) -> Result<String, Error> {
        use std::io::{Read, Write};

        let path = self.directory.join("store.identity");
        let read = || -> io::Result<String> {
            let mut file =
                nofy_fs::open_no_follow_nonblocking(std::fs::OpenOptions::new().read(true), &path)?;
            nofy_fs::private::verify_private_open_file(&file, &path)?;
            let mut text = String::new();
            (&mut file).take(37).read_to_string(&mut text)?;
            Ok(text)
        };
        let value = match read() {
            Ok(value) => value,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // A lost marker must not quietly relabel a directory of
                // existing originals. Another opener may be creating the
                // marker concurrently, so retry read before refusing it.
                let mut has_blobs = false;
                for entry in std::fs::read_dir(&self.directory).map_err(storage)? {
                    let entry = entry.map_err(storage)?;
                    if entry.path().extension().is_some_and(|ext| ext == "blob") {
                        has_blobs = true;
                        break;
                    }
                }
                if has_blobs {
                    read().map_err(storage)?
                } else {
                    let id = MediaIncarnation::new();
                    let mut temp =
                        tempfile::NamedTempFile::new_in(&self.directory).map_err(storage)?;
                    nofy_fs::private::verify_private_open_file(temp.as_file(), temp.path())
                        .map_err(storage)?;
                    temp.write_all(id.as_str().as_bytes()).map_err(storage)?;
                    temp.as_file().sync_all().map_err(storage)?;
                    match nofy_fs::durable::persist_new_file(temp, &path) {
                        Ok(()) => id.as_str().to_owned(),
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                            read().map_err(storage)?
                        }
                        Err(error) => return Err(storage(error)),
                    }
                }
            }
            Err(error) => return Err(storage(error)),
        };
        let identity = MediaIncarnation::parse(value)?;
        // Also flush a concurrent winner's directory entry if it has not
        // yet acknowledged its own sync.
        nofy_fs::durable::sync_directory(&self.directory).map_err(storage)?;
        Ok(format!("local-media/v1:{}", identity.as_str()))
    }

    fn path(&self, blob: &MediaBlob) -> Result<PathBuf, Error> {
        blob.validate()?;
        self.incarnation_path(blob.incarnation())
    }
    fn incarnation_path(&self, incarnation: &MediaIncarnation) -> Result<PathBuf, Error> {
        incarnation.validate()?;
        Ok(self
            .directory
            .join(format!("{}.blob", incarnation.as_str())))
    }
}
#[async_trait]
impl MediaBlobStore for LocalMediaBlobStore {
    async fn ingest(
        &self,
        incarnation: &MediaIncarnation,
        mut source: MediaByteStream,
        max_bytes: Option<u64>,
    ) -> Result<MediaBlob, Error> {
        let path = self.incarnation_path(incarnation)?;
        let dir = self.directory.clone();
        let guard = self._guard.clone();
        let temp = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let temp = tempfile::NamedTempFile::new_in(dir)?;
            nofy_fs::private::verify_private_open_file(temp.as_file(), temp.path())?;
            Ok::<_, io::Error>(temp)
        })
        .await
        .map_err(join)?
        .map_err(storage)?;
        let mut file = tokio::fs::File::from_std(temp.as_file().try_clone().map_err(storage)?);
        let mut whole = Sha256::new();
        let mut chunk = Sha256::new();
        let mut chunk_used = 0usize;
        let mut hashes = Vec::new();
        let mut total = 0u64;
        while let Some(block) = source.next().await {
            let block = block?;
            total = total
                .checked_add(block.len() as u64)
                .ok_or_else(|| invalid("length overflow"))?;
            if max_bytes.is_some_and(|max| total > max) {
                return Err(invalid("ingest resource limit exceeded"));
            }
            whole.update(&block);
            let mut bytes = block.as_slice();
            while !bytes.is_empty() {
                let amount = (MEDIA_INTEGRITY_CHUNK - chunk_used).min(bytes.len());
                let (selected, rest) = bytes
                    .split_at_checked(amount)
                    .ok_or_else(|| invalid("integrity chunk boundary"))?;
                chunk.update(selected);
                chunk_used += amount;
                bytes = rest;
                if chunk_used == MEDIA_INTEGRITY_CHUNK {
                    hashes.push(format!("{:x}", chunk.finalize_reset()));
                    chunk_used = 0;
                }
            }
            file.write_all(&block).await.map_err(storage)?;
        }
        if chunk_used > 0 {
            hashes.push(format!("{:x}", chunk.finalize()));
        }
        let blob = MediaBlob::from_verified_parts(
            incarnation.clone(),
            format!("{:x}", whole.finalize()),
            total,
            hashes,
        )?;
        file.flush().await.map_err(storage)?;
        file.sync_all().await.map_err(storage)?;
        drop(file);
        let directory = self.directory.clone();
        let guard = self._guard.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            nofy_fs::durable::persist_new_file(temp, &path).map_err(storage)?;
            nofy_fs::durable::sync_directory(&directory).map_err(storage)
        })
        .await
        .map_err(join)??;
        Ok(blob)
    }

    async fn ingest_with_closure(
        &self,
        ticket: &MediaStageTicket,
        source: MediaByteStream,
        max_bytes: Option<u64>,
    ) -> Result<(MediaBlob, Option<MediaWriterClosure>), Error> {
        // Successful ingest awaits flush, sync, descriptor drop, and blocking
        // durable publish. Error or cancellation yields no closure assertion.
        let blob = self.ingest(ticket.incarnation(), source, max_bytes).await?;
        let receipt = MediaWriterClosure::attest_completed(ticket, &blob)?;
        Ok((blob, Some(receipt)))
    }

    async fn read_range(
        &self,
        blob: &MediaBlob,
        range: Range<u64>,
    ) -> Result<MediaByteStream, Error> {
        blob.validate_range(&range)?;
        let path = self.path(blob)?;
        let expected = blob.byte_len;
        let guard = self._guard.clone();
        let file = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let file =
                nofy_fs::open_no_follow_nonblocking(std::fs::OpenOptions::new().read(true), &path)
                    .map_err(storage)?;
            nofy_fs::private::verify_private_open_file(&file, &path).map_err(storage)?;
            if file.metadata().map_err(storage)?.len() != expected {
                return Err(invalid("stored byte length changed"));
            }
            Ok(file)
        })
        .await
        .map_err(join)??;
        let file = tokio::fs::File::from_std(file);
        let blob = Arc::new(blob.clone());
        let start = range.start;
        let guard = self._guard.clone();
        let state = (file, blob, range, start, guard);
        Ok(Box::pin(stream::try_unfold(
            state,
            |(mut file, blob, range, cursor, guard)| async move {
                if cursor >= range.end {
                    return Ok(None);
                }
                let stride = MEDIA_INTEGRITY_CHUNK as u64;
                let index = cursor / stride;
                let offset = index * stride;
                let end = offset.saturating_add(stride).min(blob.byte_len);
                let len = (end - offset) as usize;
                let mut bytes = vec![0; len];
                file.seek(io::SeekFrom::Start(offset))
                    .await
                    .map_err(storage)?;
                file.read_exact(&mut bytes).await.map_err(storage)?;
                let observed = format!("{:x}", Sha256::digest(&bytes));
                if blob.chunk_sha256.get(index as usize) != Some(&observed) {
                    return Err(invalid("range chunk digest changed"));
                }
                let until = end.min(range.end);
                let start = (cursor - offset) as usize;
                let finish = (until - offset) as usize;
                let selected = if start == 0 && finish == len {
                    bytes
                } else {
                    bytes
                        .get(start..finish)
                        .ok_or_else(|| invalid("selected chunk range"))?
                        .to_vec()
                };
                Ok(Some((selected, (file, blob, range, until, guard))))
            },
        )))
    }

    fn supports_reclamation(&self) -> bool {
        true
    }

    async fn delete_incarnation(&self, incarnation: &MediaIncarnation) -> Result<(), Error> {
        let path = self.incarnation_path(incarnation)?;
        let directory = self.directory.clone();
        let guard = self._guard.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(storage(e)),
            }
            nofy_fs::durable::sync_directory(&directory).map_err(storage)
        })
        .await
        .map_err(join)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::TryStreamExt;
    use std::io::{Seek, Write};

    fn source(blocks: Vec<Vec<u8>>) -> MediaByteStream {
        Box::pin(stream::iter(blocks.into_iter().map(Ok)))
    }
    async fn collect(
        store: &LocalMediaBlobStore,
        blob: &MediaBlob,
        range: Range<u64>,
    ) -> Result<Vec<u8>, Error> {
        let chunks: Vec<Vec<u8>> = store.read_range(blob, range).await?.try_collect().await?;
        Ok(chunks.into_iter().flatten().collect())
    }
    #[tokio::test]
    async fn managed_identity_is_durable_distinct_and_never_relabels_existing_blobs() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("media");
        let (a, b) = std::thread::scope(|scope| {
            let a = scope.spawn(|| LocalMediaBlobStore::open_managed(&path).unwrap());
            let b = scope.spawn(|| LocalMediaBlobStore::open_managed(&path).unwrap());
            (a.join().unwrap(), b.join().unwrap())
        });
        assert_eq!(a.1, b.1);
        let other = LocalMediaBlobStore::open_managed(&root.path().join("other")).unwrap();
        assert_ne!(a.1, other.1);
        let blob =
            a.0.ingest(
                &MediaIncarnation::new(),
                source(vec![b"original".to_vec()]),
                None,
            )
            .await
            .unwrap();
        let identity = a.1;
        drop(a.0);
        drop(b);
        let (reopened, observed) = LocalMediaBlobStore::open_managed(&path).unwrap();
        assert_eq!(observed, identity);
        assert_eq!(
            collect(&reopened, &blob, 0..blob.byte_len()).await.unwrap(),
            b"original"
        );
        drop(reopened);
        let marker = path.join("store.identity");
        std::fs::write(&marker, b"incorrect").unwrap();
        assert!(LocalMediaBlobStore::open_managed(&path).is_err());
        std::fs::remove_file(&marker).unwrap();
        assert!(LocalMediaBlobStore::open_managed(&path).is_err());
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn streaming_ranges_reopen_and_corruption_detection() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("media");
        let store = LocalMediaBlobStore::open(&path).unwrap();
        let data: Vec<u8> = (0..(MEDIA_INTEGRITY_CHUNK * 2 + 37))
            .map(|i| (i % 251) as u8)
            .collect();
        let split = MEDIA_INTEGRITY_CHUNK - 19;
        let blob = store
            .ingest(
                &MediaIncarnation::new(),
                source(vec![data[..split].to_vec(), data[split..].to_vec()]),
                None,
            )
            .await
            .unwrap();
        assert_eq!(blob.sha256(), format!("{:x}", Sha256::digest(&data)));
        assert_eq!(blob.chunk_sha256().len(), 3);
        let recovered: MediaBlob =
            serde_json::from_slice(&serde_json::to_vec(&blob).unwrap()).unwrap();
        assert_eq!(recovered, blob);
        drop(store);
        let store = LocalMediaBlobStore::open(&path).unwrap();
        let start = MEDIA_INTEGRITY_CHUNK - 13;
        let end = MEDIA_INTEGRITY_CHUNK + 53;
        assert_eq!(
            collect(&store, &recovered, start as u64..end as u64)
                .await
                .unwrap(),
            data[start..end]
        );
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(store.path(&blob).unwrap())
            .unwrap();
        file.seek(io::SeekFrom::Start(MEDIA_INTEGRITY_CHUNK as u64 + 7))
            .unwrap();
        file.write_all(&[255]).unwrap();
        file.sync_all().unwrap();
        drop(file);
        assert_eq!(collect(&store, &blob, 0..77).await.unwrap(), data[..77]);
        assert!(
            collect(&store, &blob, start as u64..end as u64)
                .await
                .is_err()
        );
        assert!(blob.validate_range(&(0..blob.byte_len() + 1)).is_err());
    }

    #[tokio::test]
    async fn stale_delete_cannot_touch_reingested_content() {
        let temp = tempfile::tempdir().unwrap();
        let store = LocalMediaBlobStore::open(&temp.path().join("media")).unwrap();
        let old = store
            .ingest(
                &MediaIncarnation::new(),
                source(vec![b"same bytes".to_vec()]),
                None,
            )
            .await
            .unwrap();
        store.delete_incarnation(old.incarnation()).await.unwrap();
        let new = store
            .ingest(
                &MediaIncarnation::new(),
                source(vec![b"same bytes".to_vec()]),
                None,
            )
            .await
            .unwrap();
        assert_eq!(old.sha256(), new.sha256());
        assert_ne!(old.incarnation(), new.incarnation());
        store.delete_incarnation(old.incarnation()).await.unwrap();
        assert!(store.read_range(&old, 0..old.byte_len()).await.is_err());
        assert_eq!(
            collect(&store, &new, 0..new.byte_len()).await.unwrap(),
            b"same bytes"
        );
    }

    #[tokio::test]
    async fn reserved_incarnation_survives_lost_publish_ack() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("media");
        let store = LocalMediaBlobStore::open(&path).unwrap();
        let staging = MediaIncarnation::new();
        let blob = store
            .ingest(&staging, source(vec![b"original".to_vec()]), None)
            .await
            .unwrap();
        assert_eq!(blob.incarnation(), &staging);
        assert!(
            store
                .ingest(&staging, source(vec![b"replaced".to_vec()]), None)
                .await
                .is_err()
        );
        assert_eq!(
            collect(&store, &blob, 0..blob.byte_len()).await.unwrap(),
            b"original"
        );
        drop(store);
        let reopened = LocalMediaBlobStore::open(&path).unwrap();
        // A catalog knows the reserved locator without needing the lost blob
        // receipt. Only after its authority fences the orphan can it delete.
        reopened.delete_incarnation(&staging).await.unwrap();
        assert_eq!(std::fs::read_dir(&path).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn failed_ingest_does_not_publish_or_leak_temporary_files() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("media");
        let store = LocalMediaBlobStore::open(&path).unwrap();
        assert!(
            store
                .ingest(
                    &MediaIncarnation::new(),
                    source(vec![vec![0; 17]]),
                    Some(16)
                )
                .await
                .is_err()
        );
        let interrupted = Box::pin(stream::iter(vec![
            Ok(vec![1; 32]),
            Err(invalid("injected source failure")),
        ]));
        assert!(
            store
                .ingest(&MediaIncarnation::new(), interrupted, None)
                .await
                .is_err()
        );
        assert!(
            store
                .ingest(&MediaIncarnation::new(), source(vec![]), None)
                .await
                .is_err()
        );
        assert_eq!(std::fs::read_dir(&path).unwrap().count(), 0);
        let mut valid = store
            .ingest(
                &MediaIncarnation::new(),
                source(vec![b"content".to_vec()]),
                None,
            )
            .await
            .unwrap();
        valid.incarnation = MediaIncarnation("../wrong".into());
        assert!(store.read_range(&valid, 0..1).await.is_err());
        assert!(store.delete_incarnation(valid.incarnation()).await.is_err());
        assert_eq!(std::fs::read_dir(&path).unwrap().count(), 1);
    }
}
