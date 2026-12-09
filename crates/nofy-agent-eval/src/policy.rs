//! Static `ChangePolicy` preflight against `SystemBundle::diff(baseline)`.
//!
//! Runs before any evaluation case executes; unauthorized module changes,
//! forbidden floor changes, or newly introduced resources reject immediately.

use crate::{error::Result, spec::ChangePolicy};
use nofy_agent_runtime::{
    registry::{ModuleDefinition, ModuleKind, ModuleRef, ModuleRegistry},
    system::{ProgramDefinition, SystemBundle, SystemChange, SystemChangeKind, SystemDiff},
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PolicyPreflightReport {
    pub changed_modules: Vec<String>,
    pub violations: Vec<String>,
}

impl PolicyPreflightReport {
    pub fn passed(&self) -> bool {
        self.violations.is_empty()
    }
}

/// Evaluate `ChangePolicy` statically on `candidate.diff(baseline)` prior to case execution.
pub fn check_change_policy(
    policy: &ChangePolicy,
    candidate: &SystemBundle,
    baseline: Option<&SystemBundle>,
    registry: &ModuleRegistry,
) -> Result<PolicyPreflightReport> {
    let diff = candidate.diff(baseline)?;
    Ok(evaluate_diff(policy, candidate, baseline, &diff, registry))
}

pub fn evaluate_diff(
    policy: &ChangePolicy,
    candidate: &SystemBundle,
    baseline: Option<&SystemBundle>,
    diff: &SystemDiff,
    registry: &ModuleRegistry,
) -> PolicyPreflightReport {
    let mut changed_modules = Vec::new();
    let mut violations = Vec::new();

    let resource_factories: BTreeSet<String> = registry
        .descriptors()
        .into_iter()
        .filter(|d| d.kind == ModuleKind::Resource)
        .map(|d| d.factory)
        .collect();

    let baseline_policy_floor: BTreeSet<String> = baseline
        .map(|b| {
            b.document
                .required_policies
                .iter()
                .map(|r| r.id.clone())
                .collect()
        })
        .unwrap_or_default();
    let baseline_governance_floor: BTreeSet<String> = baseline
        .map(|b| {
            b.document
                .required_governance
                .iter()
                .map(|r| r.id.clone())
                .collect()
        })
        .unwrap_or_default();

    let forbid_policy_floor = is_floor_forbidden(&policy.forbid_floor_changes, "policy");
    let forbid_governance_floor = is_floor_forbidden(&policy.forbid_floor_changes, "governance");

    let candidate_programs_raw = program_digests(&candidate.document.programs);
    let baseline_programs_raw = baseline
        .map(|b| program_digests(&b.document.programs))
        .unwrap_or_default();

    for change in &diff.changes {
        match change.kind {
            SystemChangeKind::Module => {
                let parsed_ref = parse_module_change_ref(&change.name);
                let display_name = parsed_ref
                    .as_ref()
                    .map(|r| format!("{}@{}", r.id, r.version))
                    .unwrap_or_else(|| change.name.clone());
                changed_modules.push(display_name.clone());

                if !policy.allowed_modules.is_empty()
                    && !module_change_allowed(&policy.allowed_modules, change, parsed_ref.as_ref())
                {
                    violations.push(format!(
                        "module change `{display_name}` is not permitted by change_policy.allowed_modules"
                    ));
                }

                if let Some(mref) = &parsed_ref {
                    if forbid_policy_floor && baseline_policy_floor.contains(&mref.id) {
                        violations.push(format!(
                            "policy floor module `{display_name}` changed while policy floor changes are forbidden"
                        ));
                    }
                    if forbid_governance_floor && baseline_governance_floor.contains(&mref.id) {
                        violations.push(format!(
                            "governance floor module `{display_name}` changed while governance floor changes are forbidden"
                        ));
                    }
                    if policy.forbid_floor_changes.iter().any(|rule| {
                        selector_matches(rule, &mref.id, Some(&mref.version), &change.name)
                    }) {
                        violations.push(format!(
                            "module `{display_name}` is blocked by change_policy.forbid_floor_changes"
                        ));
                    }
                }
            }
            SystemChangeKind::Program => {
                let prog_name = change.name.strip_prefix("program:").unwrap_or(&change.name);
                changed_modules.push(change.name.clone());

                if !policy.allowed_modules.is_empty() {
                    // Pure transitive lock updates (when the program definition in SystemDocument
                    // itself did not change) are allowed as long as changed modules are allowed.
                    let raw_changed = baseline_programs_raw.get(prog_name)
                        != candidate_programs_raw.get(prog_name);
                    if raw_changed
                        && !program_change_allowed(
                            &policy.allowed_modules,
                            prog_name,
                            &change.name,
                            baseline.and_then(|b| b.document.programs.get(prog_name)),
                            candidate.document.programs.get(prog_name),
                        )
                    {
                        violations.push(format!(
                            "program change `{}` is not permitted by change_policy.allowed_modules",
                            change.name
                        ));
                    }
                }
            }
            SystemChangeKind::PolicyFloor => {
                changed_modules.push(change.name.clone());
                if forbid_policy_floor {
                    violations.push(
                        "policy floor (`required_policies`) changed while forbidden by change_policy.forbid_floor_changes"
                            .into(),
                    );
                }
            }
            SystemChangeKind::GovernanceFloor => {
                changed_modules.push(change.name.clone());
                if forbid_governance_floor {
                    violations.push(
                        "governance floor (`required_governance`) changed while forbidden by change_policy.forbid_floor_changes"
                            .into(),
                    );
                }
            }
        }
    }

    if policy.forbid_new_resources {
        let base_resources: BTreeSet<(String, String, String)> = baseline
            .map(|b| collect_resource_signatures(&b.document, &resource_factories))
            .unwrap_or_default();
        let cand_resources = collect_resource_signatures(&candidate.document, &resource_factories);
        for sig in cand_resources.difference(&base_resources) {
            violations.push(format!(
                "new resource module `{}@{}` (factory `{}`) is forbidden by change_policy.forbid_new_resources",
                sig.0, sig.1, sig.2
            ));
        }
    }

    PolicyPreflightReport {
        changed_modules,
        violations,
    }
}

fn parse_module_change_ref(change_name: &str) -> Option<ModuleRef> {
    let raw = change_name.strip_prefix("module:")?;
    serde_json::from_str::<ModuleRef>(raw).ok()
}

fn is_floor_forbidden(rules: &[String], floor: &str) -> bool {
    let canonical = format!("floor:{floor}");
    let snake = format!("{floor}_floor");
    rules.iter().any(|rule| {
        let trimmed = rule.trim();
        trimmed == "*"
            || trimmed.eq_ignore_ascii_case("all")
            || trimmed.eq_ignore_ascii_case(floor)
            || trimmed.eq_ignore_ascii_case(&canonical)
            || trimmed.eq_ignore_ascii_case(&snake)
    })
}

fn module_change_allowed(
    allowed: &[String],
    change: &SystemChange,
    mref: Option<&ModuleRef>,
) -> bool {
    allowed.iter().any(|selector| match mref {
        Some(r) => selector_matches(selector, &r.id, Some(&r.version), &change.name),
        None => selector_matches(selector, &change.name, None, &change.name),
    })
}

fn program_change_allowed(
    allowed: &[String],
    program_name: &str,
    change_name: &str,
    baseline_program: Option<&ProgramDefinition>,
    candidate_program: Option<&ProgramDefinition>,
) -> bool {
    if allowed.iter().any(|selector| {
        selector == "*"
            || selector == "program:*"
            || selector == change_name
            || selector == program_name
            || selector
                .strip_suffix('*')
                .is_some_and(|prefix| change_name.starts_with(prefix))
    }) {
        return true;
    }
    // If an Agent program only bumped the version of module references whose IDs are in
    // `allowed_modules`, treat the program diff as an authorized version rebind.
    if let (
        Some(ProgramDefinition::Agent { definition: base }),
        Some(ProgramDefinition::Agent { definition: cand }),
    ) = (baseline_program, candidate_program)
    {
        return agent_diff_only_in_allowed_refs(base, cand, allowed);
    }
    false
}

fn agent_diff_only_in_allowed_refs(
    base: &nofy_agent_runtime::compile::AgentDefinition,
    cand: &nofy_agent_runtime::compile::AgentDefinition,
    allowed: &[String],
) -> bool {
    let Ok(mut base_val) = serde_json::to_value(base) else {
        return false;
    };
    let Ok(mut cand_val) = serde_json::to_value(cand) else {
        return false;
    };
    strip_allowed_ref_versions(&mut base_val, allowed);
    strip_allowed_ref_versions(&mut cand_val, allowed);
    base_val == cand_val
}

fn strip_allowed_ref_versions(value: &mut serde_json::Value, allowed: &[String]) {
    match value {
        serde_json::Value::Object(map) => {
            if map.len() == 2
                && let (Some(id), Some(version)) = (
                    map.get("id").and_then(serde_json::Value::as_str),
                    map.get("version").and_then(serde_json::Value::as_str),
                )
            {
                let id_owned = id.to_owned();
                let ver_owned = version.to_owned();
                if allowed
                    .iter()
                    .any(|sel| selector_matches(sel, &id_owned, Some(&ver_owned), &id_owned))
                {
                    map.insert(
                        "version".into(),
                        serde_json::Value::String("<allowed>".into()),
                    );
                    return;
                }
            }
            for child in map.values_mut() {
                strip_allowed_ref_versions(child, allowed);
            }
        }
        serde_json::Value::Array(items) => {
            for child in items.iter_mut() {
                strip_allowed_ref_versions(child, allowed);
            }
        }
        _ => {}
    }
}

fn selector_matches(selector: &str, id: &str, version: Option<&str>, raw_name: &str) -> bool {
    let sel = selector.trim();
    if sel == "*" || sel == id || sel == raw_name {
        return true;
    }
    if let Some(ver) = version
        && sel == format!("{id}@{ver}")
    {
        return true;
    }
    if let Some(prefix) = sel.strip_suffix('*') {
        return id.starts_with(prefix) || raw_name.starts_with(prefix);
    }
    false
}

fn program_digests(programs: &BTreeMap<String, ProgramDefinition>) -> BTreeMap<String, String> {
    programs
        .iter()
        .filter_map(|(name, def)| {
            nofy_agent_runtime::system::content_digest(def)
                .ok()
                .map(|d| (name.clone(), d))
        })
        .collect()
}

const MAX_TRAVERSED_MODULES: usize = 4096;

/// Returns `true` if `document` (including workflow programs and arbitrarily nested
/// `resource.workflow` sub-documents) declares any resource module.
pub fn document_has_resources(
    document: &nofy_agent_runtime::system::SystemDocument,
    registry: &ModuleRegistry,
) -> bool {
    let resource_factories: BTreeSet<String> = registry
        .descriptors()
        .into_iter()
        .filter(|d| d.kind == ModuleKind::Resource)
        .map(|d| d.factory)
        .collect();
    !collect_resource_signatures(document, &resource_factories).is_empty()
}

fn collect_resource_signatures(
    document: &nofy_agent_runtime::system::SystemDocument,
    resource_factories: &BTreeSet<String>,
) -> BTreeSet<(String, String, String)> {
    let mut out = BTreeSet::new();
    let mut stack: Vec<ModuleDefinition> = document.modules.clone();
    for program in document.programs.values() {
        if let ProgramDefinition::Workflow { document, .. } = program {
            stack.extend(document.modules.iter().cloned());
        }
    }
    let mut visited = 0usize;
    while let Some(module) = stack.pop() {
        visited = visited.saturating_add(1);
        if visited > MAX_TRAVERSED_MODULES {
            break;
        }
        let is_resource =
            resource_factories.contains(&module.factory) || module.factory.starts_with("resource.");
        if is_resource {
            out.insert((
                module.reference.id.clone(),
                module.reference.version.clone(),
                module.factory.clone(),
            ));
        }
        if module.factory == "resource.workflow"
            && let Some(sub_modules) = module
                .config
                .get("document")
                .and_then(|d| d.get("modules"))
                .and_then(|m| serde_json::from_value::<Vec<ModuleDefinition>>(m.clone()).ok())
        {
            stack.extend(sub_modules);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use nofy_agent_runtime::{
        Model, ModelRequest, ModelResponse, RunContext,
        registry::{InstanceFactory, ModuleInstance},
        system::{SystemDocument, compile_system},
    };
    use serde_json::json;
    use std::sync::Arc;

    struct DummyModel;

    #[async_trait::async_trait]
    impl Model for DummyModel {
        async fn complete(
            &self,
            _: ModelRequest,
            _: &RunContext,
        ) -> std::result::Result<ModelResponse, nofy_agent_runtime::Error> {
            Ok(ModelResponse {
                output: "ok".into(),
                ..Default::default()
            })
        }
    }

    fn test_registry() -> ModuleRegistry {
        let mut reg = ModuleRegistry::default();
        reg.register_factory(Arc::new(InstanceFactory::new(
            "test.model",
            "1",
            ModuleInstance::Model(Arc::new(DummyModel)),
        )))
        .unwrap();
        reg.register_factory(Arc::new(nofy_agent_runtime::registry::StaticPromptFactory))
            .unwrap();
        reg.register_factory(Arc::new(nofy_agent_runtime::artifact::ArtifactFactory))
            .unwrap();
        reg
    }

    fn bundle_with_prompt(
        reg: &ModuleRegistry,
        prompt_text: &str,
        with_artifact: bool,
    ) -> SystemBundle {
        let mut modules = vec![
            json!({
                "reference": { "id": "model", "version": "1" },
                "factory": "test.model",
                "config": {}
            }),
            json!({
                "reference": { "id": "prompt", "version": "1" },
                "factory": "prompt.static",
                "config": { "text": prompt_text }
            }),
        ];
        if with_artifact {
            modules.push(json!({
                "reference": { "id": "extra_res", "version": "1" },
                "factory": "resource.artifact",
                "config": {
                    "bundle": { "schema_version": 1, "files": { "a.txt": "hi" } }
                }
            }));
        }
        let doc: SystemDocument = serde_json::from_value(json!({
            "schema_version": 1,
            "name": "policy-test",
            "modules": modules,
            "programs": {
                "main": {
                    "kind": "agent",
                    "definition": {
                        "name": "main",
                        "model": { "id": "model", "version": "1" },
                        "prompt": { "id": "prompt", "version": "1" }
                    }
                }
            }
        }))
        .unwrap();
        compile_system(doc, reg).unwrap().bundle
    }

    #[test]
    fn change_policy_allows_whitelisted_module_and_rejects_unauthorized_or_new_resource() {
        let reg = test_registry();
        let base = bundle_with_prompt(&reg, "v1", false);
        let cand_prompt = bundle_with_prompt(&reg, "v2", false);
        let cand_res = bundle_with_prompt(&reg, "v2", true);

        let allow_prompt = ChangePolicy {
            allowed_modules: vec!["prompt".into()],
            forbid_floor_changes: vec!["policy".into(), "governance".into()],
            forbid_new_resources: true,
        };
        let ok = check_change_policy(&allow_prompt, &cand_prompt, Some(&base), &reg).unwrap();
        assert!(ok.passed(), "unexpected violations: {:?}", ok.violations);

        let only_model = ChangePolicy {
            allowed_modules: vec!["model".into()],
            forbid_floor_changes: vec![],
            forbid_new_resources: false,
        };
        let rejected = check_change_policy(&only_model, &cand_prompt, Some(&base), &reg).unwrap();
        assert!(!rejected.passed());
        assert!(
            rejected.violations.iter().any(|v| v.contains("prompt@1")),
            "{:?}",
            rejected.violations
        );

        let res_rejected =
            check_change_policy(&allow_prompt, &cand_res, Some(&base), &reg).unwrap();
        assert!(!res_rejected.passed());
        assert!(
            res_rejected
                .violations
                .iter()
                .any(|v| v.contains("forbid_new_resources")),
            "{:?}",
            res_rejected.violations
        );
    }

    #[test]
    fn collect_resource_signatures_recurses_nested_workflow_resources() {
        let doc: SystemDocument = serde_json::from_value(json!({
            "schema_version": 1,
            "name": "nested-wf-test",
            "modules": [
                {
                    "reference": { "id": "outer_wf", "version": "1" },
                    "factory": "resource.workflow",
                    "config": {
                        "document": {
                            "modules": [
                                {
                                    "reference": { "id": "mid_wf", "version": "1" },
                                    "factory": "resource.workflow",
                                    "config": {
                                        "document": {
                                            "modules": [
                                                {
                                                    "reference": { "id": "deep_art", "version": "1" },
                                                    "factory": "resource.artifact",
                                                    "config": {}
                                                }
                                            ]
                                        }
                                    }
                                }
                            ]
                        }
                    }
                }
            ],
            "programs": {}
        }))
        .unwrap();
        let sigs = collect_resource_signatures(&doc, &BTreeSet::new());
        assert!(sigs.contains(&("outer_wf".into(), "1".into(), "resource.workflow".into())));
        assert!(sigs.contains(&("mid_wf".into(), "1".into(), "resource.workflow".into())));
        assert!(sigs.contains(&("deep_art".into(), "1".into(), "resource.artifact".into())));
    }
}
