//! Composable LLM supply primitives: multi-target failover (`model.fallback`)
//! and deterministic predicate/purpose routing (`model.router`).
//!
//! Both factories are vendor-neutral mechanisms: they never embed endpoints,
//! model names, or credentials, and preserve hard-budget upper-bound admission
//! and fail-closed opaque history invariants.
use super::{MediaReadiness, ModelRequestBound, has_hosted_tools, is_substantive_chunk};
use crate::{
    Error, InputPart, Message, Model, ModelCapabilities, ModelChunk, ModelDelta, ModelRequest,
    ModelResponse, ModelStream, RunContext, registry::*,
};
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub struct FallbackModelFactory;
pub struct RouterModelFactory;

fn default_failover_statuses() -> Vec<u16> {
    vec![429, 500, 502, 503, 504]
}

fn default_failover_codes() -> Vec<String> {
    vec![
        "rate_limit_exceeded".into(),
        "overloaded".into(),
        "server_error".into(),
        "timeout".into(),
        "transport".into(),
        "provider_unavailable".into(),
    ]
}

fn default_failover_categories() -> Vec<String> {
    vec![
        "transport".into(),
        "rate_limit".into(),
        "timeout".into(),
        "overloaded".into(),
    ]
}

fn yes() -> bool {
    true
}

fn valid_slot_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct FallbackConfig {
    backups: Vec<String>,
    #[serde(default = "default_failover_statuses")]
    statuses: Vec<u16>,
    #[serde(default = "default_failover_codes")]
    codes: Vec<String>,
    #[serde(default = "default_failover_categories")]
    categories: Vec<String>,
    #[serde(default = "yes")]
    failover_on_retryable: bool,
    #[serde(default)]
    allow_with_hosted_tools: bool,
}

impl FallbackModelFactory {
    fn parse_config(value: &Value) -> Result<FallbackConfig, Error> {
        crate::settings::validate_json_value(&Self.descriptor().config_schema, value)?;
        let config: FallbackConfig =
            serde_json::from_value(value.clone()).map_err(|e| Error::Composition(e.to_string()))?;
        let mut seen = BTreeSet::new();
        for slot in &config.backups {
            if slot == "primary" || !valid_slot_name(slot) || !seen.insert(slot.as_str()) {
                return Err(Error::Composition(format!(
                    "invalid or duplicate fallback backup slot: {slot}"
                )));
            }
        }
        Ok(config)
    }
}

impl ModuleFactory for FallbackModelFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            factory: "model.fallback".into(),
            revision: "1".into(),
            kind: ModuleKind::Model,
            config_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["backups"],
                "properties": {
                    "backups": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 8,
                        "uniqueItems": true,
                        "items": {
                            "type": "string",
                            "minLength": 1,
                            "maxLength": 64,
                            "pattern": "^[A-Za-z0-9_-]{1,64}$"
                        }
                    },
                    "statuses": {
                        "type": "array",
                        "maxItems": 32,
                        "items": {"type": "integer", "minimum": 400, "maximum": 599}
                    },
                    "codes": {
                        "type": "array",
                        "maxItems": 32,
                        "items": {"type": "string", "minLength": 1, "maxLength": 128}
                    },
                    "categories": {
                        "type": "array",
                        "maxItems": 16,
                        "items": {"type": "string", "minLength": 1, "maxLength": 128}
                    },
                    "failover_on_retryable": {"type": "boolean"},
                    "allow_with_hosted_tools": {"type": "boolean"}
                }
            }),
            input_schema: None,
            output_schema: None,
            required_capabilities: Default::default(),
            dependencies: BTreeMap::from([("primary".into(), ModuleKind::Model)]),
        }
    }

    fn config_dependencies(&self, config: &Value) -> Result<BTreeMap<String, ModuleKind>, Error> {
        let parsed = Self::parse_config(config)?;
        Ok(parsed
            .backups
            .into_iter()
            .map(|slot| (slot, ModuleKind::Model))
            .collect())
    }

    fn build(
        &self,
        value: &Value,
        deps: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, Error> {
        let config = Self::parse_config(value)?;
        let Some(ModuleInstance::Model(primary)) = deps.get("primary") else {
            return Err(Error::Composition(
                "model.fallback requires primary model dependency".into(),
            ));
        };
        let mut targets = Vec::with_capacity(1 + config.backups.len());
        targets.push(("primary".to_owned(), primary.clone()));
        for slot in &config.backups {
            let Some(ModuleInstance::Model(backup)) = deps.get(slot) else {
                return Err(Error::Composition(format!(
                    "model.fallback missing backup model dependency `{slot}`"
                )));
            };
            targets.push((slot.clone(), backup.clone()));
        }
        Ok(ModuleInstance::Model(Arc::new(FallbackModel {
            targets,
            config,
        })))
    }
}

type ModelTargets = Vec<(String, Arc<dyn Model>)>;

#[derive(Clone)]
struct FallbackModel {
    targets: ModelTargets,
    config: FallbackConfig,
}

impl FallbackModel {
    fn can_failover(&self, request: &ModelRequest) -> bool {
        self.config.allow_with_hosted_tools || !has_hosted_tools(request)
    }

    /// Reorder only when an opted-in primary explicitly cannot present the
    /// complete media. The primary has already authenticated all references.
    /// A backup's unknown/invalid validation error is never itself a reason
    /// to retry or to weaken source admission.
    async fn media_order(
        &self,
        request: &ModelRequest,
        context: &RunContext,
    ) -> Result<Option<(ModelTargets, MediaReadiness)>, Error> {
        if !crate::media::has_media_references(request) {
            return Ok(None);
        }
        let Some((_, primary)) = self.targets.first() else {
            return Err(Error::Composition("model.fallback has no targets".into()));
        };
        let readiness = primary.media_dispatch_readiness(request, context).await?;
        let mut full = Vec::new();
        let mut navigable = Vec::new();
        for (index, (slot, target)) in self.targets.iter().enumerate() {
            if index != 0 && !self.can_failover(request) {
                break;
            }
            let r = if index == 0 {
                readiness
            } else {
                match target.media_dispatch_readiness(request, context).await {
                    Ok(r) => r,
                    Err(Error::Cancelled) => return Err(Error::Cancelled),
                    Err(_) => continue,
                }
            };
            if r == MediaReadiness::Unavailable {
                continue;
            }
            if let Err(error) = target.validate_settings(&request.settings) {
                if index == 0 {
                    return Err(error);
                }
                continue;
            }
            if let Err(error) = target.validate_live_history(&request.messages).await {
                if index == 0 || matches!(error, Error::Cancelled) {
                    return Err(error);
                }
                continue;
            }
            match r {
                MediaReadiness::Full => full.push((slot.clone(), target.clone())),
                MediaReadiness::Navigable => navigable.push((slot.clone(), target.clone())),
                MediaReadiness::Unavailable => continue,
            }
        }
        let selected_readiness = if !full.is_empty() {
            MediaReadiness::Full
        } else if !navigable.is_empty() {
            MediaReadiness::Navigable
        } else {
            MediaReadiness::Unavailable
        };
        full.extend(navigable);
        Ok(Some((full, selected_readiness)))
    }

    fn accepts(&self, error: &Error) -> bool {
        match error {
            Error::ModelFailure(failure) => {
                (self.config.failover_on_retryable && failure.retryable)
                    || failure
                        .status
                        .is_some_and(|status| self.config.statuses.contains(&status))
                    || failure
                        .code
                        .as_ref()
                        .is_some_and(|code| self.config.codes.contains(code))
                    || self.config.categories.contains(&failure.category)
            }
            _ => false,
        }
    }
}

fn describe_failure(target: &str, error: &Error) -> Value {
    match error {
        Error::ModelFailure(f) => json!({
            "target": target,
            "status": f.status,
            "code": f.code,
            "category": f.category,
            "retryable": f.retryable,
        }),
        other => json!({
            "target": target,
            "error": other.to_string(),
        }),
    }
}

struct FallbackStreamState {
    wrapper: FallbackModel,
    context: RunContext,
    request: ModelRequest,
    bounds: Vec<ModelRequestBound>,
    failover_allowed: bool,
    index: usize,
    active: Option<ModelStream>,
    observed: bool,
    failed_calls: u64,
    failed_input_tokens: u64,
    failed_output_tokens: u64,
    failures: Vec<Value>,
    done: bool,
}

#[async_trait::async_trait]
impl Model for FallbackModel {
    fn supports_deferred_accounting(&self) -> bool {
        self.targets
            .iter()
            .all(|(_, target)| target.supports_deferred_accounting())
    }
    fn supports_confirmed_length_discard(&self) -> bool {
        self.targets
            .iter()
            .all(|(_, target)| target.supports_confirmed_length_discard())
    }
    fn tracks_dispatch(&self) -> bool {
        self.targets
            .iter()
            .all(|(_, target)| target.tracks_dispatch())
    }
    fn capabilities(&self) -> ModelCapabilities {
        let primary_caps = self
            .targets
            .first()
            .map(|(_, model)| model.capabilities())
            .unwrap_or_default();
        ModelCapabilities {
            streaming: self
                .targets
                .iter()
                .all(|(_, model)| model.capabilities().streaming),
            image_input: primary_caps.image_input,
            structured_output: primary_caps.structured_output,
            settings_schema: None,
        }
    }

    fn supports_media_navigation(&self) -> bool {
        self.targets
            .iter()
            .any(|(_, model)| model.supports_media_navigation())
    }
    fn validate_media_input(
        &self,
        request: &ModelRequest,
        context: &RunContext,
    ) -> Result<(), Error> {
        match self.media_readiness(request, context)? {
            MediaReadiness::Full | MediaReadiness::Navigable => Ok(()),
            MediaReadiness::Unavailable => Err(Error::Composition(
                "no configured model route can present retained media".into(),
            )),
        }
    }

    fn media_readiness(
        &self,
        request: &ModelRequest,
        context: &RunContext,
    ) -> Result<MediaReadiness, Error> {
        let Some((_, primary)) = self.targets.first() else {
            return Err(Error::Composition("model.fallback has no targets".into()));
        };
        let mut readiness = primary.media_readiness(request, context)?;
        if readiness == MediaReadiness::Full || !self.can_failover(request) {
            return Ok(readiness);
        }
        // Readiness here is conservative for a composed fallback. Actual
        // history compatibility is checked in media_order before dispatch.
        for (_, candidate) in self.targets.iter().skip(1) {
            if candidate.validate_settings(&request.settings).is_err() {
                continue;
            }
            match candidate.media_readiness(request, context) {
                Ok(MediaReadiness::Full | MediaReadiness::Navigable) => {
                    readiness = MediaReadiness::Navigable;
                    break;
                }
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                _ => {}
            }
        }
        Ok(readiness)
    }

    async fn media_dispatch_readiness(
        &self,
        request: &ModelRequest,
        context: &RunContext,
    ) -> Result<MediaReadiness, Error> {
        if let Some((_, readiness)) = self.media_order(request, context).await? {
            Ok(readiness)
        } else {
            self.media_readiness(request, context)
        }
    }

    fn validate_settings(&self, settings: &Value) -> Result<(), Error> {
        if let Some((_, primary)) = self.targets.first() {
            primary.validate_settings(settings)?;
        }
        Ok(())
    }

    fn bind_scope(&self, context: &mut RunContext) -> Result<(), Error> {
        for (_, model) in &self.targets {
            model.bind_scope(context)?;
        }
        Ok(())
    }

    async fn validate_live_history(&self, messages: &[Message]) -> Result<(), Error> {
        if let Some((_, primary)) = self.targets.first() {
            primary.validate_live_history(messages).await?;
        }
        Ok(())
    }

    fn calls_used(&self, response: &ModelResponse) -> Option<u64> {
        response
            .info
            .provider
            .get("_model_fallback")
            .and_then(|v| v.get("calls"))
            .and_then(Value::as_u64)
    }

    async fn request_bound(
        &self,
        request: &ModelRequest,
        context: &RunContext,
    ) -> Result<ModelRequestBound, Error> {
        self.validate_media_input(request, context)?;
        let planned = self.media_order(request, context).await?;
        let targets = planned
            .as_ref()
            .map(|(targets, _)| targets)
            .unwrap_or(&self.targets);
        let Some((_, primary)) = targets.first() else {
            return Err(Error::Composition("model.fallback has no targets".into()));
        };
        let primary_bound = primary.request_bound(request, context).await?;
        if !self.can_failover(request) {
            return Ok(primary_bound);
        }
        let mut total_calls = primary_bound.max_calls;
        let mut total_input = primary_bound.max_input_tokens;
        let mut total_output = primary_bound.max_output_tokens;
        for (_, backup) in targets.iter().skip(1) {
            if planned.is_none()
                && crate::media::has_media_references(request)
                && backup.validate_media_input(request, context).is_err()
            {
                continue;
            }
            let bound = backup.request_bound(request, context).await?;
            total_calls = total_calls.checked_add(bound.max_calls).ok_or_else(|| {
                Error::Composition("model.fallback request bound overflow".into())
            })?;
            total_input = match (total_input, bound.max_input_tokens) {
                (Some(a), Some(b)) => Some(a.checked_add(b).ok_or_else(|| {
                    Error::Composition("model.fallback input token bound overflow".into())
                })?),
                _ => None,
            };
            total_output = match (total_output, bound.max_output_tokens) {
                (Some(a), Some(b)) => Some(a.checked_add(b).ok_or_else(|| {
                    Error::Composition("model.fallback output token bound overflow".into())
                })?),
                _ => None,
            };
        }
        Ok(ModelRequestBound {
            max_calls: total_calls,
            max_input_tokens: total_input,
            max_output_tokens: total_output,
        })
    }

    async fn complete(
        &self,
        request: ModelRequest,
        context: &RunContext,
    ) -> Result<ModelResponse, Error> {
        let mut stream = self.stream(request, context).await?;
        while let Some(item) = stream.next().await {
            if let ModelChunk::Completed(response) = item? {
                return Ok(response);
            }
        }
        Err(Error::Model(
            "model.fallback stream ended without completion".into(),
        ))
    }

    async fn stream(
        &self,
        request: ModelRequest,
        context: &RunContext,
    ) -> Result<ModelStream, Error> {
        self.validate_media_input(&request, context)?;
        let planned = self.media_order(&request, context).await?;
        let mut wrapper = self.clone();
        if let Some((targets, _)) = planned.as_ref() {
            if targets.is_empty() {
                return Err(Error::Composition(
                    "no eligible model route can present retained media".into(),
                ));
            }
            wrapper.targets = targets.clone();
        }
        let failover_allowed = wrapper.can_failover(&request);
        let mut bounds = Vec::with_capacity(wrapper.targets.len());
        for (idx, (_, model)) in wrapper.targets.iter().enumerate() {
            if idx == 0 || failover_allowed {
                if planned.is_none()
                    && idx != 0
                    && crate::media::has_media_references(&request)
                    && model.validate_media_input(&request, context).is_err()
                {
                    // Keep index alignment for unselected incompatible backups.
                    bounds.push(ModelRequestBound {
                        max_calls: 0,
                        max_input_tokens: Some(0),
                        max_output_tokens: Some(0),
                    });
                } else {
                    bounds.push(model.request_bound(&request, context).await?);
                }
            }
        }
        let state = FallbackStreamState {
            wrapper,
            context: context.clone(),
            request,
            bounds,
            failover_allowed,
            index: 0,
            active: None,
            observed: false,
            failed_calls: 0,
            failed_input_tokens: 0,
            failed_output_tokens: 0,
            failures: Vec::new(),
            done: false,
        };
        Ok(Box::pin(futures::stream::unfold(
            state,
            |mut state| async move {
                if state.done {
                    return None;
                }
                let next = if let Some(stream) = state.active.as_mut() {
                    stream.next().await
                } else if let Some((_, model)) = state.wrapper.targets.get(state.index) {
                    match model.stream(state.request.clone(), &state.context).await {
                        Ok(mut stream) => {
                            let first = stream.next().await;
                            state.active = Some(stream);
                            first
                        }
                        Err(error) => Some(Err(error)),
                    }
                } else {
                    return None;
                };

                match next {
                    Some(Err(error))
                        if !state.observed
                            && state.failover_allowed
                            && state.wrapper.accepts(&error) =>
                    {
                        if let Some(dispatch) = state
                            .context
                            .capabilities
                            .get::<crate::model::ModelDispatch>()
                        {
                            match dispatch.complete_physical_snapshot().await {
                                Ok(Some((_, physical))) if physical.ambiguous_transport => {
                                    // Preserve the original transport failure.
                                    // A backup cannot repeat an ambiguously accepted
                                    // request simply because no model delta arrived.
                                    state.done = true;
                                    return Some((Err(error), state));
                                }
                                Err(error) => {
                                    state.done = true;
                                    return Some((Err(error), state));
                                }
                                _ => {}
                            }
                        }
                        let from_slot = state
                            .wrapper
                            .targets
                            .get(state.index)
                            .map_or("unknown", |(name, _)| name.as_str())
                            .to_owned();
                        if let Some(bound) = state.bounds.get(state.index) {
                            state.failed_calls = state.failed_calls.saturating_add(bound.max_calls);
                            state.failed_input_tokens = state
                                .failed_input_tokens
                                .saturating_add(bound.max_input_tokens.unwrap_or(0));
                            state.failed_output_tokens = state
                                .failed_output_tokens
                                .saturating_add(bound.max_output_tokens.unwrap_or(0));
                        }
                        let failure = describe_failure(&from_slot, &error);
                        state.failures.push(failure.clone());
                        state.active = None;

                        // Find the next backup compatible with request settings and live/opaque history.
                        let mut next_target = None;
                        for candidate_idx in (state.index + 1)..state.wrapper.targets.len() {
                            if let Some((slot_name, candidate)) =
                                state.wrapper.targets.get(candidate_idx)
                            {
                                if crate::media::has_media_references(&state.request)
                                    && candidate
                                        .validate_media_input(&state.request, &state.context)
                                        .is_err()
                                {
                                    state.failures.push(json!({
                                        "target": slot_name, "skipped": "incompatible_original_media"
                                    }));
                                    continue;
                                }
                                if candidate
                                    .validate_settings(&state.request.settings)
                                    .is_err()
                                {
                                    state.failures.push(json!({
                                        "target": slot_name,
                                        "skipped": "incompatible_settings"
                                    }));
                                    continue;
                                }
                                if candidate
                                    .validate_live_history(&state.request.messages)
                                    .await
                                    .is_ok()
                                {
                                    next_target = Some((candidate_idx, slot_name.clone()));
                                    break;
                                }
                                state.failures.push(json!({
                                    "target": slot_name,
                                    "skipped": "incompatible_opaque_history"
                                }));
                            }
                        }

                        if let Some((next_idx, to_slot)) = next_target {
                            state.index = next_idx;
                            let attempt = next_idx + 1;
                            Some((
                                Ok(ModelChunk::Delta(ModelDelta::Status {
                                    name: "model_fallback".into(),
                                    data: json!({
                                        "from": from_slot,
                                        "to": to_slot,
                                        "attempt": attempt,
                                        "failure": failure,
                                    }),
                                })),
                                state,
                            ))
                        } else {
                            state.done = true;
                            Some((Err(error), state))
                        }
                    }
                    Some(Ok(ModelChunk::Completed(mut response))) => {
                        let (selected_slot, selected_calls) =
                            if let Some((slot, model)) = state.wrapper.targets.get(state.index) {
                                let fallback_calls =
                                    state.bounds.get(state.index).map_or(1, |b| b.max_calls);
                                (
                                    slot.as_str(),
                                    model.calls_used(&response).unwrap_or(fallback_calls),
                                )
                            } else {
                                ("unknown", 1)
                            };
                        let mut total_calls = state.failed_calls.saturating_add(selected_calls);
                        let mut exact_physical_accounting = false;
                        if let Some(dispatch) = state
                            .context
                            .capabilities
                            .get::<crate::model::ModelDispatch>()
                        {
                            match dispatch.complete_physical_snapshot().await {
                                Ok(Some((receipts, physical))) => {
                                    // Provider usage and conservative budget
                                    // exposure must remain distinct.
                                    total_calls = receipts.len() as u64 - physical.unsent;
                                    response.input_tokens = physical.known_input;
                                    response.output_tokens = physical.known_output;
                                    exact_physical_accounting = true;
                                }
                                Err(error) => {
                                    state.done = true;
                                    return Some((Err(error), state));
                                }
                                _ => {}
                            }
                        }
                        if state.failed_calls > 0 && !exact_physical_accounting {
                            response.input_tokens = response
                                .input_tokens
                                .saturating_add(state.failed_input_tokens);
                            response.output_tokens = response
                                .output_tokens
                                .saturating_add(state.failed_output_tokens);
                        }
                        if !response.info.provider.is_object() {
                            response.info.provider = json!({"underlying": response.info.provider});
                        }
                        if let Some(provider) = response.info.provider.as_object_mut() {
                            provider.insert(
                                "_model_fallback".into(),
                                json!({
                                    "selected": selected_slot,
                                    "attempts": state.failures.iter().filter(|f| f.get("skipped").is_none()).count() + 1,
                                    "calls": total_calls,
                                    "failures": state.failures,
                                    "failed_attempt_accounting": if exact_physical_accounting { "physical_receipts" } else { "reserved_upper_bound" },
                                }),
                            );
                        }
                        state.done = true;
                        Some((Ok(ModelChunk::Completed(response)), state))
                    }
                    Some(Ok(chunk)) => {
                        if is_substantive_chunk(&chunk) {
                            state.observed = true;
                        }
                        Some((Ok(chunk), state))
                    }
                    Some(Err(error)) => {
                        state.done = true;
                        Some((Err(error), state))
                    }
                    None => None,
                }
            },
        )))
    }
}

#[derive(Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteCondition {
    route: Option<String>,
    has_images: Option<bool>,
    has_json_schema: Option<bool>,
    has_tools: Option<bool>,
    min_messages: Option<usize>,
    min_chars: Option<usize>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteRule {
    name: String,
    target: String,
    when: RouteCondition,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RouterConfig {
    #[serde(default)]
    routes: Vec<RouteRule>,
    #[serde(default = "yes")]
    strip_route_setting: bool,
}

impl RouterModelFactory {
    fn parse_config(value: &Value) -> Result<RouterConfig, Error> {
        crate::settings::validate_json_value(&Self.descriptor().config_schema, value)?;
        let config: RouterConfig =
            serde_json::from_value(value.clone()).map_err(|e| Error::Composition(e.to_string()))?;
        let mut names = BTreeSet::new();
        let mut distinct_targets = BTreeSet::new();
        for rule in &config.routes {
            if !valid_slot_name(&rule.name) || !names.insert(rule.name.as_str()) {
                return Err(Error::Composition(format!(
                    "invalid or duplicate route name: {}",
                    rule.name
                )));
            }
            if !valid_slot_name(&rule.target) {
                return Err(Error::Composition(format!(
                    "invalid route target slot: {}",
                    rule.target
                )));
            }
            if rule.target != "default" {
                distinct_targets.insert(rule.target.as_str());
            }
        }
        if distinct_targets.len() > 16 {
            return Err(Error::Composition(
                "model.router supports at most 16 distinct non-default target slots".into(),
            ));
        }
        Ok(config)
    }
}

impl ModuleFactory for RouterModelFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            factory: "model.router".into(),
            revision: "1".into(),
            kind: ModuleKind::Model,
            config_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "routes": {
                        "type": "array",
                        "maxItems": 32,
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["name", "target", "when"],
                            "properties": {
                                "name": {
                                    "type": "string",
                                    "minLength": 1,
                                    "maxLength": 64,
                                    "pattern": "^[A-Za-z0-9_-]{1,64}$"
                                },
                                "target": {
                                    "type": "string",
                                    "minLength": 1,
                                    "maxLength": 64,
                                    "pattern": "^[A-Za-z0-9_-]{1,64}$"
                                },
                                "when": {
                                    "type": "object",
                                    "additionalProperties": false,
                                    "minProperties": 1,
                                    "properties": {
                                        "route": {"type": "string", "minLength": 1, "maxLength": 64},
                                        "has_images": {"type": "boolean"},
                                        "has_json_schema": {"type": "boolean"},
                                        "has_tools": {"type": "boolean"},
                                        "min_messages": {"type": "integer", "minimum": 1, "maximum": 100000},
                                        "min_chars": {"type": "integer", "minimum": 1, "maximum": 100000000}
                                    }
                                }
                            }
                        }
                    },
                    "strip_route_setting": {"type": "boolean"}
                }
            }),
            input_schema: None,
            output_schema: None,
            required_capabilities: Default::default(),
            dependencies: BTreeMap::from([("default".into(), ModuleKind::Model)]),
        }
    }

    fn config_dependencies(&self, config: &Value) -> Result<BTreeMap<String, ModuleKind>, Error> {
        let parsed = Self::parse_config(config)?;
        let mut deps = BTreeMap::new();
        for rule in parsed.routes {
            if rule.target != "default" {
                deps.insert(rule.target, ModuleKind::Model);
            }
        }
        Ok(deps)
    }

    fn build(
        &self,
        value: &Value,
        deps: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, Error> {
        let config = Self::parse_config(value)?;
        let Some(ModuleInstance::Model(default)) = deps.get("default") else {
            return Err(Error::Composition(
                "model.router requires default model dependency".into(),
            ));
        };
        let mut targets = BTreeMap::new();
        targets.insert("default".to_owned(), default.clone());
        for rule in &config.routes {
            if rule.target != "default" && !targets.contains_key(&rule.target) {
                let Some(ModuleInstance::Model(model)) = deps.get(&rule.target) else {
                    return Err(Error::Composition(format!(
                        "model.router missing target model dependency `{}`",
                        rule.target
                    )));
                };
                targets.insert(rule.target.clone(), model.clone());
            }
        }
        Ok(ModuleInstance::Model(Arc::new(RouterModel {
            default: default.clone(),
            targets,
            config,
        })))
    }
}

#[derive(Clone)]
struct RouterModel {
    default: Arc<dyn Model>,
    targets: BTreeMap<String, Arc<dyn Model>>,
    config: RouterConfig,
}

fn request_has_images(request: &ModelRequest) -> bool {
    request.messages.iter().any(|message| match message {
        Message::UserParts { content } => content.iter().any(|part| match part {
            InputPart::Image { .. } => true,
            InputPart::Media { reference } => reference
                .declared_mime()
                .to_ascii_lowercase()
                .starts_with("image/"),
            _ => false,
        }),
        Message::Tool { content, .. } => {
            crate::media::tool_model_blocks(content).is_some_and(|blocks| {
                blocks
                    .iter()
                    .filter(|block| crate::media::is_media_block(block))
                    .any(|block| {
                        crate::media::media_block_reference(block).is_ok_and(|reference| {
                            reference
                                .declared_mime()
                                .to_ascii_lowercase()
                                .starts_with("image/")
                        })
                    })
            })
        }
        _ => false,
    })
}

fn request_has_json_schema(request: &ModelRequest) -> bool {
    request
        .settings
        .get("json_schema")
        .is_some_and(|v| !v.is_null() && *v != Value::Bool(false))
}

fn request_char_len(request: &ModelRequest) -> usize {
    let mut total: usize = 0;
    for message in &request.messages {
        let add = match message {
            Message::System { content } | Message::User { content } => content.len(),
            Message::UserParts { content } => content
                .iter()
                .map(|part| match part {
                    InputPart::Text { text } => text.len(),
                    InputPart::Image { .. } | InputPart::Media { .. } => 0,
                })
                .sum(),
            Message::Assistant {
                content,
                tool_calls,
            } => {
                let calls: usize = tool_calls
                    .iter()
                    .map(|c| c.name.len().saturating_add(c.arguments.to_string().len()))
                    .sum();
                content.len().saturating_add(calls)
            }
            Message::Tool { content, .. } => content.to_string().len(),
            Message::Opaque { value, .. } => value.to_string().len(),
        };
        total = total.saturating_add(add);
    }
    total
}

impl RouteCondition {
    fn matches(&self, request: &ModelRequest) -> bool {
        if let Some(expected_route) = &self.route {
            let actual = request.settings.get("route").and_then(Value::as_str);
            if actual != Some(expected_route.as_str()) {
                return false;
            }
        }
        if let Some(expected) = self.has_images
            && request_has_images(request) != expected
        {
            return false;
        }
        if let Some(expected) = self.has_json_schema
            && request_has_json_schema(request) != expected
        {
            return false;
        }
        if let Some(expected) = self.has_tools
            && request.tools.is_empty() == expected
        {
            return false;
        }
        if let Some(min_messages) = self.min_messages
            && request.messages.len() < min_messages
        {
            return false;
        }
        if let Some(min_chars) = self.min_chars
            && request_char_len(request) < min_chars
        {
            return false;
        }
        true
    }
}

impl RouterModel {
    fn select(&self, request: &ModelRequest) -> (String, String, Arc<dyn Model>) {
        for rule in &self.config.routes {
            if rule.when.matches(request)
                && let Some(model) = self.targets.get(&rule.target)
            {
                return (rule.name.clone(), rule.target.clone(), model.clone());
            }
        }
        (
            "default".to_owned(),
            "default".to_owned(),
            self.default.clone(),
        )
    }

    fn prepare_settings(&self, settings: &Value) -> Result<(Option<String>, Value), Error> {
        let mut requested_route = None;
        let mut forwarded = settings.clone();
        if let Some(obj) = forwarded.as_object_mut()
            && let Some(raw_route) = obj.get("route")
        {
            if !raw_route.is_null() {
                let Some(text) = raw_route.as_str() else {
                    return Err(Error::Composition(
                        "model settings route must be a string".into(),
                    ));
                };
                if text.is_empty() || text.len() > 64 {
                    return Err(Error::Composition(
                        "model settings route must be 1..=64 bytes".into(),
                    ));
                }
                requested_route = Some(text.to_owned());
            }
            if self.config.strip_route_setting {
                obj.remove("route");
            }
        }
        Ok((requested_route, forwarded))
    }

    fn prepare_request(
        &self,
        mut request: ModelRequest,
    ) -> Result<(Option<String>, ModelRequest), Error> {
        let (requested_route, forwarded_settings) = self.prepare_settings(&request.settings)?;
        request.settings = forwarded_settings;
        Ok((requested_route, request))
    }
}

#[async_trait::async_trait]
impl Model for RouterModel {
    fn supports_deferred_accounting(&self) -> bool {
        self.default.supports_deferred_accounting()
            && self
                .targets
                .values()
                .all(|target| target.supports_deferred_accounting())
    }
    fn supports_confirmed_length_discard(&self) -> bool {
        self.default.supports_confirmed_length_discard()
            && self
                .targets
                .values()
                .all(|target| target.supports_confirmed_length_discard())
    }
    fn tracks_dispatch(&self) -> bool {
        self.default.tracks_dispatch()
            && self.targets.values().all(|target| target.tracks_dispatch())
    }
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities {
            streaming: self
                .targets
                .values()
                .all(|model| model.capabilities().streaming),
            image_input: self
                .targets
                .values()
                .any(|model| model.capabilities().image_input),
            structured_output: self
                .targets
                .values()
                .any(|model| model.capabilities().structured_output),
            settings_schema: None,
        }
    }

    fn supports_media_navigation(&self) -> bool {
        self.targets
            .values()
            .any(|model| model.supports_media_navigation())
    }
    fn validate_media_input(
        &self,
        request: &ModelRequest,
        context: &RunContext,
    ) -> Result<(), Error> {
        let (_, _, selected) = self.select(request);
        let (_, forwarded) = self.prepare_request(request.clone())?;
        selected.validate_media_input(&forwarded, context)
    }

    fn media_readiness(
        &self,
        request: &ModelRequest,
        context: &RunContext,
    ) -> Result<MediaReadiness, Error> {
        let (_, _, selected) = self.select(request);
        let (_, forwarded) = self.prepare_request(request.clone())?;
        selected.media_readiness(&forwarded, context)
    }

    async fn media_dispatch_readiness(
        &self,
        request: &ModelRequest,
        context: &RunContext,
    ) -> Result<MediaReadiness, Error> {
        let (_, _, selected) = self.select(request);
        let (_, forwarded) = self.prepare_request(request.clone())?;
        selected.media_dispatch_readiness(&forwarded, context).await
    }

    fn validate_settings(&self, settings: &Value) -> Result<(), Error> {
        let (requested_route, forwarded) = self.prepare_settings(settings)?;
        if let Some(route_name) = requested_route.as_deref()
            && let Some(rule) = self
                .config
                .routes
                .iter()
                .find(|r| r.when.route.as_deref() == Some(route_name))
            && let Some(target) = self.targets.get(&rule.target)
        {
            return target.validate_settings(&forwarded);
        }
        self.default.validate_settings(&forwarded)
    }

    fn bind_scope(&self, context: &mut RunContext) -> Result<(), Error> {
        for model in self.targets.values() {
            model.bind_scope(context)?;
        }
        Ok(())
    }

    async fn validate_live_history(&self, messages: &[Message]) -> Result<(), Error> {
        self.default.validate_live_history(messages).await
    }

    fn calls_used(&self, response: &ModelResponse) -> Option<u64> {
        response
            .info
            .provider
            .get("_model_router")
            .and_then(|v| v.get("calls"))
            .and_then(Value::as_u64)
    }

    async fn request_bound(
        &self,
        request: &ModelRequest,
        context: &RunContext,
    ) -> Result<ModelRequestBound, Error> {
        let (_, _, selected) = self.select(request);
        let (_, forwarded) = self.prepare_request(request.clone())?;
        selected.request_bound(&forwarded, context).await
    }

    async fn complete(
        &self,
        request: ModelRequest,
        context: &RunContext,
    ) -> Result<ModelResponse, Error> {
        let mut stream = self.stream(request, context).await?;
        while let Some(item) = stream.next().await {
            if let ModelChunk::Completed(response) = item? {
                return Ok(response);
            }
        }
        Err(Error::Model(
            "model.router stream ended without completion".into(),
        ))
    }

    async fn stream(
        &self,
        request: ModelRequest,
        context: &RunContext,
    ) -> Result<ModelStream, Error> {
        let (route_name, target_slot, selected) = self.select(&request);
        let (requested_route, forwarded) = self.prepare_request(request)?;
        selected.validate_settings(&forwarded.settings)?;
        selected.validate_live_history(&forwarded.messages).await?;
        let inner = selected.stream(forwarded, context).await?;
        let wrapped = inner.map(move |item| match item {
            Ok(ModelChunk::Completed(mut response)) => {
                let calls = selected.calls_used(&response);
                if !response.info.provider.is_object() {
                    response.info.provider = json!({"underlying": response.info.provider});
                }
                let mut meta = serde_json::Map::from_iter([
                    ("route".into(), json!(route_name)),
                    ("target".into(), json!(target_slot)),
                ]);
                if let Some(req_route) = &requested_route {
                    meta.insert("requested_route".into(), Value::String(req_route.clone()));
                }
                if let Some(used) = calls {
                    meta.insert("calls".into(), json!(used));
                }
                if let Some(provider) = response.info.provider.as_object_mut() {
                    provider.insert("_model_router".into(), Value::Object(meta));
                }
                Ok(ModelChunk::Completed(response))
            }
            other => other,
        });
        Ok(Box::pin(wrapped))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CompletionInfo, model::ModelFailure};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct StubModel {
        name: String,
        behavior: StubBehavior,
        calls: Arc<AtomicUsize>,
        bound: ModelRequestBound,
        reject_opaque: bool,
        caps: ModelCapabilities,
    }

    enum StubBehavior {
        Ok,
        Fail(ModelFailure),
        MidStreamFail(ModelFailure),
    }

    impl StubModel {
        fn ok(name: &str) -> (Arc<Self>, Arc<AtomicUsize>) {
            let calls = Arc::new(AtomicUsize::new(0));
            (
                Arc::new(Self {
                    name: name.into(),
                    behavior: StubBehavior::Ok,
                    calls: calls.clone(),
                    bound: ModelRequestBound {
                        max_calls: 1,
                        max_input_tokens: Some(100),
                        max_output_tokens: Some(50),
                    },
                    reject_opaque: false,
                    caps: ModelCapabilities {
                        streaming: true,
                        image_input: true,
                        structured_output: true,
                        settings_schema: None,
                    },
                }),
                calls,
            )
        }

        fn fail(name: &str, failure: ModelFailure) -> (Arc<Self>, Arc<AtomicUsize>) {
            let calls = Arc::new(AtomicUsize::new(0));
            (
                Arc::new(Self {
                    name: name.into(),
                    behavior: StubBehavior::Fail(failure),
                    calls: calls.clone(),
                    bound: ModelRequestBound {
                        max_calls: 2,
                        max_input_tokens: Some(200),
                        max_output_tokens: Some(80),
                    },
                    reject_opaque: false,
                    caps: ModelCapabilities {
                        streaming: true,
                        image_input: true,
                        structured_output: true,
                        settings_schema: None,
                    },
                }),
                calls,
            )
        }
    }

    #[async_trait::async_trait]
    impl Model for StubModel {
        fn capabilities(&self) -> ModelCapabilities {
            self.caps.clone()
        }

        fn validate_settings(&self, settings: &Value) -> Result<(), Error> {
            if settings.get("route").is_some() {
                return Err(Error::Composition(
                    "downstream model must not see stripped route setting".into(),
                ));
            }
            Ok(())
        }

        async fn validate_live_history(&self, messages: &[Message]) -> Result<(), Error> {
            if self.reject_opaque && messages.iter().any(|m| matches!(m, Message::Opaque { .. })) {
                return Err(Error::Model("foreign opaque history rejected".into()));
            }
            Ok(())
        }

        async fn request_bound(
            &self,
            _request: &ModelRequest,
            _context: &RunContext,
        ) -> Result<ModelRequestBound, Error> {
            Ok(self.bound.clone())
        }

        async fn complete(
            &self,
            request: ModelRequest,
            context: &RunContext,
        ) -> Result<ModelResponse, Error> {
            let mut stream = self.stream(request, context).await?;
            while let Some(item) = stream.next().await {
                if let ModelChunk::Completed(response) = item? {
                    return Ok(response);
                }
            }
            Err(Error::Model("empty stub stream".into()))
        }

        async fn stream(
            &self,
            request: ModelRequest,
            _context: &RunContext,
        ) -> Result<ModelStream, Error> {
            self.validate_settings(&request.settings)?;
            self.calls.fetch_add(1, Ordering::SeqCst);
            match &self.behavior {
                StubBehavior::Ok => {
                    let resp = ModelResponse {
                        output: format!("from:{}", self.name),
                        input_tokens: 10,
                        output_tokens: 5,
                        info: CompletionInfo {
                            provider: json!({"stub": self.name}),
                            ..Default::default()
                        },
                        ..Default::default()
                    };
                    Ok(Box::pin(futures::stream::iter(vec![
                        Ok(ModelChunk::Delta(ModelDelta::Text {
                            text: format!("from:{}", self.name),
                        })),
                        Ok(ModelChunk::Completed(resp)),
                    ])))
                }
                StubBehavior::Fail(failure) => Err(Error::ModelFailure(failure.clone())),
                StubBehavior::MidStreamFail(failure) => Ok(Box::pin(futures::stream::iter(vec![
                    Ok(ModelChunk::Delta(ModelDelta::Text {
                        text: "partial".into(),
                    })),
                    Err(Error::ModelFailure(failure.clone())),
                ]))),
            }
        }
    }

    struct MediaStub {
        name: &'static str,
        readiness: Option<MediaReadiness>,
        calls: Arc<AtomicUsize>,
        reject_opaque: bool,
    }

    #[async_trait::async_trait]
    impl Model for MediaStub {
        fn media_readiness(
            &self,
            _: &ModelRequest,
            _: &RunContext,
        ) -> Result<MediaReadiness, Error> {
            self.readiness
                .ok_or_else(|| Error::Checkpoint("foreign source".into()))
        }
        fn validate_media_input(
            &self,
            request: &ModelRequest,
            ctx: &RunContext,
        ) -> Result<(), Error> {
            match self.media_readiness(request, ctx)? {
                MediaReadiness::Full | MediaReadiness::Navigable => Ok(()),
                MediaReadiness::Unavailable => Err(Error::Composition("unavailable".into())),
            }
        }
        async fn validate_live_history(&self, messages: &[Message]) -> Result<(), Error> {
            if self.reject_opaque && messages.iter().any(|m| matches!(m, Message::Opaque { .. })) {
                return Err(Error::Composition("foreign opaque history".into()));
            }
            Ok(())
        }
        async fn request_bound(
            &self,
            req: &ModelRequest,
            ctx: &RunContext,
        ) -> Result<ModelRequestBound, Error> {
            self.validate_media_input(req, ctx)?;
            Ok(ModelRequestBound {
                max_calls: 1,
                max_input_tokens: Some(10),
                max_output_tokens: Some(10),
            })
        }
        async fn complete(
            &self,
            request: ModelRequest,
            ctx: &RunContext,
        ) -> Result<ModelResponse, Error> {
            self.validate_media_input(&request, ctx)?;
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ModelResponse {
                output: self.name.into(),
                ..Default::default()
            })
        }
        fn calls_used(&self, _: &ModelResponse) -> Option<u64> {
            Some(1)
        }
    }

    fn media_case(
        primary: Option<MediaReadiness>,
        backup: MediaReadiness,
        foreign_history: bool,
    ) -> (
        Arc<dyn Model>,
        ModelRequest,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
    ) {
        let p = Arc::new(AtomicUsize::new(0));
        let b = Arc::new(AtomicUsize::new(0));
        let model = FallbackModel {
            targets: vec![
                (
                    "primary".into(),
                    Arc::new(MediaStub {
                        name: "primary",
                        readiness: primary,
                        calls: p.clone(),
                        reject_opaque: false,
                    }),
                ),
                (
                    "backup".into(),
                    Arc::new(MediaStub {
                        name: "backup",
                        readiness: Some(backup),
                        calls: b.clone(),
                        reject_opaque: foreign_history,
                    }),
                ),
            ],
            config: FallbackConfig {
                backups: vec!["backup".into()],
                statuses: default_failover_statuses(),
                codes: default_failover_codes(),
                categories: default_failover_categories(),
                failover_on_retryable: true,
                allow_with_hosted_tools: false,
            },
        };
        let reference =
            serde_json::from_value(json!({"id":crate::media::MediaIncarnation::new().as_str(),
            "declared_mime":"image/png","byte_len":1,"sha256":"a".repeat(64)}))
            .unwrap();
        let mut messages = vec![Message::UserParts {
            content: vec![InputPart::Media { reference }],
        }];
        if foreign_history {
            messages.push(Message::Opaque {
                provider: "fixture".into(),
                value: json!({}),
            });
        }
        (
            Arc::new(model),
            ModelRequest {
                messages,
                tools: vec![],
                settings: json!({}),
            },
            p,
            b,
        )
    }

    #[tokio::test]
    async fn declared_full_media_route_precedes_navigable_without_primary_dispatch() {
        for readiness in [MediaReadiness::Navigable, MediaReadiness::Unavailable] {
            let (model, req, p, b) = media_case(Some(readiness), MediaReadiness::Full, false);
            let context = RunContext::default();
            model.validate_media_input(&req, &context).unwrap();
            let bound = model.request_bound(&req, &context).await.unwrap();
            assert_eq!(
                bound.max_calls,
                if readiness == MediaReadiness::Unavailable {
                    1
                } else {
                    2
                }
            );
            let result = model.complete(req, &context).await.unwrap();
            assert_eq!(result.output, "backup");
            assert_eq!(
                result.info.provider["_model_fallback"]["selected"],
                "backup"
            );
            assert_eq!(model.calls_used(&result), Some(1));
            assert_eq!((p.load(Ordering::SeqCst), b.load(Ordering::SeqCst)), (0, 1));
        }
    }

    #[tokio::test]
    async fn media_route_order_retains_primary_and_respects_history_and_hosted_effect() {
        for (primary, backup, foreign, hosted) in [
            (MediaReadiness::Full, MediaReadiness::Full, false, false),
            (
                MediaReadiness::Navigable,
                MediaReadiness::Navigable,
                false,
                false,
            ),
            (MediaReadiness::Navigable, MediaReadiness::Full, true, false),
            (MediaReadiness::Navigable, MediaReadiness::Full, false, true),
        ] {
            let (model, mut req, p, b) = media_case(Some(primary), backup, foreign);
            if hosted {
                req.settings = json!({"hosted_tools":[{"type":"fixture"}]});
            }
            let context = RunContext::default();
            let bound = model.request_bound(&req, &context).await.unwrap();
            if foreign || hosted {
                assert_eq!(bound.max_calls, 1);
            }
            assert_eq!(
                model.complete(req, &context).await.unwrap().output,
                "primary"
            );
            assert_eq!((p.load(Ordering::SeqCst), b.load(Ordering::SeqCst)), (1, 0));
        }
    }

    #[tokio::test]
    async fn media_source_admission_failure_never_becomes_route_unavailability() {
        let (model, req, p, b) = media_case(None, MediaReadiness::Full, false);
        let ctx = RunContext::default();
        assert!(matches!(
            model.validate_media_input(&req, &ctx),
            Err(Error::Checkpoint(_))
        ));
        assert!(matches!(
            model.request_bound(&req, &ctx).await,
            Err(Error::Checkpoint(_))
        ));
        assert!(matches!(
            model.complete(req, &ctx).await,
            Err(Error::Checkpoint(_))
        ));
        assert_eq!((p.load(Ordering::SeqCst), b.load(Ordering::SeqCst)), (0, 0));
    }

    #[tokio::test]
    async fn fallback_fails_over_on_429_charges_upper_bound_and_records_audit() {
        let (primary, p_calls) = StubModel::fail(
            "primary",
            ModelFailure {
                category: "rate_limit".into(),
                message: "429".into(),
                status: Some(429),
                retryable: true,
                retry_after_ms: None,
                code: Some("rate_limit_exceeded".into()),
                details: Value::Null,
            },
        );
        let (backup, b_calls) = StubModel::ok("backup");
        let deps = BTreeMap::from([
            ("primary".into(), ModuleInstance::Model(primary)),
            ("backup_1".into(), ModuleInstance::Model(backup)),
        ]);
        let config = json!({"backups": ["backup_1"]});
        let dyn_deps = FallbackModelFactory.config_dependencies(&config).unwrap();
        assert_eq!(dyn_deps.get("backup_1"), Some(&ModuleKind::Model));
        let ModuleInstance::Model(model) = FallbackModelFactory.build(&config, &deps).unwrap()
        else {
            unreachable!()
        };

        let req = ModelRequest {
            messages: vec![Message::User {
                content: "hi".into(),
            }],
            tools: vec![],
            settings: json!({}),
        };
        let bound = model
            .request_bound(&req, &RunContext::default())
            .await
            .unwrap();
        assert_eq!(bound.max_calls, 3);
        assert_eq!(bound.max_input_tokens, Some(300));
        assert_eq!(bound.max_output_tokens, Some(130));

        let resp = model.complete(req, &RunContext::default()).await.unwrap();
        assert_eq!(resp.output, "from:backup");
        assert_eq!(p_calls.load(Ordering::SeqCst), 1);
        assert_eq!(b_calls.load(Ordering::SeqCst), 1);
        // Conservative accounting: failed primary's upper bound (200/80) + backup actual (10/5).
        assert_eq!(resp.input_tokens, 210);
        assert_eq!(resp.output_tokens, 85);
        assert_eq!(model.calls_used(&resp), Some(3));
        assert_eq!(
            resp.info.provider["_model_fallback"]["selected"],
            "backup_1"
        );
        assert_eq!(resp.info.provider["_model_fallback"]["attempts"], 2);
    }

    #[tokio::test]
    async fn fallback_never_fails_over_after_partial_chunk_or_with_hosted_tools() {
        let mid_fail = Arc::new(StubModel {
            name: "mid".into(),
            behavior: StubBehavior::MidStreamFail(ModelFailure {
                category: "transport".into(),
                message: "dropped".into(),
                status: Some(503),
                retryable: true,
                retry_after_ms: None,
                code: Some("transport".into()),
                details: Value::Null,
            }),
            calls: Arc::new(AtomicUsize::new(0)),
            bound: ModelRequestBound {
                max_calls: 1,
                max_input_tokens: Some(100),
                max_output_tokens: Some(50),
            },
            reject_opaque: false,
            caps: ModelCapabilities::default(),
        });
        let (backup, b_calls) = StubModel::ok("backup");
        let deps = BTreeMap::from([
            ("primary".into(), ModuleInstance::Model(mid_fail)),
            ("b1".into(), ModuleInstance::Model(backup)),
        ]);
        let ModuleInstance::Model(model) = FallbackModelFactory
            .build(&json!({"backups": ["b1"]}), &deps)
            .unwrap()
        else {
            unreachable!()
        };
        let req = ModelRequest {
            messages: vec![Message::User {
                content: "hi".into(),
            }],
            tools: vec![],
            settings: json!({}),
        };
        assert!(model.complete(req, &RunContext::default()).await.is_err());
        assert_eq!(b_calls.load(Ordering::SeqCst), 0);

        // Hosted tools prevent failover by default and bound stays primary-only.
        let (p_fail, _) = StubModel::fail(
            "p",
            ModelFailure {
                category: "transport".into(),
                message: "503".into(),
                status: Some(503),
                retryable: true,
                retry_after_ms: None,
                code: None,
                details: Value::Null,
            },
        );
        let (b2, b2_calls) = StubModel::ok("b2");
        let ModuleInstance::Model(hosted_model) = FallbackModelFactory
            .build(
                &json!({"backups": ["b1"]}),
                &BTreeMap::from([
                    ("primary".into(), ModuleInstance::Model(p_fail)),
                    ("b1".into(), ModuleInstance::Model(b2)),
                ]),
            )
            .unwrap()
        else {
            unreachable!()
        };
        let hosted_req = ModelRequest {
            messages: vec![Message::User {
                content: "search".into(),
            }],
            tools: vec![],
            settings: json!({"hosted_tools": [{"type": "web_search"}]}),
        };
        assert_eq!(
            hosted_model
                .request_bound(&hosted_req, &RunContext::default())
                .await
                .unwrap()
                .max_calls,
            2
        );
        assert!(
            hosted_model
                .complete(hosted_req, &RunContext::default())
                .await
                .is_err()
        );
        assert_eq!(b2_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn fallback_skips_backup_with_incompatible_opaque_history() {
        let (primary, _) = StubModel::fail(
            "primary",
            ModelFailure {
                category: "overloaded".into(),
                message: "503".into(),
                status: Some(503),
                retryable: true,
                retry_after_ms: None,
                code: None,
                details: Value::Null,
            },
        );
        let incompatible = Arc::new(StubModel {
            name: "foreign".into(),
            behavior: StubBehavior::Ok,
            calls: Arc::new(AtomicUsize::new(0)),
            bound: ModelRequestBound {
                max_calls: 1,
                max_input_tokens: Some(100),
                max_output_tokens: Some(50),
            },
            reject_opaque: true,
            caps: ModelCapabilities::default(),
        });
        let (compatible, c_calls) = StubModel::ok("same_proto");
        let deps = BTreeMap::from([
            ("primary".into(), ModuleInstance::Model(primary)),
            (
                "foreign".into(),
                ModuleInstance::Model(incompatible.clone()),
            ),
            ("same".into(), ModuleInstance::Model(compatible)),
        ]);
        let ModuleInstance::Model(model) = FallbackModelFactory
            .build(&json!({"backups": ["foreign", "same"]}), &deps)
            .unwrap()
        else {
            unreachable!()
        };
        let req = ModelRequest {
            messages: vec![Message::Opaque {
                provider: "openai.chat_completions/v1".into(),
                value: json!({"role": "assistant", "content": "hi"}),
            }],
            tools: vec![],
            settings: json!({}),
        };
        let resp = model.complete(req, &RunContext::default()).await.unwrap();
        assert_eq!(resp.output, "from:same_proto");
        assert_eq!(incompatible.calls.load(Ordering::SeqCst), 0);
        assert_eq!(c_calls.load(Ordering::SeqCst), 1);
        assert_eq!(resp.info.provider["_model_fallback"]["selected"], "same");
    }

    #[tokio::test]
    async fn router_dispatches_by_explicit_route_images_and_json_schema_and_strips_route_setting() {
        let (default_m, _) = StubModel::ok("default");
        let (vision_m, _) = StubModel::ok("vision");
        let (struct_m, _) = StubModel::ok("structured");
        let (fast_m, _) = StubModel::ok("fast");
        let config = json!({
            "routes": [
                {"name": "explicit_fast", "target": "fast", "when": {"route": "fast"}},
                {"name": "vision_turns", "target": "vision", "when": {"has_images": true}},
                {"name": "structured_turns", "target": "structured", "when": {"has_json_schema": true}}
            ]
        });
        let dyn_deps = RouterModelFactory.config_dependencies(&config).unwrap();
        assert_eq!(dyn_deps.len(), 3);
        let deps = BTreeMap::from([
            ("default".into(), ModuleInstance::Model(default_m)),
            ("vision".into(), ModuleInstance::Model(vision_m)),
            ("structured".into(), ModuleInstance::Model(struct_m)),
            ("fast".into(), ModuleInstance::Model(fast_m)),
        ]);
        let ModuleInstance::Model(router) = RouterModelFactory.build(&config, &deps).unwrap()
        else {
            unreachable!()
        };

        // Explicit route stripped before hitting downstream validate_settings.
        router.validate_settings(&json!({"route": "fast"})).unwrap();
        let r_fast = router
            .complete(
                ModelRequest {
                    messages: vec![Message::User {
                        content: "hi".into(),
                    }],
                    tools: vec![],
                    settings: json!({"route": "fast"}),
                },
                &RunContext::default(),
            )
            .await
            .unwrap();
        assert_eq!(r_fast.output, "from:fast");
        assert_eq!(r_fast.info.provider["_model_router"]["target"], "fast");
        assert_eq!(
            r_fast.info.provider["_model_router"]["requested_route"],
            "fast"
        );

        // Image turn routes to vision.
        let r_img = router
            .complete(
                ModelRequest {
                    messages: vec![Message::UserParts {
                        content: vec![InputPart::Image {
                            url: "data:image/png;base64,AA==".into(),
                        }],
                    }],
                    tools: vec![],
                    settings: json!({}),
                },
                &RunContext::default(),
            )
            .await
            .unwrap();
        assert_eq!(r_img.output, "from:vision");
        assert_eq!(
            r_img.info.provider["_model_router"]["route"],
            "vision_turns"
        );

        // Structured output routes to structured.
        let r_struct = router
            .complete(
                ModelRequest {
                    messages: vec![Message::User {
                        content: "json".into(),
                    }],
                    tools: vec![],
                    settings: json!({"json_schema": {"type": "object"}}),
                },
                &RunContext::default(),
            )
            .await
            .unwrap();
        assert_eq!(r_struct.output, "from:structured");

        // Plain turn falls through to default.
        let r_def = router
            .complete(
                ModelRequest {
                    messages: vec![Message::User {
                        content: "plain".into(),
                    }],
                    tools: vec![],
                    settings: json!({}),
                },
                &RunContext::default(),
            )
            .await
            .unwrap();
        assert_eq!(r_def.output, "from:default");
        assert_eq!(r_def.info.provider["_model_router"]["target"], "default");
    }

    #[tokio::test]
    async fn status_delta_from_inner_fallback_does_not_block_outer_image_fallback() {
        struct ImageRejectThenOk {
            calls: Arc<AtomicUsize>,
        }
        #[async_trait::async_trait]
        impl Model for ImageRejectThenOk {
            async fn complete(
                &self,
                request: ModelRequest,
                _context: &RunContext,
            ) -> Result<ModelResponse, Error> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if request_has_images(&request) {
                    return Err(Error::ModelFailure(ModelFailure {
                        category: "invalid_request".into(),
                        message: "images not supported".into(),
                        status: Some(400),
                        retryable: false,
                        retry_after_ms: None,
                        code: Some("image_not_supported".into()),
                        details: Value::Null,
                    }));
                }
                Ok(ModelResponse {
                    output: "text-only-ok".into(),
                    input_tokens: 10,
                    output_tokens: 5,
                    ..Default::default()
                })
            }
        }

        let (primary, _) = StubModel::fail(
            "primary",
            ModelFailure {
                category: "rate_limit".into(),
                message: "429".into(),
                status: Some(429),
                retryable: true,
                retry_after_ms: None,
                code: Some("rate_limit_exceeded".into()),
                details: Value::Null,
            },
        );
        let backup_calls = Arc::new(AtomicUsize::new(0));
        let backup: Arc<dyn Model> = Arc::new(ImageRejectThenOk {
            calls: backup_calls.clone(),
        });
        let ModuleInstance::Model(inner_fallback) = FallbackModelFactory
            .build(
                &json!({"backups": ["b1"]}),
                &BTreeMap::from([
                    ("primary".into(), ModuleInstance::Model(primary)),
                    ("b1".into(), ModuleInstance::Model(backup)),
                ]),
            )
            .unwrap()
        else {
            unreachable!()
        };
        let ModuleInstance::Model(outer_image) = super::super::image_fallback::ImageFallbackFactory
            .build(
                &json!({"statuses": [400], "codes": ["image_not_supported"]}),
                &BTreeMap::from([("model".into(), ModuleInstance::Model(inner_fallback))]),
            )
            .unwrap()
        else {
            unreachable!()
        };

        // hosted_tools: false must NOT suppress fallback or image stripping.
        let req = ModelRequest {
            messages: vec![Message::UserParts {
                content: vec![
                    InputPart::Text { text: "hi".into() },
                    InputPart::Image {
                        url: "data:image/png;base64,AAAA".into(),
                    },
                ],
            }],
            tools: vec![],
            settings: json!({"hosted_tools": false}),
        };
        let resp = outer_image
            .complete(req, &RunContext::default())
            .await
            .unwrap();
        assert_eq!(resp.output, "text-only-ok");
        assert_eq!(backup_calls.load(Ordering::SeqCst), 2);
        assert_eq!(resp.info.provider["_image_fallback"]["removed_images"], 1);
    }

    #[tokio::test]
    async fn router_validates_default_opaque_history_and_ignores_image_base64_in_min_chars() {
        let default_m = Arc::new(StubModel {
            name: "default".into(),
            behavior: StubBehavior::Ok,
            calls: Arc::new(AtomicUsize::new(0)),
            bound: ModelRequestBound {
                max_calls: 1,
                max_input_tokens: Some(100),
                max_output_tokens: Some(50),
            },
            reject_opaque: true,
            caps: ModelCapabilities::default(),
        });
        let (long_m, _) = StubModel::ok("long");
        let ModuleInstance::Model(router) = RouterModelFactory
            .build(
                &json!({
                    "routes": [
                        {"name": "long_text", "target": "long", "when": {"min_chars": 100}}
                    ]
                }),
                &BTreeMap::from([
                    ("default".into(), ModuleInstance::Model(default_m)),
                    ("long".into(), ModuleInstance::Model(long_m)),
                ]),
            )
            .unwrap()
        else {
            unreachable!()
        };

        // Default target rejects incompatible opaque history.
        let opaque_req = ModelRequest {
            messages: vec![Message::Opaque {
                provider: "other".into(),
                value: json!({"role": "assistant"}),
            }],
            tools: vec![],
            settings: json!({}),
        };
        assert!(
            router
                .complete(opaque_req, &RunContext::default())
                .await
                .is_err()
        );

        // Huge base64 image data URI does NOT trigger min_chars=100 text routing.
        let img_req = ModelRequest {
            messages: vec![Message::UserParts {
                content: vec![
                    InputPart::Text { text: "hi".into() },
                    InputPart::Image {
                        url: format!("data:image/png;base64,{}", "A".repeat(500)),
                    },
                ],
            }],
            tools: vec![],
            settings: json!({}),
        };
        let resp = router
            .complete(img_req, &RunContext::default())
            .await
            .unwrap();
        assert_eq!(resp.output, "from:default");
    }
}
