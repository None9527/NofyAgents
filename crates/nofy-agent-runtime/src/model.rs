use async_trait::async_trait;
pub mod image_fallback;
pub mod native_epoch;
pub mod physical;
pub mod supply;
pub mod timing;
use futures::stream::BoxStream;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

use crate::{Error, RunContext};
use nofy_tool::types::ToolDefinition;

const MAX_RAW_EXCERPT_BYTES: usize = 2048;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ToolCallParseError {
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_excerpt: Option<String>,
}

impl ToolCallParseError {
    pub fn format_for_model(&self, tool_name: &str) -> String {
        let mut out = format!("malformed tool arguments for {tool_name}: {}", self.message);
        if let (Some(line), Some(column)) = (self.line, self.column) {
            out.push_str(&format!(" (line {line}, column {column})"));
        }
        if let Some(raw) = &self.raw_excerpt
            && !raw.is_empty()
        {
            let excerpt = truncate_utf8(raw, MAX_RAW_EXCERPT_BYTES);
            out.push_str("\nReceived arguments:\n");
            out.push_str(excerpt);
            if excerpt.len() < raw.len() {
                out.push_str("\n...[truncated]");
            }
        }
        out.push_str("\nFix the JSON syntax and retry.");
        out
    }
}

fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InputPart {
    Text {
        text: String,
    },
    Image {
        url: String,
    },
    Media {
        reference: crate::media::MediaReference,
    },
}

/// Opaque items retain provider-native data without making the core depend on
/// a provider's SDK. Adapters must preserve their position and original bytes
/// when the provider requires a stable request prefix.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Message {
    System {
        content: String,
    },
    User {
        content: String,
    },
    UserParts {
        content: Vec<InputPart>,
    },
    Assistant {
        content: String,
        tool_calls: Vec<ToolCall>,
    },
    Tool {
        call_id: String,
        content: Value,
        is_error: bool,
    },
    Opaque {
        provider: String,
        value: Value,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRequest {
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDefinition>,
    pub settings: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelResponse {
    pub messages: Vec<Message>,
    pub output: String,
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub malformed_tool_calls: BTreeMap<String, ToolCallParseError>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub info: CompletionInfo,
}

impl ModelResponse {
    /// Validate model-independent execution identity before a durable model
    /// result is accepted. Vendor-specific terminal semantics belong to its
    /// installed adapter; arbitrary SDK stop reasons are not restricted here.
    pub(crate) fn validate_local_calls(&self) -> Result<(), ModelFailure> {
        let fail = |code: &str, message: &str| ModelFailure {
            category: "adapter".into(),
            message: message.into(),
            status: None,
            retryable: false,
            retry_after_ms: None,
            code: Some(code.into()),
            details: Value::Null,
        };
        let mut ids = std::collections::HashSet::new();
        if self
            .tool_calls
            .iter()
            .any(|call| call.id.is_empty() || !ids.insert(&call.id))
        {
            return Err(fail(
                "invalid_tool_call_identity",
                "empty or duplicate tool call id",
            ));
        }
        for (call_id, error) in &self.malformed_tool_calls {
            if !ids.contains(call_id) {
                return Err(fail(
                    "invalid_tool_call_parse_metadata",
                    "malformed tool call error does not match any tool call id",
                ));
            }
            if error.message.len() > 4096
                || error
                    .raw_excerpt
                    .as_ref()
                    .is_some_and(|raw| raw.len() > 8192)
            {
                return Err(fail(
                    "invalid_tool_call_parse_metadata",
                    "malformed tool call error exceeds metadata bounds",
                ));
            }
        }
        if self.info.refusal.is_some() && !self.tool_calls.is_empty() {
            return Err(fail(
                "refusal_tool_conflict",
                "refused response cannot authorize local tool dispatch",
            ));
        }
        Ok(())
    }
}

/// Pure route capability, not authorization or physical observation. A
/// fatal source/contract problem is an Error rather than Unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaReadiness {
    Full,
    Navigable,
    Unavailable,
}

/// An upper bound for a complete SDK invocation, including any internal repair
/// attempts. Token bounds must be guaranteed by the installed model endpoint;
/// a heuristic estimate is not a hard-budget admission proof.
#[derive(Debug, Clone)]
pub struct ModelRequestBound {
    pub max_calls: u64,
    pub max_input_tokens: Option<u64>,
    pub max_output_tokens: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingModel {
    pub operation_id: String,
    pub request: ModelRequest,
    pub context_revisions: Vec<Option<String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CompletionInfo {
    pub stop_reason: Option<String>,
    pub refusal: Option<String>,
    pub structured_output: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hook_stop_reason: Option<String>,
    #[serde(default)]
    pub provider: Value,
}

impl CompletionInfo {
    /// Raw stop reasons remain provider evidence; recognized length aliases
    /// describe one semantic terminal disposition, independent of wire format.
    pub fn terminal_status_for(
        stop_reason: Option<&str>,
        refused: bool,
    ) -> crate::events::RunStatus {
        use crate::events::RunStatus;
        match (refused, stop_reason) {
            (true, _) => RunStatus::Refused,
            (false, Some("length" | "max_tokens" | "max_output_tokens")) => RunStatus::Truncated,
            _ => RunStatus::Completed,
        }
    }

    pub fn is_length_stop(&self) -> bool {
        Self::terminal_status_for(self.stop_reason.as_deref(), false)
            == crate::events::RunStatus::Truncated
    }

    /// A structurally completed exchange is not necessarily a successful
    /// answer, nor is a successful answer proof of business acceptance.
    pub fn terminal_status(&self) -> crate::events::RunStatus {
        Self::terminal_status_for(self.stop_reason.as_deref(), self.refusal.is_some())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelCapabilities {
    pub streaming: bool,
    pub image_input: bool,
    pub structured_output: bool,
    /// None means application-defined opaque parameters. A supplied schema
    /// must be local and is enforced both at compile and after middleware.
    pub settings_schema: Option<Value>,
}
impl ModelCapabilities {
    pub fn validate_settings(&self, settings: &Value) -> Result<(), Error> {
        if let Some(schema) = &self.settings_schema {
            crate::tools::validate_schema(schema)?;
            jsonschema::validate(schema, settings).map_err(|e| {
                Error::Composition(format!("model settings {}: {e}", e.instance_path()))
            })?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ModelDelta {
    Text {
        text: String,
    },
    Reasoning {
        text: String,
    },
    ToolCall {
        index: u32,
        id: Option<String>,
        name: Option<String>,
        arguments: Option<String>,
    },
    Status {
        name: String,
        data: Value,
    },
}

#[derive(Debug, Clone)]
pub enum ModelChunk {
    Delta(ModelDelta),
    Completed(ModelResponse),
}
pub type ModelStream = BoxStream<'static, Result<ModelChunk, Error>>;

pub(crate) fn is_substantive_chunk(chunk: &ModelChunk) -> bool {
    !matches!(chunk, ModelChunk::Delta(ModelDelta::Status { .. }))
}

pub(crate) fn has_hosted_tools(request: &ModelRequest) -> bool {
    request.settings.get("hosted_tools").is_some_and(|v| {
        !v.is_null()
            && *v != Value::Bool(false)
            && v.as_array().is_none_or(|items| !items.is_empty())
    })
}

pub const MODEL_EVALUATOR_FAILURE_CATEGORY: &str = "model_evaluator";
pub const CONFIRMED_FAILED_USAGE_KEY: &str = "_nofy_runtime_confirmed_failed_usage";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelFailure {
    pub category: String,
    pub message: String,
    pub status: Option<u16>,
    pub retryable: bool,
    pub retry_after_ms: Option<u64>,
    pub code: Option<String>,
    #[serde(default)]
    pub details: Value,
}
impl ModelFailure {
    /// Reserved adapter-owned evidence must be stripped from externally
    /// supplied protocol or reconciliation failures before runtime use.
    /// Original reconciliation records remain immutable.
    pub fn strip_runtime_usage_claims(&mut self) {
        if let Some(details) = self.details.as_object_mut() {
            details.remove("_model_runtime_failure_usage");
            details.remove("_model_runtime_partial_usage");
            details.remove(CONFIRMED_FAILED_USAGE_KEY);
        }
    }
    pub(crate) fn strip_confirmed_failed_usage(&mut self) {
        if let Some(details) = self.details.as_object_mut() {
            details.remove(CONFIRMED_FAILED_USAGE_KEY);
        }
    }
}
impl std::fmt::Display for ModelFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(status) = self.status {
            write!(f, "HTTP {status} ")?;
        }
        write!(f, "{}: {}", self.category, self.message)
    }
}
impl std::error::Error for ModelFailure {}

/// Usage on a fully accounted provider response sequence that cannot be
/// delivered to the Agent (e.g. length failure or cancellation after parse).
/// Constructed by the native transport after validated usage, not from
/// provider failure details or operator reconciliation payloads.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConfirmedFailureUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub physical_requests: u64,
}

#[derive(Default)]
struct DispatchState {
    sent: u64,
    closed: bool,
    failure_usage: Option<ConfirmedFailureUsage>,
}

/// One live transport attempt. Closing an unsent attempt also prevents a late send.
#[derive(Default)]
pub struct ModelDispatch {
    state: std::sync::Mutex<DispatchState>,
    journal: Option<std::sync::Arc<physical::Journal>>,
    authority: Option<std::sync::Arc<physical::ReceiptAuthorityBinding>>,
    effect_authority: Option<std::sync::Arc<physical::GenerationEffectAuthorityBinding>>,
    admission: Option<physical::OriginalAdmission>,
}

pub struct PhysicalDispatch {
    request: physical::PhysicalRequest,
    journal: Option<std::sync::Arc<physical::Journal>>,
}
impl PhysicalDispatch {
    pub fn request(&self) -> &physical::PhysicalRequest {
        &self.request
    }
    pub async fn observe(&self, observation: physical::PhysicalObservation) -> Result<(), Error> {
        physical::validate_observation(observation)?;
        if let Some(journal) = &self.journal {
            journal.observe(&self.request, observation).await?;
        }
        Ok(())
    }
}

impl ModelDispatch {
    pub(crate) fn journaled(journal: Option<physical::Journal>) -> Self {
        Self {
            journal: journal.map(std::sync::Arc::new),
            ..Default::default()
        }
    }

    pub(crate) fn with_authority(
        mut self,
        authority: Option<std::sync::Arc<physical::ReceiptAuthorityBinding>>,
    ) -> Self {
        self.authority = authority;
        self
    }

    pub(crate) fn with_effect_authority(
        mut self,
        authority: Option<std::sync::Arc<physical::GenerationEffectAuthorityBinding>>,
    ) -> Self {
        self.effect_authority = authority;
        self
    }

    pub(crate) fn with_original_admission(
        mut self,
        admission: Option<physical::OriginalAdmission>,
    ) -> Self {
        self.admission = admission;
        self
    }

    /// Exact wire-body path for an installed effect classifier. The Runtime
    /// computes the digest itself so the classification cannot be moved to
    /// another payload by an adapter reporting a different digest.
    pub async fn before_physical_send_with_body(
        &self,
        route: String,
        body: &[u8],
    ) -> Result<PhysicalDispatch, Error> {
        self.before_physical_send_with_installed_authority(route, body, None)
            .await
    }

    /// Trusted native transport may supply its deployment-installed route
    /// classifier at the actual wire boundary. A model result, Rhai program,
    /// or release declaration cannot construct this Rust capability.
    pub async fn before_physical_send_with_installed_authority(
        &self,
        route: String,
        body: &[u8],
        installed: Option<&dyn physical::GenerationEffectAuthority>,
    ) -> Result<PhysicalDispatch, Error> {
        use sha2::{Digest, Sha256};
        let digest = format!("{:x}", Sha256::digest(body));
        let generation_only = if self.journal.is_some() {
            self.effect_authority
                .as_ref()
                .and_then(|authority| authority.0.certify_generation_only(&route, body))
                .or_else(|| {
                    installed.and_then(|authority| authority.certify_generation_only(&route, body))
                })
        } else {
            None
        };
        self.before_physical_send_classified(route, digest, generation_only)
            .await
    }

    /// A journaled native adapter must persist a possible-send claim before IO.
    /// This token is correlation evidence, never a blanket retry permission.
    pub async fn before_physical_send(
        &self,
        route: String,
        request_digest: String,
    ) -> Result<PhysicalDispatch, Error> {
        self.before_physical_send_classified(route, request_digest, None)
            .await
    }

    async fn before_physical_send_classified(
        &self,
        route: String,
        request_digest: String,
        generation_only: Option<String>,
    ) -> Result<PhysicalDispatch, Error> {
        if !physical::validate_identity(&route) || !physical::validate_identity(&request_digest) {
            return Err(Error::Checkpoint(
                "invalid physical model route/request digest".into(),
            ));
        }
        let ordinal = self.start_send()?;
        let authority = self
            .authority
            .as_ref()
            .and_then(|source| source.0.identity_for_route(&route));
        let request = match &self.journal {
            Some(journal) => {
                journal
                    .claim_with_effect(
                        ordinal,
                        route,
                        request_digest,
                        authority,
                        generation_only,
                        self.admission.as_ref(),
                    )
                    .await?
            }
            None => physical::PhysicalRequest {
                // No persisted identity is asserted for a standalone model.
                id: String::new(),
                ordinal,
                route,
                request_digest,
                receipt_authority: None,
            },
        };
        let dispatch = PhysicalDispatch {
            request,
            journal: self.journal.clone(),
        };
        let closed = self
            .state
            .lock()
            .map_err(|_| Error::Checkpoint("model dispatch fence poisoned".into()))?
            .closed;
        if closed {
            dispatch
                .observe(physical::PhysicalObservation::Unsent)
                .await?;
            return Err(Error::Cancelled);
        }
        Ok(dispatch)
    }

    pub(crate) async fn physical_receipts(&self) -> Result<Vec<physical::PhysicalReceipt>, Error> {
        match &self.journal {
            Some(journal) => journal.receipts().await,
            None => Ok(Vec::new()),
        }
    }

    pub(crate) async fn complete_physical_snapshot(
        &self,
    ) -> Result<Option<(Vec<physical::PhysicalReceipt>, physical::UsageSummary)>, Error> {
        if self.journal.is_none() {
            return Ok(None);
        }
        let receipts = self.physical_receipts().await?;
        let sent = self
            .state
            .lock()
            .map_err(|_| Error::Checkpoint("model dispatch fence poisoned".into()))?
            .sent;
        if receipts.is_empty() || receipts.len() as u64 != sent {
            return Ok(None);
        }
        let summary = physical::summarize(&receipts)?;
        Ok(Some((receipts, summary)))
    }
    /// Compatibility path for SDK adapters without physical receipt support.
    pub fn before_send(&self) -> Result<(), Error> {
        self.start_send().map(|_| ())
    }
    fn start_send(&self) -> Result<u64, Error> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| Error::Checkpoint("model dispatch fence poisoned".into()))?;
        if state.closed {
            return Err(Error::Cancelled);
        }
        state.sent = state
            .sent
            .checked_add(1)
            .ok_or_else(|| Error::Checkpoint("model dispatch count overflow".into()))?;
        // A later physical send invalidates a previously terminal receipt.
        state.failure_usage = None;
        Ok(state.sent)
    }

    /// Native adapters may record a terminal usage receipt only after all
    /// physical requests in this attempt are classified. Any intervening or
    /// unmatched dispatch invalidates the evidence. No provider JSON can set it.
    pub fn confirm_failed_response_usage(&self, usage: ConfirmedFailureUsage) {
        if let Ok(mut state) = self.state.lock()
            && !state.closed
            && state.sent == usage.physical_requests
            && usage.physical_requests > 0
            && usage
                .input_tokens
                .checked_add(usage.output_tokens)
                .is_some_and(|n| n > 0)
        {
            state.failure_usage = Some(usage);
        }
    }

    /// Mark a fully parsed completion before the observational delta/terminal
    /// delivery boundary. A cancellation can discard the answer without
    /// discarding the already-known provider usage.
    pub fn confirm_completed_response_usage(&self, usage: ConfirmedFailureUsage) {
        self.confirm_failed_response_usage(usage);
    }

    /// Atomically close transport admission and snapshot the evidence. A late
    /// provider callback cannot attach usage to a closed/retried operation.
    /// The count describes local dispatch starts, not external billing.
    pub(crate) fn close_attempt(&self) -> Result<(u64, Option<ConfirmedFailureUsage>), Error> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| Error::Checkpoint("model dispatch fence poisoned".into()))?;
        state.closed = true;
        Ok((
            state.sent,
            state
                .failure_usage
                .filter(|u| u.physical_requests == state.sent),
        ))
    }

    #[cfg(test)]
    pub(crate) fn close_unsent(&self) -> bool {
        self.close_attempt().is_ok_and(|(sent, _)| sent == 0)
    }
}

#[async_trait]
pub trait Model: Send + Sync {
    /// True only if every external request uses the attempt's ModelDispatch before transport IO.
    fn tracks_dispatch(&self) -> bool {
        false
    }

    /// The adapter uses the versioned native physical journal contract. This
    /// permits retiring local accounting occupancy, NOT retrying effects.
    fn supports_deferred_accounting(&self) -> bool {
        false
    }

    /// The installed adapter can attest a discarded, fully observed local-only
    /// generation. This is separate from accounting deferral and never allows
    /// regeneration after unknown effects. The default makes no such claim.
    fn supports_confirmed_length_discard(&self) -> bool {
        false
    }

    /// Validate retained history without provider IO or discarding native data.
    /// Async execution permits an isolated evaluator; callers must not hold a
    /// storage transaction while awaiting it. Opaque data is rejected by default.
    async fn validate_live_history(&self, messages: &[Message]) -> Result<(), Error> {
        if messages
            .iter()
            .any(|message| matches!(message, Message::Opaque { .. }))
        {
            return Err(Error::Composition(
                "live transition requires an explicit provider-native history validator".into(),
            ));
        }
        Ok(())
    }
    /// Identity of the currently bound stateless epoch adapter. A router
    /// may advertise this only when every possible route shares the proof.
    fn native_epoch_identity(&self) -> Result<Option<String>, Error> {
        Ok(None)
    }
    /// Certify a complete recorded native exchange for a fresh stateless model
    /// continuation. Default adapters and uncertain routes decline. This is
    /// a pure protocol check, not a provider call or business-evidence claim.
    async fn certify_native_epoch(
        &self,
        _exchange: &native_epoch::ClosedNativeExchange,
        _context: &RunContext,
    ) -> Result<Option<native_epoch::NativeEpochCertificate>, Error> {
        Ok(None)
    }
    /// Pure binding for an explicit scoped model selection. Provider adapters
    /// may remove an inherited connection override; this never mutates the
    /// parent context and must not perform IO.
    fn bind_scope(&self, _context: &mut RunContext) -> Result<(), Error> {
        Ok(())
    }
    /// None charges the declared maximum call count. Adapters returning an
    /// exact value must include their internal repair attempts.
    fn calls_used(&self, _response: &ModelResponse) -> Option<u64> {
        None
    }
    /// Compute admission before reserving budget or dispatching provider IO.
    /// Implementations may await an isolated evaluator, not a provider request.
    async fn request_bound(
        &self,
        _request: &ModelRequest,
        _context: &RunContext,
    ) -> Result<ModelRequestBound, Error> {
        Ok(ModelRequestBound {
            max_calls: 1,
            max_input_tokens: None,
            max_output_tokens: None,
        })
    }
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
    /// Whether this installed route can preserve authenticated typed media
    /// as navigable metadata even when it cannot present the bytes. This
    /// permits logical input admission, not source or physical dispatch.
    fn supports_media_navigation(&self) -> bool {
        false
    }
    /// Pure route/source validation before any provider reservation. Models
    /// must opt in explicitly; ordinary legacy image URLs are unaffected.
    fn validate_media_input(
        &self,
        request: &ModelRequest,
        _context: &RunContext,
    ) -> Result<(), Error> {
        if crate::media::has_media_references(request) {
            return Err(Error::Composition(
                "unmaterialized media reference in model request".into(),
            ));
        }
        Ok(())
    }
    /// Opt-in readiness for declared media routes. Existing implementations
    /// keep their strict validation behavior; no arbitrary error is treated as
    /// a capability mismatch.
    fn media_readiness(
        &self,
        request: &ModelRequest,
        context: &RunContext,
    ) -> Result<MediaReadiness, Error> {
        self.validate_media_input(request, context)?;
        Ok(MediaReadiness::Full)
    }
    /// The complete, IO-free transport preflight may run the installed pure
    /// codec/control program. No provider dispatch or source-byte read.
    async fn media_dispatch_readiness(
        &self,
        request: &ModelRequest,
        context: &RunContext,
    ) -> Result<MediaReadiness, Error> {
        self.media_readiness(request, context)
    }
    fn validate_settings(&self, settings: &Value) -> Result<(), Error> {
        self.capabilities().validate_settings(settings)
    }
    async fn complete(
        &self,
        request: ModelRequest,
        context: &RunContext,
    ) -> Result<ModelResponse, Error>;

    /// Existing complete-only implementations remain valid. Streaming adapters
    /// override this method and yield exactly one final Completed response.
    async fn stream(
        &self,
        request: ModelRequest,
        context: &RunContext,
    ) -> Result<ModelStream, Error> {
        let response = self.complete(request, context).await?;
        Ok(Box::pin(futures::stream::iter([Ok(
            ModelChunk::Completed(response),
        )])))
    }
}
