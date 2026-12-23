//! Microkernel extension surface: read-only [`KernelContext`], 6-hook [`HostExtension`],
//! route composition, admission leases, and unified lifecycle/quiesce management.

use crate::{HostError, KernelHost, Result, auth::Authorizer, loader};
use nofy_agent_runtime::{
    control::ControlPlane,
    durable::SqliteStore,
    program::CompiledProgram,
    registry::ModuleRegistry,
    runtime_contract::{RuntimeAuthority, RuntimeHandle},
    supervisor::RunSupervisor,
    system::SystemDocument,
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
    store: Option<SqliteStore>,
    runtime: RuntimeHandle,
    loader: loader::Loader,
}

impl BootstrapContext {
    pub(crate) fn new(
        state_dir: PathBuf,
        store: Option<SqliteStore>,
        runtime: RuntimeHandle,
        loader: loader::Loader,
    ) -> Self {
        Self {
            state_dir,
            store,
            runtime,
            loader,
        }
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn store(&self) -> Result<&SqliteStore> {
        self.store
            .as_ref()
            .ok_or_else(|| HostError::Invalid("selected runtime has no SQLite storage file".into()))
    }
    pub fn runtime(&self) -> &RuntimeHandle {
        &self.runtime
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

    pub fn store(&self) -> Result<&SqliteStore> {
        self.host.store()
    }

    pub fn runtime(&self) -> &RuntimeHandle {
        self.host.runtime()
    }

    pub fn runtime_queries(&self) -> &dyn nofy_agent_runtime::runtime_contract::RuntimeQueries {
        self.host.runtime_queries()
    }

    /// Durable observation port; the concrete authority remains host-owned.
    pub fn history(&self) -> &dyn nofy_agent_runtime::history::ExecutionHistoryReader {
        self.host.runtime()
    }

    pub fn supervisor(&self) -> &Arc<RunSupervisor<RuntimeHandle>> {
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
    pub fn try_execution_guard(&self) -> Result<Option<crate::RuntimeExecutionGuard>> {
        self.host.backend.execution()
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

    /// Return a cycle-free weak handle to this [`KernelContext`] for long-lived
    /// factories owned by an extension.
    pub fn downgrade(&self) -> WeakKernelContext {
        WeakKernelContext {
            host: Arc::downgrade(&self.host),
        }
    }

    /// Inspect a managed run using the kernel's canonical bounded view projection.
    pub async fn inspect_run(
        &self,
        id: &str,
        view: nofy_protocol::RunInspectView,
    ) -> Result<Value> {
        crate::api::inspect_run_with_host(&self.host, id, view).await
    }

    /// Resolve a managed project identifier into a [`SystemDocument`] via mounted extensions.
    pub async fn resolve_project_document(
        &self,
        project_id: &str,
    ) -> Result<Option<SystemDocument>> {
        self.host.resolve_project_document(project_id).await
    }

    /// Compile an already resolved project document without installing resources
    /// or publishing it. A caller must authorize the exact document before use.
    pub async fn prepare_candidate_document(
        &self,
        document: SystemDocument,
    ) -> Result<nofy_agent_runtime::system::SystemBundle> {
        use nofy_agent_runtime::system::SystemFile;
        let deployment =
            loader::deployment::DeploymentFile::from_system(SystemFile::Source(document));
        crate::api::prepare_release_bundle(&self.host, deployment, false).await
    }

    /// Publish an immutable, previously checked candidate. Never activates it.
    pub async fn publish_checked_candidate(
        &self,
        expected_release: &str,
        bundle: nofy_agent_runtime::system::SystemBundle,
    ) -> Result<nofy_agent_runtime::control::Publication> {
        crate::api::verify_expected_release(expected_release, &bundle)?;
        self.host.control.import(bundle).await.map_err(Into::into)
    }

    /// Compact release projections share identical semantics with the public HTTP entry.
    pub fn project_release_view(&self, value: Value, include_bundle: bool) -> Value {
        crate::api::bundle_projection(value, include_bundle)
    }

    /// Collect optional discovery metadata contributed by mounted extensions.
    pub async fn describe_extensions_metadata(
        &self,
        headers: &axum::http::HeaderMap,
    ) -> Result<serde_json::Map<String, Value>> {
        self.host.describe_extensions_metadata(headers).await
    }

    /// Query mounted extensions to resolve a schema request (`preset`, `package`, etc.).
    pub async fn resolve_extension_schema(
        &self,
        headers: &axum::http::HeaderMap,
        request: &nofy_protocol::SchemaInput,
    ) -> Result<Option<Value>> {
        self.host.resolve_extension_schema(headers, request).await
    }

    /// Delegate a resource inspect/apply request to the first matching extension.
    pub async fn handle_extension_resource(
        &self,
        headers: &axum::http::HeaderMap,
        apply: bool,
        request: &Value,
    ) -> Result<Option<Value>> {
        self.host
            .handle_extension_resource(headers, apply, request)
            .await
    }

    /// Resolve any `schema` request (`operation`, `factory`, or extension-backed `preset`/`package`) in-process.
    pub async fn schema_for_request(
        &self,
        headers: &axum::http::HeaderMap,
        request: &nofy_protocol::SchemaInput,
    ) -> Result<Value> {
        crate::api::schema_for_request(&self.host, headers, request).await
    }

    /// Start a standalone or session-scoped background run in-process.
    pub async fn start_run_in_process(
        &self,
        input: nofy_protocol::RunStartInput,
        parent_session_id: Option<String>,
        parent_run_id: Option<String>,
        caller: Option<nofy_agent_runtime::supervisor::WorkCaller>,
    ) -> Result<Value> {
        crate::api::start_run_in_process(
            &self.host,
            input,
            parent_session_id,
            parent_run_id,
            caller,
        )
        .await
    }

    /// List managed runs or work-tree nodes in-process.
    pub async fn list_runs_in_process(&self, input: nofy_protocol::RunListInput) -> Result<Value> {
        crate::api::list_runs_in_process(&self.host, input).await
    }

    /// Wait for run events, work-tree changes, or terminal settlement in-process.
    pub async fn wait_run_in_process(&self, input: nofy_protocol::RunWaitInput) -> Result<Value> {
        crate::api::wait_run_in_process(&self.host, input).await
    }

    /// Deliver durable steer, follow-up, or host-tool input to an active run in-process.
    pub async fn send_run_input_in_process(
        &self,
        input: nofy_protocol::RunInputRequest,
    ) -> Result<Value> {
        crate::api::send_run_input_in_process(&self.host, input).await
    }

    /// Execute one of the 8 canonical run control actions in-process.
    pub async fn control_run_in_process(
        &self,
        input: nofy_protocol::RunControlInput,
        caller: Option<nofy_agent_runtime::supervisor::WorkCaller>,
    ) -> Result<Value> {
        crate::api::control_run_in_process(&self.host, input, caller).await
    }
}

/// Cycle-free weak handle to [`KernelContext`] held by extension-owned factories.
#[derive(Clone, Default)]
pub struct WeakKernelContext {
    host: std::sync::Weak<KernelHost>,
}

impl WeakKernelContext {
    pub fn upgrade(&self) -> Result<KernelContext> {
        let host = self
            .host
            .upgrade()
            .ok_or_else(|| HostError::Unavailable("host stopped".into()))?;
        Ok(KernelContext { host })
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

/// Inspect a managed run using the kernel's canonical bounded view projection.
pub async fn inspect_run<A: RuntimeAuthority>(
    store: &A,
    id: &str,
    view: nofy_protocol::RunInspectView,
) -> Result<Value> {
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

/// Microkernel extension contract.
///
/// Upper-layer services (`MemoryExtension`, `AuthoringExtension`,
/// `SessionTitleExtension`, `EvalGateExtension`, `KernelSdkExtension`) attach
/// cleanly to [`KernelHost`] without reverse dependencies from the microkernel.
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

    /// Optionally contribute discovery metadata fields to `GET /api/v1/protocol`.
    async fn describe_metadata(
        &self,
        _ctx: &KernelContext,
        _headers: &axum::http::HeaderMap,
    ) -> Result<Option<serde_json::Map<String, Value>>> {
        Ok(None)
    }

    /// Optionally resolve a schema lookup (`preset`, `package`, etc.) for `POST /api/v1/schema`.
    async fn resolve_schema(
        &self,
        _ctx: &KernelContext,
        _headers: &axum::http::HeaderMap,
        _request: &nofy_protocol::SchemaInput,
    ) -> Result<Option<Value>> {
        Ok(None)
    }

    /// Optionally handle a resource inspect (`apply == false`) or apply (`apply == true`)
    /// request routed through `/api/v1/resources/{inspect,apply}`.
    async fn handle_resource(
        &self,
        _ctx: &KernelContext,
        _headers: &axum::http::HeaderMap,
        _apply: bool,
        _request: &Value,
    ) -> Result<Option<Value>> {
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
