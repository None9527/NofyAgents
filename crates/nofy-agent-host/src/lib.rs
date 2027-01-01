//! Pure Layer 3 microkernel library. All business execution remains in the
//! shared Supervisor; HTTP connections admit commands, replay durable facts,
//! and compose upper-layer services strictly via [`HostExtension`].

mod api;
pub mod auth;
pub mod credentials;
pub mod extension;
pub mod loader;
mod media_ingress;
pub mod native;
pub mod retained_admin;
mod runtime_backend;
mod worker;
pub use runtime_backend::RuntimeExecutionGuard;
use runtime_backend::{PreparedStorage, RuntimeBackend, RuntimeSelection};

use auth::Authorizer;
use extension::{
    AdmissionLease, AdmissionTarget, BootstrapContext, DrainHook, HostExtension, KernelContext,
    ShutdownHook,
};
use nofy_agent_runtime::{
    control::{ControlPlane, FileCatalogStore},
    credentials::CredentialProvider,
    durable::SqliteStore,
    registry::ModuleRegistry,
    runtime_contract::{RuntimeHandle, RuntimeNotifications},
    supervisor::RunSupervisor,
    system::SystemDocument,
};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error(transparent)]
    Runtime(#[from] nofy_agent_runtime::Error),
    #[error(transparent)]
    Control(#[from] nofy_agent_runtime::control::ControlError),
    #[error("runtime history changed since planning. Obtain and review a fresh transfer plan")]
    RuntimeHistoryPlanStale,
    #[error("invalid request: {0}")]
    Invalid(String),
    #[error("not found")]
    NotFound,
    #[error("authentication required")]
    Unauthorized,
    #[error("scope denied")]
    Forbidden,
    #[error("host is unavailable: {0}")]
    Unavailable(String),
    #[error("{message}")]
    Structured {
        code: nofy_protocol::ErrorCode,
        message: String,
        details: serde_json::Value,
    },
}

pub type Result<T> = std::result::Result<T, HostError>;

/// Host execution includes deeply composed debug-build futures. A resident
/// runtime must not depend on Cargo injecting RUST_MIN_STACK. Embedded hosts
/// should set this explicit stack floor on their Tokio worker threads too.
pub const WORKER_STACK_BYTES: usize = 16 * 1024 * 1024;

/// Builder for assembling a [`KernelHost`] with explicit credentials, sandbox
/// helper, and zero or more [`HostExtension`] plugins.
pub struct KernelHostBuilder {
    state_dir: PathBuf,
    auth: Authorizer,
    registry: Option<ModuleRegistry>,
    credentials: Option<Arc<credentials::FileCredentials>>,
    credential_provider: Option<Arc<dyn CredentialProvider>>,
    loader_helper: Option<PathBuf>,
    extensions: Vec<Arc<dyn HostExtension>>,
    runtime_selection: RuntimeSelection,
    media_resolver: Option<Arc<dyn nofy_agent_runtime::media::MediaStoreResolver>>,
}

impl KernelHostBuilder {
    fn new(state_dir: PathBuf, auth: Authorizer) -> Self {
        Self {
            state_dir,
            auth,
            registry: None,
            credentials: None,
            credential_provider: None,
            loader_helper: None,
            extensions: Vec::new(),
            runtime_selection: RuntimeSelection::default(),
            media_resolver: None,
        }
    }

    /// Supply a pre-populated [`ModuleRegistry`] (for embedded hosts or tests
    /// installing custom model/tool factories).
    pub fn with_registry(mut self, registry: ModuleRegistry) -> Self {
        self.registry = Some(registry);
        self
    }

    /// Install the managed file credential authority used by resource factories
    /// and `/api/v1/credentials/*` routes.
    pub fn with_credentials(mut self, store: Arc<credentials::FileCredentials>) -> Self {
        self.credential_provider = Some(store.clone());
        self.credentials = Some(store);
        self
    }

    /// Install an arbitrary read-only [`CredentialProvider`] for source fetching
    /// and default native registry construction without exposing credential writes.
    pub fn with_credential_provider(mut self, provider: Arc<dyn CredentialProvider>) -> Self {
        self.credential_provider = Some(provider);
        self
    }

    /// Pin the standalone `nofy-proc-daemon` helper binary for sandboxed tools.
    pub fn with_loader_helper(mut self, path: impl Into<PathBuf>) -> Self {
        self.loader_helper = Some(path.into());
        self
    }

    /// Install byte stores for atomically submitted job-owned media. The
    /// native Runtime remains the sole source of read authorization.
    pub fn with_media_store_resolver(
        mut self,
        resolver: Arc<dyn nofy_agent_runtime::media::MediaStoreResolver>,
    ) -> Self {
        self.media_resolver = Some(resolver);
        self
    }

    /// Select a trusted PostgreSQL/MySQL runtime credential. No SQLite fallback.
    #[cfg(feature = "network-runtime-storage")]
    pub fn with_network_runtime(mut self, url: String) -> Self {
        self.runtime_selection = RuntimeSelection::Network(zeroize::Zeroizing::new(url));
        self
    }

    /// Mount a [`HostExtension`] into the microkernel.
    pub fn with_extension<E: HostExtension>(self, ext: E) -> Self {
        self.with_extension_arc(Arc::new(ext))
    }

    /// Mount an `Arc`-wrapped [`HostExtension`] into the microkernel.
    pub fn with_extension_arc(mut self, ext: Arc<dyn HostExtension>) -> Self {
        self.extensions.push(ext);
        self
    }

    /// Open durable stores, register core + extension factories, and assemble [`KernelHost`].
    pub async fn build(self) -> Result<KernelHost> {
        if !self.state_dir.is_absolute() {
            return Err(HostError::Invalid(
                "host state directory must be absolute".into(),
            ));
        }

        let mut seen_names = BTreeSet::new();
        for ext in &self.extensions {
            if !seen_names.insert(ext.name()) {
                return Err(HostError::Invalid(format!(
                    "duplicate host extension: {}",
                    ext.name()
                )));
            }
        }

        let directory = self.state_dir.clone();
        let selection = self.runtime_selection;
        let (catalog, loader, prepared, state_guard) =
            tokio::task::spawn_blocking(move || -> Result<_> {
                let state_guard =
                    nofy_fs::private::ensure_private_dir(&directory).map_err(|e| {
                        HostError::Unavailable(format!(
                            "state directory {}: {e}",
                            directory.display()
                        ))
                    })?;
                let directory = std::fs::canonicalize(&directory)
                    .map_err(|e| HostError::Unavailable(e.to_string()))?;
                match selection {
                    RuntimeSelection::Sqlite => {
                        let loader = loader::Loader::open(&directory)?;
                        let admission =
                            Arc::new(loader::admission::LoaderAdmission::from_loader(&loader));
                        let history = Arc::new(loader::runtime_history::Control::open(
                            &loader.private_root,
                            &directory.join("runtime.sqlite"),
                        )?);
                        let catalog = FileCatalogStore::open_with_admission(
                            directory.join("catalog.json"),
                            admission.clone(),
                        )?;
                        let store = SqliteStore::open_placed(
                            &directory.join("runtime.sqlite"),
                            history.clone(),
                            Some(admission),
                        )?;
                        history.initialize()?;
                        Ok((
                            Some(catalog),
                            loader,
                            PreparedStorage::Ready(RuntimeBackend::Sqlite { store, history }),
                            state_guard,
                        ))
                    }
                    #[cfg(feature = "network-runtime-storage")]
                    RuntimeSelection::Network(url) => {
                        let local =
                            loader::network_runtime::LocalBinding::prepare(&directory, &url)?;
                        let loader = loader::Loader::open_deferred(&directory)?;
                        Ok((
                            None,
                            loader,
                            PreparedStorage::Network { local, url },
                            state_guard,
                        ))
                    }
                }
            })
            .await
            .map_err(|e| HostError::Unavailable(e.to_string()))??;
        #[cfg(not(feature = "network-runtime-storage"))]
        let PreparedStorage::Ready(backend) = prepared;
        #[cfg(feature = "network-runtime-storage")]
        let backend = match prepared {
            PreparedStorage::Ready(backend) => backend,
            #[cfg(feature = "network-runtime-storage")]
            PreparedStorage::Network { local, url } => {
                let admission = Arc::new(loader::admission::LoaderAdmission::from_loader(&loader));
                RuntimeBackend::Network(
                    loader::network_runtime::NetworkOwner::open(
                        local,
                        &url,
                        admission,
                        loader.clone(),
                    )
                    .await?,
                )
            }
        };

        // A pending local unload barrier deliberately rejects catalog
        // admission. In native mode recover the exact matched DB/file
        // maintenance journal before reopening that same catalog.
        let catalog = match catalog {
            Some(catalog) => catalog,
            None => {
                let loader = loader.clone();
                tokio::task::spawn_blocking(move || {
                    FileCatalogStore::open_with_admission(
                        loader.private_root.join("catalog.json"),
                        Arc::new(loader::admission::LoaderAdmission::from_loader(&loader)),
                    )
                })
                .await
                .map_err(|e| HostError::Unavailable(e.to_string()))??
            }
        };
        if let Some(provider) = &self.credential_provider {
            loader.set_source_credentials(provider.clone());
        }
        if let Some(helper) = &self.loader_helper {
            loader.set_helper(helper)?;
        }

        let mut registry = match self.registry {
            Some(reg) => reg,
            None => match &self.credential_provider {
                Some(provider) => native::registry(provider.clone())?,
                None => ModuleRegistry::default(),
            },
        };

        let runtime = backend.handle();
        registry.register_factory(Arc::new(native::ApprovalFactory(runtime.clone())))?;
        registry.register_factory(Arc::new(loader::runtime_history::BackendFactory))?;
        registry.register_factory(Arc::new(
            nofy_agent_runtime::governance::declarative::BudgetResourceFactory::new(
                Arc::new(runtime.clone()),
                "nofy.kernel.budget",
                nofy_agent_runtime::governance::BudgetLimits::default(),
                5,
            )?,
        ))?;
        registry.register_factory(Arc::new(
            nofy_agent_runtime::governance::declarative::ConnectedBudgetFactory,
        ))?;
        registry.register_factory(Arc::new(
            nofy_agent_runtime::governance::declarative::WindowBudgetResourceFactory::new(
                Arc::new(runtime.clone()),
                "nofy.kernel.budget",
                nofy_agent_runtime::governance::BudgetLimits::default(),
                nofy_agent_runtime::governance::ModelRecoveryWindow::default(),
            )?,
        ))?;
        registry.register_factory(Arc::new(
            nofy_agent_runtime::governance::declarative::ConnectedWindowBudgetFactory,
        ))?;
        loader.register(&mut registry)?;

        let bootstrap = BootstrapContext::new(
            loader.private_root.clone(),
            backend.sqlite().ok().cloned(),
            runtime.clone(),
            loader.clone(),
        );
        for ext in &self.extensions {
            ext.register_factories(&bootstrap, &mut registry)?;
        }

        let control = ControlPlane::new(Arc::new(catalog), registry.clone());
        let mut supervisor =
            RunSupervisor::new(runtime.clone()).with_session_registry(registry.clone());
        let media_ingress = match self.media_resolver {
            Some(resolver) => {
                supervisor = supervisor.with_media_store_resolver(resolver);
                None
            }
            None => {
                let directory = loader.private_root.join("media");
                let managed = tokio::task::spawn_blocking(move || {
                    media_ingress::ManagedMediaIngress::open(&directory)
                })
                .await
                .map_err(|e| HostError::Unavailable(e.to_string()))??;
                let managed = Arc::new(managed);
                supervisor = supervisor.with_media_store_resolver(managed.clone());
                Some(managed)
            }
        };
        let supervisor = Arc::new(supervisor);
        let registry = Arc::new(registry);
        let wake = Arc::new(tokio::sync::Notify::new());
        let stop = CancellationToken::new();

        let mut host = KernelHost {
            state_dir: loader.private_root.clone(),
            _state_guard: Arc::new(state_guard),
            control,
            supervisor,
            media_ingress,
            runtime,
            backend,
            registry,
            auth: Arc::new(self.auth),
            wake,
            stop,
            credentials: self.credentials,
            loader,
            extensions: Arc::new(self.extensions),
            extension_drains: Arc::new(Vec::new()),
            extension_shutdowns: Arc::new(Vec::new()),
        };

        // Collect static lifecycle declarations (managed SQLite files, shutdown
        // signals, and drain hooks) right at build time so `runtime_history`
        // quiesce/protection works even before `run_worker` starts. Background
        // task futures are lazy and spawned only inside `run_worker`.
        let ctx = host.context();
        let probe_stop = host.stop.child_token();
        let mut drains = Vec::new();
        let mut shutdowns = Vec::new();
        let mut managed_sqlite_files = Vec::new();
        for ext in host.extensions.iter() {
            let lifecycle = ext.lifecycle(ctx.clone(), probe_stop.clone());
            if let Some(drain) = lifecycle.drain {
                drains.push(drain);
            }
            if let Some(on_shutdown) = lifecycle.on_shutdown {
                shutdowns.push(on_shutdown);
            }
            managed_sqlite_files.extend(lifecycle.managed_sqlite_files);
        }
        host.backend
            .register_managed_sqlite_files(managed_sqlite_files)?;
        host.extension_drains = Arc::new(drains);
        host.extension_shutdowns = Arc::new(shutdowns);

        Ok(host)
    }
}

#[derive(Clone)]
pub struct KernelHost {
    pub(crate) state_dir: PathBuf,
    pub(crate) control: ControlPlane,
    pub(crate) backend: RuntimeBackend,
    pub(crate) supervisor: Arc<RunSupervisor<RuntimeHandle>>,
    media_ingress: Option<Arc<media_ingress::ManagedMediaIngress>>,
    pub(crate) runtime: RuntimeHandle,
    // Bootstrap metadata is immutable; request/worker clones share its schemas.
    pub(crate) registry: Arc<ModuleRegistry>,
    pub(crate) auth: Arc<Authorizer>,
    pub(crate) wake: Arc<tokio::sync::Notify>,
    pub(crate) stop: CancellationToken,
    pub(crate) credentials: Option<Arc<credentials::FileCredentials>>,
    pub(crate) loader: loader::Loader,
    /// Keeps the checked state directory in place for the life of the host.
    pub(crate) _state_guard: Arc<nofy_fs::private::PrivateDirGuard>,
    pub(crate) extensions: Arc<Vec<Arc<dyn HostExtension>>>,
    pub(crate) extension_drains: Arc<Vec<DrainHook>>,
    pub(crate) extension_shutdowns: Arc<Vec<ShutdownHook>>,
}

impl KernelHost {
    /// Start assembling a microkernel [`KernelHost`] via [`KernelHostBuilder`].
    pub fn builder(state_dir: impl Into<PathBuf>, auth: Authorizer) -> KernelHostBuilder {
        KernelHostBuilder::new(state_dir.into(), auth)
    }

    /// Return an immutable read-only [`KernelContext`] handle to this host.
    pub fn context(&self) -> KernelContext {
        KernelContext::new(self.clone())
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn control(&self) -> &ControlPlane {
        &self.control
    }

    pub fn loader(&self) -> &loader::Loader {
        &self.loader
    }

    pub fn runtime_queries(&self) -> &dyn nofy_agent_runtime::runtime_contract::RuntimeQueries {
        &self.runtime
    }

    pub fn runtime(&self) -> &RuntimeHandle {
        &self.runtime
    }

    /// SQLite-specific maintenance and compatibility. Runtime callers use runtime().
    pub fn store(&self) -> Result<&SqliteStore> {
        self.backend.sqlite()
    }
    pub(crate) fn sqlite_history(&self) -> Result<&Arc<loader::runtime_history::Control>> {
        self.backend.history()
    }

    pub fn supervisor(&self) -> &Arc<RunSupervisor<RuntimeHandle>> {
        &self.supervisor
    }

    pub fn registry(&self) -> &Arc<ModuleRegistry> {
        &self.registry
    }

    pub fn has_extension(&self, name: &str) -> bool {
        self.extensions.iter().any(|ext| ext.name() == name)
    }

    /// Evaluate admission hooks across all mounted extensions.
    pub(crate) async fn admit(&self, target: AdmissionTarget<'_>) -> Result<Vec<AdmissionLease>> {
        self.backend.require_admission()?;
        let mut leases = Vec::new();
        for ext in self.extensions.iter() {
            let step = match &target {
                AdmissionTarget::Program(program) => {
                    ext.admit(AdmissionTarget::Program(program)).await?
                }
                AdmissionTarget::Execution { run_id, action_id } => {
                    ext.admit(AdmissionTarget::Execution {
                        run_id,
                        action_id: *action_id,
                    })
                    .await?
                }
            };
            if let Some(lease) = step {
                leases.push(lease);
            }
        }
        Ok(leases)
    }

    /// Resolve a managed project ID into a [`SystemDocument`] by querying mounted extensions.
    pub async fn resolve_project_document(
        &self,
        project_id: &str,
    ) -> Result<Option<SystemDocument>> {
        for ext in self.extensions.iter() {
            if let Some(doc) = ext.resolve_project_document(project_id).await? {
                return Ok(Some(doc));
            }
        }
        Ok(None)
    }

    /// Collect optional discovery metadata from mounted extensions.
    pub(crate) async fn describe_extensions_metadata(
        &self,
        headers: &axum::http::HeaderMap,
    ) -> Result<serde_json::Map<String, serde_json::Value>> {
        let ctx = self.context();
        let mut merged = serde_json::Map::new();
        for ext in self.extensions.iter() {
            if let Some(map) = ext.describe_metadata(&ctx, headers).await? {
                for (k, v) in map {
                    merged.insert(k, v);
                }
            }
        }
        Ok(merged)
    }

    /// Query mounted extensions to resolve an extension-backed schema request.
    pub(crate) async fn resolve_extension_schema(
        &self,
        headers: &axum::http::HeaderMap,
        request: &nofy_protocol::SchemaInput,
    ) -> Result<Option<serde_json::Value>> {
        let ctx = self.context();
        for ext in self.extensions.iter() {
            if let Some(value) = ext.resolve_schema(&ctx, headers, request).await? {
                return Ok(Some(value));
            }
        }
        Ok(None)
    }

    /// Delegate a resource inspect/apply request to the first matching extension.
    pub(crate) async fn handle_extension_resource(
        &self,
        headers: &axum::http::HeaderMap,
        apply: bool,
        request: &serde_json::Value,
    ) -> Result<Option<serde_json::Value>> {
        let ctx = self.context();
        for ext in self.extensions.iter() {
            if let Some(value) = ext.handle_resource(&ctx, headers, apply, request).await? {
                return Ok(Some(value));
            }
        }
        Ok(None)
    }

    /// Drain all mounted extensions concurrently without short-circuiting on the first error.
    pub(crate) async fn drain_extensions(&self) -> Result<()> {
        let futures = self.extension_drains.iter().map(|hook| hook());
        let results = futures::future::join_all(futures).await;
        let mut first_err = None;
        for res in results {
            if let Err(err) = res
                && first_err.is_none()
            {
                first_err = Some(err);
            }
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    pub fn router(&self) -> axum::Router {
        api::router(self.clone())
    }

    pub fn shutdown(&self) {
        self.stop.cancel();
        self.loader.stop_acquisitions();
        for hook in self.extension_shutdowns.iter() {
            hook();
        }
        self.wake.notify_waiters();
    }

    /// The worker owns spawned tasks and extension background tasks, draining all
    /// of them on shutdown. Dropping a client/stream does not cancel them.
    pub async fn run_worker(&self, shutdown: CancellationToken, concurrency: usize) -> Result<()> {
        let ctx = self.context();
        let mut bg_tasks: JoinSet<(&'static str, Result<()>)> = JoinSet::new();
        for ext in self.extensions.iter() {
            let name = ext.name();
            let lifecycle = ext.lifecycle(ctx.clone(), shutdown.clone());
            for task in lifecycle.background_tasks {
                bg_tasks.spawn(async move { (name, task.await) });
            }
        }

        let result = worker::run(self.clone(), shutdown.clone(), concurrency).await;
        self.shutdown();
        shutdown.cancel();

        while let Some(joined) = bg_tasks.join_next().await {
            match joined {
                Ok((name, Err(err))) => {
                    eprintln!("extension {name} background task exited with error: {err}");
                }
                Ok((_, Ok(()))) => {}
                Err(err) => {
                    eprintln!("extension background task panicked or aborted: {err}");
                }
            }
        }

        let trees = self.loader.process_trees.drain();
        let sessions = self.loader.process_sessions.drain();
        // Complete every independent drain even when one owner is unknown;
        // an early `?` must not skip waiting for the other resource classes.
        let (trees, sessions, core_workers, extensions) = tokio::join!(
            trees,
            sessions,
            self.loader.drain_core_workers(),
            self.drain_extensions(),
        );
        let closed = self.backend.close().await;
        if let Err(error) = result {
            // Preserve the worker's original fault. Every independent
            // cleanup still ran, and any secondary error remains diagnostic.
            for cleanup in [trees, sessions, core_workers, extensions, closed] {
                if let Err(cleanup) = cleanup {
                    eprintln!("host cleanup after worker fault: {cleanup}");
                }
            }
            return Err(error);
        }
        trees?;
        sessions?;
        core_workers?;
        extensions?;
        closed
    }
}
