//! SQLite-backed memory index with FTS5 keyword search and built-in vector KNN.
//!
//! The index stores chunked text from memory files, with:
//! - A `chunks` table for structured metadata
//! - A contentless FTS5 virtual table for BM25 keyword search
//! - A `chunks_embeddings` BLOB table for safe, extension-free L2 vector search

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use nofy_sqlite_journal::JournalMode;
use rusqlite::{OptionalExtension, params};
use thiserror::Error;

use super::chunker::{chunk_hash, chunk_markdown};
use super::layout::{ScopeLayout, UnifiedMemoryLayout};
use super::model::{MemoryScope, Observation, ObservationKind, ProjectId, ProjectValidity};
use super::schema;
use crate::config::MemoryIndexConfig;
pub(crate) mod semantic;
#[cfg(test)]
mod tests;
mod unified;

/// A record from the `chunks` table.
#[derive(Debug, Clone)]
pub struct ChunkRecord {
    pub rowid: i64,
    pub id: String,
    pub path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub text: String,
    pub hash: String,
    pub source: String,
    pub access_count: i64,
    pub created_at: i64,
}

/// Result of a FTS5 keyword search.
#[derive(Debug, Clone)]
pub struct FtsResult {
    pub chunk_id: String,
    pub rowid: i64,
    pub rank: f64,
}

/// Result of reindexing a file.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReindexResult {
    pub added: usize,
    pub updated: usize,
    pub removed: usize,
}

/// Git validity used while searching the Personal + current Project indexes.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UnifiedSearchContext {
    pub git_ref: Option<String>,
    pub anchor_commit: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct IndexedObjectMetadata {
    pub object_kind: String,
    pub object_hash: String,
    pub canonical_path: String,
    pub validity_kind: String,
    pub git_ref: Option<String>,
    pub anchor_commit: Option<String>,
    pub observation_kind: Option<String>,
    pub observation_status: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UnifiedRebuildResult {
    pub topics: usize,
    pub observations: usize,
    pub chunks: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UnifiedRefreshStats {
    pub files_skipped: usize,
    pub files_hashed: usize,
    pub files_reindexed: usize,
    pub files_removed: usize,
}

#[derive(Debug, Error)]
pub enum UnifiedIndexError {
    #[error("unified index database failed: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("unified index I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid canonical observation: {0}")]
    Observation(#[from] serde_json::Error),
}

/// Pair of rebuildable per-scope indexes used by the single memory system.
/// Canonical Markdown and the state ledgers remain the source of truth.
pub struct UnifiedMemoryIndex {
    layout: UnifiedMemoryLayout,
    project_id: ProjectId,
    personal: MemoryIndex,
    project: MemoryIndex,
}

/// SQLite-backed memory index.
pub struct MemoryIndex {
    db: rusqlite::Connection,
    chunk_config: MemoryIndexConfig,
    /// Whether sqlite-vec loaded successfully (FTS always available).
    vec_available: bool,
    embedding_dimensions: usize,
    last_refresh_stats: UnifiedRefreshStats,
}

impl UnifiedMemoryIndex {
    pub fn open(
        root: &Path,
        project_id: ProjectId,
        config: MemoryIndexConfig,
        dimensions: usize,
    ) -> Result<Self, UnifiedIndexError> {
        let layout = UnifiedMemoryLayout::new(root);
        let personal_scope = layout.personal_scope();
        let project_scope = layout.project_scope(project_id);
        std::fs::create_dir_all(personal_scope.root())?;
        std::fs::create_dir_all(project_scope.root())?;
        let personal = MemoryIndex::open_or_create(
            &personal_scope.root().join("index.sqlite"),
            config.clone(),
            dimensions,
        )?;
        let project = MemoryIndex::open_or_create(
            &project_scope.root().join("index.sqlite"),
            config,
            dimensions,
        )?;
        Ok(Self {
            layout,
            project_id,
            personal,
            project,
        })
    }

    pub fn rebuild(&mut self) -> Result<UnifiedRebuildResult, UnifiedIndexError> {
        let personal_scope = self.layout.personal_scope();
        let project_scope = self.layout.project_scope(self.project_id);
        let personal = self
            .personal
            .rebuild_unified_scope(&personal_scope, &MemoryScope::Personal)?;
        let project = self
            .project
            .rebuild_unified_scope(&project_scope, &MemoryScope::Project(self.project_id))?;
        Ok(UnifiedRebuildResult {
            topics: personal.topics + project.topics,
            observations: personal.observations + project.observations,
            chunks: personal.chunks + project.chunks,
        })
    }

    /// Incrementally refresh only files or status ledgers that changed.
    pub fn refresh(&mut self) -> Result<UnifiedRebuildResult, UnifiedIndexError> {
        let personal_scope = self.layout.personal_scope();
        let project_scope = self.layout.project_scope(self.project_id);
        let personal = self
            .personal
            .refresh_unified_scope(&personal_scope, &MemoryScope::Personal)?;
        let project = self
            .project
            .refresh_unified_scope(&project_scope, &MemoryScope::Project(self.project_id))?;
        Ok(UnifiedRebuildResult {
            topics: personal.topics + project.topics,
            observations: personal.observations + project.observations,
            chunks: personal.chunks + project.chunks,
        })
    }

    pub fn last_refresh_stats(&self) -> UnifiedRefreshStats {
        UnifiedRefreshStats {
            files_skipped: self.personal.last_refresh_stats.files_skipped
                + self.project.last_refresh_stats.files_skipped,
            files_hashed: self.personal.last_refresh_stats.files_hashed
                + self.project.last_refresh_stats.files_hashed,
            files_reindexed: self.personal.last_refresh_stats.files_reindexed
                + self.project.last_refresh_stats.files_reindexed,
            files_removed: self.personal.last_refresh_stats.files_removed
                + self.project.last_refresh_stats.files_removed,
        }
    }

    pub fn repair_required(&self) -> bool {
        self.personal.repair_required() || self.project.repair_required()
    }

    pub fn repair(&mut self) -> Result<UnifiedRebuildResult, UnifiedIndexError> {
        self.rebuild()
    }

    pub fn delete_derived_indexes(
        root: &Path,
        project_id: ProjectId,
    ) -> Result<(), std::io::Error> {
        let layout = UnifiedMemoryLayout::new(root);
        for scope in [layout.personal_scope(), layout.project_scope(project_id)] {
            let database = scope.root().join("index.sqlite");
            let mut candidates = vec![database.clone()];
            for mode in [JournalMode::for_db_path(&database), JournalMode::Truncate] {
                let effective = mode.effective_db_path(&database);
                if !candidates.contains(&effective) {
                    candidates.push(effective);
                }
            }
            for db in candidates {
                let mut paths = vec![db.clone()];
                for suffix in ["-journal", "-wal", "-shm"] {
                    let mut sidecar = db.as_os_str().to_os_string();
                    sidecar.push(suffix);
                    paths.push(PathBuf::from(sidecar));
                }
                for path in paths {
                    match std::fs::remove_file(path) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error),
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn indexes(&self) -> [&MemoryIndex; 2] {
        [&self.personal, &self.project]
    }
}

impl MemoryIndex {
    /// Open or create the index database at `db_path`.
    ///
    /// `dimensions` sets the embedding vector size for the `chunks_vec` table.
    /// If sqlite-vec failed to load (call `init_sqlite_vec()` first), the
    /// index gracefully degrades to FTS-only mode.
    pub fn open_or_create(
        db_path: &Path,
        config: MemoryIndexConfig,
        dimensions: usize,
    ) -> Result<Self, rusqlite::Error> {
        // Ensure parent directory exists
        if let Some(parent) = db_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        // The mode decision statfs's the parent dir created above.
        Self::open_or_create_with_journal_mode(
            db_path,
            config,
            dimensions,
            JournalMode::for_db_path(db_path),
        )
    }

    /// Open with an explicit journal mode — the seam tests use to exercise
    /// the network-filesystem decision on a local disk.
    fn open_or_create_with_journal_mode(
        db_path: &Path,
        config: MemoryIndexConfig,
        dimensions: usize,
        journal_mode: JournalMode,
    ) -> Result<Self, rusqlite::Error> {
        // busy_timeout + journal pragma live in the helper (see JournalMode::open).
        let db = journal_mode.open(db_path)?;

        // Built-in pure-Rust BLOB vector storage needs no C extension.
        let vec_available = true;

        // Create schema
        db.execute_batch(&schema::schema_sql(dimensions, vec_available))?;

        // Store/verify embedding dimensions in meta table
        let stored_dims: Option<String> = db
            .query_row(schema::GET_META_SQL, params!["embedding_dimensions"], |r| {
                r.get(0)
            })
            .ok();

        match stored_dims {
            Some(ref s) if s.parse::<usize>().ok() == Some(dimensions) => {
                // Dimensions match — nothing to do
            }
            Some(ref s) => {
                // Dimension mismatch — clear stored embeddings so callers re-embed
                tracing::warn!(
                    stored = %s,
                    requested = dimensions,
                    "embedding dimension mismatch, clearing chunks_embeddings"
                );
                if vec_available {
                    let _ = db.execute("DELETE FROM chunks_embeddings", []);
                }
                db.execute(
                    schema::UPSERT_META_SQL,
                    params!["embedding_dimensions", dimensions.to_string()],
                )?;
            }
            None => {
                // First time — store dimensions
                db.execute(
                    schema::UPSERT_META_SQL,
                    params!["embedding_dimensions", dimensions.to_string()],
                )?;
            }
        }

        Ok(Self {
            db,
            chunk_config: config,
            vec_available,
            embedding_dimensions: dimensions,
            last_refresh_stats: UnifiedRefreshStats::default(),
        })
    }

    /// Whether sqlite-vec is available for vector operations.
    pub fn vec_available(&self) -> bool {
        self.vec_available
    }

    /// Embedding dimensions configured for this index.
    pub fn embedding_dimensions(&self) -> usize {
        self.embedding_dimensions
    }

    /// Direct access to the underlying SQLite connection (test-only).
    #[cfg(test)]
    pub(crate) fn db(&self) -> &rusqlite::Connection {
        &self.db
    }

    // -----------------------------------------------------------------------
    // Indexing
    // -----------------------------------------------------------------------

    /// Reindex a single memory file. Compares chunk hashes to avoid redundant work.
    ///
    /// `source` should be `"global"`, `"workspace"`, or `"session"`.
    pub fn reindex_file(
        &mut self,
        path: &Path,
        source: &str,
        origin: &str,
    ) -> Result<ReindexResult, rusqlite::Error> {
        let content = match std::fs::read_to_string(path) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "failed to read file for reindexing");
                return Ok(ReindexResult::default());
            }
        };

        let new_chunks = chunk_markdown(&content, &self.chunk_config);
        let path_str = path.to_string_lossy().to_string();

        // Load existing chunks for this path
        let existing = self.get_chunks_for_path(&path_str)?;

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        let mut result = ReindexResult::default();
        let mut seen_ids = std::collections::HashSet::new();

        // Wrap all mutations in a transaction so partial failures don't leave
        // the index inconsistent between chunks, FTS, and vec tables.
        let tx = self.db.transaction()?;

        for (i, chunk) in new_chunks.iter().enumerate() {
            let chunk_id = format!("{}:{}", path_str, i);
            let hash = chunk_hash(&chunk.text);
            seen_ids.insert(chunk_id.clone());

            match existing.get(&chunk_id) {
                Some(old) if old.hash == hash => {
                    // Unchanged — skip
                }
                Some(old) => {
                    // Changed: update chunk, delete stale FTS entry, insert new one
                    tx.execute(
                        "UPDATE chunks SET text = ?1, hash = ?2, start_line = ?3, \
                         end_line = ?4, updated_at = ?5, origin = ?6 WHERE id = ?7",
                        params![
                            chunk.text,
                            hash,
                            chunk.start_line,
                            chunk.end_line,
                            now,
                            origin,
                            chunk_id
                        ],
                    )?;
                    // Delete old FTS entry and insert new one
                    tx.execute(
                        "INSERT INTO chunks_fts(chunks_fts, rowid, text) VALUES('delete', ?1, ?2)",
                        params![old.rowid, old.text],
                    )?;
                    let new_rowid: Option<i64> = tx
                        .query_row(
                            "SELECT rowid FROM chunks WHERE id = ?1",
                            params![chunk_id],
                            |row| row.get(0),
                        )
                        .ok();
                    if let Some(rid) = new_rowid {
                        tx.execute(
                            "INSERT INTO chunks_fts(rowid, text) VALUES (?1, ?2)",
                            params![rid, chunk.text],
                        )?;
                    }
                    // Delete stale embedding (will be re-embedded later)
                    if self.vec_available {
                        let _ = tx.execute(
                            "DELETE FROM chunks_embeddings WHERE chunk_id = ?1",
                            params![chunk_id],
                        );
                    }
                    result.updated += 1;
                }
                None => {
                    // New chunk
                    tx.execute(
                        "INSERT INTO chunks (id, path, start_line, end_line, text, hash, source, \
                         origin, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                        params![
                            chunk_id,
                            path_str,
                            chunk.start_line,
                            chunk.end_line,
                            chunk.text,
                            hash,
                            source,
                            origin,
                            now,
                            now,
                        ],
                    )?;
                    let rowid = tx.last_insert_rowid();
                    tx.execute(
                        "INSERT INTO chunks_fts(rowid, text) VALUES (?1, ?2)",
                        params![rowid, chunk.text],
                    )?;
                    result.added += 1;
                }
            }
        }

        // Delete chunks no longer in file
        for (old_id, old_record) in &existing {
            if !seen_ids.contains(old_id) {
                tx.execute(
                    "INSERT INTO chunks_fts(chunks_fts, rowid, text) VALUES('delete', ?1, ?2)",
                    params![old_record.rowid, old_record.text],
                )?;
                if self.vec_available {
                    let _ = tx.execute(
                        "DELETE FROM chunks_embeddings WHERE chunk_id = ?1",
                        params![old_id],
                    );
                }
                tx.execute("DELETE FROM chunks WHERE id = ?1", params![old_id])?;
                result.removed += 1;
            }
        }

        tx.commit()?;
        Ok(result)
    }

    /// FTS5 keyword search. Returns results ranked by BM25 score.
    ///
    /// Applies stop word filtering to improve precision for conversational
    /// queries. When all words are stop words, returns empty results — the
    /// caller (`hybrid_search`) falls back to the vector search path.
    pub fn search_fts_by_sources(
        &self,
        query: &str,
        limit: usize,
        sources: &[&str],
    ) -> Result<Vec<FtsResult>, rusqlite::Error> {
        if sources.is_empty() {
            return Ok(vec![]);
        }
        let keywords = super::query_expansion::extract_keywords(query);
        let fts_query = keywords.join(" OR ");
        if fts_query.is_empty() {
            return Ok(vec![]);
        }

        let placeholders: Vec<String> = sources
            .iter()
            .enumerate()
            .map(|(i, _)| format!("?{}", i + 3))
            .collect();
        let sql = format!(
            "SELECT f.rowid, f.rank FROM chunks_fts f \
             JOIN chunks c ON f.rowid = c.rowid \
             WHERE chunks_fts MATCH ?1 AND c.source IN ({}) \
             ORDER BY f.rank LIMIT ?2",
            placeholders.join(", ")
        );
        let mut stmt = self.db.prepare(&sql)?;
        let mut params_vec: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        params_vec.push(Box::new(fts_query));
        params_vec.push(Box::new(limit as i64));
        for s in sources {
            params_vec.push(Box::new(s.to_string()));
        }
        let param_refs: Vec<&dyn rusqlite::types::ToSql> =
            params_vec.iter().map(|p| p.as_ref()).collect();

        let rows = stmt
            .query_map(param_refs.as_slice(), |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;

        self.resolve_fts_rowids(rows)
    }

    pub fn search_fts(&self, query: &str, limit: usize) -> Result<Vec<FtsResult>, rusqlite::Error> {
        let keywords = super::query_expansion::extract_keywords(query);
        let fts_query = keywords.join(" OR ");
        let mut results = if fts_query.is_empty() {
            Vec::new()
        } else {
            let mut stmt = self.db.prepare(
                "SELECT rowid, rank FROM chunks_fts WHERE chunks_fts MATCH ?1 \
                 ORDER BY rank LIMIT ?2",
            )?;
            let rows = stmt
                .query_map(params![fts_query, limit], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            self.resolve_fts_rowids(rows)?
        };

        // W-11: CJK substring fallback. unicode61 indexes CJK runs as single
        // tokens, so sub-run queries never MATCH; without embeddings (BYOK)
        // that left Chinese memory entries unsearchable. Memory corpora are
        // small, so an instr() scan over chunk text is cheap.
        let probes = super::query_expansion::cjk_probes(query);
        if !probes.is_empty() {
            let best_fts_rank = results.iter().map(|r| r.rank).fold(f64::INFINITY, f64::min);
            let anchor = if best_fts_rank.is_finite() && best_fts_rank < 0.0 {
                best_fts_rank
            } else {
                -2.0
            };
            let max_probe_chars = probes
                .iter()
                .map(|probe| probe.chars().count())
                .max()
                .unwrap_or(1);
            let mut seen: std::collections::HashSet<i64> =
                results.iter().map(|r| r.rowid).collect();
            let mut stmt = self
                .db
                .prepare("SELECT rowid FROM chunks WHERE instr(text, ?1) > 0 LIMIT ?2")?;
            for probe in probes {
                let probe_chars = probe.chars().count();
                let rank = if probe_chars >= 2 || max_probe_chars == 1 {
                    anchor * 0.9
                } else {
                    anchor * 0.5
                };
                let rowids = stmt
                    .query_map(params![probe, limit], |row| row.get::<_, i64>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                for rowid in rowids {
                    if seen.insert(rowid) {
                        results.push(FtsResult {
                            chunk_id: String::new(),
                            rowid,
                            rank,
                        });
                    }
                }
            }
            // chunk_ids for fallback rows are resolved lazily below.
            for r in results.iter_mut() {
                if r.chunk_id.is_empty()
                    && let Ok(id) = self.db.query_row(
                        "SELECT id FROM chunks WHERE rowid = ?1",
                        params![r.rowid],
                        |row| row.get::<_, String>(0),
                    )
                {
                    r.chunk_id = id;
                }
            }
            results.retain(|r| !r.chunk_id.is_empty());
            results.truncate(limit);
        }
        Ok(results)
    }

    fn resolve_fts_rowids(&self, rows: Vec<(i64, f64)>) -> Result<Vec<FtsResult>, rusqlite::Error> {
        let mut results = Vec::with_capacity(rows.len());
        for (rowid, rank) in rows {
            if let Ok(chunk_id) = self.db.query_row(
                "SELECT id FROM chunks WHERE rowid = ?1",
                params![rowid],
                |row| row.get::<_, String>(0),
            ) {
                results.push(FtsResult {
                    chunk_id,
                    rowid,
                    rank,
                });
            }
        }
        Ok(results)
    }

    /// Get a chunk by its ID.
    pub fn get_chunk(&self, id: &str) -> Result<Option<ChunkRecord>, rusqlite::Error> {
        let mut stmt = self.db.prepare(
            "SELECT rowid, id, path, start_line, end_line, text, hash, source, access_count, \
             created_at FROM chunks WHERE id = ?1",
        )?;
        let result = stmt
            .query_row(params![id], |row| {
                Ok(ChunkRecord {
                    rowid: row.get(0)?,
                    id: row.get(1)?,
                    path: row.get(2)?,
                    start_line: row.get::<_, i64>(3)? as usize,
                    end_line: row.get::<_, i64>(4)? as usize,
                    text: row.get(5)?,
                    hash: row.get(6)?,
                    source: row.get(7)?,
                    access_count: row.get(8)?,
                    created_at: row.get(9)?,
                })
            })
            .ok();
        Ok(result)
    }

    /// Return the current value of the reindex claim from meta.
    ///
    /// An empty string means no claim is active.  A non-empty claim means
    /// a session currently owns the reindex lock (or a crashed session left
    /// a stale one).  Used by `nofy memory doctor` to detect stuck states.
    pub fn get_reindex_claim(&self) -> String {
        self.db
            .query_row(
                "SELECT value FROM meta WHERE key = 'reindex_claim'",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap_or_default()
    }

    /// Return all distinct file paths that have at least one indexed chunk.
    ///
    /// Used by `nofy memory doctor` to detect orphaned chunks (chunks whose
    /// source file has since been deleted).
    pub fn all_indexed_paths(&self) -> Result<Vec<String>, rusqlite::Error> {
        let mut stmt = self
            .db
            .prepare("SELECT DISTINCT path FROM chunks ORDER BY path")?;
        let paths = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .filter_map(|r| r.ok())
            .collect();
        Ok(paths)
    }

    /// Record an access to a chunk (increments access_count, updates last_accessed).
    pub fn record_access(&mut self, chunk_id: &str) -> Result<(), rusqlite::Error> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        self.db.execute(
            "UPDATE chunks SET access_count = access_count + 1, last_accessed = ?1 WHERE id = ?2",
            params![now, chunk_id],
        )?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Vector operations (no-op if !vec_available)
    // -----------------------------------------------------------------------

    /// Return chunks that don't have embeddings yet.
    pub fn chunks_without_embeddings(&self) -> Result<Vec<(String, String)>, rusqlite::Error> {
        if !self.vec_available {
            return Ok(vec![]);
        }
        let mut stmt = self.db.prepare(
            "SELECT c.id, c.text FROM chunks c \
             LEFT JOIN chunks_embeddings v ON v.chunk_id = c.id \
             WHERE v.chunk_id IS NULL",
        )?;
        let results = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(results)
    }

    /// Insert or update an embedding for a chunk.
    pub fn upsert_embedding(
        &self,
        chunk_id: &str,
        embedding: &[f32],
    ) -> Result<(), rusqlite::Error> {
        if !self.vec_available {
            return Ok(());
        }
        if embedding.len() != self.embedding_dimensions
            || embedding.iter().any(|value| !value.is_finite())
        {
            return Err(rusqlite::Error::InvalidParameterCount(
                embedding.len(),
                self.embedding_dimensions,
            ));
        }
        let embedding_bytes: Vec<u8> = embedding.iter().flat_map(|f| f.to_le_bytes()).collect();
        self.db.execute(
            "INSERT OR REPLACE INTO chunks_embeddings(chunk_id, embedding) VALUES (?1, ?2)",
            params![chunk_id, embedding_bytes],
        )?;
        Ok(())
    }

    /// KNN vector search using Euclidean L2 distance. Returns (chunk_id, distance) pairs.
    pub fn vector_search(
        &self,
        query_embedding: &[f32],
        k: usize,
    ) -> Result<Vec<(String, f32)>, rusqlite::Error> {
        if !self.vec_available || k == 0 || query_embedding.len() != self.embedding_dimensions {
            return Ok(vec![]);
        }
        let expected_bytes = self.embedding_dimensions.saturating_mul(4);
        let mut stmt = self
            .db
            .prepare("SELECT chunk_id, embedding FROM chunks_embeddings")?;
        let mut scored = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
            })?
            .filter_map(|row| {
                let (chunk_id, blob) = row.ok()?;
                if blob.len() != expected_bytes {
                    return None;
                }
                let mut sum_sq = 0.0f32;
                let (chunks, _) = blob.as_chunks::<4>();
                for (q, chunk) in query_embedding.iter().zip(chunks) {
                    let v = f32::from_le_bytes(*chunk);
                    let diff = *q - v;
                    sum_sq += diff * diff;
                }
                let dist = sum_sq.sqrt();
                dist.is_finite().then_some((chunk_id, dist))
            })
            .collect::<Vec<_>>();
        scored.sort_by(|a, b| {
            a.1.partial_cmp(&b.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        scored.truncate(k);
        Ok(scored)
    }

    // -----------------------------------------------------------------------
    // Reindex claim coordination (multi-agent)
    // -----------------------------------------------------------------------

    /// Try to claim exclusive reindex rights using the `meta` table.
    ///
    /// Uses an atomic UPDATE: succeeds only if unclaimed (empty) or stale
    /// (older than `stale_threshold_secs`). Returns `true` if claimed.
    /// Under SQLite's serialized writer model, at most one agent wins.
    pub fn try_claim_reindex(&self, stale_threshold_secs: i64) -> bool {
        let pid = std::process::id();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let claim_value = format!("{pid}:{now}");
        let stale_cutoff = now - stale_threshold_secs;

        let rows = self
            .db
            .execute(
                "UPDATE meta SET value = ?1 WHERE key = 'reindex_claim' \
             AND (value = '' OR CAST(SUBSTR(value, INSTR(value, ':') + 1) AS INTEGER) < ?2)",
                params![claim_value, stale_cutoff],
            )
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, "reindex claim SQL failed, treating as claim-fail");
                0
            });

        rows == 1
    }

    /// Release the reindex claim. Call after reindex completes.
    pub fn release_claim(&self) {
        let _ = self
            .db
            .execute("UPDATE meta SET value = '' WHERE key = 'reindex_claim'", []);
    }

    // -----------------------------------------------------------------------
    // Internal helpers
    // -----------------------------------------------------------------------

    /// Delete all indexed chunks for a given file path.
    ///
    /// Called when the watcher detects a file-removal event.  Without this,
    /// chunks from deleted memory files remain searchable indefinitely.
    ///
    /// Deletes from all three tables (`chunks`, `chunks_fts`, `chunks_vec`) in
    /// a single transaction so the index stays consistent even on partial failure.
    ///
    /// Returns the number of chunks removed, which is 0 when the path was not
    /// previously indexed (idempotent).
    pub fn delete_path(&mut self, path: &Path) -> Result<usize, rusqlite::Error> {
        let path_str = path.to_string_lossy().to_string();
        let existing = self.get_chunks_for_path(&path_str)?;

        if existing.is_empty() {
            return Ok(0);
        }

        let tx = self.db.transaction()?;
        for (chunk_id, record) in &existing {
            // Contentless FTS5 requires the original text for the 'delete' command.
            tx.execute(
                "INSERT INTO chunks_fts(chunks_fts, rowid, text) VALUES('delete', ?1, ?2)",
                params![record.rowid, record.text],
            )?;
            if self.vec_available {
                let _ = tx.execute(
                    "DELETE FROM chunks_embeddings WHERE chunk_id = ?1",
                    params![chunk_id],
                );
            }
            tx.execute("DELETE FROM chunks WHERE id = ?1", params![chunk_id])?;
        }
        tx.commit()?;

        tracing::debug!(
            path = %path.display(),
            count = existing.len(),
            "memory index: deleted chunks for removed file"
        );
        Ok(existing.len())
    }

    /// Get all existing chunks for a path, keyed by chunk ID.
    fn get_chunks_for_path(
        &self,
        path: &str,
    ) -> Result<HashMap<String, ChunkRecord>, rusqlite::Error> {
        let mut stmt = self.db.prepare(
            "SELECT rowid, id, path, start_line, end_line, text, hash, source, access_count, \
             created_at FROM chunks WHERE path = ?1",
        )?;
        let rows = stmt.query_map(params![path], |row| {
            Ok(ChunkRecord {
                rowid: row.get(0)?,
                id: row.get(1)?,
                path: row.get(2)?,
                start_line: row.get::<_, i64>(3)? as usize,
                end_line: row.get::<_, i64>(4)? as usize,
                text: row.get(5)?,
                hash: row.get(6)?,
                source: row.get(7)?,
                access_count: row.get(8)?,
                created_at: row.get(9)?,
            })
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let record = row?;
            map.insert(record.id.clone(), record);
        }
        Ok(map)
    }

    /// Get the rowid for a chunk by its text ID.
    #[expect(
        dead_code,
        reason = "used by future reindex_all and non-transactional paths"
    )]
    fn get_rowid(&self, id: &str) -> Result<Option<i64>, rusqlite::Error> {
        self.db
            .query_row(
                "SELECT rowid FROM chunks WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .ok()
            .map_or(Ok(None), |v| Ok(Some(v)))
    }

    /// Insert an FTS5 entry for a chunk. Uses contentless FTS5 — manual management.
    #[expect(
        dead_code,
        reason = "used by future reindex_all and non-transactional paths"
    )]
    fn insert_fts_entry(&self, rowid: i64, text: &str) -> Result<(), rusqlite::Error> {
        self.db.execute(
            "INSERT INTO chunks_fts(rowid, text) VALUES (?1, ?2)",
            params![rowid, text],
        )?;
        Ok(())
    }

    /// Delete an FTS5 entry. For contentless FTS5, this requires the original text.
    #[expect(
        dead_code,
        reason = "used by future reindex_all and non-transactional paths"
    )]
    fn delete_fts_entry(&self, rowid: i64, text: &str) -> Result<(), rusqlite::Error> {
        self.db.execute(
            "INSERT INTO chunks_fts(chunks_fts, rowid, text) VALUES('delete', ?1, ?2)",
            params![rowid, text],
        )?;
        Ok(())
    }
}
