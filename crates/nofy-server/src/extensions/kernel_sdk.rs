//! Unique contract-driven in-process SDK extension (`KernelSdkExtension` / `tool.kernel_sdk`).
//!
//! Mounts **0 HTTP routes** and registers the single declarative tool-pack factory
//! `tool.kernel_sdk`. Tool definitions, descriptions, schemas, and side-effect
//! annotations are projected 1:1 from [`nofy_protocol::lookup_operation`], so
//! in-process LLM tool calls are 100% isomorphic to CLI (`nofy`) and MCP (`nofy mcp`).
//!
//! All execution runs in-process over a cycle-free [`WeakKernelContext`] with
//! strict [`RunContext`] session/run lineage and target authorization fences.

mod candidate;
mod config;
mod dispatch;
mod evolution;
mod run_control;
mod runs;
mod scoped_schema;
#[cfg(test)]
mod tests;

pub use candidate::BuildTargetConfig;
pub use config::{BackgroundTargetConfig, ExplicitBackgroundTarget, KernelSdkConfig};
use evolution::EvolutionService;
pub use evolution::{CampaignBudgetEnvelope, EvolutionCampaign, EvolutionProfile};

use crate::extensions::authoring::ArchiveCache;
use nofy_agent_host::{
    HostError, Result,
    extension::{
        BootstrapContext, ExtensionLifecycle, ExtensionRoutes, HostExtension, KernelContext,
        WeakKernelContext, structured_error,
    },
};
use nofy_agent_project::{ProjectStore, TemplateRegistry, repository::ModuleStore};
use nofy_agent_runtime::{Error as RuntimeError, RunContext, events::RunLineage};
use nofy_protocol::ErrorCode;
use serde_json::{Value, json};
use std::sync::{Arc, RwLock};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct ContextSlots {
    lifecycle: WeakKernelContext,
    router: WeakKernelContext,
}

struct KernelSdkService {
    projects: ProjectStore,
    module_store: ModuleStore,
    templates: Option<TemplateRegistry>,
    archive_cache: Arc<ArchiveCache>,
    contexts: RwLock<ContextSlots>,
    evolution: Option<EvolutionService>,
}

impl KernelSdkService {
    fn new(
        projects: ProjectStore,
        module_store: ModuleStore,
        templates: Option<TemplateRegistry>,
    ) -> Self {
        Self {
            projects,
            module_store,
            templates,
            archive_cache: Arc::new(ArchiveCache::new()),
            contexts: RwLock::new(ContextSlots::default()),
            evolution: None,
        }
    }

    fn evolution(&self) -> Result<&EvolutionService> {
        self.evolution.as_ref().ok_or_else(|| {
            forbidden(
                "evolution_profile_unavailable",
                "no trusted evolution profiles are mounted",
            )
        })
    }

    fn bind_lifecycle(&self, weak: WeakKernelContext) {
        if let Ok(mut guard) = self.contexts.write() {
            guard.lifecycle = weak;
        }
    }

    fn bind_router(&self, weak: WeakKernelContext) {
        if let Ok(mut guard) = self.contexts.write() {
            guard.router = weak;
        }
    }

    fn upgrade_context(&self) -> Result<KernelContext> {
        let guard = self
            .contexts
            .read()
            .map_err(|_| HostError::Unavailable("kernel SDK context unavailable".into()))?;
        guard
            .lifecycle
            .upgrade()
            .or_else(|_| guard.router.upgrade())
    }
}

struct SdkPolicy {
    build_targets: Vec<BuildTargetConfig>,
    allow_operations: Vec<String>,
    background_targets: Vec<BackgroundTargetConfig>,
    attached_targets: Vec<String>,
    compact_release_model_view: bool,
}

/// Unique Layer 4 `HostExtension` mounting 0 HTTP routes and registering `tool.kernel_sdk`.
#[derive(Clone)]
pub struct KernelSdkExtension {
    service: Arc<KernelSdkService>,
}

impl KernelSdkExtension {
    pub fn new(
        projects: ProjectStore,
        module_store: ModuleStore,
        templates: Option<TemplateRegistry>,
    ) -> Self {
        Self {
            service: Arc::new(KernelSdkService::new(projects, module_store, templates)),
        }
    }

    pub fn with_evolution(
        mut self,
        engine: nofy_agent_eval::EvalEngine,
        profiles: Vec<EvolutionProfile>,
    ) -> Result<Self> {
        let service = Arc::get_mut(&mut self.service)
            .ok_or_else(|| HostError::Invalid("SDK service already shared".into()))?;
        service.evolution = Some(EvolutionService::new(engine, profiles)?);
        Ok(self)
    }
}

#[async_trait::async_trait]
impl HostExtension for KernelSdkExtension {
    fn name(&self) -> &'static str {
        "kernel_sdk"
    }

    fn register_factories(
        &self,
        _ctx: &BootstrapContext,
        reg: &mut nofy_agent_runtime::registry::ModuleRegistry,
    ) -> Result<()> {
        reg.register_factory(Arc::new(config::KernelSdkFactory {
            service: Arc::clone(&self.service),
        }))?;
        Ok(())
    }

    fn routes(&self, ctx: KernelContext) -> ExtensionRoutes {
        self.service.bind_router(ctx.downgrade());
        ExtensionRoutes::default()
    }

    fn lifecycle(&self, ctx: KernelContext, _shutdown: CancellationToken) -> ExtensionLifecycle {
        self.service.bind_lifecycle(ctx.downgrade());
        ExtensionLifecycle::default()
    }
}

fn validate_target_token(value: &str, label: &str) -> std::result::Result<(), RuntimeError> {
    if value.trim().is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
        return Err(RuntimeError::Composition(format!(
            "{label} must be 1..=256 non-control characters"
        )));
    }
    Ok(())
}

fn parse_dto<T: serde::de::DeserializeOwned>(value: Value) -> Result<T> {
    serde_json::from_value(value).map_err(|err| HostError::Invalid(err.to_string()))
}

fn forbidden(reason: &str, message: impl Into<String>) -> HostError {
    structured_error(ErrorCode::Forbidden, message, json!({ "reason": reason }))
}

fn ensure_root_run(run_ctx: &RunContext) -> Result<()> {
    if run_ctx
        .capabilities
        .get::<RunLineage>()
        .is_some_and(|lineage| lineage.root_run_id != run_ctx.run_id)
    {
        return Err(forbidden(
            "child_run_scope_denied",
            "nested child runs cannot invoke run management operations",
        ));
    }
    Ok(())
}
