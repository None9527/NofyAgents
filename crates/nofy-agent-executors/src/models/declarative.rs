//! One protocol resource, one explicit connection resource, one model binding.
mod schema;
mod source;
pub use crate::models::{
    connection::{Config as ConnectionConfig, EndpointLimits, HeaderCredential, Tls},
    generation_effect::{GenerationRoutePolicy, TrustedGenerationRoute},
    native::NativeCodec,
    program::{Limits as ProtocolLimits, Protocol},
};
use crate::models::{
    connection::{Connection, Lifecycle},
    driver::ProgrammedModel,
    execution::{Binding, Executor, Trusted},
    invalid,
};
use nofy_agent_runtime::{
    Error, credentials::CredentialProvider, registry::*, system::content_digest,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::Semaphore;

fn descriptor(
    factory: &str,
    kind: ModuleKind,
    schema: Value,
    dependencies: BTreeMap<String, ModuleKind>,
) -> ModuleDescriptor {
    ModuleDescriptor {
        factory: factory.into(),
        revision: "artifact-json-protocol-v2".into(),
        kind,
        config_schema: schema,
        input_schema: None,
        output_schema: None,
        required_capabilities: Default::default(),
        dependencies,
    }
}
pub struct ProtocolFactory {
    executor: Arc<dyn Executor>,
}
impl ProtocolFactory {
    pub fn new(executor: Arc<dyn Executor>) -> Self {
        Self { executor }
    }
    /// Explicit SDK opt-in; resident hosts must provide an isolated executor.
    pub fn trusted() -> Self {
        Self::new(Arc::new(Trusted))
    }
}
impl ModuleFactory for ProtocolFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        descriptor(
            "resource.model_protocol",
            ModuleKind::Resource,
            schema::protocol(),
            BTreeMap::new(),
        )
    }
    fn config_dependencies(&self, config: &Value) -> Result<BTreeMap<String, ModuleKind>, Error> {
        let declaration: source::Declaration = serde_json::from_value(config.clone())
            .map_err(|_| invalid("invalid model protocol declaration"))?;
        Ok(declaration.dependencies())
    }
    fn build(
        &self,
        config: &Value,
        dependencies: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, Error> {
        if matches!(
            config["native_codec"].as_str(),
            Some("chat_completions_v1" | "responses_v1" | "messages_v1" | "messages_v2")
        ) {
            return Err(crate::models::native::retired_error());
        }
        nofy_agent_runtime::settings::validate_json_value(
            &self.descriptor().config_schema,
            config,
        )?;
        let declaration: source::Declaration = serde_json::from_value(config.clone())
            .map_err(|_| invalid("invalid model protocol declaration"))?;
        let program = declaration.resolve(dependencies)?;
        program.validate()?;
        Ok(ModuleInstance::Resource(Arc::new(ResourceHandle::new(
            format!("model-protocol-v1:{}", content_digest(&program)?),
            Arc::new(Binding {
                program: Arc::new(program),
                executor: self.executor.clone(),
            }),
        )?)))
    }
}
pub struct ConnectionFactory {
    credentials: Arc<dyn CredentialProvider>,
    resilient: bool,
    generation_policy: GenerationRoutePolicy,
}
impl ConnectionFactory {
    pub fn new(credentials: Arc<dyn CredentialProvider>) -> Result<Self, Error> {
        if credentials.identity().trim().is_empty() || credentials.identity().len() > 4096 {
            return Err(invalid("invalid model credential authority"));
        }
        Ok(Self {
            credentials,
            resilient: false,
            generation_policy: Default::default(),
        })
    }
    /// Deployment-owned trust, never loaded from the connection declaration.
    pub fn with_generation_policy(mut self, policy: GenerationRoutePolicy) -> Self {
        self.generation_policy = policy;
        self
    }
    /// New long-lived model connection; frozen V1 declarations still use new().
    pub fn resilient(credentials: Arc<dyn CredentialProvider>) -> Result<Self, Error> {
        let mut factory = Self::new(credentials)?;
        factory.resilient = true;
        Ok(factory)
    }
}
impl ModuleFactory for ConnectionFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        descriptor(
            if self.resilient {
                "resource.model_connection_v2"
            } else {
                "resource.model_connection"
            },
            ModuleKind::Resource,
            schema::connection(self.resilient),
            BTreeMap::new(),
        )
    }
    fn build(
        &self,
        config: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, Error> {
        nofy_agent_runtime::settings::validate_json_value(
            &self.descriptor().config_schema,
            config,
        )?;
        let mut legacy = config.clone();
        if self.resilient {
            let properties = legacy
                .as_object_mut()
                .ok_or_else(|| invalid("invalid model connection declaration"))?;
            for key in [
                "connect_timeout_ms",
                "headers_timeout_ms",
                "first_body_timeout_ms",
            ] {
                properties.remove(key);
            }
        }
        let decoded: ConnectionConfig = serde_json::from_value(legacy)
            .map_err(|_| invalid("invalid model connection declaration"))?;
        let mut connection = if self.resilient {
            let lifecycle = Lifecycle::resilient(config);
            Connection::with_lifecycle(decoded, self.credentials.clone(), lifecycle, true)?
        } else {
            Connection::new(decoded, self.credentials.clone())?
        };
        if self.resilient {
            connection.generation_policy = self.generation_policy.clone();
        }
        let identity = if self.resilient {
            content_digest(&(
                &connection.config,
                connection.lifecycle,
                self.credentials.identity(),
            ))?
        } else {
            content_digest(&(&connection.config, self.credentials.identity()))?
        };
        let version = if self.resilient { "v2" } else { "v1" };
        Ok(ModuleInstance::Resource(Arc::new(ResourceHandle::new(
            format!("model-connection-{version}:{identity}"),
            Arc::new(connection),
        )?)))
    }
}
pub struct ProgrammedModelFactory {
    workers: Arc<Semaphore>,
}
impl Default for ProgrammedModelFactory {
    fn default() -> Self {
        Self {
            workers: Arc::new(Semaphore::new(32)),
        }
    }
}
impl ModuleFactory for ProgrammedModelFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        descriptor(
            "model.programmed",
            ModuleKind::Model,
            json!({"type":"object","additionalProperties":false,"required":["model"],
            "properties":{"model":{"type":"string","minLength":1,"maxLength":256}}}),
            BTreeMap::from([
                ("protocol".into(), ModuleKind::Resource),
                ("connection".into(), ModuleKind::Resource),
            ]),
        )
    }
    fn build(
        &self,
        config: &Value,
        dependencies: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, Error> {
        nofy_agent_runtime::settings::validate_json_value(
            &self.descriptor().config_schema,
            config,
        )?;
        let resource = |name: &str| match dependencies.get(name) {
            Some(ModuleInstance::Resource(resource)) => Ok(resource),
            _ => Err(invalid(format!(
                "model.programmed requires {name} resource"
            ))),
        };
        let program = resource("protocol")?
            .get::<Binding>()
            .ok_or_else(|| invalid("model protocol resource has another type"))?;
        let connection = resource("connection")?
            .get::<Connection>()
            .ok_or_else(|| invalid("model connection resource has another type"))?;
        let model = config["model"]
            .as_str()
            .ok_or_else(|| invalid("model name is missing"))?
            .to_owned();
        if !connection.config.models.contains(&model) {
            return Err(invalid("model is not admitted by its connection"));
        }
        Ok(ModuleInstance::Model(Arc::new(ProgrammedModel {
            program,
            connection,
            model,
            workers: self.workers.clone(),
        })))
    }
}
