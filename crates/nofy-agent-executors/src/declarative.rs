//! Stable declarative HTTP factories. Building validates only; native clients
//! are initialized at execution and all IO shares the underlying `HttpDispatch`.
mod source;
use crate::{
    config::{self, JsonBinding, ToolContract},
    http::{HttpConnection, HttpDispatch, Method, RemoteAttempt},
    resources::CredentialProvider,
    transport::http::{PolicyError, join_endpoint, parse_directory_base, validate_network_policy},
};
use nofy_agent_runtime::{Error, registry::*};
use nofy_tool::runtime::{ToolCallContext, ToolDispatch, ToolError, ToolStream, TypedToolOutput};
use serde::Deserialize;
use serde_json::{Value, json};
pub use source::HttpToolSourceFactory;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};
pub struct HttpResourceFactory {
    authority: String,
    credentials: Arc<dyn CredentialProvider>,
}
pub struct ConnectedHttpToolFactory;
impl HttpResourceFactory {
    pub fn new(authority: &str, credentials: Arc<dyn CredentialProvider>) -> Result<Self, Error> {
        if authority.trim().is_empty() || authority.len() > 4096 {
            return Err(crate::composition("HTTP credential authority is invalid"));
        }
        Ok(Self {
            authority: authority.into(),
            credentials,
        })
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResourceConfig {
    base_url: String,
    methods: BTreeSet<Method>,
    #[serde(default)]
    credential_refs: BTreeSet<String>,
    #[serde(default)]
    allow_insecure_http: bool,
    #[serde(default)]
    allow_private_networks: bool,
}
struct HttpResource {
    config: ResourceConfig,
    base: reqwest::Url,
    credentials: Arc<dyn CredentialProvider>,
    client: tokio::sync::OnceCell<Arc<HttpConnection>>,
}
impl HttpResource {
    async fn client(&self) -> Result<Arc<HttpConnection>, ToolError> {
        self.client
            .get_or_try_init(|| async {
                let base = self.config.base_url.clone();
                let methods = self.config.methods.clone();
                let refs = self.config.credential_refs.clone();
                let credentials = self.credentials.clone();
                let allow_insecure_http = self.config.allow_insecure_http;
                let allow_private_networks = self.config.allow_private_networks;
                tokio::task::spawn_blocking(move || {
                    HttpConnection::install_with_policy(
                        &base,
                        "declarative-v1",
                        methods,
                        refs,
                        credentials,
                        allow_insecure_http,
                        allow_private_networks,
                    )
                })
                .await
                .map_err(|_| {
                    crate::tool_error("http_connection", "HTTP client initialization task failed")
                })?
                .map(Arc::new)
                .map_err(|_| {
                    crate::tool_error("http_connection", "HTTP client initialization failed")
                })
            })
            .await
            .cloned()
    }
}
fn descriptor(
    factory: &str,
    kind: ModuleKind,
    schema: Value,
    dependencies: BTreeMap<String, ModuleKind>,
) -> ModuleDescriptor {
    ModuleDescriptor {
        factory: factory.into(),
        revision: "1".into(),
        kind,
        config_schema: schema,
        input_schema: None,
        output_schema: None,
        required_capabilities: Default::default(),
        dependencies,
    }
}
impl ModuleFactory for HttpResourceFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        descriptor(
            "resource.http",
            ModuleKind::Resource,
            json!({"type":"object","additionalProperties":false,"required":["base_url","methods"],"properties":{
                "base_url":{"type":"string","maxLength":16384},"methods":{"type":"array","minItems":1,"maxItems":5,"uniqueItems":true,"items":{"enum":["GET","POST","PUT","PATCH","DELETE"]}},
                "credential_refs":{"type":"array","maxItems":1024,"uniqueItems":true,"items":{"type":"string","minLength":1,"maxLength":128,"pattern":"^[A-Za-z0-9_]+$"}},
                "allow_insecure_http":{"type":"boolean"},
                "allow_private_networks":{"type":"boolean"}
            }}),
            Default::default(),
        )
    }
    fn build(
        &self,
        value: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, Error> {
        nofy_agent_runtime::settings::validate_json_value(&self.descriptor().config_schema, value)?;
        let config: ResourceConfig = serde_json::from_value(value.clone())
            .map_err(|_| crate::composition("invalid HTTP resource"))?;
        let base = parse_directory_base(&config.base_url)?;
        validate_network_policy(
            &base,
            !config.credential_refs.is_empty(),
            config.allow_insecure_http,
            config.allow_private_networks,
        )
        .map_err(PolicyError::into_composition)?;
        let identity = serde_json::to_string(&(
            "http-resource-v1",
            nofy_agent_runtime::system::content_digest(value)?,
            &self.authority,
        ))
        .map_err(|e| crate::composition(e.to_string()))?;
        Ok(ModuleInstance::Resource(Arc::new(ResourceHandle::new(
            identity,
            Arc::new(HttpResource {
                config,
                base,
                credentials: self.credentials.clone(),
                client: Default::default(),
            }),
        )?)))
    }
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolConfig {
    contract: ToolContract,
    path: String,
    method: Method,
    #[serde(default)]
    input: JsonBinding,
    #[serde(default)]
    credential_ref: Option<String>,
}
impl ModuleFactory for ConnectedHttpToolFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        descriptor(
            "tool.http_connected",
            ModuleKind::ToolPack,
            json!({"type":"object","additionalProperties":false,"required":["contract","path","method"],"properties":{
            "contract":config::contract_schema(),"path":{"type":"string","maxLength":16384},"method":{"enum":["GET","POST","PUT","PATCH","DELETE"]},
            "input":{"$ref":"#/$defs/binding"},"credential_ref":{"type":["string","null"],"maxLength":128}
        },"$defs":{"binding":config::binding_schema()}}),
            BTreeMap::from([("connection".into(), ModuleKind::Resource)]),
        )
    }
    fn build(
        &self,
        value: &Value,
        dependencies: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, Error> {
        nofy_agent_runtime::settings::validate_json_value(&self.descriptor().config_schema, value)?;
        let config: ToolConfig = serde_json::from_value(value.clone())
            .map_err(|_| crate::composition("invalid connected HTTP tool"))?;
        config.contract.validate()?;
        config.input.validate()?;
        let Some(ModuleInstance::Resource(resource)) = dependencies.get("connection") else {
            return Err(crate::composition(
                "HTTP tool requires its connection resource",
            ));
        };
        let resource = resource
            .get::<HttpResource>()
            .ok_or_else(|| crate::composition("HTTP connection resource has another type"))?;
        let endpoint = join_endpoint(&resource.base, &config.path)?;
        if !resource.config.methods.contains(&config.method)
            || config
                .credential_ref
                .as_ref()
                .is_some_and(|r| !resource.config.credential_refs.contains(r))
        {
            return Err(crate::composition(
                "HTTP method or credential reference is not admitted by its resource",
            ));
        }
        let contract = config.contract.clone();
        Ok(ModuleInstance::ToolPack(crate::catalog(
            &contract,
            Arc::new(ConnectedDispatch::new(resource, config, endpoint)),
        )?))
    }
}
struct ConnectedDispatch {
    resource: Arc<HttpResource>,
    config: ToolConfig,
    endpoint: reqwest::Url,
    bound: tokio::sync::OnceCell<Arc<HttpDispatch>>,
}
impl ConnectedDispatch {
    fn new(resource: Arc<HttpResource>, config: ToolConfig, endpoint: reqwest::Url) -> Self {
        Self {
            resource,
            config,
            endpoint,
            bound: Default::default(),
        }
    }

    async fn dispatch(&self) -> Result<Arc<HttpDispatch>, ToolError> {
        self.bound
            .get_or_try_init(|| async {
                let connection = self.resource.client().await?;
                Ok(Arc::new(HttpDispatch::new(
                    connection,
                    self.config.contract.clone(),
                    self.endpoint.clone(),
                    self.config.method.clone(),
                    self.config.input.clone(),
                    self.config.credential_ref.clone(),
                )))
            })
            .await
            .cloned()
    }
}
#[async_trait::async_trait]
impl ToolDispatch for ConnectedDispatch {
    fn approval_effect(&self) -> nofy_tool::runtime::dispatch::ApprovalEffect {
        if matches!(
            self.config.contract.effect,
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
        context: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        let cancel = context
            .get::<nofy_tool::runtime::Cancellation>()
            .map(|c| c.0.clone())
            .unwrap_or_default();
        let attempt = RemoteAttempt::default();
        let operation = async {
            let dispatch = self.dispatch().await?;
            dispatch.execute(id, args, &context, &attempt).await
        };
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(crate::tool_error("cancelled", "HTTP tool cancelled")),
            result = tokio::time::timeout(Duration::from_millis(self.config.contract.timeout_ms), operation) => {
                result.unwrap_or_else(|_| Err(crate::tool_error("timeout", "HTTP tool timed out")))
            }
        };
        nofy_tool::runtime::terminal_only(attempt.classify(
            self.approval_effect() == nofy_tool::runtime::dispatch::ApprovalEffect::ReadOnly,
            result,
        ))
    }
}
