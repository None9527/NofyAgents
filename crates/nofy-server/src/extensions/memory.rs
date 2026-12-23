//! `MemoryExtension`: mounts `nofy-memory::managed` factories, program/execution
//! admission leases, shutdown/quiesce drain + SQLite registration, and
//! zero-route resource handling (`memory`, `memory_status`, `memory_transfer`)
//! via `HostExtension::handle_resource` onto the pure microkernel.

use crate::assembly::memory_error;
use axum::http::HeaderMap;
use nofy_agent_host::{
    HostError, Result,
    auth::Scope,
    extension::{
        AdmissionLease, AdmissionTarget, BootstrapContext, ExtensionLifecycle, ExtensionRoutes,
        HostExtension, KernelContext,
    },
};
use nofy_agent_runtime::{
    registry::{ModuleDefinition, ModuleRef, ModuleRegistry},
    runtime_contract::RuntimeHandle,
    system::ProgramDefinition,
};
use nofy_memory::managed::{
    ManagedMemory,
    control::{MemoryCommand, MemoryReceipt},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::{
    path::Path,
    sync::{Arc, OnceLock},
};
use tokio_util::sync::CancellationToken;

mod transfers;

/// Pure `HostExtension` owning the managed memory subsystem (0 HTTP routes).
#[derive(Clone)]
pub struct MemoryExtension {
    managed: ManagedMemory,
    store: Arc<OnceLock<RuntimeHandle>>,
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
        let _ = self.store.set(ctx.runtime().clone());
        self.managed.register_factories(reg)?;
        Ok(())
    }

    fn routes(&self, ctx: KernelContext) -> ExtensionRoutes {
        let _ = self.store.set(ctx.runtime().clone());
        ExtensionRoutes::default()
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
        let _ = self.store.set(ctx.runtime().clone());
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

    async fn handle_resource(
        &self,
        ctx: &KernelContext,
        headers: &HeaderMap,
        apply: bool,
        request: &Value,
    ) -> Result<Option<Value>> {
        let Some(kind) = request.get("kind").and_then(Value::as_str) else {
            return Ok(None);
        };
        match kind {
            "memory_status" => {
                if apply {
                    ctx.auth().require(headers, Scope::Resources)?;
                    return Err(HostError::Invalid(
                        "memory_status is read-only; use resource.inspect".into(),
                    ));
                }
                ctx.auth().require(headers, Scope::Read)?;
                let encoded = serde_json::to_value(self.managed.factory.status())
                    .map_err(|_| HostError::Unavailable("memory status cannot encode".into()))?;
                Ok(Some(encoded))
            }
            "memory" => {
                if apply {
                    ctx.auth().require(headers, Scope::Resources)?;
                    let (selector, command) = parse_memory_apply(request)?;
                    let receipt = apply_memory(ctx, &self.managed, selector, command).await?;
                    let encoded = serde_json::to_value(receipt).map_err(|_| {
                        HostError::Unavailable("memory receipt cannot encode".into())
                    })?;
                    Ok(Some(encoded))
                } else {
                    ctx.auth().require(headers, Scope::Read)?;
                    ctx.auth().require(headers, Scope::Resources)?;
                    let raw_selector = request
                        .get("selector")
                        .or_else(|| request.get("params"))
                        .cloned()
                        .ok_or_else(|| {
                            HostError::Invalid("memory inspect requires selector".into())
                        })?;
                    let selector: ResourceSelector =
                        serde_json::from_value(raw_selector).map_err(|err| {
                            HostError::Invalid(format!("invalid memory selector: {err}"))
                        })?;
                    let result = inspect_memory(ctx, &self.managed, selector).await?;
                    Ok(Some(result))
                }
            }
            "memory_transfer" => {
                let result =
                    transfers::handle_transfer(ctx, &self.managed, headers, apply, request).await?;
                Ok(Some(result))
            }
            _ => Ok(None),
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

fn parse_u64_revision(value: &Value) -> Result<u64> {
    if let Some(n) = value.as_u64() {
        return Ok(n);
    }
    if let Some(s) = value.as_str() {
        return s
            .parse::<u64>()
            .map_err(|_| HostError::Invalid("invalid expected_revision".into()));
    }
    Err(HostError::Invalid("invalid expected_revision".into()))
}

fn parse_memory_apply(request: &Value) -> Result<(ResourceSelector, MemoryCommand)> {
    let payload = request
        .get("payload")
        .and_then(Value::as_object)
        .ok_or_else(|| HostError::Invalid("memory apply requires payload object".into()))?;

    let raw_selector = request
        .get("selector")
        .or_else(|| payload.get("resource"))
        .cloned()
        .ok_or_else(|| HostError::Invalid("memory apply requires selector".into()))?;
    let selector: ResourceSelector = serde_json::from_value(raw_selector)
        .map_err(|err| HostError::Invalid(format!("invalid memory selector: {err}")))?;

    let mut command_obj: Map<String, Value> = match payload.get("command") {
        Some(inner) => inner
            .as_object()
            .cloned()
            .ok_or_else(|| HostError::Invalid("memory command must be an object".into()))?,
        None => payload.clone(),
    };

    if !command_obj.contains_key("command_id")
        && let Some(id) = request
            .get("idempotency_key")
            .or_else(|| request.get("id"))
            .and_then(Value::as_str)
    {
        command_obj.insert("command_id".into(), Value::String(id.to_owned()));
    }
    if !command_obj.contains_key("expected_revision")
        && let Some(rev) = request.get("expected_revision")
    {
        command_obj.insert("expected_revision".into(), json!(parse_u64_revision(rev)?));
    } else if let Some(rev) = command_obj.get("expected_revision").cloned()
        && rev.is_string()
    {
        command_obj.insert("expected_revision".into(), json!(parse_u64_revision(&rev)?));
    }

    let command: MemoryCommand = serde_json::from_value(Value::Object(command_obj))
        .map_err(|err| HostError::Invalid(format!("invalid memory command: {err}")))?;
    Ok((selector, command))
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

async fn inspect_memory(
    ctx: &KernelContext,
    managed: &ManagedMemory,
    selector: ResourceSelector,
) -> Result<Value> {
    let backend = backend(ctx, selector).await?;
    let provider = managed.provider.clone();
    let control = managed.control.clone();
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
            let obj = result
                .as_object_mut()
                .ok_or_else(|| HostError::Unavailable("memory state is not an object".into()))?;
            obj.insert(
                "effective_open".into(),
                json!(local.open && ns_state.active),
            );
            obj.insert("namespace".into(), encoded);
        }
        Ok::<_, HostError>(result)
    })
    .await
    .map_err(|_| HostError::Unavailable("memory inspection worker failed".into()))?
}

async fn apply_memory(
    ctx: &KernelContext,
    managed: &ManagedMemory,
    selector: ResourceSelector,
    command: MemoryCommand,
) -> Result<MemoryReceipt> {
    let backend = backend(ctx, selector).await?;
    let permit = ctx.acquire_management_permit("memory management").await?;
    let provider = managed.provider.clone();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        provider.change(&backend, command).map_err(memory_error)
    })
    .await
    .map_err(|_| HostError::Unavailable("memory management worker failed".into()))?
}
