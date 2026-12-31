use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Validate an explicitly supplied local JSON schema without resolving remote
/// references or accessing host files.
pub fn validate_json_schema(schema: &Value) -> Result<(), crate::Error> {
    crate::schema::compiled(schema).map(|_| ())
}
pub fn validate_json_value(schema: &Value, value: &Value) -> Result<(), crate::Error> {
    crate::schema::compiled(schema)?
        .validate(value)
        .map_err(|e| crate::Error::Composition(format!("JSON value {}: {e}", e.instance_path())))
}

/// Validate a JSON value against a local schema, returning up to 8 structured
/// `(instance_path, message)` violations so callers can feed exact field errors
/// back to models.
pub fn validate_json_value_detailed(
    schema: &Value,
    value: &Value,
) -> Result<Result<(), Vec<(String, String)>>, crate::Error> {
    crate::schema::validate_with_details(schema, value)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolArgumentCoercion {
    #[default]
    Strict,
    Safe,
}

impl ToolArgumentCoercion {
    pub fn is_default(&self) -> bool {
        *self == Self::Strict
    }
}

/// Application-supplied settings. No environment reads or implicit home paths.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Optional explicit bound; None leaves progress decisions to the Agent.
    pub max_steps: Option<usize>,
    pub model: Value,
    #[serde(skip_serializing_if = "InputDelivery::is_default")]
    pub input_delivery: InputDelivery,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_identity: Option<crate::IdentityScheme>,
    #[serde(default, skip_serializing_if = "ToolArgumentCoercion::is_default")]
    pub tool_argument_coercion: ToolArgumentCoercion,
    /// An Agent may turn a fully settled, local-only length discard into a
    /// fresh semantic decision. Legacy definitions retain terminal behavior.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub recover_confirmed_length: bool,
    /// Existing static tools eligible for model-free attached execution.
    /// This does not grant a tool or bypass its ordinary admission policy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attached_tool_programs: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            max_steps: None,
            model: Value::Object(Default::default()),
            input_delivery: InputDelivery::default(),
            scope_identity: None,
            tool_argument_coercion: ToolArgumentCoercion::default(),
            recover_confirmed_length: false,
            attached_tool_programs: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMode {
    #[default]
    All,
    OneAtATime,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct InputDelivery {
    pub steering: DeliveryMode,
    pub follow_up: DeliveryMode,
    /// Keep a completed model turn receptive while its owned children run.
    /// Agent reports are delivered only at a settled completion boundary.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub duplex: bool,
}
impl InputDelivery {
    pub fn is_default(&self) -> bool {
        self.steering == DeliveryMode::All && self.follow_up == DeliveryMode::All && !self.duplex
    }
}

impl Settings {
    pub fn from_value(value: Value) -> Result<Self, crate::Error> {
        let settings: Self =
            serde_json::from_value(value).map_err(|e| crate::Error::Composition(e.to_string()))?;
        if settings.max_steps == Some(0) {
            return Err(crate::Error::Composition(
                "max_steps must be positive".into(),
            ));
        }
        Ok(settings)
    }
}

/// A caller-selected source; implementations may read files or remote values,
/// but the runtime never discovers or installs one implicitly.
#[async_trait::async_trait]
pub trait SettingsSource: Send + Sync {
    async fn load(&self, context: &crate::RunContext) -> Result<Value, crate::Error>;
}

pub struct StaticSettings(pub Value);
#[async_trait::async_trait]
impl SettingsSource for StaticSettings {
    async fn load(&self, _: &crate::RunContext) -> Result<Value, crate::Error> {
        Ok(self.0.clone())
    }
}

/// Ordered settings layers. Later values override earlier ones; objects merge
/// recursively, arrays/scalars/null replace. A source error aborts resolution.
/// Resolve before compile so component construction itself remains free of IO.
#[derive(Default)]
pub struct SettingsResolver {
    sources: Vec<std::sync::Arc<dyn SettingsSource>>,
}
impl SettingsResolver {
    pub fn new(sources: Vec<std::sync::Arc<dyn SettingsSource>>) -> Self {
        Self { sources }
    }
    pub async fn resolve(&self, context: &crate::RunContext) -> Result<Settings, crate::Error> {
        fn overlay(base: &mut Value, next: Value) {
            match (base, next) {
                (Value::Object(base), Value::Object(next)) => {
                    for (key, value) in next {
                        overlay(base.entry(key).or_insert(Value::Null), value);
                    }
                }
                (base, next) => *base = next,
            }
        }
        let mut values = Value::Object(Default::default());
        for source in &self.sources {
            let layer = source.load(context).await?;
            if !layer.is_object() {
                return Err(crate::Error::Composition(
                    "settings source must return an object".into(),
                ));
            }
            overlay(&mut values, layer);
        }
        Settings::from_value(values)
    }
}
