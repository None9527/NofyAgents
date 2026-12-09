//! Directory authority is explicit, immutable and independent of tool semantics.
use super::*;
use nofy_agent_runtime::{Error, registry::*, system::content_digest};
pub(super) use nofy_sandbox::{
    DIRECTORY_ENV_PREFIX as ENV_PREFIX, DirectoryAccess as Access, DirectoryGrant as Grant,
};
use serde_json::{Value, json};
#[cfg(all(test, unix))]
mod tests;

fn map_sandbox_err(error: nofy_sandbox::SandboxError) -> HostError {
    match error {
        nofy_sandbox::SandboxError::Invalid(m) => HostError::Invalid(m),
        nofy_sandbox::SandboxError::Conflict(_) => {
            HostError::Control(nofy_agent_runtime::control::ControlError::CommandConflict)
        }
        nofy_sandbox::SandboxError::NotFound(_) => HostError::NotFound,
        nofy_sandbox::SandboxError::Unavailable(m) => HostError::Unavailable(m),
    }
}

pub(super) struct Directory {
    grant: Grant,
    private_root: PathBuf,
}

impl Directory {
    /// Immutable declaration only: no filesystem probe or new authority.
    pub fn declaration(&self) -> &Grant {
        &self.grant
    }

    pub fn requires_tree(&self) -> bool {
        matches!(self.grant.access, Access::ReadWriteExecute)
    }

    pub fn prepare(&self) -> Result<Grant> {
        self.grant
            .preflight(&self.private_root)
            .map_err(map_sandbox_err)?;
        runtime_history::check_protected(&self.private_root, &self.grant.path)?;
        Ok(self.grant.clone())
    }
}

pub(super) struct Factory {
    private_root: PathBuf,
}

impl Factory {
    pub fn new(private_root: PathBuf) -> Self {
        Self { private_root }
    }
}

fn config(value: &Value, private_root: &Path) -> Result<Grant> {
    let grant: Grant = serde_json::from_value(value.clone())
        .map_err(|_| HostError::Invalid("invalid directory resource".into()))?;
    grant.validate(private_root).map_err(map_sandbox_err)?;
    Ok(grant)
}

impl ModuleFactory for Factory {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            factory: "resource.directory".into(),
            revision: "1".into(),
            kind: ModuleKind::Resource,
            config_schema: json!({"type":"object","additionalProperties":false,"required":["path","access"],"properties":{"path":{"type":"string","minLength":1,"maxLength":4096},"access":{"enum":["read_only","read_write","read_write_execute"]}}}),
            input_schema: None,
            output_schema: None,
            dependencies: Default::default(),
            required_capabilities: Default::default(),
        }
    }

    fn build(
        &self,
        value: &Value,
        _: &std::collections::BTreeMap<String, ModuleInstance>,
    ) -> std::result::Result<ModuleInstance, Error> {
        nofy_agent_runtime::settings::validate_json_value(&self.descriptor().config_schema, value)?;
        let grant =
            config(value, &self.private_root).map_err(|e| Error::Composition(e.to_string()))?;
        let identity = format!("directory-v1:{}", content_digest(&grant)?);
        Ok(ModuleInstance::Resource(Arc::new(ResourceHandle::new(
            identity,
            Arc::new(Directory {
                grant,
                private_root: self.private_root.clone(),
            }),
        )?)))
    }
}

/// Called only at persistent resource admission, never a read-only preview.
pub(super) fn preflight(document: &SystemDocument, private_root: &Path) -> Result<()> {
    for module in module_walk::collect(document)? {
        if module.factory == "resource.directory" {
            preflight_config(&module.config, private_root)?;
        }
    }
    Ok(())
}

pub(super) fn preflight_config(value: &Value, private_root: &Path) -> Result<()> {
    let grant = config(value, private_root)?;
    grant.preflight(private_root).map_err(map_sandbox_err)?;
    runtime_history::check_protected(private_root, &grant.path)?;
    Ok(())
}

#[cfg(test)]
mod path_prefix_tests {
    fn paths_overlap_with(syntax: nofy_fs::path::Syntax, a: &str, b: &str) -> bool {
        syntax.starts_with(a, b) || syntax.starts_with(b, a)
    }

    fn same_path_with(syntax: nofy_fs::path::Syntax, a: &str, b: &str) -> bool {
        syntax.starts_with(a, b) && syntax.starts_with(b, a)
    }

    #[test]
    fn windows_verbatim_and_plain_paths_agree_on_prefix_and_canonical_identity() {
        let win = nofy_fs::path::Syntax::Windows;
        assert!(paths_overlap_with(
            win,
            r"C:\nofy\state\sub",
            r"\\?\c:\NOFY\state"
        ));
        assert!(paths_overlap_with(win, r"\\?\C:\nofy\state", r"C:\nofy"));
        assert!(!paths_overlap_with(
            win,
            r"C:\nofy\state-other",
            r"\\?\C:\nofy\state"
        ));
        assert!(same_path_with(win, r"\\?\C:\work\proj", r"C:\work\proj"));
        assert!(same_path_with(win, r"\\?\C:\work\proj", r"c:\WORK\PROJ"));
        assert!(!same_path_with(
            win,
            r"\\?\C:\work\proj\sub",
            r"C:\work\proj"
        ));
    }
}
