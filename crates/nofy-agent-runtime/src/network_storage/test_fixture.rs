use super::*;
use crate::{
    Model, ModelRequest, ModelResponse, RunContext, StaticPrompt,
    registry::{InstanceFactory, ModuleDefinition, ModuleInstance, ModuleRef, ModuleRegistry},
};
use std::sync::Arc;
struct Never;
#[async_trait::async_trait]
impl Model for Never {
    async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
        Err(invalid("native contract must never dispatch"))
    }
}
pub(super) fn compiled_program() -> crate::program::CompiledProgram {
    program_with_model(Arc::new(Never))
}
pub(super) fn program_with_model(model: Arc<dyn Model>) -> crate::program::CompiledProgram {
    let mut registry = ModuleRegistry::default();
    registry
        .register_factory(Arc::new(InstanceFactory::new(
            "retention.model",
            "1",
            ModuleInstance::Model(model),
        )))
        .unwrap();
    registry
        .register_factory(Arc::new(InstanceFactory::new(
            "retention.prompt",
            "1",
            ModuleInstance::Prompt(Arc::new(StaticPrompt("act".into()))),
        )))
        .unwrap();
    for (id, factory) in [("model", "retention.model"), ("prompt", "retention.prompt")] {
        registry
            .define(ModuleDefinition {
                reference: ModuleRef::new(id, "1"),
                factory: factory.into(),
                config: serde_json::json!({}),
                dependencies: Default::default(),
            })
            .unwrap();
    }
    let definition = serde_json::from_value(serde_json::json!({
        "name": "retention-test-agent",
        "model": {"id": "model", "version": "1"},
        "prompt": {"id": "prompt", "version": "1"},
    }))
    .unwrap();
    crate::program::CompiledProgram::for_agent(
        &crate::compile::compile_agent(definition, &registry).unwrap(),
    )
    .unwrap()
}
