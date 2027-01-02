//! Unified memory service: the only public read/write capability boundary.

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::config::{MemoryIndexConfig, MemorySearchConfig};
use crate::types::*;
use chrono::Utc;
use uuid::Uuid;

use crate::access::MemoryAccess;
use crate::consolidation::{
    ConsolidationAction, ConsolidationEngine, ConsolidationMode as EngineMode, ConsolidationPlan,
};
use crate::index::{UnifiedMemoryIndex, UnifiedSearchContext};
use crate::layout::{ScopeLayout, UnifiedMemoryLayout};
use crate::model::{
    ContentHash, MemoryScope, Observation, ObservationId, ObservationKind, ObservationStatus,
    OperationId, ProjectId, ProjectValidity, Provenance,
};
use crate::observation_store::ObservationStore;
use crate::state::UnifiedState;

mod durable;
#[cfg(feature = "agent-runtime")]
mod experience;
#[cfg(feature = "agent-runtime")]
pub(crate) mod experience_context;
mod helpers;
mod scoped;
pub mod semantic;
#[cfg(test)]
mod tests;
pub use durable::DurableUndoOptions;
use helpers::*;

#[derive(Clone)]
pub struct NofyMemoryServiceConfig {
    pub root: PathBuf,
    pub workspace: PathBuf,
    pub project_id: ProjectId,
    pub memory_enabled: bool,
    pub automatic_learning_enabled: bool,
    pub search: MemorySearchConfig,
    pub index: MemoryIndexConfig,
    pub embedding_dimensions: usize,
}

impl NofyMemoryServiceConfig {
    pub fn default_for_tests() -> Self {
        Self {
            root: PathBuf::new(),
            workspace: PathBuf::new(),
            project_id: ProjectId::new(),
            memory_enabled: true,
            automatic_learning_enabled: true,
            search: MemorySearchConfig {
                min_score: 0.0,
                ..MemorySearchConfig::default()
            },
            index: MemoryIndexConfig::default(),
            embedding_dimensions: 4,
        }
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum UndoEntry {
    Created {
        area: MemoryArea,
        relative_path: PathBuf,
        current_hash: ContentHash,
    },
    Revised {
        area: MemoryArea,
        relative_path: PathBuf,
        current_hash: ContentHash,
        previous_content: String,
    },
}

impl UndoEntry {
    fn location(&self) -> (&MemoryArea, &Path) {
        match self {
            Self::Created {
                area,
                relative_path,
                ..
            }
            | Self::Revised {
                area,
                relative_path,
                ..
            } => (area, relative_path),
        }
    }
}

const MAX_EPHEMERAL_UNDO_ENTRIES: usize = 256;

#[derive(Clone)]
struct UndoRecord {
    entry: Arc<UndoEntry>,
    deactivate: ObservationId,
    reactivate: Option<ObservationId>,
    // Canonical mutation and derived-index completion are separate boundaries.
    // Retrying the latter must never repeat an already successful mutation.
    applied: bool,
}

#[derive(Default)]
struct UndoCache {
    entries: HashMap<String, UndoRecord>,
    order: VecDeque<String>,
}

impl UndoCache {
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn get(&self, id: &str) -> Option<&UndoRecord> {
        self.entries.get(id)
    }

    fn get_mut(&mut self, id: &str) -> Option<&mut UndoRecord> {
        self.entries.get_mut(id)
    }

    fn insert(&mut self, id: String, record: UndoRecord) {
        if self.entries.contains_key(&id) {
            self.order.retain(|existing| existing != &id);
        }
        self.entries.insert(id.clone(), record);
        self.order.push_back(id);
        while self.entries.len() > MAX_EPHEMERAL_UNDO_ENTRIES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }

    fn remove(&mut self, id: &str) -> Option<UndoRecord> {
        let removed = self.entries.remove(id);
        if removed.is_some() {
            self.order.retain(|existing| existing != id);
        }
        removed
    }

    fn retain(&mut self, mut predicate: impl FnMut(&String, &mut UndoRecord) -> bool) {
        self.entries.retain(|key, value| predicate(key, value));
        self.order.retain(|id| self.entries.contains_key(id));
    }
}

const MAX_TOPIC_PATH_CACHE_ENTRIES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
struct CachedTopicLocation {
    area: MemoryArea,
    path: PathBuf,
}

#[derive(Default)]
struct TopicPathCache {
    entries: HashMap<String, CachedTopicLocation>,
    order: VecDeque<String>,
    #[cfg(test)]
    hits: usize,
    #[cfg(test)]
    misses: usize,
}

impl TopicPathCache {
    fn get(&self, id: &str) -> Option<CachedTopicLocation> {
        self.entries.get(id).cloned()
    }

    fn insert(&mut self, id: String, location: CachedTopicLocation) {
        if self.entries.contains_key(&id) {
            self.order.retain(|existing| existing != &id);
        }
        self.entries.insert(id.clone(), location);
        self.order.push_back(id);
        while self.entries.len() > MAX_TOPIC_PATH_CACHE_ENTRIES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }

    fn remove(&mut self, id: &str) {
        if self.entries.remove(id).is_some() {
            self.order.retain(|existing| existing != id);
        }
    }

    fn remove_by_path(&mut self, area: &MemoryArea, path: &Path) {
        self.entries
            .retain(|_, location| !(&location.area == area && location.path == path));
        self.order.retain(|id| self.entries.contains_key(id));
    }
}

pub struct NofyMemoryService {
    config: NofyMemoryServiceConfig,
    undo: Arc<Mutex<UndoCache>>,
    topic_paths: Arc<Mutex<TopicPathCache>>,
    query_context: Option<UnifiedSearchContext>,
    durable_undo: Option<DurableUndoOptions>,
}

impl NofyMemoryService {
    pub fn new(config: NofyMemoryServiceConfig) -> MemoryServiceResult<Self> {
        std::fs::create_dir_all(&config.root)
            .map_err(|error| MemoryServiceError::Internal(error.to_string()))?;
        std::fs::create_dir_all(&config.workspace)
            .map_err(|error| MemoryServiceError::Internal(error.to_string()))?;
        Ok(Self {
            config,
            undo: Arc::new(Mutex::new(UndoCache::default())),
            topic_paths: Arc::new(Mutex::new(TopicPathCache::default())),
            query_context: None,
            durable_undo: None,
        })
    }

    /// A declarative view changes ranking/context without reopening storage or
    /// discarding the original service's in-process undo receipts. None retains
    /// the original workspace discovery; an explicit context performs no scan.
    pub fn with_query_options(
        &self,
        search: MemorySearchConfig,
        context: Option<UnifiedSearchContext>,
    ) -> Self {
        let mut config = self.config.clone();
        config.search = search;
        Self {
            config,
            undo: self.undo.clone(),
            topic_paths: self.topic_paths.clone(),
            query_context: context,
            durable_undo: self.durable_undo,
        }
    }

    pub fn with_automatic_learning(&self, enabled: bool) -> Self {
        let mut config = self.config.clone();
        config.automatic_learning_enabled = enabled;
        Self {
            config,
            undo: self.undo.clone(),
            topic_paths: self.topic_paths.clone(),
            query_context: self.query_context.clone(),
            durable_undo: self.durable_undo,
        }
    }

    fn require_enabled(&self) -> MemoryServiceResult<()> {
        if self.config.memory_enabled {
            Ok(())
        } else {
            Err(MemoryServiceError::Disabled)
        }
    }

    fn layout(&self) -> UnifiedMemoryLayout {
        UnifiedMemoryLayout::new(&self.config.root)
    }

    fn domain_scope(&self, area: &MemoryArea) -> MemoryScope {
        match area {
            MemoryArea::Personal => MemoryScope::Personal,
            MemoryArea::Project => MemoryScope::Project(self.config.project_id),
        }
    }

    fn scope_layout(&self, area: &MemoryArea) -> ScopeLayout {
        self.layout().scope(&self.domain_scope(area))
    }

    fn access(&self, area: &MemoryArea) -> MemoryServiceResult<MemoryAccess> {
        let layout = self.layout();
        MemoryAccess::open(layout.meta_database(), self.scope_layout(area)).map_err(internal_error)
    }

    fn refresh_index(&self) -> MemoryServiceResult<()> {
        let mut index = UnifiedMemoryIndex::open(
            &self.config.root,
            self.config.project_id,
            self.config.index.clone(),
            self.config.embedding_dimensions,
        )
        .map_err(internal_error)?;
        index.refresh().map_err(internal_error)?;
        Ok(())
    }

    fn memory_state(&self, area: &MemoryArea) -> MemoryServiceResult<UnifiedState> {
        UnifiedState::open(
            self.layout().meta_database(),
            self.scope_layout(area).state_database(),
        )
        .map_err(internal_error)
    }

    fn next_generation(&self) -> MemoryServiceResult<u64> {
        self.memory_state(&MemoryArea::Personal)?
            .bump_snapshot_generation()
            .map_err(internal_error)
    }

    fn current_generation(&self) -> MemoryServiceResult<u64> {
        self.memory_state(&MemoryArea::Personal)?
            .snapshot_generation()
            .map_err(internal_error)
    }

    fn observation(&self, request: &RememberRequest) -> MemoryServiceResult<Observation> {
        let statement = request.statement.trim();
        if statement.is_empty() {
            return Err(MemoryServiceError::InvalidRequest(
                "记忆内容不能为空".to_owned(),
            ));
        }
        reject_secret(statement)?;
        if sensitive_category(statement).is_some() && !request.confirm_sensitive {
            return Err(MemoryServiceError::ConfirmationRequired(format!(
                "这条内容可能包含敏感个人信息；确认后才会保存到{}",
                request.area.user_label()
            )));
        }
        let content_hash = content_hash(statement);
        Ok(Observation {
            id: ObservationId::new(),
            scope: self.domain_scope(&request.area),
            kind: ObservationKind::Explicit,
            statement: statement.to_owned(),
            keywords: Vec::new(),
            aliases: Vec::new(),
            supersedes: Vec::new(),
            project_validity: match request.area {
                MemoryArea::Personal => None,
                MemoryArea::Project => Some(ProjectValidity::ProjectWide),
            },
            provenance: Provenance {
                session_id: "explicit-memory".to_owned(),
                turn_id: Uuid::new_v4().to_string(),
                model: "user".to_owned(),
                prompt_version: "explicit-v1".to_owned(),
                source_hash: content_hash.clone(),
            },
            content_hash,
            created_at: Utc::now(),
        })
    }

    fn cache_topic_path(
        &self,
        id: &str,
        area: &MemoryArea,
        path: PathBuf,
    ) -> MemoryServiceResult<()> {
        self.topic_paths
            .lock()
            .map_err(|_| internal_error("memory topic cache lock poisoned"))?
            .insert(
                id.to_owned(),
                CachedTopicLocation {
                    area: area.clone(),
                    path,
                },
            );
        Ok(())
    }

    fn evict_topic_id(&self, id: &str) -> MemoryServiceResult<()> {
        self.topic_paths
            .lock()
            .map_err(|_| internal_error("memory topic cache lock poisoned"))?
            .remove(id);
        Ok(())
    }

    pub(super) fn evict_topic_path(
        &self,
        area: &MemoryArea,
        relative_path: &Path,
    ) -> MemoryServiceResult<()> {
        let full_path = self
            .scope_layout(area)
            .topics_directory()
            .join(relative_path);
        self.topic_paths
            .lock()
            .map_err(|_| internal_error("memory topic cache lock poisoned"))?
            .remove_by_path(area, &full_path);
        Ok(())
    }

    fn locate_topic(&self, id: &str) -> MemoryServiceResult<LocatedTopic> {
        self.locate_topic_in(id, &[MemoryArea::Personal, MemoryArea::Project])
    }

    fn locate_topic_in(&self, id: &str, areas: &[MemoryArea]) -> MemoryServiceResult<LocatedTopic> {
        let cached = self
            .topic_paths
            .lock()
            .map_err(|_| internal_error("memory topic cache lock poisoned"))?
            .get(id);
        if let Some(cached) = cached
            && areas.contains(&cached.area)
        {
            if let Ok(content) = std::fs::read_to_string(&cached.path) {
                let metadata = parse_topic(&content);
                let scope = self.scope_layout(&cached.area);
                if metadata.id.as_deref() == Some(id)
                    && let Ok(relative_path) = cached.path.strip_prefix(scope.topics_directory())
                {
                    #[cfg(test)]
                    if let Ok(mut cache) = self.topic_paths.lock() {
                        cache.hits += 1;
                    }
                    return Ok(LocatedTopic {
                        area: cached.area,
                        relative_path: relative_path.to_path_buf(),
                        content_hash: content_hash(&content),
                        content,
                        metadata,
                    });
                }
            }
            self.evict_topic_id(id)?;
        }

        let mut discovered = Vec::new();
        let mut found = None;
        for area in areas {
            let scope = self.scope_layout(area);
            let mut files = Vec::new();
            collect_markdown(&scope.topics_directory(), &mut files).map_err(internal_error)?;
            for path in files {
                let content = std::fs::read_to_string(&path).map_err(internal_error)?;
                let metadata = parse_topic(&content);
                if let Some(found_id) = metadata.id.as_deref() {
                    discovered.push((
                        found_id.to_owned(),
                        CachedTopicLocation {
                            area: area.clone(),
                            path: path.clone(),
                        },
                    ));
                }
                if metadata.id.as_deref() == Some(id) {
                    let relative_path = path
                        .strip_prefix(scope.topics_directory())
                        .map_err(internal_error)?
                        .to_path_buf();
                    found = Some(LocatedTopic {
                        area: area.clone(),
                        relative_path,
                        content_hash: content_hash(&content),
                        content,
                        metadata,
                    });
                    break;
                }
            }
            if found.is_some() {
                break;
            }
        }
        {
            let mut cache = self
                .topic_paths
                .lock()
                .map_err(|_| internal_error("memory topic cache lock poisoned"))?;
            #[cfg(test)]
            {
                cache.misses += 1;
            }
            for (topic_id, location) in discovered {
                cache.insert(topic_id, location);
            }
            if found.is_none()
                && areas.contains(&MemoryArea::Personal)
                && areas.contains(&MemoryArea::Project)
            {
                cache.remove(id);
            }
        }
        found.ok_or(MemoryServiceError::NotFound)
    }

    fn load_observation(&self, area: &MemoryArea, id: ObservationId) -> Option<Observation> {
        let path = self
            .scope_layout(area)
            .observations_directory()
            .join(format!("{}.md", id.as_uuid()));
        let meta = std::fs::symlink_metadata(&path).ok()?;
        if !meta.is_file() || meta.file_type().is_symlink() {
            return None;
        }
        let content = std::fs::read_to_string(&path).ok()?;
        let json = content
            .split_once("```json\n")
            .and_then(|(_, tail)| tail.rsplit_once("\n```").map(|(json, _)| json))?;
        serde_json::from_str(json).ok()
    }

    fn locate_observation_in(
        &self,
        id: &str,
        areas: &[MemoryArea],
    ) -> MemoryServiceResult<LocatedObservation> {
        let uuid = Uuid::parse_str(id).map_err(|_| MemoryServiceError::NotFound)?;
        let obs_id = ObservationId::try_from(uuid).map_err(|_| MemoryServiceError::NotFound)?;
        for area in areas {
            let scope = self.scope_layout(area);
            let path = scope
                .observations_directory()
                .join(format!("{}.md", obs_id.as_uuid()));
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.is_file() || meta.file_type().is_symlink() {
                continue;
            }
            let bytes = std::fs::read(&path).map_err(internal_error)?;
            let content = String::from_utf8(bytes.clone()).map_err(internal_error)?;
            let Some(json) = content
                .split_once("```json\n")
                .and_then(|(_, tail)| tail.rsplit_once("\n```").map(|(json, _)| json))
            else {
                continue;
            };
            let observation: Observation = serde_json::from_str(json).map_err(internal_error)?;
            let state = self.memory_state(area)?;
            let view = state
                .observation_view(observation)
                .map_err(internal_error)?;
            if view.status != ObservationStatus::Active {
                continue;
            }
            return Ok(LocatedObservation {
                area: area.clone(),
                content_hash: ContentHash::parse(hash_bytes(&bytes)).map_err(internal_error)?,
                observation: view.observation,
            });
        }
        Err(MemoryServiceError::NotFound)
    }

    fn remember_undo(
        &self,
        operation_id: OperationId,
        entry: UndoEntry,
        deactivate: ObservationId,
        reactivate: Option<ObservationId>,
    ) -> MemoryServiceResult<UndoToken> {
        let id = operation_id.as_uuid().to_string();
        if self.durable_undo.is_some() {
            self.activate_undo(operation_id, entry.location().0)?;
            return Ok(UndoToken {
                operation_id: id,
                generation: 1,
            });
        }
        self.undo
            .lock()
            .map_err(|_| internal_error("memory undo lock poisoned"))?
            .insert(
                id.clone(),
                UndoRecord {
                    entry: Arc::new(entry),
                    deactivate,
                    reactivate,
                    applied: false,
                },
            );
        Ok(UndoToken {
            operation_id: id,
            generation: 1,
        })
    }

    fn undo_record(&self, token: &UndoToken) -> MemoryServiceResult<UndoRecord> {
        if token.generation != 1 {
            return Err(MemoryServiceError::Conflict);
        }
        self.undo
            .lock()
            .map_err(|_| internal_error("memory undo lock poisoned"))?
            .get(&token.operation_id)
            .cloned()
            .ok_or(MemoryServiceError::NotFound)
    }

    // Callers hold the scope write guard through receipt finalization.
    fn write_remembered_topic(
        &self,
        request: &RememberRequest,
        operation_id: OperationId,
    ) -> MemoryServiceResult<(MemoryTarget, UndoEntry, ObservationId)> {
        self.ensure_undo_ready(&request.area, None)?;
        let observation = self.observation(request)?;
        let topic_id = Uuid::new_v4();
        let title = request
            .title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| summarize(&observation.statement));
        let relative_path = PathBuf::from(format!("remembered-{topic_id}.md"));
        let content = topic_content(topic_id, 1, observation.id, &title, &observation.statement);
        let hash = content_hash(&content);
        let entry = UndoEntry::Created {
            area: request.area.clone(),
            relative_path: relative_path.clone(),
            current_hash: hash.clone(),
        };
        self.prepare_undo(
            operation_id,
            &topic_id.to_string(),
            &entry,
            observation.id,
            None,
            content.len(),
        )?;
        let store = ObservationStore::new(self.config.root.clone());
        if let Err(error) = store.persist(&observation, ObservationStatus::Active) {
            let _ = self.abort_prepared_undo(operation_id, &request.area);
            return Err(internal_error(error));
        }
        if let Err(error) =
            self.access(&request.area)?
                .create_topic(operation_id, &relative_path, &content)
        {
            let _ = store.delete_forgotten_observation(&observation.scope, observation.id);
            let _ = self.abort_prepared_undo(operation_id, &request.area);
            return Err(internal_error(error));
        }
        self.cache_topic_path(
            &topic_id.to_string(),
            &request.area,
            self.scope_layout(&request.area)
                .topics_directory()
                .join(&relative_path),
        )?;
        self.refresh_index()?;
        Ok((
            MemoryTarget {
                id: topic_id.to_string(),
                expected_hash: Some(hash.as_str().to_owned()),
            },
            entry,
            observation.id,
        ))
    }
}

#[async_trait::async_trait]
impl MemoryService for NofyMemoryService {
    async fn search(&self, request: SearchRequest) -> MemoryServiceResult<SearchPage> {
        self.search_in(request, &[MemoryArea::Personal, MemoryArea::Project])
            .await
    }

    async fn list(&self, request: ListMemoryRequest) -> MemoryServiceResult<MemoryList> {
        self.require_enabled()?;
        let areas = match request.area {
            Some(area) => vec![area],
            None => vec![MemoryArea::Personal, MemoryArea::Project],
        };
        let mut items = Vec::new();
        let mut discovered = Vec::new();
        for area in areas {
            let scope = self.scope_layout(&area);
            let mut files = Vec::new();
            collect_markdown(&scope.topics_directory(), &mut files).map_err(internal_error)?;
            for path in files {
                let mut file = std::fs::File::open(&path).map_err(internal_error)?;
                let updated_at = timestamp_seconds(
                    file.metadata()
                        .and_then(|meta| meta.modified())
                        .map_err(internal_error)?,
                )?;
                let mut content = String::new();
                file.read_to_string(&mut content).map_err(internal_error)?;
                let metadata = parse_topic(&content);
                if let Some(id) = metadata.id {
                    discovered.push((
                        id.clone(),
                        CachedTopicLocation {
                            area: area.clone(),
                            path,
                        },
                    ));
                    items.push(MemoryListItem {
                        target: MemoryTarget {
                            id,
                            expected_hash: Some(content_hash(&content).as_str().to_owned()),
                        },
                        area: area.clone(),
                        summary: metadata.body,
                        updated_at,
                    });
                }
            }
        }
        if !discovered.is_empty() {
            let mut cache = self
                .topic_paths
                .lock()
                .map_err(|_| internal_error("memory topic cache lock poisoned"))?;
            for (id, location) in discovered {
                cache.insert(id, location);
            }
        }
        Ok(MemoryList { items })
    }

    async fn get(&self, target: MemoryTarget) -> MemoryServiceResult<MemoryDocument> {
        self.get_in(target, &[MemoryArea::Personal, MemoryArea::Project])
            .await
    }

    async fn explain(&self, target: MemoryTarget) -> MemoryServiceResult<MemoryExplanation> {
        self.explain_in(target, &[MemoryArea::Personal, MemoryArea::Project])
            .await
    }

    async fn remember(&self, request: RememberRequest) -> MemoryServiceResult<RememberReceipt> {
        self.require_enabled()?;
        let scope_layout = self.scope_layout(&request.area);
        let _scope_write = crate::scope_write_lock::ScopeWriteGuard::acquire(scope_layout.root())
            .map_err(internal_error)?;
        let operation_id = OperationId::new();
        let (target, entry, obs_id) = self.write_remembered_topic(&request, operation_id)?;
        let undo_token = self.remember_undo(operation_id, entry, obs_id, None)?;
        Ok(RememberReceipt {
            target,
            area_label: request.area.user_label().to_owned(),
            summary: request.statement.trim().to_owned(),
            undo_token,
            snapshot_generation: self.next_generation()?,
        })
    }

    async fn revise(&self, request: ReviseTopicRequest) -> MemoryServiceResult<TopicRevision> {
        self.revise_in(request, &[MemoryArea::Personal, MemoryArea::Project])
            .await
    }

    async fn forget(&self, request: ForgetRequest) -> MemoryServiceResult<ForgetReceipt> {
        self.forget_in(request, &[MemoryArea::Personal, MemoryArea::Project])
            .await
    }

    async fn undo(&self, token: UndoToken) -> MemoryServiceResult<UndoReceipt> {
        self.require_enabled()?;
        if self.durable_undo.is_some() {
            return self.persistent_undo(token);
        }
        let area = self.undo_record(&token)?.entry.location().0.clone();
        let scope = self.scope_layout(&area);
        // Match remember/revise/forget lock order: scope first, then the short
        // cache lock. Recheck after acquiring it: another undo/forget may win.
        let _scope_write = crate::scope_write_lock::ScopeWriteGuard::acquire(scope.root())
            .map_err(internal_error)?;
        let record = self.undo_record(&token)?;
        if !record.applied {
            match record.entry.as_ref() {
                UndoEntry::Created {
                    area,
                    relative_path,
                    current_hash,
                } => {
                    self.access(area)?
                        .delete_topic(OperationId::new(), relative_path, current_hash, None)
                        .map_err(internal_error)?;
                    self.evict_topic_path(area, relative_path)?;
                }
                UndoEntry::Revised {
                    area,
                    relative_path,
                    current_hash,
                    previous_content,
                } => self
                    .access(area)?
                    .update_topic(
                        OperationId::new(),
                        relative_path,
                        current_hash,
                        previous_content,
                        None,
                    )
                    .map_err(internal_error)?,
            }
            let state = self.memory_state(&area)?;
            state
                .set_observation_status(record.deactivate, ObservationStatus::Superseded, None)
                .map_err(internal_error)?;
            if let Some(previous) = record.reactivate {
                state
                    .set_observation_status(previous, ObservationStatus::Active, None)
                    .map_err(internal_error)?;
            }
            self.undo
                .lock()
                .map_err(|_| internal_error("memory undo lock poisoned"))?
                .get_mut(&token.operation_id)
                .ok_or(MemoryServiceError::NotFound)?
                .applied = true;
        }
        self.refresh_index()?;
        let snapshot_generation = self.next_generation()?;
        self.undo
            .lock()
            .map_err(|_| internal_error("memory undo lock poisoned"))?
            .remove(&token.operation_id);
        Ok(UndoReceipt {
            restored: true,
            snapshot_generation,
        })
    }

    async fn capture(&self, _request: CaptureRequest) -> MemoryServiceResult<CaptureReceipt> {
        self.require_enabled()?;
        if !self.config.automatic_learning_enabled {
            return Ok(CaptureReceipt { queued: false });
        }
        // A string ID is not proof that a successful top-level turn has been
        // durably committed. Hosts enqueue through CaptureQueue after their
        // barrier; modular hosts use the runtime-issued durable turn receipt.
        Err(MemoryServiceError::Unavailable(
            "capture requires the host durable-turn adapter".into(),
        ))
    }

    async fn consolidate(
        &self,
        request: ConsolidateRequest,
    ) -> MemoryServiceResult<OperationReceipt> {
        self.require_enabled()?;
        let operation_id = OperationId::new();
        let scope = self.domain_scope(&request.area);
        // Selection, validation, canonical commit, archive, and rollback share
        // one synchronous scope transaction; no async await occurs below.
        let scope_layout = self.scope_layout(&request.area);
        let _scope_write = crate::scope_write_lock::ScopeWriteGuard::acquire(scope_layout.root())
            .map_err(internal_error)?;
        self.ensure_undo_ready(&request.area, None)?;
        let mut observations = Vec::new();
        let mut batch_bytes = 0usize;
        let mut oversized_notes = 0usize;
        for observation in self.active_observations(&request.area)? {
            let bytes = curator_topic_content(&observation).len();
            if bytes > 16 * 1024 {
                oversized_notes += 1;
                // Remains Active but needs an explicit shorter revision/manual
                // pass; never claim a later automatic batch can shrink it.
                continue;
            }
            if batch_bytes.saturating_add(bytes) > 256 * 1024 {
                continue; // An eligible note remains Active for the next batch.
            }
            batch_bytes += bytes;
            observations.push(observation);
            if observations.len() == 20 {
                break;
            }
        }
        let processed = observations.len();
        if observations.is_empty()
            && oversized_notes != 0
            && request.mode != crate::types::ConsolidationMode::RecordOnly
        {
            return Err(MemoryServiceError::InvalidRequest(format!(
                "有 {oversized_notes} 条待整理记忆超过单条 16 KiB 上限；请先手动缩短或拆分内容，再重试整理。原始记忆仍保留，未归档。"
            )));
        }
        if request.mode == crate::types::ConsolidationMode::RecordOnly || observations.is_empty() {
            return Ok(OperationReceipt {
                operation_id: operation_id.as_uuid().to_string(),
                accepted: false,
                area: request.area,
                mode: request.mode,
                processed,
            });
        }
        let evidence = observations
            .iter()
            .map(|observation| observation.id)
            .collect::<Vec<_>>();
        let actions = observations
            .iter()
            .map(|observation| ConsolidationAction::Create {
                path: PathBuf::from(format!("curated-{}.md", observation.id.as_uuid())),
                content: curator_topic_content(observation),
            })
            .collect();
        let plan = ConsolidationPlan {
            operation_id,
            scope,
            evidence,
            actions,
        };
        let mode = match request.mode {
            crate::types::ConsolidationMode::RecordOnly => EngineMode::RecordOnly,
            crate::types::ConsolidationMode::Shadow => EngineMode::Shadow,
            crate::types::ConsolidationMode::Active => EngineMode::Active,
        };
        let engine = ConsolidationEngine::new(
            self.config.root.clone(),
            self.config.project_id,
            self.config.index.clone(),
            self.config.embedding_dimensions,
        );
        let receipt = engine
            .execute_with_lease(
                &plan,
                mode,
                &format!("memory-service-{}", std::process::id()),
                Utc::now().timestamp(),
                60,
                None,
            )
            .map_err(internal_error)?;
        if receipt.phase == crate::model::OperationPhase::Completed {
            self.next_generation()?;
        }
        Ok(OperationReceipt {
            operation_id: receipt.operation_id.as_uuid().to_string(),
            accepted: true,
            area: request.area,
            mode: request.mode,
            processed,
        })
    }

    async fn snapshot(&self, request: SnapshotRequest) -> MemoryServiceResult<MemorySnapshot> {
        self.snapshot_in(request, &[MemoryArea::Personal, MemoryArea::Project])
            .await
    }
}
