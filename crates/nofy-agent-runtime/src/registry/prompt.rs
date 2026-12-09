use super::*;

/// Literal system text; never interprets template braces.
pub struct StaticPromptFactory;

impl ModuleFactory for StaticPromptFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            factory: "prompt.static".into(),
            revision: "1".into(),
            kind: ModuleKind::Prompt,
            config_schema: serde_json::json!({"type":"object","required":["text"],"additionalProperties":false,"properties":{"text":{"type":"string"}}}),
            input_schema: None,
            output_schema: Some(serde_json::json!({"type":"string"})),
            required_capabilities: BTreeSet::new(),
            dependencies: BTreeMap::new(),
        }
    }
    fn build(
        &self,
        config: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, Error> {
        let text = config["text"]
            .as_str()
            .ok_or_else(|| Error::Composition("prompt text must be a string".into()))?;
        Ok(ModuleInstance::Prompt(Arc::new(crate::StaticPrompt(
            text.into(),
        ))))
    }
}
