//! Pure reusable policies plugged into actual recipe boundaries. The original
//! coding host keeps calling the same canonical helpers.
use super::*;
use crate::coding::{length::*, stationarity::*};
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RepeatConfig {
    pub problematic_tools: BTreeSet<String>,
    pub true_noop_tools: BTreeSet<String>,
    pub command_argument: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_consecutive_malformed: Option<u32>,
}
impl Default for RepeatConfig {
    fn default() -> Self {
        Self {
            problematic_tools: Default::default(),
            true_noop_tools: Default::default(),
            command_argument: "command".into(),
            max_consecutive_malformed: None,
        }
    }
}
pub struct RepeatStage {
    config: RepeatConfig,
}
impl RepeatStage {
    pub fn new(config: RepeatConfig) -> Result<Self, Error> {
        if config.command_argument.is_empty()
            || config.command_argument.len() > 128
            || config.problematic_tools.len() > 1024
            || config.true_noop_tools.len() > 1024
            || config
                .max_consecutive_malformed
                .is_some_and(|limit| limit > 64)
        {
            return Err(Error::Composition(
                "repeat policy configuration exceeds limits".into(),
            ));
        }
        let names = config
            .problematic_tools
            .iter()
            .chain(&config.true_noop_tools);
        if names.clone().map(String::len).sum::<usize>() > 65536 {
            return Err(Error::Composition(
                "repeat tool classifications exceed 64 KiB".into(),
            ));
        }
        for name in names {
            nofy_tool::protocol::ToolId::new(name)
                .map_err(|e| Error::Composition(e.to_string()))?;
        }
        Ok(Self { config })
    }
}
fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), canonical(value)))
                .collect::<BTreeMap<_, _>>()
                .into_iter()
                .collect(),
        ),
        Value::Array(values) => Value::Array(values.iter().map(canonical).collect()),
        value => value.clone(),
    }
}
impl AgentStage for RepeatStage {
    fn supports(&self, boundary: Boundary) -> bool {
        boundary == Boundary::AfterTool
    }
    fn evaluate(&self, input: &StageInput<'_>, context: &RunContext) -> Result<StageEffect, Error> {
        let call = input.call.ok_or_else(|| {
            Error::Composition("repeat policy needs an actual tool result".into())
        })?;
        let result = input.result.ok_or_else(|| {
            Error::Composition("repeat policy needs an actual tool result".into())
        })?;
        let (name, args) = if call.name == "use_tool" {
            match (
                call.arguments.get("tool_name").and_then(Value::as_str),
                call.arguments.get("tool_input"),
            ) {
                (Some(name), Some(args)) => (name, args),
                _ => (call.name.as_str(), &call.arguments),
            }
        } else {
            (call.name.as_str(), &call.arguments)
        };
        let mut signature = format!(
            "{:x}",
            Sha256::digest(
                serde_json::to_vec(&(name, canonical(args)))
                    .map_err(|e| Error::Composition(e.to_string()))?
            )
        );
        let observed = context.capabilities.get::<ObservedReadOnlyResult>();
        let live_wait = !result.is_error
            && !self.config.problematic_tools.contains(name)
            && !self.config.true_noop_tools.contains(name)
            && observed
                .as_ref()
                .is_some_and(|observation| observation.live_wait);
        if !result.is_error && !self.config.problematic_tools.contains(name) && observed.is_some() {
            // Successful read-only observations may produce new evidence
            // even with identical arguments. Hash the actual value, not
            // its transport wrapper or duplicated model-visible projection.
            let value = observed_tool_value(&result.content);
            struct DigestWriter(Sha256);
            impl std::io::Write for DigestWriter {
                fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                    self.0.update(bytes);
                    Ok(bytes.len())
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }
            let mut writer = DigestWriter(Sha256::new());
            serde_json::to_writer(&mut writer, value)
                .map_err(|e| Error::Composition(e.to_string()))?;
            use std::fmt::Write as _;
            write!(&mut signature, ":{:x}", writer.0.finalize())
                .map_err(|e| Error::Composition(e.to_string()))?;
        }
        let mut run: IdenticalToolCallRun = if input.data.is_null() {
            Default::default()
        } else {
            serde_json::from_value(input.data.clone())
                .map_err(|e| Error::Checkpoint(e.to_string()))?
        };
        let noop = !result.is_error
            && self.config.true_noop_tools.contains(name)
            && args
                .get(&self.config.command_argument)
                .and_then(Value::as_str)
                .is_some_and(|command| command.trim() == "true");
        let malformed = result.is_error
            && match result.content.get("phase").and_then(Value::as_str) {
                Some("parse" | "validation") => {
                    result.content.get("kind").and_then(Value::as_str) == Some("invalid_arguments")
                }
                Some(_) => false,
                None if result.content.get("kind").is_some() => false,
                // Read historical v1 messages with no typed phase/kind.
                None => result
                    .content
                    .get("error")
                    .and_then(Value::as_str)
                    .is_some_and(|text| {
                        text.starts_with("malformed tool arguments")
                            || text.starts_with("invalid tool arguments")
                    }),
            };
        let malformed_count = run.observe_malformed(malformed);
        run.observe(
            &signature,
            name,
            result.is_error || self.config.problematic_tools.contains(name),
            noop,
        );
        let action = if let Some(limit) = self.config.max_consecutive_malformed
            && limit > 0
            && malformed_count >= limit
        {
            StageAction::Stalled {
                reason: format!(
                    "consecutive malformed tool calls: {name} ({malformed_count} attempts)"
                ),
                cause: RecipeStallCause::MalformedToolArguments {
                    tool: name.into(),
                    attempts: malformed_count,
                },
            }
        } else if run.run_len >= run.hard_stop_threshold() && !live_wait {
            StageAction::Stalled {
                reason: format!(
                    "repeated identical tool call without new observations: {name} ({} executions)",
                    run.run_len
                ),
                cause: RecipeStallCause::RepeatedAction {
                    tool: name.into(),
                    attempts: run.run_len,
                },
            }
        } else if run.take_nudge() {
            StageAction::Feedback {
                content: if live_wait {
                    format!(
                        "Tool {name} is waiting on live work; it has observed the same state {} times. Continue independent work if available, or wait efficiently for settlement.",
                        run.run_len
                    )
                } else {
                    format!(
                        "Tool {name} has repeated the same action {} times. Use the result to change your approach instead of repeating it.",
                        run.run_len
                    )
                },
            }
        } else {
            StageAction::Next
        };
        Ok(StageEffect {
            data: Some(serde_json::to_value(run).map_err(|e| Error::Checkpoint(e.to_string()))?),
            action,
        })
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LengthConfig {
    pub max_continues: u32,
    pub max_accumulated_bytes: u32,
}
impl Default for LengthConfig {
    fn default() -> Self {
        Self {
            max_continues: 2,
            max_accumulated_bytes: 1_048_576,
        }
    }
}
pub struct LengthStage {
    config: LengthConfig,
}
impl LengthStage {
    pub fn new(config: LengthConfig) -> Result<Self, Error> {
        if config.max_continues > 16 || !(1..=1_048_576).contains(&config.max_accumulated_bytes) {
            return Err(Error::Composition(
                "invalid length continuation limits".into(),
            ));
        }
        Ok(Self { config })
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LengthState {
    salvage: LengthSalvage,
    active: bool,
}
impl AgentStage for LengthStage {
    fn supports(&self, boundary: Boundary) -> bool {
        boundary == Boundary::BeforeStop
    }
    fn evaluate(&self, input: &StageInput<'_>, _: &RunContext) -> Result<StageEffect, Error> {
        if input.state.completion_info.refusal.is_some()
            || input.state.completion_info.structured_output.is_some()
        {
            return Ok(StageEffect::default());
        }
        let mut state: LengthState = if input.data.is_null() {
            LengthState {
                salvage: LengthSalvage::new(Some(self.config.max_continues)),
                active: false,
            }
        } else {
            serde_json::from_value(input.data.clone())
                .map_err(|e| Error::Checkpoint(e.to_string()))?
        };
        let length = input.state.completion_info.is_length_stop();
        let action = if length {
            match state.salvage.on_length_stop() {
                SalvageStep::Continue { inject_reminder } => {
                    state.active = true;
                    StageAction::ContinueText {
                        feedback: inject_reminder.then(|| LENGTH_CONTINUE_REMINDER_BODY.into()),
                        max_bytes: self.config.max_accumulated_bytes,
                    }
                }
                SalvageStep::Exhaust | SalvageStep::None if state.active => {
                    state.active = false;
                    StageAction::CompleteText {
                        max_bytes: self.config.max_accumulated_bytes,
                    }
                }
                _ => StageAction::Next,
            }
        } else if state.active {
            state.active = false;
            state.salvage = LengthSalvage::new(Some(self.config.max_continues));
            StageAction::CompleteText {
                max_bytes: self.config.max_accumulated_bytes,
            }
        } else {
            StageAction::Next
        };
        Ok(StageEffect {
            data: Some(serde_json::to_value(state).map_err(|e| Error::Checkpoint(e.to_string()))?),
            action,
        })
    }
}
pub struct RepeatStageFactory;
pub struct LengthStageFactory;
fn descriptor(factory: &str, schema: Value) -> ModuleDescriptor {
    ModuleDescriptor {
        factory: factory.into(),
        revision: "1".into(),
        kind: ModuleKind::Stage,
        config_schema: schema,
        input_schema: None,
        output_schema: None,
        dependencies: Default::default(),
        required_capabilities: Default::default(),
    }
}
impl ModuleFactory for RepeatStageFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        descriptor(
            "stage.repeat",
            json!({"type":"object","additionalProperties":false,"properties":{
        "problematic_tools":{"type":"array","maxItems":1024,"uniqueItems":true,"items":{"type":"string","minLength":1}},
        "true_noop_tools":{"type":"array","maxItems":1024,"uniqueItems":true,"items":{"type":"string","minLength":1}},
        "command_argument":{"type":"string","minLength":1,"maxLength":128},
        "max_consecutive_malformed":{"type":"integer","minimum":0,"maximum":64}}}),
        )
    }
    fn build(
        &self,
        config: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, Error> {
        crate::settings::validate_json_value(&self.descriptor().config_schema, config)?;
        Ok(ModuleInstance::Stage(Arc::new(RepeatStage::new(
            serde_json::from_value(config.clone())
                .map_err(|e| Error::Composition(e.to_string()))?,
        )?)))
    }
}
impl ModuleFactory for LengthStageFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        descriptor(
            "stage.length",
            json!({"type":"object","additionalProperties":false,"properties":{
        "max_continues":{"type":"integer","minimum":0,"maximum":16},"max_accumulated_bytes":{"type":"integer","minimum":1,"maximum":1048576}}}),
        )
    }
    fn build(
        &self,
        config: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, Error> {
        crate::settings::validate_json_value(&self.descriptor().config_schema, config)?;
        Ok(ModuleInstance::Stage(Arc::new(LengthStage::new(
            serde_json::from_value(config.clone())
                .map_err(|e| Error::Composition(e.to_string()))?,
        )?)))
    }
}
