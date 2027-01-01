//! Minimal, valid module package templates for `package.init`.
//!
//! Pure data: produces a publishable `Source` with `module.json` and refreshed
//! `source-files.json`, validated against [`PackageManifest`].
use crate::{Error, Result, Source, repository::PackageManifest, safe_id};
use nofy_protocol::PackageTemplateKind;
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub fn package_template(
    name: Option<&str>,
    version: Option<&str>,
    kind: PackageTemplateKind,
) -> Result<Value> {
    let name = name.unwrap_or("my-module");
    let version = version.unwrap_or("0.1.0");
    safe_id(name)?;
    safe_id(version)?;
    let (module, description) = match kind {
        PackageTemplateKind::Tool => (
            json!({
                "reference": {"$module": name},
                "factory": "tool.rhai",
                "config": {
                    "contract": {
                        "name": "example_tool",
                        "description": "Doubles an integer. Replace this with what your tool does.",
                        "effect": "read_only",
                        "input_schema": {
                            "type": "object",
                            "required": ["value"],
                            "properties": {"value": {"type": "integer"}}
                        }
                    },
                    "source": "#{result: args.value * 2}"
                }
            }),
            "A starting point: one Rhai tool (requires `rhai-extensions` on nofyd; use `--kind prompt` for a pure-native starter package).",
        ),
        PackageTemplateKind::Prompt => (
            json!({
                "reference": {"$module": name},
                "factory": "prompt.static",
                "config": {"text": "You are a helpful assistant. Replace this with your prompt."}
            }),
            "A starting point: one pure-native static prompt (no Rhai required).",
        ),
    };
    let manifest = json!({
        "format": "nofy.module-package/v1",
        "name": name,
        "version": version,
        "description": description,
        "parameters_schema": {"type": "object"},
        "inputs": {},
        "modules": [module],
        "exports": {"main": name}
    });
    let mut source = Source {
        files: BTreeMap::new(),
        declaration: "module.json".into(),
        settings_json: None,
    };
    source.put_json("module.json", &manifest)?;
    source.refresh_manifest()?;
    PackageManifest::from_source(&source)?;
    if source.files.is_empty() {
        return Err(Error::new("local_io", "template produced no files"));
    }
    Ok(json!({
        "source": source,
        "package": {"name": name, "version": version, "exports": {"main": name}},
        "next": [{
            "operation": "package.publish",
            "cli": "nofy --toolset build package publish",
            "note": "Edit module.json as needed, then publish this source set to a repository."
        }]
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_validate_and_prompt_kind_requires_no_rhai_factory() {
        let tool_out =
            package_template(Some("demo-tool"), Some("0.1.0"), PackageTemplateKind::Tool).unwrap();
        let tool_source: Source = serde_json::from_value(tool_out["source"].clone()).unwrap();
        let tool_manifest = tool_source.json("module.json").unwrap();
        assert_eq!(tool_manifest["modules"][0]["factory"], "tool.rhai");
        assert_eq!(
            tool_out["next"][0]["cli"],
            "nofy --toolset build package publish"
        );

        let prompt_out = package_template(
            Some("demo-prompt"),
            Some("0.2.0"),
            PackageTemplateKind::Prompt,
        )
        .unwrap();
        let prompt_source: Source = serde_json::from_value(prompt_out["source"].clone()).unwrap();
        let prompt_manifest = prompt_source.json("module.json").unwrap();
        assert_eq!(prompt_manifest["modules"][0]["factory"], "prompt.static");
        assert!(!prompt_manifest.to_string().contains("tool.rhai"));
    }
}
