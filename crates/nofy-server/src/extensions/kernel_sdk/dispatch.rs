//! `ToolDispatch` adapter, model-view/error projections, and top-level
//! operation routing for `tool.kernel_sdk` (meta, authoring, candidate, and evolution ops).

use super::{
    KernelSdkService, SdkPolicy, candidate, ensure_root_run, forbidden, parse_dto, scoped_schema,
};
use crate::extensions::authoring::{self, factory_kinds};
use axum::http::HeaderMap;
use nofy_agent_host::{HostError, Result};
use nofy_agent_runtime::{RunContext, tasks::Scope as TaskScope, tools::AdvertisedTools};
use nofy_protocol::{
    ErrorCode, OperationSpec, PackageInitInput, PackageInspectInput, PackageListInput,
    PackageReposInput, ProjectCreateInput, ProjectDeleteInput, ProjectExportInput,
    ProjectInspectInput, ProjectListInput, ProjectPatchInput, RunControlAction, RunControlInput,
    RunWaitInput, SchemaInput,
};
use nofy_tool::runtime::{
    ToolCallContext, ToolDispatch, ToolError, ToolStream, TypedToolOutput,
    dispatch::ApprovalEffect, extract_content_blocks, terminal_only,
};
use serde_json::{Value, json};
use std::sync::Arc;

pub(super) struct KernelSdkDispatch {
    pub(super) service: Arc<KernelSdkService>,
    pub(super) spec: &'static OperationSpec,
    pub(super) validator: Arc<jsonschema::Validator>,
    pub(super) policy: Arc<SdkPolicy>,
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
pub(super) fn sdk_live_wait(args: &Value, result: &Value, caller_run: &str) -> bool {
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
pub(super) fn sdk_tool_output(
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
            "schema" => self.handle_schema(args).await,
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
            "project.list" => self.handle_project_list(args, &run_ctx).await,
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

    async fn handle_schema(&self, args: Value) -> Result<Value> {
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

    async fn handle_project_list(&self, args: Value, run_ctx: &RunContext) -> Result<Value> {
        let ctx = self.service.upgrade_context()?;
        let req: ProjectListInput = parse_dto(args)?;
        if !self.policy.build_targets.is_empty() {
            ensure_root_run(run_ctx)?;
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
        authoring::op_list_projects(
            self.service.projects.clone(),
            self.service.module_store.clone(),
            factory_kinds(ctx.registry()),
            req,
        )
        .await
    }
}
