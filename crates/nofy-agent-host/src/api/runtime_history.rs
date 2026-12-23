//! Runtime history storage migration helpers backing `resource.inspect` and `resource.apply`
//! for `kind = "runtime_storage"`.

use super::*;
use crate::loader::runtime_history::{BackendDefinition, HistoryLease, Plan, Receipt};
use nofy_agent_runtime::registry::ModuleRef;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Selector {
    pub system: String,
    pub release: String,
    pub module: ModuleRef,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Selection {
    pub scope: String,
    pub target: Selector,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Preparation {
    pub scope: String,
    pub target: Selector,
    pub command_id: String,
    pub fingerprint: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Command {
    pub command_id: String,
    pub fingerprint: String,
}

fn check_scope(value: &str) -> Result<()> {
    if value == "instance-runtime" {
        Ok(())
    } else {
        Err(HostError::Invalid(
            "runtime history transfer requires explicit instance-runtime scope".into(),
        ))
    }
}

async fn resolve_target(host: &KernelHost, selector: Selector) -> Result<BackendDefinition> {
    let bundle = host.control.export(&selector.release).await?;
    if bundle.document.name != selector.system {
        return Err(HostError::NotFound);
    }
    let module = bundle
        .document
        .modules
        .into_iter()
        .find(|m| m.reference == selector.module)
        .ok_or(HostError::NotFound)?;
    if module.factory != crate::loader::runtime_history::FACTORY {
        return Err(HostError::Invalid(
            "selected module is not a runtime store declaration".into(),
        ));
    }
    BackendDefinition::parse(module.config.get("backend").ok_or(HostError::NotFound)?)
}

pub(super) async fn inspect_view(host: &KernelHost) -> Result<Value> {
    #[cfg(feature = "network-runtime-storage")]
    if let crate::RuntimeBackend::Network(owner) = &host.backend {
        let pending = owner.core.pending_retirement().await?.is_some();
        let backend = match owner.core.network_dialect() {
            nofy_agent_runtime::network_storage::NetworkDialect::Postgres => "postgres",
            nofy_agent_runtime::network_storage::NetworkDialect::MySql => "mysql",
        };
        return Ok(json!({
            "protocol": "nofy.runtime-history/network/v1",
            "backend": {"id": backend},
            "identity_digest": nofy_agent_runtime::system::content_digest(&owner.core.authority_identity())?,
            "writable": owner.healthy(),
            "retirement_pending": pending,
            "file_transfer_supported": false
        }));
    }
    let controller = host.sqlite_history()?.clone();
    let view = tokio::task::spawn_blocking(move || controller.view())
        .await
        .map_err(|_| HostError::Unavailable("runtime history inspection failed".into()))??;
    serde_json::to_value(view)
        .map_err(|_| HostError::Unavailable("runtime history view encoding failed".into()))
}

struct QuiesceLease {
    _execution: HistoryLease,
    _resources: HistoryLease,
    _workers: Box<dyn std::any::Any + Send>,
}

async fn quiesce(host: &KernelHost) -> Result<QuiesceLease> {
    let controller = host.sqlite_history()?.clone();
    let lease = tokio::task::spawn_blocking(move || controller.exclusive_execution())
        .await
        .map_err(|_| {
            HostError::Unavailable("runtime history execution boundary failed".into())
        })??;
    let (trees, sessions) = (
        async {
            host.loader
                .process_trees
                .quiesce()
                .await
                .map_err(|e| HostError::Unavailable(e.to_string()))
                .map(|g| Box::new(g) as Box<dyn std::any::Any + Send>)
        },
        async {
            host.loader
                .process_sessions
                .quiesce()
                .await
                .map(|g| Box::new(g) as Box<dyn std::any::Any + Send>)
        },
    );
    let (trees, sessions, core_workers, extensions) = tokio::join!(
        trees,
        sessions,
        host.loader.drain_core_workers(),
        host.drain_extensions(),
    );
    let workers: Box<dyn std::any::Any + Send> = Box::new((trees?, sessions?));
    core_workers?;
    extensions?;
    let controller = host.sqlite_history()?.clone();
    let resources = tokio::task::spawn_blocking(move || controller.exclusive_resources())
        .await
        .map_err(|_| HostError::Unavailable("runtime history resource boundary failed".into()))??;
    Ok(QuiesceLease {
        _execution: lease,
        _resources: resources,
        _workers: workers,
    })
}

async fn preflight(host: &KernelHost, target: BackendDefinition) -> Result<()> {
    let catalog = host.control.inspect().await?;
    let controller = host.sqlite_history()?.clone();
    tokio::task::spawn_blocking(move || controller.preflight_grants(&target, catalog))
        .await
        .map_err(|_| HostError::Unavailable("runtime destination grant inspection failed".into()))?
}

pub(super) async fn transfer_status(host: &KernelHost, id: String) -> Result<Option<Receipt>> {
    let controller = host.sqlite_history()?.clone();
    tokio::task::spawn_blocking(move || controller.status(&id))
        .await
        .map_err(|_| HostError::Unavailable("runtime transfer receipt unavailable".into()))?
}

pub(super) async fn plan_transfer(host: &KernelHost, selection: Selection) -> Result<Plan> {
    check_scope(&selection.scope)?;
    let target = resolve_target(host, selection.target).await?;
    let permit = backpressure::acquire_management_work(host, "runtime history management").await?;
    let lease = quiesce(host).await?;
    preflight(host, target.clone()).await?;
    let controller = host.sqlite_history()?.clone();
    let now = host.store()?.now_ms();
    tokio::task::spawn_blocking(move || {
        let _lease = lease;
        let _permit = permit;
        controller.plan(&target, now)
    })
    .await
    .map_err(|_| HostError::Unavailable("runtime history planning failed".into()))?
}

pub(super) async fn prepare_transfer(host: &KernelHost, command: Preparation) -> Result<Receipt> {
    check_scope(&command.scope)?;
    let target = resolve_target(host, command.target).await?;
    if let Some(old) = transfer_status(host, command.command_id.clone()).await?
        && matches!(old.phase.as_str(), "completed" | "aborted")
    {
        if old.fingerprint != command.fingerprint || old.plan.target != target {
            return Err(HostError::Control(
                nofy_agent_runtime::control::ControlError::CommandConflict,
            ));
        }
        return Ok(old);
    }
    let permit = backpressure::acquire_management_work(host, "runtime history management").await?;
    let lease = quiesce(host).await?;
    preflight(host, target.clone()).await?;
    let controller = host.sqlite_history()?.clone();
    let store = host.store()?.clone();
    let receipt = tokio::task::spawn_blocking(move || {
        let _lease = lease;
        let _permit = permit;
        controller.prepare(&command.command_id, &target, &command.fingerprint, &store)
    })
    .await
    .map_err(|_| HostError::Unavailable("runtime history preparation failed".into()))??;
    host.wake.notify_one();
    Ok(receipt)
}

pub(super) async fn apply_transfer(host: &KernelHost, command: Command) -> Result<Receipt> {
    let old = transfer_status(host, command.command_id.clone())
        .await?
        .ok_or(HostError::NotFound)?;
    if old.fingerprint != command.fingerprint {
        return Err(HostError::Control(
            nofy_agent_runtime::control::ControlError::CommandConflict,
        ));
    }
    if matches!(old.phase.as_str(), "completed" | "aborted") {
        return Ok(old);
    }
    let permit = backpressure::acquire_management_work(host, "runtime history management").await?;
    let lease = quiesce(host).await?;
    let controller = host.sqlite_history()?.clone();
    let store = host.store()?.clone();
    let receipt = tokio::task::spawn_blocking(move || {
        let _lease = lease;
        let _permit = permit;
        controller.apply(&command.command_id, &command.fingerprint, &store)
    })
    .await
    .map_err(|_| HostError::Unavailable("runtime history commit failed".into()))??;
    host.wake.notify_one();
    Ok(receipt)
}

pub(super) async fn abort_transfer(host: &KernelHost, command: Command) -> Result<Receipt> {
    let old = transfer_status(host, command.command_id.clone())
        .await?
        .ok_or(HostError::NotFound)?;
    if old.fingerprint != command.fingerprint {
        return Err(HostError::Control(
            nofy_agent_runtime::control::ControlError::CommandConflict,
        ));
    }
    if old.phase == "aborted" {
        return Ok(old);
    }
    if old.phase == "completed" {
        return Err(HostError::Invalid(
            "published runtime history requires a reverse transfer".into(),
        ));
    }
    let permit = backpressure::acquire_management_work(host, "runtime history management").await?;
    let lease = quiesce(host).await?;
    let controller = host.sqlite_history()?.clone();
    let receipt = tokio::task::spawn_blocking(move || {
        let _lease = lease;
        let _permit = permit;
        controller.abort(&command.command_id, &command.fingerprint)
    })
    .await
    .map_err(|_| HostError::Unavailable("runtime history abort failed".into()))??;
    host.wake.notify_one();
    Ok(receipt)
}
