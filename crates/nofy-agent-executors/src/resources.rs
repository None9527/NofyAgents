use nofy_tool::runtime::{ToolCallContext, ToolError};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

#[async_trait::async_trait]
pub trait CredentialProvider: Send + Sync {
    async fn resolve(
        &self,
        reference: &str,
        context: &ToolCallContext,
    ) -> Result<String, ToolError>;
}

/// Each call resolves a live secret; serialized tool definitions contain refs.
pub struct NoCredentials;
#[async_trait::async_trait]
impl CredentialProvider for NoCredentials {
    async fn resolve(&self, _: &str, _: &ToolCallContext) -> Result<String, ToolError> {
        Err(crate::tool_error(
            "credential_unavailable",
            "credential provider is not installed",
        ))
    }
}

#[derive(Clone)]
pub struct InstalledProgram {
    pub(crate) path: PathBuf,
    pub(crate) digest: Vec<u8>,
    pub(crate) script_flag: Option<String>,
}

impl InstalledProgram {
    /// Explicit host installation/probe performs IO, never Factory.build.
    pub fn load(path: &Path, script_flag: Option<String>) -> Result<Self, ToolError> {
        if !path.is_absolute() {
            return Err(crate::tool_error(
                "program_path",
                "program path must be absolute",
            ));
        }
        let path = std::fs::canonicalize(path).map_err(|_| {
            crate::tool_error("program_unavailable", "installed program does not exist")
        })?;
        let bytes = std::fs::read(&path).map_err(|_| {
            crate::tool_error("program_unavailable", "installed program cannot be read")
        })?;
        Ok(Self {
            path,
            digest: Sha256::digest(bytes).to_vec(),
            script_flag,
        })
    }

    /// Retain the caller's absolute invocation path while verifying its bytes.
    /// Toolchains may derive installation prefixes from this spelling (e.g. a
    /// virtual environment symlink). The host must separately grant the path.
    pub fn load_preserving_path(
        path: &Path,
        script_flag: Option<String>,
    ) -> Result<Self, ToolError> {
        let mut program = Self::load(path, script_flag)?;
        program.path = path.to_owned();
        Ok(program)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn digest(&self) -> &[u8] {
        &self.digest
    }

    pub fn script_flag(&self) -> Option<&str> {
        self.script_flag.as_deref()
    }

    pub async fn verify(&self) -> Result<(), ToolError> {
        let bytes = tokio::fs::read(&self.path).await.map_err(|_| {
            crate::tool_error("program_unavailable", "installed program cannot be read")
        })?;
        if Sha256::digest(bytes).as_slice() != self.digest {
            return Err(crate::tool_error(
                "program_changed",
                "installed executable changed; reinstall and publish a new module version",
            ));
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod installed_program_tests {
    use super::*;

    #[tokio::test]
    async fn invocation_alias_is_retained_without_losing_content_verification() {
        let directory = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(directory.path()).unwrap();
        let target = root.join("runtime");
        let alias = root.join("invocation");
        std::fs::copy("/usr/bin/true", &target).unwrap();
        std::os::unix::fs::symlink(&target, &alias).unwrap();
        let original = InstalledProgram::load(&alias, None).unwrap();
        let retained = InstalledProgram::load_preserving_path(&alias, None).unwrap();
        assert_eq!(original.path, target);
        assert_eq!(retained.path, alias);
        assert_eq!(original.digest, retained.digest);
        retained.verify().await.unwrap();
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&target)
            .unwrap()
            .write_all(b"changed")
            .unwrap();
        assert!(retained.verify().await.is_err());
        InstalledProgram::load_preserving_path(&alias, None)
            .unwrap()
            .verify()
            .await
            .unwrap();
    }
}
