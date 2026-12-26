//! Standard independent Eval Host provider. The caller supplies a versioned
//! trusted blueprint, not a clone of the parent's compiled registry or stores.
pub mod config;
pub mod leaf_process;
use crate::ServerBuilder;
use leaf_process::LeafBoundary;
use nofy_agent_eval::{
    CaseEvidenceLocation, CaseHostLease, CaseHostProvider, CaseHostRequest, EvalError,
    NativeCaseBudgetCeiling, case_host::now_ms, verifier::PreparedWorkspace,
};
use nofy_agent_host::{
    KernelHost,
    auth::{Authorizer, Scope},
};
use nofy_agent_runtime::{
    governance::BudgetLimits,
    registry::{ModuleDefinition, ModuleRef, ModuleRegistry},
    system::{ProgramDefinition, SystemBundle, content_digest},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

/// Trusted setup code is fixture-local and idempotent across a crash before the
/// durable setup receipt. The revision must change when fixture/registry changes.
#[async_trait::async_trait]
pub trait CaseHostSetup: Send + Sync {
    fn identity(&self) -> &str;
    fn registry(&self) -> nofy_agent_host::Result<Option<ModuleRegistry>> {
        Ok(None)
    }
    fn evolution_profiles(&self) -> Vec<crate::extensions::EvolutionProfile> {
        Vec::new()
    }
    async fn seed(&self, _host: &KernelHost) -> nofy_agent_host::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndependentCaseBlueprint {
    pub pinned_module_digests: BTreeSet<String>,
    #[serde(default)]
    pub allow_prompt_changes: bool,
    /// Opt-in native per-case ceiling, part of the provider profile digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_budget_ceiling: Option<NativeCaseBudgetCeiling>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaf_process: Option<leaf_process::LeafProcessGrant>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structure: Option<nofy_protocol::StructuralBuildGrant>,
}

/// An operator-owned environment; processes require an explicit leaf grant.
/// All executable module definitions are exact pins except pure static prompts.
/// No parent credential authority or authoring registry is inherited.
pub struct IndependentCaseHostProvider {
    root: PathBuf,
    profile: String,
    blueprint: IndependentCaseBlueprint,
    setup: Arc<dyn CaseHostSetup>,
    child_profiles: Vec<crate::extensions::EvolutionProfile>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    evidence: CaseEvidenceLocation,
    deadline_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace: Option<WorkspaceBinding>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceBinding {
    receipt: String,
    path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EffectiveBinding {
    source: String,
    effective: String,
    profile: String,
    workspace: WorkspaceBinding,
}

fn workspace_binding(
    workspace: Option<&PreparedWorkspace>,
) -> nofy_agent_eval::Result<Option<WorkspaceBinding>> {
    workspace
        .map(|w| {
            Ok(WorkspaceBinding {
                receipt: w
                    .durable_identity()
                    .ok_or_else(|| EvalError::Invalid("case workspace is not durable".into()))?
                    .into(),
                path: w.root().into(),
            })
        })
        .transpose()
}

fn io_err(err: impl std::fmt::Display) -> EvalError {
    EvalError::Unavailable(format!("independent case state: {err}"))
}
fn digest_valid(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

impl IndependentCaseHostProvider {
    pub fn new(
        root: PathBuf,
        blueprint: IndependentCaseBlueprint,
        setup: Arc<dyn CaseHostSetup>,
    ) -> nofy_agent_eval::Result<Self> {
        if !root.is_absolute()
            || blueprint.pinned_module_digests.len() > 4096
            || blueprint
                .pinned_module_digests
                .iter()
                .any(|s| !digest_valid(s))
            || setup.identity().is_empty()
            || setup.identity().len() > 1024
        {
            return Err(EvalError::Invalid(
                "invalid independent case Host blueprint".into(),
            ));
        }
        if let Some(grant) = &blueprint.leaf_process {
            grant.validate()?;
        }
        if let Some(grant) = &blueprint.structure {
            grant.validate().map_err(EvalError::Invalid)?;
            if grant
                .available_module_digests
                .iter()
                .any(|pin| !blueprint.pinned_module_digests.contains(pin))
            {
                return Err(EvalError::Invalid(
                    "structured case available pins exceed the approved definition set".into(),
                ));
            }
        }
        let child_profiles = setup.evolution_profiles();
        if let Some(ceiling) = blueprint.native_budget_ceiling {
            ceiling.validate()?;
            if !child_profiles.is_empty() {
                return Err(EvalError::Invalid(
                    "native budget bounded cases cannot mount child evolution profiles".into(),
                ));
            }
        }
        if blueprint.leaf_process.is_some() && !child_profiles.is_empty() {
            return Err(EvalError::Invalid(
                "leaf process profiles cannot mount authoring evolution profiles".into(),
            ));
        }
        if child_profiles.iter().any(|p| p.case_host.is_some()) {
            return Err(EvalError::Invalid(
                "nested independent case Hosts are not enabled".into(),
            ));
        }
        let profile = content_digest(&(
            "nofy-independent-case-host/v1",
            &blueprint,
            setup.identity(),
            &child_profiles,
        ))?;
        Ok(Self {
            root,
            profile,
            blueprint,
            setup,
            child_profiles,
        })
    }
    pub fn profile(&self) -> &str {
        &self.profile
    }

    fn validate_bundle(&self, bundle: &SystemBundle) -> nofy_agent_eval::Result<()> {
        bundle.validate()?;
        if let Some(grant) = &self.blueprint.structure {
            crate::structure::validate_document(grant, &bundle.document)?;
        }
        let mut stack = bundle.document.modules.clone();
        for program in bundle.document.programs.values() {
            if let ProgramDefinition::Workflow { document, .. } = program {
                stack.extend(document.modules.iter().cloned());
            }
        }
        self.blueprint
            .validate_budget_floor(&stack, &bundle.document.required_governance)?;
        self.blueprint.validate_modules(stack)
    }
}

impl IndependentCaseBlueprint {
    /// Both dimensions must be present in one required connected native
    /// governance floor. Merely pinning an unused module does not meter a run.
    pub(crate) fn validate_budget_floor(
        &self,
        modules: &[ModuleDefinition],
        required: &[ModuleRef],
    ) -> nofy_agent_eval::Result<()> {
        let Some(ceiling) = self.native_budget_ceiling else {
            return Ok(());
        };
        let bounded = required.iter().any(|reference| {
            let Some(module) = modules.iter().find(|m| &m.reference == reference) else {
                return false;
            };
            // Frozen V1 and V2 are distinct implementations of the same
            // native floor. Keep their dependency pairings exact; a matching
            // name alone never proves that the ledger is connected.
            let ledger_factory = match module.factory.as_str() {
                "governance.budget" => "resource.budget",
                "governance.budget_window" => "resource.budget_window",
                _ => return false,
            };
            let Some(ledger) = module.dependencies.get("budget") else {
                return false;
            };
            if !modules
                .iter()
                .any(|m| &m.reference == ledger && m.factory == ledger_factory)
            {
                return false;
            }
            let Some(limits) = module.config.get("limits") else {
                return false;
            };
            let Ok(limits) = serde_json::from_value::<BudgetLimits>(limits.clone()) else {
                return false;
            };
            limits
                .max_model_calls
                .is_some_and(|n| n <= ceiling.max_model_calls)
                && limits
                    .max_total_tokens
                    .is_some_and(|n| n <= ceiling.max_total_tokens)
        });
        if !bounded {
            return Err(EvalError::Invalid(
                "independent case release lacks its required native budget ceiling".into(),
            ));
        }
        Ok(())
    }

    fn validate_modules(&self, stack: Vec<ModuleDefinition>) -> nofy_agent_eval::Result<()> {
        self.validate_modules_at(stack, None)
    }

    pub(crate) fn validate_modules_at(
        &self,
        mut stack: Vec<ModuleDefinition>,
        boundary: Option<&LeafBoundary>,
    ) -> nofy_agent_eval::Result<()> {
        let mut count = 0;
        while let Some(module) = stack.pop() {
            count += 1;
            if count > 4096 {
                return Err(EvalError::Invalid(
                    "independent case module traversal limit".into(),
                ));
            }
            let digest = content_digest(&module)?;
            if !(self.pinned_module_digests.contains(&digest)
                || (self.allow_prompt_changes && module.factory == "prompt.static"))
            {
                return Err(EvalError::Invalid(format!(
                    "ungranted case module: {}",
                    module.reference.id
                )));
            }
            let restricted = matches!(
                module.factory.as_str(),
                "resource.directory"
                    | "binding.cwd"
                    | "resource.scope_program"
                    | "resource.process_sandbox"
                    | "tool.process"
                    | "tool.dynamic_assembly"
                    | "resource.http"
                    | "hook.executor"
                    | "context.programmed"
            ) || module.factory.starts_with("resource.process_")
                || module.factory.starts_with("resource.mcp")
                || module.factory.starts_with("tool.http")
                || module.factory.starts_with("tool.mcp")
                || (module.factory == "resource.artifact" && module.config.get("bundle").is_none());
            if restricted
                && match &self.leaf_process {
                    Some(grant) => !grant.permits_effect(&module, boundary)?,
                    None => true,
                }
            {
                return Err(EvalError::Invalid("independent case Host does not grant workspace/process/dynamic assembly resources".into()));
            }
            if module.factory == "tool.kernel_sdk" {
                if self.native_budget_ceiling.is_some() {
                    return Err(EvalError::Invalid("native budget bounded cases cannot mount kernel SDK authoring or nested eval".into()));
                }
                if self.leaf_process.is_some() || self.structure.is_some() {
                    return Err(EvalError::Invalid(
                        "leaf process authority does not grant kernel SDK authoring".into(),
                    ));
                }
                let config: crate::extensions::kernel_sdk::KernelSdkConfig =
                    serde_json::from_value(module.config.clone()).map_err(io_err)?;
                // An authoring-enabled candidate must have explicit scoped targets;
                // those targets cannot introduce a new capability beyond this blueprint.
                let writes = config.allow_operations.iter().any(|op| {
                    op.starts_with("project.")
                        || op.starts_with("release.")
                        || op.starts_with("eval.")
                        || op.starts_with("gate.")
                });
                if (writes && config.build_targets.is_empty())
                    || config
                        .allow_operations
                        .iter()
                        .any(|op| op.starts_with("package."))
                    || config.build_targets.iter().any(|target| {
                        target
                            .pinned_module_digests
                            .iter()
                            .chain(
                                target
                                    .structure
                                    .iter()
                                    .flat_map(|g| g.available_module_digests.iter()),
                            )
                            .any(|pin| !self.pinned_module_digests.contains(pin))
                            || target
                                .mutable_factories
                                .iter()
                                .any(|name| name != "prompt.static" || !self.allow_prompt_changes)
                    })
                {
                    return Err(EvalError::Invalid(
                        "independent case SDK capability exceeds fixture grant".into(),
                    ));
                }
            }
            if module.factory == "resource.workflow" {
                let children = module
                    .config
                    .get("document")
                    .and_then(|v| v.get("modules"))
                    .cloned()
                    .ok_or_else(|| EvalError::Invalid("missing case workflow modules".into()))?;
                stack.extend(
                    serde_json::from_value::<Vec<ModuleDefinition>>(children).map_err(io_err)?,
                );
            }
        }
        Ok(())
    }
}

/// Revalidate every program admitted inside a case Host, including programs
/// built by the optimizer and later evaluated by its fixture-local EvalEngine.
pub(crate) struct CaseAuthorityAdmission(
    pub IndependentCaseBlueprint,
    pub Option<LeafBoundary>,
    std::sync::OnceLock<nofy_agent_runtime::runtime_contract::RuntimeHandle>,
);
#[async_trait::async_trait]
impl nofy_agent_host::extension::HostExtension for CaseAuthorityAdmission {
    fn name(&self) -> &'static str {
        "independent_case_authority"
    }
    fn register_factories(
        &self,
        ctx: &nofy_agent_host::extension::BootstrapContext,
        _registry: &mut nofy_agent_runtime::registry::ModuleRegistry,
    ) -> nofy_agent_host::Result<()> {
        self.2.set(ctx.runtime().clone()).map_err(|_| {
            nofy_agent_host::HostError::Invalid("case runtime authority was attached twice".into())
        })
    }
    async fn admit(
        &self,
        target: nofy_agent_host::extension::AdmissionTarget<'_>,
    ) -> nofy_agent_host::Result<Option<nofy_agent_host::extension::AdmissionLease>> {
        use nofy_agent_host::extension::AdmissionTarget;
        use nofy_agent_runtime::program::ProgramSnapshot;
        if let AdmissionTarget::Program(program) = target {
            let (modules, governance) = match &program.snapshot.program {
                ProgramSnapshot::Agent { snapshot } => {
                    (&snapshot.modules, &snapshot.required_governance)
                }
                ProgramSnapshot::Tool { snapshot, .. } => {
                    (&snapshot.modules, &snapshot.required_governance)
                }
                ProgramSnapshot::Event { snapshot } => {
                    (&snapshot.modules, &snapshot.host.required_governance)
                }
                ProgramSnapshot::Workflow { snapshot, .. } => {
                    (&snapshot.modules, &snapshot.required_governance)
                }
            };
            let mut definitions: Vec<_> = modules.iter().map(|m| m.definition.clone()).collect();
            match &program.snapshot.program {
                ProgramSnapshot::Workflow { snapshot, .. } => {
                    definitions.extend(snapshot.document.modules.iter().cloned())
                }
                ProgramSnapshot::Event { snapshot } => {
                    definitions.extend(snapshot.host.modules.iter().map(|m| m.definition.clone()))
                }
                _ => {}
            }
            self.0
                .validate_budget_floor(&definitions, governance)
                .map_err(EvalError::into_host_error)?;
            self.0
                .validate_modules_at(definitions, self.1.as_ref())
                .map_err(EvalError::into_host_error)?;
            if let Some(ceiling) = self.0.native_budget_ceiling {
                let authority = self.2.get().ok_or_else(|| {
                    nofy_agent_host::HostError::Invalid(
                        "independent case runtime authority missing".into(),
                    )
                })?;
                program
                    .prove_required_native_budget(
                        authority,
                        ceiling.max_model_calls,
                        ceiling.max_total_tokens,
                    )
                    .map_err(|error| nofy_agent_host::HostError::Invalid(error.to_string()))?;
            }
        }
        Ok(None)
    }
}

fn read_receipt<T: serde::de::DeserializeOwned>(path: &Path) -> nofy_agent_eval::Result<Option<T>> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_err(e)),
    };
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err(EvalError::Invalid(
            "case state receipt must be a regular file".into(),
        ));
    }
    let file =
        nofy_fs::path::open_no_follow_nonblocking(std::fs::OpenOptions::new().read(true), path)
            .map_err(io_err)?;
    nofy_fs::private::verify_private_open_file(&file, path).map_err(io_err)?;
    let mut bytes = Vec::new();
    file.take(64 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(io_err)?;
    if bytes.len() > 64 * 1024 {
        return Err(EvalError::Invalid(
            "case state receipt exceeds bound".into(),
        ));
    }
    serde_json::from_slice(&bytes).map(Some).map_err(io_err)
}

fn write_receipt(path: &Path, value: &impl Serialize) -> nofy_agent_eval::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| EvalError::Invalid("case receipt path".into()))?;
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(io_err)?;
    serde_json::to_writer(&mut file, value).map_err(io_err)?;
    file.flush().map_err(io_err)?;
    file.as_file().sync_all().map_err(io_err)?;
    nofy_fs::durable::persist_new_file(file, path).map_err(io_err)?;
    nofy_fs::durable::sync_directory(dir).map_err(io_err)
}

#[async_trait::async_trait]
impl CaseHostProvider for IndependentCaseHostProvider {
    fn validate_profile(&self, profile: &str) -> nofy_agent_eval::Result<()> {
        if profile != self.profile {
            return Err(EvalError::Invalid(
                "independent case Host profile is not installed".into(),
            ));
        }
        Ok(())
    }
    async fn abandon_retained(
        &self,
        request: nofy_agent_eval::case_host::finalization::RetainedCaseAbandonment,
    ) -> nofy_agent_eval::Result<nofy_agent_runtime::runtime_contract::Abandonment> {
        let evidence = &request.admission.evidence;
        self.validate_profile(&evidence.profile)?;
        if !digest_valid(&evidence.authority)
            || request.binding.run_id != evidence.run_id()
            || request.binding.thread_id != evidence.thread_id()
            || request.binding.effective_release != request.admission.effective_release
            || request.action.run_id != evidence.run_id()
        {
            return Err(EvalError::Conflict(
                "retained case request binding changed".into(),
            ));
        }
        let root = self.root.clone();
        let expected = request.admission.clone();
        let leaf = self.blueprint.leaf_process.is_some();
        let (host_root, _case_guard) =
            tokio::task::spawn_blocking(move || -> nofy_agent_eval::Result<_> {
                let root_guard = nofy_fs::private::verify_private_dir(&root).map_err(io_err)?;
                let root = std::fs::canonicalize(root).map_err(io_err)?;
                let path = root.join(&expected.evidence.authority);
                let case_guard = nofy_fs::private::verify_private_dir(&path).map_err(io_err)?;
                let lock_path = path.join("case.lock");
                let lock = nofy_fs::path::open_no_follow(
                    std::fs::OpenOptions::new().read(true).write(true),
                    &lock_path,
                )
                .map_err(io_err)?;
                nofy_fs::private::verify_private_open_file(&lock, &lock_path).map_err(io_err)?;
                fs2::FileExt::try_lock_exclusive(&lock).map_err(io_err)?;
                let manifest = read_receipt::<Manifest>(&path.join("case.json"))?
                    .ok_or_else(|| EvalError::Conflict("retained case manifest missing".into()))?;
                let workspace =
                    expected
                        .workspace
                        .as_ref()
                        .map(|(path, receipt)| WorkspaceBinding {
                            path: path.clone(),
                            receipt: receipt.clone(),
                        });
                if manifest.evidence != expected.evidence
                    || manifest.deadline_unix_ms != expected.deadline_unix_ms
                    || manifest.workspace != workspace
                    || read_receipt::<String>(&path.join("seeded.json"))?.as_deref()
                        != Some(expected.evidence.profile.as_str())
                {
                    return Err(EvalError::Conflict(
                        "retained case manifest/setup identity changed".into(),
                    ));
                }
                let effective = read_receipt::<EffectiveBinding>(&path.join("effective.json"))?;
                match (leaf, effective) {
                    (true, Some(effective))
                        if effective.source == expected.evidence.release
                            && effective.effective == expected.effective_release
                            && effective.profile == expected.evidence.profile
                            && workspace.as_ref() == Some(&effective.workspace) => {}
                    (false, None) if expected.effective_release == expected.evidence.release => {}
                    _ => {
                        return Err(EvalError::Conflict(
                            "retained effective release binding changed".into(),
                        ));
                    }
                }
                let host_root = path.join("host");
                let host_guard =
                    nofy_fs::private::verify_private_dir(&host_root).map_err(io_err)?;
                Ok((host_root, (root_guard, case_guard, host_guard, lock)))
            })
            .await
            .map_err(io_err)??;
        // Never call setup.registry(), seed, ordinary CaseHostProvider::open,
        // or ServerBuilder here. They may load capabilities or recover and
        // cancel process sessions. Only the exact native command is admitted.
        let admin =
            nofy_agent_host::retained_admin::RetainedRuntimeAdmin::open_existing(&host_root)
                .await?;
        let result = admin
            .abandon_exact(&request.binding, request.action)
            .await?;
        Ok(result)
    }
    fn native_budget_ceiling(&self) -> Option<NativeCaseBudgetCeiling> {
        self.blueprint.native_budget_ceiling
    }

    fn validate_budgeted_bundle(&self, bundle: &SystemBundle) -> nofy_agent_eval::Result<()> {
        if self.blueprint.native_budget_ceiling.is_none() {
            return Err(EvalError::Invalid(
                "independent case provider has no native budget ceiling".into(),
            ));
        }
        self.validate_bundle(bundle)
    }

    async fn open(&self, request: CaseHostRequest) -> nofy_agent_eval::Result<CaseHostLease> {
        if self.blueprint.leaf_process.is_some() {
            if request.workspace().is_none() || request.protected_parent_root().is_none() {
                return Err(EvalError::Invalid(
                    "leaf process case requires retained fixture and protected parent root".into(),
                ));
            }
            if !nofy_sandbox::platform_supported() {
                return Err(EvalError::IsolationUnavailable(
                    "leaf process sandbox requires Linux isolation".into(),
                ));
            }
        }
        self.validate_profile(&request.evidence().profile)?;
        self.validate_bundle(request.bundle())?;
        if request.evidence().release != request.bundle().digest
            || !digest_valid(&request.evidence().authority)
        {
            return Err(EvalError::Invalid(
                "independent case authority identity mismatch".into(),
            ));
        }
        let root = self.root.clone();
        let evidence = request.evidence().clone();
        let timeout = request.timeout_ms();
        let fixture = request.workspace().cloned();
        let protected_parent = request.protected_parent_root().map(Path::to_path_buf);
        let expected_admission = request.expected_admission().cloned();
        let require_retained = expected_admission.is_some();
        let (path, manifest, guard, workspace) =
            tokio::task::spawn_blocking(move || -> nofy_agent_eval::Result<_> {
                let root_guard = if require_retained {
                    nofy_fs::private::verify_private_dir(&root).map_err(|e| EvalError::Conflict(format!("retained case root missing or untrusted: {e}")))?
                } else { nofy_fs::private::ensure_private_dir(&root).map_err(io_err)? };
                let root = std::fs::canonicalize(root).map_err(io_err)?;
                let path = root.join(&evidence.authority);
                let case_guard = if require_retained {
                    nofy_fs::private::verify_private_dir(&path).map_err(|e| EvalError::Conflict(format!("retained case authority missing or untrusted: {e}")))?
                } else { nofy_fs::private::ensure_private_dir(&path).map_err(io_err)? };
                nofy_fs::durable::sync_directory(&root).map_err(io_err)?;
                let lock = nofy_fs::private::open_private_lock_file(&path.join("case.lock"))
                    .map_err(io_err)?;
                fs2::FileExt::try_lock_exclusive(&lock).map_err(io_err)?;
                let manifest_path = path.join("case.json");
                let (manifest, workspace) = if let Some(manifest) = read_receipt::<Manifest>(&manifest_path)? {
                    if manifest.evidence != evidence {
                        return Err(EvalError::Invalid(
                            "case Host manifest identity conflict".into(),
                        ));
                    }
                    let workspace = fixture
                        .as_ref()
                        .map(|f| PreparedWorkspace::reopen_durable(f, &path))
                        .transpose()?;
                    if manifest.workspace != workspace_binding(workspace.as_ref())? {
                        return Err(EvalError::Conflict(
                            "case Host workspace binding changed".into(),
                        ));
                    }
                    (manifest, workspace)
                } else {
                    // No workspace or run may be admitted before this immutable
                    // binding is committed. A lost manifest is not a fresh case.
                    if require_retained || !matches!(std::fs::symlink_metadata(path.join("host")), Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
                        return Err(EvalError::Conflict("case Host manifest missing".into()));
                    }
                    let deadline_unix_ms = now_ms().saturating_add(timeout);
                    let workspace = fixture
                        .as_ref()
                        .map(|f| PreparedWorkspace::materialize_durable(f, &path))
                        .transpose()?;
                    let manifest = Manifest {
                        evidence,
                        deadline_unix_ms,
                        workspace: workspace_binding(workspace.as_ref())?,
                    };
                    write_receipt(&manifest_path, &manifest)?;
                    (manifest, workspace)
                };
                Ok((path, manifest, (root_guard, case_guard, lock), workspace))
            })
            .await
            .map_err(io_err)??;

        if require_retained {
            nofy_fs::private::verify_private_dir(&path.join("host")).map_err(|e| {
                EvalError::Conflict(format!("retained case Host missing or untrusted: {e}"))
            })?;
        }
        let source = request.into_bundle();
        let boundary = if self.blueprint.leaf_process.is_some() {
            let workspace = workspace
                .as_ref()
                .ok_or_else(|| EvalError::Invalid("leaf workspace missing".into()))?;
            let parent = protected_parent
                .ok_or_else(|| EvalError::Invalid("leaf protected parent missing".into()))?;
            let parent = std::fs::canonicalize(parent).map_err(io_err)?;
            let case_root = path
                .parent()
                .ok_or_else(|| EvalError::Invalid("leaf case root missing".into()))?
                .to_path_buf();
            Some(LeafBoundary {
                workspace: workspace.root().to_path_buf(),
                protected_roots: vec![parent, case_root],
            })
        } else {
            None
        };
        let (derived, executable_policy) = if let Some(boundary) = &boundary {
            let (document, policy) = leaf_process::derive(&source, &self.blueprint, boundary)?;
            (Some(document), policy)
        } else {
            (None, self.blueprint.clone())
        };

        // No listener and no credential provider; no parent-scoped authorizer.
        // The random setup key is never handed to the candidate.
        let auth = Authorizer::new(vec![(
            format!("case-{}", uuid::Uuid::new_v4().simple()),
            BTreeSet::from([Scope::Read]),
        )])?;
        let mut builder = ServerBuilder::new(path.join("host"), auth)
            .with_session_titles(false)
            .with_evolution_profiles(self.child_profiles.clone())
            .with_case_authority_admission(CaseAuthorityAdmission(
                executable_policy.clone(),
                boundary.clone(),
                std::sync::OnceLock::new(),
            ));
        if let Some(grant) = &self.blueprint.leaf_process {
            builder = builder.with_loader_helper(grant.helper_path.clone());
        }
        if let Some(registry) = self.setup.registry()? {
            builder = builder.with_registry(registry);
        }
        let host = builder.build().await?;
        if let Some(grant) = &self.blueprint.leaf_process
            && host.loader().daemon.helper_digest() != Some(grant.helper_digest.as_str())
        {
            return Err(EvalError::Conflict(
                "leaf sandbox helper content identity changed".into(),
            ));
        }
        let effective = if let (Some(document), Some(boundary)) = (derived, boundary.as_ref()) {
            let bundle = host.control().prepare_async(document).await?.bundle;
            leaf_process::verify_rebound_lock(&source, &bundle, &executable_policy, boundary)?;
            let binding = EffectiveBinding {
                source: source.digest.clone(),
                effective: bundle.digest.clone(),
                workspace: manifest
                    .workspace
                    .clone()
                    .ok_or_else(|| EvalError::Invalid("leaf workspace manifest missing".into()))?,
                profile: self.profile.clone(),
            };
            let receipt_path = path.join("effective.json");
            let read_path = receipt_path.clone();
            let receipt =
                tokio::task::spawn_blocking(move || read_receipt::<EffectiveBinding>(&read_path))
                    .await
                    .map_err(io_err)??;
            if let Some(receipt) = receipt {
                if receipt != binding {
                    return Err(EvalError::Conflict(
                        "leaf effective release binding changed".into(),
                    ));
                }
            } else {
                if require_retained
                    || host
                        .control()
                        .inspect()
                        .await?
                        .is_some_and(|v| !v.data.publications.is_empty())
                {
                    return Err(EvalError::Conflict(
                        "leaf effective binding missing after publication".into(),
                    ));
                }
                tokio::task::spawn_blocking(move || write_receipt(&receipt_path, &binding))
                    .await
                    .map_err(io_err)??;
            }
            Some(bundle)
        } else {
            None
        };
        if let Some(expected) = expected_admission {
            let actual = nofy_agent_eval::case_host::admission_intent::CaseAdmissionIntent::bound(
                manifest.evidence.clone(),
                effective.as_ref().unwrap_or(&source).digest.clone(),
                manifest.deadline_unix_ms,
                workspace.as_ref(),
            )?;
            if expected != actual {
                return Err(EvalError::Conflict(
                    "retained case does not match parent admission intent".into(),
                ));
            }
        }
        let setup_receipt = path.join("seeded.json");
        let seed_receipt_path = setup_receipt.clone();
        let seed_receipt =
            tokio::task::spawn_blocking(move || read_receipt::<String>(&seed_receipt_path))
                .await
                .map_err(io_err)??;
        if let Some(receipt) = seed_receipt {
            if receipt != self.profile {
                return Err(EvalError::Invalid("case seed identity changed".into()));
            }
        } else {
            if require_retained {
                return Err(EvalError::Conflict(
                    "retained case setup receipt missing".into(),
                ));
            }
            self.setup.seed(&host).await?;
            let receipt = self.profile.clone();
            tokio::task::spawn_blocking(move || write_receipt(&setup_receipt, &receipt))
                .await
                .map_err(io_err)??;
        }
        // Import exact bundle through the ordinary child ControlPlane. Restoring
        // it against child registry is mandatory; there is no parent fallback.
        host.control()
            .import(effective.as_ref().unwrap_or(&source).clone())
            .await?;
        let child_root = host.state_dir().to_path_buf();
        let child_eval =
            tokio::task::spawn_blocking(move || nofy_agent_eval::EvalStore::open(&child_root))
                .await
                .map_err(io_err)??;
        CaseHostLease::start_bound(
            host,
            manifest.evidence,
            manifest.deadline_unix_ms,
            child_eval,
            Box::new(guard),
            workspace,
            effective,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn budget_floor_requires_both_caps_on_a_required_native_connected_module() {
        let reference = |id| ModuleRef::new(id, "1");
        let ledger: ModuleDefinition = serde_json::from_value(json!({
            "reference":reference("ledger"),"factory":"resource.budget","config":{}
        }))
        .unwrap();
        let quota: ModuleDefinition = serde_json::from_value(json!({
            "reference":reference("quota"),"factory":"governance.budget",
            "config":{"limits":{"max_model_calls":4,"max_total_tokens":20000}},
            "dependencies":{"budget":reference("ledger")}
        }))
        .unwrap();
        let policy = IndependentCaseBlueprint {
            pinned_module_digests: BTreeSet::new(),
            allow_prompt_changes: false,
            native_budget_ceiling: Some(NativeCaseBudgetCeiling {
                max_model_calls: 4,
                max_total_tokens: 20000,
            }),
            leaf_process: None,
            structure: None,
        };
        let floor = [reference("quota")];
        assert!(
            policy
                .validate_budget_floor(&[quota.clone(), ledger.clone()], &floor)
                .is_ok()
        );
        assert!(
            policy
                .validate_budget_floor(&[quota.clone(), ledger.clone()], &[])
                .is_err()
        );
        assert!(
            policy
                .validate_budget_floor(std::slice::from_ref(&quota), &floor)
                .is_err()
        );
        for limits in [
            json!({"max_model_calls":5,"max_total_tokens":20000}),
            json!({"max_model_calls":4,"max_total_tokens":20001}),
            json!({"max_model_calls":4}),
            json!({"max_total_tokens":20000}),
        ] {
            let mut unsafe_quota = quota.clone();
            unsafe_quota.config = json!({"limits":limits});
            assert!(
                policy
                    .validate_budget_floor(&[unsafe_quota, ledger.clone()], &floor)
                    .is_err()
            );
        }
        let mut window_quota = quota.clone();
        window_quota.factory = "governance.budget_window".into();
        let mut window_ledger = ledger.clone();
        window_ledger.factory = "resource.budget_window".into();
        assert!(
            policy
                .validate_budget_floor(&[window_quota.clone(), window_ledger.clone()], &floor)
                .is_ok()
        );
        assert!(
            policy
                .validate_budget_floor(&[window_quota.clone(), window_ledger.clone()], &[])
                .is_err()
        );
        assert!(
            policy
                .validate_budget_floor(&[window_quota.clone(), ledger.clone()], &floor)
                .is_err()
        );
        assert!(
            policy
                .validate_budget_floor(&[quota.clone(), window_ledger.clone()], &floor)
                .is_err()
        );
        window_quota.config = json!({"limits":{"max_model_calls":5,"max_total_tokens":20000}});
        assert!(
            policy
                .validate_budget_floor(&[window_quota, window_ledger], &floor)
                .is_err()
        );
        let mut not_native = ledger.clone();
        not_native.factory = "resource.custom".into();
        assert!(
            policy
                .validate_budget_floor(&[quota, not_native], &floor)
                .is_err()
        );
    }

    #[test]
    fn exact_pins_do_not_override_the_case_authority_effect_boundary() {
        let module = |factory: &str, config: serde_json::Value| -> ModuleDefinition {
            serde_json::from_value(json!({"reference":{"id":"fixture","version":"1"},
                "factory":factory,"config":config}))
            .unwrap()
        };
        let direct = module(
            "resource.directory",
            json!({"path":"other-authority","access":"read_write"}),
        );
        let source = module(
            "resource.artifact",
            json!({"bundle":{"schema_version":1,"files":{"main.rhai":"42"}}}),
        );
        let external = module("resource.artifact", json!({"digest":"a".repeat(64)}));
        let policy = IndependentCaseBlueprint {
            pinned_module_digests: [&direct, &source, &external]
                .into_iter()
                .map(|module| content_digest(module).unwrap())
                .collect(),
            allow_prompt_changes: false,
            native_budget_ceiling: None,
            leaf_process: None,
            structure: None,
        };
        assert!(policy.validate_modules(vec![direct]).is_err());
        assert!(policy.validate_modules(vec![external]).is_err());
        assert!(policy.validate_modules(vec![source]).is_ok());
    }

    #[test]
    fn leaf_grant_never_admits_parent_paths_or_other_effects_even_when_pinned() {
        let d = tempfile::tempdir().unwrap();
        let protected = d.path().canonicalize().unwrap();
        let workspace = protected.join("workspace");
        let source_path = protected.join("original");
        let module = |factory: &str, config: serde_json::Value| -> ModuleDefinition {
            serde_json::from_value(json!({"reference":{"id":factory,"version":"1"},
                "factory":factory,"config":config}))
            .unwrap()
        };
        let original = module(
            "resource.directory",
            json!({"path":source_path,"access":"read_write"}),
        );
        let effective = module(
            "resource.directory",
            json!({"path":workspace,"access":"read_write"}),
        );
        let sdk = module("tool.kernel_sdk", json!({}));
        let tree = module("resource.process_sandbox", json!({"processes":"tree"}));
        let single = module("resource.process_sandbox", json!({"processes":"single"}));
        let runtime = module(
            "resource.process_local",
            json!({"executable":protected.join("python"),"paths":[{"path":protected,"execute":true}]}),
        );
        let policy = IndependentCaseBlueprint {
            pinned_module_digests: [&original, &effective, &sdk, &tree, &single, &runtime]
                .into_iter()
                .map(|m| content_digest(m).unwrap())
                .collect(),
            allow_prompt_changes: false,
            native_budget_ceiling: None,
            structure: None,
            leaf_process: Some(leaf_process::LeafProcessGrant {
                helper_path: protected.join("helper"),
                helper_digest: "a".repeat(64),
                runtime_mounts: vec![leaf_process::RuntimeMountGrant {
                    path: protected.clone(),
                    canonical_path: protected.clone(),
                    execute: true,
                }],
            }),
        };
        let boundary = LeafBoundary {
            workspace,
            protected_roots: vec![protected],
        };
        assert!(policy.validate_modules(vec![original.clone()]).is_ok());
        assert!(
            policy
                .validate_modules_at(vec![original], Some(&boundary))
                .is_err()
        );
        assert!(
            policy
                .validate_modules_at(vec![effective], Some(&boundary))
                .is_ok()
        );
        assert!(
            policy
                .validate_modules_at(vec![sdk], Some(&boundary))
                .is_err()
        );
        assert!(
            policy
                .validate_modules_at(vec![tree], Some(&boundary))
                .is_err()
        );
        assert!(
            policy
                .validate_modules_at(vec![single], Some(&boundary))
                .is_ok()
        );
        assert!(
            policy
                .validate_modules_at(vec![runtime], Some(&boundary))
                .is_err()
        );
    }
}
