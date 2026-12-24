//! Operator opt-in confined leaf-process authority. The source bundle is
//! inspected without building filesystem-bearing definitions. Only the
//! case-specific derived definitions can cross the admission hook.
use super::{IndependentCaseBlueprint, digest_valid, io_err};
use nofy_agent_eval::{EvalError, Result, engine::rebind_document_workspace};
use nofy_agent_runtime::{
    registry::{ModuleDefinition, ModuleRef},
    system::{ProgramDefinition, SystemBundle, SystemDocument, content_digest},
};
use nofy_sandbox::{
    DirectoryAccess, DirectoryGrant, LocalMount, ProcessSandboxConfig, ResolvedBackend,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeafProcessGrant {
    pub helper_path: PathBuf,
    pub helper_digest: String,
    /// Exact operator-declared native runtime mounts and canonical identities.
    /// Native runtime contents are operator-managed, not an immutable image.
    pub runtime_mounts: Vec<RuntimeMountGrant>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeMountGrant {
    pub path: PathBuf,
    pub canonical_path: PathBuf,
    #[serde(default)]
    pub execute: bool,
}

#[derive(Clone)]
pub(crate) struct LeafBoundary {
    pub workspace: PathBuf,
    pub protected_roots: Vec<PathBuf>,
}

impl LeafProcessGrant {
    pub(crate) fn validate(&self) -> Result<()> {
        let mut paths = BTreeSet::new();
        if !self.helper_path.is_absolute()
            || !digest_valid(&self.helper_digest)
            || self.runtime_mounts.is_empty()
            || self.runtime_mounts.len() > 32
            || self.runtime_mounts.iter().any(|m| {
                !m.path.is_absolute()
                    || !m.canonical_path.is_absolute()
                    || m.path.parent().is_none()
                    || m.canonical_path.parent().is_none()
                    || !paths.insert(&m.path)
            })
        {
            return Err(EvalError::Invalid(
                "invalid leaf process runtime grant".into(),
            ));
        }
        Ok(())
    }

    /// The exact raw spelling must be granted, and the resolved location must
    /// not have changed. The ordinary native sandbox still enforces read-only
    /// runtime mounts and the executable grant at execution time.
    fn validate_mounts(
        &self,
        value: &serde_json::Value,
        boundary: Option<&LeafBoundary>,
    ) -> Result<()> {
        #[derive(Deserialize)]
        struct NativeConfig {
            executable: PathBuf,
            paths: Vec<LocalMount>,
            #[serde(default)]
            env: BTreeMap<String, String>,
        }
        let config: NativeConfig = serde_json::from_value(value.clone()).map_err(io_err)?;
        if config.paths.is_empty()
            || config.paths.len() > 32
            || config
                .env
                .keys()
                .any(|k| k.starts_with("NOFY_CASE_SECRET_"))
            || !config.executable.is_absolute()
        {
            return Err(EvalError::Invalid(
                "invalid leaf native runtime declaration".into(),
            ));
        }
        for mount in &config.paths {
            let allowed = self
                .runtime_mounts
                .iter()
                .find(|grant| grant.path == mount.path && grant.execute == mount.execute)
                .ok_or_else(|| EvalError::Invalid("ungranted leaf runtime mount".into()))?;
            if let Some(boundary) = boundary {
                let canonical = std::fs::canonicalize(&mount.path).map_err(io_err)?;
                if canonical != allowed.canonical_path {
                    return Err(EvalError::Conflict(
                        "leaf runtime mount canonical identity changed".into(),
                    ));
                }
                for private in &boundary.protected_roots {
                    nofy_sandbox::validate_public_local_path(&mount.path, private)
                        .map_err(io_err)?;
                    nofy_sandbox::validate_public_local_path(&canonical, private)
                        .map_err(io_err)?;
                    // The dynamic linker cache is a single well-known,
                    // non-executable system file, not permission to mount etc.
                    let cache = canonical
                        .ancestors()
                        .last()
                        .map(|p| p.join("etc").join("ld.so.cache"));
                    if mount.execute
                        || cache.as_ref() != Some(&canonical)
                        || mount.path != canonical
                    {
                        nofy_agent_eval::verifier::validate_safe_runtime_path(
                            &mount.path,
                            private,
                        )?;
                    } else if !canonical.is_file() {
                        return Err(EvalError::Invalid(
                            "loader cache grant must be a file".into(),
                        ));
                    }
                }
            }
        }
        if !config
            .paths
            .iter()
            .any(|m| m.execute && nofy_fs::path::starts_with(&config.executable, &m.path))
        {
            return Err(EvalError::Invalid(
                "leaf executable is outside granted runtime mounts".into(),
            ));
        }
        if let Some(boundary) = boundary {
            let exe = std::fs::canonicalize(&config.executable).map_err(io_err)?;
            if !exe.is_file()
                || !config.paths.iter().filter(|m| m.execute).any(|m| {
                    self.runtime_mounts.iter().any(|g| {
                        g.path == m.path && nofy_fs::path::starts_with(&exe, &g.canonical_path)
                    })
                })
            {
                return Err(EvalError::Invalid(
                    "leaf executable resolves outside granted runtime mounts".into(),
                ));
            }
            for root in &boundary.protected_roots {
                nofy_agent_eval::verifier::validate_safe_runtime_path(&config.executable, root)?;
            }
        }
        Ok(())
    }

    pub(crate) fn permits_effect(
        &self,
        module: &ModuleDefinition,
        boundary: Option<&LeafBoundary>,
    ) -> Result<bool> {
        match module.factory.as_str() {
            "resource.directory" => {
                let grant: DirectoryGrant =
                    serde_json::from_value(module.config.clone()).map_err(io_err)?;
                if grant.access == DirectoryAccess::ReadWriteExecute
                    || boundary.is_some_and(|b| grant.path != b.workspace)
                {
                    return Err(EvalError::Invalid(
                        "leaf directory must be the non-executable retained workspace".into(),
                    ));
                }
            }
            "binding.cwd" | "resource.scope_program" => {
                if let Some(b) = boundary
                    && module.config.get("cwd").and_then(|v| v.as_str()) != b.workspace.to_str()
                {
                    return Err(EvalError::Invalid(
                        "leaf cwd must be the retained workspace".into(),
                    ));
                }
            }
            "resource.process_local" => self.validate_mounts(&module.config, boundary)?,
            "resource.process_sandbox" => {
                let config: ProcessSandboxConfig =
                    serde_json::from_value(module.config.clone()).map_err(io_err)?;
                config.validate().map_err(io_err)?;
                if config.resolved_backend() != ResolvedBackend::SingleProcess
                    || config.network_proxy.is_some()
                    || config.cgroup_root.is_some()
                    || config.limits.is_some()
                    || config
                        .writable_directories
                        .iter()
                        .any(|alias| alias != "WORKSPACE")
                {
                    return Err(EvalError::Invalid(
                        "initial leaf profile grants only confined single processes, no network"
                            .into(),
                    ));
                }
            }
            "tool.process" => {}
            _ => return Ok(false),
        }
        Ok(true)
    }
}

/// Include inline workflow declarations in the pin set. No generated dynamic
/// assembly or additional unpinned modules may be admitted.
pub(crate) fn definitions(doc: &SystemDocument) -> Result<Vec<ModuleDefinition>> {
    let mut stack = doc.modules.clone();
    for program in doc.programs.values() {
        if let ProgramDefinition::Workflow { document, .. } = program {
            stack.extend(document.modules.iter().cloned());
        }
    }
    let mut out = Vec::new();
    while let Some(module) = stack.pop() {
        if out.len() >= 4096 {
            return Err(EvalError::Invalid("leaf definition traversal limit".into()));
        }
        if module.factory == "resource.workflow" {
            let child = module
                .config
                .get("document")
                .and_then(|v| v.get("modules"))
                .ok_or_else(|| EvalError::Invalid("missing nested workflow definitions".into()))?;
            stack.extend(
                serde_json::from_value::<Vec<ModuleDefinition>>(child.clone()).map_err(io_err)?,
            );
        }
        out.push(module);
    }
    Ok(out)
}

pub(crate) fn derive(
    source: &SystemBundle,
    blueprint: &IndependentCaseBlueprint,
    boundary: &LeafBoundary,
) -> Result<(SystemDocument, IndependentCaseBlueprint)> {
    let mut doc = source.document.clone();
    let ws = boundary
        .workspace
        .to_str()
        .ok_or_else(|| EvalError::Invalid("leaf workspace path is not UTF-8".into()))?;
    rebind_document_workspace(&mut doc, ws)?;
    let mut policy = blueprint.clone();
    // Never union the source and re-bound definitions: parent path pins are
    // not authority in the independent worker.
    policy.pinned_module_digests = definitions(&doc)?
        .iter()
        .map(content_digest)
        .collect::<std::result::Result<BTreeSet<_>, _>>()?;
    policy.allow_prompt_changes = false;
    if let Some(grant) = &mut policy.structure {
        grant.available_module_digests.clear();
    }
    policy.validate_modules_at(definitions(&doc)?, Some(boundary))?;
    Ok((doc, policy))
}

pub(crate) fn verify_rebound_lock(
    source: &SystemBundle,
    effective: &SystemBundle,
    policy: &IndependentCaseBlueprint,
    boundary: &LeafBoundary,
) -> Result<()> {
    let original_defs = definitions(&source.document)?
        .iter()
        .map(content_digest)
        .collect::<std::result::Result<BTreeSet<_>, _>>()?;
    let source_contracts = source
        .lock
        .modules
        .iter()
        .map(|m| -> Result<(ModuleRef, String)> {
            if !original_defs.contains(&content_digest(&m.definition)?) {
                return Err(EvalError::Invalid(
                    "source lock has undeclared module".into(),
                ));
            }
            Ok((m.definition.reference.clone(), content_digest(&m.factory)?))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    let child_contracts = effective
        .lock
        .modules
        .iter()
        .map(|m| -> Result<(ModuleRef, String)> {
            Ok((m.definition.reference.clone(), content_digest(&m.factory)?))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    if source_contracts != child_contracts
        || !source
            .lock
            .programs
            .keys()
            .eq(effective.lock.programs.keys())
        || !digest_valid(&effective.digest)
    {
        return Err(EvalError::Conflict(
            "leaf rebound factory or program contract changed".into(),
        ));
    }
    if let Some(grant) = &policy.structure {
        crate::structure::validate_document(grant, &effective.document)?;
    }
    policy.validate_budget_floor(
        &definitions(&effective.document)?,
        &effective.document.required_governance,
    )?;
    policy.validate_modules_at(
        effective
            .lock
            .modules
            .iter()
            .map(|m| m.definition.clone())
            .collect(),
        Some(boundary),
    )?;
    Ok(())
}
