//! `AuthoringExtension`: holds `ProjectStore`, `ModuleStore`, `TemplateRegistry`,
//! and `ArchiveCache`, mounts the exact 13 `nofy.kernel/v2` project & package
//! routes, and implements `describe_metadata`, `resolve_schema`, and
//! `resolve_project_document`.

use crate::assembly::project_error;
use axum::{Router, http::HeaderMap};
use nofy_agent_host::{
    HostError, Result,
    auth::Scope,
    extension::{ExtensionLifecycle, ExtensionRoutes, HostExtension, KernelContext},
};
use nofy_agent_project::{
    FactoryKinds, ProjectStore, TemplateRegistry,
    repository::{ModuleStore, RepositoryOrigin, load_repository_directory},
};
use nofy_agent_runtime::{registry::ModuleRegistry, system::SystemDocument};
use nofy_protocol::SchemaInput;
use serde_json::{Map, Value, json};
use std::{
    path::Path,
    sync::{Arc, OnceLock},
};

mod projects;
mod repositories;

pub(crate) use projects::{
    ArchiveCache, op_create_project, op_delete_project, op_export_project, op_inspect_project,
    op_list_projects, op_patch_project,
};
pub(crate) use repositories::{
    op_package_init, op_package_inspect, op_package_list, op_package_repos,
};

#[derive(Clone)]
pub struct AuthoringExtension {
    projects: ProjectStore,
    module_library: ModuleStore,
    templates: Option<TemplateRegistry>,
    archive_cache: Arc<ArchiveCache>,
    registry: Arc<OnceLock<Arc<ModuleRegistry>>>,
}

#[derive(Clone)]
struct AuthoringRouteState {
    ctx: KernelContext,
    projects: ProjectStore,
    module_library: ModuleStore,
    templates: Option<TemplateRegistry>,
    archive_cache: Arc<ArchiveCache>,
}

impl AuthoringExtension {
    pub fn open(state_dir: &Path) -> Result<Self> {
        let project_directory = state_dir.join("projects");
        let module_directory = state_dir.join("module-repositories");
        let projects = ProjectStore::open(&project_directory).map_err(project_error)?;
        let module_library = ModuleStore::open(&module_directory).map_err(project_error)?;
        Ok(Self {
            projects,
            module_library,
            templates: None,
            archive_cache: Arc::new(ArchiveCache::new()),
            registry: Arc::new(OnceLock::new()),
        })
    }

    pub fn project_store(&self) -> &ProjectStore {
        &self.projects
    }

    pub fn module_store(&self) -> &ModuleStore {
        &self.module_library
    }

    pub fn templates(&self) -> Option<&TemplateRegistry> {
        self.templates.as_ref()
    }

    /// Attach an external versioned template registry (`index.json`).
    pub fn with_templates(mut self, directory: &Path) -> Result<Self> {
        let registry = TemplateRegistry::open(directory).map_err(project_error)?;
        registry.list().map_err(project_error)?;
        self.templates = Some(registry);
        Ok(self)
    }

    /// Explicitly register a source module directory repository.
    pub fn with_module_directory(self, repository: &str, directory: &Path) -> Result<Self> {
        let directory = directory
            .canonicalize()
            .map_err(|e| HostError::Unavailable(e.to_string()))?;
        let origin = RepositoryOrigin::Directory {
            host_path: directory.clone(),
        };
        let previous = match self.module_library.get(repository) {
            Ok(v) => Some(v),
            Err(e) if e.code == "not_found" => None,
            Err(e) => return Err(project_error(e)),
        };
        if previous.as_ref().is_some_and(|v| v.origin != origin) {
            return Err(HostError::Invalid(
                "module directory repository already has another origin".into(),
            ));
        }
        let view = self
            .module_library
            .put(
                repository,
                previous.as_ref().map(|v| v.revision.as_str()),
                origin,
            )
            .map_err(project_error)?;
        let (sources, revision) = load_repository_directory(&directory).map_err(project_error)?;
        self.module_library
            .synchronize(repository, &view.revision, sources, revision)
            .map_err(project_error)?;
        Ok(self)
    }
}

pub(crate) fn factory_kinds(registry: &ModuleRegistry) -> FactoryKinds {
    registry
        .descriptors()
        .into_iter()
        .map(|d| {
            (
                d.factory,
                serde_json::to_value(d.kind)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default(),
            )
        })
        .collect()
}

#[async_trait::async_trait]
impl HostExtension for AuthoringExtension {
    fn name(&self) -> &'static str {
        "authoring"
    }

    fn routes(&self, ctx: KernelContext) -> ExtensionRoutes {
        let _ = self.registry.set(ctx.registry().clone());
        let state = AuthoringRouteState {
            ctx,
            projects: self.projects.clone(),
            module_library: self.module_library.clone(),
            templates: self.templates.clone(),
            archive_cache: Arc::clone(&self.archive_cache),
        };
        let router = Router::new()
            .merge(projects::router())
            .merge(repositories::router())
            .with_state(state);
        ExtensionRoutes {
            router,
            heavy_paths: Vec::new(),
        }
    }

    fn lifecycle(
        &self,
        ctx: KernelContext,
        _shutdown: tokio_util::sync::CancellationToken,
    ) -> ExtensionLifecycle {
        let _ = self.registry.set(ctx.registry().clone());
        ExtensionLifecycle::default()
    }

    async fn resolve_project_document(&self, project_id: &str) -> Result<Option<SystemDocument>> {
        let store = self.projects.clone();
        let library = self.module_library.clone();
        let kinds = self
            .registry
            .get()
            .map(|r| factory_kinds(r))
            .unwrap_or_default();
        let id = project_id.to_owned();
        tokio::task::spawn_blocking(move || -> Result<Option<SystemDocument>> {
            let project = match store.get(&id) {
                Ok(p) => p,
                Err(e) if e.code == "not_found" => return Ok(None),
                Err(e) => return Err(project_error(e)),
            };
            let hydrated = library.hydrate(&project.source).map_err(project_error)?;
            let doc_value =
                nofy_agent_project::build_document(&hydrated, &kinds).map_err(project_error)?;
            let document: SystemDocument = serde_json::from_value(doc_value).map_err(|err| {
                HostError::Invalid(format!(
                    "rendered project is not a valid system document: {err}"
                ))
            })?;
            Ok(Some(document))
        })
        .await
        .map_err(|e| HostError::Unavailable(e.to_string()))?
    }

    async fn describe_metadata(
        &self,
        ctx: &KernelContext,
        headers: &HeaderMap,
    ) -> Result<Option<Map<String, Value>>> {
        if !headers.is_empty() {
            ctx.auth().require(headers, Scope::Read)?;
        }
        let templates = self.templates.clone();
        let library = self.module_library.clone();
        let metadata = tokio::task::spawn_blocking(move || -> Result<Map<String, Value>> {
            let presets = match templates {
                Some(reg) => reg
                    .list()
                    .map_err(project_error)?
                    .get("presets")
                    .cloned()
                    .unwrap_or_else(|| json!([])),
                None => json!([]),
            };
            let repositories = library.list().map_err(project_error)?;
            let mut map = Map::new();
            map.insert("presets".into(), presets);
            map.insert("repositories".into(), json!(repositories));
            Ok(map)
        })
        .await
        .map_err(|e| HostError::Unavailable(e.to_string()))??;
        Ok(Some(metadata))
    }

    async fn resolve_schema(
        &self,
        ctx: &KernelContext,
        headers: &HeaderMap,
        request: &SchemaInput,
    ) -> Result<Option<Value>> {
        if !headers.is_empty() {
            ctx.auth().require(headers, Scope::Read)?;
        }

        if let Some(preset_id) = request.preset.as_deref() {
            let templates = self.templates.clone().ok_or(HostError::NotFound)?;
            let library = self.module_library.clone();
            let kinds = factory_kinds(ctx.registry());
            let preset_id = preset_id.to_owned();
            let version = request.config.as_ref().and_then(|cfg| {
                cfg.0
                    .get("version")
                    .or_else(|| cfg.0.get("preset_version"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
            let agent = request.config.as_ref().and_then(|cfg| {
                cfg.0
                    .get("agent")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
            let resolved = tokio::task::spawn_blocking(move || -> Result<Value> {
                let source = templates
                    .get(&preset_id, version.as_deref(), agent.as_deref())
                    .map_err(project_error)?;
                let source =
                    if nofy_agent_project::repository::verify_package_sources(&source).is_ok() {
                        source
                    } else {
                        match library.hydrate(&source) {
                            Ok(hydrated) => hydrated,
                            Err(_) => source,
                        }
                    };
                let index = templates.list().map_err(project_error)?;
                let entry = index
                    .get("presets")
                    .and_then(Value::as_array)
                    .and_then(|items| {
                        items.iter().find(|item| {
                            item.get("id").and_then(Value::as_str) == Some(preset_id.as_str())
                                && version.as_deref().is_none_or(|v| {
                                    item.get("version").and_then(Value::as_str) == Some(v)
                                })
                        })
                    });
                let matched_version = entry
                    .and_then(|item| item.get("version"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let matched_description = entry
                    .and_then(|item| item.get("description"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let schema_path = source
                    .json("project.json")
                    .ok()
                    .and_then(|p| {
                        p.get("settings_schema")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| "settings.schema.json".into());
                let settings_schema = if source.files.contains_key(&schema_path) {
                    Some(source.json(&schema_path).map_err(project_error)?)
                } else {
                    None
                };
                let inspection =
                    nofy_agent_project::inspect(&source, &kinds).map_err(project_error)?;
                Ok(json!({
                    "kind": "preset",
                    "preset": preset_id,
                    "version": matched_version,
                    "description": matched_description,
                    "settings_schema": settings_schema,
                    "inspection": inspection,
                }))
            })
            .await
            .map_err(|e| HostError::Unavailable(e.to_string()))??;
            return Ok(Some(resolved));
        }

        if let Some(coord) = request.package.as_ref() {
            let library = self.module_library.clone();
            let repository = coord.repository.clone();
            let name = coord.name.clone();
            let version = coord.version.clone();
            let resolved = tokio::task::spawn_blocking(move || -> Result<Value> {
                let pkg = library
                    .package(&repository, &name, &version)
                    .map_err(project_error)?;
                Ok(json!({
                    "kind": "package",
                    "repository": pkg.repository,
                    "name": pkg.name,
                    "version": pkg.version,
                    "digest": pkg.digest,
                    "yanked": pkg.yanked,
                    "description": pkg.manifest.description,
                    "parameters_schema": pkg.manifest.parameters_schema,
                    "inputs": pkg.manifest.inputs,
                    "exports": pkg.manifest.exports,
                }))
            })
            .await
            .map_err(|e| HostError::Unavailable(e.to_string()))??;
            return Ok(Some(resolved));
        }

        Ok(None)
    }
}
