use super::*;
use tempfile::TempDir;

fn test_db_path(tmp: &TempDir) -> PathBuf {
    let dir = UnifiedMemoryLayout::new(tmp.path())
        .personal_scope()
        .root()
        .to_path_buf();
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("index.sqlite")
}

fn test_index(tmp: &TempDir) -> MemoryIndex {
    let db_path = test_db_path(tmp);
    MemoryIndex::open_or_create(&db_path, MemoryIndexConfig::default(), 1536).unwrap()
}

#[test]
fn test_open_or_create_new_db() {
    let tmp = TempDir::new().unwrap();
    let idx = test_index(&tmp);
    assert_eq!(idx.embedding_dimensions(), 1536);
}

#[test]
fn test_open_or_create_reopens_existing() {
    let tmp = TempDir::new().unwrap();
    let db_path = test_db_path(&tmp);

    // Create
    {
        let _idx =
            MemoryIndex::open_or_create(&db_path, MemoryIndexConfig::default(), 1536).unwrap();
    }

    // Reopen
    let idx = MemoryIndex::open_or_create(&db_path, MemoryIndexConfig::default(), 1536).unwrap();
    assert_eq!(idx.embedding_dimensions(), 1536);
}

fn journal_mode(idx: &MemoryIndex) -> String {
    idx.db()
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn test_open_or_create_uses_wal_on_local_fs() {
    // Ambient kill-switch would override the decision; skip if set.
    if std::env::var("NOFY_SQLITE_JOURNAL_MODE").is_ok() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    assert_eq!(journal_mode(&test_index(&tmp)), "wal");
}

#[test]
fn test_network_mode_uses_fresh_per_host_truncate_db() {
    // Network mode opens a per-host sibling of the given path (the
    // legacy shared file is left untouched — a live old binary can flip
    // it back to WAL at any time) in rollback-journal mode.
    let tmp = TempDir::new().unwrap();
    let db_path = test_db_path(&tmp);

    let idx = MemoryIndex::open_or_create_with_journal_mode(
        &db_path,
        MemoryIndexConfig::default(),
        512,
        JournalMode::Truncate,
    )
    .unwrap();
    assert_eq!(journal_mode(&idx), "truncate");
    assert_eq!(idx.embedding_dimensions(), 512);
    drop(idx);

    let eff = JournalMode::Truncate.effective_db_path(&db_path);
    assert_ne!(eff, db_path);
    assert!(eff.exists());
    let base = eff.display().to_string();
    assert!(!std::fs::exists(format!("{base}-wal")).unwrap());
    assert!(!std::fs::exists(format!("{base}-shm")).unwrap());
}

#[test]
fn test_reindex_file_adds_chunks() {
    let tmp = TempDir::new().unwrap();
    let mut idx = test_index(&tmp);

    // Write a test memory file
    let file_path = tmp.path().join("test.md");
    std::fs::write(&file_path, "# Title\n\nSome content here.").unwrap();

    let result = idx.reindex_file(&file_path, "workspace", "agent").unwrap();
    assert_eq!(result.added, 1);
    assert_eq!(result.updated, 0);
    assert_eq!(result.removed, 0);
}

#[test]
fn test_reindex_file_detects_changes() {
    let tmp = TempDir::new().unwrap();
    let mut idx = test_index(&tmp);

    let file_path = tmp.path().join("test.md");
    std::fs::write(&file_path, "# Title\n\nOriginal content.").unwrap();
    let r1 = idx.reindex_file(&file_path, "workspace", "agent").unwrap();
    assert_eq!(r1.added, 1);

    // Modify file
    std::fs::write(&file_path, "# Title\n\nUpdated content.").unwrap();
    let r2 = idx.reindex_file(&file_path, "workspace", "agent").unwrap();
    assert_eq!(r2.updated, 1);
    assert_eq!(r2.added, 0);
}

#[test]
fn test_reindex_file_removes_deleted_chunks() {
    let tmp = TempDir::new().unwrap();
    let mut idx = test_index(&tmp);

    let file_path = tmp.path().join("test.md");
    // Write file with content that produces 2+ chunks
    let big = format!(
        "## Section 1\n\n{}\n\n## Section 2\n\n{}",
        "A".repeat(2000),
        "B".repeat(2000)
    );
    std::fs::write(&file_path, &big).unwrap();
    let r1 = idx.reindex_file(&file_path, "workspace", "agent").unwrap();
    assert!(r1.added >= 2, "should add at least 2 chunks");

    // Shrink to 1 chunk
    std::fs::write(&file_path, "## Only Section\n\nSmall.").unwrap();
    let r2 = idx.reindex_file(&file_path, "workspace", "agent").unwrap();
    assert!(r2.removed > 0, "should remove old chunks");
}

#[test]
fn test_reindex_unchanged_is_noop() {
    let tmp = TempDir::new().unwrap();
    let mut idx = test_index(&tmp);

    let file_path = tmp.path().join("test.md");
    std::fs::write(&file_path, "# Static\n\nContent.").unwrap();

    let r1 = idx.reindex_file(&file_path, "workspace", "agent").unwrap();
    assert_eq!(r1.added, 1);

    let r2 = idx.reindex_file(&file_path, "workspace", "agent").unwrap();
    assert_eq!(r2.added, 0);
    assert_eq!(r2.updated, 0);
    assert_eq!(r2.removed, 0);
}

#[test]
fn test_fts_search() {
    let tmp = TempDir::new().unwrap();
    let mut idx = test_index(&tmp);

    let file_path = tmp.path().join("test.md");
    std::fs::write(&file_path, "# Guide\n\nRust programming language tutorial.").unwrap();
    idx.reindex_file(&file_path, "workspace", "agent").unwrap();

    let results = idx.search_fts("rust programming", 10).unwrap();
    assert!(!results.is_empty(), "FTS should find 'rust programming'");
}

#[test]
fn test_fts_search_no_match() {
    let tmp = TempDir::new().unwrap();
    let mut idx = test_index(&tmp);

    let file_path = tmp.path().join("test.md");
    std::fs::write(&file_path, "# Guide\n\nPython tutorial.").unwrap();
    idx.reindex_file(&file_path, "workspace", "agent").unwrap();

    let results = idx.search_fts("haskell monads", 10).unwrap();
    assert!(results.is_empty(), "FTS should not find unrelated query");
}

#[test]
fn test_fts_search_cjk_substring_fallback() {
    // W-11: unicode61 indexes CJK runs as single tokens, so a sub-run
    // query (single char / partial word) never MATCHes. The instr()
    // fallback must restore recall for Chinese memory entries.
    let tmp = TempDir::new().unwrap();
    let mut idx = test_index(&tmp);

    let file_path = tmp.path().join("memory.md");
    std::fs::write(&file_path, "## Preferences\n\n- 最喜欢的茶:碧螺春\n").unwrap();
    idx.reindex_file(&file_path, "global", "agent").unwrap();

    // Single-char sub-run query.
    let results = idx.search_fts("茶", 10).unwrap();
    assert!(
        !results.is_empty(),
        "single CJK char should match via fallback"
    );

    // Whole-run query.
    let results = idx.search_fts("碧螺春", 10).unwrap();
    assert!(!results.is_empty(), "whole CJK run should match");

    // Mixed-language query.
    let results = idx.search_fts("favorite tea 碧螺春", 10).unwrap();
    assert!(!results.is_empty(), "mixed query should match");

    // Unrelated CJK stays empty.
    let results = idx.search_fts("火车", 10).unwrap();
    assert!(results.is_empty(), "unrelated CJK should not match");
}

#[test]
fn test_get_chunk_and_record_access() {
    let tmp = TempDir::new().unwrap();
    let mut idx = test_index(&tmp);

    let file_path = tmp.path().join("test.md");
    std::fs::write(&file_path, "# Test\n\nChunk content.").unwrap();
    idx.reindex_file(&file_path, "workspace", "agent").unwrap();

    let path_str = file_path.to_string_lossy().to_string();
    let chunk_id = format!("{path_str}:0");

    let chunk = idx.get_chunk(&chunk_id).unwrap();
    assert!(chunk.is_some());
    let chunk = chunk.unwrap();
    assert_eq!(chunk.access_count, 0);

    idx.record_access(&chunk_id).unwrap();
    let chunk = idx.get_chunk(&chunk_id).unwrap().unwrap();
    assert_eq!(chunk.access_count, 1);
}

#[test]
fn test_builtin_vector_storage_roundtrip_without_extension() {
    let tmp = TempDir::new().unwrap();
    let mut idx =
        MemoryIndex::open_or_create(&tmp.path().join("vec.db"), MemoryIndexConfig::default(), 4)
            .unwrap();
    assert!(idx.vec_available());

    let file_path = tmp.path().join("vec.md");
    std::fs::write(&file_path, "# Vec\n\nSafe Rust vector test.").unwrap();
    idx.reindex_file(&file_path, "workspace", "agent").unwrap();

    let path_str = file_path.to_string_lossy().to_string();
    let chunk_id = format!("{path_str}:0");
    assert_eq!(idx.chunks_without_embeddings().unwrap().len(), 1);
    idx.upsert_embedding(&chunk_id, &[1.0, 0.0, 0.0, 0.0])
        .unwrap();
    assert!(idx.chunks_without_embeddings().unwrap().is_empty());

    let hits = idx.vector_search(&[1.0, 0.0, 0.0, 0.0], 5).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].0, chunk_id);
    assert!(hits[0].1 < 1e-6);
}

// -----------------------------------------------------------------------
// Append-then-reindex regression test
// -----------------------------------------------------------------------

/// Ensures writing a memory file followed by immediate `reindex_file`
/// makes the appended content searchable right away without a restart.
#[test]
fn test_append_then_reindex_is_immediately_searchable() {
    let tmp = TempDir::new().unwrap();
    let mut idx = test_index(&tmp);

    // Write a topic Markdown file.
    let mem_file = tmp.path().join("workspace_memory.md");
    std::fs::write(
        &mem_file,
        "## Rust Tip\n\nAlways prefer references over clones.",
    )
    .unwrap();

    // The content is NOT yet in the index — search returns nothing.
    let pre = idx.search_fts("prefer references over clones", 10).unwrap();
    assert!(
        pre.is_empty(),
        "content must not be searchable before reindex_file is called"
    );

    // Immediate reindex makes the newly written content searchable.
    idx.reindex_file(&mem_file, "workspace", "agent").unwrap();

    // Now the content must be searchable immediately.
    let post = idx.search_fts("prefer references over clones", 10).unwrap();
    assert!(
        !post.is_empty(),
        "appended content must be immediately searchable after reindex_file"
    );
}

// -----------------------------------------------------------------------
// delete_path tests
// -----------------------------------------------------------------------

/// Deleting an indexed file removes all its chunks and they are no longer searchable.
#[test]
fn test_delete_path_removes_chunks_and_fts_entries() {
    let tmp = TempDir::new().unwrap();
    let mut idx = test_index(&tmp);

    let file_path = tmp.path().join("removeme.md");
    std::fs::write(&file_path, "# Rust Guide\n\nRust ownership rules.").unwrap();
    idx.reindex_file(&file_path, "workspace", "agent").unwrap();

    // Precondition: FTS finds the file.
    let pre = idx.search_fts("rust ownership", 10).unwrap();
    assert!(!pre.is_empty(), "should find content before deletion");

    // Delete the path from the index (simulating a watcher Remove event).
    let removed = idx.delete_path(&file_path).unwrap();
    assert!(removed >= 1, "should report at least 1 chunk removed");

    // Post-condition: FTS no longer returns the deleted content.
    let post = idx.search_fts("rust ownership", 10).unwrap();
    assert!(
        post.is_empty(),
        "deleted file must not be searchable after delete_path"
    );
}

/// delete_path is idempotent — calling it twice (or on an unindexed file) is safe.
#[test]
fn test_delete_path_idempotent() {
    let tmp = TempDir::new().unwrap();
    let mut idx = test_index(&tmp);

    let file_path = tmp.path().join("idempotent.md");
    std::fs::write(&file_path, "# Entry\n\nSome content.").unwrap();
    idx.reindex_file(&file_path, "workspace", "agent").unwrap();

    let first = idx.delete_path(&file_path).unwrap();
    assert!(first >= 1);

    // Calling again on an already-deleted path returns 0 without error.
    let second = idx.delete_path(&file_path).unwrap();
    assert_eq!(second, 0, "second delete_path must be a no-op (idempotent)");
}

/// delete_path on a path that was never indexed returns 0.
#[test]
fn test_delete_path_never_indexed_returns_zero() {
    let tmp = TempDir::new().unwrap();
    let mut idx = test_index(&tmp);

    let phantom = tmp.path().join("phantom.md");
    let removed = idx.delete_path(&phantom).unwrap();
    assert_eq!(removed, 0, "unindexed path must return 0");
}

/// delete_path does not affect chunks from other files.
#[test]
fn test_delete_path_does_not_affect_other_files() {
    let tmp = TempDir::new().unwrap();
    let mut idx = test_index(&tmp);

    let keep = tmp.path().join("keep.md");
    let remove = tmp.path().join("remove.md");
    std::fs::write(&keep, "# Keep\n\nPython tutorial.").unwrap();
    std::fs::write(&remove, "# Remove\n\nRust tutorial.").unwrap();

    idx.reindex_file(&keep, "workspace", "agent").unwrap();
    idx.reindex_file(&remove, "workspace", "agent").unwrap();

    idx.delete_path(&remove).unwrap();

    // Python content from keep.md is still searchable.
    let keep_results = idx.search_fts("python", 10).unwrap();
    assert!(
        !keep_results.is_empty(),
        "chunks from other files must survive delete_path"
    );

    // Rust content from remove.md is gone.
    let remove_results = idx.search_fts("rust", 10).unwrap();
    assert!(
        remove_results.is_empty(),
        "chunks from deleted file must not appear"
    );
}

// -----------------------------------------------------------------------
// access tracking + admin helper tests
// -----------------------------------------------------------------------

/// record_access increments access_count and sets last_accessed.
#[test]
fn test_record_access_increments_count() {
    let tmp = TempDir::new().unwrap();
    let mut idx = test_index(&tmp);

    let file = tmp.path().join("note.md");
    std::fs::write(&file, "# Guide\n\nRust testing.").unwrap();
    idx.reindex_file(&file, "workspace", "agent").unwrap();

    let path_str = file.to_string_lossy().to_string();
    let chunk_id = format!("{path_str}:0");

    // Initial access_count should be 0.
    let chunk_before = idx.get_chunk(&chunk_id).unwrap().unwrap();
    assert_eq!(chunk_before.access_count, 0, "access_count starts at 0");

    // Record two accesses.
    idx.record_access(&chunk_id).unwrap();
    idx.record_access(&chunk_id).unwrap();

    let chunk_after = idx.get_chunk(&chunk_id).unwrap().unwrap();
    assert_eq!(chunk_after.access_count, 2, "access_count must increment");
}

/// get_reindex_claim returns empty string when no claim is active.
#[test]
fn test_get_reindex_claim_empty_by_default() {
    let tmp = TempDir::new().unwrap();
    let idx = test_index(&tmp);
    assert_eq!(
        idx.get_reindex_claim(),
        "",
        "claim must be empty on fresh index"
    );
}

/// all_indexed_paths returns distinct paths for indexed chunks.
#[test]
fn test_all_indexed_paths() {
    let tmp = TempDir::new().unwrap();
    let mut idx = test_index(&tmp);

    let f1 = tmp.path().join("a.md");
    let f2 = tmp.path().join("b.md");
    std::fs::write(&f1, "# Alpha\n\nalpha content.").unwrap();
    std::fs::write(&f2, "# Beta\n\nbeta content.").unwrap();
    idx.reindex_file(&f1, "workspace", "agent").unwrap();
    idx.reindex_file(&f2, "workspace", "agent").unwrap();

    let paths = idx.all_indexed_paths().unwrap();
    let path_strs: Vec<&str> = paths.iter().map(String::as_str).collect();

    assert!(
        path_strs.contains(&f1.to_string_lossy().as_ref()),
        "a.md must be in indexed paths"
    );
    assert!(
        path_strs.contains(&f2.to_string_lossy().as_ref()),
        "b.md must be in indexed paths"
    );
    assert_eq!(
        paths.len(),
        2,
        "exactly two distinct paths should be indexed"
    );
}

/// all_indexed_paths returns empty for a fresh empty index.
#[test]
fn test_all_indexed_paths_empty_index() {
    let tmp = TempDir::new().unwrap();
    let idx = test_index(&tmp);
    let paths = idx.all_indexed_paths().unwrap();
    assert!(paths.is_empty(), "fresh index has no indexed paths");
}

// -----------------------------------------------------------------------
// reindex maintenance path regression tests
// -----------------------------------------------------------------------

/// Regression test for the reindex maintenance flow:
///
/// 1. Index a file.
/// 2. Delete the file from disk (simulates a user removing a session log).
/// 3. Run the same orphan-removal logic as `nofy memory reindex`:
///    compare `all_indexed_paths()` against current files and call
///    `delete_path()` for paths that no longer exist.
/// 4. Verify the stale chunks are gone and are no longer searchable.
///
/// This proves that `nofy memory reindex`'s Phase 1 actually fixes the
/// state that `nofy memory doctor` warns about.
#[test]
fn test_reindex_maintenance_removes_orphaned_chunks() {
    let tmp = TempDir::new().unwrap();
    let mut idx = test_index(&tmp);

    // Seed the index with a file containing uniquely-identifiable content.
    let file = tmp.path().join("session.md");
    std::fs::write(&file, "# Session\n\nXyzzy-orphan-regression-token.").unwrap();
    idx.reindex_file(&file, "workspace", "agent").unwrap();

    // Precondition: the content is searchable.
    let before = idx.search_fts("orphan-regression-token", 10).unwrap();
    assert!(
        !before.is_empty(),
        "should find content before file is deleted"
    );

    // Delete the file — now it is orphaned in the index.
    std::fs::remove_file(&file).unwrap();

    // Simulate `nofy memory reindex` Phase 1: compare indexed vs current.
    let current: std::collections::BTreeSet<String> = vec![].into_iter().collect(); // empty = no files
    let indexed = idx.all_indexed_paths().unwrap();
    for path in &indexed {
        if !current.contains(path) {
            idx.delete_path(std::path::Path::new(path)).unwrap();
        }
    }

    // Postcondition: stale chunks are gone; search returns nothing.
    let after = idx.search_fts("orphan-regression-token", 10).unwrap();
    assert!(
        after.is_empty(),
        "orphaned chunks must be removed after reindex maintenance"
    );
}

/// A fresh (non-stale) reindex claim blocks `try_claim_reindex`.
///
/// Verifies that `nofy memory reindex` Phase 0 correctly bails when a
/// live session holds a fresh claim — i.e., the CLI cannot steal a live
/// session's lock and then mutate the index concurrently.
#[test]
fn test_try_claim_reindex_fails_when_fresh_claim_held() {
    let tmp = TempDir::new().unwrap();
    let idx = test_index(&tmp);

    // First caller claims unconditionally (stale threshold = i64::MAX means
    // any pre-existing claim is already "expired").
    let first = idx.try_claim_reindex(i64::MAX);
    assert!(first, "first claim should succeed on fresh index");

    // A second caller with STALE_SECS=60 must fail because the claim was
    // set moments ago and is not yet older than 60 seconds.
    let second = idx.try_claim_reindex(60);
    assert!(
        !second,
        "CLI reindex must not steal a fresh claim held by a live session"
    );

    // After the first owner releases, the CLI can claim successfully.
    idx.release_claim();
    let third = idx.try_claim_reindex(60);
    assert!(
        third,
        "CLI reindex must succeed after the live session releases"
    );
    idx.release_claim();
}

/// `nofy memory reindex` Phase 3 resets the stale reindex claim.
///
/// Verifies that `release_claim()` clears `meta.reindex_claim` so that
/// `nofy memory doctor` no longer reports a stale lock after reindex runs.
#[test]
fn test_reindex_maintenance_resets_stale_claim() {
    let tmp = TempDir::new().unwrap();
    let idx = test_index(&tmp);

    // Acquire the claim using stale_secs=0 (steals any existing claim)
    // so we start with a known non-empty claim value.
    let claimed = idx.try_claim_reindex(0);
    assert!(claimed, "try_claim_reindex should succeed on a fresh index");
    assert!(
        !idx.get_reindex_claim().is_empty(),
        "claim must be set before Phase 3"
    );

    // Simulate `nofy memory reindex` Phase 3: release the claim.
    idx.release_claim();

    assert_eq!(
        idx.get_reindex_claim(),
        "",
        "release_claim must reset the claim so doctor reports no stale lock"
    );
}

#[test]
fn test_reindex_records_origin() {
    let tmp = TempDir::new().unwrap();
    let mut idx = test_index(&tmp);

    let file_path = tmp.path().join("test.md");
    std::fs::write(&file_path, "# Title\n\nOwner-written note.").unwrap();
    idx.reindex_file(&file_path, "workspace", "owner").unwrap();

    let origin: String = idx
        .db
        .query_row(
            "SELECT origin FROM chunks WHERE path = ?1",
            params![file_path.to_string_lossy().to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(origin, "owner");

    // A later reindex by another writer updates the origin with the
    // content (file-level provenance, openclaw-style downgrade).
    std::fs::write(&file_path, "# Title\n\nAgent-revised note.").unwrap();
    idx.reindex_file(&file_path, "workspace", "agent").unwrap();
    let origin: String = idx
        .db
        .query_row(
            "SELECT origin FROM chunks WHERE path = ?1",
            params![file_path.to_string_lossy().to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(origin, "agent");
}

#[test]
fn test_delete_derived_indexes_removes_truncate_per_host_and_journal_sidecars() {
    let tmp = TempDir::new().unwrap();
    let project_id = ProjectId::new();
    let layout = UnifiedMemoryLayout::new(tmp.path());

    let mut expected_removed = Vec::new();
    for scope in [layout.personal_scope(), layout.project_scope(project_id)] {
        std::fs::create_dir_all(scope.root()).unwrap();
        let base = scope.root().join("index.sqlite");
        let per_host = JournalMode::Truncate.effective_db_path(&base);
        for db in [base, per_host] {
            for suffix in ["", "-journal", "-wal", "-shm"] {
                let mut p = db.as_os_str().to_os_string();
                p.push(suffix);
                let path = PathBuf::from(p);
                std::fs::write(&path, b"placeholder").unwrap();
                expected_removed.push(path);
            }
        }
    }

    UnifiedMemoryIndex::delete_derived_indexes(tmp.path(), project_id).unwrap();

    for path in expected_removed {
        assert!(
            !path.exists(),
            "expected derived index artifact to be removed: {}",
            path.display()
        );
    }
}

fn set_file_mtime(path: &Path, time: std::time::SystemTime) {
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(time).unwrap();
}

#[test]
fn unified_refresh_skips_unmodified_files_and_recomputes_same_length_mtime_edits() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("memory");
    let project_id = ProjectId::new();
    let topics_dir = root.join("personal/topics");
    std::fs::create_dir_all(&topics_dir).unwrap();

    let id_a = uuid::Uuid::new_v4();
    let id_b = uuid::Uuid::new_v4();
    let id_c = uuid::Uuid::new_v4();
    let topic_a = topics_dir.join("a.md");
    let topic_b = topics_dir.join("b.md");
    let topic_c = topics_dir.join("c.md");

    let body_a = format!("<!-- nofy-memory: id={id_a}; revision=1 -->\n# A\n\nKeep zebra note.\n");
    let body_b_v1 =
        format!("<!-- nofy-memory: id={id_b}; revision=1 -->\n# B\n\nToken alpha value.\n");
    let body_b_v2 =
        format!("<!-- nofy-memory: id={id_b}; revision=1 -->\n# B\n\nToken bravo value.\n");
    let body_c = format!("<!-- nofy-memory: id={id_c}; revision=1 -->\n# C\n\nDrop quartz note.\n");
    assert_eq!(
        body_b_v1.len(),
        body_b_v2.len(),
        "same-length edit precondition"
    );

    let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(5);
    for (path, content) in [
        (&topic_a, &body_a),
        (&topic_b, &body_b_v1),
        (&topic_c, &body_c),
    ] {
        std::fs::write(path, content).unwrap();
        set_file_mtime(path, old_time);
    }

    let mut index =
        UnifiedMemoryIndex::open(&root, project_id, MemoryIndexConfig::default(), 4).unwrap();
    let first = index.refresh().unwrap();
    assert_eq!(first.topics, 3);
    let first_stats = index.last_refresh_stats();
    assert_eq!(first_stats.files_hashed, 3);
    assert_eq!(first_stats.files_reindexed, 3);

    // Second refresh with unmodified files past the racy-clean window must skip all disk reads & blake3.
    let second = index.refresh().unwrap();
    assert_eq!(second, UnifiedRebuildResult::default());
    let second_stats = index.last_refresh_stats();
    assert_eq!(second_stats.files_skipped, 3);
    assert_eq!(second_stats.files_hashed, 0);
    assert_eq!(second_stats.files_reindexed, 0);

    // Overwrite topic_b with the EXACT same byte length and an updated mtime.
    let newer_time = std::time::SystemTime::now() - std::time::Duration::from_secs(2);
    std::fs::write(&topic_b, &body_b_v2).unwrap();
    set_file_mtime(&topic_b, newer_time);

    let third = index.refresh().unwrap();
    assert_eq!(third.topics, 1);
    let third_stats = index.last_refresh_stats();
    assert_eq!(third_stats.files_skipped, 2);
    assert_eq!(third_stats.files_hashed, 1);
    assert_eq!(third_stats.files_reindexed, 1);

    assert!(
        !index.indexes()[0]
            .search_fts("bravo", 10)
            .unwrap()
            .is_empty(),
        "same-length modified file must be reindexed"
    );
    assert!(
        index.indexes()[0]
            .search_fts("alpha", 10)
            .unwrap()
            .is_empty(),
        "stale token from same-length file must be removed"
    );
    assert!(
        !index.indexes()[0]
            .search_fts("zebra", 10)
            .unwrap()
            .is_empty(),
        "untouched file must remain indexed"
    );

    // Delete topic_c: remaining two files are still skipped, deleted file is removed.
    std::fs::remove_file(&topic_c).unwrap();
    let fourth = index.refresh().unwrap();
    assert_eq!(fourth.topics, 0);
    let fourth_stats = index.last_refresh_stats();
    assert_eq!(fourth_stats.files_skipped, 2);
    assert_eq!(fourth_stats.files_hashed, 0);
    assert_eq!(fourth_stats.files_removed, 1);
    assert!(
        index.indexes()[0]
            .search_fts("quartz", 10)
            .unwrap()
            .is_empty(),
        "deleted topic must be removed from FTS"
    );
}

#[test]
fn unified_refresh_rehashes_racy_clean_whole_second_and_forced_rebuild() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("memory");
    let project_id = ProjectId::new();
    let topics_dir = root.join("personal/topics");
    std::fs::create_dir_all(&topics_dir).unwrap();

    let id = uuid::Uuid::new_v4();
    let topic = topics_dir.join("racy.md");
    let v1 = format!("<!-- nofy-memory: id={id}; revision=1 -->\n# Racy\n\nWord delta.\n");
    let v2 = format!("<!-- nofy-memory: id={id}; revision=1 -->\n# Racy\n\nWord gamma.\n");
    assert_eq!(v1.len(), v2.len());

    // Open the index first so SQLite initialization latency cannot push the
    // wall clock past the pinned whole-second window.
    let mut index =
        UnifiedMemoryIndex::open(&root, project_id, MemoryIndexConfig::default(), 4).unwrap();

    // Pin to a whole second (nanos == 0) at/ahead of the current clock so
    // the file stays deterministically racy-clean across both refreshes even
    // if slow CI I/O crosses a wall-clock second boundary.
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let coarse_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(now_secs + 60);
    std::fs::write(&topic, &v1).unwrap();
    set_file_mtime(&topic, coarse_time);

    index.refresh().unwrap();

    // Overwrite with identical length AND identical whole-second mtime.
    std::fs::write(&topic, &v2).unwrap();
    set_file_mtime(&topic, coarse_time);

    let refreshed = index.refresh().unwrap();
    assert_eq!(refreshed.topics, 1);
    let stats = index.last_refresh_stats();
    assert_eq!(stats.files_skipped, 0);
    assert_eq!(stats.files_hashed, 1);
    assert!(
        !index.indexes()[0]
            .search_fts("gamma", 10)
            .unwrap()
            .is_empty(),
        "racy-clean same-second edit must never be skipped"
    );
    assert!(
        index.indexes()[0]
            .search_fts("delta", 10)
            .unwrap()
            .is_empty()
    );

    // Forced rebuild always re-hashes even old files.
    let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(10);
    set_file_mtime(&topic, old_time);
    index.refresh().unwrap();
    index.rebuild().unwrap();
    let rebuild_stats = index.last_refresh_stats();
    assert_eq!(rebuild_stats.files_skipped, 0);
    assert_eq!(rebuild_stats.files_hashed, 1);
}
