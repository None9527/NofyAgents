//! Loader IO precedes pure compilation. Frozen bundles embed source packages;
//! runtime paths and `nofy-proc-daemon` bindings stay strictly behind `nofy-sandbox`.
pub mod admission;
pub mod artifacts;
pub mod code;
pub mod deployment;
mod directories;
pub(crate) mod factories;
pub mod images;
mod launch;
pub mod lifecycle;
mod local;
pub mod models;
mod module_walk;
#[cfg(feature = "network-runtime-storage")]
pub(crate) mod network_runtime;
#[cfg(test)]
mod platform_skips;
pub mod process_sessions;
pub mod process_tree;
pub mod prompts;
pub mod references;
pub(crate) mod runtime_history;
pub mod scopes;
pub mod sources;
mod storage;
#[cfg(test)]
mod test_links;
#[cfg(all(test, unix))]
mod test_support;
pub mod unload;

use crate::{HostError, Result};
use nofy_agent_runtime::{
    registry::ModuleDefinition,
    system::{ProgramDefinition, SystemDocument, SystemFile},
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone)]
pub struct Loader {
    pub artifacts: artifacts::ArtifactStore,
    pub images: images::ImageStore,
    pub sources: sources::SourceStore,
    pub cache: lifecycle::CacheLifecycle,
    pub commits: admission::CommitFence,
    pub unload: unload::ObjectStore,
    pub daemon: nofy_sandbox::DaemonClient,
    pub process_trees: process_tree::Manager,
    pub process_sessions: process_sessions::Manager,
    pub(crate) private_root: PathBuf,
    scratch: PathBuf,
    pub(crate) management_work: Arc<tokio::sync::Semaphore>,
    preparation_work: Arc<tokio::sync::Semaphore>,
    reference_work: Arc<tokio::sync::Semaphore>,
    prompt_work: Arc<tokio::sync::Semaphore>,
    prompt_started: Arc<std::sync::atomic::AtomicU64>,
    #[cfg(feature = "rhai-extensions")]
    scope_work: Arc<tokio::sync::Semaphore>,
    #[cfg(feature = "rhai-extensions")]
    scope_started: Arc<std::sync::atomic::AtomicU64>,
    #[cfg(feature = "rhai-extensions")]
    code_work: Arc<tokio::sync::Semaphore>,
    #[cfg(feature = "rhai-extensions")]
    code_started: Arc<std::sync::atomic::AtomicU64>,
    models: Arc<models::Pool>,
    source_credentials: tokio::sync::watch::Sender<
        Option<Arc<dyn nofy_agent_runtime::credentials::CredentialProvider>>,
    >,
    acquisition_stop: tokio_util::sync::CancellationToken,
}

impl Loader {
    pub(crate) fn network_binding_exists(state_dir: &Path) -> Result<bool> {
        state_dir
            .join("loader/network-runtime/binding.json")
            .try_exists()
            .map_err(storage::unavailable)
    }
    pub fn open(state_dir: &Path) -> Result<Self> {
        if Self::network_binding_exists(state_dir)? {
            return Err(HostError::Invalid(
                "network runtime state requires explicit matching backend selection".into(),
            ));
        }
        let loader = Self::open_deferred(state_dir)?;
        loader.recover_objects()?;
        Ok(loader)
    }
    pub(crate) fn open_deferred(state_dir: &Path) -> Result<Self> {
        let private_root = std::fs::canonicalize(state_dir).map_err(storage::unavailable)?;
        let root = storage::directory(&private_root.join("loader"))?;
        let cache = lifecycle::CacheLifecycle::open(&root)?;
        let commits = admission::CommitFence::open(&root)?;
        let daemon = nofy_sandbox::DaemonClient::open_for_state_dir(&private_root)
            .map_err(process_tree::map_sandbox_err)?;
        let process_trees =
            process_tree::Manager::from_daemon(daemon.clone(), Some(root.join("process-jobs")));
        let process_sessions = process_sessions::Manager::open_with_daemon(
            &root.join("process-sessions"),
            daemon.clone(),
        )?;
        let acquisition_stop = tokio_util::sync::CancellationToken::new();
        let loader = Self {
            artifacts: artifacts::ArtifactStore::open(&root.join("artifacts"))?,
            images: images::ImageStore::open(&root.join("images"))?,
            sources: sources::SourceStore::open(&root.join("sources"))?,
            cache,
            commits,
            unload: unload::ObjectStore::open(&root)?,
            daemon,
            process_trees,
            process_sessions,
            scratch: storage::directory(&root.join("scratch"))?,
            private_root,
            management_work: Arc::new(tokio::sync::Semaphore::new(2)),
            preparation_work: Arc::new(tokio::sync::Semaphore::new(2)),
            reference_work: Arc::new(tokio::sync::Semaphore::new(2)),
            prompt_work: Arc::new(tokio::sync::Semaphore::new(2)),
            prompt_started: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            #[cfg(feature = "rhai-extensions")]
            scope_work: Arc::new(tokio::sync::Semaphore::new(2)),
            #[cfg(feature = "rhai-extensions")]
            scope_started: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            #[cfg(feature = "rhai-extensions")]
            code_work: Arc::new(tokio::sync::Semaphore::new(2)),
            #[cfg(feature = "rhai-extensions")]
            code_started: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            models: Arc::new(models::Pool::new(acquisition_stop.child_token())),
            source_credentials: tokio::sync::watch::channel(None).0,
            acquisition_stop,
        };
        Ok(loader)
    }

    pub fn set_source_credentials(
        &self,
        provider: Arc<dyn nofy_agent_runtime::credentials::CredentialProvider>,
    ) {
        self.source_credentials.send_replace(Some(provider));
    }

    pub(crate) fn stop_acquisitions(&self) {
        self.acquisition_stop.cancel();
        self.process_trees.shutdown();
        self.process_sessions.shutdown();
    }

    pub(crate) async fn drain_core_workers(&self) -> Result<()> {
        let (prompts, scopes, models, code) = tokio::join!(
            self.drain_prompt_workers(),
            self.drain_scope_workers(),
            self.drain_model_workers(),
            self.drain_code_workers(),
        );
        prompts?;
        scopes?;
        models?;
        code?;
        Ok(())
    }

    pub fn set_helper(&self, path: &Path) -> Result<()> {
        self.daemon
            .install_helper(path)
            .map_err(process_tree::map_sandbox_err)
    }

    fn helper(&self) -> Result<PathBuf> {
        if !self.daemon.helper_ready() {
            return Err(HostError::Invalid(
                "isolated process helper is not installed".into(),
            ));
        }
        // Returns the configured daemon socket path's sibling binary or pinned binding.
        Ok(self.daemon.socket_path().to_path_buf())
    }

    pub(super) fn helper_ready(&self) -> bool {
        self.daemon.helper_ready()
    }

    pub fn resolve(&self, mut file: SystemFile) -> Result<SystemFile> {
        match &mut file {
            SystemFile::Source(document) => self.resolve_document(document)?,
            SystemFile::Locked(bundle) => {
                bundle.validate()?;
            }
        }
        Ok(file)
    }

    fn resolve_document(&self, document: &mut SystemDocument) -> Result<()> {
        module_walk::visit(document, &mut |module| {
            self.resolve_modules(std::slice::from_mut(module))
        })
    }

    fn resolve_modules(&self, modules: &mut [ModuleDefinition]) -> Result<()> {
        for module in modules {
            if module.factory == "resource.artifact" && module.config.get("digest").is_some() {
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Reference {
                    digest: String,
                }
                let reference: Reference = serde_json::from_value(module.config.clone())
                    .map_err(|e| HostError::Invalid(e.to_string()))?;
                module.config =
                    serde_json::json!({"bundle": self.artifacts.get(&reference.digest)?});
            }
        }
        Ok(())
    }

    pub(super) fn register(
        &self,
        registry: &mut nofy_agent_runtime::registry::ModuleRegistry,
    ) -> Result<()> {
        #[cfg(feature = "rhai-extensions")]
        {
            registry.register_factory(Arc::new(
                nofy_agent_executors::code::RhaiToolFactory::new(Arc::new(self.clone())),
            ))?;
            registry.register_factory(Arc::new(
                nofy_agent_executors::code::RhaiToolFactory::verified(Arc::new(self.clone())),
            ))?;
        }
        registry.register_factory(Arc::new(
            nofy_agent_executors::code::ContextPolicyFactory::new(Arc::new(self.clone())),
        ))?;
        #[cfg(feature = "rhai-extensions")]
        registry.register_factory(Arc::new(
            nofy_agent_executors::code::SessionPolicyFactory::new(Arc::new(self.clone())),
        ))?;
        registry.register_factory(Arc::new(
            nofy_agent_executors::models::declarative::ProtocolFactory::new(Arc::new(self.clone())),
        ))?;
        registry.register_factory(Arc::new(prompts::PromptFactory(self.clone())))?;
        #[cfg(feature = "rhai-extensions")]
        registry.register_factory(Arc::new(nofy_agent_modules::scope_program::Factory::new(
            Arc::new(self.clone()),
        )?))?;
        registry.register_factory(Arc::new(nofy_agent_runtime::artifact::ArtifactFactory))?;
        registry.register_factory(Arc::new(directories::Factory::new(
            self.private_root.clone(),
        )))?;
        registry.register_factory(Arc::new(process_tree::Factory))?;
        registry.register_factory(Arc::new(factories::LockedEnvironmentFactory(self.clone())))?;
        registry.register_factory(Arc::new(factories::LocalEnvironmentFactory(self.clone())))?;
        registry.register_factory(Arc::new(factories::ProcessToolFactory))?;
        registry.register_factory(Arc::new(factories::SessionFactory))?;
        registry.register_factory(Arc::new(factories::TerminalFactory))?;
        registry.register_factory(Arc::new(factories::StdioFactory))?;
        Ok(())
    }

    pub async fn resolve_file(&self, file: SystemFile) -> Result<SystemFile> {
        self.prepare_deployment(deployment::DeploymentFile::from_system(file), false)
            .await
    }

    pub fn probe(&self) -> Result<serde_json::Value> {
        let _lease = self.cache.shared()?;
        if !self.daemon.helper_ready() {
            return Err(HostError::Invalid(
                "isolated process helper is not installed".into(),
            ));
        }
        self.daemon
            .probe_sync(
                &self.scratch,
                &self.private_root,
                Some(self.cache.lease_path()),
            )
            .map_err(process_tree::map_sandbox_err)
    }
}
