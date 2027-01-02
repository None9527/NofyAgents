use super::*;

#[test]
fn readonly_connect_sets_busy_timeout_and_rejects_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runtime.sqlite");
    let store = SqliteStore::open(&path).unwrap();
    let physical = store.path().unwrap();

    let conn = connect(&physical, false, false).unwrap();
    let timeout: i64 = conn
        .pragma_query_value(None, "busy_timeout", |row| row.get(0))
        .unwrap();
    assert!(
        timeout >= 5000,
        "readonly connection must configure busy_timeout, got {timeout}ms"
    );
    assert!(
            conn.execute(
                "INSERT INTO agent_runtime_leases(key, owner, fence, expires_ms) VALUES('k', 'o', 1, 1)",
                [],
            )
            .is_err(),
            "readonly connection must reject SQL writes"
        );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn read_transaction_rejects_writes_and_runs_while_writer_holds_immediate_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runtime.sqlite");
    let store = SqliteStore::open(&path).unwrap();
    let initial = Checkpoint {
        version: 1,
        revision: 1,
        composition: "comp".into(),
        state: crate::RunState::default(),
    };
    store.save("thread-1", None, initial).await.unwrap();

    let write_attempt = store
            .read_transaction(|tx| {
                tx.execute(
                    "INSERT INTO agent_runtime_leases(key, owner, fence, expires_ms) VALUES('ro', 'o', 1, 1)",
                    [],
                )
                .map_err(db_error)?;
                Ok(())
            })
            .await;
    assert!(
        write_attempt.is_err(),
        "read_transaction must execute on a query_only connection"
    );

    // Hold an active BEGIN IMMEDIATE write transaction and verify pure reads
    // still complete on the separate read connection without blocking.
    let entered = Arc::new(tokio::sync::Notify::new());
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let writer_store = store.clone();
    let entered_writer = entered.clone();
    let writer = tokio::spawn(async move {
        writer_store
                .transaction(move |tx| {
                    tx.execute(
                        "INSERT INTO agent_runtime_leases(key, owner, fence, expires_ms) VALUES('w', 'owner', 1, 9999)",
                        [],
                    )
                    .map_err(db_error)?;
                    entered_writer.notify_one();
                    release_rx
                        .recv_timeout(Duration::from_secs(5))
                        .map_err(|_| Error::Checkpoint("writer release timed out".into()))?;
                    Ok(())
                })
                .await
    });

    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();

    let loaded = tokio::time::timeout(Duration::from_secs(2), store.load("thread-1"))
        .await
        .expect("load must not block behind an active write transaction")
        .unwrap()
        .unwrap();
    assert_eq!(loaded.revision, 1);

    let lease_count = tokio::time::timeout(
        Duration::from_secs(2),
        store.read_transaction(|tx| {
            tx.query_row("SELECT COUNT(*) FROM agent_runtime_leases", [], |r| {
                r.get::<_, i64>(0)
            })
            .map_err(db_error)
        }),
    )
    .await
    .expect("read_transaction must not block behind an active write transaction")
    .unwrap();
    assert_eq!(lease_count, 0);

    release_tx.send(()).unwrap();
    writer.await.unwrap().unwrap();

    let after_commit = store
        .read_transaction(|tx| {
            tx.query_row("SELECT COUNT(*) FROM agent_runtime_leases", [], |r| {
                r.get::<_, i64>(0)
            })
            .map_err(db_error)
        })
        .await
        .unwrap();
    assert_eq!(after_commit, 1);
}

#[tokio::test]
async fn consolidated_indexes_are_recreated_and_used_by_query_planner() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("indexed.sqlite");
    let store = SqliteStore::open(&path).unwrap();
    store
        .transaction(|tx| {
            tx.execute_batch(
                "DROP INDEX IF EXISTS idx_agent_runtime_children_run_id;
                     DROP INDEX IF EXISTS idx_agent_runtime_commands_cancel_unack;",
            )
            .map_err(db_error)?;
            Ok(())
        })
        .await
        .unwrap();
    drop(store);

    let reopened = SqliteStore::open(&path).unwrap();
    reopened
            .transaction(|tx| {
                tx.execute(
                    "INSERT INTO agent_runtime_children(key, root_id, mode, run_id, payload)
                     VALUES('root:child-1', 'root-1', 'attached', 'child-1', '{\"run_id\":\"child-1\",\"status\":\"running\"}')",
                    [],
                )
                .map_err(db_error)?;
                tx.execute(
                    "INSERT INTO agent_runtime_commands(scope, command_id, run_id, kind, address, acknowledged, digest, payload)
                     VALUES('addr-1', 'cmd-1', 'root-1', 'cancel', '{\"root_run_id\":\"root-1\",\"run_id\":\"child-1\",\"thread_id\":\"t\",\"agent\":\"a\"}', 0, '', '{}')",
                    [],
                )
                .map_err(db_error)?;
                Ok(())
            })
            .await
            .unwrap();

    let (child_plan, cancel_plan) = reopened
        .read_transaction(|tx| {
            let explain = |sql: &str| -> Result<Vec<String>, Error> {
                let mut stmt = tx.prepare(sql).map_err(db_error)?;
                let rows = stmt
                    .query_map([], |row| row.get::<_, String>(3))
                    .map_err(db_error)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(db_error)?;
                Ok(rows)
            };
            let child = explain(
                "EXPLAIN QUERY PLAN SELECT root_id FROM agent_runtime_children
                     WHERE run_id = 'child-1'",
            )?;
            let cancel = explain(
                "EXPLAIN QUERY PLAN SELECT EXISTS(
                         SELECT 1 FROM agent_runtime_commands
                         WHERE kind = 'cancel'
                           AND acknowledged = 0
                           AND json_extract(address, '$.run_id') = 'child-1'
                           AND json_extract(address, '$.root_run_id') = 'root-1'
                     )",
            )?;
            Ok((child.join("\n"), cancel.join("\n")))
        })
        .await
        .unwrap();

    assert!(
        child_plan.contains("idx_agent_runtime_children_run_id"),
        "expected child query to use idx_agent_runtime_children_run_id, got:\n{child_plan}"
    );
    assert!(
        cancel_plan.contains("idx_agent_runtime_commands_cancel_unack"),
        "expected cancel query to use idx_agent_runtime_commands_cancel_unack, got:\n{cancel_plan}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_children_and_work_wait_avoid_sqlite_busy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stress.sqlite");
    let store = SqliteStore::open(&path).unwrap();

    let root_id = "root-stress".to_string();
    let release = crate::system::content_digest(&"rel").unwrap();
    let req = crate::supervisor::jobs::ManagedRunRequest {
        approval_mode: None,
        run_id: root_id.clone(),
        thread_id: root_id.clone(),
        system: "sys".into(),
        release,
        program: "agent".into(),
        input: None,
        parameters: None,
    };
    let digest = crate::system::content_digest(&req).unwrap();
    let req_json = serde_json::to_string(&req).unwrap();
    let root_tx = root_id.clone();
    store
            .transaction(move |tx| {
                tx.execute(
                    "INSERT INTO agent_runtime_jobs(run_id, thread_key, digest, payload, status, managed_digest, managed_payload)
                     VALUES(?1, ?1, ?2, '{}', 'running', ?2, ?3)",
                    params![root_tx, digest, req_json],
                )
                .map_err(db_error)?;
                Ok(())
            })
            .await
            .unwrap();

    let initial_page = store.work_list(&root_id, None, 16).await.unwrap().unwrap();
    let watermark = initial_page.watermark;

    let mut writers = Vec::new();
    for worker_idx in 0..6 {
        let store = store.clone();
        let root = root_id.clone();
        writers.push(tokio::spawn(async move {
                for step in 0..12 {
                    let child_id = format!("child-{worker_idx}-{step}");
                    let key = format!("{root}:{child_id}");
                    let record = crate::supervisor::ChildRunRecord {
                        root_run_id: root.clone(),
                        parent_run_id: root.clone(),
                        run_id: child_id.clone(),
                        thread_id: format!("thread-{child_id}"),
                        agent_name: "worker".into(),
                        kind: Some("agent".into()),
                        checkpoint_key: None,
                        node_id: None,
                        workflow_ref: None,
                        composition: "comp".into(),
                        status: if step % 2 == 0 {
                            "running"
                        } else {
                            "completed"
                        }
                        .into(),
                        error: None,
                    };
                    let payload = serde_json::to_string(&record).unwrap();
                    let root_for_tx = root.clone();
                    let run_id_for_tx = record.run_id.clone();
                    store
                        .transaction(move |tx| {
                            tx.execute(
                                "INSERT INTO agent_runtime_children(key, root_id, mode, run_id, payload)
                                 VALUES(?1, ?2, 'attached', ?3, ?4)
                                 ON CONFLICT(key) DO UPDATE SET payload = excluded.payload",
                                params![key, root_for_tx, run_id_for_tx, payload],
                            )
                            .map_err(db_error)?;
                            Ok(())
                        })
                        .await?;
                }
                Ok::<_, Error>(())
            }));
    }

    let mut readers = Vec::new();
    for _ in 0..4 {
        let store = store.clone();
        let root = root_id.clone();
        let mut cursor = Some(watermark.clone());
        readers.push(tokio::spawn(async move {
            for _ in 0..10 {
                let page = store.work_list(&root, None, 32).await?;
                assert!(page.is_some());
                let changes = store
                    .wait_work(
                        false,
                        &root,
                        cursor.clone(),
                        Vec::new(),
                        32,
                        Duration::from_millis(250),
                    )
                    .await?;
                cursor = Some(changes.watermark);
            }
            Ok::<_, Error>(())
        }));
    }

    for task in writers {
        task.await.unwrap().unwrap();
    }
    for task in readers {
        task.await.unwrap().unwrap();
    }
    let final_page = store.work_list(&root_id, None, 64).await.unwrap().unwrap();
    assert_eq!(final_page.items.len(), 64);
}

#[tokio::test]
async fn read_transaction_tracks_placed_path_migration_and_admission_marker_removal() {
    use placement::SqlitePlacement;
    use std::sync::RwLock;

    struct SwitchablePlacement {
        state: RwLock<(PathBuf, bool, bool)>,
    }

    impl placement::SqlitePlacement for SwitchablePlacement {
        fn authority(&self) -> &str {
            "read-tx-placement-test"
        }
        fn logical_identity(&self) -> &str {
            "read-tx-logical-id"
        }
        fn acquire(&self) -> Result<placement::PlacementPermit, Error> {
            let guard = self.state.read().unwrap();
            placement::PlacementPermit::new(guard.0.clone(), guard.1, guard.2, Box::new(()))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("origin.sqlite");
    let target = dir.path().join("target.sqlite");
    let policy = Arc::new(crate::admission::tests::Policy::default());
    let location = Arc::new(SwitchablePlacement {
        state: RwLock::new((origin.clone(), true, true)),
    });

    let store = SqliteStore::open_placed(&origin, location.clone(), Some(policy.clone())).unwrap();
    location.state.write().unwrap().2 = false;

    store
            .transaction(|tx| {
                tx.execute(
                    "INSERT INTO agent_runtime_events(root_id, payload) VALUES('placed-run', '{\"seq\":1}')",
                    [],
                )
                .map_err(db_error)?;
                Ok(())
            })
            .await
            .unwrap();
    let count_origin: i64 = store
        .read_transaction(|tx| {
            tx.query_row(
                "SELECT COUNT(*) FROM agent_runtime_events WHERE root_id='placed-run'",
                [],
                |r| r.get(0),
            )
            .map_err(db_error)
        })
        .await
        .unwrap();
    assert_eq!(count_origin, 1);

    let snap = transport::inspect_snapshot(&origin).unwrap();
    transport::copy_snapshot(&origin, &target, &snap).unwrap();
    store.protect_snapshot(&target).unwrap();
    transport::retire_snapshot(&origin, &snap, location.authority(), "migrate", 0).unwrap();

    *location.state.write().unwrap() = (target.clone(), true, false);
    // Prime read_transaction on migrated target, then commit another row and read back.
    let count_before: i64 = store
        .read_transaction(|tx| {
            tx.query_row(
                "SELECT COUNT(*) FROM agent_runtime_events WHERE root_id='placed-run'",
                [],
                |r| r.get(0),
            )
            .map_err(db_error)
        })
        .await
        .unwrap();
    assert_eq!(count_before, 1);

    store
            .transaction(|tx| {
                tx.execute(
                    "INSERT INTO agent_runtime_events(root_id, payload) VALUES('placed-run', '{\"seq\":2}')",
                    [],
                )
                .map_err(db_error)?;
                Ok(())
            })
            .await
            .unwrap();
    let count_after: i64 = store
        .read_transaction(|tx| {
            tx.query_row(
                "SELECT COUNT(*) FROM agent_runtime_events WHERE root_id='placed-run'",
                [],
                |r| r.get(0),
            )
            .map_err(db_error)
        })
        .await
        .unwrap();
    assert_eq!(count_after, 2);

    // Reopening a prepared read-only placed store with admission must initialize temp
    // retention triggers cleanly while still enforcing query_only on SQL writes.
    let readonly_location = Arc::new(SwitchablePlacement {
        state: RwLock::new((target.clone(), false, false)),
    });
    let readonly_store =
        SqliteStore::open_placed(&target, readonly_location, Some(policy.clone())).unwrap();
    let readonly_count: i64 = readonly_store
        .read_transaction(|tx| {
            tx.query_row(
                "SELECT COUNT(*) FROM agent_runtime_events WHERE root_id='placed-run'",
                [],
                |r| r.get(0),
            )
            .map_err(db_error)
        })
        .await
        .unwrap();
    assert_eq!(readonly_count, 2);
    assert!(
        readonly_store
            .transaction(|tx| {
                tx.execute(
                    "INSERT INTO agent_runtime_events(root_id, payload) VALUES('placed-run', '{}')",
                    [],
                )
                .map_err(db_error)?;
                Ok(())
            })
            .await
            .is_err(),
        "prepared read-only placed store must reject SQL writes"
    );

    // Removing the admission marker on target must immediately fail closed on read_transaction.
    let mut marker_name = target.as_os_str().to_owned();
    marker_name.push(".admission");
    std::fs::remove_file(PathBuf::from(marker_name)).unwrap();
    assert!(
        store
            .read_transaction(|tx| {
                tx.query_row("SELECT COUNT(*) FROM agent_runtime_events", [], |r| {
                    r.get::<_, i64>(0)
                })
                .map_err(db_error)
            })
            .await
            .is_err(),
        "read_transaction must fail closed when admission marker is deleted"
    );
}

#[cfg(test)]
mod storage_error_tests {
    use super::super::*;
    use crate::{StorageFailureKind as Kind, StoragePhase};
    #[test]
    fn sqlite_lock_and_commit_io_are_not_business_conflicts() {
        let failure = |code| {
            rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(code),
                Some("private fixture".into()),
            )
        };
        for (error, kind, phase) in [
            (
                db_error(failure(rusqlite::ffi::SQLITE_BUSY)),
                Kind::Busy,
                StoragePhase::Operation,
            ),
            (
                commit_error(failure(rusqlite::ffi::SQLITE_IOERR)),
                Kind::CommitUnknown,
                StoragePhase::Commit,
            ),
            (
                db_error(failure(rusqlite::ffi::SQLITE_CORRUPT)),
                Kind::Fault,
                StoragePhase::Operation,
            ),
        ] {
            let Error::Storage(failure) = error else {
                panic!("not a storage failure")
            };
            assert_eq!(failure.kind, kind);
            assert_eq!(failure.phase, phase);
            assert!(!failure.to_string().contains("private fixture"));
        }
    }
    #[test]
    fn readonly_permit_does_not_hide_extended_native_storage_fault() {
        let path = tempfile::tempdir().unwrap().path().canonicalize().unwrap();
        let permit = placement::PlacementPermit::new(path, false, false, Box::new(())).unwrap();
        let error = db_error(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_READONLY_CANTLOCK),
            None,
        ));
        let error = placement::classify_operation_failure(&permit, error);
        assert!(
            matches!(&error, Error::Storage(failure)
            if failure.kind == Kind::Fault
                && failure.native_code.as_deref() == Some("520")),
            "{error}"
        );
    }

    #[tokio::test]
    async fn actual_readonly_with_writable_authority_remains_storage_fault() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&dir.path().join("runtime.sqlite")).unwrap();
        // Fault injection on the physical connection, while the logical
        // placement permit is still writable; do not alter global READONLY
        // classification or mistake this for a maintenance conflict.
        let error = store
            .transaction(|tx| {
                tx.pragma_update(None, "query_only", true)
                    .map_err(db_error)?;
                tx.execute(
                    "INSERT INTO agent_runtime_events(root_id,payload) VALUES('readonly','{}')",
                    [],
                )
                .map_err(db_error)?;
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(
            matches!(&error, Error::Storage(failure)
            if failure.kind == Kind::Fault
                && failure.phase == StoragePhase::Operation
                && failure.native_code.as_deref() == Some("8")),
            "{error}"
        );
        let count: u64 = store
            .read_transaction(|tx| {
                tx.query_row(
                    "SELECT COUNT(*) FROM agent_runtime_events WHERE root_id='readonly'",
                    [],
                    |r| r.get(0),
                )
                .map_err(db_error)
            })
            .await
            .unwrap();
        assert_eq!(count, 0);
        // The next transaction restores query_only from the writable permit.
        store
            .transaction(|tx| {
                tx.execute(
                    "INSERT INTO agent_runtime_events(root_id,payload) VALUES('readonly','{}')",
                    [],
                )
                .map_err(db_error)?;
                Ok(())
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn actual_sqlite_contention_is_typed_and_retryable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.sqlite");
        let store = SqliteStore::open(&path).unwrap();
        // Reduce wait only in this isolated fixture; no production timeout.
        store
            .connection
            .lock()
            .unwrap()
            .db
            .busy_timeout(Duration::from_millis(20))
            .unwrap();
        let peer = Connection::open(&path).unwrap();
        peer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let error = store.transaction(|_| Ok(())).await.unwrap_err();
        assert!(matches!(&error, Error::Storage(failure) if failure.kind == Kind::Busy));
        assert!(error.transient_storage_failure());
        peer.execute_batch("ROLLBACK").unwrap();
        store.transaction(|_| Ok(())).await.unwrap();
    }
}
