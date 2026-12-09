//! `AuthoringExtension`: holds `ProjectStore`, `ModuleStore`, `TemplateRegistry`,
//! and `ArchiveCache`, mounts `/api/v1/projects/*`, `/api/v1/presets/*`,
//! `/api/v1/source-archives/*`, `/api/v1/module-repositories/*`, and
//! `/api/v1/module-packages/*`, and implements `resolve_project_document`.

use crate::assembly::project_error;
use axum::Router;
use nofy_agent_host::{
    HostError, Result,
    extension::{ExtensionRoutes, HostExtension, KernelContext},
    loader::deployment::DeploymentFile,
};
use nofy_agent_project::{
    FactoryKinds, ProjectStore, TemplateRegistry,
    repository::{ModuleStore, RepositoryOrigin, load_repository_directory},
};
use nofy_agent_runtime::{registry::ModuleRegistry, system::SystemDocument};
use serde_json::Value;
use std::{
    path::Path,
    sync::{Arc, OnceLock},
};

mod projects;
mod repositories;

#[derive(Clone)]
pub struct AuthoringExtension {
    projects: ProjectStore,
    module_library: ModuleStore,
    templates: Option<TemplateRegistry>,
    archive_cache: Arc<projects::ArchiveCache>,
    registry: Arc<OnceLock<Arc<ModuleRegistry>>>,
}

#[derive(Clone)]
struct AuthoringRouteState {
    ctx: KernelContext,
    projects: ProjectStore,
    module_library: ModuleStore,
    templates: Option<TemplateRegistry>,
    archive_cache: Arc<projects::ArchiveCache>,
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
            archive_cache: Arc::new(projects::ArchiveCache::new()),
            registry: Arc::new(OnceLock::new()),
        })
    }

    pub fn module_store(&self) -> &ModuleStore {
        &self.module_library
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

pub(super) fn factory_kinds(registry: &ModuleRegistry) -> FactoryKinds {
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
            archive_cache: self.archive_cache.clone(),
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
    ) -> nofy_agent_host::extension::ExtensionLifecycle {
        let _ = self.registry.set(ctx.registry().clone());
        nofy_agent_host::extension::ExtensionLifecycle::default()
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
            let built = nofy_agent_project::build(&hydrated, &kinds).map_err(project_error)?;
            let raw = built
                .get("deployment_json")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    HostError::Unavailable("project build did not emit deployment_json".into())
                })?;
            let deployment = DeploymentFile::from_json(raw.as_bytes())?;
            Ok(Some(deployment.into_document()))
        })
        .await
        .map_err(|e| HostError::Unavailable(e.to_string()))?
    }
}
