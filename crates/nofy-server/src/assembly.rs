//! Standard server assembly helper composing all Layer 4 extensions onto `KernelHost`.

#[cfg(feature = "memory")]
use crate::extensions::MemoryExtension;
use crate::extensions::{
    AuthoringExtension, EvolutionProfile, KernelSdkExtension, SessionTitleExtension,
};
use nofy_agent_eval::{CaseHostProvider, EvalGateExtension, EvalPersistence, EvalStore};
use nofy_agent_host::{
    HostError, KernelHost, Result, auth::Authorizer, credentials::FileCredentials,
};
use nofy_agent_project::{ProjectStore, TemplateRegistry, repository::ModuleStore};
use nofy_agent_runtime::{credentials::CredentialProvider, registry::ModuleRegistry};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

/// Declarative options for assembling a standard `nofyd` server host.
#[derive(Default)]
pub struct ServerOptions {
    pub preset_dir: Option<PathBuf>,
    pub module_dirs: Vec<(String, PathBuf)>,
    pub loader_helper: Option<PathBuf>,
    pub enable_session_titles: bool,
    pub eval_backend: Option<Arc<dyn EvalPersistence>>,
    pub evolution_profiles: Vec<EvolutionProfile>,
    pub case_host_provider: Option<Arc<dyn CaseHostProvider>>,
    case_authority: Option<crate::case_host::CaseAuthorityAdmission>,
    #[cfg(feature = "network-runtime-storage")]
    runtime_database: Option<zeroize::Zeroizing<String>>,
}

/// High-level builder that wires `MemoryExtension`, `AuthoringExtension`,
/// `EvalGateExtension`, `SessionTitleExtension`, and `KernelSdkExtension` into
/// `KernelHost::builder`.
pub struct ServerBuilder {
    state_dir: PathBuf,
    auth: Authorizer,
    registry: Option<ModuleRegistry>,
    credentials: Option<Arc<FileCredentials>>,
    credential_provider: Option<Arc<dyn CredentialProvider>>,
    options: ServerOptions,
}

impl ServerBuilder {
    pub fn new(state_dir: impl Into<PathBuf>, auth: Authorizer) -> Self {
        Self {
            state_dir: state_dir.into(),
            auth,
            registry: None,
            credentials: None,
            credential_provider: None,
            options: ServerOptions {
                enable_session_titles: true,
                ..ServerOptions::default()
            },
        }
    }

    pub fn with_registry(mut self, registry: ModuleRegistry) -> Self {
        self.registry = Some(registry);
        self
    }

    pub fn with_credentials(mut self, store: Arc<FileCredentials>) -> Self {
        self.credential_provider = Some(store.clone());
        self.credentials = Some(store);
        self
    }

    pub fn with_credential_provider(mut self, provider: Arc<dyn CredentialProvider>) -> Self {
        self.credential_provider = Some(provider);
        self
    }

    pub fn with_loader_helper(mut self, path: impl Into<PathBuf>) -> Self {
        self.options.loader_helper = Some(path.into());
        self
    }

    pub fn with_templates(mut self, directory: impl Into<PathBuf>) -> Self {
        self.options.preset_dir = Some(directory.into());
        self
    }

    pub fn with_module_directory(
        mut self,
        repository: impl Into<String>,
        directory: impl Into<PathBuf>,
    ) -> Self {
        self.options
            .module_dirs
            .push((repository.into(), directory.into()));
        self
    }

    pub fn with_session_titles(mut self, enabled: bool) -> Self {
        self.options.enable_session_titles = enabled;
        self
    }

    /// Trusted embedding selects an already initialized Eval backend.
    pub fn with_eval_backend(mut self, backend: Arc<dyn EvalPersistence>) -> Self {
        self.options.eval_backend = Some(backend);
        self
    }

    /// Trusted operator profiles are never obtained from candidate releases.
    pub fn with_evolution_profiles(mut self, profiles: Vec<EvolutionProfile>) -> Self {
        self.options.evolution_profiles = profiles;
        self
    }

    pub fn with_case_host_provider(mut self, provider: Arc<dyn CaseHostProvider>) -> Self {
        self.options.case_host_provider = Some(provider);
        self
    }

    pub(crate) fn with_case_authority_admission(
        mut self,
        blueprint: crate::case_host::CaseAuthorityAdmission,
    ) -> Self {
        self.options.case_authority = Some(blueprint);
        self
    }

    /// Runtime storage is independently selected from evaluation storage.
    #[cfg(feature = "network-runtime-storage")]
    pub fn with_runtime_database(mut self, url: String) -> Self {
        self.options.runtime_database = Some(zeroize::Zeroizing::new(url));
        self
    }
    pub async fn build(self) -> Result<KernelHost> {
        if !self.state_dir.is_absolute() {
            return Err(HostError::Invalid(
                "host state directory must be absolute".into(),
            ));
        }

        // Ensure state directory exists and is private before opening extension stores.
        let state_dir = self.state_dir.clone();
        let canonical_state = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
            let _guard = nofy_fs::private::ensure_private_dir(&state_dir).map_err(|e| {
                HostError::Unavailable(format!("state directory {}: {e}", state_dir.display()))
            })?;
            std::fs::canonicalize(&state_dir)
                .map_err(|e| HostError::Unavailable(format!("state directory canonicalize: {e}")))
        })
        .await
        .map_err(|e| HostError::Unavailable(e.to_string()))??;

        #[cfg(feature = "memory")]
        let (memory_ext, authoring_ext, eval_gate_ext, project_store, module_store, templates) = {
            let root = canonical_state.clone();
            let preset_dir = self.options.preset_dir.clone();
            let module_dirs = self.options.module_dirs.clone();
            let eval_backend = self.options.eval_backend.clone();
            tokio::task::spawn_blocking(
                move || -> Result<(
                    MemoryExtension,
                    AuthoringExtension,
                    EvalGateExtension,
                    ProjectStore,
                    ModuleStore,
                    Option<TemplateRegistry>,
                )> {
                    let memory = MemoryExtension::open(&root)?;
                    let mut authoring = AuthoringExtension::open(&root)?;
                    if let Some(dir) = preset_dir {
                        authoring = authoring.with_templates(&dir)?;
                    }
                    for (repo, dir) in module_dirs {
                        authoring = authoring.with_module_directory(&repo, &dir)?;
                    }
                    let eval_gate = match eval_backend {
                        Some(backend) => EvalGateExtension::with_store(EvalStore::with_backend(&root, backend).map_err(nofy_agent_eval::EvalError::into_host_error)?),
                        None => EvalGateExtension::open(&root)?,
                    };
                    let project_store = authoring.project_store().clone();
                    let module_store = authoring.module_store().clone();
                    let templates = authoring.templates().cloned();
                    Ok((
                        memory,
                        authoring,
                        eval_gate,
                        project_store,
                        module_store,
                        templates,
                    ))
                },
            )
            .await
            .map_err(|e| HostError::Unavailable(e.to_string()))??
        };
        #[cfg(not(feature = "memory"))]
        let (authoring_ext, eval_gate_ext, project_store, module_store, templates) = {
            let root = canonical_state.clone();
            let preset_dir = self.options.preset_dir.clone();
            let module_dirs = self.options.module_dirs.clone();
            let eval_backend = self.options.eval_backend.clone();
            tokio::task::spawn_blocking(
                move || -> Result<(
                    AuthoringExtension,
                    EvalGateExtension,
                    ProjectStore,
                    ModuleStore,
                    Option<TemplateRegistry>,
                )> {
                    let mut authoring = AuthoringExtension::open(&root)?;
                    if let Some(dir) = preset_dir {
                        authoring = authoring.with_templates(&dir)?;
                    }
                    for (repo, dir) in module_dirs {
                        authoring = authoring.with_module_directory(&repo, &dir)?;
                    }
                    let eval_gate = match eval_backend {
                        Some(backend) => EvalGateExtension::with_store(EvalStore::with_backend(&root, backend).map_err(nofy_agent_eval::EvalError::into_host_error)?),
                        None => EvalGateExtension::open(&root)?,
                    };
                    let project_store = authoring.project_store().clone();
                    let module_store = authoring.module_store().clone();
                    let templates = authoring.templates().cloned();
                    Ok((
                        authoring,
                        eval_gate,
                        project_store,
                        module_store,
                        templates,
                    ))
                },
            )
            .await
            .map_err(|e| HostError::Unavailable(e.to_string()))??
        };

        let eval_gate_ext = match self.options.case_host_provider {
            Some(provider) => eval_gate_ext.with_case_host_provider(provider),
            None => eval_gate_ext,
        };
        let kernel_sdk_ext = KernelSdkExtension::new(project_store, module_store, templates)
            .with_evolution(
                eval_gate_ext.engine().clone(),
                self.options.evolution_profiles,
            )?;

        let mut builder = KernelHost::builder(&canonical_state, self.auth);
        #[cfg(feature = "network-runtime-storage")]
        if let Some(database) = self.options.runtime_database {
            builder = builder.with_network_runtime(database.to_string());
        }
        if let Some(registry) = self.registry {
            builder = builder.with_registry(registry);
        }
        if let Some(credentials) = self.credentials {
            builder = builder.with_credentials(credentials);
        } else if let Some(provider) = self.credential_provider {
            builder = builder.with_credential_provider(provider);
        }
        if let Some(helper) = self.options.loader_helper {
            builder = builder.with_loader_helper(helper);
        }
        #[cfg(feature = "memory")]
        {
            builder = builder.with_extension(memory_ext);
        }
        builder = builder
            .with_extension(authoring_ext)
            .with_extension(eval_gate_ext)
            .with_extension(kernel_sdk_ext);
        if let Some(blueprint) = self.options.case_authority {
            builder = builder.with_extension(blueprint);
        }
        if self.options.enable_session_titles {
            builder = builder.with_extension(SessionTitleExtension::new());
        }
        builder.build().await
    }
}

/// Convenience helper for mapping `nofy_agent_project::Error` into structured [`HostError`].
pub(crate) fn project_error(error: nofy_agent_project::Error) -> HostError {
    let code = match error.code.as_str() {
        "conflict" => nofy_protocol::ErrorCode::Conflict,
        "not_found" => nofy_protocol::ErrorCode::NotFound,
        "local_io" => nofy_protocol::ErrorCode::Unavailable,
        "incomplete" => nofy_protocol::ErrorCode::Incomplete,
        _ => nofy_protocol::ErrorCode::Invalid,
    };
    nofy_agent_host::extension::structured_error(code, error.message, error.details)
}

/// Convenience helper for mapping `ManagedMemoryError` into [`HostError`].
#[cfg(feature = "memory")]
pub(crate) fn memory_error(error: nofy_memory::managed::ManagedMemoryError) -> HostError {
    use nofy_agent_runtime::control::ControlError;
    use nofy_memory::managed::ManagedMemoryError;
    match error {
        ManagedMemoryError::Invalid(msg) => HostError::Invalid(msg),
        ManagedMemoryError::NotFound => HostError::NotFound,
        ManagedMemoryError::Conflict { expected, actual } => {
            HostError::Control(ControlError::Conflict { expected, actual })
        }
        ManagedMemoryError::CommandConflict => HostError::Control(ControlError::CommandConflict),
        ManagedMemoryError::Busy => HostError::Control(ControlError::Busy),
        ManagedMemoryError::CommitUncertain(msg) => {
            HostError::Control(ControlError::CommitUncertain(msg))
        }
        ManagedMemoryError::Unavailable(msg) => HostError::Unavailable(msg),
        ManagedMemoryError::Runtime(err) => HostError::Runtime(err),
    }
}

/// Resolve the sibling `nofy-proc-daemon` helper binary if present.
pub fn locate_daemon_helper() -> Option<PathBuf> {
    nofy_sandbox::locate_daemon_binary().ok()
}

/// Apply a `nofy.deployment/v1` file at daemon startup if different from active release.
pub async fn bootstrap_system_file(host: &KernelHost, path: &Path) -> Result<()> {
    use nofy_agent_host::loader::deployment::DeploymentFile;
    use nofy_agent_runtime::control::ApplyCommand;
    let path = path.to_path_buf();
    let deployment = tokio::task::spawn_blocking(move || DeploymentFile::read(&path))
        .await
        .map_err(|e| HostError::Unavailable(e.to_string()))??;
    let file = host.loader().prepare_deployment(deployment, true).await?;
    let publication = host.control().install_file(file).await?;
    let bundle = publication.bundle;
    let current = host
        .control()
        .inspect()
        .await?
        .and_then(|v| v.data.active.get(&bundle.document.name).cloned());
    if current.as_ref().is_none_or(|v| v.release != bundle.digest) {
        let generation = current.as_ref().map(|v| v.generation);
        host.control()
            .apply(ApplyCommand {
                command_id: format!("bootstrap-{}-{}", generation.unwrap_or(0), bundle.digest),
                system: bundle.document.name,
                release: bundle.digest,
                expected_generation: generation,
            })
            .await?;
    }
    Ok(())
}
