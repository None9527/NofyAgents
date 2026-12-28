use super::*;
use crate::{RunState, context_policy::history_segments::Root};

fn messages(tag: &str, count: usize) -> Vec<Message> {
    (0..count)
        .map(|i| Message::User {
            content: format!("{tag}-{i}"),
        })
        .collect()
}
fn cp(revision: u64, composition: &str) -> Checkpoint {
    Checkpoint {
        version: 1,
        revision,
        composition: composition.into(),
        state: RunState::default(),
    }
}
async fn exercise(url: &str) {
    let core = NetworkRuntimeCore::connect(url).await.unwrap();
    core.install_history_catalog().await.unwrap();
    // Retry must probe the same objects rather than replace their identity.
    core.install_history_catalog().await.unwrap();
    let parent = format!("history-v3-parent-{}", uuid::Uuid::new_v4());
    let child = format!("history-v3-child-{}", uuid::Uuid::new_v4());
    let lease = core
        .acquire_lease(
            parent.clone(),
            "history-fixture".into(),
            Duration::from_secs(120),
        )
        .await
        .unwrap();
    let original = messages("parent", 12);
    let head = {
        let mut tx = core.begin().await.unwrap();
        core.check_lease(&mut tx, &lease).await.unwrap();
        let mut head = Head::empty(catalog::lineage_id(&parent, 1, "initial")).unwrap();
        for chunk in original.chunks(4) {
            head = core
                .history_append(&mut tx, &head, chunk, vec![])
                .await
                .unwrap();
        }
        let mut physical = cp(1, "old-release");
        physical.version = 3;
        physical.state.messages = messages("tail", 2);
        let payload = serde_json::to_string(&Root {
            checkpoint: physical.clone(),
            history_head: None,
            history_catalog_head: Some(head.clone()),
        })
        .unwrap();
        core.save_checkpoint_encoded(&mut tx, &parent, None, physical, payload)
            .await
            .unwrap();
        core.history_publish_root(&mut tx, &parent, None, 1, "old-release", &head)
            .await
            .unwrap();
        core.check_lease(&mut tx, &lease).await.unwrap();
        tx.commit().await.unwrap();
        head
    };
    let child_lease = core
        .acquire_lease(
            child.clone(),
            "history-fixture".into(),
            Duration::from_secs(120),
        )
        .await
        .unwrap();
    let child_head = {
        let mut tx = core.begin().await.unwrap();
        core.check_lease(&mut tx, &lease).await.unwrap();
        core.check_lease(&mut tx, &child_lease).await.unwrap();
        let restored = core
            .load_checkpoint(&mut tx, &parent, false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(restored.version, 1);
        assert_eq!(
            restored.state.messages,
            original
                .iter()
                .cloned()
                .chain(messages("tail", 2))
                .collect::<Vec<_>>()
        );
        {
            let mut read = core
                .verify_history_root(&mut tx, &parent, 1, "old-release", &head)
                .await
                .unwrap();
            let (actual, stats) = read.range(5, 7).await.unwrap();
            assert_eq!(actual, original[5..7]);
            assert_eq!(stats.chunks, 1);
        }
        let clipped = core
            .history_fork(&mut tx, &head, catalog::lineage_id(&child, 1, "fork-5"), 5)
            .await
            .unwrap();
        let child_head = core
            .history_append(&mut tx, &clipped, &messages("child", 3), vec![])
            .await
            .unwrap();
        core.save_checkpoint_raw(&mut tx, &child, None, cp(1, "new-release"))
            .await
            .unwrap();
        core.history_publish_root(&mut tx, &child, None, 1, "new-release", &child_head)
            .await
            .unwrap();
        core.check_lease(&mut tx, &child_lease).await.unwrap();
        tx.commit().await.unwrap();
        child_head
    };
    {
        let mut tx = core.begin().await.unwrap();
        core.check_lease(&mut tx, &child_lease).await.unwrap();
        assert!(
            core.verify_history_root(&mut tx, &child, 1, "old-release", &head)
                .await
                .is_err()
        );
        let mut read = core
            .verify_history_root(&mut tx, &child, 1, "new-release", &child_head)
            .await
            .unwrap();
        let (actual, stats) = read.range(3, 8).await.unwrap();
        let expected = original[3..5]
            .iter()
            .cloned()
            .chain(messages("child", 3))
            .collect::<Vec<_>>();
        assert_eq!(actual, expected);
        assert_eq!(stats.chunks, 3);
        assert!(read.range(3, 9).await.is_err());
        drop(read);
        tx.commit().await.unwrap();
    }
    // Test normal SQL restrictions with separate implicit transactions:
    // PostgreSQL aborts the current transaction on a constraint failure.
    let node = &child_head.prefix.as_ref().unwrap().node;
    let deletion = core.query(
        "DELETE FROM nofy_runtime_history_nodes_v1 WHERE node_id=$1",
        "DELETE FROM nofy_runtime_history_nodes_v1 WHERE node_id=?",
    );
    let mutation = core.query(
        "UPDATE nofy_runtime_history_nodes_v1 SET payload=payload WHERE node_id=$1",
        "UPDATE nofy_runtime_history_nodes_v1 SET payload=payload WHERE node_id=?",
    );
    assert!(
        sqlx::query(deletion)
            .bind(node)
            .execute(&core.pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query(mutation)
            .bind(node)
            .execute(&core.pool)
            .await
            .is_err()
    );
    core.release_lease(&child_lease).await.unwrap();
    core.release_lease(&lease).await.unwrap();
}
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL history catalog database"]
async fn postgres_history_catalog_native_contract() {
    exercise(&std::env::var("NOFY_TEST_RUNTIME_HISTORY_POSTGRES_URL").unwrap()).await;
}
#[tokio::test]
#[ignore = "requires dedicated MySQL history catalog database"]
async fn mysql_history_catalog_native_contract() {
    exercise(&std::env::var("NOFY_TEST_RUNTIME_HISTORY_MYSQL_URL").unwrap()).await;
}
