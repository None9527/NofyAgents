//! Declarative configuration DTOs and `ModuleFactory` (`tool.kernel_sdk`)
//! validating allowed operations, targets, build grants, and JSON schemas.

use super::{
    BuildTargetConfig, KernelSdkService, SdkPolicy, dispatch::KernelSdkDispatch, scoped_schema,
    validate_target_token,
};
use nofy_agent_runtime::{
    Error as RuntimeError, ToolCatalog, ToolEntry,
    registry::{ModuleDescriptor, ModuleFactory, ModuleInstance, ModuleKind},
};
use nofy_protocol::OperationSpec;
use nofy_tool::types::ToolDefinition;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

/// Operations supported in-process by `tool.kernel_sdk`.
const SUPPORTED_OPERATIONS: &[&str] = &[
    "describe",
    "schema",
    "run.start",
    "run.list",
    "run.inspect",
    "run.wait",
    "run.input",
    "run.control",
    "package.repos",
    "package.list",
    "package.inspect",
    "package.init",
    "project.list",
    "project.create",
    "project.inspect",
    "project.patch",
    "project.export",
    "project.delete",
    "release.check",
    "release.deploy",
    "release.inspect",
    "eval.run",
    "eval.inspect",
    "gate.promote",
    "gate.status",
    "gate.abort",
];

/// Explicit authorized background run target (`system` / `release` / `program`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExplicitBackgroundTarget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    pub program: String,
}

/// Authorized target entry for `run.start(scope="background")`.
///
/// Accepts either a full `{ system?, release?, program }` object or a concise
/// `"program"` string inheriting the caller run's `(system, release)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum BackgroundTargetConfig {
    Program(String),
    Explicit(ExplicitBackgroundTarget),
}

impl BackgroundTargetConfig {
    pub fn system(&self) -> Option<&str> {
        match self {
            Self::Program(_) => None,
            Self::Explicit(target) => target.system.as_deref(),
        }
    }

    pub fn release(&self) -> Option<&str> {
        match self {
            Self::Program(_) => None,
            Self::Explicit(target) => target.release.as_deref(),
        }
    }

    pub fn program(&self) -> &str {
        match self {
            Self::Program(program) => program.as_str(),
            Self::Explicit(target) => target.program.as_str(),
        }
    }

    fn validate(&self) -> std::result::Result<(), RuntimeError> {
        validate_target_token(self.program(), "background target program")?;
        if let Some(system) = self.system() {
            validate_target_token(system, "background target system")?;
        }
        if let Some(release) = self.release() {
            validate_target_token(release, "background target release")?;
        }
        Ok(())
    }

    pub(super) fn matches(
        &self,
        default_system: &str,
        default_release: &str,
        target_system: &str,
        target_release: &str,
        target_program: &str,
    ) -> bool {
        self.program() == target_program
            && self.system().unwrap_or(default_system) == target_system
            && self.release().unwrap_or(default_release) == target_release
    }
}

/// Declarative configuration DTO for `tool.kernel_sdk`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KernelSdkConfig {
    pub allow_operations: Vec<String>,
    #[serde(default)]
    pub background_targets: Vec<BackgroundTargetConfig>,
    #[serde(default)]
    pub attached_targets: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub build_targets: Vec<BuildTargetConfig>,
    /// Optional model-facing projection. The structured receipt remains exact.
    #[serde(default, skip_serializing_if = "is_false")]
    pub compact_release_model_view: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

struct LocalSchemaRetriever;

impl jsonschema::Retrieve for LocalSchemaRetriever {
    fn retrieve(
        &self,
        _: &jsonschema::Uri<String>,
    ) -> std::result::Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        Err("in-process kernel SDK schemas do not fetch external references".into())
    }
}

fn compile_validator(schema: &Value) -> std::result::Result<jsonschema::Validator, RuntimeError> {
    jsonschema::options()
        .with_retriever(LocalSchemaRetriever)
        .build(schema)
        .map_err(|err| RuntimeError::Composition(format!("invalid operation input schema: {err}")))
}

pub(super) struct KernelSdkFactory {
    pub(super) service: Arc<KernelSdkService>,
}

impl ModuleFactory for KernelSdkFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            factory: "tool.kernel_sdk".into(),
            revision: "2".into(),
            kind: ModuleKind::ToolPack,
            config_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["allow_operations"],
                "properties": {
                    "allow_operations": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 32,
                        "uniqueItems": true,
                        "items": { "type": "string", "minLength": 1, "maxLength": 128 }
                    },
                    "background_targets": {
                        "type": "array",
                        "maxItems": 32,
                        "items": {
                            "oneOf": [
                                { "type": "string", "minLength": 1, "maxLength": 256 },
                                {
                                    "type": "object",
                                    "additionalProperties": false,
                                    "required": ["program"],
                                    "properties": {
                                        "system": { "type": "string", "minLength": 1, "maxLength": 256 },
                                        "release": { "type": "string", "minLength": 1, "maxLength": 256 },
                                        "program": { "type": "string", "minLength": 1, "maxLength": 256 }
                                    }
                                }
                            ]
                        }
                    },
                    "build_targets": {
                        "type": "array",
                        "maxItems": 32,
                        "items": {
                            "type": "object", "additionalProperties": false,
                            "required": ["project_id", "system"],
                            "properties": {
                                "project_id": {"type":"string","minLength":1,"maxLength":256},
                                "system": {"type":"string","minLength":1,"maxLength":256},
                                "evaluation_profile": {"type":"string","minLength":1,"maxLength":256},
                                "mutable_factories": {"type":"array","maxItems":128,"items":{"type":"string"}},
                                "pinned_module_digests": {"type":"array","maxItems":256,"items":{"type":"string","pattern":"^[0-9a-f]{64}$"}},
                                "structure": nofy_protocol::StructuralBuildGrant::schema(),
                                "required_policies": {"type":"array","maxItems":128,"items":{"type":"object","required":["id","version"],"properties":{"id":{"type":"string"},"version":{"type":"string"}},"additionalProperties":false}},
                                "required_governance": {"type":"array","maxItems":128,"items":{"type":"object","required":["id","version"],"properties":{"id":{"type":"string"},"version":{"type":"string"}},"additionalProperties":false}}
                            }
                        }
                    },
                    "compact_release_model_view": {
                        "type": "boolean",
                        "default": false,
                        "description": "Use compact model blocks for check/publish; retain exact structured bundle receipts."
                    },
                    "attached_targets": {
                        "type": "array",
                        "maxItems": 32,
                        "uniqueItems": true,
                        "items": { "type": "string", "minLength": 1, "maxLength": 128 }
                    }
                }
            }),
            input_schema: None,
            output_schema: None,
            dependencies: BTreeMap::new(),
            required_capabilities: Default::default(),
        }
    }

    fn build(
        &self,
        config: &Value,
        _dependencies: &BTreeMap<String, ModuleInstance>,
    ) -> std::result::Result<ModuleInstance, RuntimeError> {
        let parsed: KernelSdkConfig = serde_json::from_value(config.clone()).map_err(|err| {
            RuntimeError::Composition(format!("invalid tool.kernel_sdk config: {err}"))
        })?;
        if parsed.allow_operations.is_empty() {
            return Err(RuntimeError::Composition(
                "tool.kernel_sdk requires non-empty allow_operations".into(),
            ));
        }

        let mut seen_ops = BTreeSet::new();
        let mut specs: Vec<(&'static OperationSpec, &'static str)> =
            Vec::with_capacity(parsed.allow_operations.len());
        for op in &parsed.allow_operations {
            if !seen_ops.insert(op.as_str()) {
                return Err(RuntimeError::Composition(format!(
                    "duplicate operation in tool.kernel_sdk allow_operations: {op}"
                )));
            }
            let spec = nofy_protocol::lookup_operation(op).ok_or_else(|| {
                RuntimeError::Composition(format!("unknown operation in allow_operations: {op}"))
            })?;
            let mcp_tool = spec.mcp_tool.ok_or_else(|| {
                RuntimeError::Composition(format!(
                    "operation `{op}` is CLI-only and cannot be exposed in tool.kernel_sdk"
                ))
            })?;
            if !SUPPORTED_OPERATIONS.contains(&spec.operation) {
                return Err(RuntimeError::Composition(format!(
                    "operation `{op}` is not supported by in-process tool.kernel_sdk"
                )));
            }
            specs.push((spec, mcp_tool));
        }

        for target in &parsed.background_targets {
            target.validate()?;
        }

        let mut seen_attached = BTreeSet::new();
        for target in &parsed.attached_targets {
            validate_target_token(target, "attached target")?;
            if !seen_attached.insert(target.as_str()) {
                return Err(RuntimeError::Composition(format!(
                    "duplicate attached target in tool.kernel_sdk: {target}"
                )));
            }
        }

        if parsed.build_targets.len() > 32 {
            return Err(RuntimeError::Composition("too many build targets".into()));
        }
        let mut projects = BTreeSet::new();
        let mut evaluated_systems = BTreeSet::new();
        for target in &parsed.build_targets {
            target.validate()?;
            if target.evaluation_profile.is_some() {
                self.service
                    .evolution()
                    .and_then(|svc| svc.validate_target(target))
                    .map_err(|e| RuntimeError::Composition(e.to_string()))?;
                if !evaluated_systems.insert(&target.system) {
                    return Err(RuntimeError::Composition(
                        "duplicate evaluated system".into(),
                    ));
                }
            }
            if !projects.insert(&target.project_id) {
                return Err(RuntimeError::Composition("duplicate build project".into()));
            }
        }
        if parsed
            .allow_operations
            .iter()
            .any(|op| op == "release.check" || op == "release.deploy")
            && parsed.build_targets.is_empty()
        {
            return Err(RuntimeError::Composition(
                "release authoring requires explicit build_targets".into(),
            ));
        }
        if parsed
            .allow_operations
            .iter()
            .any(|op| op == "release.inspect" || op.starts_with("eval.") || op.starts_with("gate."))
            && evaluated_systems.is_empty()
        {
            return Err(RuntimeError::Composition(
                "eval/gate operations require trusted evaluation_profile on a build target".into(),
            ));
        }
        let policy = Arc::new(SdkPolicy {
            build_targets: parsed.build_targets,
            allow_operations: parsed.allow_operations,
            background_targets: parsed.background_targets,
            attached_targets: parsed.attached_targets,
            compact_release_model_view: parsed.compact_release_model_view,
        });

        let mut catalog = ToolCatalog::new();
        for (spec, mcp_tool) in specs {
            let schema = scoped_schema::input_schema(spec);
            let validator = Arc::new(compile_validator(&schema)?);
            let dispatch = Arc::new(KernelSdkDispatch {
                service: Arc::clone(&self.service),
                spec,
                validator,
                policy: Arc::clone(&policy),
            });
            let description =
                scoped_schema::description_for_view(spec, policy.compact_release_model_view);
            catalog.insert(ToolEntry {
                definition: ToolDefinition::function(mcp_tool, Some(description), schema),
                dispatch,
            })?;
        }
        Ok(ModuleInstance::ToolPack(catalog))
    }
}
