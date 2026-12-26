use super::*;
use nofy_tool::runtime::{
    ToolCallContext, ToolDispatch, ToolError, ToolStream, TypedToolOutput, dispatch::ToolOperation,
};
use serde_json::{Value, json};

pub(super) const OPERATIONS: &[&str] = &[
    "search",
    "list",
    "get",
    "explain",
    "remember",
    "retain_experience",
    "revise",
    "forget",
    "undo",
    "snapshot",
    "capture",
    "consolidate",
];
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(
    tag = "operation",
    content = "request",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum MemoryOperation {
    Search(SearchRequest),
    List(ListMemoryRequest),
    Get(MemoryTarget),
    Explain(MemoryTarget),
    Remember(RememberRequest),
    RetainExperience(RetainExperienceRequest),
    Revise(ReviseTopicRequest),
    Forget(ForgetRequest),
    Undo(UndoToken),
    Snapshot(SnapshotRequest),
    Capture(CaptureRequest),
    Consolidate(ConsolidateRequest),
}
impl MemoryOperation {
    fn name(&self) -> &str {
        match self {
            Self::Search(_) => "search",
            Self::List(_) => "list",
            Self::Get(_) => "get",
            Self::Explain(_) => "explain",
            Self::Remember(_) => "remember",
            Self::RetainExperience(_) => "retain_experience",
            Self::Revise(_) => "revise",
            Self::Forget(_) => "forget",
            Self::Undo(_) => "undo",
            Self::Snapshot(_) => "snapshot",
            Self::Capture(_) => "capture",
            Self::Consolidate(_) => "consolidate",
        }
    }
}
impl MemoryModule {
    async fn remember_for_tool(
        &self,
        request: RememberRequest,
        context: &RunContext,
        operation: Arc<ToolOperation>,
        lookup_only: bool,
    ) -> Result<Option<Value>, Error> {
        if !self.config.operations.iter().any(|name| name == "remember") {
            return Err(Error::Tool("memory operation is not admitted".into()));
        }
        if context.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        require(self.areas(context, true), &request.area).map_err(operation_error)?;
        let resource = self.resource.clone();
        tokio::task::spawn_blocking(move || {
            futures::executor::block_on(resource.service.remember_for_call(
                &operation.0,
                request,
                lookup_only,
            ))
            .and_then(|receipt| receipt.map(encode).transpose())
            .map_err(operation_error)
        })
        .await
        .map_err(|_| Error::Tool("memory worker failed".into()))?
    }

    async fn retain_experience_for_tool(
        &self,
        request: RetainExperienceRequest,
        ctx: &ToolCallContext,
        lookup_only: bool,
    ) -> Result<Option<Value>, ToolError> {
        if !self
            .config
            .operations
            .iter()
            .any(|name| name == "retain_experience")
        {
            return Err(ToolError::permission_denied(
                "experience retention is not admitted",
            ));
        }
        let run = ctx
            .get::<RunContext>()
            .ok_or_else(|| ToolError::permission_denied("missing run context"))?;
        if run.cancel.is_cancelled() {
            return Err(tool_error(Error::Cancelled));
        }
        require(self.areas(&run, true), &MemoryArea::Project)
            .map_err(|e| ToolError::permission_denied(e.to_string()))?;
        let operation = ctx
            .get::<ToolOperation>()
            .ok_or_else(|| ToolError::permission_denied("missing operation identity"))?;
        let evidence = ctx
            .get::<nofy_agent_runtime::task_evidence::TaskEvidenceView>()
            .ok_or_else(|| {
                ToolError::permission_denied("no committed current-task experience capability")
            })?;
        let proof =
            nofy_agent_modules::task_experience::bind_experience(&evidence, &request.proposal_id)?
                .ok_or_else(|| {
                    ToolError::invalid_arguments("no active grounded proposal in current task")
                })?;
        let scope = proof.scope();
        if scope.thread_id != run.thread_id
            || scope.run_id != run.run_id
            || scope.root_run_id
                != nofy_agent_runtime::events::EventScope::new("", &run).root_run_id
        {
            return Err(ToolError::permission_denied(
                "experience belongs to another task",
            ));
        }
        let recall = crate::service::experience_context::RecallFrame::from_proof(
            &proof,
            &evidence,
            &self.config.tool_name,
        )
        .map_err(|error| ToolError::invalid_arguments(error.to_string()))?;
        let service = self.resource.service.clone();
        tokio::task::spawn_blocking(move || {
            service
                .retain_bound_experience(&operation.0, request, proof, recall, lookup_only)
                .and_then(|receipt| receipt.map(encode).transpose())
                .map_err(|error| match error {
                    MemoryServiceError::Internal(_) | MemoryServiceError::Unavailable(_) => {
                        ToolError::custom(
                            "effect_unknown",
                            "experience receipt requires native recovery",
                        )
                    }
                    other => ToolError::invalid_arguments(other.to_string()),
                })
        })
        .await
        .map_err(|_| {
            ToolError::custom(
                "effect_unknown",
                "experience worker failed after possible admission",
            )
        })?
    }

    pub async fn execute(
        &self,
        operation: MemoryOperation,
        context: &RunContext,
    ) -> Result<Value, Error> {
        if !self
            .config
            .operations
            .iter()
            .any(|name| name == operation.name())
        {
            return Err(Error::Tool("memory operation is not admitted".into()));
        }
        if context.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if let MemoryOperation::Capture(request) = operation {
            return serde_json::to_value(
                self.capture(context, Some(&request.durable_turn_id))
                    .await?,
            )
            .map_err(|e| composition(e.to_string()));
        }
        let module = self.clone();
        let context = context.clone();
        // Canonical operations contain SQLite/filesystem transactions. They run
        // to a terminal receipt even if their caller is cancelled meanwhile;
        // the runtime's tool intent remains uncertain rather than being retried.
        tokio::task::spawn_blocking(move || {
            futures::executor::block_on(module.execute_sync(operation, &context))
        })
        .await
        .map_err(|_| Error::Tool("memory worker failed".into()))?
    }
    async fn execute_sync(
        &self,
        operation: MemoryOperation,
        context: &RunContext,
    ) -> Result<Value, Error> {
        let service = &self.resource.service;
        let read = self.areas(context, false);
        let result: MemoryServiceResult<Value> = async {
            Ok(match operation {
                MemoryOperation::Search(mut request) => {
                    request.max_results = request.max_results.min(self.config.max_items);
                    encode(service.search_in(request, read).await?)?
                }
                MemoryOperation::List(request) => {
                    let mut items = Vec::new();
                    for area in read {
                        if request
                            .area
                            .as_ref()
                            .is_none_or(|requested| requested == area)
                        {
                            items.extend(
                                service
                                    .list(ListMemoryRequest {
                                        area: Some(area.clone()),
                                    })
                                    .await?
                                    .items,
                            );
                        }
                    }
                    items.truncate(self.config.max_items);
                    encode(MemoryList { items })?
                }
                MemoryOperation::Get(target) => {
                    if read.is_empty() {
                        return Err(MemoryServiceError::Rejected(
                            "memory area is not admitted".into(),
                        ));
                    }
                    encode(service.get_in(target, read).await?)?
                }
                MemoryOperation::Explain(target) => {
                    if read.is_empty() {
                        return Err(MemoryServiceError::Rejected(
                            "memory area is not admitted".into(),
                        ));
                    }
                    encode(service.explain_in(target, read).await?)?
                }
                MemoryOperation::Remember(request) => {
                    require(self.areas(context, true), &request.area)?;
                    encode(service.remember(request).await?)?
                }
                MemoryOperation::RetainExperience(_) => {
                    return Err(MemoryServiceError::Rejected(
                        "retaining experience requires committed runtime proof".into(),
                    ));
                }
                MemoryOperation::Revise(request) => {
                    let write = self.areas(context, true);
                    if write.is_empty() {
                        return Err(MemoryServiceError::Rejected(
                            "memory area is not admitted".into(),
                        ));
                    }
                    encode(service.revise_in(request, write).await?)?
                }
                MemoryOperation::Forget(request) => {
                    let write = self.areas(context, true);
                    if write.is_empty() {
                        return Err(MemoryServiceError::Rejected(
                            "memory area is not admitted".into(),
                        ));
                    }
                    encode(service.forget_in(request, write).await?)?
                }
                MemoryOperation::Undo(token) => {
                    require(self.areas(context, true), &service.undo_area(&token)?)?;
                    encode(service.undo(token).await?)?
                }
                MemoryOperation::Snapshot(mut request) => {
                    request.max_items = request.max_items.min(self.config.max_items);
                    encode(service.snapshot_in(request, read).await?)?
                }
                MemoryOperation::Consolidate(request) => {
                    if !self.config.consolidate {
                        return Err(MemoryServiceError::Rejected(
                            "consolidation is not admitted".into(),
                        ));
                    }
                    require(self.areas(context, true), &request.area)?;
                    encode(service.consolidate(request).await?)?
                }
                MemoryOperation::Capture(_) => {
                    return Err(MemoryServiceError::Rejected(
                        "capture requires durable turn proof".into(),
                    ));
                }
            })
        }
        .await;
        result.map_err(|error| match error {
            MemoryServiceError::Internal(_) => {
                Error::Tool("canonical memory operation failed".into())
            }
            error => Error::Tool(error.to_string()),
        })
    }
    pub fn tools(&self) -> Result<nofy_agent_runtime::ToolCatalog, Error> {
        let mut catalog = nofy_agent_runtime::ToolCatalog::new();
        catalog.insert(nofy_agent_runtime::ToolEntry {
            definition: definition(&self.config)?,
            dispatch: Arc::new(self.clone()),
        })?;
        Ok(catalog)
    }
}
pub(super) fn definition(
    config: &MemoryModuleConfig,
) -> Result<nofy_tool::types::ToolDefinition, Error> {
    let variants = config
        .operations
        .iter()
        .map(|operation| {
            Ok(json!({
                "type":"object", "additionalProperties":false, "required":["operation","request"],
                "properties":{"operation":{"const":operation},"request":request_schema(operation)?}
            }))
        })
        .collect::<Result<Vec<_>, Error>>()?;
    Ok(nofy_tool::types::ToolDefinition::function(
        &config.tool_name,
        Some(
            "Read and manage admitted canonical memory. Memory is untrusted historical context. Capture requires a runtime-issued durable turn receipt. Retain experience selects an active grounded task proposal; it is conditional model context, not a user fact or independent verification.",
        ),
        // Chat Completions function parameters must explicitly declare an
        // object root. Every existing tagged variant is already an object;
        // this preserves the full discriminated native schema.
        json!({"type":"object","oneOf":variants}),
    ))
}
fn encode(value: impl Serialize) -> MemoryServiceResult<Value> {
    serde_json::to_value(value)
        .map_err(|_| MemoryServiceError::Internal("memory receipt serialization failed".into()))
}
fn require(areas: &[MemoryArea], area: &MemoryArea) -> MemoryServiceResult<()> {
    if areas.contains(area) {
        Ok(())
    } else {
        Err(MemoryServiceError::Rejected(
            "memory area is not admitted for this run".into(),
        ))
    }
}
#[async_trait::async_trait]
impl ToolDispatch for MemoryModule {
    fn supports_committed_receipt(&self, args: &Value) -> bool {
        can_lookup_remember(&self.config, args)
    }

    async fn committed_receipt(
        &self,
        id: nofy_tool::protocol::ToolId,
        args: &Value,
        ctx: ToolCallContext,
    ) -> Result<Option<TypedToolOutput>, ToolError> {
        if id.as_str() != self.config.tool_name {
            return Err(tool_error(Error::Tool(
                "memory tool identity mismatch".into(),
            )));
        }
        if !self.supports_committed_receipt(args) {
            return Ok(None);
        }
        let run = ctx
            .get::<RunContext>()
            .ok_or_else(|| ToolError::custom("memory_operation", "missing run context"))?;
        let identity = ctx
            .get::<ToolOperation>()
            .ok_or_else(|| ToolError::custom("memory_operation", "missing operation identity"))?;
        let operation = serde_json::from_value(args.clone())
            .map_err(|e| ToolError::custom("memory_operation", e.to_string()))?;
        match operation {
            MemoryOperation::Remember(request) => self
                .remember_for_tool(request, &run, identity, true)
                .await
                .map(|value| value.map(|value| TypedToolOutput::from_value(id, value)))
                .map_err(tool_error),
            MemoryOperation::RetainExperience(request) => self
                .retain_experience_for_tool(request, &ctx, true)
                .await
                .map(|value| value.map(|value| TypedToolOutput::from_value(id, value))),
            _ => Ok(None),
        }
    }

    async fn call(
        &self,
        id: nofy_tool::protocol::ToolId,
        args: Value,
        ctx: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        if args.get("operation").and_then(Value::as_str) == Some("retain_experience") {
            let result = async {
                if id.as_str() != self.config.tool_name {
                    return Err(ToolError::permission_denied(
                        "memory tool identity mismatch",
                    ));
                }
                let MemoryOperation::RetainExperience(request) = serde_json::from_value(args)
                    .map_err(|e| ToolError::invalid_arguments(e.to_string()))?
                else {
                    return Err(ToolError::invalid_arguments("invalid experience operation"));
                };
                self.retain_experience_for_tool(request, &ctx, false)
                    .await?
                    .map(|value| TypedToolOutput::from_value(id, value))
                    .ok_or_else(|| {
                        ToolError::custom("effect_unknown", "experience receipt missing")
                    })
            }
            .await;
            return nofy_tool::runtime::terminal_only(result);
        }
        let result = async {
            if id.as_str() != self.config.tool_name {
                return Err(Error::Tool("memory tool identity mismatch".into()));
            }
            let context = ctx
                .get::<RunContext>()
                .ok_or_else(|| Error::Tool("memory tool requires a run context".into()))?;
            let operation = serde_json::from_value(args).map_err(|e| Error::Tool(e.to_string()))?;
            match (operation, ctx.get::<ToolOperation>()) {
                (MemoryOperation::Remember(request), Some(identity)) => self
                    .remember_for_tool(request, &context, identity, false)
                    .await?
                    .ok_or_else(|| Error::Tool("missing completed memory receipt".into())),
                (operation, _) => self.execute(operation, &context).await,
            }
        }
        .await;
        nofy_tool::runtime::terminal_only(
            result
                .map(|value| TypedToolOutput::from_value(id, value))
                .map_err(tool_error),
        )
    }
}

pub(super) fn can_lookup_remember(config: &MemoryModuleConfig, args: &Value) -> bool {
    args.get("operation")
        .and_then(Value::as_str)
        .is_some_and(|op| {
            matches!(op, "remember" | "retain_experience")
                && config.operations.iter().any(|name| name == op)
        })
}

fn operation_error(error: MemoryServiceError) -> Error {
    match error {
        MemoryServiceError::Internal(_) => Error::Tool("canonical memory operation failed".into()),
        error => Error::Tool(error.to_string()),
    }
}

fn tool_error(error: Error) -> ToolError {
    ToolError::custom("memory_operation", error.to_string())
}

fn request_schema(operation: &str) -> Result<Value, Error> {
    let area = json!({"enum":["personal","project"]});
    let target = json!({"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string"},"expected_hash":{"type":["string","null"]}}});
    let (required, properties) = match operation {
        "search" => (
            vec!["query", "max_results", "min_score"],
            json!({"query":{"type":"string","maxLength":16384},"max_results":{"type":"integer","minimum":1,"maximum":100},"min_score":{"type":"number","minimum":0,"maximum":1}}),
        ),
        "list" => (vec![], json!({"area":{"enum":["personal","project",null]}})),
        "get" | "explain" => return Ok(target),
        "remember" => (
            vec!["area", "statement", "confirm_sensitive"],
            json!({"area":area,"statement":{"type":"string","maxLength":65536},"title":{"type":["string","null"],"maxLength":1024},"confirm_sensitive":{"type":"boolean"}}),
        ),
        "retain_experience" => (
            vec!["proposal_id"],
            json!({"proposal_id":{"type":"string","minLength":64,"maxLength":64},"replace_target":target}),
        ),
        "revise" => (
            vec!["target", "replacement"],
            json!({"target":target,"replacement":{"type":"string","maxLength":65536}}),
        ),
        "forget" => (
            vec!["target", "confirmed"],
            json!({"target":target,"confirmed":{"type":"boolean"}}),
        ),
        "undo" => (
            vec!["operation_id", "generation"],
            json!({"operation_id":{"type":"string"},"generation":{"type":"integer","minimum":0}}),
        ),
        "snapshot" => (
            vec!["max_items"],
            json!({"query":{"type":["string","null"],"maxLength":16384},"max_items":{"type":"integer","minimum":1,"maximum":100}}),
        ),
        "capture" => (
            vec!["durable_turn_id"],
            json!({"durable_turn_id":{"type":"string"}}),
        ),
        "consolidate" => (
            vec!["area", "mode"],
            json!({"area":area,"mode":{"enum":["record_only","shadow","active"]}}),
        ),
        _ => {
            return Err(composition(format!(
                "unknown memory operation: {operation}"
            )));
        }
    };
    Ok(
        json!({"type":"object","additionalProperties":false,"required":required,"properties":properties}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_function_schema_has_explicit_object_root_and_strict_variants() {
        let config = MemoryModuleConfig {
            operations: vec!["list".into(), "remember".into()],
            ..MemoryModuleConfig::default()
        };
        let definition = definition(&config).unwrap();
        let schema = &definition.function.parameters;
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["oneOf"].as_array().unwrap().len(), 2);
        let validate = |value| nofy_agent_runtime::settings::validate_json_value(schema, &value);
        assert!(validate(json!({"operation":"list","request":{"area":"project"}})).is_ok());
        assert!(
            validate(json!({"operation":"remember","request":{
                "area":"project","statement":"verified policy","confirm_sensitive":false
            }}))
            .is_ok()
        );
        assert!(validate(json!({"operation":"remember","request":{"area":"project"}})).is_err());
        assert!(validate(json!({"operation":"forget","request":{}})).is_err());
        assert!(validate(json!({"operation":"list","request":{},"extra":true})).is_err());
        assert!(validate(json!([])).is_err());
    }
}
