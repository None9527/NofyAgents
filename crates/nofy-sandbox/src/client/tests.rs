use super::{
    sessions::decode_input_receipts,
    workers::{MAX_TREE_OWNERS, Workers},
};
use crate::types::{InputDeliveryState, SessionInputReceipt};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

#[test]
fn duplicate_exact_receipt_wire_entries_are_rejected() {
    let pending = SessionInputReceipt {
        digest: "one".into(),
        state: InputDeliveryState::Prepared,
    };
    let committed = SessionInputReceipt {
        digest: "other".into(),
        state: InputDeliveryState::Committed,
    };
    assert!(decode_input_receipts(vec![(7, pending.clone()), (7, committed)]).is_err());
    assert!(decode_input_receipts(vec![(0, pending.clone())]).is_err());
    assert_eq!(
        decode_input_receipts(vec![(7, pending.clone())])
            .unwrap()
            .get(&7),
        Some(&pending)
    );
}

mod owner_queue_tests {
    use super::*;

    #[tokio::test]
    async fn physical_capacity_waits_and_recycles_without_extra_owner() {
        let workers = Workers::default();
        let cancel = CancellationToken::new();
        let release = CancellationToken::new();
        for _ in 0..MAX_TREE_OWNERS {
            let release = release.clone();
            workers
                .spawn(&cancel, async move { release.cancelled().await })
                .await
                .unwrap();
        }
        assert_eq!(workers.0.tasks.len(), MAX_TREE_OWNERS as usize);
        let (sent, received) = oneshot::channel();
        let queued = workers.spawn(&cancel, async move {
            sent.send(()).unwrap();
        });
        tokio::pin!(queued);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut queued)
                .await
                .is_err()
        );
        assert_eq!(workers.0.tasks.len(), MAX_TREE_OWNERS as usize);
        release.cancel();
        tokio::time::timeout(Duration::from_secs(2), &mut queued)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), received)
            .await
            .unwrap()
            .unwrap();
        workers.drain().await.unwrap();
    }

    #[tokio::test]
    async fn cancel_and_shutdown_prevent_queued_dispatch() {
        for shutdown in [false, true] {
            let workers = Workers::default();
            let cancel = CancellationToken::new();
            let held = workers
                .0
                .slots
                .clone()
                .acquire_many_owned(MAX_TREE_OWNERS)
                .await
                .unwrap();
            let observed = Arc::new(AtomicBool::new(false));
            let witness = observed.clone();
            let queued = workers.spawn(&cancel, async move {
                witness.store(true, Ordering::Release);
            });
            tokio::pin!(queued);
            assert!(
                tokio::time::timeout(Duration::from_millis(20), &mut queued)
                    .await
                    .is_err()
            );
            if shutdown {
                workers.stop().unwrap();
            } else {
                cancel.cancel();
            }
            assert!(
                tokio::time::timeout(Duration::from_secs(2), &mut queued)
                    .await
                    .unwrap()
                    .is_err()
            );
            drop(held);
            workers.drain().await.unwrap();
            assert!(!observed.load(Ordering::Acquire));
        }
    }

    #[tokio::test]
    async fn maintenance_rejects_queued_admission_before_holding_all_permits() {
        let workers = Workers::default();
        let cancel = CancellationToken::new();
        let held = workers
            .0
            .slots
            .clone()
            .acquire_many_owned(MAX_TREE_OWNERS)
            .await
            .unwrap();
        let observed = Arc::new(AtomicBool::new(false));
        let witness = observed.clone();
        let queued = workers.spawn(&cancel, async move {
            witness.store(true, Ordering::Release);
        });
        tokio::pin!(queued);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut queued)
                .await
                .is_err()
        );
        let maintenance = workers.quiesce();
        tokio::pin!(maintenance);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut maintenance)
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(2), &mut queued)
                .await
                .unwrap()
                .is_err()
        );
        drop(held);
        let guard = tokio::time::timeout(Duration::from_secs(2), &mut maintenance)
            .await
            .unwrap()
            .unwrap();
        assert!(workers.spawn(&cancel, async {}).await.is_err());
        drop(guard);
        workers.spawn(&cancel, async {}).await.unwrap();
        workers.drain().await.unwrap();
        assert!(!observed.load(Ordering::Acquire));
    }
}

#[cfg(unix)]
mod unix_tests {
    use super::super::helper::{
        BindingKind, HASH_CHUNK_BYTES, HelperBinding, InstalledHelper, open_and_hash,
    };
    use super::*;
    use crate::{fs_util, types::SandboxError};
    use std::sync::Mutex;

    #[test]
    fn streaming_hash_matches_whole_buffer_hash_across_multiple_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chunked-helper");
        let payload: Vec<u8> = (0..(HASH_CHUNK_BYTES * 3 + 1234))
            .map(|i| (i % 251) as u8)
            .collect();
        std::fs::write(&path, &payload).unwrap();
        let (_, digest, _) = open_and_hash(&path).unwrap();
        assert_eq!(digest, fs_util::hash(&payload));
    }

    #[test]
    fn pinned_helper_survives_atomic_replacement_and_symlink_swap_but_rejects_inode_tamper() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("helper");
        std::fs::write(&path, b"original-helper").unwrap();
        let helper = HelperBinding::default();
        helper.install(&path).unwrap();
        let resolved = helper.path().unwrap();
        assert_eq!(helper.path().unwrap(), resolved);
        let reads = || helper.0.get().unwrap().reads.load(Ordering::SeqCst);
        assert_eq!(reads(), 1);

        std::fs::write(&path, b"replaced-helper").unwrap();
        assert!(helper.path().is_err());
        assert_eq!(reads(), 2);

        std::fs::write(&path, b"original-helper").unwrap();
        assert!(helper.path().is_ok());
        assert_eq!(reads(), 3);

        let upgrade = dir.path().join("helper-v2");
        std::fs::write(&upgrade, b"upgraded-v2-binary").unwrap();
        std::fs::rename(&upgrade, &path).unwrap();
        if matches!(helper.0.get().unwrap().binding, BindingKind::Pinned(_)) {
            let pinned_path = helper.path().unwrap();
            assert_eq!(std::fs::read(&pinned_path).unwrap(), b"original-helper");
            let after_upgrade_reads = reads();
            assert_eq!(helper.path().unwrap(), pinned_path);
            assert_eq!(reads(), after_upgrade_reads);

            std::fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(dir.path().join("outside"), &path).unwrap();
            let still_pinned = helper.path().unwrap();
            assert_eq!(std::fs::read(&still_pinned).unwrap(), b"original-helper");
        } else {
            assert!(helper.path().is_err());
        }
    }

    #[test]
    fn path_fallback_rechecks_overwrites_replacements_and_rejects_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("helper");
        std::fs::write(&path, b"original-helper").unwrap();
        let canonical = std::fs::canonicalize(&path).unwrap();
        let (_, digest, stamp) = open_and_hash(&canonical).unwrap();
        let helper = HelperBinding::default();
        helper
            .0
            .set(InstalledHelper {
                digest,
                binding: BindingKind::Path {
                    path: canonical.clone(),
                    verified: Mutex::new(Some(stamp)),
                },
                reads: std::sync::atomic::AtomicUsize::new(1),
            })
            .ok()
            .unwrap();
        let reads = || helper.0.get().unwrap().reads.load(Ordering::SeqCst);
        assert_eq!(helper.path().unwrap(), canonical);
        assert_eq!(reads(), 1);
        std::fs::write(&path, b"replaced-helper").unwrap();
        assert!(helper.path().is_err());
        assert_eq!(reads(), 2);
        std::fs::write(&path, b"original-helper").unwrap();
        assert!(helper.path().is_ok());
        assert_eq!(reads(), 3);
        let replacement = dir.path().join("new");
        std::fs::write(&replacement, b"original-helper").unwrap();
        std::fs::rename(replacement, &path).unwrap();
        assert!(helper.path().is_ok());
        assert_eq!(reads(), 4);
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(dir.path().join("outside"), &path).unwrap();
        assert!(helper.path().is_err());
    }

    #[test]
    fn workers_stop_reports_poisoned_gate_and_still_cancels() {
        let workers = Workers::default();
        let state = workers.0.clone();
        let _ = std::thread::spawn(move || {
            let _guard = state.gate.lock().unwrap();
            panic!("intentional gate poison");
        })
        .join();
        let err = workers.stop().unwrap_err();
        assert!(matches!(err, SandboxError::Unavailable(_)));
        assert!(workers.stopped());
        assert!(workers.0.tasks.is_closed());
    }
}
