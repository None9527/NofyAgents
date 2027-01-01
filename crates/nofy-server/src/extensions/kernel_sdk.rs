//! Unique contract-driven in-process SDK extension (`KernelSdkExtension` / `tool.kernel_sdk`).
//!
//! Mounts **0 HTTP routes** and registers the single declarative tool-pack factory
//! `tool.kernel_sdk`. Tool definitions, descriptions, schemas, and side-effect
//! annotations are projected 1:1 from [`nofy_protocol::lookup_operation`], so
//! in-process LLM tool calls are 100% isomorphic to CLI (`nofy`) and MCP (`nofy mcp`).
//!
//! All execution runs in-process over a cycle-free [`WeakKernelContext`] with
//! strict [`RunContext`] session/run lineage and target authorization fences.

mod candidate;
mod evolution;
mod scoped_schema;
pub use candidate::BuildTargetConfig;
use evolution::EvolutionService;
pub use evolution::{CampaignBudgetEnvelope, EvolutionCampaign, EvolutionProfile};

use crate::extensions::authoring::{self, ArchiveCache, factory_kinds};
use axum::http::HeaderMap;
use nofy_agent_host::{
    HostError, Result,
    extension::{
        BootstrapContext, ExtensionLifecycle, ExtensionRoutes, HostExtension, KernelContext,
        WeakKernelContext, structured_error,
    },
};
use nofy_agent_project::{ProjectStore, TemplateRegistry, repository::ModuleStore};
use nofy_agent_runtime::{
    Error as RuntimeError, RunContext, ToolCatalog, ToolEntry,
    events::RunLineage,
    registry::{ModuleDescriptor, ModuleFactory, ModuleInstance, ModuleKind},
    supervisor::WorkCaller,
    system::{ProgramDefinition, SystemBundle},
    tasks::Scope as TaskScope,
    tools::AdvertisedTools,
};
use nofy_protocol::{
    ErrorCode, ExactU64, OperationSpec, PackageInitInput, PackageInspectInput, PackageListInput,
    PackageReposInput, ProjectCreateInput, ProjectDeleteInput, ProjectExportInput,
    ProjectInspectInput, ProjectListInput, ProjectPatchInput, RunControlAction, RunControlInput,
    RunInputKind, RunInputRequest, RunInspectInput, RunListInput, RunScope, RunStartInput,
    RunWaitInput, SchemaInput,
};
use nofy_tool::{
    runtime::{
        ToolCallContext, ToolDispatch, ToolError, ToolStream, TypedToolOutput,
        dispatch::ApprovalEffect, extract_content_blocks, terminal_only,
    },
    types::ToolDefinition,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, RwLock},
};
use tokio_util::sync::CancellationToken;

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

    fn matches(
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

fn validate_target_token(value: &str, label: &str) -> std::result::Result<(), RuntimeError> {
    if value.trim().is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
        return Err(RuntimeError::Composition(format!(
            "{label} must be 1..=256 non-control characters"
        )));
    }
    Ok(())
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

#[derive(Default)]
struct ContextSlots {
    lifecycle: WeakKernelContext,
    router: WeakKernelContext,
}

struct KernelSdkService {
    projects: ProjectStore,
    module_store: ModuleStore,
    templates: Option<TemplateRegistry>,
    archive_cache: Arc<ArchiveCache>,
    contexts: RwLock<ContextSlots>,
    evolution: Option<EvolutionService>,
}

impl KernelSdkService {
    fn new(
        projects: ProjectStore,
        module_store: ModuleStore,
        templates: Option<TemplateRegistry>,
    ) -> Self {
        Self {
            projects,
            module_store,
            templates,
            archive_cache: Arc::new(ArchiveCache::new()),
            contexts: RwLock::new(ContextSlots::default()),
            evolution: None,
        }
    }

    fn evolution(&self) -> Result<&EvolutionService> {
        self.evolution.as_ref().ok_or_else(|| {
            forbidden(
                "evolution_profile_unavailable",
                "no trusted evolution profiles are mounted",
            )
        })
    }

    fn bind_lifecycle(&self, weak: WeakKernelContext) {
        if let Ok(mut guard) = self.contexts.write() {
            guard.lifecycle = weak;
        }
    }

    fn bind_router(&self, weak: WeakKernelContext) {
        if let Ok(mut guard) = self.contexts.write() {
            guard.router = weak;
        }
    }

    fn upgrade_context(&self) -> Result<KernelContext> {
        let guard = self
            .contexts
            .read()
            .map_err(|_| HostError::Unavailable("kernel SDK context unavailable".into()))?;
        guard
            .lifecycle
            .upgrade()
            .or_else(|_| guard.router.upgrade())
    }
}

/// Unique Layer 4 `HostExtension` mounting 0 HTTP routes and registering `tool.kernel_sdk`.
#[derive(Clone)]
pub struct KernelSdkExtension {
    service: Arc<KernelSdkService>,
}

impl KernelSdkExtension {
    pub fn new(
        projects: ProjectStore,
        module_store: ModuleStore,
        templates: Option<TemplateRegistry>,
    ) -> Self {
        Self {
            service: Arc::new(KernelSdkService::new(projects, module_store, templates)),
        }
    }

    pub fn with_evolution(
        mut self,
        engine: nofy_agent_eval::EvalEngine,
        profiles: Vec<EvolutionProfile>,
    ) -> Result<Self> {
        let service = Arc::get_mut(&mut self.service)
            .ok_or_else(|| HostError::Invalid("SDK service already shared".into()))?;
        service.evolution = Some(EvolutionService::new(engine, profiles)?);
        Ok(self)
    }
}

#[async_trait::async_trait]
impl HostExtension for KernelSdkExtension {
    fn name(&self) -> &'static str {
        "kernel_sdk"
    }

    fn register_factories(
        &self,
        _ctx: &BootstrapContext,
        reg: &mut nofy_agent_runtime::registry::ModuleRegistry,
    ) -> Result<()> {
        reg.register_factory(Arc::new(KernelSdkFactory {
            service: Arc::clone(&self.service),
        }))?;
        Ok(())
    }

    fn routes(&self, ctx: KernelContext) -> ExtensionRoutes {
        self.service.bind_router(ctx.downgrade());
        ExtensionRoutes::default()
    }

    fn lifecycle(&self, ctx: KernelContext, _shutdown: CancellationToken) -> ExtensionLifecycle {
        self.service.bind_lifecycle(ctx.downgrade());
        ExtensionLifecycle::default()
    }
}

struct KernelSdkFactory {
    service: Arc<KernelSdkService>,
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

struct SdkPolicy {
    build_targets: Vec<BuildTargetConfig>,
    allow_operations: Vec<String>,
    background_targets: Vec<BackgroundTargetConfig>,
    attached_targets: Vec<String>,
    compact_release_model_view: bool,
}

struct KernelSdkDispatch {
    service: Arc<KernelSdkService>,
    spec: &'static OperationSpec,
    validator: Arc<jsonschema::Validator>,
    policy: Arc<SdkPolicy>,
}

#[async_trait::async_trait]
impl ToolDispatch for KernelSdkDispatch {
    fn scoped_parameters(
        &self,
        context: &nofy_tool::runtime::TypedExtensions,
        call: Option<&Value>,
    ) -> Option<Value> {
        if self.spec.operation == "run.control" {
            // Advertise only agent-callable control actions (cancel/resume/retry_model)
            // while keeping full DTO validation on calls so operator-only actions fail
            // closed in handle_run_control with explicit structured denial reasons.
            return if call.is_none() {
                scoped_schema::advertised_input_schema(self.spec)
            } else {
                None
            };
        }
        if self.spec.operation != "run.start" {
            return None;
        }
        let selected = match call {
            Some(args) if args.get("scope")?.as_str()? == "attached" => {
                Some(args.get("tool")?.as_str()?)
            }
            Some(_) => return None,
            None => None,
        };
        let targets = context.get::<TaskScope>()?;
        let advertised = context.get::<AdvertisedTools>();
        let schemas: Vec<_> = self
            .policy
            .attached_targets
            .iter()
            .filter(|name| selected.is_none_or(|target| name.as_str() == target))
            .filter(|name| {
                // On catalog advertisement (call == None), omit duplicating schemas of
                // attached targets already advertised top-level in the same tool catalog.
                // On actual calls (call == Some), always supply the target's full schema
                // for coercion and strict validation.
                call.is_some()
                    || advertised
                        .as_ref()
                        .is_none_or(|tools| !tools.0.contains(name.as_str()))
            })
            .filter_map(|name| {
                targets
                    .drivers()
                    .get(name)
                    .map(|driver| (name, &driver.definition.function.parameters))
            })
            .collect();
        let mut schema = self.spec.input_schema();
        match schemas.as_slice() {
            [] => return None,
            [(_, parameters)] if call.is_some() || self.policy.attached_targets.len() == 1 => {
                *schema.pointer_mut("/properties/arguments")? = (*parameters).clone()
            }
            _ => {
                let conditions = schemas.iter().map(|(name, parameters)| json!({
                    "if":{"properties":{"scope":{"const":"attached"},"tool":{"const":name}},"required":["scope","tool"]},
                    "then":{"properties":{"arguments":parameters}}
                })).collect();
                schema
                    .as_object_mut()?
                    .insert("allOf".into(), Value::Array(conditions));
            }
        }
        Some(schema)
    }

    fn approval_effect(&self) -> ApprovalEffect {
        if self.spec.read_only {
            ApprovalEffect::ReadOnly
        } else {
            ApprovalEffect::Unknown
        }
    }

    fn is_live_wait_result(&self, args: &Value, result: &Value, context: &ToolCallContext) -> bool {
        self.spec.operation == "run.wait"
            && context
                .get::<RunContext>()
                .is_some_and(|run| sdk_live_wait(args, result, &run.run_id))
    }

    fn requires_operation_slot(
        &self,
        context: &nofy_tool::runtime::context::TypedExtensions,
        args: &Value,
    ) -> bool {
        // Observing existing work or requesting its cancellation cannot
        // dispatch new physical work. Count logical calls without acquiring
        // the very capacity they must observe or release. Resume/retry/start
        // retain ordinary admission; authorization is still checked by the
        // handlers. Preserve the accounting of older frozen task scopes.
        let coordination = matches!(self.spec.operation, "run.list" | "run.inspect" | "run.wait")
            || (self.spec.operation == "run.control"
                && serde_json::from_value::<RunControlInput>(args.clone())
                    .is_ok_and(|input| input.action == RunControlAction::Cancel));
        !(coordination
            && context
                .get::<TaskScope>()
                .is_some_and(|scope| scope.supports_passive_waits()))
    }

    async fn call(
        &self,
        id: nofy_tool::protocol::ToolId,
        args: Value,
        context: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        let result = self.execute(args, context).await;
        terminal_only(
            result
                .map(|value| {
                    sdk_tool_output(
                        id,
                        value,
                        self.spec.operation,
                        self.policy.compact_release_model_view,
                    )
                })
                .map_err(host_error_to_tool_error),
        )
    }
}

/// Only the SDK adapter interprets its own wait contract. A deliberate
/// blocking wait with live work is not failed progress, even when the
/// observed status has not changed. Empty/short polls and observations of
/// terminal or paused tasks still take the ordinary repeat path.
fn sdk_live_wait(args: &Value, result: &Value, caller_run: &str) -> bool {
    let Ok(wait) = serde_json::from_value::<RunWaitInput>(args.clone()) else {
        return false;
    };
    // Very short polling is not an efficient wait. This is not a hard
    // admission limit: such calls still run and new observations count.
    if wait.timeout_ms.is_none_or(|ms| ms < 1000) {
        return false;
    }
    let Some(target) = wait
        .run_id
        .as_deref()
        .filter(|id| *id != "_" && *id != caller_run)
    else {
        return false;
    };
    if result.get("task_id").and_then(Value::as_str) == Some(target) {
        return result.get("status").and_then(Value::as_str) == Some("running");
    }
    // Managed settled waits return a real Host work observation. Avoid
    // exempting a self-wait or a session/event/changes query without proof.
    result.get("mode").and_then(Value::as_str) == Some("settled")
        && result.get("settled").and_then(Value::as_bool) == Some(false)
        && result
            .get("run_id")
            .and_then(Value::as_str)
            .is_some_and(|id| id == target && id != caller_run)
        && matches!(
            result.pointer("/status/run/status").and_then(Value::as_str),
            Some("queued" | "running")
        )
}

/// The provider-facing view is not the receipt. Preserve the authorized full
/// bundle in the structured value for replay, audit and operator extraction,
/// while avoiding repeated inclusion of giant locked source files in a
/// long authoring turn. Existing configurations retain their original view.
fn sdk_tool_output(
    id: nofy_tool::protocol::ToolId,
    value: Value,
    operation: &str,
    compact_release_model_view: bool,
) -> TypedToolOutput {
    if compact_release_model_view
        && matches!(operation, "release.check" | "release.deploy")
        && let Some(modules) = value
            .pointer("/bundle/document/modules")
            .and_then(Value::as_array)
        && let Some(object) = value.as_object()
    {
        let mut view: serde_json::Map<String, Value> = object
            .iter()
            .filter(|(key, _)| key.as_str() != "bundle")
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        view.insert(
            "modules".into(),
            json!(
                modules
                    .iter()
                    .map(|m| json!({"reference":m.get("reference"),"factory":m.get("factory")}))
                    .collect::<Vec<_>>()
            ),
        );
        view.insert("model_view".into(), json!("compact_release_receipt"));
        view.insert("full_bundle_retained".into(), json!(true));
        let model_output = extract_content_blocks(&Value::Object(view));
        return TypedToolOutput {
            tool_id: id,
            direct_result_proof: None,
            value,
            model_output,
        };
    }
    TypedToolOutput::from_value(id, value)
}

fn host_error_to_tool_error(error: HostError) -> ToolError {
    match error {
        HostError::Invalid(message) => ToolError::invalid_arguments(message),
        HostError::Structured {
            code,
            message,
            details,
        } => {
            let mut err = match code {
                ErrorCode::Invalid | ErrorCode::LocalInput => ToolError::invalid_arguments(message),
                _ => ToolError::custom("kernel_sdk", message),
            };
            let mut payload = serde_json::Map::new();
            payload.insert("code".into(), json!(code));
            if !details.is_null() {
                payload.insert("details".into(), details);
            }
            err.details = Some(Value::Object(payload));
            err
        }
        other => ToolError::custom("kernel_sdk", other.to_string()),
    }
}

fn append_attached_page(listed: &mut Value, mut page: Value) -> Result<()> {
    let object = listed
        .as_object_mut()
        .ok_or_else(|| HostError::Unavailable("run list must be an object".into()))?;
    let fields = page
        .as_object_mut()
        .ok_or_else(|| HostError::Unavailable("attached task page must be an object".into()))?;
    let tasks = fields
        .remove("tasks")
        .filter(Value::is_array)
        .ok_or_else(|| HostError::Unavailable("attached task page missing descriptors".into()))?;
    let more = fields
        .get("has_more")
        .and_then(Value::as_bool)
        .ok_or_else(|| {
            HostError::Unavailable("attached task page missing continuation status".into())
        })?;
    let next = match (more, fields.get("next_cursor")) {
        (true, Some(cursor)) => Some(cursor.as_u64().filter(|cursor| *cursor != 0).ok_or_else(
            || HostError::Unavailable("attached task page missing continuation cursor".into()),
        )?),
        (false, Some(Value::Null) | None) => None,
        _ => {
            return Err(HostError::Unavailable(
                "attached task page continuation disagrees".into(),
            ));
        }
    };
    object.insert("attached_tasks".into(), tasks);
    object.insert("attached_has_more".into(), json!(more));
    if let Some(cursor) = next {
        object.insert(
            "attached_next_cursor".into(),
            json!(format!("attached-v1:{cursor}")),
        );
    }
    Ok(())
}

fn parse_dto<T: serde::de::DeserializeOwned>(value: Value) -> Result<T> {
    serde_json::from_value(value).map_err(|err| HostError::Invalid(err.to_string()))
}

fn forbidden(reason: &str, message: impl Into<String>) -> HostError {
    structured_error(ErrorCode::Forbidden, message, json!({ "reason": reason }))
}

fn ensure_root_run(run_ctx: &RunContext) -> Result<()> {
    if run_ctx
        .capabilities
        .get::<RunLineage>()
        .is_some_and(|lineage| lineage.root_run_id != run_ctx.run_id)
    {
        return Err(forbidden(
            "child_run_scope_denied",
            "nested child runs cannot invoke run management operations",
        ));
    }
    Ok(())
}

async fn verify_run_lineage(
    ctx: &KernelContext,
    caller: &WorkCaller,
    target_id: &str,
) -> Result<String> {
    let root = match ctx.runtime_queries().locate_work(target_id).await? {
        Some(found) => found,
        None => ctx.runtime_queries().work_root_run(target_id).await?,
    };
    if !ctx
        .runtime_queries()
        .work_scope_allows(caller.run_id(), &root)
        .await?
    {
        return Err(forbidden(
            "run_lineage_denied",
            format!("run `{target_id}` is outside the current session/run lineage"),
        ));
    }
    Ok(root)
}

fn program_kind(bundle: &SystemBundle, program: &str) -> Option<&'static str> {
    match bundle.document.programs.get(program)? {
        ProgramDefinition::Agent { .. } => Some("agent"),
        ProgramDefinition::Workflow { .. } => Some("workflow"),
        ProgramDefinition::Tool { .. } | ProgramDefinition::Event { .. } => None,
    }
}

impl KernelSdkDispatch {
    async fn execute(&self, args: Value, tool_ctx: ToolCallContext) -> Result<Value> {
        if let Some(first_error) = self.validator.iter_errors(&args).next() {
            return Err(HostError::Invalid(format!(
                "invalid arguments for {} at `{}`: {}",
                self.spec.operation,
                first_error.instance_path(),
                first_error
            )));
        }

        let run_ctx = tool_ctx
            .get::<RunContext>()
            .ok_or_else(|| forbidden("missing_run_context", "kernel SDK requires RunContext"))?
            .clone();

        match self.spec.operation {
            "describe" => self.handle_describe(),
            "schema" => {
                let ctx = self.service.upgrade_context()?;
                let req: SchemaInput = parse_dto(args)?;
                let mut result = ctx.schema_for_request(&HeaderMap::new(), &req).await?;
                if let Some(operation) = req.operation.as_deref()
                    && self
                        .policy
                        .allow_operations
                        .iter()
                        .any(|op| op == operation)
                    && scoped_schema::is_scoped(operation)
                    && let Some(spec) = nofy_protocol::lookup_operation(operation)
                    && let Some(obj) = result.as_object_mut()
                {
                    obj.insert(
                        "input_schema".into(),
                        scoped_schema::advertised_input_schema(spec)
                            .unwrap_or_else(|| scoped_schema::input_schema(spec)),
                    );
                    obj.insert(
                        "summary".into(),
                        json!(scoped_schema::description_for_view(
                            spec,
                            self.policy.compact_release_model_view
                        )),
                    );
                }
                Ok(result)
            }
            "run.start" => self.handle_run_start(args, &run_ctx, &tool_ctx).await,
            "run.list" => self.handle_run_list(args, &run_ctx, &tool_ctx).await,
            "run.inspect" => self.handle_run_inspect(args, &run_ctx, &tool_ctx).await,
            "run.wait" => self.handle_run_wait(args, &run_ctx, &tool_ctx).await,
            "run.input" => self.handle_run_input(args, &run_ctx).await,
            "run.control" => self.handle_run_control(args, &run_ctx, &tool_ctx).await,
            "package.repos" => {
                let req: PackageReposInput = parse_dto(args)?;
                authoring::op_package_repos(self.service.module_store.clone(), req).await
            }
            "package.list" => {
                let req: PackageListInput = parse_dto(args)?;
                authoring::op_package_list(self.service.module_store.clone(), req).await
            }
            "package.inspect" => {
                let req: PackageInspectInput = parse_dto(args)?;
                authoring::op_package_inspect(self.service.module_store.clone(), req).await
            }
            "package.init" => {
                let req: PackageInitInput = parse_dto(args)?;
                authoring::op_package_init(req).await
            }
            "project.list" => {
                let ctx = self.service.upgrade_context()?;
                if !self.policy.build_targets.is_empty() {
                    ensure_root_run(&run_ctx)?;
                    let req: ProjectListInput = parse_dto(args)?;
                    let mut ids: Vec<_> = self
                        .policy
                        .build_targets
                        .iter()
                        .map(|t| &t.project_id)
                        .collect();
                    ids.sort();
                    let limit = req.limit.unwrap_or(32);
                    if !(1..=128).contains(&limit) {
                        return Err(HostError::Invalid("project page limit out of range".into()));
                    }
                    let mut items = Vec::new();
                    for id in ids
                        .into_iter()
                        .filter(|id| req.after.as_ref().is_none_or(|after| *id > after))
                    {
                        match authoring::op_inspect_project(
                            self.service.projects.clone(),
                            self.service.module_store.clone(),
                            factory_kinds(ctx.registry()),
                            id.clone(),
                        )
                        .await
                        {
                            Ok(value) => items.push(value),
                            Err(
                                HostError::NotFound
                                | HostError::Structured {
                                    code: ErrorCode::NotFound,
                                    ..
                                },
                            ) => continue,
                            Err(e) => return Err(e),
                        }
                        if items.len() as u64 == limit {
                            break;
                        }
                    }
                    let cursor = if items.len() as u64 == limit {
                        items.last().and_then(|v| v.get("project_id")).cloned()
                    } else {
                        None
                    };
                    return Ok(
                        json!({"projects":items,"next_cursor":cursor,"build_targets":self.policy.build_targets}),
                    );
                }
                let req: ProjectListInput = parse_dto(args)?;
                authoring::op_list_projects(
                    self.service.projects.clone(),
                    self.service.module_store.clone(),
                    factory_kinds(ctx.registry()),
                    req,
                )
                .await
            }
            "project.create" => {
                let ctx = self.service.upgrade_context()?;
                let req: ProjectCreateInput = parse_dto(args)?;
                candidate::authorize_project(
                    &self.policy.build_targets,
                    &req.project_id,
                    &run_ctx,
                )?;
                authoring::op_create_project(
                    self.service.projects.clone(),
                    self.service.templates.clone(),
                    self.service.module_store.clone(),
                    factory_kinds(ctx.registry()),
                    req,
                )
                .await
            }
            "project.inspect" => {
                let ctx = self.service.upgrade_context()?;
                let req: ProjectInspectInput = parse_dto(args)?;
                candidate::authorize_project(
                    &self.policy.build_targets,
                    &req.project_id,
                    &run_ctx,
                )?;
                authoring::op_inspect_project(
                    self.service.projects.clone(),
                    self.service.module_store.clone(),
                    factory_kinds(ctx.registry()),
                    req.project_id,
                )
                .await
            }
            "project.patch" => {
                let ctx = self.service.upgrade_context()?;
                let req: ProjectPatchInput = parse_dto(args)?;
                candidate::authorize_project(
                    &self.policy.build_targets,
                    &req.project_id,
                    &run_ctx,
                )?;
                authoring::op_patch_project(
                    self.service.projects.clone(),
                    self.service.module_store.clone(),
                    factory_kinds(ctx.registry()),
                    req,
                )
                .await
            }
            "project.export" => {
                let req: ProjectExportInput = parse_dto(args)?;
                candidate::authorize_project(
                    &self.policy.build_targets,
                    &req.project_id,
                    &run_ctx,
                )?;
                authoring::op_export_project(
                    self.service.projects.clone(),
                    self.service.module_store.clone(),
                    Arc::clone(&self.service.archive_cache),
                    req,
                )
                .await
            }
            "project.delete" => {
                let req: ProjectDeleteInput = parse_dto(args)?;
                candidate::authorize_project(
                    &self.policy.build_targets,
                    &req.project_id,
                    &run_ctx,
                )?;
                authoring::op_delete_project(
                    self.service.projects.clone(),
                    req.project_id,
                    req.expected_revision,
                )
                .await
            }
            "release.check" => {
                let ctx = self.service.upgrade_context()?;
                candidate::check(&ctx, &self.policy.build_targets, parse_dto(args)?, &run_ctx).await
            }
            "release.deploy" => {
                let ctx = self.service.upgrade_context()?;
                candidate::publish(&ctx, &self.policy.build_targets, parse_dto(args)?, &run_ctx)
                    .await
            }
            "release.inspect" => {
                let ctx = self.service.upgrade_context()?;
                self.service
                    .evolution()?
                    .export_accepted(&ctx, &self.policy.build_targets, parse_dto(args)?, &run_ctx)
                    .await
            }
            "eval.run" => {
                let ctx = self.service.upgrade_context()?;
                self.service
                    .evolution()?
                    .submit(&ctx, &self.policy.build_targets, parse_dto(args)?, &run_ctx)
                    .await
            }
            "eval.inspect" => {
                self.service
                    .evolution()?
                    .inspect(&self.policy.build_targets, parse_dto(args)?, &run_ctx)
                    .await
            }
            "gate.promote" => {
                let ctx = self.service.upgrade_context()?;
                self.service
                    .evolution()?
                    .promote(&ctx, &self.policy.build_targets, parse_dto(args)?, &run_ctx)
                    .await
            }
            "gate.status" => {
                self.service
                    .evolution()?
                    .status(&self.policy.build_targets, parse_dto(args)?, &run_ctx)
                    .await
            }
            "gate.abort" => {
                self.service
                    .evolution()?
                    .abort(&self.policy.build_targets, parse_dto(args)?, &run_ctx)
                    .await
            }
            other => Err(forbidden(
                "operation_not_allowed",
                format!("operation `{other}` is not supported by in-process tool.kernel_sdk"),
            )),
        }
    }

    fn handle_describe(&self) -> Result<Value> {
        let mut protocol = nofy_protocol::kernel_protocol_value().map_err(|err| {
            HostError::Unavailable(format!("protocol serialization failed: {err}"))
        })?;
        let operations: Vec<_> = self
            .policy
            .allow_operations
            .iter()
            .filter_map(|op| {
                nofy_protocol::lookup_operation(op).map(|spec| {
                    let mut exported = spec.to_export();
                    exported.summary = scoped_schema::description_for_view(
                        spec,
                        self.policy.compact_release_model_view,
                    )
                    .to_owned();
                    exported
                })
            })
            .collect();
        if let Some(obj) = protocol.as_object_mut() {
            obj.insert("operations".into(), json!(operations));
            obj.insert(
                "attached_targets".into(),
                json!(self.policy.attached_targets),
            );
            obj.insert(
                "background_targets".into(),
                json!(self.policy.background_targets),
            );
            obj.insert("build_targets".into(), json!(self.policy.build_targets));
            if let Some(evolution) = &self.service.evolution {
                obj.insert(
                    "evolution_profiles".into(),
                    json!(evolution.describe(&self.policy.build_targets)),
                );
            }
        }
        Ok(protocol)
    }

    async fn handle_run_start(
        &self,
        args: Value,
        run_ctx: &RunContext,
        tool_ctx: &ToolCallContext,
    ) -> Result<Value> {
        ensure_root_run(run_ctx)?;
        let input: RunStartInput = parse_dto(args)?;
        let scope = input.scope.unwrap_or_default();
        match scope {
            RunScope::Standalone => Err(forbidden(
                "standalone_forbidden",
                "in-process kernel SDK cannot start standalone runs; use scope \"attached\" or \"background\"",
            )),
            RunScope::Attached => self.start_attached_run(input, tool_ctx).await,
            RunScope::Background => self.start_background_run(input, run_ctx, tool_ctx).await,
        }
    }

    async fn start_attached_run(
        &self,
        input: RunStartInput,
        tool_ctx: &ToolCallContext,
    ) -> Result<Value> {
        let tool = input
            .tool
            .as_deref()
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                HostError::Invalid("run.start with scope=\"attached\" requires `tool`".into())
            })?;
        if !self
            .policy
            .attached_targets
            .iter()
            .any(|allowed| allowed == tool)
        {
            return Err(forbidden(
                "attached_target_denied",
                format!("attached target tool `{tool}` is not authorized in attached_targets"),
            ));
        }
        let task_scope = tool_ctx
            .get::<TaskScope>()
            .ok_or_else(|| HostError::Unavailable("attached task scope is unavailable".into()))?;
        let target = task_scope.drivers().get(tool).ok_or_else(|| {
            forbidden(
                "attached_driver_unavailable",
                format!("attached target tool `{tool}` is not a resumable driver in this run"),
            )
        })?;
        let task_id = input
            .run_id
            .as_deref()
            .or(input.idempotency_key.as_deref())
            .unwrap_or(tool_ctx.call_id.as_str());
        let arguments = input.arguments.map(|v| v.0).unwrap_or_else(|| json!({}));
        if let Err(error) = nofy_agent_runtime::settings::validate_json_value(
            &target.definition.function.parameters,
            &arguments,
        ) {
            return Err(structured_error(
                ErrorCode::Invalid,
                format!("invalid tool arguments: arguments for attached target {tool}: {error}"),
                json!({"field":"arguments","target":tool,"expected":target.definition.function.parameters}),
            ));
        }
        let mut launched = task_scope.spawn(task_id, tool, arguments, tool_ctx).await?;
        if let Some(obj) = launched.as_object_mut() {
            obj.insert("scope".into(), json!("attached"));
            obj.entry("run_id".to_owned())
                .or_insert_with(|| json!(task_id));
        }
        Ok(launched)
    }

    async fn start_background_run(
        &self,
        input: RunStartInput,
        run_ctx: &RunContext,
        tool_ctx: &ToolCallContext,
    ) -> Result<Value> {
        let ctx = self.service.upgrade_context()?;
        let caller = WorkCaller::from_context(run_ctx).ok_or_else(|| {
            forbidden(
                "unsupervised_caller",
                "background runs require a supervised root run context",
            )
        })?;
        let caller_session = ctx.runtime_queries().work_session(caller.run_id()).await?;
        if let Some(explicit_session) = input.session_id.as_deref()
            && caller_session.as_deref() != Some(explicit_session)
        {
            return Err(forbidden(
                "cross_session_denied",
                "background run cannot target a different session_id",
            ));
        }
        let session_id = caller_session.ok_or_else(|| {
            HostError::Invalid("background runs require a session-scoped parent run".into())
        })?;
        let managed = ctx
            .runtime_queries()
            .managed_run(caller.run_id())
            .await?
            .ok_or(HostError::NotFound)?;

        let program = input
            .program
            .as_deref()
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                HostError::Invalid("run.start with scope=\"background\" requires `program`".into())
            })?;
        let target_system = input
            .system
            .as_deref()
            .unwrap_or(managed.request.system.as_str());
        let target_release = input
            .release
            .as_deref()
            .unwrap_or(managed.request.release.as_str());

        let authorized = self.policy.background_targets.iter().any(|target| {
            target.matches(
                &managed.request.system,
                &managed.request.release,
                target_system,
                target_release,
                program,
            )
        });
        if !authorized {
            return Err(forbidden(
                "background_target_denied",
                format!(
                    "background target ({target_system}, {target_release}, {program}) is not authorized in background_targets"
                ),
            ));
        }
        if target_system == managed.request.system
            && target_release == managed.request.release
            && program == managed.request.program
        {
            return Err(forbidden(
                "self_background_target_denied",
                "a program cannot launch itself as a background target in the same release",
            ));
        }

        let bundle = ctx.control().export(target_release).await?;
        if bundle.document.name != target_system {
            return Err(forbidden(
                "background_target_system_mismatch",
                "target release does not belong to target system",
            ));
        }
        if program_kind(&bundle, program).is_none() {
            return Err(forbidden(
                "background_target_unsupported_kind",
                "background targets must be agent or workflow programs",
            ));
        }

        let registry = ctx.registry().clone();
        let system = tokio::task::spawn_blocking(move || bundle.restore(&registry))
            .await
            .map_err(|err| HostError::Unavailable(err.to_string()))??;
        let compiled = system.program(program)?;
        let _leases = ctx.admit_program(compiled).await?;

        let inherited_approval_mode = managed.request.approval_mode.and_then(|mode| {
            serde_json::to_value(mode)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
        });
        if let Some(requested_raw) = input.approval_mode.as_deref() {
            let parsed_requested = serde_json::from_value::<
                nofy_agent_runtime::supervisor::ApprovalMode,
            >(Value::String(requested_raw.to_owned()))
            .ok();
            if parsed_requested.is_none() || parsed_requested != managed.request.approval_mode {
                return Err(forbidden(
                    "approval_mode_override_denied",
                    "in-process run.start cannot override or weaken approval_mode",
                ));
            }
        }
        let scoped_input = RunStartInput {
            scope: Some(RunScope::Background),
            system: Some(target_system.to_owned()),
            release: Some(target_release.to_owned()),
            program: Some(program.to_owned()),
            session_id: Some(session_id.clone()),
            tool: None,
            arguments: None,
            text: input.text,
            attachments: input.attachments,
            parameters: input.parameters,
            run_id: input.run_id,
            thread_id: input.thread_id,
            approval_mode: inherited_approval_mode,
            idempotency_key: input
                .idempotency_key
                .or_else(|| Some(tool_ctx.call_id.as_str().to_owned())),
        };
        let parent_run_id = caller.run_id().to_owned();
        ctx.start_run_in_process(
            scoped_input,
            Some(session_id),
            Some(parent_run_id),
            Some(caller),
        )
        .await
    }

    async fn handle_run_list(
        &self,
        args: Value,
        run_ctx: &RunContext,
        tool_ctx: &ToolCallContext,
    ) -> Result<Value> {
        ensure_root_run(run_ctx)?;
        let mut input: RunListInput = parse_dto(args)?;
        if input.targets == Some(true) {
            return self.list_authorized_targets(run_ctx, tool_ctx).await;
        }
        let ctx = self.service.upgrade_context()?;
        let caller = WorkCaller::from_context(run_ctx).ok_or_else(|| {
            forbidden(
                "unsupervised_caller",
                "run.list requires a supervised root run context",
            )
        })?;
        let own_session = ctx.runtime_queries().work_session(caller.run_id()).await?;
        if let Some(explicit_session) = input.session_id.as_deref()
            && own_session.as_deref() != Some(explicit_session)
        {
            return Err(forbidden(
                "cross_session_denied",
                "run.list cannot inspect another session_id",
            ));
        }
        if let Some(target_run) = input.run_id.as_deref() {
            verify_run_lineage(&ctx, &caller, target_run).await?;
        } else if input.session_id.is_none() {
            if let Some(session_id) = own_session {
                input.session_id = Some(session_id);
            } else {
                input.run_id = Some(caller.run_id().to_owned());
            }
        }
        // Reuse the existing opaque cursor field. Attached task pages are
        // independent of the Host work-tree cursor and belong to this caller.
        let attached_after = input
            .after
            .as_deref()
            .and_then(|cursor| cursor.strip_prefix("attached-v1:"));
        let attached_limit = usize::try_from(input.limit.unwrap_or(64))
            .map_err(|_| HostError::Invalid("invalid attached task page limit".into()))?;
        if let Some(cursor) = attached_after {
            let after = ExactU64::parse_canonical(cursor)
                .map(ExactU64::value)
                .map_err(|_| HostError::Invalid("invalid attached task cursor".into()))?;
            let scope = tool_ctx.get::<TaskScope>().ok_or_else(|| {
                HostError::Invalid("attached task cursor requires the original task scope".into())
            })?;
            let mut listed = json!({});
            let page = scope.list_page(after, attached_limit).await?;
            append_attached_page(&mut listed, page)?;
            return Ok(listed);
        }
        let mut listed = ctx.list_runs_in_process(input).await?;
        if let Some(task_scope) = tool_ctx.get::<TaskScope>() {
            let page = task_scope.list_page(0, attached_limit).await?;
            append_attached_page(&mut listed, page)?;
        }
        Ok(listed)
    }

    async fn list_authorized_targets(
        &self,
        run_ctx: &RunContext,
        tool_ctx: &ToolCallContext,
    ) -> Result<Value> {
        let mut attached = Vec::new();
        if let Some(task_scope) = tool_ctx.get::<TaskScope>() {
            let drivers = task_scope.drivers();
            for name in &self.policy.attached_targets {
                if let Some(entry) = drivers.get(name) {
                    attached.push(json!({
                        "tool": entry.definition.function.name,
                        "description": entry.definition.function.description,
                        "input_schema": entry.definition.function.parameters,
                    }));
                }
            }
        }

        let mut session_id: Option<String> = None;
        let mut background = Vec::new();
        if let Ok(ctx) = self.service.upgrade_context()
            && let Some(caller) = WorkCaller::from_context(run_ctx)
        {
            session_id = ctx.runtime_queries().work_session(caller.run_id()).await?;
            let managed = ctx.runtime_queries().managed_run(caller.run_id()).await?;
            let mut bundles: BTreeMap<String, SystemBundle> = BTreeMap::new();
            for target in &self.policy.background_targets {
                let target_system = match (target.system(), managed.as_ref()) {
                    (Some(sys), _) => sys,
                    (None, Some(m)) => m.request.system.as_str(),
                    (None, None) => continue,
                };
                let target_release = match (target.release(), managed.as_ref()) {
                    (Some(rel), _) => rel,
                    (None, Some(m)) => m.request.release.as_str(),
                    (None, None) => continue,
                };
                if let Some(m) = managed.as_ref()
                    && target_system == m.request.system
                    && target_release == m.request.release
                    && target.program() == m.request.program
                {
                    continue;
                }
                if !bundles.contains_key(target_release)
                    && let Ok(bundle) = ctx.control().export(target_release).await
                {
                    bundles.insert(target_release.to_owned(), bundle);
                }
                let Some(bundle) = bundles.get(target_release) else {
                    continue;
                };
                if bundle.document.name != target_system {
                    continue;
                }
                let Some(kind) = program_kind(bundle, target.program()) else {
                    continue;
                };
                let parameters_schema =
                    if let Some(ProgramDefinition::Workflow { document, .. }) =
                        bundle.document.programs.get(target.program())
                    {
                        document
                            .workflows
                            .iter()
                            .find(|spec| spec.reference == document.entry)
                            .map(|spec| &spec.input_schema)
                    } else {
                        None
                    };
                background.push(json!({
                    "system": target_system,
                    "release": target_release,
                    "program": target.program(),
                    "kind": kind,
                    "accepts_message": kind == "agent",
                    "parameters_schema": parameters_schema,
                }));
            }
        }

        Ok(json!({
            "session_id": session_id,
            "background": background,
            "attached": attached,
        }))
    }

    async fn handle_run_inspect(
        &self,
        args: Value,
        run_ctx: &RunContext,
        tool_ctx: &ToolCallContext,
    ) -> Result<Value> {
        ensure_root_run(run_ctx)?;
        let input: RunInspectInput = parse_dto(args)?;
        if let Some(task_scope) = tool_ctx.get::<TaskScope>()
            && task_scope.contains(&input.run_id).await?
        {
            return Ok(task_scope.read(Some(&input.run_id), 0).await?);
        }
        let ctx = self.service.upgrade_context()?;
        let caller = WorkCaller::from_context(run_ctx).ok_or_else(|| {
            forbidden(
                "unsupervised_caller",
                "run.inspect requires a supervised root run context",
            )
        })?;
        verify_run_lineage(&ctx, &caller, &input.run_id).await?;
        ctx.inspect_run(&input.run_id, input.view.unwrap_or_default())
            .await
    }

    async fn handle_run_wait(
        &self,
        args: Value,
        run_ctx: &RunContext,
        tool_ctx: &ToolCallContext,
    ) -> Result<Value> {
        ensure_root_run(run_ctx)?;
        let mut input: RunWaitInput = parse_dto(args)?;
        if let Some(target_run) = input.run_id.as_deref()
            && target_run != "_"
            && let Some(task_scope) = tool_ctx.get::<TaskScope>()
            && task_scope.contains(target_run).await?
        {
            let waited = task_scope
                .read(Some(target_run), input.timeout_ms.unwrap_or(0))
                .await?;
            return Ok(waited);
        }
        let ctx = self.service.upgrade_context()?;
        let caller = WorkCaller::from_context(run_ctx).ok_or_else(|| {
            forbidden(
                "unsupervised_caller",
                "run.wait requires a supervised root run context",
            )
        })?;
        let own_session = ctx.runtime_queries().work_session(caller.run_id()).await?;
        if let Some(explicit_session) = input.session_id.as_deref()
            && own_session.as_deref() != Some(explicit_session)
        {
            return Err(forbidden(
                "cross_session_denied",
                "run.wait cannot observe another session_id",
            ));
        }
        if let Some(target_run) = input.run_id.as_deref()
            && target_run != "_"
        {
            verify_run_lineage(&ctx, &caller, target_run).await?;
        } else if input.session_id.is_none() {
            if let Some(session_id) = own_session {
                input.session_id = Some(session_id);
            } else {
                input.run_id = Some(caller.run_id().to_owned());
            }
        }
        ctx.wait_run_in_process(input).await
    }

    async fn handle_run_input(&self, args: Value, run_ctx: &RunContext) -> Result<Value> {
        ensure_root_run(run_ctx)?;
        let input: RunInputRequest = parse_dto(args)?;
        if input.kind == RunInputKind::HostTool {
            return Err(forbidden(
                "host_tool_input_denied",
                "host_tool inputs cannot be injected in-process",
            ));
        }
        let ctx = self.service.upgrade_context()?;
        let caller = WorkCaller::from_context(run_ctx).ok_or_else(|| {
            forbidden(
                "unsupervised_caller",
                "run.input requires a supervised root run context",
            )
        })?;
        let root = match ctx.runtime_queries().locate_work(&input.run_id).await? {
            Some(found) => found,
            None => ctx.runtime_queries().work_root_run(&input.run_id).await?,
        };
        if root == caller.run_id() {
            let Some(child_id) = input
                .target_run_id
                .as_deref()
                .filter(|id| *id != caller.run_id())
            else {
                return Err(forbidden(
                    "self_input_denied",
                    "a running root agent cannot inject run.input into itself",
                ));
            };
            let is_owned_child = ctx
                .runtime_queries()
                .work_inspect(&root, child_id)
                .await?
                .is_some_and(|node| node.run_id != root && node.parent_work_id.is_some());
            if !is_owned_child {
                return Err(forbidden(
                    "self_input_denied",
                    "target_run_id must be a verified attached child of the calling run",
                ));
            }
        } else {
            if !ctx
                .runtime_queries()
                .work_can_control(caller.run_id(), &root)
                .await?
            {
                return Err(forbidden(
                    "work_input_scope_denied",
                    format!(
                        "run `{}` is not a controlled child/background run of the caller",
                        input.run_id
                    ),
                ));
            }
            if let Some(target) = input.target_run_id.as_deref()
                && target != root
            {
                let in_target_tree = ctx
                    .runtime_queries()
                    .work_inspect(&root, target)
                    .await?
                    .is_some_and(|node| node.root_run_id == root);
                if !in_target_tree {
                    return Err(forbidden(
                        "work_input_scope_denied",
                        format!("target_run_id `{target}` is outside controlled run `{root}`"),
                    ));
                }
            }
        }
        ctx.send_run_input_in_process(input).await
    }

    async fn handle_run_control(
        &self,
        args: Value,
        run_ctx: &RunContext,
        tool_ctx: &ToolCallContext,
    ) -> Result<Value> {
        ensure_root_run(run_ctx)?;
        let input: RunControlInput = parse_dto(args)?;
        match input.action {
            RunControlAction::Cancel | RunControlAction::Resume | RunControlAction::RetryModel => {}
            RunControlAction::Approve
            | RunControlAction::Human
            | RunControlAction::Reconcile
            | RunControlAction::AmendBudget
            | RunControlAction::Abandon => {
                return Err(forbidden(
                    "operator_only_control_action",
                    format!(
                        "run.control action `{:?}` is operator-only and cannot be executed in-process",
                        input.action
                    ),
                ));
            }
        }
        if input.action == RunControlAction::Resume && input.value.is_some() {
            return Err(forbidden(
                "raw_resume_value_denied",
                "in-process run.control resume cannot supply raw cursor or InputAddress payloads",
            ));
        }
        if input.action == RunControlAction::Cancel
            && let Some(task_scope) = tool_ctx.get::<TaskScope>()
            && task_scope.contains(&input.run_id).await?
        {
            let cancelled = task_scope.cancel(&input.run_id).await?;
            return Ok(cancelled);
        }
        let ctx = self.service.upgrade_context()?;
        let caller = WorkCaller::from_context(run_ctx).ok_or_else(|| {
            forbidden(
                "unsupervised_caller",
                "run.control requires a supervised root run context",
            )
        })?;
        let root = match ctx.runtime_queries().locate_work(&input.run_id).await? {
            Some(found) => found,
            None => ctx.runtime_queries().work_root_run(&input.run_id).await?,
        };
        if root == caller.run_id() {
            if input.action == RunControlAction::RetryModel {
                return Err(forbidden(
                    "self_control_denied",
                    "a running root agent cannot issue retry_model against itself",
                ));
            }
            let Some(child_work_id) = input
                .work_id
                .as_deref()
                .filter(|wid| *wid != caller.run_id())
            else {
                return Err(forbidden(
                    "self_control_denied",
                    "a running root agent cannot issue run.control against itself",
                ));
            };
            let is_owned_child = ctx
                .runtime_queries()
                .work_inspect(&root, child_work_id)
                .await?
                .is_some_and(|node| node.run_id != root && node.parent_work_id.is_some());
            if !is_owned_child {
                return Err(forbidden(
                    "self_control_denied",
                    "work_id must identify an existing attached child owned by the calling run",
                ));
            }
        } else {
            if !ctx
                .runtime_queries()
                .work_can_control(caller.run_id(), &root)
                .await?
            {
                return Err(forbidden(
                    "work_control_scope_denied",
                    format!(
                        "run `{}` is not a controlled background descendant of the caller",
                        input.run_id
                    ),
                ));
            }
            if let Some(work_id) = input.work_id.as_deref()
                && work_id != root
            {
                let in_target_tree = ctx
                    .runtime_queries()
                    .work_inspect(&root, work_id)
                    .await?
                    .is_some_and(|node| node.root_run_id == root);
                if !in_target_tree {
                    return Err(forbidden(
                        "work_control_scope_denied",
                        format!("work_id `{work_id}` is outside controlled run `{root}`"),
                    ));
                }
            }
        }
        ctx.control_run_in_process(input, Some(caller)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdk_live_wait_requires_explicit_blocking_wait_on_an_actual_live_target() {
        let active = json!({"task_id":"child-1","status":"running"});
        let waiting = json!({"run_id":"child-1","timeout_ms":1000});
        assert!(sdk_live_wait(&waiting, &active, "root"));
        assert!(!sdk_live_wait(&waiting, &active, "child-1"));
        assert!(!sdk_live_wait(
            &json!({"run_id":"child-1","timeout_ms":0}),
            &active,
            "root"
        ));
        assert!(!sdk_live_wait(
            &json!({"run_id":"child-1","timeout_ms":20}),
            &active,
            "root"
        ));
        assert!(!sdk_live_wait(
            &json!({"run_id":"child-1"}),
            &active,
            "root"
        ));
        assert!(!sdk_live_wait(
            &waiting,
            &json!({"task_id":"child-2","status":"running"}),
            "root"
        ));
        for status in [
            "completed",
            "failed",
            "paused",
            "cancelled",
            "checkpoint",
            "budget_exceeded",
        ] {
            assert!(!sdk_live_wait(
                &waiting,
                &json!({"task_id":"child-1","status":status}),
                "root"
            ));
        }
        let managed = json!({"mode":"settled","settled":false,"run_id":"child-1",
            "status":{"run":{"status":"running"}}});
        assert!(sdk_live_wait(&waiting, &managed, "root"));
        let mut paused = managed.clone();
        paused["status"]["run"]["status"] = json!("waiting");
        assert!(!sdk_live_wait(&waiting, &paused, "root"));
        let mut settled = managed.clone();
        settled["settled"] = json!(true);
        assert!(!sdk_live_wait(&waiting, &settled, "root"));
        assert!(!sdk_live_wait(
            &json!({"session_id":"s","timeout_ms":1000}),
            &managed,
            "root"
        ));
        assert!(!sdk_live_wait(
            &waiting,
            &json!({"mode":"events","run_id":"child-1","events":[]}),
            "root"
        ));
    }

    #[test]
    fn attached_page_keeps_host_cursor_and_exact_large_task_cursor_separate() {
        let mut response = json!({"next_cursor":"host-cursor","runs":[]});
        append_attached_page(&mut response, json!({"tasks":[{"task_id":"first","status":"running"}],"has_more":true,"next_cursor":9007199254740993u64})).unwrap();
        assert_eq!(response.get("next_cursor"), Some(&json!("host-cursor")));
        assert_eq!(
            response.get("attached_next_cursor"),
            Some(&json!("attached-v1:9007199254740993"))
        );
        assert_eq!(response.get("attached_has_more"), Some(&json!(true)));
        let mut response = json!({});
        append_attached_page(
            &mut response,
            json!({"tasks":[],"has_more":false,"next_cursor":null}),
        )
        .unwrap();
        assert_eq!(response.get("attached_tasks"), Some(&json!([])));
        assert!(
            !response
                .as_object()
                .unwrap()
                .contains_key("attached_next_cursor")
        );
        assert!(
            append_attached_page(
                &mut response,
                json!({"tasks":[],"has_more":true,"next_cursor":null})
            )
            .is_err()
        );
    }

    fn test_factory() -> (tempfile::TempDir, KernelSdkFactory) {
        let dir = tempfile::tempdir().unwrap();
        let projects = ProjectStore::open(&dir.path().join("projects")).unwrap();
        let modules = ModuleStore::open(&dir.path().join("modules")).unwrap();
        let ext = KernelSdkExtension::new(projects, modules, None);
        let factory = KernelSdkFactory {
            service: Arc::clone(&ext.service),
        };
        (dir, factory)
    }

    #[test]
    fn config_rejects_unknown_fields_empty_ops_and_cli_only_ops() {
        let (_dir, factory) = test_factory();

        // Unknown field rejected
        let err = factory.build(
            &json!({"allow_operations": ["schema"], "extra": true}),
            &BTreeMap::new(),
        );
        assert!(err.is_err());

        // Empty allow_operations rejected
        let err = factory.build(&json!({"allow_operations": []}), &BTreeMap::new());
        assert!(err.is_err());

        // Unknown operation rejected
        let err = factory.build(
            &json!({"allow_operations": ["not.a.real.op"]}),
            &BTreeMap::new(),
        );
        assert!(err.is_err());

        // CLI-only operations (mcp_tool == None) rejected
        for cli_only in ["credential.put", "credential.delete"] {
            let err = factory.build(&json!({"allow_operations": [cli_only]}), &BTreeMap::new());
            assert!(err.is_err(), "{cli_only} must be rejected");
        }
    }

    #[test]
    fn dynamic_tool_definitions_match_protocol_and_read_only_effects() {
        let (_dir, factory) = test_factory();
        let instance = factory
            .build(
                &json!({
                    "allow_operations": [
                        "schema",
                        "run.list",
                        "run.start",
                        "package.init",
                        "project.patch"
                    ],
                    "background_targets": [
                        "worker-a",
                        { "system": "demo", "release": "rel-1", "program": "worker-b" }
                    ],
                    "attached_targets": ["task", "assemble"]
                }),
                &BTreeMap::new(),
            )
            .unwrap();
        let ModuleInstance::ToolPack(catalog) = instance else {
            panic!("expected ToolPack");
        };
        for (op, expected_effect) in [
            ("schema", ApprovalEffect::ReadOnly),
            ("run.list", ApprovalEffect::ReadOnly),
            ("run.start", ApprovalEffect::Unknown),
            ("package.init", ApprovalEffect::ReadOnly),
            ("project.patch", ApprovalEffect::Unknown),
        ] {
            let spec = nofy_protocol::lookup_operation(op).unwrap();
            let mcp_name = spec.mcp_tool.unwrap();
            let entry = catalog.get(mcp_name).unwrap();
            assert_eq!(entry.definition.function.name, mcp_name);
            assert_eq!(
                entry.definition.function.description.as_deref(),
                Some(spec.summary)
            );
            assert_eq!(entry.definition.function.parameters, spec.input_schema());
            assert_eq!(entry.dispatch.approval_effect(), expected_effect);
            assert!(!entry.dispatch.is_resumable());
        }
    }

    #[test]
    fn run_control_scoped_parameters_narrows_advertisement_without_weakening_call_validation() {
        let (_dir, factory) = test_factory();
        let instance = factory
            .build(
                &json!({
                    "allow_operations": ["run.control"]
                }),
                &BTreeMap::new(),
            )
            .unwrap();
        let ModuleInstance::ToolPack(catalog) = instance else {
            panic!("expected ToolPack");
        };
        let control = catalog.get("nofy_run_control").unwrap();
        let ext = nofy_tool::runtime::TypedExtensions::default();

        // Advertisement (call == None) narrows to the 3 agent-callable actions.
        let advertised = control.dispatch.scoped_parameters(&ext, None).unwrap();
        assert_eq!(
            advertised["properties"]["action"]["enum"],
            json!(["cancel", "resume", "retry_model"])
        );
        assert!(advertised["properties"].get("approval_id").is_none());
        assert!(advertised["properties"].get("gate_id").is_none());
        assert!(advertised["properties"].get("limits").is_none());
        assert!(advertised["properties"].get("value").is_none());

        // Call validation (call == Some) uses full DTO so operator-only actions reach
        // handle_run_control and fail closed with explicit structured reason codes.
        assert!(
            control
                .dispatch
                .scoped_parameters(&ext, Some(&json!({"run_id": "r", "action": "approve"})))
                .is_none()
        );
        assert!(
            control.definition.function.parameters["properties"]
                .get("approval_id")
                .is_some()
        );
    }
}

#[cfg(test)]
mod release_view_tests {
    use super::*;

    #[test]
    fn compact_sdk_release_view_preserves_exact_bundle_and_legacy_behavior() {
        let payload = vec!["PRIVATE-LOCKED-SOURCE"; 4096].join(" ");
        let value = json!({"mode":"validate","valid":true,"release":"release-digest",
            "bundle":{"document":{"modules":[{"reference":{"id":"worker","version":"1"},
            "factory":"model.programmed","config":{"payload":payload}}]}}});
        let id = nofy_tool::protocol::ToolId::new("nofy_release_check").unwrap();
        let compact = sdk_tool_output(id.clone(), value.clone(), "release.check", true);
        assert_eq!(compact.value, value);
        let rendered = serde_json::to_string(&compact.model_output).unwrap();
        assert!(rendered.contains("release-digest"));
        assert!(rendered.contains("compact_release_receipt"));
        assert!(rendered.contains("full_bundle_retained"));
        assert!(rendered.contains("model.programmed"));
        assert!(!rendered.contains("PRIVATE-LOCKED-SOURCE"));
        let legacy = sdk_tool_output(id, value.clone(), "release.check", false);
        assert_eq!(legacy.value, value);
        assert!(
            serde_json::to_string(&legacy.model_output)
                .unwrap()
                .contains("PRIVATE-LOCKED-SOURCE")
        );
        let compact_publish = sdk_tool_output(
            nofy_tool::protocol::ToolId::new("nofy_release_deploy").unwrap(),
            value.clone(),
            "release.deploy",
            true,
        );
        assert_eq!(compact_publish.value, value);
        assert!(
            !serde_json::to_string(&compact_publish.model_output)
                .unwrap()
                .contains("PRIVATE-LOCKED-SOURCE")
        );
        let ordinary = sdk_tool_output(
            nofy_tool::protocol::ToolId::new("nofy_release_inspect").unwrap(),
            value,
            "release.inspect",
            true,
        );
        assert!(
            serde_json::to_string(&ordinary.model_output)
                .unwrap()
                .contains("PRIVATE-LOCKED-SOURCE")
        );
    }
}
