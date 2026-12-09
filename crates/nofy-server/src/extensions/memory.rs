//! `MemoryExtension`: mounts `nofy-memory::managed` factories, `/api/v1/memory/*`
//! routes, program/execution admission leases, and shutdown/quiesce drain + SQLite
//! registration onto the pure microkernel.

use crate::assembly::memory_error;
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::HeaderMap,
    routing::{get, post},
};
use nofy_agent_host::{
    HostError, Result,
    auth::Scope,
    extension::{
        AdmissionLease, AdmissionTarget, BootstrapContext, ExtensionLifecycle, ExtensionRoutes,
        HostExtension, KernelContext,
    },
};
use nofy_agent_runtime::{
    durable::SqliteStore,
    registry::{ModuleDefinition, ModuleRef, ModuleRegistry},
    system::ProgramDefinition,
};
use nofy_memory::managed::{
    ManagedMemory,
    control::{MemoryCommand, MemoryReceipt},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, OnceLock},
};
use tokio_util::sync::CancellationToken;

mod transfers;

/// Pure `HostExtension` owning the managed memory subsystem.
#[derive(Clone)]
pub struct MemoryExtension {
    managed: ManagedMemory,
    store: Arc<OnceLock<SqliteStore>>,
}

#[derive(Clone)]
pub(super) struct MemoryRouteState {
    pub(super) ctx: KernelContext,
    pub(super) managed: ManagedMemory,
}

impl MemoryExtension {
    pub fn open(state_dir: &Path) -> Result<Self> {
        let managed = ManagedMemory::open(state_dir).map_err(memory_error)?;
        Ok(Self {
            managed,
            store: Arc::new(OnceLock::new()),
        })
    }

    pub fn managed(&self) -> &ManagedMemory {
        &self.managed
    }
}

#[async_trait::async_trait]
impl HostExtension for MemoryExtension {
    fn name(&self) -> &'static str {
        "memory"
    }

    fn register_factories(&self, ctx: &BootstrapContext, reg: &mut ModuleRegistry) -> Result<()> {
        let _ = self.store.set(ctx.store().clone());
        self.managed.register_factories(reg)?;
        Ok(())
    }

    fn routes(&self, ctx: KernelContext) -> ExtensionRoutes {
        let _ = self.store.set(ctx.store().clone());
        let state = MemoryRouteState {
            ctx,
            managed: self.managed.clone(),
        };
        let router = Router::new()
            .merge(transfers::router())
            .route("/api/v1/memory/status", get(status))
            .route("/api/v1/memory/resources/inspect", post(inspect))
            .route("/api/v1/memory/resources/apply", post(apply))
            .layer(DefaultBodyLimit::max(16384))
            .with_state(state);
        ExtensionRoutes {
            router,
            heavy_paths: Vec::new(),
        }
    }

    async fn admit(&self, target: AdmissionTarget<'_>) -> Result<Option<AdmissionLease>> {
        match target {
            AdmissionTarget::Program(program) => {
                let lease = self
                    .managed
                    .provider
                    .admit_program(program)
                    .await
                    .map_err(memory_error)?;
                Ok(Some(AdmissionLease::new(lease)))
            }
            AdmissionTarget::Execution { run_id, action_id } => {
                let Some(store) = self.store.get() else {
                    return Err(HostError::Unavailable(
                        "memory extension store not initialized".into(),
                    ));
                };
                let lease = self
                    .managed
                    .provider
                    .admit_execution(store, run_id, action_id)
                    .await
                    .map_err(memory_error)?;
                Ok(Some(AdmissionLease::new(lease)))
            }
        }
    }

    fn lifecycle(&self, ctx: KernelContext, _shutdown: CancellationToken) -> ExtensionLifecycle {
        let _ = self.store.set(ctx.store().clone());
        let managed_for_drain = self.managed.clone();
        let managed_for_shutdown = self.managed.clone();
        ExtensionLifecycle {
            background_tasks: Vec::new(),
            drain: Some(Arc::new(move || {
                let managed = managed_for_drain.clone();
                Box::pin(async move {
                    managed.drain().await?;
                    Ok(())
                })
            })),
            on_shutdown: Some(Arc::new(move || {
                managed_for_shutdown.shutdown();
            })),
            managed_sqlite_files: vec![self.managed.migration_database()],
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ResourceSelector {
    system: String,
    release: String,
    module: ModuleRef,
    #[serde(default)]
    program: Option<String>,
    #[serde(default)]
    parents: Vec<ModuleRef>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResourceCommand {
    resource: ResourceSelector,
    command: MemoryCommand,
}

pub(super) async fn backend(ctx: &KernelContext, selector: ResourceSelector) -> Result<Value> {
    if selector.parents.len() > 16 {
        return Err(HostError::Invalid(
            "memory selector exceeds nesting limit".into(),
        ));
    }
    let bundle = ctx.control().export(&selector.release).await?;
    if bundle.document.name != selector.system {
        return Err(HostError::NotFound);
    }
    let mut modules = match selector.program {
        None => bundle.document.modules,
        Some(program) => match bundle.document.programs.get(&program) {
            Some(ProgramDefinition::Workflow { document, .. }) => document.modules.clone(),
            _ => return Err(HostError::NotFound),
        },
    };
    for parent in selector.parents {
        let definition = modules
            .iter()
            .find(|module| module.reference == parent)
            .ok_or(HostError::NotFound)?;
        if definition.factory != "resource.workflow" {
            return Err(HostError::Invalid(
                "memory selector parent must be a workflow resource".into(),
            ));
        }
        modules = serde_json::from_value::<Vec<ModuleDefinition>>(
            definition
                .config
                .get("document")
                .and_then(|document| document.get("modules"))
                .cloned()
                .ok_or(HostError::NotFound)?,
        )
        .map_err(|_| HostError::Invalid("invalid declared workflow module scope".into()))?;
    }
    let definition = modules
        .into_iter()
        .find(|module| module.reference == selector.module)
        .ok_or(HostError::NotFound)?;
    if definition.factory != "resource.memory" {
        return Err(HostError::Invalid(
            "selected module is not a memory resource".into(),
        ));
    }
    definition
        .config
        .get("backend")
        .cloned()
        .ok_or(HostError::NotFound)
}

async fn inspect(
    State(state): State<MemoryRouteState>,
    headers: HeaderMap,
    Json(selector): Json<ResourceSelector>,
) -> Result<Json<Value>> {
    state.ctx.auth().require(&headers, Scope::Read)?;
    state.ctx.auth().require(&headers, Scope::Resources)?;
    let backend = backend(&state.ctx, selector).await?;
    let provider = state.managed.provider.clone();
    let control = state.managed.control.clone();
    Ok(Json(
        tokio::task::spawn_blocking(move || {
            let key = provider.resource_key(&backend)?;
            let local = control.state(&key).map_err(memory_error)?;
            let mut result = serde_json::to_value(&local)
                .map_err(|_| HostError::Unavailable("memory state cannot encode".into()))?;
            let namespace = backend
                .get("namespace")
                .and_then(Value::as_str)
                .ok_or(HostError::NotFound)?;
            if let Some(ns_state) = provider.namespace_view(namespace).map_err(memory_error)? {
                let encoded = serde_json::to_value(&ns_state)
                    .map_err(|_| HostError::Unavailable("memory namespace cannot encode".into()))?;
                let obj = result.as_object_mut().ok_or_else(|| {
                    HostError::Unavailable("memory state is not an object".into())
                })?;
                obj.insert(
                    "effective_open".into(),
                    json!(local.open && ns_state.active),
                );
                obj.insert("namespace".into(), encoded);
            }
            Ok::<_, HostError>(result)
        })
        .await
        .map_err(|_| HostError::Unavailable("memory inspection worker failed".into()))??,
    ))
}

async fn apply(
    State(state): State<MemoryRouteState>,
    headers: HeaderMap,
    Json(request): Json<ResourceCommand>,
) -> Result<Json<MemoryReceipt>> {
    state.ctx.auth().require(&headers, Scope::Resources)?;
    let backend = backend(&state.ctx, request.resource).await?;
    let permit = state
        .ctx
        .acquire_management_permit("memory management")
        .await?;
    let provider = state.managed.provider.clone();
    Ok(Json(
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            provider
                .change(&backend, request.command)
                .map_err(memory_error)
        })
        .await
        .map_err(|_| HostError::Unavailable("memory management worker failed".into()))??,
    ))
}

async fn status(
    State(state): State<MemoryRouteState>,
    headers: HeaderMap,
) -> Result<Json<nofy_memory::runtime::declarative::MemoryStatus>> {
    state.ctx.auth().require(&headers, Scope::Read)?;
    Ok(Json(state.managed.factory.status()))
}
