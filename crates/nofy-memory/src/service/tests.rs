use super::*;

fn sample_record(name: &str) -> UndoRecord {
    UndoRecord {
        entry: Arc::new(UndoEntry::Created {
            area: MemoryArea::Personal,
            relative_path: PathBuf::from(format!("{name}.md")),
            current_hash: content_hash(name),
        }),
        deactivate: ObservationId::new(),
        reactivate: None,
        applied: false,
    }
}

#[test]
fn undo_cache_evicts_oldest_entries_beyond_capacity_and_refreshes_on_update() {
    let mut cache = UndoCache::default();
    for i in 0..(MAX_EPHEMERAL_UNDO_ENTRIES + 44) {
        cache.insert(format!("op-{i}"), sample_record(&format!("op-{i}")));
    }
    assert_eq!(cache.entries.len(), MAX_EPHEMERAL_UNDO_ENTRIES);
    assert_eq!(cache.order.len(), MAX_EPHEMERAL_UNDO_ENTRIES);
    assert!(cache.get("op-0").is_none());
    assert!(cache.get("op-43").is_none());
    assert!(cache.get("op-44").is_some());
    assert!(
        cache
            .get(&format!("op-{}", MAX_EPHEMERAL_UNDO_ENTRIES + 43))
            .is_some()
    );

    // Updating the oldest surviving key moves it to the back of eviction order.
    cache.insert("op-44".into(), sample_record("op-44-updated"));
    cache.insert("op-fresh".into(), sample_record("op-fresh"));
    assert_eq!(cache.entries.len(), MAX_EPHEMERAL_UNDO_ENTRIES);
    assert!(cache.get("op-44").is_some());
    assert!(cache.get("op-45").is_none());
    assert!(cache.get("op-fresh").is_some());

    // Remove and retain keep index and queue synchronized.
    assert!(cache.remove("op-44").is_some());
    assert_eq!(cache.entries.len(), cache.order.len());
    cache.retain(|id, _| id == "op-fresh");
    assert_eq!(cache.entries.len(), 1);
    assert_eq!(cache.order.len(), 1);
}

#[test]
fn remember_undo_returns_error_when_lock_is_poisoned() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = NofyMemoryServiceConfig::default_for_tests();
    config.root = tmp.path().join("memory");
    config.workspace = tmp.path().join("workspace");
    let service = NofyMemoryService::new(config).unwrap();

    let undo_lock = service.undo.clone();
    let _ = std::thread::spawn(move || {
        let _guard = undo_lock.lock().unwrap();
        panic!("poison undo lock");
    })
    .join();

    let err = service
        .remember_undo(
            OperationId::new(),
            UndoEntry::Created {
                area: MemoryArea::Personal,
                relative_path: PathBuf::from("a.md"),
                current_hash: content_hash("a"),
            },
            ObservationId::new(),
            None,
        )
        .unwrap_err();
    assert!(matches!(err, MemoryServiceError::Internal(_)));
}

#[tokio::test]
async fn topic_path_cache_hits_and_recovers_on_rename_mismatch_and_delete() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = NofyMemoryServiceConfig::default_for_tests();
    config.root = tmp.path().join("memory");
    config.workspace = tmp.path().join("workspace");
    let service = NofyMemoryService::new(config).unwrap();

    let first = service
        .remember(RememberRequest {
            area: MemoryArea::Personal,
            statement: "Prefer concise diffs".into(),
            title: Some("Diff style".into()),
            confirm_sensitive: false,
        })
        .await
        .unwrap();
    let second = service
        .remember(RememberRequest {
            area: MemoryArea::Project,
            statement: "Use cargo fmt before commit".into(),
            title: Some("Formatting".into()),
            confirm_sensitive: false,
        })
        .await
        .unwrap();

    // Remember populates the cache, so get() hits directly without scanning.
    let doc1 = service.get(first.target.clone()).await.unwrap();
    assert_eq!(doc1.body, "Prefer concise diffs");
    {
        let cache = service.topic_paths.lock().unwrap();
        assert_eq!(cache.hits, 1);
        assert_eq!(cache.misses, 0);
    }

    // Derived query view shares the same topic path cache.
    let view = service.with_query_options(MemorySearchConfig::default(), None);
    let doc2 = view.get(second.target.clone()).await.unwrap();
    assert_eq!(doc2.body, "Use cargo fmt before commit");
    {
        let cache = service.topic_paths.lock().unwrap();
        assert_eq!(cache.hits, 2);
        assert_eq!(cache.misses, 0);
    }

    // Externally rename topic 1 on disk: cached path misses, falls back to scan, refreshes cache.
    let topics_dir = service
        .scope_layout(&MemoryArea::Personal)
        .topics_directory();
    let old_path = topics_dir.join(format!("remembered-{}.md", first.target.id));
    let renamed_path = topics_dir.join("renamed-topic-one.md");
    std::fs::rename(&old_path, &renamed_path).unwrap();

    let after_rename = service.get(first.target.clone()).await.unwrap();
    assert_eq!(after_rename.body, "Prefer concise diffs");
    {
        let cache = service.topic_paths.lock().unwrap();
        assert_eq!(cache.hits, 2);
        assert_eq!(cache.misses, 1);
        assert_eq!(
            cache.get(&first.target.id).map(|loc| loc.path),
            Some(renamed_path.clone())
        );
    }

    // Subsequent read hits the refreshed cache path directly.
    let cached_again = service.get(first.target.clone()).await.unwrap();
    assert_eq!(cached_again.body, "Prefer concise diffs");
    {
        let cache = service.topic_paths.lock().unwrap();
        assert_eq!(cache.hits, 3);
        assert_eq!(cache.misses, 1);
    }

    // Replace cached file contents with a different topic ID while moving topic 1 to another path.
    let relocated_path = topics_dir.join("relocated-topic-one.md");
    let original_content = std::fs::read_to_string(&renamed_path).unwrap();
    std::fs::write(&relocated_path, &original_content).unwrap();
    let foreign_id = Uuid::new_v4();
    std::fs::write(
        &renamed_path,
        format!("<!-- nofy-memory: id={foreign_id}; revision=1 -->\n# Other\n\nDifferent topic.\n"),
    )
    .unwrap();

    let after_mismatch = service.get(first.target.clone()).await.unwrap();
    assert_eq!(after_mismatch.body, "Prefer concise diffs");
    {
        let cache = service.topic_paths.lock().unwrap();
        assert_eq!(cache.misses, 2);
        assert_eq!(
            cache.get(&first.target.id).map(|loc| loc.path),
            Some(relocated_path.clone())
        );
    }

    // Delete topic 1 externally: cache evicts stale entry and returns NotFound.
    std::fs::remove_file(&relocated_path).unwrap();
    let deleted = service.get(first.target.clone()).await;
    assert!(matches!(deleted, Err(MemoryServiceError::NotFound)));
    assert!(
        service
            .topic_paths
            .lock()
            .unwrap()
            .get(&first.target.id)
            .is_none()
    );

    // Forget evicts topic 2 from cache cleanly.
    service
        .forget(ForgetRequest {
            target: second.target.clone(),
            confirmed: true,
        })
        .await
        .unwrap();
    assert!(
        service
            .topic_paths
            .lock()
            .unwrap()
            .get(&second.target.id)
            .is_none()
    );
    assert!(matches!(
        service.get(second.target).await,
        Err(MemoryServiceError::NotFound)
    ));
}

#[tokio::test]
async fn search_to_get_revise_forget_cjk_and_snapshot_work_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = NofyMemoryServiceConfig::default_for_tests();
    config.root = tmp.path().join("memory");
    config.workspace = tmp.path().join("workspace");
    let service = NofyMemoryService::new(config).unwrap();

    let created = service
        .remember(RememberRequest {
            area: MemoryArea::Personal,
            statement: "我最喜欢喝西湖龙井茶".into(),
            title: Some("茶叶偏好".into()),
            confirm_sensitive: false,
        })
        .await
        .unwrap();

    // Partial CJK query ("西湖茶") must recall via CJK probes with positive normalized score.
    let page = service
        .search(SearchRequest {
            query: "西湖茶".into(),
            max_results: 5,
            min_score: 0.35,
        })
        .await
        .unwrap();
    assert_eq!(page.hits.len(), 1, "hits={:?}", page.hits);
    assert_eq!(page.hits[0].target.id, created.target.id);
    assert_eq!(
        page.hits[0].target.expected_hash,
        created.target.expected_hash
    );

    // First search hit target must directly resolve in get(), explain(), and snapshot(max_items=1).
    let doc = service.get(page.hits[0].target.clone()).await.unwrap();
    assert_eq!(doc.body, "我最喜欢喝西湖龙井茶");

    let exp1 = service.explain(page.hits[0].target.clone()).await.unwrap();
    let exp2 = service.explain(page.hits[0].target.clone()).await.unwrap();
    assert_eq!(exp1.remembered_at, exp2.remembered_at);
    assert!(exp1.source.contains("你明确要求记住"));

    let snap = service
        .snapshot(SnapshotRequest {
            query: Some("西湖茶".into()),
            max_items: 1,
        })
        .await
        .unwrap();
    assert_eq!(snap.references.len(), 1);
    assert!(snap.content.contains("西湖龙井茶"));

    // Revise via search hit target, then verify explain() reflects correction and forget()
    // purges BOTH the latest and superseded original observation files from disk.
    let revised = service
        .revise(ReviseTopicRequest {
            target: page.hits[0].target.clone(),
            replacement: "我改喝碧螺春茶".into(),
        })
        .await
        .unwrap();
    let exp_revised = service.explain(revised.target.clone()).await.unwrap();
    assert!(
        exp_revised.source.contains("纠正"),
        "{}",
        exp_revised.source
    );

    let obs_dir = service
        .scope_layout(&MemoryArea::Personal)
        .observations_directory();
    let before_forget = std::fs::read_dir(&obs_dir).unwrap().count();
    assert_eq!(before_forget, 2);

    service
        .forget(ForgetRequest {
            target: revised.target,
            confirmed: true,
        })
        .await
        .unwrap();
    let remaining = std::fs::read_dir(&obs_dir).unwrap().count();
    assert_eq!(
        remaining, 0,
        "forget must purge all superseded observation plaintext files"
    );
}

#[tokio::test]
async fn ephemeral_undo_deactivates_observation_and_removes_from_search() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = NofyMemoryServiceConfig::default_for_tests();
    config.root = tmp.path().join("memory");
    config.workspace = tmp.path().join("workspace");
    let service = NofyMemoryService::new(config).unwrap();

    let created = service
        .remember(RememberRequest {
            area: MemoryArea::Personal,
            statement: "Temporary xylophone calibration note".into(),
            title: None,
            confirm_sensitive: false,
        })
        .await
        .unwrap();
    assert_eq!(
        service
            .search(SearchRequest {
                query: "xylophone".into(),
                max_results: 5,
                min_score: 0.0,
            })
            .await
            .unwrap()
            .hits
            .len(),
        1
    );
    service.undo(created.undo_token).await.unwrap();
    assert!(
        service
            .search(SearchRequest {
                query: "xylophone".into(),
                max_results: 5,
                min_score: 0.0,
            })
            .await
            .unwrap()
            .hits
            .is_empty(),
        "undone memory observation must not remain searchable"
    );
}

#[tokio::test]
async fn terminal_capture_and_reconciled_prepared_undo_do_not_block_transport_snapshot() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = NofyMemoryServiceConfig::default_for_tests();
    config.root = tmp.path().join("memory");
    config.workspace = tmp.path().join("workspace");
    let base = NofyMemoryService::new(config.clone()).unwrap();
    let service = base
        .with_durable_undo(DurableUndoOptions::default())
        .unwrap();

    service
        .remember(RememberRequest {
            area: MemoryArea::Personal,
            statement: "Durable baseline fact".into(),
            title: None,
            confirm_sensitive: false,
        })
        .await
        .unwrap();

    // Inject a terminal capture job and an uncommitted orphaned `prepared` undo row.
    let meta = nofy_sqlite_journal::JournalMode::for_db_path(&service.layout().meta_database())
        .open_exact(&service.layout().meta_database())
        .unwrap();
    meta.execute(
        "INSERT INTO capture_jobs(id,payload,state,generation,created_at,updated_at)
         VALUES ('job-term','{}','terminal',3,1,1)",
        [],
    )
    .unwrap();
    let orphan_op = OperationId::new();
    let orphan_target = Uuid::new_v4().to_string();
    meta.execute(
        "INSERT INTO nofy_service_undo_v1(owner,token,area,target,phase,payload,bytes)
         VALUES (?1,?2,'personal',?3,'prepared','{}',2)",
        rusqlite::params![
            config.project_id.as_uuid().to_string(),
            orphan_op.as_uuid().to_string(),
            orphan_target
        ],
    )
    .unwrap();
    drop(meta);

    // Next write reconciles the orphaned uncommitted `prepared` row.
    service
        .remember(RememberRequest {
            area: MemoryArea::Personal,
            statement: "Second durable fact".into(),
            title: None,
            confirm_sensitive: false,
        })
        .await
        .unwrap();

    // Snapshot transport inspection must succeed with both `terminal` capture and reconciled undo.
    let inventory = crate::transport::inspect_snapshot(&config.root).unwrap();
    assert_eq!(inventory.stats.capture_jobs, 1);
    let snapshot_dir = tmp.path().join("exported-snapshot");
    crate::transport::copy_snapshot(&config.root, &snapshot_dir, &inventory).unwrap();
}

#[test]
fn current_git_context_resolves_loose_packed_detached_worktree_unborn_and_non_git() {
    let tmp = tempfile::tempdir().unwrap();

    // Non-git directory
    let plain = tmp.path().join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    assert_eq!(current_git_context(&plain), UnifiedSearchContext::default());

    // Normal repo with loose ref
    let repo = tmp.path().join("repo");
    let git_dir = repo.join(".git");
    std::fs::create_dir_all(git_dir.join("objects")).unwrap();
    std::fs::create_dir_all(git_dir.join("refs/heads")).unwrap();
    let commit_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let commit_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    // Unborn branch before ref exists
    assert_eq!(current_git_context(&repo), UnifiedSearchContext::default());

    // Loose branch ref
    std::fs::write(git_dir.join("refs/heads/main"), format!("{commit_a}\n")).unwrap();
    assert_eq!(
        current_git_context(&repo),
        UnifiedSearchContext {
            git_ref: Some("refs/heads/main".to_owned()),
            anchor_commit: Some(commit_a.to_owned()),
        }
    );

    // Packed ref fallback (remove loose ref)
    std::fs::remove_file(git_dir.join("refs/heads/main")).unwrap();
    std::fs::write(
        git_dir.join("packed-refs"),
        format!("# pack-refs with: peeled fully-peeled\n{commit_b} refs/heads/main\n"),
    )
    .unwrap();
    assert_eq!(
        current_git_context(&repo),
        UnifiedSearchContext {
            git_ref: Some("refs/heads/main".to_owned()),
            anchor_commit: Some(commit_b.to_owned()),
        }
    );

    // Linked worktree with detached HEAD
    let wt_meta = git_dir.join("worktrees/wt");
    std::fs::create_dir_all(&wt_meta).unwrap();
    std::fs::write(wt_meta.join("commondir"), "../..\n").unwrap();
    std::fs::write(wt_meta.join("HEAD"), format!("{commit_a}\n")).unwrap();
    let wt = tmp.path().join("wt");
    std::fs::create_dir_all(&wt).unwrap();
    std::fs::write(wt.join(".git"), "gitdir: ../repo/.git/worktrees/wt\n").unwrap();
    assert_eq!(
        current_git_context(&wt),
        UnifiedSearchContext {
            git_ref: Some("HEAD".to_owned()),
            anchor_commit: Some(commit_a.to_owned()),
        }
    );
}
