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
    #[cfg(all(test, target_os = "linux", target_env = "gnu"))]
    c11_factory_snapshot("before_factory_construction");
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
    #[cfg(all(test, target_os = "linux", target_env = "gnu"))]
    c11_factory_snapshot("factories_constructed");
    for factory in factories {
        #[cfg(all(test, target_os = "linux", target_env = "gnu"))]
        let diagnostic_id =
            std::env::var_os("NOFY_C11_FACTORY_PROFILE").map(|_| factory.descriptor().factory);
        registry.register_factory(factory)?;
        #[cfg(all(test, target_os = "linux", target_env = "gnu"))]
        if let Some(id) = diagnostic_id {
            c11_factory_snapshot(&id);
        }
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

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
fn c11_factory_snapshot(label: &str) {
    if std::env::var_os("NOFY_C11_FACTORY_PROFILE").is_none() {
        return;
    }
    // SAFETY: glibc's allocator counters are thread-safe diagnostics.
    let heap = unsafe { libc::mallinfo2() };
    println!(
        "c11_factory {}",
        serde_json::json!({"stage":label,"allocated":heap.uordblks,"mapped":heap.hblkhd})
    );
}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
#[test]
#[ignore = "explicit native factory startup allocation attribution"]
fn c11_native_factory_registration_profile() {
    assert!(std::env::var_os("NOFY_C11_FACTORY_PROFILE").is_some());
    let credentials = Arc::new(
        nofy_agent_runtime::credentials::EnvironmentCredentials::new(
            "c11-factory",
            "NOFY_C11_FACTORY_FIXTURE_",
        )
        .unwrap(),
    );
    let registry = registry(credentials).unwrap();
    c11_factory_snapshot("registry_ready");
    assert!(!registry.descriptors().is_empty());
    drop(registry);
    c11_factory_snapshot("registry_dropped");

    // Diagnostic only: replace cache keys through ordinary registration.
    // This does not alter the configured cache size or production policy.
    struct Probe(usize);
    impl ModuleFactory for Probe {
        fn descriptor(&self) -> nofy_agent_runtime::registry::ModuleDescriptor {
            nofy_agent_runtime::registry::ModuleDescriptor {
                factory: format!("c11.probe.{}", self.0),
                revision: "1".into(),
                kind: nofy_agent_runtime::registry::ModuleKind::Prompt,
                config_schema: serde_json::json!({
                    "type":"object","properties":{"n":{"type":"integer","minimum":self.0}},
                    "required":["n"],"additionalProperties":false
                }),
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
        ) -> std::result::Result<
            nofy_agent_runtime::registry::ModuleInstance,
            nofy_agent_runtime::Error,
        > {
            Err(nofy_agent_runtime::Error::Composition(
                "diagnostic never builds a module".into(),
            ))
        }
    }
    let mut lightweight = ModuleRegistry::default();
    for i in 0..40 {
        lightweight.register_factory(Arc::new(Probe(i))).unwrap();
        if matches!(i + 1, 8 | 16 | 32 | 40) {
            c11_factory_snapshot(&format!("lightweight_registrations_{}", i + 1));
        }
    }
    drop(lightweight);
    c11_factory_snapshot("after_cache_rotation");
}
