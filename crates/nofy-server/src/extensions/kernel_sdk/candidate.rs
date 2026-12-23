//! Opt-in capability for persistent candidate authoring, never activation.
use super::{ensure_root_run, forbidden, validate_target_token};
use nofy_agent_host::{HostError, Result, extension::KernelContext};
use nofy_agent_runtime::{
    Error as RuntimeError, RunContext,
    registry::{ModuleDefinition, ModuleKind, ModuleRef},
    system::{ProgramDefinition, SystemBundle, SystemDocument, content_digest},
};
use nofy_protocol::{
    ExactU64, ReleaseCheckInput, ReleaseCheckMode, ReleaseDeployInput, ReleaseDeployMode,
    ReleaseSource, StructuralBuildGrant,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Explicitly configured project and system. Resources, models, authorization
/// floors and SDK modules may only be inherited via exact content digests.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildTargetConfig {
    pub project_id: String,
    pub system: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evaluation_profile: Option<String>,
    #[serde(default)]
    pub mutable_factories: Vec<String>,
    #[serde(default)]
    pub pinned_module_digests: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structure: Option<StructuralBuildGrant>,
    #[serde(default)]
    pub required_policies: Vec<ModuleRef>,
    #[serde(default)]
    pub required_governance: Vec<ModuleRef>,
}

impl BuildTargetConfig {
    pub(super) fn validate(&self) -> std::result::Result<(), RuntimeError> {
        validate_target_token(&self.project_id, "build project")?;
        validate_target_token(&self.system, "build system")?;
        if self.mutable_factories.len() > 128
            || self.pinned_module_digests.len() > 256
            || self.required_policies.len() > 128
            || self.required_governance.len() > 128
        {
            return Err(RuntimeError::Composition(
                "build target exceeds bounds".into(),
            ));
        }
        for name in &self.mutable_factories {
            validate_target_token(name, "mutable factory")?;
            if name.contains('*') || name == "tool.kernel_sdk" {
                return Err(RuntimeError::Composition(
                    "build target requires exact non-SDK mutable factories".into(),
                ));
            }
        }
        for digest in &self.pinned_module_digests {
            if digest.len() != 64
                || !digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(RuntimeError::Composition(
                    "invalid pinned module digest".into(),
                ));
            }
        }
        if let Some(grant) = &self.structure {
            self.validate_structure_grant(grant)?;
        }
        Ok(())
    }

    pub(super) fn optional_pins(&self) -> &[String] {
        self.structure
            .as_ref()
            .map(|g| g.available_module_digests.as_slice())
            .unwrap_or_default()
    }

    fn validate_structure_grant(
        &self,
        grant: &StructuralBuildGrant,
    ) -> std::result::Result<(), RuntimeError> {
        grant.validate().map_err(RuntimeError::Composition)?;
        if self.mutable_factories.iter().any(|f| f != "prompt.static")
            || grant
                .available_module_digests
                .iter()
                .any(|pin| self.pinned_module_digests.contains(pin))
        {
            return Err(RuntimeError::Composition("structured profile may author static prompts and closed programs; required and available pins must be distinct".into()));
        }
        Ok(())
    }

    fn validate_document(&self, document: &SystemDocument, ctx: &KernelContext) -> Result<()> {
        if document.name != self.system {
            return Err(forbidden(
                "build_system_denied",
                "project resolves to an unauthorized system",
            ));
        }
        // compile_system canonicalizes and unions floors with immutable host
        // requirements. Compare that exact effective set, not raw vector order.
        let policy_floor: BTreeSet<_> = document
            .required_policies
            .iter()
            .chain(ctx.registry().required_policies())
            .collect();
        let governance_floor: BTreeSet<_> = document
            .required_governance
            .iter()
            .chain(ctx.registry().required_governance())
            .collect();
        if policy_floor != self.required_policies.iter().collect()
            || governance_floor != self.required_governance.iter().collect()
        {
            return Err(forbidden(
                "build_floor_denied",
                "candidate changes the trusted policy/governance floor",
            ));
        }
        if let Some(grant) = &self.structure {
            crate::structure::validate_document(grant, document)?;
        }
        let kinds: BTreeMap<_, _> = ctx
            .registry()
            .descriptors()
            .into_iter()
            .map(|d| (d.factory, d.kind))
            .collect();
        let mut stack: Vec<ModuleDefinition> = document.modules.clone();
        for program in document.programs.values() {
            if let ProgramDefinition::Workflow { document, .. } = program {
                stack.extend(document.modules.iter().cloned());
            }
        }
        let mut visited = 0usize;
        let mut observed_pins = BTreeSet::new();
        while let Some(module) = stack.pop() {
            visited += 1;
            if visited > 4096 {
                return Err(HostError::Invalid(
                    "candidate exceeds module traversal bound".into(),
                ));
            }
            let kind = kinds.get(&module.factory).ok_or_else(|| {
                forbidden(
                    "build_factory_unavailable",
                    "candidate factory not installed",
                )
            })?;
            let digest = content_digest(&module)?;
            if self.structure.is_some() && module.factory == "tool.kernel_sdk" {
                return Err(forbidden(
                    "build_structure_sdk_denied",
                    "structured leaf candidates cannot inherit authoring SDK effects",
                ));
            }
            if self.pinned_module_digests.contains(&digest) {
                observed_pins.insert(digest);
            } else if self.optional_pins().contains(&digest) {
                // Exact optional definitions may be selected or omitted.
            } else {
                let protected = matches!(
                    kind,
                    ModuleKind::Resource
                        | ModuleKind::Model
                        | ModuleKind::Policy
                        | ModuleKind::Governance
                        | ModuleKind::Checkpointer
                ) && module.factory != "resource.workflow";
                if protected
                    || module.factory == "tool.kernel_sdk"
                    || !self.mutable_factories.contains(&module.factory)
                {
                    return Err(forbidden(
                        "build_module_denied",
                        format!(
                            "module {} ({}) is not authorized",
                            module.reference.id, module.factory
                        ),
                    ));
                }
            }
            if module.factory == "resource.workflow" {
                let children = module
                    .config
                    .get("document")
                    .and_then(|d| d.get("modules"))
                    .cloned()
                    .unwrap_or_else(|| json!([]));
                stack.extend(
                    serde_json::from_value::<Vec<ModuleDefinition>>(children).map_err(|_| {
                        HostError::Invalid("invalid nested workflow modules".into())
                    })?,
                );
            }
        }
        if self
            .pinned_module_digests
            .iter()
            .any(|pin| !observed_pins.contains(pin))
        {
            return Err(forbidden(
                "build_pin_missing",
                "candidate removed a required pinned module",
            ));
        }
        Ok(())
    }
}

fn target<'a>(targets: &'a [BuildTargetConfig], project_id: &str) -> Result<&'a BuildTargetConfig> {
    targets
        .iter()
        .find(|target| target.project_id == project_id)
        .ok_or_else(|| {
            forbidden(
                "build_project_denied",
                "project is outside granted build targets",
            )
        })
}

pub(super) fn authorize_project(
    targets: &[BuildTargetConfig],
    project_id: &str,
    run: &RunContext,
) -> Result<()> {
    if !targets.is_empty() {
        ensure_root_run(run)?;
        target(targets, project_id)?;
    }
    Ok(())
}

pub(super) async fn prepare(
    ctx: &KernelContext,
    targets: &[BuildTargetConfig],
    source: ReleaseSource,
    expected_system: Option<&str>,
    run: &RunContext,
) -> Result<SystemBundle> {
    ensure_root_run(run)?;
    let project = match (source.project_id, source.document, source.release) {
        (Some(id), None, None) => id,
        _ => {
            return Err(forbidden(
                "build_source_denied",
                "in-process build requires authorized project_id",
            ));
        }
    };
    let target = target(targets, &project)?;
    if expected_system.is_some_and(|s| s != target.system) {
        return Err(forbidden(
            "build_system_denied",
            "release system does not match build target",
        ));
    }
    let document = ctx
        .resolve_project_document(&project)
        .await?
        .ok_or(HostError::NotFound)?;
    target.validate_document(&document, ctx)?;
    let bundle = ctx.prepare_candidate_document(document).await?;
    target.validate_document(&bundle.document, ctx)?;
    Ok(bundle)
}

pub(super) async fn check(
    ctx: &KernelContext,
    targets: &[BuildTargetConfig],
    request: ReleaseCheckInput,
    run: &RunContext,
) -> Result<Value> {
    let bundle = prepare(ctx, targets, request.source, request.system.as_deref(), run).await?;
    let system = &bundle.document.name;
    let view = match request.mode.unwrap_or_default() {
        ReleaseCheckMode::Validate => {
            json!({"mode":"validate","valid":true,"system":system,"release":bundle.digest,"bundle":bundle})
        }
        ReleaseCheckMode::Plan => {
            let previous = ctx.control().inspect().await?.and_then(|catalog| {
                catalog
                    .data
                    .active
                    .get(system)
                    .and_then(|a| catalog.data.publications.get(&a.release))
                    .map(|p| p.bundle.clone())
            });
            let diff = bundle.diff(previous.as_ref())?;
            json!({"mode":"plan","system":system,"release":bundle.digest,"diff":diff,"bundle":bundle})
        }
    };
    Ok(ctx.project_release_view(view, request.include_bundle.unwrap_or(false)))
}

pub(super) async fn publish(
    ctx: &KernelContext,
    targets: &[BuildTargetConfig],
    request: ReleaseDeployInput,
    run: &RunContext,
) -> Result<Value> {
    if request.mode != Some(ReleaseDeployMode::Publish)
        || request.rollback.unwrap_or(false)
        || request.expected_revision.is_some()
    {
        return Err(forbidden(
            "build_activation_denied",
            "only candidate publication is allowed; activation requires an independent gate",
        ));
    }
    let expected = request.expected_release.as_deref().ok_or_else(|| {
        HostError::Invalid(
            "candidate publication requires expected_release from release.check".into(),
        )
    })?;
    let bundle = prepare(ctx, targets, request.source, request.system.as_deref(), run).await?;
    let publication = ctx.publish_checked_candidate(expected, bundle).await?;
    let bundle = publication.bundle;
    Ok(ctx.project_release_view(
        json!({"mode":"publish","system":bundle.document.name,"release":bundle.digest,"created_revision":ExactU64::new(publication.created_revision),"bundle":bundle}),
        request.include_bundle.unwrap_or(false),
    ))
}
