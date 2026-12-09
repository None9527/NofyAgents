//! User-provisioned dependencies: path authority, never an installation lock.
use super::*;
pub(super) use nofy_sandbox::LocalMount as Mount;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub(super) const FACTORY: &str = "resource.process_local";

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

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    pub executable: PathBuf,
    #[serde(default)]
    pub prefix_args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub paths: Vec<Mount>,
}

impl Config {
    pub fn validate(&self, private_root: &Path) -> Result<()> {
        nofy_sandbox::validate_public_local_path(&self.executable, private_root)
            .map_err(map_sandbox_err)?;
        if self.paths.is_empty()
            || self.paths.len() > 32
            || self.prefix_args.len() > 32
            || self
                .prefix_args
                .iter()
                .any(|a| a.len() > 4096 || a.contains('\0'))
            || self.env.len() > 32
            || self
                .env
                .iter()
                .map(|(k, v)| k.len() + v.len())
                .sum::<usize>()
                > 32768
            || self.env.iter().any(|(k, v)| {
                k.is_empty()
                    || k.starts_with(directories::ENV_PREFIX)
                    || !k.bytes().enumerate().all(|(i, b)| {
                        b.is_ascii_alphabetic() || b == b'_' || i > 0 && b.is_ascii_digit()
                    })
                    || v.contains('\0')
            })
        {
            return Err(HostError::Invalid(
                "invalid local environment arguments, paths or variables".into(),
            ));
        }
        nofy_sandbox::validate_local_mounts(&self.paths, private_root).map_err(map_sandbox_err)?;
        if !self
            .paths
            .iter()
            .any(|m| m.execute && nofy_fs::path::starts_with(&self.executable, &m.path))
        {
            return Err(HostError::Invalid(
                "local executable requires an explicit executable path grant".into(),
            ));
        }
        Ok(())
    }

    pub fn preflight(&self, private_root: &Path) -> Result<()> {
        self.validate(private_root)?;
        let mut executable = Vec::new();
        for mount in &self.paths {
            let path = mount.preflight(private_root).map_err(map_sandbox_err)?;
            runtime_history::check_protected(private_root, &path)?;
            if mount.execute {
                executable.push(path);
            }
        }
        let program = std::fs::canonicalize(&self.executable)
            .map_err(|_| HostError::Invalid("declared local executable is unavailable".into()))?;
        nofy_sandbox::validate_public_local_path(&program, private_root)
            .map_err(map_sandbox_err)?;
        runtime_history::check_protected(private_root, &program)?;
        if !program.is_file()
            || !executable
                .iter()
                .any(|p| nofy_fs::path::starts_with(&program, p))
        {
            return Err(HostError::Invalid(
                "local executable resolves outside its execution grants".into(),
            ));
        }
        Ok(())
    }
}

pub(super) fn config(value: &serde_json::Value, private_root: &Path) -> Result<Config> {
    let config: Config = serde_json::from_value(value.clone())
        .map_err(|_| HostError::Invalid("invalid local environment configuration".into()))?;
    config.validate(private_root)?;
    Ok(config)
}

pub(super) fn schema() -> serde_json::Value {
    serde_json::json!({"type":"object","additionalProperties":false,"required":["executable","paths"],"properties":{
        "executable":{"type":"string","minLength":1,"maxLength":4096},
        "prefix_args":{"type":"array","maxItems":32,"items":{"type":"string","maxLength":4096}},
        "env":{"type":"object","maxProperties":32,"additionalProperties":{"type":"string"}},
        "paths":{"type":"array","minItems":1,"maxItems":32,"items":{"type":"object","additionalProperties":false,"required":["path"],"properties":{
            "path":{"type":"string","minLength":1,"maxLength":4096},"execute":{"type":"boolean"}}}}
    }})
}

pub(super) fn preflight(document: &SystemDocument, private_root: &Path) -> Result<()> {
    for module in module_walk::collect(document)? {
        if module.factory == FACTORY {
            config(&module.config, private_root)?.preflight(private_root)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod path_prefix_tests {
    #[test]
    fn windows_verbatim_executable_matches_plain_execution_root_and_blocks_private_root() {
        let win = nofy_fs::path::Syntax::Windows;
        assert!(win.starts_with(r"\\?\C:\Tools\python\python.exe", r"C:\tools\python"));
        assert!(win.starts_with(r"C:\Tools\python\python.exe", r"\\?\c:\TOOLS\PYTHON"));
        assert!(!win.starts_with(r"\\?\C:\Tools\python2\python.exe", r"C:\Tools\python"));
        assert!(win.starts_with(r"C:\nofy\state\loader", r"\\?\C:\nofy\state"));
    }
}
