use crate::{
    config::{JsonBinding, ToolContract},
    resources::CredentialProvider,
    transport::http::{
        ClientOptions, PolicyError, build_client, parse_directory_base, validate_network_policy,
    },
};
use nofy_agent_runtime::Error;
use nofy_tool::runtime::{ToolCallContext, ToolDispatch, ToolError, ToolStream, TypedToolOutput};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    sync::{
        Arc,
        atomic::{AtomicU8, AtomicU16, Ordering},
    },
    time::Duration,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "UPPERCASE")]
pub enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}
impl Method {
    fn wire(&self) -> reqwest::Method {
        match self {
            Self::Get => reqwest::Method::GET,
            Self::Post => reqwest::Method::POST,
            Self::Put => reqwest::Method::PUT,
            Self::Patch => reqwest::Method::PATCH,
            Self::Delete => reqwest::Method::DELETE,
        }
    }
}

pub struct HttpConnection {
    client: reqwest::Client,
    credentials: Arc<dyn CredentialProvider>,
    allow_insecure_http: bool,
    allow_private_networks: bool,
}
impl HttpConnection {
    /// Explicit host installation. Redirects and ambient proxies are disabled;
    /// callers can only target endpoints under this admitted base URL.
    pub fn install(
        base: &str,
        revision: &str,
        methods: BTreeSet<Method>,
        credential_refs: BTreeSet<String>,
        credentials: Arc<dyn CredentialProvider>,
    ) -> Result<Self, Error> {
        Self::install_with_policy(
            base,
            revision,
            methods,
            credential_refs,
            credentials,
            false,
            false,
        )
    }
    pub fn install_with_policy(
        base: &str,
        revision: &str,
        methods: BTreeSet<Method>,
        credential_refs: BTreeSet<String>,
        credentials: Arc<dyn CredentialProvider>,
        allow_insecure_http: bool,
        allow_private_networks: bool,
    ) -> Result<Self, Error> {
        let base = parse_directory_base(base)?;
        if revision.trim().is_empty() || methods.is_empty() {
            return Err(crate::composition("HTTP methods/revision required"));
        }
        validate_network_policy(
            &base,
            !credential_refs.is_empty(),
            allow_insecure_http,
            allow_private_networks,
        )
        .map_err(PolicyError::into_composition)?;
        let client = build_client(&ClientOptions::standard(
            &base,
            allow_private_networks,
            false,
        ))
        .map_err(|_| crate::composition("HTTP client initialization failed"))?;
        Ok(Self {
            client,
            credentials,
            allow_insecure_http,
            allow_private_networks,
        })
    }
}

/// Per-invocation delivery observation, shared by the outer deadline and the
/// actual transport. It tracks the execution boundary, not a business schema.
/// Sending may have crossed the remote effect boundary even when no bytes or
/// acknowledgement are visible to the caller.
#[derive(Default)]
pub(crate) struct RemoteAttempt {
    phase: AtomicU8,
    http_status: AtomicU16,
}

impl RemoteAttempt {
    pub(crate) fn sending(&self) {
        self.phase.store(1, Ordering::Release);
    }
    pub(crate) fn terminal(&self) {
        self.phase.store(2, Ordering::Release);
    }
    fn observe_http_status(&self, status: u16) {
        self.http_status.store(status, Ordering::Release);
    }

    pub(crate) fn classify(
        &self,
        read_only: bool,
        result: Result<TypedToolOutput, ToolError>,
    ) -> Result<TypedToolOutput, ToolError> {
        let phase = self.phase.load(Ordering::Acquire);
        result.map_err(|error| {
            let cause = error.details.as_ref().and_then(|d| d.get("code"))
                .and_then(Value::as_str).unwrap_or_else(|| error.kind.as_str());
            if phase == 1 && !read_only && cause != "effect_unknown" {
                let message = format!(
                    "Remote delivery/effect is unconfirmed; do not retry automatically: {error}"
                );
                let cause = cause.to_owned();
                let mut cause_details = error.details;
                let status = self.http_status.load(Ordering::Acquire);
                if status != 0 {
                    // A received status may outlive an interrupted body or
                    // outer timeout. Record the observation, not a claim that
                    // the response was complete or effects were absent.
                    if !cause_details.as_ref().is_some_and(Value::is_object) {
                        cause_details = Some(json!({"native_details":cause_details}));
                    }
                    if let Some(details) = cause_details.as_mut().and_then(Value::as_object_mut) {
                        details.insert("http_status".into(),json!(status));
                    }
                }
                return ToolError::custom("effect_unknown", message).with_details(json!({
                    "code":"effect_unknown", "effect":"unknown", "phase":"send_or_response",
                    "cause_code":cause, "cause_details":cause_details,
                }));
            }
            if phase == 0 && cause == "cancelled" {
                return ToolError::custom("cancelled_before_dispatch", format!("{error}"))
                    .with_details(json!({"code":"cancelled_before_dispatch","effect":"none","phase":"before_send"}));
            }
            error
        })
    }
}

pub(crate) struct HttpDispatch {
    connection: Arc<HttpConnection>,
    contract: ToolContract,
    endpoint: reqwest::Url,
    method: Method,
    input: JsonBinding,
    credential_ref: Option<String>,
}

impl HttpDispatch {
    pub(crate) fn new(
        connection: Arc<HttpConnection>,
        contract: ToolContract,
        endpoint: reqwest::Url,
        method: Method,
        input: JsonBinding,
        credential_ref: Option<String>,
    ) -> Self {
        Self {
            connection,
            contract,
            endpoint,
            method,
            input,
            credential_ref,
        }
    }

    pub(crate) async fn execute(
        &self,
        id: nofy_tool::protocol::ToolId,
        args: Value,
        ctx: &ToolCallContext,
        attempt: &RemoteAttempt,
    ) -> Result<TypedToolOutput, ToolError> {
        crate::validate_input(&self.contract, &args)?;
        let input = self.input.render(&args)?;
        if serde_json::to_vec(&input)
            .map_err(|_| crate::tool_error("input_mapping", "mapped HTTP input is not JSON"))?
            .len()
            > self.contract.max_input_bytes
        {
            return Err(crate::tool_error(
                "input_limit",
                "mapped HTTP input exceeds byte limit",
            ));
        }
        validate_network_policy(
            &self.endpoint,
            self.credential_ref.is_some(),
            self.connection.allow_insecure_http,
            self.connection.allow_private_networks,
        )
        .map_err(PolicyError::into_tool_error)?;
        let mut request = self
            .connection
            .client
            .request(self.method.wire(), self.endpoint.clone())
            .timeout(Duration::from_millis(self.contract.timeout_ms));
        if self.method == Method::Get {
            let fields = input
                .as_object()
                .ok_or_else(|| crate::tool_error("input_mapping", "GET input must be an object"))?;
            let query: Vec<_> = fields
                .iter()
                .map(|(k, v)| {
                    let value = match v {
                        Value::String(s) => s.clone(),
                        Value::Number(_) | Value::Bool(_) => v.to_string(),
                        _ => {
                            return Err(crate::tool_error(
                                "input_mapping",
                                "GET query values must be scalar",
                            ));
                        }
                    };
                    Ok((k, value))
                })
                .collect::<Result<_, _>>()?;
            request = request.query(&query);
        } else {
            request = request.json(&input);
        }
        if let Some(reference) = &self.credential_ref {
            let secret = self.connection.credentials.resolve(reference, ctx).await?;
            request = request.bearer_auth(secret);
        }
        // Request serialization/header construction can fail without network IO.
        let request = request
            .build()
            .map_err(|_| crate::tool_error("input_mapping", "HTTP request could not be built"))?;
        attempt.sending();
        let mut response = self
            .connection
            .client
            .execute(request)
            .await
            .map_err(|error| {
                if error.is_timeout() {
                    crate::tool_error("timeout", "HTTP tool timed out")
                } else {
                    crate::tool_error("http_transport", "HTTP request failed")
                }
            })?;
        let status = response.status().as_u16();
        attempt.observe_http_status(status);
        if !response.status().is_success() {
            // A status is an observation, not proof of effect disposition for
            // an arbitrary external tool, particularly after a 5xx response.
            // Preserve only bounded Retry-After, never arbitrary headers/body.
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| {
                    v.parse::<u64>()
                        .ok()
                        .map(|seconds| seconds.to_string())
                        .or_else(|| {
                            httpdate::parse_http_date(v)
                                .ok()
                                .map(httpdate::fmt_http_date)
                        })
                });
            if matches!(status, 401 | 403) {
                // Authentication/authorization refusal is a known response
                // outcome only when the complete response is received.
                // Drain the bounded body without interpreting or retaining it.
                // A dropped/truncated/oversized body still takes the ordinary
                // unknown-effect path. Even a complete refusal does NOT prove
                // the remote implementation made no partial change.
                let mut remaining = self.contract.max_output_bytes;
                while let Some(chunk) = response.chunk().await.map_err(|error| {
                    if error.is_timeout() {
                        crate::tool_error("timeout", "HTTP authorization response timed out")
                    } else {
                        crate::tool_error(
                            "http_transport",
                            "HTTP authorization response interrupted",
                        )
                    }
                })? {
                    remaining = remaining.checked_sub(chunk.len()).ok_or_else(|| {
                        crate::tool_error(
                            "output_limit",
                            "HTTP authorization response exceeds configured byte limit",
                        )
                    })?;
                }
                attempt.terminal();
                let kind = if status == 401 {
                    nofy_tool::runtime::ToolErrorKind::Unauthorized
                } else {
                    nofy_tool::runtime::ToolErrorKind::PermissionDenied
                };
                return Err(
                    ToolError::new(kind, format!("HTTP tool returned status {status}"))
                        .with_details(json!({
                            "code":"http_status","http_status":status,"retry_after":retry_after,
                            "category":"authorization_rejection","response_complete":true,
                            "effect":"unverified_partial_effects"
                        })),
                );
            }
            return Err(crate::tool_error(
                "http_status",
                format!("HTTP tool returned status {status}"),
            )
            .with_details(
                json!({"code":"http_status","http_status":status,"retry_after":retry_after}),
            ));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| {
            if error.is_timeout() {
                crate::tool_error("timeout", "HTTP tool timed out")
            } else {
                crate::tool_error("http_transport", "HTTP response interrupted")
            }
        })? {
            if chunk.len() > self.contract.max_output_bytes.saturating_sub(bytes.len()) {
                return Err(crate::tool_error(
                    "output_limit",
                    "HTTP response exceeds configured byte limit",
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        let value = serde_json::from_slice(&bytes)
            .map_err(|_| crate::tool_error("invalid_output", "HTTP response is not JSON"))?;
        let output = crate::output(&self.contract, value)?;
        attempt.terminal();
        Ok(TypedToolOutput::from_value(id, output))
    }
}

#[async_trait::async_trait]
impl ToolDispatch for HttpDispatch {
    fn approval_effect(&self) -> nofy_tool::runtime::dispatch::ApprovalEffect {
        if matches!(
            self.contract.effect,
            crate::config::EffectSemantics::ReadOnly
        ) {
            nofy_tool::runtime::dispatch::ApprovalEffect::ReadOnly
        } else {
            nofy_tool::runtime::dispatch::ApprovalEffect::Unknown
        }
    }

    async fn call(
        &self,
        id: nofy_tool::protocol::ToolId,
        args: Value,
        ctx: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        let cancel = ctx
            .get::<nofy_tool::runtime::Cancellation>()
            .map(|cancel| cancel.0.clone())
            .unwrap_or_default();
        let attempt = RemoteAttempt::default();
        let operation = self.execute(id, args, &ctx, &attempt);
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(crate::tool_error("cancelled", "HTTP tool cancelled")),
            result = tokio::time::timeout(Duration::from_millis(self.contract.timeout_ms), operation) => {
                result.unwrap_or_else(|_| Err(crate::tool_error("timeout", "HTTP tool timed out")))
            }
        };
        nofy_tool::runtime::terminal_only(attempt.classify(
            self.approval_effect() == nofy_tool::runtime::dispatch::ApprovalEffect::ReadOnly,
            result,
        ))
    }
}
