use super::*;
use crate::{Checkpoint, InMemoryCheckpointer};

struct FailedSave {
    store: Arc<dyn Checkpointer>,
    commit_first: bool,
}
#[async_trait::async_trait]
impl Checkpointer for FailedSave {
    async fn load(&self, key: &str) -> Result<Option<Checkpoint>, Error> {
        self.store.load(key).await
    }
    async fn save(&self, key: &str, expected: Option<u64>, value: Checkpoint) -> Result<(), Error> {
        if self.commit_first {
            self.store.save(key, expected, value).await?;
        }
        Err(Error::Checkpoint("injected save uncertainty".into()))
    }
}
#[tokio::test]
async fn failed_or_uncertain_board_save_is_not_deliverable_until_reopen() {
    for commit_first in [false, true] {
        let store = Arc::new(InMemoryCheckpointer::default());
        let root = RunContext::new("parent-thread", "root");
        let child = RunContext::new("child-thread", "child");
        let failed = Arc::new(FailedSave {
            store: store.clone(),
            commit_first,
        });
        let board = Board::open(&root, Some(failed), "fixture").await.unwrap();
        assert!(
            board
                .send(&child, "report", "root", json!({"fact":1}))
                .await
                .is_err()
        );
        assert!(board.incoming(&root, 0, 0).await.is_err());
        assert!(board.read(&root, 0, 0).await.is_err());
        assert!(
            board
                .send(&child, "report", "root", json!({"fact":1}))
                .await
                .is_err()
        );
        drop(board);
        let reopened = Board::open(&root, Some(store), "fixture").await.unwrap();
        let message = reopened.incoming(&root, 0, 0).await.unwrap();
        assert_eq!(message.is_some(), commit_first);
        if let Some((cursor, report)) = message {
            assert_eq!(cursor, 1);
            assert_eq!(report["message_id"], "report");
            assert!(reopened.incoming(&root, cursor, 0).await.unwrap().is_none());
        }
    }
}

#[cfg(feature = "sqlite")]
struct CutAfterCommit {
    store: crate::durable::SqliteStore,
    committed: Arc<Notify>,
}
#[cfg(feature = "sqlite")]
#[async_trait::async_trait]
impl Checkpointer for CutAfterCommit {
    fn is_durable(&self) -> bool {
        true
    }
    async fn load(&self, key: &str) -> Result<Option<Checkpoint>, Error> {
        self.store.load(key).await
    }
    async fn save(&self, key: &str, expected: Option<u64>, value: Checkpoint) -> Result<(), Error> {
        self.store.save(key, expected, value).await?;
        self.committed.notify_one();
        // The sender is destroyed here, before Journal::commit returns and
        // before Board::send can publish its wake notification.
        std::future::pending().await
    }
}
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_reopen_discovers_report_committed_before_sender_notification() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("board.sqlite");
    let root = RunContext::new("parent-thread", "root");
    let child = RunContext::new("child-thread", "child");
    let committed = Arc::new(Notify::new());
    let board = Arc::new(
        Board::open(
            &root,
            Some(Arc::new(CutAfterCommit {
                store: crate::durable::SqliteStore::open(&path).unwrap(),
                committed: committed.clone(),
            })),
            "fixture",
        )
        .await
        .unwrap(),
    );
    let sender = tokio::spawn(async move {
        board
            .send(&child, "report", "root", json!({"verified":true}))
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), committed.notified())
        .await
        .unwrap();
    sender.abort();
    assert!(sender.await.unwrap_err().is_cancelled());
    let reopened = Board::open(
        &root,
        Some(Arc::new(crate::durable::SqliteStore::open(&path).unwrap())),
        "fixture",
    )
    .await
    .unwrap();
    let (cursor, report) = reopened.incoming(&root, 0, 0).await.unwrap().unwrap();
    assert_eq!(cursor, 1);
    assert_eq!(report["body"]["verified"], true);
    // A receiver retry before committing its cursor sees the same identity.
    let retry = reopened.incoming(&root, 0, 0).await.unwrap().unwrap();
    assert_eq!((cursor, report), retry);
    assert!(reopened.incoming(&root, cursor, 0).await.unwrap().is_none());
}

struct InterruptedSave {
    store: Arc<InMemoryCheckpointer>,
    entered: Arc<Notify>,
}
#[async_trait::async_trait]
impl Checkpointer for InterruptedSave {
    async fn load(&self, key: &str) -> Result<Option<Checkpoint>, Error> {
        self.store.load(key).await
    }
    async fn save(&self, _: &str, _: Option<u64>, _: Checkpoint) -> Result<(), Error> {
        self.entered.notify_one();
        std::future::pending().await
    }
}
#[tokio::test]
async fn cancelled_sender_cannot_expose_speculative_report_on_live_board() {
    let store = Arc::new(InMemoryCheckpointer::default());
    let entered = Arc::new(Notify::new());
    let root = RunContext::new("parent-thread", "root");
    let child = RunContext::new("child-thread", "child");
    let board = Arc::new(
        Board::open(
            &root,
            Some(Arc::new(InterruptedSave {
                store: store.clone(),
                entered: entered.clone(),
            })),
            "fixture",
        )
        .await
        .unwrap(),
    );
    let sending_board = board.clone();
    let sender = tokio::spawn(async move {
        sending_board
            .send(&child, "speculative", "root", json!({"fact":1}))
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    sender.abort();
    assert!(sender.await.unwrap_err().is_cancelled());
    assert!(board.incoming(&root, 0, 0).await.is_err());
    assert!(board.read(&root, 0, 0).await.is_err());
    let reopened = Board::open(&root, Some(store), "fixture").await.unwrap();
    assert!(reopened.incoming(&root, 0, 0).await.unwrap().is_none());
}

#[cfg(feature = "sqlite")]
struct CutBatch {
    store: Arc<dyn Checkpointer>,
    entered: Arc<Notify>,
    commit_first: bool,
}
#[cfg(feature = "sqlite")]
#[async_trait::async_trait]
impl Checkpointer for CutBatch {
    fn supports_atomic_batch(&self) -> bool {
        true
    }
    fn is_durable(&self) -> bool {
        self.store.is_durable()
    }
    async fn load(&self, key: &str) -> Result<Option<Checkpoint>, Error> {
        self.store.load(key).await
    }
    async fn load_batch(&self, keys: &[String]) -> Result<Vec<Option<Checkpoint>>, Error> {
        self.store.load_batch(keys).await
    }
    async fn save(&self, key: &str, expected: Option<u64>, value: Checkpoint) -> Result<(), Error> {
        self.store.save(key, expected, value).await
    }
    async fn save_batch(&self, writes: Vec<crate::state::CheckpointWrite>) -> Result<(), Error> {
        if self.commit_first {
            self.store.save_batch(writes).await?;
        }
        self.entered.notify_one();
        std::future::pending().await
    }
}
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn native_board_cut_recovers_atomic_id_pointer_and_cursor() {
    for commit_first in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("board.sqlite");
        let store = crate::durable::SqliteStore::open(&path).unwrap();
        let root = RunContext::new("root-thread", "root");
        let sender = RunContext::new("sender-thread", "sender");
        let entered = Arc::new(Notify::new());
        let board = Arc::new(
            Board::open(
                &root,
                Some(Arc::new(CutBatch {
                    store: Arc::new(store),
                    entered: entered.clone(),
                    commit_first,
                })),
                "fixture",
            )
            .await
            .unwrap(),
        );
        let sending_board = board.clone();
        let sending_context = sender.clone();
        let send = tokio::spawn(async move {
            sending_board
                .send(&sending_context, "same", "root", json!({"body":1}))
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        send.abort();
        assert!(send.await.unwrap_err().is_cancelled());
        assert!(board.incoming_batch(&root, 0, 0, 32).await.is_err());
        assert!(
            board
                .send(&sender, "same", "root", json!({"body":1}))
                .await
                .is_err()
        );
        drop(board);
        let reopened = Board::open(
            &root,
            Some(Arc::new(crate::durable::SqliteStore::open(&path).unwrap())),
            "fixture",
        )
        .await
        .unwrap();
        assert_eq!(
            reopened
                .incoming_batch(&root, 0, 0, 32)
                .await
                .unwrap()
                .len(),
            usize::from(commit_first)
        );
        let replay = reopened
            .send(&sender, "same", "root", json!({"body":1}))
            .await
            .unwrap();
        assert_eq!(replay["cursor"], 1);
        assert!(
            reopened
                .send(&sender, "same", "root", json!({"body":2}))
                .await
                .is_err()
        );
        assert_eq!(
            reopened.send(&sender, "next", "*", json!(2)).await.unwrap()["cursor"],
            2
        );
        let messages = reopened.incoming_batch(&root, 0, 0, 32).await.unwrap();
        assert_eq!(
            messages.iter().map(|(c, _)| *c).collect::<Vec<_>>(),
            vec![1, 2]
        );
    }
}

#[tokio::test]
async fn native_target_index_skips_unrelated_suffix_and_preserves_merge_order_after_restart() {
    let store = Arc::new(InMemoryCheckpointer::default());
    let root = RunContext::new("root-thread", "root");
    let sender = RunContext::new("sender-thread", "sender");
    let other = RunContext::new("other-thread", "other");
    let board = Board::open(&root, Some(store.clone()), "fixture")
        .await
        .unwrap();
    for i in 0..1200 {
        board
            .send(&sender, &format!("other-{i}"), "other", json!(i))
            .await
            .unwrap();
    }
    assert!(
        board
            .incoming_batch(&root, 0, 0, 32)
            .await
            .unwrap()
            .is_empty()
    );
    board
        .send(&root, "self-broadcast", "*", json!(0))
        .await
        .unwrap();
    board
        .send(&sender, "direct", "root", json!(1))
        .await
        .unwrap();
    board
        .send(&other, "broadcast", "*", json!(2))
        .await
        .unwrap();
    board
        .send(&sender, "direct2", "root", json!(3))
        .await
        .unwrap();
    let first = board.incoming_batch(&root, 0, 0, 2).await.unwrap();
    assert_eq!(
        first.iter().map(|(c, _)| *c).collect::<Vec<_>>(),
        vec![1202, 1203]
    );
    assert_eq!(board.incoming_batch(&root, 0, 0, 2).await.unwrap(), first); // manual retry before receiver CAS.
    drop(board);
    let reopened = Board::open(&root, Some(store), "fixture").await.unwrap();
    assert_eq!(
        reopened.incoming_batch(&root, 0, 0, 2).await.unwrap(),
        first
    );
    assert_eq!(
        reopened.incoming_batch(&root, 1203, 0, 2).await.unwrap()[0].0,
        1204
    );
    assert!(
        reopened
            .incoming_batch(&root, 1204, 0, 32)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn paged_manual_read_keeps_direct_broadcast_outgoing_order_without_consuming() {
    let root = RunContext::new("root-thread", "root");
    let child = RunContext::new("child-thread", "child");
    let board = Board::open(
        &root,
        Some(Arc::new(InMemoryCheckpointer::default())),
        "fixture",
    )
    .await
    .unwrap();
    for i in 0..3 {
        board
            .send(&child, &format!("hidden-{i}"), "other", json!(i))
            .await
            .unwrap();
    }
    board
        .send(&root, "outgoing", "child", json!("out"))
        .await
        .unwrap();
    board
        .send(&child, "direct", "root", json!("direct"))
        .await
        .unwrap();
    board
        .send(&child, "broadcast", "*", json!("broadcast"))
        .await
        .unwrap();
    let page = board.read_page(&root, 0, 2, 60000).await.unwrap();
    assert_eq!(page["messages"], json!([]));
    assert_eq!(page["next_cursor"], 2);
    assert_eq!(page["has_more"], true);
    let page = board.read_page(&root, 2, 2, 0).await.unwrap();
    assert_eq!(page["messages"][0]["message_id"], "outgoing");
    assert_eq!(page["next_cursor"], 4);
    let page = board.read_page(&root, 4, 2, 0).await.unwrap();
    assert_eq!(page["messages"][0]["message_id"], "direct");
    assert_eq!(page["messages"][1]["message_id"], "broadcast");
    assert_eq!(page["next_cursor"], 6);
    assert_eq!(page["has_more"], false);
    assert_eq!(
        board
            .incoming_batch(&root, 0, 0, 32)
            .await
            .unwrap()
            .iter()
            .map(|(c, _)| *c)
            .collect::<Vec<_>>(),
        vec![5, 6]
    );
    assert!(board.read_page(&root, 0, 0, 0).await.is_err());
}
