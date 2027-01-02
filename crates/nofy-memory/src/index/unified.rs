//! Unified-scope refresh, rebuild, file-stat racy-clean checks, and transaction helpers.

use super::*;

impl MemoryIndex {
    pub(super) fn rebuild_unified_scope(
        &mut self,
        scope_layout: &ScopeLayout,
        scope: &MemoryScope,
    ) -> Result<UnifiedRebuildResult, UnifiedIndexError> {
        self.last_refresh_stats = UnifiedRefreshStats::default();
        let now = current_file_timestamp();
        let mut topics = Vec::new();
        collect_markdown_files(&scope_layout.topics_directory(), &mut topics)?;
        topics.sort();

        let mut observation_files = Vec::new();
        collect_markdown_files(
            &scope_layout.observations_directory(),
            &mut observation_files,
        )?;
        observation_files.sort();
        let statuses = read_observation_statuses(&scope_layout.state_database())?;
        let statuses_hash = hash_observation_statuses(&statuses);

        let mut final_hashes = Vec::with_capacity(topics.len() + observation_files.len());
        let mut parsed_topics = Vec::with_capacity(topics.len());
        for path in topics {
            let stat = stat_file(&path)?;
            let bytes = std::fs::read(&path)?;
            let content_hash = hash_bytes(&bytes);
            let path_str = path.to_string_lossy().into_owned();
            self.last_refresh_stats.files_hashed += 1;
            final_hashes.push((path_str.clone(), content_hash.clone()));
            parsed_topics.push((path, path_str, bytes, content_hash, stat));
        }

        let mut observation_records = Vec::with_capacity(observation_files.len());
        let mut all_obs_files = Vec::with_capacity(observation_files.len());
        for path in observation_files {
            let stat = stat_file(&path)?;
            let bytes = std::fs::read(&path)?;
            let content_hash = hash_bytes(&bytes);
            let path_str = path.to_string_lossy().into_owned();
            self.last_refresh_stats.files_hashed += 1;
            final_hashes.push((path_str.clone(), content_hash.clone()));
            all_obs_files.push((path_str, stat, content_hash.clone()));
            let observation: Observation = serde_json::from_str(&observation_json(&bytes)?)?;
            if &observation.scope != scope {
                tracing::warn!(path = %path.display(), "ignoring observation stored in the wrong scope");
                continue;
            }
            let status = statuses
                .get(&observation.id.as_uuid().to_string())
                .cloned()
                .unwrap_or_else(|| {
                    if observation.kind == ObservationKind::ExperienceProposal {
                        "uncommitted".to_owned()
                    } else {
                        "active".to_owned()
                    }
                });
            observation_records.push((path, content_hash, observation, status));
        }

        let fingerprint = fingerprint_from_hashes(&mut final_hashes, &statuses);
        let superseded = superseded_observation_ids(&observation_records);

        self.clear_derived_index()?;
        let mut result = UnifiedRebuildResult::default();
        let tx = self.db.transaction()?;
        for (path, path_str, bytes, content_hash, stat) in parsed_topics {
            result.chunks += insert_topic_in_tx(
                &tx,
                &self.chunk_config,
                scope_layout,
                scope,
                &path,
                &bytes,
                &content_hash,
            )?;
            upsert_indexed_file_in_tx(&tx, &path_str, "topic", stat, &content_hash, now)?;
            result.topics += 1;
            self.last_refresh_stats.files_reindexed += 1;
        }
        for (path, content_hash, observation, mut status) in observation_records {
            if status == "uncommitted" {
                continue;
            }
            if superseded.contains(&observation.id.as_uuid().to_string()) {
                status = "superseded".to_owned();
            }
            result.chunks += insert_unified_text_in_tx(
                &tx,
                &self.chunk_config,
                &UnifiedDocument {
                    path: &path,
                    object_id: &observation.id.as_uuid().to_string(),
                    object_kind: "observation",
                    scope,
                    validity: observation.project_validity.as_ref(),
                    revision: 1,
                    object_hash: &content_hash,
                    observation_kind: Some(observation_kind_name(observation.kind)),
                    observation_status: &status,
                    text: &observation.statement,
                    created_at: observation.created_at.timestamp(),
                },
            )?;
            result.observations += 1;
            self.last_refresh_stats.files_reindexed += 1;
        }
        for (path_str, stat, content_hash) in all_obs_files {
            upsert_indexed_file_in_tx(&tx, &path_str, "observation", stat, &content_hash, now)?;
        }
        tx.execute(schema::UPSERT_META_SQL, params!["repair_required", "0"])?;
        tx.execute(schema::UPSERT_META_SQL, params!["indexed_files_ready", "1"])?;
        tx.execute(
            schema::UPSERT_META_SQL,
            params!["observation_statuses_hash", statuses_hash],
        )?;
        tx.execute(
            schema::UPSERT_META_SQL,
            params!["canonical_fingerprint", fingerprint],
        )?;
        tx.commit()?;
        Ok(result)
    }

    pub(super) fn refresh_unified_scope(
        &mut self,
        scope_layout: &ScopeLayout,
        scope: &MemoryScope,
    ) -> Result<UnifiedRebuildResult, UnifiedIndexError> {
        if self.repair_required() || !self.indexed_files_ready()? {
            return self.rebuild_unified_scope(scope_layout, scope);
        }
        self.last_refresh_stats = UnifiedRefreshStats::default();
        let now = current_file_timestamp();
        let mut topic_paths = Vec::new();
        collect_markdown_files(&scope_layout.topics_directory(), &mut topic_paths)?;
        topic_paths.sort();

        let mut obs_paths = Vec::new();
        collect_markdown_files(&scope_layout.observations_directory(), &mut obs_paths)?;
        obs_paths.sort();

        let cached_files = self.load_indexed_files()?;
        let statuses = read_observation_statuses(&scope_layout.state_database())?;
        let statuses_hash = hash_observation_statuses(&statuses);
        let stored_statuses_hash: Option<String> = self
            .db
            .query_row(schema::GET_META_SQL, ["observation_statuses_hash"], |row| {
                row.get(0)
            })
            .optional()?;
        let statuses_changed = stored_statuses_hash.as_deref() != Some(statuses_hash.as_str());

        let mut seen_paths = HashSet::with_capacity(topic_paths.len() + obs_paths.len());
        let mut final_hashes = Vec::with_capacity(topic_paths.len() + obs_paths.len());
        let mut dirty_topics = Vec::new();
        let mut stat_updates = Vec::new();

        for path in topic_paths {
            let path_str = path.to_string_lossy().into_owned();
            seen_paths.insert(path_str.clone());
            let stat = stat_file(&path)?;
            if let Some(cached) = cached_files.get(&path_str)
                && can_skip_hash(cached, "topic", stat, now)
            {
                self.last_refresh_stats.files_skipped += 1;
                final_hashes.push((path_str, cached.content_hash.clone()));
                continue;
            }
            let bytes = std::fs::read(&path)?;
            let content_hash = hash_bytes(&bytes);
            self.last_refresh_stats.files_hashed += 1;
            final_hashes.push((path_str.clone(), content_hash.clone()));
            if let Some(cached) = cached_files.get(&path_str)
                && cached.file_kind == "topic"
                && cached.content_hash == content_hash
            {
                if let Some(stat) = stat
                    && !stat.is_symlink
                {
                    stat_updates.push((path_str, "topic", stat, content_hash));
                }
            } else {
                dirty_topics.push((path, path_str, bytes, content_hash, stat));
            }
        }

        let mut obs_dirty = false;
        let mut obs_prefetched: HashMap<String, (Vec<u8>, String, Option<FileStat>)> =
            HashMap::new();
        for path in &obs_paths {
            let path_str = path.to_string_lossy().into_owned();
            seen_paths.insert(path_str.clone());
            let stat = stat_file(path)?;
            if let Some(cached) = cached_files.get(&path_str)
                && can_skip_hash(cached, "observation", stat, now)
            {
                self.last_refresh_stats.files_skipped += 1;
                final_hashes.push((path_str, cached.content_hash.clone()));
                continue;
            }
            let bytes = std::fs::read(path)?;
            let content_hash = hash_bytes(&bytes);
            self.last_refresh_stats.files_hashed += 1;
            final_hashes.push((path_str.clone(), content_hash.clone()));
            if let Some(cached) = cached_files.get(&path_str)
                && cached.file_kind == "observation"
                && cached.content_hash == content_hash
            {
                if let Some(stat) = stat
                    && !stat.is_symlink
                {
                    stat_updates.push((
                        path_str.clone(),
                        "observation",
                        stat,
                        content_hash.clone(),
                    ));
                }
            } else {
                obs_dirty = true;
            }
            obs_prefetched.insert(path_str, (bytes, content_hash, stat));
        }

        let mut removed_topics = Vec::new();
        let mut removed_obs_count = 0usize;
        for (path_str, record) in &cached_files {
            if !seen_paths.contains(path_str) {
                if record.file_kind == "topic" {
                    removed_topics.push(path_str.clone());
                } else {
                    removed_obs_count += 1;
                    obs_dirty = true;
                }
            }
        }

        let fingerprint = fingerprint_from_hashes(&mut final_hashes, &statuses);
        let stored_fp: Option<String> = self
            .db
            .query_row(schema::GET_META_SQL, ["canonical_fingerprint"], |row| {
                row.get(0)
            })
            .optional()?;
        let needs_obs_sync = obs_dirty || statuses_changed;

        if dirty_topics.is_empty() && removed_topics.is_empty() && !needs_obs_sync {
            if stored_fp.as_deref() != Some(fingerprint.as_str()) {
                return self.rebuild_unified_scope(scope_layout, scope);
            }
            if !stat_updates.is_empty() {
                let tx = self.db.transaction()?;
                for (path_str, kind, stat, content_hash) in stat_updates {
                    upsert_indexed_file_in_tx(
                        &tx,
                        &path_str,
                        kind,
                        Some(stat),
                        &content_hash,
                        now,
                    )?;
                }
                tx.commit()?;
            }
            return Ok(UnifiedRebuildResult::default());
        }

        let obs_rebuild = if needs_obs_sync {
            let mut observation_records = Vec::with_capacity(obs_paths.len());
            let mut all_obs_files = Vec::with_capacity(obs_paths.len());
            for path in obs_paths {
                let path_str = path.to_string_lossy().into_owned();
                let (bytes, content_hash, stat) = match obs_prefetched.remove(&path_str) {
                    Some(existing) => existing,
                    None => {
                        let stat = stat_file(&path)?;
                        let bytes = std::fs::read(&path)?;
                        let content_hash = hash_bytes(&bytes);
                        self.last_refresh_stats.files_hashed += 1;
                        (bytes, content_hash, stat)
                    }
                };
                all_obs_files.push((path_str, stat, content_hash.clone()));
                let observation: Observation = serde_json::from_str(&observation_json(&bytes)?)?;
                if &observation.scope != scope {
                    tracing::warn!(path = %path.display(), "ignoring observation stored in the wrong scope");
                    continue;
                }
                let status = statuses
                    .get(&observation.id.as_uuid().to_string())
                    .cloned()
                    .unwrap_or_else(|| {
                        if observation.kind == ObservationKind::ExperienceProposal {
                            "uncommitted".to_owned()
                        } else {
                            "active".to_owned()
                        }
                    });
                observation_records.push((path, content_hash, observation, status));
            }
            Some((observation_records, all_obs_files))
        } else {
            None
        };

        let mut result = UnifiedRebuildResult::default();
        let tx = self.db.transaction()?;
        for path_str in &removed_topics {
            delete_path_in_tx(&tx, self.vec_available, path_str)?;
            tx.execute("DELETE FROM indexed_files WHERE path = ?1", [path_str])?;
            self.last_refresh_stats.files_removed += 1;
        }
        for (path, path_str, bytes, content_hash, stat) in dirty_topics {
            delete_path_in_tx(&tx, self.vec_available, &path_str)?;
            result.chunks += insert_topic_in_tx(
                &tx,
                &self.chunk_config,
                scope_layout,
                scope,
                &path,
                &bytes,
                &content_hash,
            )?;
            upsert_indexed_file_in_tx(&tx, &path_str, "topic", stat, &content_hash, now)?;
            result.topics += 1;
            self.last_refresh_stats.files_reindexed += 1;
        }
        if let Some((observation_records, all_obs_files)) = obs_rebuild {
            let existing_obs_paths = {
                let mut stmt = tx.prepare(
                    "SELECT DISTINCT path FROM chunks WHERE origin = 'canonical' AND object_kind = 'observation'",
                )?;
                stmt.query_map([], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?
            };
            for path_str in existing_obs_paths {
                delete_path_in_tx(&tx, self.vec_available, &path_str)?;
            }
            tx.execute(
                "DELETE FROM indexed_files WHERE file_kind = 'observation'",
                [],
            )?;
            self.last_refresh_stats.files_removed += removed_obs_count;
            let superseded = superseded_observation_ids(&observation_records);
            for (path, content_hash, observation, mut status) in observation_records {
                if status == "uncommitted" {
                    continue;
                }
                if superseded.contains(&observation.id.as_uuid().to_string()) {
                    status = "superseded".to_owned();
                }
                result.chunks += insert_unified_text_in_tx(
                    &tx,
                    &self.chunk_config,
                    &UnifiedDocument {
                        path: &path,
                        object_id: &observation.id.as_uuid().to_string(),
                        object_kind: "observation",
                        scope,
                        validity: observation.project_validity.as_ref(),
                        revision: 1,
                        object_hash: &content_hash,
                        observation_kind: Some(observation_kind_name(observation.kind)),
                        observation_status: &status,
                        text: &observation.statement,
                        created_at: observation.created_at.timestamp(),
                    },
                )?;
                result.observations += 1;
                self.last_refresh_stats.files_reindexed += 1;
            }
            for (path_str, stat, content_hash) in all_obs_files {
                upsert_indexed_file_in_tx(&tx, &path_str, "observation", stat, &content_hash, now)?;
            }
        }
        for (path_str, kind, stat, content_hash) in stat_updates {
            if kind == "topic" || !needs_obs_sync {
                upsert_indexed_file_in_tx(&tx, &path_str, kind, Some(stat), &content_hash, now)?;
            }
        }
        tx.execute(schema::UPSERT_META_SQL, params!["repair_required", "0"])?;
        tx.execute(schema::UPSERT_META_SQL, params!["indexed_files_ready", "1"])?;
        tx.execute(
            schema::UPSERT_META_SQL,
            params!["observation_statuses_hash", statuses_hash],
        )?;
        tx.execute(
            schema::UPSERT_META_SQL,
            params!["canonical_fingerprint", fingerprint],
        )?;
        tx.commit()?;
        Ok(result)
    }

    fn indexed_files_ready(&self) -> Result<bool, rusqlite::Error> {
        let ready: Option<String> = self
            .db
            .query_row(schema::GET_META_SQL, ["indexed_files_ready"], |row| {
                row.get(0)
            })
            .optional()?;
        Ok(ready.as_deref() == Some("1"))
    }

    fn load_indexed_files(&self) -> Result<HashMap<String, IndexedFileRecord>, rusqlite::Error> {
        let mut stmt = self.db.prepare(
            "SELECT path, file_kind, size, mtime_secs, mtime_nanos, content_hash, indexed_at_secs, indexed_at_nanos
             FROM indexed_files",
        )?;
        let rows = stmt.query_map([], |row| {
            let mtime_nanos = u32::try_from(row.get::<_, i64>(4)?).unwrap_or(0);
            let indexed_at_nanos = u32::try_from(row.get::<_, i64>(7)?).unwrap_or(0);
            Ok((
                row.get::<_, String>(0)?,
                IndexedFileRecord {
                    file_kind: row.get(1)?,
                    size: row.get(2)?,
                    mtime: FileTimestamp {
                        secs: row.get(3)?,
                        nanos: mtime_nanos,
                    },
                    content_hash: row.get(5)?,
                    indexed_at: FileTimestamp {
                        secs: row.get(6)?,
                        nanos: indexed_at_nanos,
                    },
                },
            ))
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let (path, record) = row?;
            map.insert(path, record);
        }
        Ok(map)
    }

    fn clear_derived_index(&mut self) -> Result<(), rusqlite::Error> {
        let transaction = self.db.transaction()?;
        transaction.execute(schema::UPSERT_META_SQL, params!["repair_required", "1"])?;
        transaction.execute(
            "DELETE FROM meta WHERE key IN ('indexed_files_ready', 'observation_statuses_hash', 'canonical_fingerprint')",
            [],
        )?;
        transaction.execute(
            "INSERT INTO chunks_fts(chunks_fts) VALUES('delete-all')",
            [],
        )?;
        if self.vec_available {
            transaction.execute("DELETE FROM chunks_embeddings", [])?;
        }
        transaction.execute("DELETE FROM chunks", [])?;
        transaction.execute("DELETE FROM indexed_files", [])?;
        transaction.commit()
    }

    pub(crate) fn chunk_is_eligible(&self, chunk_id: &str, context: &UnifiedSearchContext) -> bool {
        let Some(metadata) = self.object_metadata(chunk_id).ok().flatten() else {
            return false;
        };
        if metadata.object_kind == "document" {
            return true;
        }
        if metadata.object_kind == "observation" && metadata.observation_status != "active" {
            return false;
        }
        if metadata.validity_kind == "branch_local"
            && (metadata.git_ref.as_ref() != context.git_ref.as_ref()
                || metadata.anchor_commit.as_ref() != context.anchor_commit.as_ref())
        {
            return false;
        }
        let hash_matches = std::fs::read(&metadata.canonical_path)
            .is_ok_and(|bytes| hash_bytes(&bytes) == metadata.object_hash);
        if !hash_matches {
            let _ = self
                .db
                .execute(schema::UPSERT_META_SQL, params!["repair_required", "1"]);
            return false;
        }
        true
    }

    pub(crate) fn object_priority(&self, chunk_id: &str) -> f64 {
        match self
            .object_metadata(chunk_id)
            .ok()
            .flatten()
            .and_then(|metadata| metadata.observation_kind)
            .as_deref()
        {
            Some("user_correction") => 1.35,
            Some("explicit") => 1.20,
            Some("experience_proposal") => 0.90,
            _ => 1.0,
        }
    }

    fn object_metadata(
        &self,
        chunk_id: &str,
    ) -> Result<Option<IndexedObjectMetadata>, rusqlite::Error> {
        self.db
            .query_row(
                "SELECT object_kind, object_hash, path, validity_kind, git_ref,
                        anchor_commit, observation_kind, observation_status
                 FROM chunks WHERE id = ?1",
                [chunk_id],
                |row| {
                    Ok(IndexedObjectMetadata {
                        object_kind: row.get(0)?,
                        object_hash: row.get(1)?,
                        canonical_path: row.get(2)?,
                        validity_kind: row.get(3)?,
                        git_ref: row.get(4)?,
                        anchor_commit: row.get(5)?,
                        observation_kind: row.get(6)?,
                        observation_status: row.get(7)?,
                    })
                },
            )
            .optional()
    }

    pub(super) fn repair_required(&self) -> bool {
        self.db
            .query_row(schema::GET_META_SQL, ["repair_required"], |row| {
                row.get::<_, String>(0)
            })
            .is_ok_and(|value| value == "1")
    }

    // -----------------------------------------------------------------------
    // Search
    // -----------------------------------------------------------------------
}

#[derive(Default)]
struct TopicIndexMetadata {
    id: Option<String>,
    revision: u64,
    validity: Option<ProjectValidity>,
}

fn parse_topic_metadata(text: &str) -> TopicIndexMetadata {
    let mut values = HashMap::new();
    if let Some(line) = text.lines().next()
        && let Some(metadata) = line
            .strip_prefix("<!-- nofy-memory:")
            .and_then(|value| value.strip_suffix(" -->"))
    {
        for pair in metadata.split(';') {
            if let Some((key, value)) = pair.trim().split_once('=') {
                values.insert(key.trim(), value.trim());
            }
        }
    }
    let validity = match values.get("validity").copied() {
        Some("branch_local") => {
            let git_ref = values.get("git_ref").copied().unwrap_or_default();
            let anchor_commit = values.get("anchor_commit").copied().unwrap_or_default();
            if git_ref.is_empty() || anchor_commit.is_empty() {
                None
            } else {
                Some(ProjectValidity::BranchLocal {
                    git_ref: git_ref.to_owned(),
                    anchor_commit: anchor_commit.to_owned(),
                })
            }
        }
        _ => Some(ProjectValidity::ProjectWide),
    };
    TopicIndexMetadata {
        id: values
            .get("id")
            .and_then(|value| uuid::Uuid::parse_str(value).ok())
            .map(|id| id.to_string()),
        revision: values
            .get("revision")
            .and_then(|value| value.parse().ok())
            .unwrap_or(1),
        validity,
    }
}

pub(super) fn collect_markdown_files(
    directory: &Path,
    files: &mut Vec<PathBuf>,
) -> std::io::Result<()> {
    match std::fs::symlink_metadata(directory) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    let mut entries = std::fs::read_dir(directory)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            collect_markdown_files(&path, files)?;
        } else if file_type.is_file() && path.extension().is_some_and(|extension| extension == "md")
        {
            files.push(path);
        }
    }
    Ok(())
}

fn read_observation_statuses(database: &Path) -> Result<HashMap<String, String>, rusqlite::Error> {
    let mode = JournalMode::for_db_path(database);
    if !database.is_file() {
        return Ok(HashMap::new());
    }
    let connection = mode.open_readonly_exact(database)?;
    let mut statement =
        connection.prepare("SELECT observation_id, status FROM observation_states")?;
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect()
}

const RACY_CLEAN_MARGIN_NANOS: i128 = 50_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FileTimestamp {
    secs: i64,
    nanos: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStat {
    size: i64,
    mtime: FileTimestamp,
    is_symlink: bool,
}

#[derive(Debug, Clone)]
struct IndexedFileRecord {
    file_kind: String,
    size: i64,
    mtime: FileTimestamp,
    content_hash: String,
    indexed_at: FileTimestamp,
}

struct UnifiedDocument<'a> {
    path: &'a Path,
    object_id: &'a str,
    object_kind: &'a str,
    scope: &'a MemoryScope,
    validity: Option<&'a ProjectValidity>,
    revision: u64,
    object_hash: &'a str,
    observation_kind: Option<&'a str>,
    observation_status: &'a str,
    text: &'a str,
    created_at: i64,
}

pub(super) fn system_time_to_timestamp(time: std::time::SystemTime) -> Option<FileTimestamp> {
    match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => Some(FileTimestamp {
            secs: i64::try_from(duration.as_secs()).ok()?,
            nanos: duration.subsec_nanos(),
        }),
        Err(error) => {
            let duration = error.duration();
            let secs = i64::try_from(duration.as_secs()).ok()?;
            let nanos = duration.subsec_nanos();
            if nanos == 0 {
                Some(FileTimestamp {
                    secs: secs.checked_neg()?,
                    nanos: 0,
                })
            } else {
                Some(FileTimestamp {
                    secs: secs.checked_add(1)?.checked_neg()?,
                    nanos: 1_000_000_000 - nanos,
                })
            }
        }
    }
}

fn current_file_timestamp() -> FileTimestamp {
    system_time_to_timestamp(std::time::SystemTime::now())
        .unwrap_or(FileTimestamp { secs: 0, nanos: 0 })
}

fn stat_file(path: &Path) -> std::io::Result<Option<FileStat>> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Ok(Some(FileStat {
            size: 0,
            mtime: FileTimestamp { secs: 0, nanos: 0 },
            is_symlink: true,
        }));
    }
    if !meta.is_file() {
        return Ok(None);
    }
    let Ok(size) = i64::try_from(meta.len()) else {
        return Ok(None);
    };
    let Some(mtime) = meta.modified().ok().and_then(system_time_to_timestamp) else {
        return Ok(None);
    };
    Ok(Some(FileStat {
        size,
        mtime,
        is_symlink: false,
    }))
}

pub(super) fn is_racy_clean(
    mtime: FileTimestamp,
    indexed_at: FileTimestamp,
    now: FileTimestamp,
) -> bool {
    if mtime.nanos == 0 {
        return indexed_at.secs <= mtime.secs || now.secs <= mtime.secs;
    }
    let elapsed = |later: FileTimestamp, earlier: FileTimestamp| -> Option<i128> {
        let later_ns = i128::from(later.secs) * 1_000_000_000 + i128::from(later.nanos);
        let earlier_ns = i128::from(earlier.secs) * 1_000_000_000 + i128::from(earlier.nanos);
        later_ns.checked_sub(earlier_ns)
    };
    elapsed(indexed_at, mtime).is_none_or(|delta| delta < RACY_CLEAN_MARGIN_NANOS)
        || elapsed(now, mtime).is_none_or(|delta| delta < RACY_CLEAN_MARGIN_NANOS)
}

fn can_skip_hash(
    cached: &IndexedFileRecord,
    file_kind: &str,
    stat: Option<FileStat>,
    now: FileTimestamp,
) -> bool {
    let Some(stat) = stat else {
        return false;
    };
    if stat.is_symlink
        || cached.size < 0
        || cached.file_kind != file_kind
        || cached.size != stat.size
        || cached.mtime != stat.mtime
    {
        return false;
    }
    !is_racy_clean(stat.mtime, cached.indexed_at, now)
}

fn hash_observation_statuses(statuses: &HashMap<String, String>) -> String {
    let mut pairs: Vec<(&String, &String)> = statuses.iter().collect();
    pairs.sort_unstable();
    let mut hasher = blake3::Hasher::new();
    for (id, status) in pairs {
        hasher.update((id.len() as u64).to_le_bytes().as_slice());
        hasher.update(id.as_bytes());
        hasher.update((status.len() as u64).to_le_bytes().as_slice());
        hasher.update(status.as_bytes());
    }
    hasher.finalize().to_hex().to_string()
}

fn fingerprint_from_hashes(
    files: &mut [(String, String)],
    statuses: &HashMap<String, String>,
) -> String {
    files.sort_unstable();
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"nofy-index-v2:");
    for (path, content_hash) in files.iter() {
        hasher.update((path.len() as u64).to_le_bytes().as_slice());
        hasher.update(path.as_bytes());
        hasher.update(content_hash.as_bytes());
    }
    let mut status_pairs: Vec<(&String, &String)> = statuses.iter().collect();
    status_pairs.sort_unstable();
    for (id, status) in status_pairs {
        hasher.update((id.len() as u64).to_le_bytes().as_slice());
        hasher.update(id.as_bytes());
        hasher.update(status.as_bytes());
    }
    hasher.finalize().to_hex().to_string()
}

fn superseded_observation_ids(
    observations: &[(PathBuf, String, Observation, String)],
) -> HashSet<String> {
    let proposal_ids = observations
        .iter()
        .filter(|(_, _, o, _)| o.kind == ObservationKind::ExperienceProposal)
        .map(|(_, _, o, _)| o.id)
        .collect::<HashSet<_>>();
    observations
        .iter()
        .filter(|(_, _, o, status)| {
            *status == "active"
                && matches!(
                    o.kind,
                    ObservationKind::UserCorrection | ObservationKind::ExperienceProposal
                )
        })
        .flat_map(|(_, _, o, _)| {
            o.supersedes
                .iter()
                .filter(|id| o.kind == ObservationKind::UserCorrection || proposal_ids.contains(id))
                .map(|id| id.as_uuid().to_string())
        })
        .collect()
}

fn delete_path_in_tx(
    tx: &rusqlite::Transaction<'_>,
    vec_available: bool,
    path_str: &str,
) -> Result<usize, rusqlite::Error> {
    let existing = {
        let mut stmt = tx.prepare("SELECT rowid, id, text FROM chunks WHERE path = ?1")?;
        stmt.query_map(params![path_str], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?
    };
    for (rowid, chunk_id, text) in &existing {
        tx.execute(
            "INSERT INTO chunks_fts(chunks_fts, rowid, text) VALUES('delete', ?1, ?2)",
            params![rowid, text],
        )?;
        if vec_available {
            let _ = tx.execute(
                "DELETE FROM chunks_embeddings WHERE chunk_id = ?1",
                params![chunk_id],
            );
        }
        tx.execute("DELETE FROM chunks WHERE id = ?1", params![chunk_id])?;
    }
    Ok(existing.len())
}

fn upsert_indexed_file_in_tx(
    tx: &rusqlite::Transaction<'_>,
    path_str: &str,
    file_kind: &str,
    stat: Option<FileStat>,
    content_hash: &str,
    indexed_at: FileTimestamp,
) -> Result<(), rusqlite::Error> {
    let (size, mtime_secs, mtime_nanos) = match stat {
        Some(stat) if !stat.is_symlink => (stat.size, stat.mtime.secs, i64::from(stat.mtime.nanos)),
        _ => (-1, 0, 0),
    };
    tx.execute(
        "INSERT INTO indexed_files
         (path, file_kind, size, mtime_secs, mtime_nanos, content_hash, indexed_at_secs, indexed_at_nanos)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(path) DO UPDATE SET
             file_kind = excluded.file_kind,
             size = excluded.size,
             mtime_secs = excluded.mtime_secs,
             mtime_nanos = excluded.mtime_nanos,
             content_hash = excluded.content_hash,
             indexed_at_secs = excluded.indexed_at_secs,
             indexed_at_nanos = excluded.indexed_at_nanos",
        params![
            path_str,
            file_kind,
            size,
            mtime_secs,
            mtime_nanos,
            content_hash,
            indexed_at.secs,
            i64::from(indexed_at.nanos),
        ],
    )?;
    Ok(())
}

fn insert_topic_in_tx(
    tx: &rusqlite::Transaction<'_>,
    chunk_config: &MemoryIndexConfig,
    scope_layout: &ScopeLayout,
    scope: &MemoryScope,
    path: &Path,
    bytes: &[u8],
    content_hash: &str,
) -> Result<usize, rusqlite::Error> {
    let text = String::from_utf8_lossy(bytes);
    let relative = path
        .strip_prefix(scope_layout.topics_directory())
        .unwrap_or(path)
        .to_string_lossy();
    let metadata = parse_topic_metadata(&text);
    let scope_key = scope_key(scope);
    let validity = match scope {
        MemoryScope::Personal => None,
        MemoryScope::Project(_) => metadata.validity.as_ref(),
    };
    let object_id = metadata.id.unwrap_or_else(|| {
        uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_URL,
            format!("nofy-topic:{scope_key}:{relative}").as_bytes(),
        )
        .to_string()
    });
    insert_unified_text_in_tx(
        tx,
        chunk_config,
        &UnifiedDocument {
            path,
            object_id: &object_id,
            object_kind: "topic",
            scope,
            validity,
            revision: metadata.revision,
            object_hash: content_hash,
            observation_kind: None,
            observation_status: "active",
            text: &text,
            created_at: file_created_at(path),
        },
    )
}

fn insert_unified_text_in_tx(
    tx: &rusqlite::Transaction<'_>,
    chunk_config: &MemoryIndexConfig,
    doc: &UnifiedDocument<'_>,
) -> Result<usize, rusqlite::Error> {
    let chunks = chunk_markdown(doc.text, chunk_config);
    let path_text = doc.path.to_string_lossy();
    let (scope_kind, project_id) = match doc.scope {
        MemoryScope::Personal => ("personal", None),
        MemoryScope::Project(project_id) => ("project", Some(project_id.as_uuid().to_string())),
    };
    let (validity_kind, git_ref, anchor_commit) = match doc.validity {
        None | Some(ProjectValidity::ProjectWide) => ("project_wide", None, None),
        Some(ProjectValidity::BranchLocal {
            git_ref,
            anchor_commit,
        }) => (
            "branch_local",
            Some(git_ref.as_str()),
            Some(anchor_commit.as_str()),
        ),
    };
    let source = format!("{scope_kind}_{}", doc.object_kind);
    let now = chrono::Utc::now().timestamp();
    for (position, chunk) in chunks.iter().enumerate() {
        let chunk_id = format!("{}:{}:{position}", doc.object_kind, doc.object_id);
        tx.execute(
            "INSERT INTO chunks
             (id, path, start_line, end_line, text, hash, source, origin,
              object_id, object_kind, scope_kind, project_id, validity_kind,
              git_ref, anchor_commit, revision, object_hash, observation_kind,
              observation_status, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'canonical', ?8, ?9,
                     ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
            params![
                chunk_id,
                path_text.as_ref(),
                chunk.start_line as i64,
                chunk.end_line as i64,
                chunk.text,
                chunk_hash(&chunk.text),
                source,
                doc.object_id,
                doc.object_kind,
                scope_kind,
                project_id,
                validity_kind,
                git_ref,
                anchor_commit,
                doc.revision as i64,
                doc.object_hash,
                doc.observation_kind,
                doc.observation_status,
                doc.created_at,
                now,
            ],
        )?;
        let rowid = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO chunks_fts(rowid, text) VALUES (?1, ?2)",
            params![rowid, chunk.text],
        )?;
    }
    Ok(chunks.len())
}

fn observation_json(bytes: &[u8]) -> Result<String, std::io::Error> {
    let text = String::from_utf8_lossy(bytes);
    let start = text.find("```json").ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "observation is missing a JSON fence",
        )
    })? + "```json".len();
    let rest = &text[start..];
    let end = rest.find("```").ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "observation JSON fence is not terminated",
        )
    })?;
    Ok(rest[..end].trim().to_owned())
}

fn observation_kind_name(kind: ObservationKind) -> &'static str {
    match kind {
        ObservationKind::User => "user",
        ObservationKind::UserCorrection => "user_correction",
        ObservationKind::Feedback => "feedback",
        ObservationKind::Project => "project",
        ObservationKind::Reference => "reference",
        ObservationKind::Explicit => "explicit",
        ObservationKind::ExperienceProposal => "experience_proposal",
    }
}

pub(super) fn scope_key(scope: &MemoryScope) -> String {
    match scope {
        MemoryScope::Personal => "personal".to_owned(),
        MemoryScope::Project(project_id) => format!("project:{}", project_id.as_uuid()),
    }
}

pub(super) fn hash_bytes(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

pub(super) fn file_created_at(path: &Path) -> i64 {
    path.metadata()
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_else(|| chrono::Utc::now().timestamp())
}
