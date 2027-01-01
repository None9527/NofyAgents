//! Agents can be dispatched as tools or composed in application workflows.
use crate::{Agent, Error, RunContext, RunInput, RunOutcome, ToolEntry};
use nofy_tool::protocol::ToolId;
use nofy_tool::runtime::{ToolCallContext, ToolDispatch, ToolStream, TypedToolOutput};
use nofy_tool::types::ToolDefinition;
use std::sync::Arc;

/// A per-invocation control rail, separate from model-facing tool errors.
/// Only installed native orchestrators can access this typed capability.
#[derive(Clone, Default)]
pub(crate) struct ChildControl(pub Arc<std::sync::Mutex<Option<ChildOutcome>>>);
pub(crate) enum ChildOutcome {
    Paused(serde_json::Value),
    Cancelled,
    BudgetExceeded,
    Failed(String),
    ModelFailure(crate::model::ModelFailure),
    Storage(crate::StorageFailure),
    PolicyEvaluation {
        message: String,
        safe_to_retry: bool,
    },
    Checkpoint(String),
}

#[derive(Clone)]
pub(crate) struct ParentCheckpointer(pub Arc<dyn crate::Checkpointer>);

/// New opt-in attached primitive (or its root with live owned siblings)
/// can await the original durable approval without unwinding the task owner.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) struct LiveAttachedApproval {
    run_id: String,
    thread_id: String,
    require_owned_children: bool,
}
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
impl LiveAttachedApproval {
    pub(crate) fn new(run: &RunContext, require_owned_children: bool) -> Self {
        Self {
            run_id: run.run_id.clone(),
            thread_id: run.thread_id.clone(),
            require_owned_children,
        }
    }
    pub(crate) fn may_wait(&self, run: &RunContext) -> Result<bool, Error> {
        if self.run_id != run.run_id || self.thread_id != run.thread_id {
            return Ok(false);
        }
        if self.require_owned_children {
            return match run.capabilities.get::<crate::tasks::Scope>() {
                Some(scope) => scope.has_owned_live_primitives(),
                None => Ok(false),
            };
        }
        Ok(true)
    }
}

#[async_trait::async_trait]
pub(crate) trait ChildObserver: Send + Sync {
    #[cfg(feature = "workflow")]
    async fn control(&self, _parent: &RunContext, _record: ControlNodeRecord) -> Result<(), Error> {
        Ok(())
    }
    async fn reconciliation(
        &self,
        _child: &RunContext,
        _agent: &Agent,
    ) -> Result<Option<crate::reconciliation::ReconciliationInput>, Error> {
        Ok(None)
    }
    async fn started(
        &self,
        parent: &RunContext,
        child: &RunContext,
        agent: &Agent,
    ) -> Result<(), Error>;
    async fn finished(
        &self,
        child: &RunContext,
        result: &Result<RunOutcome, Error>,
    ) -> Result<(), Error>;
}
#[cfg(feature = "workflow")]
#[cfg_attr(not(feature = "sqlite"), allow(dead_code))]
pub(crate) struct ControlNodeRecord {
    pub context: RunContext,
    pub label: String,
    pub kind: String,
    pub reference: crate::registry::ModuleRef,
    pub node_id: String,
    pub checkpoint_key: String,
    pub composition: String,
    pub status: String,
    pub error: Option<String>,
}
#[derive(Clone)]
pub(crate) struct ChildObserverBinding(pub Arc<dyn ChildObserver>);

struct ChildAgent {
    program: Agent,
    // A primitive tool is a model-free program, not a resumable physical
    // dispatcher. The child checkpoint protects the actual tool admission.
    primitive: Option<String>,
}

// A task boundary prevents recursive Agent polling from consuming one host
// stack per level. JoinSet owns the child: dropping an interrupted parent
// aborts its child future, preserving the original uncertain-effect boundary.
async fn invoke_child(
    child: Agent,
    input: RunInput,
    context: RunContext,
) -> Result<RunOutcome, Error> {
    let mut task = tokio::task::JoinSet::new();
    task.spawn(async move { child.invoke(input, context).await });
    task.join_next()
        .await
        .ok_or_else(|| Error::Checkpoint("child execution task missing".into()))?
        .map_err(|error| Error::Checkpoint(format!("child execution interrupted: {error}")))?
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum ChildGroupReceipt {
    Completed { outcome: Box<RunOutcome> },
    ModelError { message: String },
    ModelFailure { failure: crate::model::ModelFailure },
    ToolError { message: String },
    CompositionError { message: String },
}
impl ChildGroupReceipt {
    pub(crate) fn can_settle(result: &Result<RunOutcome, Error>, context: &RunContext) -> bool {
        match result {
            Ok(RunOutcome::Completed { .. }) => true,
            Ok(RunOutcome::Cancelled { .. } | RunOutcome::BudgetExceeded { .. }) => context
                .capabilities
                .get::<crate::tasks::AttachedCancellation>()
                .is_some_and(|attached| attached.0.is_cancelled()),
            Ok(RunOutcome::Paused { .. })
            | Err(
                Error::Checkpoint(_)
                | Error::Storage(_)
                | Error::PolicyEvaluation { .. }
                | Error::GovernancePaused(_)
                | Error::Cancelled
                | Error::BudgetExceeded,
            ) => false,
            Err(_) => true,
        }
    }
    pub(crate) fn from_result(result: &Result<RunOutcome, Error>) -> Result<Self, Error> {
        match result {
            Ok(outcome) => Ok(Self::Completed {
                outcome: Box::new(outcome.clone()),
            }),
            Err(Error::Model(message)) => Ok(Self::ModelError {
                message: message.clone(),
            }),
            Err(Error::ModelFailure(failure)) => Ok(Self::ModelFailure {
                failure: failure.clone(),
            }),
            Err(Error::Tool(message)) => Ok(Self::ToolError {
                message: message.clone(),
            }),
            Err(Error::Composition(message)) => Ok(Self::CompositionError {
                message: message.clone(),
            }),
            Err(other) => Ok(Self::CompositionError {
                message: other.to_string(),
            }),
        }
    }
    pub(crate) fn into_result(self) -> Result<RunOutcome, Error> {
        match self {
            Self::Completed { outcome } => Ok(*outcome),
            Self::ModelError { message } => Err(Error::Model(message)),
            Self::ModelFailure { failure } => Err(Error::ModelFailure(failure)),
            Self::ToolError { message } => Err(Error::Tool(message)),
            Self::CompositionError { message } => Err(Error::Composition(message)),
        }
    }
}

fn tool_error_kind(code: Option<&str>) -> nofy_tool::runtime::ToolErrorKind {
    use nofy_tool::runtime::ToolErrorKind::*;
    match code {
        Some("not_implemented") => NotImplemented,
        Some("invalid_arguments") => InvalidArguments,
        Some("not_found") => NotFound,
        Some("permission_denied") => PermissionDenied,
        Some("unauthorized") => Unauthorized,
        Some("timeout") => Timeout,
        Some("cancelled") => Cancelled,
        Some("rate_limited") => RateLimited,
        Some("service_unavailable") => ServiceUnavailable,
        Some("network_error") => NetworkError,
        Some("execution") => Execution,
        Some("terminal_error") => TerminalError,
        _ => Custom,
    }
}

async fn child_hook(
    parent: &RunContext,
    child: &RunContext,
    name: &str,
    payload: serde_json::Value,
    context: &ToolCallContext,
) -> Result<(), nofy_tool::runtime::ToolError> {
    let Some(bus) = parent.capabilities.get::<crate::hooks::HookBusBinding>() else {
        return Ok(());
    };
    let epoch = crate::controllers::epoch(child)
        .await
        .map_err(|e| nofy_tool::runtime::ToolError::custom("child_control", e.to_string()))?;
    let operation = format!("child:{}:control:{epoch}:{name}", child.run_id);
    #[cfg(feature = "workflow")]
    let parent_with_replay = {
        let mut source = parent.clone();
        source
            .capabilities
            .insert(crate::hooks::HookReplaySource::new(
                name, &operation, &source,
            ));
        source
    };
    #[cfg(feature = "workflow")]
    let parent = &parent_with_replay;
    let result = bus
        .0
        .emit(
            &crate::hooks::runtime_owner(),
            name,
            &operation,
            payload,
            parent,
        )
        .await
        .map_err(|e| nofy_tool::runtime::ToolError::custom("child_hook", e.to_string()))?;
    if let crate::hooks::HookDecision::Pause { reason } = result.control {
        let control = context.get::<ChildControl>().ok_or_else(|| {
            nofy_tool::runtime::ToolError::custom(
                "missing_control",
                "child hook suspension requires a control rail",
            )
        })?;
        *control.0.lock().map_err(|_| {
            nofy_tool::runtime::ToolError::custom("control_poisoned", "child control poisoned")
        })? = Some(ChildOutcome::Paused(reason));
        return Err(nofy_tool::runtime::ToolError::custom(
            "child_control",
            "child hook paused",
        ));
    }
    Ok(())
}

#[async_trait::async_trait]
impl ToolDispatch for ChildAgent {
    fn approval_effect(&self) -> nofy_tool::runtime::dispatch::ApprovalEffect {
        // The delegate's concrete tool calls inherit the parent's approval mode.
        nofy_tool::runtime::dispatch::ApprovalEffect::SessionControl
    }

    fn is_resumable(&self) -> bool {
        true
    }
    fn recovery_identity(&self) -> Option<String> {
        Some(self.program.composition_identity().to_string())
    }
    async fn call(
        &self,
        id: ToolId,
        args: serde_json::Value,
        context: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        let result = async {
            let parent = context.get::<RunContext>().ok_or_else(|| {
                nofy_tool::runtime::ToolError::custom(
                    "missing_context",
                    "child agent requires RunContext",
                )
            })?;
            let mut child_context = (*parent).clone();
            crate::identity::bind(&mut child_context, self.program.settings().scope_identity)
                .map_err(|error| nofy_tool::runtime::ToolError::custom("child_identity", error.to_string()))?;
            let identity = crate::identity::child_id(&child_context, &parent.thread_id, &parent.run_id,
                context.get::<crate::context::ToolInvocationState>().map(|view|view.state().model_sequence), context.call_id.as_str());
            child_context.thread_id = identity.clone();
            child_context.run_id = identity;
            #[cfg(any(feature = "sqlite", feature = "network-storage"))]
            if self.primitive.is_some() {
                child_context.capabilities.insert(LiveAttachedApproval::new(&child_context, false));
            }
            if let Some(control) = parent.capabilities.get::<crate::governance::BudgetControl>() {
                let mut control = (*control).clone();
                control.depth = control.depth.checked_add(1).ok_or_else(|| nofy_tool::runtime::ToolError::custom("child_depth", "child depth overflow"))?;
                child_context.capabilities.insert(control);
            }
            let lineage=parent.capabilities.get::<crate::events::RunLineage>();
            child_context.capabilities.insert(crate::events::RunLineage {
                root_run_id:lineage.as_ref().map_or_else(||parent.run_id.clone(),|lineage|lineage.root_run_id.clone()),
                parent_run_id:Some(parent.run_id.clone()),node_id:Some(context.call_id.as_str().to_string()),
            });
            let (mut child, input, initial) = if let Some(name) = &self.primitive {
                let call = crate::ToolCall { id: "attached-root".into(), name: name.clone(), arguments: args };
                let input = serde_json::to_string(&call).map_err(|e| nofy_tool::runtime::ToolError::invalid_arguments(e.to_string()))?;
                let program = self.program.bind_tool_program(call)
                    .map_err(|e| nofy_tool::runtime::ToolError::invalid_arguments(e.to_string()))?;
                (program, input, RunInput::default())
            } else {
                let input = args.get("prompt").and_then(|v| v.as_str()).ok_or_else(|| {
                    nofy_tool::runtime::ToolError::invalid_arguments("prompt must be a string")
                })?.to_owned();
                (self.program.clone(), input.clone(), RunInput::new(input))
            };
            // One root owns the execution tree's transactional fence. A child
            // keeps its standalone backend only when no parent store is bound.
            if let Some(store)=context.get::<ParentCheckpointer>() {
                child=child.with_checkpointer(store.0.clone());
            }
            let resume=context.get::<nofy_tool::runtime::ResumeInvocation>().is_some_and(|flag| flag.0);
            let has_state=if resume {
                if let Some(store)=child.checkpoint_store() {
                    store.load(&child.checkpoint_key(&child_context.thread_id)).await
                        .map_err(|e| nofy_tool::runtime::ToolError::custom("child_checkpoint",e.to_string()))?.is_some()
                } else { false }
            } else { false };
            let controller=child_context.capabilities.get::<crate::controllers::ControllerBinding>();
            let cancelled=if let Some(controller)=&controller {controller.cancel(&child_context.run_id).await.map_err(|e|nofy_tool::runtime::ToolError::custom("child_control",e.to_string()))?}else{None};
            let retry=if let Some(controller)=&controller {controller.input(&child_context.run_id).await.map_err(|e|nofy_tool::runtime::ToolError::custom("child_control",e.to_string()))?}else{None};
            let epoch=if let Some(controller)=&controller {controller.group_epoch(&child_context.run_id).await.map_err(|e|nofy_tool::runtime::ToolError::custom("child_control",e.to_string()))?}else{0};
            let invocation=if let Some(cancelled)=cancelled {
                let root=child_context.capabilities.get::<crate::events::RunLineage>().map(|lineage|lineage.root_run_id.clone());
                if cancelled.address.run_id!=child_context.run_id || cancelled.address.thread_id!=child_context.thread_id || cancelled.address.agent!=child.name() || root.as_deref()!=Some(&cancelled.address.root_run_id) {
                    return Err(nofy_tool::runtime::ToolError::custom("child_control","cancel resume recipient changed"));
                }
                if has_state {RunInput::resume_after_cancel(cancelled.through)} else {initial.clone()}
            }else if let Some(command)=retry {
                if !has_state {return Err(nofy_tool::runtime::ToolError::custom("child_control","retry target has no checkpoint"));}
                RunInput::retry_model(command)
            }else if has_state {RunInput::resume()} else {initial.clone()};
            if self.primitive.is_none() {
                child_hook(&parent,&child_context,"subagent_start",serde_json::json!({"id":child_context.run_id,"agent":child.name()}),&context).await?;
            }
            let observer=parent.capabilities.get::<ChildObserverBinding>();
            if let Some(observer)=&observer {
                observer.0.started(&parent,&child_context,&child).await
                    .map_err(|e| nofy_tool::runtime::ToolError::custom("child_receipt",e.to_string()))?;
                if has_state
                    && let Some(receipt) = observer.0.reconciliation(&child_context, &child).await
                        .map_err(|e| nofy_tool::runtime::ToolError::custom("child_reconciliation",e.to_string()))? {
                        child_context.capabilities.insert(receipt);
                    }
            }
            let cost = crate::governance::BudgetCost { child_calls: 1, ..Default::default() };
            let operation = crate::identity::key_hash(
                "child-control",
                &[&child_context.run_id, &epoch.to_string()],
            );
            let fingerprint = crate::governance::child_fingerprint(child.composition_identity(), &input);
            let admission = crate::governance::reserve(&child_context, &operation, &fingerprint, cost,
                crate::governance::BudgetActivity::Child, false, resume).await;
            let outcome = match admission {
                Ok(crate::governance::GroupAdmission::Replay(receipt)) => serde_json::from_value::<ChildGroupReceipt>(receipt.value)
                    .map_err(|e| nofy_tool::runtime::ToolError::custom("child_receipt", e.to_string()))?
                    .into_result(),
                Ok(crate::governance::GroupAdmission::Ready(held)) => {
                    let outcome = invoke_child(child.clone(), invocation, child_context.clone()).await;
                    if ChildGroupReceipt::can_settle(&outcome, &child_context) {
                        let receipt = ChildGroupReceipt::from_result(&outcome)
                            .map_err(|e| nofy_tool::runtime::ToolError::custom("child_receipt", e.to_string()))?;
                        let receipt = crate::governance::BudgetReceipt { used: cost,
                            value: serde_json::to_value(receipt).map_err(|e| nofy_tool::runtime::ToolError::custom("child_receipt", e.to_string()))? };
                        match crate::governance::settle(&held, receipt).await { Ok(()) => outcome, Err(error) => Err(error) }
                    } else { outcome }
                }
                Err(error) => Err(error),
            };
            let outcome = match outcome {
                Err(Error::BudgetExceeded) => Ok(RunOutcome::BudgetExceeded { state: Default::default() }),
                Err(Error::Cancelled) => Ok(RunOutcome::Cancelled { state: Default::default() }),
                Err(Error::GovernancePaused(reason)) => Ok(RunOutcome::Paused { reason, state: Default::default() }),
                result => result,
            };
            if outcome.is_err() && !matches!(&outcome,Err(Error::Checkpoint(_) | Error::Storage(_) | Error::PolicyEvaluation { .. }))
                && let Some(controller)=&controller
                    && let Err(error)=controller.record_failure(&child_context.run_id,epoch,child.composition_identity()).await {
                        let control=context.get::<ChildControl>().ok_or_else(||nofy_tool::runtime::ToolError::custom("missing_control","child journal requires a runtime control rail"))?;
                        *control.0.lock().map_err(|_|nofy_tool::runtime::ToolError::custom("control_poisoned","child control poisoned"))?=Some(ChildOutcome::Checkpoint(error.to_string()));
                        return Err(nofy_tool::runtime::ToolError::custom("child_retry_journal",error.to_string()));
                    }
            if let Some(observer)=&observer {
                observer.0.finished(&child_context,&outcome).await
                    .map_err(|e| nofy_tool::runtime::ToolError::custom("child_receipt",e.to_string()))?;
            }
            if self.primitive.is_none() && !matches!(&outcome,Ok(RunOutcome::Paused{..}) | Err(Error::Checkpoint(_) | Error::Storage(_) | Error::PolicyEvaluation { .. })) {
                let status=outcome.as_ref().map_or("failed", crate::runtime_contract::run_outcome_status);
                child_hook(&parent,&child_context,"subagent_finished",serde_json::json!({"id":child_context.run_id,"agent":child.name(),"status":status}),&context).await?;
            }
            let nonterminal = match outcome {
                Ok(RunOutcome::Completed { output, state }) => {
                    if self.primitive.is_some() {
                        // Preserve the actual primitive outcome, including non-zero
                        // command exits. A policy denial is an error, not success.
                        let Some(crate::Message::Tool { content, is_error, .. }) = state.messages.last() else {
                            return Err(nofy_tool::runtime::ToolError::custom("attached_result", "tool program completed without its result"));
                        };
                        if *is_error {
                            // Legacy failed content may not carry a typed kind.
                            // Preserve its text and native details while carrying
                            // the structured current receipt unchanged.
                            let detail = content.get("error").and_then(serde_json::Value::as_str)
                                .map(str::to_owned).unwrap_or_else(|| content.to_string());
                            let mut details = serde_json::json!({
                                "code":content.get("code").and_then(serde_json::Value::as_str).unwrap_or("attached_tool_failed"),
                                "original":content,
                                "child_run_id": child_context.run_id,
                                "child_thread_id": child_context.thread_id
                            });
                            if let Some(phase)=content.get("phase") {
                                details.as_object_mut().ok_or_else(|| nofy_tool::runtime::ToolError::custom("attached_result", "invalid attached error details"))?.insert("phase".into(), phase.clone());
                            }
                            return Err(nofy_tool::runtime::ToolError::new(
                                tool_error_kind(content.get("kind").and_then(serde_json::Value::as_str)),
                                detail,
                            ).with_details(details));
                        }
                        let value = content.get("value").cloned().ok_or_else(|| nofy_tool::runtime::ToolError::custom("attached_result", "tool program result has no value"))?;
                        return Ok(TypedToolOutput::from_value(id, value));
                    }
                    return Ok(TypedToolOutput::from_value(
                        id,
                        serde_json::json!({"output":output,"status":state.completion_info.terminal_status(),"info":state.completion_info}),
                    ));
                }
                Ok(RunOutcome::Paused { reason, .. }) => ChildOutcome::Paused(serde_json::json!({
                    "kind": "child_paused",
                    "thread_id": child_context.thread_id,
                    "run_id": child_context.run_id,
                    "reason": reason
                })),
                Ok(RunOutcome::Cancelled { .. }) => ChildOutcome::Cancelled,
                Ok(RunOutcome::BudgetExceeded { .. }) => ChildOutcome::BudgetExceeded,
                Err(Error::Checkpoint(error)) => ChildOutcome::Checkpoint(error),
                Err(Error::Storage(error)) => ChildOutcome::Storage(error),
                Err(Error::PolicyEvaluation { message, safe_to_retry }) =>
                    ChildOutcome::PolicyEvaluation { message, safe_to_retry },
                Err(Error::ModelFailure(mut failure)) => {
                    if !failure.details.is_object() {
                        failure.details = serde_json::json!({"native_details":failure.details});
                    }
                    // Attach actual runtime-assigned lineage rather than
                    // accepting an origin supplied by a provider/tool.
                    let fields = failure.details.as_object_mut().ok_or_else(|| nofy_tool::runtime::ToolError::custom("child_receipt", "invalid child failure details"))?;
                    fields.insert("_nofy_child_scope".into(), serde_json::json!({
                        "run_id":child_context.run_id,
                        "thread_id":child_context.thread_id,
                        "agent":child.name()
                    }));
                    // A workflow may declare a whole-node retry. Only the
                    // runtime's own exact settled-failure ticket supplies that
                    // authorization predicate, not a provider status or hint.
                    match child.model_retry_ticket(&child_context.thread_id, &child_context.run_id).await {
                        Ok(ticket) => {
                            fields.insert("_nofy_child_retry_ticket".into(), serde_json::json!(ticket));
                            ChildOutcome::ModelFailure(failure)
                        }
                        Err(Error::Storage(error)) => ChildOutcome::Storage(error),
                        Err(error) => ChildOutcome::Checkpoint(format!("child retry ticket could not be observed: {error}")),
                    }
                }
                Err(error) => ChildOutcome::Failed(error.to_string()),
            };
            let control = context.get::<ChildControl>().ok_or_else(|| {
                nofy_tool::runtime::ToolError::custom(
                    "missing_control",
                    "child suspension requires a runtime control rail",
                )
            })?;
            *control.0.lock().map_err(|_| {
                nofy_tool::runtime::ToolError::custom("control_poisoned", "child control poisoned")
            })? = Some(nonterminal);
            Err(nofy_tool::runtime::ToolError::custom(
                "child_control",
                "child returned a nonterminal control outcome",
            ))
        }
        .await;
        nofy_tool::runtime::terminal_only(result)
    }
}

/// Adapt the exact static tool to a model-free, governed child program.
pub(crate) fn attached_primitive(program: Agent, entry: &ToolEntry) -> ToolEntry {
    ToolEntry {
        definition: entry.definition.clone(),
        dispatch: Arc::new(ChildAgent {
            program,
            primitive: Some(entry.definition.function.name.clone()),
        }),
    }
}

impl Agent {
    pub fn as_tool(&self, name: impl Into<String>, description: impl Into<String>) -> ToolEntry {
        ToolEntry {
            definition: ToolDefinition::function(
                name,
                Some(description),
                serde_json::json!({
                    "type":"object", "properties":{"prompt":{"type":"string"}}, "required":["prompt"], "additionalProperties":false
                }),
            ),
            dispatch: Arc::new(ChildAgent {
                program: self.clone(),
                primitive: None,
            }),
        }
    }
}

struct SequenceModel {
    steps: usize,
}
#[async_trait::async_trait]
impl crate::Model for SequenceModel {
    async fn complete(
        &self,
        request: crate::ModelRequest,
        _: &RunContext,
    ) -> Result<crate::ModelResponse, Error> {
        let (start, input) = request
            .messages
            .iter()
            .enumerate()
            .rev()
            .find_map(|(idx, message)| match message {
                crate::Message::User { content } => Some((idx, content)),
                _ => None,
            })
            .ok_or_else(|| Error::Composition("sequence requires user input".into()))?;
        let results: Vec<_> = request
            .messages
            .get(start.saturating_add(1)..)
            .unwrap_or(&[])
            .iter()
            .filter_map(|message| match message {
                crate::Message::Tool {
                    content, is_error, ..
                } => Some((content, *is_error)),
                _ => None,
            })
            .collect();
        let value = if let Some((result, is_error)) = results.last() {
            if *is_error {
                return Err(Error::Composition(format!(
                    "sequence child failed: {result}"
                )));
            }
            let result = result
                .get("value")
                .ok_or_else(|| Error::Composition("invalid sequence child result".into()))?;
            let output = result
                .get("output")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| Error::Composition("invalid sequence child output".into()))?
                .to_string();
            // Old durable tool results already carry the raw completion info.
            // Derive status from it rather than trusting arbitrary value.status.
            let info: crate::CompletionInfo =
                serde_json::from_value(result.get("info").cloned().ok_or_else(|| {
                    Error::Composition("missing sequence child completion info".into())
                })?)
                .map_err(|e| {
                    Error::Composition(format!("invalid sequence child completion info: {e}"))
                })?;
            if info.terminal_status() != crate::events::RunStatus::Completed {
                return Ok(crate::ModelResponse {
                    output,
                    info: crate::CompletionInfo {
                        stop_reason: info.stop_reason,
                        refusal: info.refusal,
                        structured_output: info.structured_output,
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            output
        } else {
            input.clone()
        };
        Ok(if results.len() == self.steps {
            crate::ModelResponse {
                output: value,
                ..Default::default()
            }
        } else if results.len() < self.steps {
            crate::ModelResponse {
                tool_calls: vec![crate::ToolCall {
                    id: format!("sequence_{}", results.len()),
                    name: format!("step_{}", results.len()),
                    arguments: serde_json::json!({"prompt":value}),
                }],
                ..Default::default()
            }
        } else {
            return Err(Error::Composition("sequence has extra results".into()));
        })
    }
}

/// A sequence is an ordinary Agent with a deterministic coordinator. Install a
/// checkpointer and invoke/resume it to preserve every child control outcome.
pub fn sequence_agent(name: impl Into<String>, agents: &[Agent]) -> Result<Agent, Error> {
    if agents.is_empty() {
        return Err(Error::Composition(
            "sequence requires at least one agent".into(),
        ));
    }
    let mut components = crate::Components::default();
    components.models.insert(
        "sequence".into(),
        Arc::new(SequenceModel {
            steps: agents.len(),
        }),
    );
    components.prompts.insert(
        "sequence".into(),
        Arc::new(crate::StaticPrompt(String::new())),
    );
    let mut tools = crate::ToolCatalog::new();
    for (index, agent) in agents.iter().enumerate() {
        tools.insert(agent.as_tool(format!("step_{index}"), format!("Sequence step {index}")))?;
    }
    components.tool_packs.insert("sequence".into(), tools);
    crate::AgentBuilder::new(name)
        .model("sequence")
        .prompt("sequence")
        .tools("sequence")
        .settings(crate::Settings {
            max_steps: Some(
                agents
                    .len()
                    .checked_add(1)
                    .ok_or_else(|| Error::Composition("too many sequence stages".into()))?,
            ),
            ..Default::default()
        })
        .compile(&components)
}

/// Compatibility convenience for callers wanting only the final text. Use
/// sequence_agent for typed pause, cancellation, budget and durable recovery.
pub async fn sequence(
    agents: &[Agent],
    input: String,
    context: RunContext,
) -> Result<String, Error> {
    if agents.is_empty() {
        return Ok(input);
    }
    match sequence_agent("sequence", agents)?
        .invoke(RunInput::new(input), context)
        .await?
    {
        RunOutcome::Completed { output, state }
            if state.completion_info.terminal_status() == crate::events::RunStatus::Completed =>
        {
            Ok(output)
        }
        outcome => Err(Error::Composition(format!(
            "sequence stopped: {}",
            outcome.status().as_str()
        ))),
    }
}

/// Application-selected routing keeps business decisions out of the runtime.
pub async fn route(
    agents: &std::collections::BTreeMap<String, Agent>,
    selected: &str,
    input: RunInput,
    mut context: RunContext,
) -> Result<RunOutcome, Error> {
    let agent = agents
        .get(selected)
        .ok_or_else(|| Error::Composition(format!("unregistered route: {selected}")))?;
    context.thread_id = format!("{}:route:{}:{selected}", context.thread_id, selected.len());
    agent.invoke(input, context).await
}

/// Run independent branches concurrently, retaining order and every outcome.
/// Each branch has its own checkpoint namespace and shares parent cancellation.
pub async fn parallel(
    agents: &[Agent],
    input: RunInput,
    context: RunContext,
) -> Vec<Result<RunOutcome, Error>> {
    futures::future::join_all(agents.iter().enumerate().map(|(index, agent)| {
        let mut child = context.clone();
        child.thread_id = format!("{}:parallel:{index}", context.thread_id);
        child.run_id = format!("{}:parallel:{index}", context.run_id);
        agent.invoke(input.clone(), child)
    }))
    .await
}

#[cfg(test)]
mod failure_receipt_tests {
    use super::*;

    #[test]
    fn typed_model_failure_survives_child_receipt_and_old_string_is_readable() {
        let failure = crate::model::ModelFailure {
            category: "rate_limit".into(),
            message: "limited".into(),
            status: Some(429),
            retryable: true,
            retry_after_ms: Some(2500),
            code: Some("rate_limited".into()),
            details: serde_json::json!({"retry_document":"provider"}),
        };
        let result: Result<RunOutcome, Error> = Err(failure.clone().into());
        let receipt = ChildGroupReceipt::from_result(&result).unwrap();
        let encoded = serde_json::to_value(receipt).unwrap();
        let restored = serde_json::from_value::<ChildGroupReceipt>(encoded).unwrap();
        match restored.into_result() {
            Err(Error::ModelFailure(typed)) => assert_eq!(
                serde_json::to_value(typed).unwrap(),
                serde_json::to_value(failure).unwrap()
            ),
            other => panic!("typed failure was downgraded: {other:?}"),
        }
        let legacy = serde_json::from_value::<ChildGroupReceipt>(
            serde_json::json!({"kind":"model_error","message":"legacy"}),
        )
        .unwrap();
        assert!(matches!(legacy.into_result(), Err(Error::Model(message)) if message=="legacy"));
    }
}
