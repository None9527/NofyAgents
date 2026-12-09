//! Unified `resource.process_sandbox` factory and single-track process-tree facade
//! backed exclusively by `nofy_sandbox::DaemonClient` (`nofy-proc-daemon`).
use super::*;
use nofy_agent_runtime::{Error, registry::*, system::content_digest};
pub use nofy_sandbox::{
    Bootstrap, CgroupConfig as Config, CgroupLimits as Limits, ExecOutput as Output,
    FilesystemMode, Invocation, NamespaceLimits, PROCESS_SANDBOX_FACTORY as FACTORY,
    ProcessSandboxConfig, QuiesceGuard, ResolvedBackend, RuntimeSpec, SandboxBackend,
    SandboxProcesses, SandboxSpec,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod tests;

pub(crate) fn map_sandbox_err(error: nofy_sandbox::SandboxError) -> HostError {
    match error {
        nofy_sandbox::SandboxError::Invalid(m) => HostError::Invalid(m),
        nofy_sandbox::SandboxError::Conflict(_) => {
            HostError::Control(nofy_agent_runtime::control::ControlError::CommandConflict)
        }
        nofy_sandbox::SandboxError::NotFound(_) => HostError::NotFound,
        nofy_sandbox::SandboxError::Unavailable(m) => HostError::Unavailable(m),
    }
}

pub(super) fn sandbox_config(value: &Value) -> Result<ProcessSandboxConfig> {
    let config: ProcessSandboxConfig = serde_json::from_value(value.clone())
        .map_err(|_| HostError::Invalid("invalid process sandbox resource".into()))?;
    config.validate().map_err(map_sandbox_err)?;
    Ok(config)
}

pub(super) fn preflight(document: &SystemDocument) -> Result<()> {
    for module in module_walk::collect(document)? {
        if module.factory == FACTORY {
            sandbox_config(&module.config)?
                .preflight()
                .map_err(map_sandbox_err)?;
        }
    }
    Ok(())
}

/// Thin Host wrapper around `nofy_sandbox::ProcessTreeManager`, mapping
/// `SandboxError` into `HostError`.
#[derive(Clone)]
pub struct Manager(nofy_sandbox::ProcessTreeManager);

impl Manager {
    pub(super) fn from_daemon(
        daemon: nofy_sandbox::DaemonClient,
        journal_dir: Option<PathBuf>,
    ) -> Self {
        Self(nofy_sandbox::ProcessTreeManager::from_daemon(
            daemon,
            journal_dir,
        ))
    }

    pub fn open(private_directory: &Path) -> Result<Self> {
        nofy_sandbox::ProcessTreeManager::open(private_directory)
            .map(Self)
            .map_err(map_sandbox_err)
    }

    pub fn pending(&self) -> Result<usize> {
        self.0.pending().map_err(map_sandbox_err)
    }

    pub fn recover(&self) -> Result<()> {
        self.0.recover().map_err(map_sandbox_err)
    }

    pub fn shutdown(&self) {
        self.0.shutdown();
    }

    pub fn active(&self) -> usize {
        self.0.active()
    }

    pub async fn quiesce(&self) -> Result<QuiesceGuard> {
        self.0.quiesce().await.map_err(map_sandbox_err)
    }

    pub async fn drain(&self) -> Result<()> {
        self.0.drain().await.map_err(map_sandbox_err)
    }

    pub async fn supervise<H: Send + 'static>(
        &self,
        config: Config,
        helper: PathBuf,
        invocation: Invocation,
        cancel: CancellationToken,
        hold: H,
    ) -> Result<Output> {
        self.0
            .supervise(config, helper, invocation, cancel, hold)
            .await
            .map_err(map_sandbox_err)
    }

    pub(in crate::loader) async fn supervise_confined<H: Send + 'static>(
        &self,
        config: Config,
        helper: PathBuf,
        invocation: Invocation,
        cancel: CancellationToken,
        hold: H,
        sandbox: SandboxSpec,
    ) -> Result<Output> {
        self.0
            .supervise_confined(config, helper, invocation, cancel, hold, sandbox)
            .await
            .map_err(map_sandbox_err)
    }

    pub(in crate::loader) async fn supervise_namespace<H: Send + 'static>(
        &self,
        invocation: Invocation,
        sandbox: SandboxSpec,
        limits: NamespaceLimits,
        cancel: CancellationToken,
        hold: H,
    ) -> Result<Output> {
        self.0
            .supervise_namespace(invocation, sandbox, limits, cancel, hold)
            .await
            .map_err(map_sandbox_err)
    }
}

pub(super) struct Factory;

impl ModuleFactory for Factory {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            factory: FACTORY.into(),
            revision: "1".into(),
            kind: ModuleKind::Resource,
            config_schema: ProcessSandboxConfig::schema(),
            input_schema: None,
            output_schema: None,
            dependencies: Default::default(),
            required_capabilities: Default::default(),
        }
    }

    fn build(
        &self,
        value: &Value,
        _: &std::collections::BTreeMap<String, ModuleInstance>,
    ) -> std::result::Result<ModuleInstance, Error> {
        nofy_agent_runtime::settings::validate_json_value(&self.descriptor().config_schema, value)?;
        let config = sandbox_config(value).map_err(|e| Error::Composition(e.to_string()))?;
        let identity = format!("process-sandbox-v1:{}", content_digest(&config)?);
        Ok(ModuleInstance::Resource(Arc::new(ResourceHandle::new(
            identity,
            Arc::new(config),
        )?)))
    }
}
