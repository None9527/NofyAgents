//! Runtime tool description metadata.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ToolDescription {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

impl ToolDescription {
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            namespace: None,
            title: None,
            description: description.into(),
            arguments_schema: None,
            kind: None,
        }
    }

    pub fn arguments_schema(&self) -> Option<&Value> {
        self.arguments_schema.as_ref()
    }
}

impl fmt::Display for ToolDescription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(ns) = &self.namespace {
            write!(f, "{ns}.{}", self.name)?;
        } else {
            f.write_str(&self.name)?;
        }
        if !self.description.is_empty() {
            write!(f, " — {}", self.description)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn description_display_and_roundtrip() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": { "q": { "type": "string" } },
            "required": ["q"]
        });
        let mut desc = ToolDescription::new("lookup", "Look up an item");
        assert_eq!(desc.to_string(), "lookup — Look up an item");
        desc.namespace = Some("catalog".into());
        desc.title = Some("Catalog Lookup".into());
        desc.arguments_schema = Some(schema.clone());
        desc.kind = Some("read".into());
        assert_eq!(desc.to_string(), "catalog.lookup — Look up an item");

        let encoded = serde_json::to_string(&desc).unwrap();
        let decoded: ToolDescription = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, desc);
        assert_eq!(decoded.arguments_schema(), Some(&schema));
    }
}
