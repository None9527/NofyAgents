//! Unified process, sandbox, environment, and interactive session factories.
//! All OS process execution routes strictly through `nofy-proc-daemon` (`DaemonClient`).
use super::*;
use crate::loader::{
    launch::RuntimeSource,
    process_tree::{
        Config as CgroupConfig, Invocation, NamespaceLimits, ProcessSandboxConfig, ResolvedBackend,
        RuntimeSpec, SandboxSpec, map_sandbox_err,
    },
};
use nofy_agent_executors::config::{EffectSemantics, JsonBinding, ToolContract};
use nofy_agent_runtime::artifact::ArtifactBundle;
use nofy_agent_runtime::{Error, registry::*, system::content_digest};
use nofy_tool::runtime::{ToolCallContext, ToolDispatch, ToolError, ToolStream, TypedToolOutput};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};

mod atomic_receipt;
pub(crate) mod sessions;
pub(in crate::loader) mod tree;
pub(super) use sessions::{SessionFactory, StdioFactory, TerminalFactory};
use tree::launch::GuestLaunch;

const MAX_STDERR_BYTES: usize = 8 * 1024;

pub(super) struct LockedEnvironmentFactory(pub Loader);
pub(super) struct LocalEnvironmentFactory(pub Loader);
pub(super) struct ProcessToolFactory;

#[derive(Clone)]
struct Environment {
    runtime: launch::RuntimeSource,
    loader: Loader,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ToolConfig {
    pub(super) contract: ToolContract,
    pub(super) entrypoint: String,
    #[serde(default)]
    pub(super) args: Vec<String>,
    #[serde(default)]
    pub(super) scratch_files: Vec<String>,
    #[serde(default)]
    atomic_receipt_file: Option<String>,
    #[serde(default)]
    pub(super) input: JsonBinding,
    #[serde(default)]
    pub(super) directories: BTreeMap<String, String>,
}

impl ToolConfig {
    fn directory_dependencies(&self) -> std::result::Result<BTreeMap<String, ModuleKind>, Error> {
        if let Some(slot) = &self.atomic_receipt_file
            && !self.scratch_files.contains(slot)
        {
            return Err(error(
                "atomic_receipt_file must name a declared scratch file",
            ));
        }
        let mut slots = BTreeMap::new();
        if self.directories.len() > 8 {
            return Err(error("too many directory bindings"));
        }
        for (alias, slot) in &self.directories {
            if alias.is_empty()
                || alias.len() > 32
                || !alias.as_bytes().first().is_some_and(u8::is_ascii_uppercase)
                || !alias
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                || slot.is_empty()
                || slot.len() > 128
                || slot.chars().any(char::is_control)
                || matches!(slot.as_str(), "environment" | "artifact" | "sandbox")
                || slots.insert(slot.clone(), ModuleKind::Resource).is_some()
            {
                return Err(error("invalid, duplicate or reserved directory binding"));
            }
        }
        Ok(slots)
    }
}

fn error(e: impl std::fmt::Display) -> Error {
    Error::Composition(e.to_string())
}

fn tool_error(e: impl std::fmt::Display) -> ToolError {
    ToolError::custom("process_loader", e.to_string())
}

fn descriptor(
    factory: &str,
    kind: ModuleKind,
    schema: Value,
    deps: BTreeMap<String, ModuleKind>,
) -> ModuleDescriptor {
    ModuleDescriptor {
        factory: factory.into(),
        revision: "process-v2".into(),
        kind,
        config_schema: schema,
        input_schema: None,
        output_schema: None,
        required_capabilities: Default::default(),
        dependencies: deps,
    }
}

impl ModuleFactory for LockedEnvironmentFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        let mut descriptor = descriptor(
            "resource.process_locked",
            ModuleKind::Resource,
            json!({"type":"object","additionalProperties":false,"required":["manifest"],"properties":{"manifest":images::manifest_schema()}}),
            Default::default(),
        );
        descriptor.revision = "locked-image-v1".into();
        descriptor
    }

    fn build(
        &self,
        value: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> std::result::Result<ModuleInstance, Error> {
        if !self.0.helper_ready() {
            return Err(error("isolated process helper is not installed"));
        }
        let manifest = deployment::manifest(value).map_err(error)?;
        let identity = format!(
            "process-image-environment-v1:{}",
            manifest.digest().map_err(error)?
        );
        Ok(ModuleInstance::Resource(Arc::new(ResourceHandle::new(
            identity,
            Arc::new(Environment {
                runtime: launch::RuntimeSource::Locked(Arc::new(manifest)),
                loader: self.0.clone(),
            }),
        )?)))
    }
}

impl ModuleFactory for LocalEnvironmentFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        let mut descriptor = descriptor(
            local::FACTORY,
            ModuleKind::Resource,
            local::schema(),
            Default::default(),
        );
        descriptor.revision = "local-environment-v1".into();
        descriptor
    }

    fn build(
        &self,
        value: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> std::result::Result<ModuleInstance, Error> {
        let config = local::config(value, &self.0.private_root).map_err(error)?;
        if !self.0.helper_ready() {
            return Err(error("isolated process helper is not installed"));
        }
        let identity = format!("process-local-environment-v1:{}", content_digest(&config)?);
        Ok(ModuleInstance::Resource(Arc::new(ResourceHandle::new(
            identity,
            Arc::new(Environment {
                runtime: launch::RuntimeSource::Local(Arc::new(config)),
                loader: self.0.clone(),
            }),
        )?)))
    }
}

fn process_tool_schema() -> Value {
    let mut contract = nofy_agent_executors::config::contract_schema();
    if let Some(props) = contract
        .get_mut("properties")
        .and_then(Value::as_object_mut)
    {
        for bound in ["max_input_bytes", "max_output_bytes"] {
            if let Some(obj) = props.get_mut(bound).and_then(Value::as_object_mut) {
                obj.insert("maximum".into(), json!(8388608));
            }
        }
    }
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["contract", "entrypoint"],
        "properties": {
            "contract": contract,
            "entrypoint": {"type": "string", "minLength": 1, "maxLength": 256},
            "args": {"type": "array", "maxItems": 128, "items": {"type": "string", "maxLength": 4096}},
            "atomic_receipt_file": {"type": "string", "minLength": 1, "maxLength": 256},
            "scratch_files": {
                "type": "array",
                "maxItems": 16,
                "uniqueItems": true,
                "items": {"type": "string", "minLength": 1, "maxLength": 256}
            },
            "input": {"$ref": "#/$defs/binding"},
            "directories": {
                "type": "object",
                "maxProperties": 8,
                "propertyNames": {"pattern": "^[A-Z][A-Z0-9_]{0,31}$"},
                "additionalProperties": {"type": "string", "minLength": 1, "maxLength": 128}
            }
        },
        "$defs": {"binding": nofy_agent_executors::config::binding_schema()}
    })
}

impl ModuleFactory for ProcessToolFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        descriptor(
            "tool.process",
            ModuleKind::ToolPack,
            process_tool_schema(),
            [
                ("environment".into(), ModuleKind::Resource),
                ("artifact".into(), ModuleKind::Resource),
                ("sandbox".into(), ModuleKind::Resource),
            ]
            .into(),
        )
    }

    fn config_dependencies(
        &self,
        value: &Value,
    ) -> std::result::Result<BTreeMap<String, ModuleKind>, Error> {
        nofy_agent_runtime::settings::validate_json_value(&self.descriptor().config_schema, value)?;
        let config: ToolConfig = serde_json::from_value(value.clone()).map_err(error)?;
        config.directory_dependencies()
    }

    fn build(
        &self,
        value: &Value,
        deps: &BTreeMap<String, ModuleInstance>,
    ) -> std::result::Result<ModuleInstance, Error> {
        self.config_dependencies(value)?;
        let config: ToolConfig = serde_json::from_value(value.clone()).map_err(error)?;
        config.contract.validate()?;
        config.input.validate()?;
        nofy_agent_runtime::artifact::entry_path(&config.entrypoint)?;

        let resource = |slot: &str| -> std::result::Result<&Arc<ResourceHandle>, Error> {
            let Some(ModuleInstance::Resource(resource)) = deps.get(slot) else {
                return Err(error(format!("missing resource {slot}")));
            };
            Ok(resource)
        };
        let env = resource("environment")?
            .get::<Environment>()
            .ok_or_else(|| error("incompatible process environment"))?;
        let artifact = resource("artifact")?
            .get::<ArtifactBundle>()
            .ok_or_else(|| error("incompatible artifact resource"))?;
        if !artifact.files.contains_key(&config.entrypoint) {
            return Err(error("artifact entrypoint missing"));
        }
        let sandbox_cfg = resource("sandbox")?
            .get::<ProcessSandboxConfig>()
            .ok_or_else(|| error("process sandbox resource required"))?;
        sandbox_cfg.validate().map_err(error)?;

        let mut directories = BTreeMap::new();
        for (alias, slot) in &config.directories {
            let directory = resource(slot)?
                .get::<super::directories::Directory>()
                .ok_or_else(|| error("directory binding requires a directory resource"))?;
            directories.insert(alias.clone(), directory);
        }

        let mode = match sandbox_cfg.resolved_backend() {
            ResolvedBackend::SingleProcess => {
                if config.args.len() > 128
                    || config
                        .args
                        .iter()
                        .any(|s| s.len() > 4096 || s.contains('\0'))
                    || config.args.iter().map(String::len).sum::<usize>() > 65536
                {
                    return Err(error("process arguments exceed limits"));
                }
                if config.scratch_files.len() > 16 {
                    return Err(error("too many scratch files"));
                }
                for (index, slot) in config.scratch_files.iter().enumerate() {
                    nofy_agent_runtime::artifact::entry_path(slot)?;
                    if config
                        .scratch_files
                        .get(..index)
                        .unwrap_or(&[])
                        .iter()
                        .any(|other| {
                            slot == other
                                || slot.starts_with(&format!("{other}/"))
                                || other.starts_with(&format!("{slot}/"))
                        })
                    {
                        return Err(error("conflicting scratch file paths"));
                    }
                }
                for directory in directories.values() {
                    if directory.requires_tree() {
                        return Err(error(
                            "executable directory requires tree mode in resource.process_sandbox",
                        ));
                    }
                }
                ExecutionMode::SingleProcess(sandbox_cfg)
            }
            ResolvedBackend::Cgroup => {
                if !config.scratch_files.is_empty() {
                    return Err(error(
                        "scratch_files is only supported when resource.process_sandbox processes=single",
                    ));
                }
                let cgroup = sandbox_cfg
                    .cgroup_config()
                    .ok_or_else(|| error("cgroup backend requires explicit cgroup_root"))?;
                let launch = GuestLaunch::from_runtime(&env.runtime, &config).map_err(error)?;
                let mut sandbox = launch
                    .preflight(
                        &env.loader.private_root,
                        &env.runtime,
                        &artifact,
                        &directories,
                    )
                    .map_err(error)?;
                sandbox.apply_filesystem_mode(
                    sandbox_cfg.filesystem_mode,
                    &sandbox_cfg.writable_directories,
                );
                ExecutionMode::Cgroup {
                    config: cgroup,
                    launch,
                    sandbox,
                }
            }
            ResolvedBackend::Namespace => {
                if !config.scratch_files.is_empty() {
                    return Err(error(
                        "scratch_files is only supported when resource.process_sandbox processes=single",
                    ));
                }
                let limits = sandbox_cfg.namespace_limits();
                let launch = GuestLaunch::from_runtime(&env.runtime, &config).map_err(error)?;
                let sandbox = launch
                    .preflight(
                        &env.loader.private_root,
                        &env.runtime,
                        &artifact,
                        &directories,
                    )
                    .map_err(error)?;
                ExecutionMode::Namespace {
                    limits,
                    launch,
                    sandbox,
                }
            }
        };

        let confined_workspace =
            confined_workspace_boundary(&mode, &env.runtime, &directories, value, deps)?;
        let mut tools = nofy_agent_runtime::ToolCatalog::new();
        tools.insert(nofy_agent_runtime::ToolEntry {
            definition: nofy_tool::types::ToolDefinition::function(
                &config.contract.name,
                Some(&config.contract.description),
                config.contract.input_schema.clone(),
            ),
            dispatch: Arc::new(ProcessDispatch {
                config,
                env,
                artifact,
                directories,
                mode,
                confined_workspace,
            }),
        })?;
        Ok(ModuleInstance::ToolPack(tools))
    }
}

enum ExecutionMode {
    SingleProcess(Arc<ProcessSandboxConfig>),
    Cgroup {
        config: CgroupConfig,
        launch: GuestLaunch,
        sandbox: SandboxSpec,
    },
    Namespace {
        limits: NamespaceLimits,
        launch: GuestLaunch,
        sandbox: SandboxSpec,
    },
}

// A narrow native proof for a single workspace and the existing enforced
// namespace profile. It is not a grant by itself. Other process profiles
// retain all existing execution and approval behavior.
fn confined_workspace_boundary(
    mode: &ExecutionMode,
    runtime: &RuntimeSource,
    directories: &BTreeMap<String, Arc<super::directories::Directory>>,
    definition: &Value,
    deps: &BTreeMap<String, ModuleInstance>,
) -> std::result::Result<Option<nofy_tool::runtime::dispatch::ConfinedWorkspace>, Error> {
    let ExecutionMode::Namespace { limits, .. } = mode else {
        return Ok(None);
    };
    if limits.network_proxy.is_some()
        || limits.filesystem_mode != nofy_sandbox::FilesystemMode::WorkspaceWrite
        || limits.writable_directories.len() != 1
        || !limits.writable_directories.contains("WORKSPACE")
        || directories.len() != 1
    {
        return Ok(None);
    }
    let Some(workspace) = directories.get("WORKSPACE") else {
        return Ok(None);
    };
    if workspace.declaration().access == nofy_sandbox::DirectoryAccess::ReadOnly {
        return Ok(None);
    }
    // Only credential-free standard runtime profiles qualify for this
    // optional proof. General process profiles are not restricted.
    let eligible = match runtime {
        RuntimeSource::Locked(manifest) => manifest.env.is_empty(),
        RuntimeSource::Local(local) => {
            local
                .paths
                .iter()
                .all(|mount| nofy_sandbox::fs_util::standard_readonly_runtime_path(&mount.path))
                && nofy_sandbox::fs_util::standard_readonly_runtime_path(&local.executable)
                && nofy_sandbox::fs_util::standard_runtime_environment(&local.env)
        }
    };
    if !eligible {
        return Ok(None);
    }
    let mut resources = BTreeMap::new();
    for (slot, instance) in deps {
        let ModuleInstance::Resource(resource) = instance else {
            return Ok(None);
        };
        resources.insert(slot, resource.identity());
    }
    let identity = content_digest(&("native-confined-workspace-v1", definition, resources))?;
    let Some(path) = workspace.declaration().path.to_str() else {
        return Ok(None);
    };
    Ok(Some(nofy_tool::runtime::dispatch::ConfinedWorkspace {
        identity,
        workspace: path.to_owned(),
    }))
}

struct ProcessDispatch {
    config: ToolConfig,
    env: Arc<Environment>,
    artifact: Arc<ArtifactBundle>,
    directories: BTreeMap<String, Arc<super::directories::Directory>>,
    mode: ExecutionMode,
    confined_workspace: Option<nofy_tool::runtime::dispatch::ConfinedWorkspace>,
}

#[async_trait::async_trait]
impl ToolDispatch for ProcessDispatch {
    fn approval_effect(&self) -> nofy_tool::runtime::dispatch::ApprovalEffect {
        use nofy_tool::runtime::dispatch::ApprovalEffect;
        match self.config.contract.effect {
            EffectSemantics::ReadOnly => ApprovalEffect::ReadOnly,
            _ => ApprovalEffect::Unknown,
        }
    }

    fn confined_workspace(&self) -> Option<nofy_tool::runtime::dispatch::ConfinedWorkspace> {
        self.confined_workspace.clone()
    }

    async fn call(
        &self,
        id: nofy_tool::protocol::ToolId,
        args: Value,
        ctx: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        let confined = ctx.get::<nofy_tool::runtime::dispatch::AuthorizedConfinedWorkspace>();
        if let Some(required) = confined
            && self
                .confined_workspace
                .as_ref()
                .is_none_or(|proof| proof.identity != required.0)
        {
            return nofy_tool::runtime::terminal_only(Err(tool_error(
                "confined workspace authorization no longer matches the executor",
            )));
        }
        let cancel = ctx
            .get::<nofy_tool::runtime::Cancellation>()
            .map(|c| c.0.clone())
            .unwrap_or_default();
        let result = match &self.mode {
            ExecutionMode::SingleProcess(sandbox_cfg) => {
                self.call_single_process(id, args, cancel, sandbox_cfg)
                    .await
            }
            ExecutionMode::Cgroup {
                config,
                launch,
                sandbox,
            } => {
                self.call_tree(
                    id,
                    args,
                    ctx,
                    TreeBackend::Cgroup(config.clone()),
                    launch.clone(),
                    sandbox.clone(),
                )
                .await
            }
            ExecutionMode::Namespace {
                limits,
                launch,
                sandbox,
            } => {
                self.call_tree(
                    id,
                    args,
                    ctx,
                    TreeBackend::Namespace(limits.clone()),
                    launch.clone(),
                    sandbox.clone(),
                )
                .await
            }
        };
        nofy_tool::runtime::terminal_only(result)
    }
}

enum TreeBackend {
    Cgroup(CgroupConfig),
    Namespace(NamespaceLimits),
}

impl ProcessDispatch {
    fn validate_and_render_input(&self, args: &Value) -> std::result::Result<Vec<u8>, ToolError> {
        nofy_agent_runtime::settings::validate_json_value(&self.config.contract.input_schema, args)
            .map_err(|e| ToolError::custom("invalid_arguments", e.to_string()))?;
        let raw_len = serde_json::to_vec(args)
            .map_err(|_| ToolError::custom("invalid_arguments", "input is not JSON"))?
            .len();
        if raw_len > self.config.contract.max_input_bytes {
            return Err(ToolError::custom(
                "input_limit",
                "tool input exceeds configured byte limit",
            ));
        }
        let bytes = serde_json::to_vec(&self.config.input.render(args)?)
            .map_err(|_| ToolError::custom("invalid_arguments", "mapped input is not JSON"))?;
        if bytes.len() > self.config.contract.max_input_bytes {
            return Err(ToolError::custom(
                "input_limit",
                "mapped tool input exceeds configured byte limit",
            ));
        }
        Ok(bytes)
    }

    fn validate_output(&self, stdout: &[u8]) -> std::result::Result<Value, ToolError> {
        let value: Value =
            serde_json::from_slice(stdout).map_err(|_| tool_error("process stdout is not JSON"))?;
        let value = if let Some(pointer) = &self.config.contract.output_pointer {
            value
                .pointer(pointer)
                .cloned()
                .ok_or_else(|| ToolError::custom("output_mapping", "output pointer missing"))?
        } else {
            value
        };
        nofy_agent_runtime::settings::validate_json_value(
            &self.config.contract.output_schema,
            &value,
        )
        .map_err(|e| ToolError::custom("invalid_output", e.to_string()))?;
        Ok(value)
    }

    async fn call_single_process(
        &self,
        id: nofy_tool::protocol::ToolId,
        args: Value,
        cancel: tokio_util::sync::CancellationToken,
        sandbox_cfg: &ProcessSandboxConfig,
    ) -> std::result::Result<TypedToolOutput, ToolError> {
        let input_bytes = self.validate_and_render_input(&args)?;
        nofy_sandbox::admit_sandbox(sandbox_cfg).map_err(|err| {
            tool_error(format!("required process isolation is unavailable: {err}"))
        })?;

        let deadline =
            tokio::time::Instant::now() + Duration::from_millis(self.config.contract.timeout_ms);
        let loader = self.env.loader.clone();
        let artifact = self.artifact.clone();
        let runtime = self.env.runtime.clone();
        let slots = self.config.scratch_files.clone();
        let receipt_slot = self.config.atomic_receipt_file.clone();
        let directories = self.directories.clone();
        let fs_mode = sandbox_cfg.filesystem_mode;
        let writable_dirs = sandbox_cfg.writable_directories.clone();
        let cpu_seconds = sandbox_cfg
            .cpu_seconds
            .min(self.config.contract.timeout_ms.div_ceil(1000).clamp(1, 600) + 1);

        let prepare = async {
            let preparation = loader
                .preparation_work
                .clone()
                .acquire_owned()
                .await
                .map_err(tool_error)?;
            tokio::task::spawn_blocking(move || -> Result<_> {
                let _preparation = preparation;
                let cache_lease = loader.cache.shared()?;
                let mut launch = runtime.prepare(&loader)?;
                if launch
                    .env
                    .keys()
                    .any(|key| key.starts_with(super::directories::ENV_PREFIX))
                {
                    return Err(HostError::Invalid(
                        "runtime environment uses reserved directory prefix".into(),
                    ));
                }
                let mut grants = Vec::new();
                for (alias, directory) in directories {
                    let mut grant = directory.prepare()?;
                    let readonly = fs_mode == nofy_sandbox::FilesystemMode::ReadOnly
                        || (fs_mode == nofy_sandbox::FilesystemMode::WorkspaceWrite
                            && !writable_dirs.contains(&alias));
                    if readonly {
                        grant.access = super::directories::Access::ReadOnly;
                    }
                    launch.env.insert(
                        format!("{}{alias}", super::directories::ENV_PREFIX),
                        grant
                            .path
                            .to_str()
                            .ok_or_else(|| HostError::Invalid("non-UTF8 directory root".into()))?
                            .into(),
                    );
                    grants.push(grant);
                }
                if launch.env.contains_key(atomic_receipt::ENV) {
                    return Err(HostError::Invalid(
                        "runtime overrides host receipt binding".into(),
                    ));
                }
                if let Some(slot) = &receipt_slot {
                    launch.env.insert(atomic_receipt::ENV.into(), slot.clone());
                }
                if launch.env.len() > 32 {
                    return Err(HostError::Invalid(
                        "process environment exceeds binding limit".into(),
                    ));
                }
                let tree = loader.artifacts.materialize(&artifact)?;
                let scratch =
                    tempfile::tempdir_in(&loader.scratch).map_err(storage::unavailable)?;
                let mut scratch_files = Vec::new();
                for slot in slots {
                    let path = scratch.path().join(slot);
                    storage::directory(
                        path.parent()
                            .ok_or_else(|| HostError::Invalid("invalid scratch parent".into()))?,
                    )?;
                    storage::atomic(&path, b"", 0o600, false)?;
                    scratch_files.push(path);
                }
                let receipt = receipt_slot
                    .map(|slot| {
                        std::fs::OpenOptions::new()
                            .read(true)
                            .write(true)
                            .open(scratch.path().join(slot))
                    })
                    .transpose()
                    .map_err(storage::unavailable)?;
                let profile = nofy_sandbox::SingleProcessProfile {
                    scratch: scratch.path().into(),
                    scratch_files,
                    read_only: vec![tree.clone()],
                    runtime_roots: launch.runtime_roots.clone(),
                    local_paths: launch.local_paths.clone(),
                    directories: grants,
                    private_root: loader.private_root,
                    parent_pid: 1, // bound strictly to `nofy-proc-daemon` PID by daemon
                    cpu_seconds,
                    environment: launch.env.clone(),
                    cache_lease: Some(loader.cache.lease_path()),
                };
                if serde_json::to_string(&profile)
                    .map_err(storage::unavailable)?
                    .len()
                    > nofy_sandbox::types::MAX_BOOTSTRAP_WIRE_BYTES
                {
                    return Err(HostError::Invalid(
                        "isolation profile exceeds 64 KiB".into(),
                    ));
                }
                Ok((
                    lifecycle::CacheUse {
                        scratch,
                        _lease: cache_lease,
                    },
                    receipt,
                    profile,
                    tree,
                    launch,
                ))
            })
            .await
            .map_err(tool_error)?
            .map_err(tool_error)
        };

        let (hold, mut receipt, profile, entry, launch) = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(atomic_receipt::not_started()),
            _ = tokio::time::sleep_until(deadline) => {
                return Err(ToolError::custom("timeout", "process timed out"))
            }
            res = prepare => res?,
        };

        tokio::select! { biased;
            _ = cancel.cancelled() => return Err(atomic_receipt::not_started()),
            res = launch.program.verify() => res?,
        }
        if cancel.is_cancelled() {
            return Err(atomic_receipt::not_started());
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(ToolError::custom("timeout", "process timed out"));
        }

        let mut command_args = launch.args;
        command_args.push(
            entry
                .join(&self.config.entrypoint)
                .to_str()
                .ok_or_else(|| tool_error("non-UTF8 entrypoint"))?
                .into(),
        );
        command_args.extend(self.config.args.clone());

        let cwd = hold.scratch.path().to_path_buf();
        let worker_cancel = if receipt.is_some() {
            tokio_util::sync::CancellationToken::new()
        } else {
            cancel.clone()
        };
        let framed = self.env.loader.daemon.run_single_process(
            profile,
            launch.program.path().to_path_buf(),
            command_args,
            cwd,
            input_bytes,
            remaining,
            self.config.contract.max_output_bytes,
            MAX_STDERR_BYTES,
            worker_cancel.clone(),
        );
        tokio::pin!(framed);
        let exec = if let Some(file) = receipt.as_mut() {
            tokio::select! { biased;
                result = &mut framed => result,
                _ = cancel.cancelled() => {
                    // Only an already-held publication lock may drain. A worker still
                    // preparing or waiting for its workspace lock cannot start a write.
                    let initial = atomic_receipt::fence(file, self.config.contract.max_output_bytes);
                    let completed = if matches!(initial, atomic_receipt::Evidence::Busy) {
                        tokio::time::timeout(Duration::from_millis(750), &mut framed).await.ok()
                    } else {
                        None
                    };
                    worker_cancel.cancel();
                    match completed {
                        Some(result) => result,
                        None => framed.await,
                    }
                }
            }
        } else {
            framed.await
        };
        if !exec.as_ref().is_ok_and(|output| output.success())
            && let Some(file) = receipt.as_mut()
        {
            match atomic_receipt::fence(file, self.config.contract.max_output_bytes) {
                atomic_receipt::Evidence::Terminal(bytes) => {
                    return Ok(TypedToolOutput::from_value(
                        id,
                        self.validate_output(&bytes).map_err(|_| {
                            ToolError::custom(
                                "effect_unknown",
                                "Malformed file publication receipt",
                            )
                        })?,
                    ));
                }
                atomic_receipt::Evidence::Fenced if cancel.is_cancelled() => {
                    return Err(ToolError::custom(
                        "cancelled_before_publish",
                        "Cancelled before file publication",
                    )
                    .with_details(json!({"code": "cancelled_before_publish", "effect": "none"})));
                }
                atomic_receipt::Evidence::Fenced => {}
                _ => {
                    return Err(ToolError::custom(
                        "effect_unknown",
                        "File publication has no confirmed receipt",
                    ));
                }
            }
        }
        let exec = exec.map_err(|err| {
            let text = err.to_string();
            if text.contains("timed out") {
                ToolError::custom("timeout", text)
            } else if text.contains("cancelled") {
                ToolError::custom("cancelled", text)
            } else {
                tool_error(text)
            }
        })?;
        drop(hold);

        if !exec.success() {
            let redacted =
                nofy_sandbox::redact_secrets(&exec.stderr, exec.stderr_truncated, &launch.env);
            let message = if redacted.trim().is_empty() {
                "process exited unsuccessfully".to_string()
            } else {
                format!("process exited unsuccessfully: {}", redacted.trim())
            };
            return Err(
                ToolError::custom("process_exit", message).with_details(json!({
                    "code": "process_exit",
                    "exit_code": exec.exit_code,
                    "signal": exec.signal,
                    "stderr": redacted,
                    "stderr_truncated": exec.stderr_truncated,
                })),
            );
        }

        let value = self.validate_output(&exec.stdout)?;
        Ok(TypedToolOutput::from_value(id, value))
    }

    async fn call_tree(
        &self,
        id: nofy_tool::protocol::ToolId,
        args: Value,
        ctx: ToolCallContext,
        backend: TreeBackend,
        launch: GuestLaunch,
        mut sandbox: SandboxSpec,
    ) -> std::result::Result<TypedToolOutput, ToolError> {
        let bytes = self.validate_and_render_input(&args)?;
        let deadline =
            tokio::time::Instant::now() + Duration::from_millis(self.config.contract.timeout_ms);
        let loader = self.env.loader.clone();
        let artifact = self.artifact.clone();
        let runtime = self.env.runtime.clone();
        let requires_confined_runtime = ctx
            .get::<nofy_tool::runtime::dispatch::AuthorizedConfinedWorkspace>()
            .is_some();
        let cancel = ctx
            .get::<nofy_tool::runtime::Cancellation>()
            .map(|c| c.0.clone())
            .unwrap_or_default();
        let dirs = self.directories.clone();
        let prepare = async {
            let slot = loader
                .preparation_work
                .clone()
                .acquire_owned()
                .await
                .map_err(tool_error)?;
            tokio::task::spawn_blocking(move || -> Result<_> {
                let _slot = slot;
                let lease = loader.cache.shared()?;
                let helper = loader.helper()?;
                match (&runtime, &sandbox.runtime) {
                    (RuntimeSource::Locked(manifest), RuntimeSpec::Image { path, .. }) => {
                        let image = loader.images.materialize(
                            manifest,
                            loader
                                .cache
                                .quarantined_bytes(lifecycle::CacheKind::Image)?,
                        )?;
                        if image != *path {
                            return Err(HostError::Invalid(
                                "tree image cache layout changed".into(),
                            ));
                        }
                    }
                    (RuntimeSource::Local(config), RuntimeSpec::Local { .. }) => {
                        config.preflight(&loader.private_root)?;
                        if requires_confined_runtime {
                            for mount in &config.paths {
                                let path = mount
                                    .resolved(&loader.private_root)
                                    .map_err(map_sandbox_err)?;
                                if !nofy_sandbox::fs_util::standard_readonly_runtime_path(&path) {
                                    return Err(HostError::Invalid(
                                        "confined runtime dependency changed authority".into(),
                                    ));
                                }
                            }
                        }
                    }
                    _ => {
                        return Err(HostError::Invalid("tree environment kind changed".into()));
                    }
                }
                let artifact = loader.artifacts.materialize(&artifact)?;
                if artifact != sandbox.artifact {
                    return Err(HostError::Invalid("tree cache layout changed".into()));
                }
                let scratch = tree::launch::scratch(&loader.scratch)?;
                let root = scratch.path().join("root");
                std::fs::create_dir(&root).map_err(storage::unavailable)?;
                for directory in dirs.values() {
                    directory.prepare()?;
                }
                sandbox.root = root;
                sandbox.validate().map_err(map_sandbox_err)?;
                Ok((
                    helper,
                    sandbox,
                    lifecycle::CacheUse {
                        scratch,
                        _lease: lease,
                    },
                ))
            })
            .await
            .map_err(tool_error)?
            .map_err(tool_error)
        };

        let (helper, sandbox, hold) = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(tool_error("tree preparation cancelled")),
            _ = tokio::time::sleep_until(deadline) => {
                return Err(tool_error("tree preparation timed out"))
            }
            result = prepare => result?,
        };
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(tool_error("tree preparation timed out"));
        }

        let invocation = Invocation {
            program: launch.program,
            arguments: launch.arguments,
            environment: launch.environment,
            cwd: "/nofy/scratch".into(),
            input: bytes,
            timeout: remaining,
            output_limit: self.config.contract.max_output_bytes,
        };
        let output = match backend {
            TreeBackend::Cgroup(cgroup) => {
                self.env
                    .loader
                    .process_trees
                    .supervise_confined(cgroup, helper, invocation, cancel, hold, sandbox)
                    .await
            }
            TreeBackend::Namespace(limits) => {
                self.env
                    .loader
                    .process_trees
                    .supervise_namespace(invocation, sandbox, limits, cancel, hold)
                    .await
            }
        }
        .map_err(tool_error)?;

        if !output.success() {
            return Err(tool_error(format!(
                "tree process failed (code {:?}): {}",
                output.exit_code,
                String::from_utf8_lossy(&output.stderr)
                    .chars()
                    .take(1024)
                    .collect::<String>()
            )));
        }
        let value = self.validate_output(&output.stdout)?;
        Ok(TypedToolOutput::from_value(id, value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn confined_workspace_proof_matches_real_namespace_effects() {
        let profile = ProcessSandboxConfig {
            backend: nofy_sandbox::SandboxBackend::Namespace,
            filesystem_mode: nofy_sandbox::FilesystemMode::WorkspaceWrite,
            ..Default::default()
        };
        if let Err(err) = nofy_sandbox::admit_sandbox(&profile) {
            assert_ne!(
                std::env::var("NOFY_REQUIRE_SANDBOX").as_deref(),
                Ok("1"),
                "{err}"
            );
            nofy_test_support::capability::skip("namespace workspace", &err.to_string());
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let private = root.join("private");
        let workspace = root.join("workspace");
        let sibling = root.join("sibling");
        for directory in [&private, &workspace, &sibling] {
            std::fs::create_dir(directory).unwrap();
        }
        let sentinel = sibling.join("private.txt");
        std::fs::write(&sentinel, "fixture-only").unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let loader = Loader::open(&private).unwrap();
        loader
            .set_helper(&nofy_sandbox::locate_daemon_binary().unwrap())
            .unwrap();

        let system_root = PathBuf::from(std::path::MAIN_SEPARATOR_STR);
        let local = json!({
            "executable":system_root.join("usr/bin/python3"),"prefix_args":["-s","-B"],
            "env":{"PATH":"/usr/bin:/bin","LANG":"C.UTF-8","PYTHONDONTWRITEBYTECODE":"1"},
            "paths":[{"path":system_root.join("usr"),"execute":true},
                     {"path":system_root.join("lib"),"execute":true},
                     {"path":system_root.join("lib64"),"execute":true},
                     {"path":system_root.join("etc/ld.so.cache")}]
        });
        let environment = LocalEnvironmentFactory(loader.clone())
            .build(&local, &Default::default())
            .unwrap();
        let code = r#"import json, os, pathlib, socket, sys
args=json.load(sys.stdin)
workspace=pathlib.Path(os.environ['NOFY_DIRECTORY_WORKSPACE'])
(workspace/'result.txt').write_text('ok')
try:
 pathlib.Path(args['outside']).read_text()
 outside=True
except OSError:
 outside=False
try:
 with socket.create_connection(('127.0.0.1',args['port']),timeout=1):
  network=True
except OSError:
 network=False
print(json.dumps({'workspace':True,'outside':outside,'network':network}))
"#;
        let artifact = nofy_agent_runtime::artifact::ArtifactFactory
            .build(
                &json!({"bundle":{"schema_version":1,"files":{"main.py":code}}}),
                &Default::default(),
            )
            .unwrap();
        let sandbox = process_tree::Factory
            .build(
                &serde_json::to_value(&profile).unwrap(),
                &Default::default(),
            )
            .unwrap();
        let project = super::super::directories::Factory::new(private)
            .build(
                &json!({"path":workspace,"access":"read_write_execute"}),
                &Default::default(),
            )
            .unwrap();
        let definition = json!({"contract":{"name":"probe","timeout_ms":10000},"entrypoint":"main.py","directories":{"WORKSPACE":"workspace"}});
        let mut deps = BTreeMap::from([
            ("environment".into(), environment),
            ("artifact".into(), artifact),
            ("sandbox".into(), sandbox),
            ("workspace".into(), project),
        ]);
        let ModuleInstance::ToolPack(tools) = ProcessToolFactory.build(&definition, &deps).unwrap()
        else {
            panic!("tool pack")
        };
        let dispatch = tools.get("probe").unwrap().dispatch.clone();
        let proof = dispatch
            .confined_workspace()
            .expect("native contained workspace profile");
        assert_eq!(proof.workspace, workspace.to_str().unwrap());
        let payload = json!({"outside":sentinel,"port":port});
        let mut wrong = ToolCallContext::default();
        wrong.insert(nofy_tool::runtime::dispatch::AuthorizedConfinedWorkspace(
            "0".repeat(64),
        ));
        assert!(
            dispatch
                .call_terminal(
                    nofy_tool::protocol::ToolId::new("probe").unwrap(),
                    payload.clone(),
                    wrong
                )
                .await
                .is_err()
        );
        assert!(!workspace.join("result.txt").exists());
        let mut approved = ToolCallContext::default();
        approved.insert(nofy_tool::runtime::dispatch::AuthorizedConfinedWorkspace(
            proof.identity,
        ));
        let actual = dispatch
            .call_terminal(
                nofy_tool::protocol::ToolId::new("probe").unwrap(),
                payload,
                approved,
            )
            .await
            .unwrap();
        assert_eq!(
            actual.value,
            json!({"workspace":true,"outside":false,"network":false})
        );
        assert_eq!(
            std::fs::read_to_string(workspace.join("result.txt")).unwrap(),
            "ok"
        );
        assert_eq!(std::fs::read_to_string(sentinel).unwrap(), "fixture-only");

        // Additional environment authority is still executable under the
        // ordinary policy, but is ineligible for the scoped approval.
        let mut extra = local;
        extra["env"]["FIXTURE_ONLY_CREDENTIAL"] = json!("not-a-real-secret");
        deps.insert(
            "environment".into(),
            LocalEnvironmentFactory(loader)
                .build(&extra, &Default::default())
                .unwrap(),
        );
        let ModuleInstance::ToolPack(tools) = ProcessToolFactory.build(&definition, &deps).unwrap()
        else {
            panic!("tool pack")
        };
        assert!(
            tools
                .get("probe")
                .unwrap()
                .dispatch
                .confined_workspace()
                .is_none()
        );
    }

    #[tokio::test]
    async fn cancellation_while_waiting_for_preparation_does_not_start_blocking_work() {
        if !nofy_sandbox::supports_runtime_image_host() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let loader = Loader::open(dir.path()).unwrap();
        // Real ELF for a fast integrity check, never launched.
        loader.set_helper(Path::new("/usr/bin/true")).unwrap();
        let image = images::RuntimeImage::capture(
            serde_json::from_value(json!({
                "id": "queue",
                "executable": "bin/loader",
                "files": {"bin/loader": "/usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2"}
            }))
            .unwrap(),
        )
        .unwrap();
        let environment = LockedEnvironmentFactory(loader.clone())
            .build(&json!({"manifest": image.manifest}), &Default::default())
            .unwrap();
        let artifact = nofy_agent_runtime::artifact::ArtifactFactory
            .build(
                &json!({"bundle": {"schema_version": 1, "files": {"main.py": "print('{}')"}}}),
                &Default::default(),
            )
            .unwrap();
        let sandbox = process_tree::Factory
            .build(&json!({"processes": "single"}), &Default::default())
            .unwrap();
        let ModuleInstance::ToolPack(tools) = ProcessToolFactory
            .build(
                &json!({"contract": {"name": "compute", "timeout_ms": 5000}, "entrypoint": "main.py"}),
                &[
                    ("environment".into(), environment),
                    ("artifact".into(), artifact),
                    ("sandbox".into(), sandbox),
                ]
                .into(),
            )
            .unwrap()
        else {
            panic!("tool pack")
        };
        let held = loader
            .preparation_work
            .clone()
            .acquire_many_owned(2)
            .await
            .unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut context = ToolCallContext::default();
        context.insert(nofy_tool::runtime::Cancellation(cancel.clone()));
        let dispatch = tools.get("compute").unwrap().dispatch.clone();
        let mut pending = tokio::spawn(async move {
            dispatch
                .call_terminal(
                    nofy_tool::protocol::ToolId::new("compute").unwrap(),
                    json!({}),
                    context,
                )
                .await
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut pending)
                .await
                .is_err()
        );
        cancel.cancel();
        let error = tokio::time::timeout(Duration::from_secs(1), pending)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert_eq!(error.kind, nofy_tool::runtime::ToolErrorKind::Custom);
        assert_eq!(
            error
                .details
                .as_ref()
                .and_then(|details| details["code"].as_str()),
            Some("process_not_started")
        );
        assert_eq!(
            std::fs::read_dir(dir.path().join("loader/images/trees"))
                .unwrap()
                .count(),
            0
        );
        assert_eq!(
            std::fs::read_dir(dir.path().join("loader/artifacts/trees"))
                .unwrap()
                .count(),
            0
        );
        drop(held);
    }
}
