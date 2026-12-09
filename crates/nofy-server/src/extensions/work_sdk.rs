//! Transitional Layer 4 extension hosting `tool.sdk_work`, `/api/v1/work/*`,
//! and `tool.sdk_authoring` so the Layer 3 microkernel stays 100% clean while
//! existing CLI and MCP workflows remain green until `nofy.kernel/v2`.

mod sdk_authoring;
mod work;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::HeaderMap,
    routing::post,
};
use nofy_agent_host::{
    HostError, Result,
    auth::Scope,
    extension::{
        BootstrapContext, ExtensionLifecycle, ExtensionRoutes, HostExtension, KernelContext,
    },
};
use nofy_agent_project::repository::ModuleStore;
use nofy_agent_runtime::registry::ModuleRegistry;
use serde_json::Value;
use std::sync::{Arc, OnceLock};
use tokio_util::sync::CancellationToken;

/// Extension bundling background work orchestration (`tool.sdk_work` +
/// `/api/v1/work/{operation}`) and read-only authoring tools (`tool.sdk_authoring`).
pub struct WorkAndSdkExtension {
    module_store: ModuleStore,
    work: OnceLock<Arc<work::WorkService>>,
}

impl WorkAndSdkExtension {
    pub fn new(module_store: ModuleStore) -> Self {
        Self {
            module_store,
            work: OnceLock::new(),
        }
    }
}

#[derive(Clone)]
struct WorkRouteState {
    ctx: KernelContext,
    work: Option<Arc<work::WorkService>>,
}

#[async_trait::async_trait]
impl HostExtension for WorkAndSdkExtension {
    fn name(&self) -> &'static str {
        "work_and_sdk"
    }

    fn register_factories(&self, ctx: &BootstrapContext, reg: &mut ModuleRegistry) -> Result<()> {
        let service = Arc::new(work::WorkService::new(ctx.store().clone()));
        let _ = self.work.set(service.clone());
        reg.register_factory(Arc::new(work::Factory(Arc::downgrade(&service))))?;
        reg.register_factory(Arc::new(sdk_authoring::AuthoringFactory(
            self.module_store.clone(),
        )))?;
        Ok(())
    }

    fn routes(&self, ctx: KernelContext) -> ExtensionRoutes {
        let state = WorkRouteState {
            ctx,
            work: self.work.get().cloned(),
        };
        let router = Router::new()
            .route("/api/v1/work/{operation}", post(external_work))
            .with_state(state);
        ExtensionRoutes {
            router,
            heavy_paths: Vec::new(),
        }
    }

    fn lifecycle(&self, ctx: KernelContext, _shutdown: CancellationToken) -> ExtensionLifecycle {
        if let Some(service) = self.work.get() {
            service.attach_background(work::Background {
                control: ctx.control().clone(),
                registry: ctx.registry().clone(),
                supervisor: ctx.supervisor().clone(),
                wake: ctx.wake().clone(),
                admission: ctx.admission_gate(),
            });
        }
        ExtensionLifecycle::default()
    }
}

async fn external_work(
    State(state): State<WorkRouteState>,
    headers: HeaderMap,
    Path(path): Path<String>,
    Json(args): Json<Value>,
) -> Result<Json<Value>> {
    state.ctx.auth().require(
        &headers,
        if matches!(path.as_str(), "start" | "control") {
            Scope::Execute
        } else {
            Scope::Read
        },
    )?;
    let service = state
        .work
        .as_ref()
        .ok_or_else(|| HostError::Unavailable("work service not initialized".into()))?;
    service.execute(&path, args, None).await.map(Json)
}
