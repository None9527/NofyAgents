use crate::models::{
    invalid,
    program::{Limits, Protocol},
};
use nofy_agent_runtime::{
    Error, ModelCapabilities,
    artifact::{ArtifactBundle, entry_path},
    registry::{ModuleInstance, ModuleKind},
};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Source {
    Inline {
        text: String,
    },
    Artifact {
        entries: Vec<String>,
        #[serde(default)]
        settings_schema: Option<String>,
    },
    Native {
        #[serde(default)]
        settings_schema: Option<String>,
    },
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Declaration {
    source: Source,
    capabilities: ModelCapabilities,
    #[serde(default)]
    native_codec: Option<crate::models::native::NativeCodec>,
    #[serde(default)]
    native_epoch: bool,
    #[serde(default)]
    request_message_projection: bool,
    #[serde(default)]
    media_navigation: bool,
    #[serde(default)]
    native_wire_input: bool,
    #[serde(default)]
    stream_retained_keys: Vec<String>,
    #[serde(default)]
    limits: Limits,
}
impl Declaration {
    pub fn dependencies(&self) -> BTreeMap<String, ModuleKind> {
        match self.source {
            Source::Inline { .. } => BTreeMap::new(),
            Source::Artifact { .. }
            | Source::Native {
                settings_schema: Some(_),
            } => BTreeMap::from([("artifact".into(), ModuleKind::Resource)]),
            Source::Native {
                settings_schema: None,
            } => BTreeMap::new(),
        }
    }
    pub fn resolve(mut self, deps: &BTreeMap<String, ModuleInstance>) -> Result<Protocol, Error> {
        if self.native_codec.is_some_and(|codec| codec.retired()) {
            return Err(crate::models::native::retired_error());
        }
        let source = match self.source {
            Source::Inline { text } => text,
            Source::Artifact {
                entries,
                settings_schema,
            } => {
                if entries.is_empty() || entries.len() > 16 {
                    return Err(invalid("protocol requires 1..=16 ordered artifact entries"));
                }
                let Some(ModuleInstance::Resource(resource)) = deps.get("artifact") else {
                    return Err(invalid("protocol requires its declared artifact resource"));
                };
                let bundle = resource
                    .get::<ArtifactBundle>()
                    .ok_or_else(|| invalid("protocol artifact has another resource type"))?;
                bundle.validate()?;
                if let Some(path) = settings_schema {
                    load_schema(&mut self.capabilities, &bundle, &path)?;
                }
                let mut source = String::new();
                let mut seen = BTreeSet::new();
                for path in entries {
                    entry_path(&path)?;
                    if !seen.insert(path.clone()) {
                        return Err(invalid("duplicate protocol source entry"));
                    }
                    let text = bundle.files.get(&path).ok_or_else(|| {
                        invalid("protocol source entry is absent from its artifact")
                    })?;
                    if text.len() + 1 > 65536usize.saturating_sub(source.len()) {
                        return Err(invalid("combined protocol source exceeds 65536 bytes"));
                    }
                    source.push_str(text);
                    source.push('\n');
                }
                source
            }
            Source::Native { settings_schema } => {
                if !self
                    .native_codec
                    .is_some_and(|codec| codec.has_native_control())
                {
                    return Err(invalid(
                        "native source requires a versioned native control codec",
                    ));
                }
                if let Some(path) = settings_schema {
                    let Some(ModuleInstance::Resource(resource)) = deps.get("artifact") else {
                        return Err(invalid("protocol requires its declared artifact resource"));
                    };
                    let bundle = resource
                        .get::<ArtifactBundle>()
                        .ok_or_else(|| invalid("protocol artifact has another resource type"))?;
                    bundle.validate()?;
                    load_schema(&mut self.capabilities, &bundle, &path)?;
                }
                String::new()
            }
        };
        Ok(Protocol {
            source,
            native_codec: self.native_codec,
            capabilities: self.capabilities,
            native_epoch: self.native_epoch,
            request_message_projection: self.request_message_projection,
            media_navigation: self.media_navigation,
            native_wire_input: self.native_wire_input,
            stream_retained_keys: self.stream_retained_keys,
            limits: self.limits,
        })
    }
}

fn load_schema(
    capabilities: &mut ModelCapabilities,
    bundle: &ArtifactBundle,
    path: &str,
) -> Result<(), Error> {
    entry_path(path)?;
    if capabilities.settings_schema.is_some() {
        return Err(invalid(
            "model settings schema must have one declared source",
        ));
    }
    let text = bundle
        .files
        .get(path)
        .ok_or_else(|| invalid("model settings schema is absent from its artifact"))?;
    if text.len() > 65536 {
        return Err(invalid("model settings schema exceeds 65536 bytes"));
    }
    capabilities.settings_schema = Some(
        serde_json::from_str(text)
            .map_err(|_| invalid("invalid JSON model settings schema artifact"))?,
    );
    Ok(())
}
