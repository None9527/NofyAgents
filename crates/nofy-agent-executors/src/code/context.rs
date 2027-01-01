//! Portable pure plans and transforms; optional sampling keeps native receipts.
use super::{Executor, Request, rhai};
mod indexed;
use nofy_agent_runtime::{context_policy::*, registry::*, *};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

fn operations() -> u64 {
    200_000
}
fn timeout() -> u64 {
    1_000
}
fn disabled(value: &bool) -> bool {
    !*value
}
fn bytes() -> usize {
    4 * 1024 * 1024
}
#[derive(Clone, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native_policy: Option<NativePolicy>,
    #[serde(default)]
    parameters: Value,
    #[serde(default)]
    model: bool,
    #[serde(default, skip_serializing_if = "disabled")]
    active_projection: bool,
    #[serde(default, skip_serializing_if = "disabled")]
    indexed_projection: bool,
    #[serde(default, skip_serializing_if = "disabled")]
    native_epoch_recording: bool,
    #[serde(default, skip_serializing_if = "disabled")]
    native_epoch_selection: bool,
    #[serde(default, skip_serializing_if = "disabled")]
    historical_scopes: bool,
    #[serde(default, skip_serializing_if = "disabled")]
    media_projection: bool,
    #[serde(default = "operations")]
    max_operations: u64,
    #[serde(default = "timeout")]
    timeout_ms: u64,
    #[serde(default = "bytes")]
    max_input_bytes: usize,
    #[serde(default = "bytes")]
    max_output_bytes: usize,
}
#[derive(Clone, Copy, Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum NativePolicy {
    IndexedCompactionV1,
    IndexedCompactionV2,
}

pub struct ContextPolicyFactory {
    executor: Arc<dyn Executor>,
}
impl ContextPolicyFactory {
    pub fn new(executor: Arc<dyn Executor>) -> Self {
        Self { executor }
    }
}
impl ModuleFactory for ContextPolicyFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            factory: "context.programmed".into(),
            revision: "pure-json-v1".into(),
            kind: ModuleKind::ContextPolicy,
            config_schema: json!({"type":"object","oneOf":[{"required":["source"]},{"required":["native_policy"]}],"additionalProperties":false,"properties":{
                "source":{"type":"string","minLength":1,"maxLength":1048576},"native_policy":{"enum":["indexed_compaction_v1","indexed_compaction_v2"]},"parameters":{},"model":{"type":"boolean"},"active_projection":{"type":"boolean"},"indexed_projection":{"type":"boolean"},"native_epoch_recording":{"type":"boolean"},"native_epoch_selection":{"type":"boolean"},"historical_scopes":{"type":"boolean"},"media_projection":{"type":"boolean"},
                "max_operations":{"type":"integer","minimum":1,"maximum":10000000},
                "timeout_ms":{"type":"integer","minimum":1,"maximum":600000},
                "max_input_bytes":{"type":"integer","minimum":1,"maximum":16777216},
                "max_output_bytes":{"type":"integer","minimum":1,"maximum":16777216}
            }}),
            input_schema: None,
            output_schema: None,
            dependencies: Default::default(),
            required_capabilities: Default::default(),
        }
    }
    fn config_dependencies(&self, value: &Value) -> Result<BTreeMap<String, ModuleKind>, Error> {
        let config: Config =
            serde_json::from_value(value.clone()).map_err(|e| Error::Composition(e.to_string()))?;
        Ok(if config.model {
            BTreeMap::from([("model".into(), ModuleKind::Model)])
        } else {
            BTreeMap::new()
        })
    }
    fn build(
        &self,
        value: &Value,
        dependencies: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, Error> {
        settings::validate_json_value(&self.descriptor().config_schema, value)?;
        let config: Config =
            serde_json::from_value(value.clone()).map_err(|e| Error::Composition(e.to_string()))?;
        if config.media_projection && !config.historical_scopes {
            return Err(Error::Composition(
                "media projection requires historical scopes".into(),
            ));
        }
        if config.historical_scopes && !config.indexed_projection {
            return Err(Error::Composition(
                "historical scopes require indexed projection".into(),
            ));
        }
        if config.native_epoch_selection && !config.native_epoch_recording {
            return Err(Error::Composition(
                "native epoch selection requires recording".into(),
            ));
        }
        if config.native_epoch_recording && !config.indexed_projection {
            return Err(Error::Composition(
                "native exchange recording requires indexed context".into(),
            ));
        }
        if config.indexed_projection && !config.active_projection {
            return Err(Error::Composition(
                "indexed context requires active projection".into(),
            ));
        }
        let native_params = if config.native_policy.is_some() {
            if !config.source.is_empty() || !config.indexed_projection {
                return Err(Error::Composition(
                    "native indexed policy requires indexed projection and no script source".into(),
                ));
            }
            Some(indexed::Parameters::parse(&config.parameters)?)
        } else {
            config
                .request(Value::Null)
                .validate()
                .map_err(|e| Error::Composition(e.to_string()))?;
            rhai::validate(&config.source, config.max_operations).map_err(Error::Composition)?;
            None
        };
        let model = if config.model {
            let Some(ModuleInstance::Model(model)) = dependencies.get("model") else {
                return Err(Error::Composition(
                    "context sampling requires its declared Model".into(),
                ));
            };
            Some(model.clone())
        } else {
            None
        };
        let identity = system::content_digest(&config)?;
        Ok(ModuleInstance::ContextPolicy(Arc::new(ProgrammedContext {
            config,
            native_params,
            model,
            identity,
            executor: self.executor.clone(),
        })))
    }
}
impl Config {
    fn request(&self, input: Value) -> Request {
        Request {
            source: self.source.clone(),
            input,
            max_operations: self.max_operations,
            timeout_ms: self.timeout_ms,
            max_input_bytes: self.max_input_bytes,
            max_output_bytes: self.max_output_bytes,
        }
    }
}
struct ProgrammedContext {
    config: Config,
    native_params: Option<indexed::Parameters>,
    executor: Arc<dyn Executor>,
    model: Option<Arc<dyn Model>>,
    identity: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    messages: Vec<Message>,
    retained_from: usize,
    retained_at: usize,
    #[serde(default)]
    metadata: Value,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectionUpdate {
    start: usize,
    end: usize,
    summary: Message,
    #[serde(default)]
    metadata: Value,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RetainUpdate {
    retained_original: bool,
    #[serde(default)]
    metadata: Value,
}
#[derive(Deserialize)]
#[serde(untagged)]
enum ScriptUpdate {
    History(Update),
    Projection(ProjectionUpdate),
    Retain(RetainUpdate),
}
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Preparation {
    Update {
        update: ScriptUpdate,
    },
    Sample {
        request: ModelRequest,
        #[serde(default)]
        data: Value,
    },
}
fn message_has_media(message: &Message) -> bool {
    match message {
        Message::UserParts { content } => content
            .iter()
            .any(|part| !matches!(part, InputPart::Text { .. })),
        Message::Tool { content, .. } => nofy_agent_runtime::media::tool_model_blocks(content)
            .or_else(|| content.get("content").and_then(Value::as_array))
            .is_some_and(|blocks| blocks.iter().any(is_compact_binary_block)),
        _ => false,
    }
}
fn legacy_has_media(state: &RunState) -> bool {
    state
        .messages
        .iter()
        .chain(state.input_progress.capture.values())
        .any(message_has_media)
}
impl ProgrammedContext {
    fn state_input(
        &self,
        state: &RunState,
        phase: &str,
        plan: Option<&Value>,
    ) -> Result<Value, Error> {
        if self.config.indexed_projection {
            let text_input = compact_metadata_message;
            let turn = state.hook_progress.input_start_index.unwrap_or(1);
            if phase == "plan" {
                let current = state
                    .input_progress
                    .capture
                    .get(&turn)
                    .or_else(|| state.messages.get(turn))
                    .map(text_input);
                let mut index = projection_source_index(state)?;
                if self.config.native_epoch_selection
                    && let Some(start) = unobserved_result_start(state)
                {
                    index.spans.retain(|span| span.end <= start);
                }
                let scopes = if self.config.historical_scopes {
                    historical_scope_spans(state)?
                        .into_iter()
                        .filter(|scope| {
                            self.config.media_projection
                                || !historical_scope_contains_media(state, scope.start, scope.end)
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let rejected: Vec<_> = state
                    .context_progress
                    .rejected_native_epochs
                    .values()
                    .flatten()
                    .filter(|s| s.starts_with("scope:"))
                    .collect();
                return Ok(
                    json!({"index":index, "current_input":current,"historical_spans":scopes,"rejected_scopes":rejected,"manual_available":!self.config.historical_scopes || state.context_progress.manual_context_input!=Some(turn),
                    "pending":state.pending_model.is_some() || !state.pending_tools.is_empty() || state.in_flight.is_some()}),
                );
            }
            let plan =
                plan.ok_or_else(|| Error::Composition("missing indexed projection plan".into()))?;
            let index = |key: &str| -> Result<usize, Error> {
                plan.get(key)
                    .and_then(Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok())
                    .ok_or_else(|| Error::Composition(format!("invalid indexed projection {key}")))
            };
            if index("length")? != state.messages.len() || index("turn")? != turn {
                return Err(Error::Composition(
                    "indexed context input boundary changed".into(),
                ));
            }
            if plan.get("historical_scope").and_then(Value::as_bool) == Some(true) {
                if !self.config.historical_scopes {
                    return Err(Error::Composition("historical scope not enabled".into()));
                }
                if phase != "prepare" {
                    return Ok(json!({"tool_identity":null}));
                }
                // Prefer complete original model-visible evidence whenever the
                // source can fit the declared sample window. Otherwise use the
                // reversible navigation view, not an implicit relevance filter.
                let start = index("start")?;
                let end = index("keep")?;
                if !self.config.media_projection
                    && historical_scope_contains_media(state, start, end)
                {
                    return Err(Error::Composition(
                        "historical media projection is not enabled for this policy".into(),
                    ));
                }
                let mut source = historical_scope_source(state, start, end)?;
                if phase == "prepare"
                    && let Some(original) = historical_scope_original(state, start, end)?
                {
                    let cap = self
                        .config
                        .parameters
                        .get("context_window")
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                        / 3;
                    if estimate_model_request_text(&ModelRequest {
                        messages: original.clone(),
                        tools: Vec::new(),
                        settings: Value::Null,
                    })? <= cap
                    {
                        source = original;
                    }
                }
                let source = source
                    .iter()
                    .map(compact_metadata_message)
                    .collect::<Vec<_>>();
                let goal = state
                    .input_progress
                    .capture
                    .get(&turn)
                    .or_else(|| state.messages.get(turn))
                    .map(text_input);
                return Ok(
                    json!({"source":source,"source_goal":null,"current_goal":goal,"tool_identity":null}),
                );
            }
            let tool_result = plan
                .get("tool_result")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if self.config.native_epoch_selection
                && unobserved_result_start(state)
                    .is_some_and(|start| index("keep").is_ok_and(|end| end > start))
            {
                return Err(Error::Composition(
                    "context plan would retire an unobserved tool result".into(),
                ));
            }
            let (source, anchor, goal) =
                projection_indexed_source(state, index("start")?, index("keep")?, tool_result)?;
            if phase == "prepare" {
                return Ok(
                    json!({"source":source,"source_goal":text_input(&anchor),"current_goal":text_input(&goal)}),
                );
            }
            let identity = match source.first() {
                Some(Message::Tool {
                    call_id, is_error, ..
                }) if tool_result => json!({"call_id":call_id,"is_error":is_error}),
                _ => Value::Null,
            };
            return Ok(json!({"tool_identity":identity}));
        }

        if !self.config.active_projection {
            return serde_json::to_value(state).map_err(|e| Error::Composition(e.to_string()));
        }
        // Active v2 is a model-visible, index-preserving policy view, not a
        // serialized copy of the entire authoritative checkpoint.
        Ok(json!({
            "messages": projection_policy_messages(state)?,
            "steps": state.steps,
            "pending_tools": state.pending_tools,
            "pending_model": state.pending_model.is_some(),
            "in_flight": state.in_flight.is_some(),
            "hook_progress": {"input_start_index":state.hook_progress.input_start_index,
                "synthetic_inputs":state.hook_progress.synthetic_inputs},
            "input_progress": {"capture":state.input_progress.capture.iter().map(|(index,message)| (*index, compact_policy_input(message))).collect::<std::collections::BTreeMap<_,_>>()},
            "context_progress": {"active_projections":state.context_progress.active_projections},
        }))
    }
    fn sampling_state(
        &self,
        state: &RunState,
        phase: &str,
        plan: &Value,
        epoch: Option<&PreparedNativeEpoch>,
    ) -> Result<Value, Error> {
        let Some(epoch) = epoch else {
            return self.state_input(state, phase, Some(plan));
        };
        if !self.config.native_epoch_selection
            || plan.get("native_epoch").and_then(Value::as_str) != Some(epoch.operation_id.as_str())
            || plan.get("start").and_then(Value::as_u64) != Some(epoch.start as u64)
            || plan.get("keep").and_then(Value::as_u64) != Some(epoch.end as u64)
            || plan.get("length").and_then(Value::as_u64) != Some(state.messages.len() as u64)
            || plan.get("turn").and_then(Value::as_u64)
                != state.hook_progress.input_start_index.map(|v| v as u64)
        {
            return Err(Error::Composition(
                "native epoch plan does not identify certified source".into(),
            ));
        }
        if phase != "prepare" {
            return Ok(json!({"tool_identity":null}));
        }
        let (source, anchor, goal) = epoch.visible_source(state)?;
        let text = |message: Message| match message {
            Message::UserParts { content } => Message::UserParts {
                content: content
                    .into_iter()
                    .filter(|part| matches!(part, InputPart::Text { .. }))
                    .collect(),
            },
            _ => message,
        };
        Ok(json!({"source":source,"source_goal":text(anchor),"current_goal":text(goal)}))
    }
    fn resolve_update(&self, state: &RunState, update: ScriptUpdate) -> Result<Update, Error> {
        match update {
            ScriptUpdate::Projection(projection) if self.config.active_projection => {
                if projection.start >= projection.end || projection.end > state.messages.len() {
                    return Err(Error::Composition("invalid projection delta".into()));
                }
                let mut messages = state
                    .messages
                    .get(..projection.start)
                    .ok_or_else(|| Error::Composition("invalid projection prefix".into()))?
                    .to_vec();
                messages.push(projection.summary);
                messages.extend_from_slice(
                    state
                        .messages
                        .get(projection.end..)
                        .ok_or_else(|| Error::Composition("invalid projection suffix".into()))?,
                );
                Ok(Update {
                    messages,
                    retained_from: projection.end,
                    retained_at: projection.start + 1,
                    metadata: projection.metadata,
                })
            }
            ScriptUpdate::Retain(retain)
                if self.config.active_projection && retain.retained_original =>
            {
                Ok(Update {
                    messages: state.messages.clone(),
                    retained_from: 0,
                    retained_at: 0,
                    metadata: retain.metadata,
                })
            }
            ScriptUpdate::History(mut update) => {
                if self.config.active_projection {
                    // Versioned history policy works against model-visible
                    // messages. Rehydrate exactly the retained raw suffix
                    // after verifying the script did not modify that view.
                    let view = projection_policy_messages(state)?;
                    let retained = view.get(update.retained_from..).ok_or_else(|| {
                        Error::Composition("invalid retained policy range".into())
                    })?;
                    let end = update
                        .retained_at
                        .checked_add(retained.len())
                        .ok_or_else(|| {
                            Error::Composition("invalid retained policy range".into())
                        })?;
                    if update.messages.get(update.retained_at..end) != Some(retained) {
                        return Err(Error::Composition(
                            "context policy changed retained source view".into(),
                        ));
                    }
                    update.messages.splice(
                        update.retained_at..end,
                        state
                            .messages
                            .get(update.retained_from..)
                            .ok_or_else(|| Error::Composition("invalid retained range".into()))?
                            .iter()
                            .cloned(),
                    );
                }
                Ok(update)
            }
            _ => Err(Error::Composition(
                "active projection update requires explicit opt-in".into(),
            )),
        }
    }
    fn plan_native(
        &self,
        params: &indexed::Parameters,
        state: &RunState,
        context: &RunContext,
        load_native_candidates: Option<
            &(dyn Fn() -> Result<Vec<NativeEpochCandidate>, Error> + Send + Sync),
        >,
    ) -> Result<Option<Value>, Error> {
        if context.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let turn = state.hook_progress.input_start_index.unwrap_or(1);
        let pending = state.pending_model.is_some()
            || !state.pending_tools.is_empty()
            || state.in_flight.is_some();
        if turn >= state.messages.len() || pending {
            // Still validate all committed projection/epoch/scope proofs before exiting.
            ValidatedProjectionView::validate_only(state)?;
            return Ok(None);
        }
        let manual_available = !self.config.historical_scopes
            || state.context_progress.manual_context_input != Some(turn);
        let manual = if manual_available {
            let current = state
                .input_progress
                .capture
                .get(&turn)
                .or_else(|| state.messages.get(turn))
                .map(compact_metadata_message);
            params.matches_manual_message(current.as_ref())
        } else {
            false
        };
        // Validate all committed projection/epoch/scope proofs and measure exact
        // visible text size ONCE before deciding whether to enumerate candidates.
        let view = ValidatedProjectionView::measure(state)?;
        if !manual && view.visible_quarters() <= params.threshold_quarters() {
            return Ok(None);
        }
        if context.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let mut index = view.atomic_source_index(state)?;
        if self.config.native_epoch_selection
            && let Some(start) = unobserved_result_start(state)
        {
            index.spans.retain(|span| span.end <= start);
        }
        let spans: Vec<indexed::Span> = index.spans.iter().map(indexed::Span::from).collect();
        let historical_spans: Vec<indexed::Span> = if self.config.historical_scopes {
            view.historical_scope_spans(state)?
                .iter()
                .filter(|scope| {
                    self.config.media_projection
                        || !historical_scope_contains_media(state, scope.start, scope.end)
                })
                .map(indexed::Span::from)
                .collect()
        } else {
            Vec::new()
        };
        let native_candidates: Vec<indexed::Epoch> = match load_native_candidates {
            Some(load) if self.config.native_epoch_selection => {
                load()?.iter().map(indexed::Epoch::from).collect()
            }
            _ => Vec::new(),
        };
        let rejected_scopes: HashSet<String> = state
            .context_progress
            .rejected_native_epochs
            .values()
            .flatten()
            .filter(|s| s.starts_with("scope:"))
            .cloned()
            .collect();
        let plan = indexed::select_plan(
            &indexed::PlanInput {
                turn: turn as u64,
                message_count: view.message_count(),
                visible_quarters: view.visible_quarters(),
                visible_bytes: view.visible_bytes() as u64,
                manual,
                spans: &spans,
                native_candidates: &native_candidates,
                historical_spans: &historical_spans,
                rejected_scopes: &rejected_scopes,
            },
            params,
            &context.cancel,
        )?;
        Ok((!plan.is_null()).then_some(plan))
    }

    async fn evaluate(&self, mut input: Value, context: &RunContext) -> Result<Value, Error> {
        if self.config.native_policy.is_some() {
            return indexed::evaluate(&input, &self.config.parameters, &context.cancel);
        }
        let Some(obj) = input.as_object_mut() else {
            return Err(Error::Composition(
                "context input must be a JSON object".into(),
            ));
        };
        obj.insert("parameters".into(), self.config.parameters.clone());
        if self.config.active_projection {
            obj.insert("active_projection".into(), Value::Bool(true));
        }
        if self.config.indexed_projection {
            obj.insert("indexed_projection".into(), Value::Bool(true));
        }
        let cancel = context.cancel.child_token();
        let _on_drop = cancel.clone().drop_guard();
        governance::await_resource(context, async {
            self.executor
                .evaluate(self.config.request(input), cancel)
                .await
                .map_err(|error| {
                    if context.cancel.is_cancelled() {
                        Error::Cancelled
                    } else {
                        Error::Composition(format!("context program failed: {error}"))
                    }
                })
        })
        .await
    }
}
#[async_trait::async_trait]
impl ContextPolicy for ProgrammedContext {
    fn allows_active_projection(&self) -> bool {
        self.config.active_projection
    }
    fn allows_historical_scopes(&self) -> bool {
        self.config.historical_scopes
    }
    fn records_native_exchanges(&self) -> bool {
        self.config.native_epoch_recording
    }
    fn selects_native_epochs(&self) -> bool {
        self.config.native_epoch_selection
    }
    fn native_epoch_selection(&self, plan: &Value) -> Result<Option<String>, Error> {
        if let Some(operation) = plan.get("native_epoch").filter(|v| !v.is_null()) {
            if !self.config.native_epoch_selection {
                return Err(Error::Composition(
                    "native epoch selection not enabled".into(),
                ));
            }
            return operation
                .as_str()
                .filter(|s| !s.is_empty())
                .map(|s| Some(s.to_owned()))
                .ok_or_else(|| Error::Composition("invalid native epoch selection".into()));
        }
        Ok(None)
    }
    async fn plan_with_native_candidates(
        &self,
        state: &RunState,
        context: &RunContext,
        candidates: &[NativeEpochCandidate],
    ) -> Result<Option<Value>, Error> {
        if !self.config.native_epoch_selection {
            return self.plan(state, context).await;
        }
        if let Some(params) = &self.native_params {
            return self.plan_native(params, state, context, Some(&|| Ok(candidates.to_vec())));
        }
        let mut input = self.state_input(state, "plan", None)?;
        input
            .as_object_mut()
            .ok_or_else(|| Error::Composition("invalid native planning state".into()))?
            .insert(
                "native_candidates".into(),
                serde_json::to_value(candidates).map_err(|e| Error::Composition(e.to_string()))?,
            );
        let plan = self.evaluate(json!({"phase":"plan","state":input,"retained_turn_start":state.hook_progress.input_start_index.unwrap_or(1)}), context).await?;
        Ok((!plan.is_null()).then_some(plan))
    }
    async fn plan_with_native_candidate_loader(
        &self,
        state: &RunState,
        context: &RunContext,
        load_candidates: &(dyn Fn() -> Result<Vec<NativeEpochCandidate>, Error> + Send + Sync),
    ) -> Result<Option<Value>, Error> {
        if !self.config.native_epoch_selection {
            return self.plan(state, context).await;
        }
        if let Some(params) = &self.native_params {
            return self.plan_native(params, state, context, Some(load_candidates));
        }
        let candidates = load_candidates()?;
        self.plan_with_native_candidates(state, context, &candidates)
            .await
    }
    async fn apply_certified_native_epoch(
        &self,
        state: &RunState,
        plan: &Value,
        epoch: &PreparedNativeEpoch,
        context: &RunContext,
    ) -> Result<(ContextUpdate, Option<Value>, ContextUpdateKind), Error> {
        self.apply_internal(state, plan, context, Some(epoch)).await
    }
    fn validate_prepared_request(&self, request: &ModelRequest) -> Result<(), Error> {
        if !self.config.active_projection
            || matches!(
                self.config.native_policy,
                Some(NativePolicy::IndexedCompactionV2)
            )
        {
            // V2 retains the configured estimate as a compaction planning
            // target. It is not an attested provider limit, so do not pause
            // an otherwise admissible exact request based on text heuristics.
            // The model and its actual gateway still validate real capacity.
            return Ok(());
        }
        let Some(window) = self
            .config
            .parameters
            .get("context_window")
            .and_then(Value::as_u64)
        else {
            return Ok(());
        };
        let input = estimate_model_request_text(request)?;
        let reserve = request
            .settings
            .get("max_output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| (window / 8).min(4096));
        if input.saturating_add(reserve) > window {
            // This is an opt-in local context-sizing estimate, not a provider
            // rejection, physical token accounting, or paid retry.
            return Err(Error::GovernancePaused(json!({
                "kind":"context_estimate_exceeded",
                "estimated_input_tokens":input,
                "output_reserve":reserve,
                "configured_context_window":window,
                "estimated":true,
                "message":"The prepared model request exceeds the configured context estimate; no model request was admitted."
            })));
        }
        Ok(())
    }
    async fn plan(&self, state: &RunState, context: &RunContext) -> Result<Option<Value>, Error> {
        if !self.config.active_projection && legacy_has_media(state) {
            return Ok(None);
        }
        if let Some(params) = &self.native_params {
            return self.plan_native(params, state, context, None);
        }
        let plan = self.evaluate(json!({"phase":"plan","state":self.state_input(state, "plan", None)?,"retained_turn_start":state.hook_progress.input_start_index.unwrap_or(1)}), context).await?;
        Ok((!plan.is_null()).then_some(plan))
    }
    async fn apply(
        &self,
        state: &RunState,
        plan: &Value,
        context: &RunContext,
    ) -> Result<ContextUpdate, Error> {
        Ok(self.apply_with_usage(state, plan, context).await?.0)
    }

    async fn apply_with_usage(
        &self,
        state: &RunState,
        plan: &Value,
        context: &RunContext,
    ) -> Result<(ContextUpdate, Option<Value>), Error> {
        let (update, governance, _) = self.apply_context_with_usage(state, plan, context).await?;
        Ok((update, governance))
    }

    async fn apply_context_with_usage(
        &self,
        state: &RunState,
        plan: &Value,
        context: &RunContext,
    ) -> Result<(ContextUpdate, Option<Value>, ContextUpdateKind), Error> {
        self.apply_internal(state, plan, context, None).await
    }
}
impl ProgrammedContext {
    async fn apply_internal(
        &self,
        state: &RunState,
        plan: &Value,
        context: &RunContext,
        epoch: Option<&PreparedNativeEpoch>,
    ) -> Result<(ContextUpdate, Option<Value>, ContextUpdateKind), Error> {
        if !self.config.active_projection && legacy_has_media(state) {
            return Err(Error::Composition(
                "legacy destructive compaction has no retained-media contract".into(),
            ));
        }
        let prepared = self.evaluate(json!({"phase":"prepare","state":self.sampling_state(state, "prepare", plan, epoch)?,"plan":plan,"retained_turn_start":state.hook_progress.input_start_index.unwrap_or(1)}), context).await?;
        let prepared: Preparation = serde_json::from_value(prepared)
            .map_err(|e| Error::Composition(format!("invalid context preparation: {e}")))?;
        let deterministic = matches!(&prepared, Preparation::Update { .. });
        let (update, input_tokens, output_tokens, governance) = match prepared {
            Preparation::Update { update } => (update, 0, 0, None),
            Preparation::Sample { mut request, data } => {
                for message in &mut request.messages {
                    if message_has_media(message) {
                        *message = compact_metadata_message(message);
                    }
                }
                let model = self.model.as_ref().ok_or_else(|| {
                    Error::Composition("context program has no declared sampling model".into())
                })?;
                let scope = governance::operation_scope(context).ok_or_else(|| {
                    Error::Checkpoint("context sampling requires its prepared operation".into())
                })?;
                if !governance::is_governed(context) && !model_journal::enabled(context) {
                    return Err(Error::Checkpoint(
                        "context sampling requires persistent model receipts".into(),
                    ));
                }
                if !request.tools.is_empty() {
                    return Err(Error::Composition(
                        "context sampling cannot advertise tool calls".into(),
                    ));
                }
                model.validate_settings(&request.settings)?;
                self.validate_prepared_request(&request)?;
                // An unsolicited local call from an otherwise completed
                // summary cannot execute here. Only the official native
                // policy may retain the original on that semantic defect,
                // and never when the request allowed provider-hosted effects.
                let retain_unexpected_calls = self.config.native_policy.is_some()
                    && request.settings.get("hosted_tools").is_none_or(|value| {
                        value.is_null()
                            || value == false
                            || value.as_array().is_some_and(|tools| tools.is_empty())
                    })
                    && request
                        .settings
                        .get("store")
                        .is_none_or(|value| value.is_null() || value == false);
                let operation = format!(
                    "context-model:{}",
                    system::content_digest(&(&self.identity, scope))?
                );
                let response = match governance::sample_context_model(
                    model.as_ref(),
                    request,
                    context,
                    &operation,
                    |_| async { Ok(()) },
                )
                .await?
                {
                    governance::ContextSampleOutcome::Completed(response) => response,
                    governance::ContextSampleOutcome::RetainOriginal => {
                        // Native Runtime owns the discard proof and usage. No
                        // summary is generated from the incomplete response.
                        return Ok((
                            ContextUpdate {
                                messages: state.messages.clone(),
                                retained_from: state.messages.len(),
                                retained_at: state.messages.len(),
                                input_tokens: 0,
                                output_tokens: 0,
                                metadata: json!({"retained_original":true,"reason":"confirmed_context_length_discard"}),
                            },
                            None,
                            ContextUpdateKind::History,
                        ));
                    }
                };
                if !response.tool_calls.is_empty() && !retain_unexpected_calls {
                    return Err(Error::Composition(
                        "context sampling returned tool calls".into(),
                    ));
                }
                // An indexed summary needs only the model-visible output and
                // termination classification, not signed/native reasoning data.
                let response_view = if self.config.indexed_projection {
                    json!({"output":response.output,"tool_calls":response.tool_calls,
                        "info":{"refusal":response.info.refusal,"stop_reason":response.info.stop_reason}})
                } else {
                    serde_json::to_value(&response)
                        .map_err(|e| Error::Composition(e.to_string()))?
                };
                let output = self.evaluate(json!({"phase":"finish","state":self.sampling_state(state, "finish", plan, epoch)?,"plan":plan,"data":data,"response":response_view,"retained_turn_start":state.hook_progress.input_start_index.unwrap_or(1)}), context).await?;
                let update = serde_json::from_value(output)
                    .map_err(|e| Error::Composition(format!("invalid context update: {e}")))?;
                (
                    update,
                    response.input_tokens,
                    response.output_tokens,
                    response.info.provider.get("governance").cloned(),
                )
            }
        };
        let kind = if self.config.historical_scopes
            && epoch.is_none()
            && plan.get("historical_scope").and_then(Value::as_bool) == Some(true)
        {
            ContextUpdateKind::HistoricalScope
        } else if matches!(&update, ScriptUpdate::Projection(_)) {
            ContextUpdateKind::Projection
        } else {
            ContextUpdateKind::History
        };
        let mut update = self.resolve_update(state, update)?;
        if deterministic
            && self.config.historical_scopes
            && let Some(metadata) = update.metadata.as_object_mut()
        {
            metadata.insert("deterministic_projection".into(), json!(true));
        }
        if !self.config.active_projection
            && update.retained_from > state.hook_progress.input_start_index.unwrap_or(1)
        {
            return Err(Error::Composition(
                "context update discards the retained current turn".into(),
            ));
        }
        Ok((
            ContextUpdate {
                messages: update.messages,
                retained_from: update.retained_from,
                retained_at: update.retained_at,
                input_tokens,
                output_tokens,
                metadata: update.metadata,
            },
            governance,
            kind,
        ))
    }
}
