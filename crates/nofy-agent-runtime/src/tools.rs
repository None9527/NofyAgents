//! Instance-scoped catalog over the existing tool dispatch contract.
pub mod compose;
use crate::{Error, RunContext};
use nofy_tool::runtime::{
    Tool, ToolCallContext, ToolDispatch, ToolDyn, ToolStream, TypedToolOutput,
};
use nofy_tool::types::ToolDefinition;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

/// Top-level tool names advertised to the model on the current request.
/// Populated by the runtime before calling `ToolDispatch::scoped_parameters(..., None)`
/// so dispatchers (such as `nofy_run_start`) can avoid duplicating schemas of tools
/// already visible in the same catalog.
#[derive(Clone, Debug, Default)]
pub struct AdvertisedTools(pub BTreeSet<String>);

struct TypedDispatch<T>(T);

#[async_trait::async_trait]
impl<T: Tool + 'static> ToolDispatch for TypedDispatch<T> {
    async fn call(
        &self,
        _id: nofy_tool::protocol::ToolId,
        args: serde_json::Value,
        ctx: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        ToolDyn::execute(&self.0, ctx, args).await
    }
}

impl ToolEntry {
    pub fn typed<T: Tool + 'static>(tool: T) -> Self {
        let description = Tool::description(&tool, &Default::default());
        Self {
            definition: ToolDefinition::function(
                description.name,
                Some(description.description),
                description
                    .arguments_schema
                    .unwrap_or_else(|| serde_json::json!({"type":"object"})),
            ),
            dispatch: Arc::new(TypedDispatch(tool)),
        }
    }
}

#[derive(Clone)]
pub struct ToolEntry {
    pub definition: ToolDefinition,
    pub dispatch: Arc<dyn ToolDispatch>,
}

#[derive(Clone, Default)]
pub struct ToolCatalog {
    entries: BTreeMap<String, ToolEntry>,
}

impl ToolCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, mut entry: ToolEntry) -> Result<(), Error> {
        if entry.dispatch.is_resumable()
            && entry
                .dispatch
                .recovery_identity()
                .is_none_or(|id| id.trim().is_empty())
        {
            return Err(Error::Composition(
                "resumable dispatch requires an immutable recovery identity".into(),
            ));
        }
        if let Some(contract) = entry.dispatch.direct_result_contract() {
            if entry.dispatch.approval_effect()
                != nofy_tool::runtime::dispatch::ApprovalEffect::ReadOnly
                || contract.identity.is_empty()
                || contract.identity.len() > 4096
                || entry.dispatch.recovery_identity().as_deref() != Some(&contract.identity)
                || !contract.output_schema.is_object()
                || contract
                    .output_schema
                    .as_object()
                    .is_some_and(|s| s.is_empty())
            {
                return Err(Error::Composition(
                    "direct result requires a pinned read-only verifier and explicit output schema"
                        .into(),
                ));
            }
            validate_schema(&contract.output_schema)?;
            let description = entry
                .definition
                .function
                .description
                .get_or_insert_default();
            description.push_str("\nCalling this tool alone in a model turn requests a final JSON answer. Use it only when that answer fully satisfies the current user task, not for intermediate exploration. Verification failure returns an ordinary tool error.");
        }
        nofy_tool::protocol::ToolId::new(entry.definition.function.name.clone())
            .map_err(|e| Error::Composition(format!("invalid tool name: {e}")))?;
        validate_schema(&entry.definition.function.parameters)?;
        let name = entry.definition.function.name.clone();
        if self.entries.contains_key(&name) {
            return Err(Error::Composition(format!("duplicate tool: {name}")));
        }
        self.entries.insert(name, entry);
        Ok(())
    }

    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.entries
            .values()
            .map(|e| e.definition.clone())
            .collect()
    }

    pub(crate) fn scoped_definitions(&self, context: &RunContext) -> Vec<ToolDefinition> {
        self.entries
            .values()
            .filter(|entry| entry.dispatch.should_advertise(&context.capabilities))
            .map(|entry| {
                let mut definition = entry.definition.clone();
                if let Some(parameters) = entry
                    .dispatch
                    .scoped_parameters(&context.capabilities, None)
                {
                    definition.function.parameters = parameters;
                }
                definition
            })
            .collect()
    }

    pub fn names(&self) -> Vec<String> {
        self.entries.keys().cloned().collect()
    }

    pub fn recovery_modes(&self) -> BTreeMap<String, (bool, Option<String>)> {
        self.entries
            .iter()
            .map(|(name, entry)| {
                (
                    name.clone(),
                    (
                        entry.dispatch.is_resumable(),
                        entry.dispatch.recovery_identity(),
                    ),
                )
            })
            .collect()
    }

    pub fn get(&self, name: &str) -> Option<&ToolEntry> {
        self.entries.get(name)
    }

    pub fn extend(&mut self, other: Self) -> Result<(), Error> {
        if let Some(name) = other
            .entries
            .keys()
            .find(|name| self.entries.contains_key(*name))
        {
            return Err(Error::Composition(format!("duplicate tool: {name}")));
        }
        self.entries.extend(other.entries);
        Ok(())
    }
}

pub(crate) fn validate_schema(schema: &serde_json::Value) -> Result<(), Error> {
    crate::schema::compiled(schema).map(|_| ())
}

pub fn call_context(id: &str, context: &RunContext) -> Result<ToolCallContext, Error> {
    let mut clean = context.clone();
    clean
        .capabilities
        .remove::<crate::mailbox::UserToolInvocation>();
    let call_id = nofy_tool::protocol::ToolCallId::new(id.to_string())
        .map_err(|e| Error::Tool(e.to_string()))?;
    let mut ctx = ToolCallContext::new(call_id);
    ctx.extensions = clean.capabilities.clone();
    ctx.insert(nofy_tool::runtime::Cancellation(context.cancel.clone()));
    ctx.insert(nofy_tool::runtime::SessionContext(
        context.thread_id.clone(),
    ));
    ctx.insert(clean);
    Ok(ctx)
}

pub(crate) fn operation_key(
    state: &crate::RunState,
    context: &RunContext,
    call: &crate::ToolCall,
) -> Result<String, Error> {
    if let Some(operation) = crate::mailbox::command_operation(state, context, call)? {
        return Ok(operation);
    }
    serde_json::to_string(&(
        "tool",
        &context.thread_id,
        &context.run_id,
        state.model_sequence,
        &call.id,
    ))
    .map_err(|e| Error::Checkpoint(e.to_string()))
}

/// A source publishes an immutable catalog for one run. Revision identifies the
/// connection/configuration as well as schema; dispatchers must pin that binding.
#[derive(Clone)]
pub struct ToolSnapshot {
    pub revision: String,
    pub catalog: ToolCatalog,
}
#[async_trait::async_trait]
pub trait ToolSource: Send + Sync {
    async fn snapshot(&self, context: &RunContext) -> Result<ToolSnapshot, Error>;
}
