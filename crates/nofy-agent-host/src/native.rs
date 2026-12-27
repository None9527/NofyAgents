use crate::Result;
use nofy_agent_runtime::credentials::CredentialProvider;
use nofy_agent_runtime::{
    hooks::{EventCatalog, HookFactory},
    policy::{OnToolsFactory, ToolAllowListFactory},
    recipe::{
        LiteralStageFactory, RecipeFactory,
        policies::{LengthStageFactory, RepeatStageFactory},
        tasks::TodoStageFactory,
    },
    registry::{ModuleFactory, ModuleRegistry, StaticPromptFactory},
};
use std::sync::Arc;
pub(crate) struct ApprovalFactory(pub nofy_agent_runtime::runtime_contract::RuntimeHandle);
impl ModuleFactory for ApprovalFactory {
    fn descriptor(&self) -> nofy_agent_runtime::registry::ModuleDescriptor {
        nofy_agent_runtime::registry::ModuleDescriptor {
            factory: "policy.approval".into(),
            revision: "1".into(),
            kind: nofy_agent_runtime::registry::ModuleKind::Policy,
            config_schema: serde_json::json!({"type":"object","additionalProperties":false}),
            input_schema: None,
            output_schema: None,
            required_capabilities: Default::default(),
            dependencies: Default::default(),
        }
    }
    fn build(
        &self,
        _: &serde_json::Value,
        _: &std::collections::BTreeMap<String, nofy_agent_runtime::registry::ModuleInstance>,
    ) -> std::result::Result<nofy_agent_runtime::registry::ModuleInstance, nofy_agent_runtime::Error>
    {
        Ok(nofy_agent_runtime::registry::ModuleInstance::Policy(
            Arc::new(nofy_agent_runtime::supervisor::DurableApprovalPolicy::new(
                self.0.clone(),
            )),
        ))
    }
}

/// The installed engine set is stable. New protocol resources and module
/// definitions are loaded from the same document handled by the API.
pub fn registry(credentials: Arc<dyn CredentialProvider>) -> Result<ModuleRegistry> {
    registry_with_generation_routes(credentials, Vec::new())
}

/// Only the trusted deployment may grant a non-official native route pure
/// generation semantics. System/Release manifests cannot install this grant.
pub fn registry_with_generation_routes(
    credentials: Arc<dyn CredentialProvider>,
    grants: Vec<nofy_agent_executors::models::declarative::TrustedGenerationRoute>,
) -> Result<ModuleRegistry> {
    let generation_policy =
        nofy_agent_executors::models::declarative::GenerationRoutePolicy::with_trusted_routes(
            grants,
        )?;
    let mut registry = ModuleRegistry::default();
    let http = nofy_agent_executors::declarative::HttpResourceFactory::new(
        credentials.identity(),
        Arc::new(HttpCredentials(credentials.clone())),
    )?;
    let factories: Vec<Arc<dyn ModuleFactory>> = vec![
        Arc::new(StaticPromptFactory),
        Arc::new(nofy_agent_runtime::tools::compose::ComposeFactory),
        Arc::new(nofy_agent_runtime::session_policy::RulesFactory),
        Arc::new(nofy_agent_modules::rules::RulesFactory),
        Arc::new(nofy_agent_modules::resource_status::ResourceStatusFactory),
        Arc::new(nofy_agent_modules::context_evidence::ContextEvidenceFactory),
        Arc::new(nofy_agent_modules::media_view::ImageRegionFactory),
        Arc::new(nofy_agent_runtime::task_evidence::TaskEvidenceBindingFactory),
        Arc::new(nofy_agent_modules::task_experience::TaskExperienceFactory),
        Arc::new(nofy_agent_modules::skills::SkillsFactory::context()),
        Arc::new(nofy_agent_modules::dynamic_assembly::DynamicAssemblyFactory),
        Arc::new(
            nofy_agent_modules::skills::SkillsFactory::tools()
                .with_substitution_limits(skill_substitution_limits()),
        ),
        Arc::new(nofy_agent_modules::bindings::DeclaredCwdFactory),
        Arc::new(nofy_agent_runtime::model_journal::ModelJournalFactory),
        Arc::new(
            nofy_agent_executors::models::declarative::ConnectionFactory::new(credentials.clone())?,
        ),
        Arc::new(
            nofy_agent_executors::models::declarative::ConnectionFactory::resilient(
                credentials.clone(),
            )?
            .with_generation_policy(generation_policy),
        ),
        Arc::new(nofy_agent_executors::models::declarative::ProgrammedModelFactory::default()),
        Arc::new(nofy_agent_runtime::model::image_fallback::ImageFallbackFactory),
        Arc::new(nofy_agent_runtime::model::image_fallback::ContextFallbackFactory),
        Arc::new(nofy_agent_runtime::model::supply::FallbackModelFactory),
        Arc::new(nofy_agent_runtime::model::supply::RouterModelFactory),
        Arc::new(http),
        Arc::new(nofy_agent_executors::declarative::ConnectedHttpToolFactory),
        Arc::new(nofy_agent_executors::declarative::HttpToolSourceFactory),
        Arc::new(nofy_agent_executors::mcp::HttpResourceFactory::new(
            credentials.identity(),
            Arc::new(HttpCredentials(credentials.clone())),
        )?),
        Arc::new(nofy_agent_executors::mcp::ToolSourceFactory),
        Arc::new(nofy_agent_executors::hooks::ExecutorHookFactory),
        Arc::new(nofy_agent_runtime::workflow::declarative::WorkflowResourceFactory),
        Arc::new(nofy_agent_runtime::workflow::declarative::ConnectedWorkflowToolFactory),
        Arc::new(nofy_agent_runtime::workflow::declarative::ConnectedWorkflowHookFactory),
        Arc::new(HookFactory::new(EventCatalog::runtime())),
        Arc::new(nofy_agent_runtime::event_program::declarative::EventProducerFactory),
        Arc::new(nofy_agent_runtime::event_program::declarative::OwnedHookFactory),
        Arc::new(ToolAllowListFactory),
        Arc::new(nofy_agent_runtime::policy::ToolRulesFactory),
        Arc::new(nofy_agent_runtime::tasks::declarative::MessagesToolFactory),
        Arc::new(OnToolsFactory),
        Arc::new(RecipeFactory),
        Arc::new(LiteralStageFactory),
        Arc::new(LengthStageFactory),
        Arc::new(RepeatStageFactory),
        Arc::new(TodoStageFactory),
    ];
    for factory in factories {
        registry.register_factory(factory)?;
    }
    Ok(registry)
}
pub(crate) fn skill_substitution_limits() -> nofy_agent_modules::skills::SubstitutionLimits {
    nofy_agent_modules::skills::SubstitutionLimits {
        max_input_bytes: 1024 * 1024,
        max_output_bytes: 1024 * 1024,
        max_work_bytes: 64 * 1024 * 1024,
    }
}
struct HttpCredentials(Arc<dyn CredentialProvider>);
#[async_trait::async_trait]
impl nofy_agent_executors::resources::CredentialProvider for HttpCredentials {
    async fn resolve(
        &self,
        reference: &str,
        _: &nofy_tool::runtime::ToolCallContext,
    ) -> std::result::Result<String, nofy_tool::runtime::ToolError> {
        self.0
            .resolve(reference)
            .await
            .map_err(|_| {
                nofy_tool::runtime::ToolError::custom(
                    "credential_unavailable",
                    "HTTP credential resolution failed",
                )
            })?
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| {
                nofy_tool::runtime::ToolError::custom(
                    "credential_unavailable",
                    format!("HTTP credential reference unavailable: {reference}"),
                )
            })
    }
}
