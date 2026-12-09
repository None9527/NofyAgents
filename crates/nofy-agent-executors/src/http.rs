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
use serde_json::Value;
use std::{collections::BTreeSet, sync::Arc, time::Duration};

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
        let mut response = request.send().await.map_err(|error| {
            if error.is_timeout() {
                crate::tool_error("timeout", "HTTP tool timed out")
            } else {
                crate::tool_error("http_transport", "HTTP request failed")
            }
        })?;
        if !response.status().is_success() {
            return Err(crate::tool_error(
                "http_status",
                format!("HTTP tool returned status {}", response.status().as_u16()),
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
        crate::output(&self.contract, value).map(|value| TypedToolOutput::from_value(id, value))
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
        let operation = self.execute(id, args, &ctx);
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(crate::tool_error("cancelled", "HTTP tool cancelled")),
            result = tokio::time::timeout(Duration::from_millis(self.contract.timeout_ms), operation) => {
                result.unwrap_or_else(|_| Err(crate::tool_error("timeout", "HTTP tool timed out")))
            }
        };
        nofy_tool::runtime::terminal_only(result)
    }
}
