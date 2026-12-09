//! Microkernel extension surface: read-only [`KernelContext`], 6-hook [`HostExtension`],
//! route composition, admission leases, and unified lifecycle/quiesce management.

use crate::{HostError, KernelHost, Result, auth::Authorizer, loader};
use nofy_agent_runtime::{
    control::ControlPlane, durable::SqliteStore, program::CompiledProgram,
    registry::ModuleRegistry, supervisor::RunSupervisor, system::SystemDocument,
};
use serde_json::Value;
use std::{
    any::Any,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
};
use tokio::sync::{Notify, OwnedSemaphorePermit};
use tokio_util::sync::CancellationToken;

/// Boxed `Send` future returned by extension lifecycle tasks and drain hooks.
pub type ExtensionFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// Drain callback invoked during shutdown and `runtime_history` quiesce.
pub type DrainHook = Arc<dyn Fn() -> ExtensionFuture<Result<()>> + Send + Sync>;

/// Fast shutdown notification callback invoked synchronously on [`KernelHost::shutdown`].
pub type ShutdownHook = Arc<dyn Fn() + Send + Sync>;

/// Bootstrap-time context passed to [`HostExtension::register_factories`].
pub struct BootstrapContext {
    state_dir: PathBuf,
    store: SqliteStore,
    loader: loader::Loader,
}

impl BootstrapContext {
    pub(crate) fn new(state_dir: PathBuf, store: SqliteStore, loader: loader::Loader) -> Self {
        Self {
            state_dir,
            store,
            loader,
        }
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn store(&self) -> &SqliteStore {
        &self.store
    }

    pub fn loader(&self) -> &loader::Loader {
        &self.loader
    }
}

/// Immutable, `Arc`-backed read-only handle handed to [`HostExtension`] hooks.
///
/// Extensions cannot mutate kernel authorization policy or swap internal stores;
/// they read shared handles and enforce scopes through [`KernelContext::auth`].
#[derive(Clone)]
pub struct KernelContext {
    host: Arc<KernelHost>,
}

impl KernelContext {
    pub(crate) fn new(host: KernelHost) -> Self {
        Self {
            host: Arc::new(host),
        }
    }

    pub fn state_dir(&self) -> &Path {
        &self.host.state_dir
    }

    pub fn control(&self) -> &ControlPlane {
        &self.host.control
    }

    pub fn store(&self) -> &SqliteStore {
        &self.host.store
    }

    pub fn supervisor(&self) -> &Arc<RunSupervisor> {
        &self.host.supervisor
    }

    pub fn registry(&self) -> &Arc<ModuleRegistry> {
        &self.host.registry
    }

    pub fn loader(&self) -> &loader::Loader {
        &self.host.loader
    }

    /// Read-only access to the kernel's [`Authorizer`].
    pub fn auth(&self) -> &Authorizer {
        &self.host.auth
    }

    pub fn wake(&self) -> &Arc<Notify> {
        &self.host.wake
    }

    pub fn stop_token(&self) -> &CancellationToken {
        &self.host.stop
    }

    /// Acquire a bounded management concurrency permit respecting host shutdown and timeout.
    pub async fn acquire_management_permit(&self, context: &str) -> Result<OwnedSemaphorePermit> {
        crate::api::acquire_management_work(&self.host, context).await
    }

    /// Acquire a shared runtime-history execution guard when history is writable.
    pub fn try_execution_guard(&self) -> Result<Option<loader::runtime_history::ExecutionGuard>> {
        self.host.runtime_history.execution_guard()
    }

    /// Run admission checks across all installed extensions for a compiled program.
    pub async fn admit_program(&self, program: &CompiledProgram) -> Result<Vec<AdmissionLease>> {
        self.host.admit(AdmissionTarget::Program(program)).await
    }

    /// Return a cycle-free weak handle for running extension admission checks
    /// from long-lived tool factories owned by an extension.
    pub fn admission_gate(&self) -> AdmissionGate {
        AdmissionGate {
            extensions: Arc::downgrade(&self.host.extensions),
        }
    }

    /// Inspect a managed run using the kernel's canonical view projection.
    pub async fn inspect_run(&self, id: &str, full: bool) -> Result<Value> {
        inspect_run(&self.host.store, id, full).await
    }
}

/// Cycle-free weak handle to installed extension admission hooks.
#[derive(Clone)]
pub struct AdmissionGate {
    extensions: std::sync::Weak<Vec<Arc<dyn HostExtension>>>,
}

impl AdmissionGate {
    pub async fn admit_program(&self, program: &CompiledProgram) -> Result<Vec<AdmissionLease>> {
        let extensions = self
            .extensions
            .upgrade()
            .ok_or_else(|| HostError::Unavailable("host stopped".into()))?;
        let mut leases = Vec::new();
        for ext in extensions.iter() {
            if let Some(lease) = ext.admit(AdmissionTarget::Program(program)).await? {
                leases.push(lease);
            }
        }
        Ok(leases)
    }
}

/// Inspect a managed run using the kernel's canonical view projection.
pub async fn inspect_run(store: &SqliteStore, id: &str, full: bool) -> Result<Value> {
    let view = if full {
        crate::api::RunView::Full
    } else {
        crate::api::RunView::Status
    };
    crate::api::inspect_run(store, id, view).await
}

/// Routes contributed by an extension. Every route automatically inherits the
/// kernel's `authenticate`, `rejections::envelope`, and `resource_backpressure`
/// middleware stack.
#[derive(Default)]
pub struct ExtensionRoutes {
    pub router: axum::Router,
    /// Optional route patterns (matching Axum `MatchedPath`) that should acquire
    /// management backpressure permits before body extraction.
    pub heavy_paths: Vec<&'static str>,
}

/// Target evaluated by [`HostExtension::admit`].
pub enum AdmissionTarget<'a> {
    /// Admission before submitting a compiled program (runs, sessions, background work).
    Program(&'a CompiledProgram),
    /// Admission before executing a queued managed run or managed action in the worker.
    Execution {
        run_id: &'a str,
        action_id: Option<&'a str>,
    },
}

/// Opaque RAII lease returned by [`HostExtension::admit`] and held across the admitted operation.
pub struct AdmissionLease {
    _guard: Box<dyn Any + Send + Sync>,
}

impl AdmissionLease {
    pub fn new<T: Send + Sync + 'static>(guard: T) -> Self {
        Self {
            _guard: Box::new(guard),
        }
    }
}

/// Unified lifecycle resources contributed by an extension.
#[derive(Default)]
pub struct ExtensionLifecycle {
    /// Long-running background tasks owned by the extension (run alongside `run_worker`).
    pub background_tasks: Vec<ExtensionFuture<Result<()>>>,
    /// Drain callback invoked during shutdown and `runtime_history` quiesce.
    pub drain: Option<DrainHook>,
    /// Fast shutdown signal invoked synchronously when `KernelHost::shutdown()` is called.
    pub on_shutdown: Option<ShutdownHook>,
    /// SQLite database files owned by this extension to register with kernel
    /// `runtime_history` backup/migration/quiesce protection.
    pub managed_sqlite_files: Vec<PathBuf>,
}

/// Minimal 6-hook microkernel extension contract.
///
/// Upper-layer services (`MemoryExtension`, `AuthoringExtension`,
/// `SessionTitleExtension`, `WorkAndSdkExtension`) attach cleanly to
/// [`KernelHost`] without reverse dependencies from the microkernel.
#[async_trait::async_trait]
pub trait HostExtension: Send + Sync + 'static {
    /// Stable identifier for this extension (unique within a host).
    fn name(&self) -> &'static str;

    /// Register declarative module factories into the kernel's [`ModuleRegistry`].
    fn register_factories(&self, _ctx: &BootstrapContext, _reg: &mut ModuleRegistry) -> Result<()> {
        Ok(())
    }

    /// Mount extension HTTP routes under the kernel's shared auth/rejection/backpressure layers.
    fn routes(&self, _ctx: KernelContext) -> ExtensionRoutes {
        ExtensionRoutes::default()
    }

    /// Optionally gate program submission or worker execution with an RAII [`AdmissionLease`].
    async fn admit(&self, _target: AdmissionTarget<'_>) -> Result<Option<AdmissionLease>> {
        Ok(None)
    }

    /// Declare background tasks, shutdown/quiesce drain hooks, and managed SQLite paths.
    fn lifecycle(&self, _ctx: KernelContext, _shutdown: CancellationToken) -> ExtensionLifecycle {
        ExtensionLifecycle::default()
    }

    /// Optionally resolve a managed project identifier into a [`SystemDocument`]
    /// without coupling the microkernel to project storage formats.
    async fn resolve_project_document(&self, _project_id: &str) -> Result<Option<SystemDocument>> {
        Ok(None)
    }
}

/// Construct a structured extension error carrying a canonical [`nofy_protocol::ErrorCode`].
pub fn structured_error(
    code: nofy_protocol::ErrorCode,
    message: impl Into<String>,
    details: Value,
) -> HostError {
    HostError::Structured {
        code,
        message: message.into(),
        details,
    }
}
