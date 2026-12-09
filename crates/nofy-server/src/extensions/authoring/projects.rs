use super::{AuthoringRouteState, factory_kinds};
use crate::assembly::project_error;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::HeaderMap,
    routing::{get, post},
};
use base64::Engine;
use nofy_agent_host::{HostError, Result, auth::Scope};
use nofy_agent_project::{
    FactoryKinds, ProjectStore, ProjectView, Source, TemplateRegistry, repository::ModuleStore,
};
use nofy_protocol::{
    PatchOpList, ProjectCreateInput, ProjectExportFormat, ProjectExportInput, ProjectListInput,
    ProjectPatchInput,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const MAX_CACHED_ARCHIVES: usize = 64;
const MAX_CACHED_ARCHIVE_TOTAL_BYTES: usize = 64 * 1024 * 1024;
const MAX_SINGLE_ARCHIVE_BYTES: usize = 32 * 1024 * 1024;
const ARCHIVE_CACHE_TTL: Duration = Duration::from_secs(15 * 60);

struct CachedArchive {
    sha256: String,
    bytes: Arc<Vec<u8>>,
    inserted_at: Instant,
}

#[derive(Default)]
struct ArchiveCacheState {
    entries: HashMap<String, CachedArchive>,
    order: VecDeque<String>,
    total_bytes: usize,
}

#[derive(Default)]
pub(crate) struct ArchiveCache {
    state: Mutex<ArchiveCacheState>,
    max_entries: usize,
    max_total_bytes: usize,
    max_single_bytes: usize,
    ttl: Duration,
}

impl ArchiveCache {
    pub(crate) fn new() -> Self {
        Self::with_limits(
            MAX_CACHED_ARCHIVES,
            MAX_CACHED_ARCHIVE_TOTAL_BYTES,
            MAX_SINGLE_ARCHIVE_BYTES,
            ARCHIVE_CACHE_TTL,
        )
    }

    fn with_limits(
        max_entries: usize,
        max_total_bytes: usize,
        max_single_bytes: usize,
        ttl: Duration,
    ) -> Self {
        Self {
            state: Mutex::new(ArchiveCacheState::default()),
            max_entries,
            max_total_bytes,
            max_single_bytes,
            ttl,
        }
    }

    fn prune_expired(state: &mut ArchiveCacheState, now: Instant, ttl: Duration) {
        while let Some(front) = state.order.front() {
            let expired = state
                .entries
                .get(front)
                .is_none_or(|entry| now.saturating_duration_since(entry.inserted_at) >= ttl);
            if !expired {
                break;
            }
            if let Some(key) = state.order.pop_front()
                && let Some(removed) = state.entries.remove(&key)
            {
                state.total_bytes = state.total_bytes.saturating_sub(removed.bytes.len());
            }
        }
    }

    fn insert(
        &self,
        key: String,
        sha256: String,
        bytes: Vec<u8>,
    ) -> Result<(String, Arc<Vec<u8>>)> {
        validate_hex_digest(&key)?;
        validate_hex_digest(&sha256)?;
        if bytes.len() > self.max_single_bytes || bytes.len() > self.max_total_bytes {
            return Err(HostError::Invalid(
                "source archive exceeds in-memory cache limit".into(),
            ));
        }
        let now = Instant::now();
        let mut state = self
            .state
            .lock()
            .map_err(|_| HostError::Unavailable("archive cache unavailable".into()))?;
        Self::prune_expired(&mut state, now, self.ttl);
        if let Some(existing) = state.entries.get_mut(&key) {
            existing.inserted_at = now;
            let result = (existing.sha256.clone(), Arc::clone(&existing.bytes));
            state.order.retain(|entry| entry != &key);
            state.order.push_back(key);
            return Ok(result);
        }
        let incoming = bytes.len();
        while state.entries.len() >= self.max_entries
            || state.total_bytes.saturating_add(incoming) > self.max_total_bytes
        {
            let Some(oldest) = state.order.pop_front() else {
                break;
            };
            if let Some(removed) = state.entries.remove(&oldest) {
                state.total_bytes = state.total_bytes.saturating_sub(removed.bytes.len());
            }
        }
        let shared = Arc::new(bytes);
        state.total_bytes = state.total_bytes.saturating_add(incoming);
        state.entries.insert(
            key.clone(),
            CachedArchive {
                sha256: sha256.clone(),
                bytes: Arc::clone(&shared),
                inserted_at: now,
            },
        );
        state.order.push_back(key);
        Ok((sha256, shared))
    }

    fn get(&self, key: &str) -> Result<Option<(String, Arc<Vec<u8>>)>> {
        validate_hex_digest(key)?;
        let now = Instant::now();
        let mut state = self
            .state
            .lock()
            .map_err(|_| HostError::Unavailable("archive cache unavailable".into()))?;
        Self::prune_expired(&mut state, now, self.ttl);
        let Some(entry) = state.entries.get_mut(key) else {
            return Ok(None);
        };
        entry.inserted_at = now;
        let result = (entry.sha256.clone(), Arc::clone(&entry.bytes));
        state.order.retain(|item| item != key);
        state.order.push_back(key.to_owned());
        Ok(Some(result))
    }
}

fn validate_hex_digest(id: &str) -> Result<()> {
    if id.len() != 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(project_error(nofy_agent_project::Error::new(
            "local_input",
            "invalid archive digest",
        )));
    }
    Ok(())
}

pub(super) fn router() -> Router<AuthoringRouteState> {
    Router::new()
        .route("/api/v1/projects", get(list_projects).post(create_project))
        .route(
            "/api/v1/projects/{id}",
            get(inspect_project).delete(delete_project),
        )
        .route("/api/v1/projects/{id}/patch", post(patch_project))
        .route("/api/v1/projects/{id}/export", get(export_project))
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| HostError::Unavailable(e.to_string()))?
}

fn compact_view(
    project: ProjectView,
    kinds: &FactoryKinds,
    library: &ModuleStore,
) -> Result<Value> {
    let resolved = library.hydrate(&project.source);
    let mut inspection = match resolved {
        Ok(source) => nofy_agent_project::inspect(&source, kinds).map_err(project_error)?,
        Err(error) => {
            let mut inspection =
                nofy_agent_project::inspect(&project.source, kinds).map_err(project_error)?;
            if let Some(obj) = inspection.as_object_mut() {
                obj.insert("status".into(), json!("incomplete"));
                obj.insert(
                    "issue".into(),
                    json!({"code": error.code, "message": error.message, "details": error.details}),
                );
            }
            inspection
        }
    };
    if let Some(obj) = inspection.as_object_mut() {
        obj.insert("source_digest".into(), json!(project.source_digest));
    }
    Ok(json!({
        "project_id": project.project_id,
        "revision": project.revision,
        "source_digest": project.source_digest,
        "inspection": inspection
    }))
}

pub(crate) async fn op_list_projects(
    store: ProjectStore,
    library: ModuleStore,
    kinds: FactoryKinds,
    input: ProjectListInput,
) -> Result<Value> {
    let after = input.after.unwrap_or_default();
    let limit = usize::try_from(input.limit.unwrap_or(32))
        .map_err(|_| HostError::Invalid("project page limit out of range".into()))?;
    blocking(move || {
        let page = store.list(&after, limit).map_err(project_error)?;
        let cursor = if page.len() == limit {
            page.last().map(|p| p.project_id.clone())
        } else {
            None
        };
        let items = page
            .into_iter()
            .map(|p| compact_view(p, &kinds, &library))
            .collect::<Result<Vec<_>>>()?;
        Ok(json!({"projects": items, "next_cursor": cursor}))
    })
    .await
}

pub(crate) async fn op_create_project(
    store: ProjectStore,
    templates: Option<TemplateRegistry>,
    library: ModuleStore,
    kinds: FactoryKinds,
    input: ProjectCreateInput,
) -> Result<Value> {
    blocking(move || {
        let source = match (input.source, input.preset) {
            (Some(_), Some(_)) => {
                return Err(HostError::Invalid("choose source or preset".into()));
            }
            (Some(source_obj), None) => {
                serde_json::from_value::<Source>(source_obj.into_value())
                    .map_err(|err| HostError::Invalid(format!("invalid project source: {err}")))?
            }
            (None, Some(preset_id)) => templates
                .ok_or(HostError::NotFound)?
                .get(
                    &preset_id,
                    input.preset_version.as_deref(),
                    input.agent.as_deref(),
                )
                .map_err(project_error)?,
            (None, None) => {
                let agent = input.agent.as_deref().unwrap_or("main");
                Source::empty(agent, &input.project_id).map_err(project_error)?
            }
        };
        let put = store
            .put(
                &input.project_id,
                input.expected_revision.as_deref(),
                source,
            )
            .map_err(project_error)?;
        compact_view(put, &kinds, &library)
    })
    .await
}

pub(crate) async fn op_inspect_project(
    store: ProjectStore,
    library: ModuleStore,
    kinds: FactoryKinds,
    project_id: String,
) -> Result<Value> {
    blocking(move || {
        let project = store.get(&project_id).map_err(project_error)?;
        compact_view(project, &kinds, &library)
    })
    .await
}

pub(crate) async fn op_patch_project(
    store: ProjectStore,
    library: ModuleStore,
    kinds: FactoryKinds,
    input: ProjectPatchInput,
) -> Result<Value> {
    blocking(move || {
        let updated = store
            .update_optimistic(
                &input.project_id,
                input.expected_revision.as_deref(),
                |before| {
                    let mut source = before.clone();
                    nofy_agent_project::patch(
                        &mut source,
                        &input.ops.0,
                        &kinds,
                        |repository, name, version| library.package(repository, name, version),
                    )?;
                    Ok(source)
                },
            )
            .map_err(project_error)?;
        compact_view(updated, &kinds, &library)
    })
    .await
}

pub(crate) async fn op_export_project(
    store: ProjectStore,
    library: ModuleStore,
    cache: Arc<ArchiveCache>,
    input: ProjectExportInput,
) -> Result<Value> {
    let format = input.format.unwrap_or_default();
    let offset = input.offset.unwrap_or(0);
    let limit = usize::try_from(input.limit.unwrap_or(64 * 1024))
        .map_err(|_| HostError::Invalid("archive chunk limit out of range".into()))?;
    if format == ProjectExportFormat::Archive && !(1..=1024 * 1024).contains(&limit) {
        return Err(HostError::Invalid("chunk limit must be 1..1048576".into()));
    }
    blocking(move || {
        let project = store.get(&input.project_id).map_err(project_error)?;
        match format {
            ProjectExportFormat::Source => Ok(json!({
                "project_id": project.project_id,
                "revision": project.revision,
                "source_digest": project.source_digest,
                "format": "source",
                "source": project.source,
            })),
            ProjectExportFormat::Archive => {
                let (sha256, archive_bytes) = match cache.get(&project.source_digest)? {
                    Some(hit) => hit,
                    None => {
                        let hydrated = library.hydrate(&project.source).map_err(project_error)?;
                        let packed = nofy_agent_project::pack(&hydrated).map_err(project_error)?;
                        let sha256 = nofy_agent_project::digest(&packed);
                        cache.insert(project.source_digest.clone(), sha256, packed)?
                    }
                };
                let total = archive_bytes.len() as u64;
                if offset > total {
                    return Err(HostError::Invalid(
                        "archive offset exceeds total size".into(),
                    ));
                }
                let start = usize::try_from(offset)
                    .map_err(|_| HostError::Invalid("archive offset exceeds total size".into()))?;
                let end = start.saturating_add(limit).min(archive_bytes.len());
                let slice = archive_bytes
                    .get(start..end)
                    .ok_or_else(|| HostError::Invalid("archive slice out of range".into()))?;
                let next = offset.saturating_add(slice.len() as u64);
                Ok(json!({
                    "project_id": project.project_id,
                    "revision": project.revision,
                    "source_digest": project.source_digest,
                    "format": "archive",
                    "sha256": sha256,
                    "offset": offset.to_string(),
                    "next_offset": next.to_string(),
                    "total": total.to_string(),
                    "eof": next == total,
                    "encoding": "base64",
                    "content": base64::engine::general_purpose::STANDARD.encode(slice),
                }))
            }
        }
    })
    .await
}

pub(crate) async fn op_delete_project(
    store: ProjectStore,
    project_id: String,
    expected_revision: String,
) -> Result<Value> {
    if expected_revision.is_empty() {
        return Err(HostError::Invalid(
            "expected_revision is required for project.delete".into(),
        ));
    }
    blocking(move || {
        store
            .delete(&project_id, &expected_revision)
            .map_err(project_error)
    })
    .await
}

async fn list_projects(
    State(state): State<AuthoringRouteState>,
    headers: HeaderMap,
    Query(q): Query<ProjectListInput>,
) -> Result<Json<Value>> {
    state.ctx.auth().require(&headers, Scope::Read)?;
    let kinds = factory_kinds(state.ctx.registry());
    op_list_projects(
        state.projects.clone(),
        state.module_library.clone(),
        kinds,
        q,
    )
    .await
    .map(Json)
}

async fn create_project(
    State(state): State<AuthoringRouteState>,
    headers: HeaderMap,
    Json(q): Json<ProjectCreateInput>,
) -> Result<Json<Value>> {
    state.ctx.auth().require(&headers, Scope::Edit)?;
    let kinds = factory_kinds(state.ctx.registry());
    op_create_project(
        state.projects.clone(),
        state.templates.clone(),
        state.module_library.clone(),
        kinds,
        q,
    )
    .await
    .map(Json)
}

async fn inspect_project(
    State(state): State<AuthoringRouteState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>> {
    state.ctx.auth().require(&headers, Scope::Read)?;
    let kinds = factory_kinds(state.ctx.registry());
    op_inspect_project(
        state.projects.clone(),
        state.module_library.clone(),
        kinds,
        id,
    )
    .await
    .map(Json)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchProjectBody {
    #[serde(default)]
    project_id: Option<String>,
    ops: PatchOpList,
    #[serde(default)]
    expected_revision: Option<String>,
    #[serde(default)]
    idempotency_key: Option<String>,
}

async fn patch_project(
    State(state): State<AuthoringRouteState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(q): Json<PatchProjectBody>,
) -> Result<Json<Value>> {
    state.ctx.auth().require(&headers, Scope::Edit)?;
    if let Some(body_id) = q.project_id.as_deref()
        && body_id != id
    {
        return Err(HostError::Invalid(
            "project_id in body does not match path parameter".into(),
        ));
    }
    let kinds = factory_kinds(state.ctx.registry());
    op_patch_project(
        state.projects.clone(),
        state.module_library.clone(),
        kinds,
        ProjectPatchInput {
            project_id: id,
            ops: q.ops,
            expected_revision: q.expected_revision,
            idempotency_key: q.idempotency_key,
        },
    )
    .await
    .map(Json)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportProjectQuery {
    #[serde(default)]
    format: Option<ProjectExportFormat>,
    #[serde(default)]
    offset: Option<u64>,
    #[serde(default)]
    limit: Option<u64>,
}

async fn export_project(
    State(state): State<AuthoringRouteState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<ExportProjectQuery>,
) -> Result<Json<Value>> {
    state.ctx.auth().require(&headers, Scope::Read)?;
    op_export_project(
        state.projects.clone(),
        state.module_library.clone(),
        Arc::clone(&state.archive_cache),
        ProjectExportInput {
            project_id: id,
            format: q.format,
            offset: q.offset,
            limit: q.limit,
        },
    )
    .await
    .map(Json)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteProjectQuery {
    #[serde(default)]
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteProjectBody {
    #[serde(default)]
    project_id: Option<String>,
    expected_revision: String,
}

async fn delete_project(
    State(state): State<AuthoringRouteState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<DeleteProjectQuery>,
    body: Bytes,
) -> Result<Json<Value>> {
    state.ctx.auth().require(&headers, Scope::Edit)?;
    let body_parsed: Option<DeleteProjectBody> = if body.is_empty() {
        None
    } else {
        Some(
            serde_json::from_slice(&body)
                .map_err(|err| HostError::Invalid(format!("invalid project.delete body: {err}")))?,
        )
    };
    if let Some(ref parsed) = body_parsed
        && let Some(body_id) = parsed.project_id.as_deref()
        && body_id != id
    {
        return Err(HostError::Invalid(
            "project_id in body does not match path parameter".into(),
        ));
    }
    if let (Some(q_rev), Some(b)) = (query.expected_revision.as_deref(), body_parsed.as_ref())
        && q_rev != b.expected_revision
    {
        return Err(HostError::Invalid(
            "expected_revision in query and body disagree".into(),
        ));
    }
    let expected_revision = query
        .expected_revision
        .or_else(|| body_parsed.map(|b| b.expected_revision))
        .filter(|rev| !rev.is_empty())
        .ok_or_else(|| {
            HostError::Invalid("expected_revision is required for project.delete".into())
        })?;
    op_delete_project(state.projects.clone(), id, expected_revision)
        .await
        .map(Json)
}

#[cfg(test)]
mod archive_cache_tests {
    use super::*;

    fn hex_digest(tag: u8) -> String {
        format!("{tag:02x}").repeat(32)
    }

    #[test]
    fn cache_evicts_by_entry_count_and_byte_budget() {
        let cache = ArchiveCache::with_limits(2, 10, 10, Duration::from_secs(60));
        let d1 = hex_digest(1);
        let d2 = hex_digest(2);
        let d3 = hex_digest(3);
        cache.insert(d1.clone(), d1.clone(), vec![1; 4]).unwrap();
        cache.insert(d2.clone(), d2.clone(), vec![2; 4]).unwrap();
        assert!(cache.get(&d1).unwrap().is_some());
        cache.insert(d3.clone(), d3.clone(), vec![3; 4]).unwrap();
        assert!(cache.get(&d2).unwrap().is_none());
        assert!(cache.get(&d1).unwrap().is_some());
        assert!(cache.get(&d3).unwrap().is_some());

        let d4 = hex_digest(4);
        cache.insert(d4.clone(), d4.clone(), vec![4; 9]).unwrap();
        assert!(cache.get(&d1).unwrap().is_none());
        assert!(cache.get(&d3).unwrap().is_none());
        assert_eq!(cache.get(&d4).unwrap().unwrap().1.len(), 9);

        let d5 = hex_digest(5);
        assert!(cache.insert(d5.clone(), d5, vec![5; 11]).is_err());
        assert!(cache.get(&d4).unwrap().is_some());
    }

    #[test]
    fn cache_rejects_invalid_digest() {
        let cache = ArchiveCache::new();
        assert!(cache.get("../escape").is_err());
        assert!(cache.get("ABCD").is_err());
    }
}
