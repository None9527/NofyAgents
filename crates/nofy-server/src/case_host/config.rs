//! Operator-owned declarative setup for the nofyd entry point. Only explicit
//! test credential references are resolvable; no parent stores are mounted.
use super::{CaseHostSetup, IndependentCaseBlueprint, IndependentCaseHostProvider};
use crate::extensions::EvolutionProfile;
use nofy_agent_eval::{EvalError, Result};
use nofy_agent_host::{KernelHost, native};
use nofy_agent_project::{ProjectStore, Source};
use nofy_agent_runtime::{
    credentials::CredentialProvider, registry::ModuleRegistry, system::content_digest,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaseHostFile {
    pub blueprint: IndependentCaseBlueprint,
    /// The matching logical model credential authority, not a parent handle.
    pub credential_authority: String,
    #[serde(default)]
    pub credential_env: BTreeMap<String, String>,
    #[serde(default)]
    pub seed_projects: BTreeMap<String, Source>,
    #[serde(default)]
    pub evolution_profiles: Vec<EvolutionProfile>,
}

struct Setup {
    identity: String,
    credentials: Arc<FixtureCredentials>,
    projects: BTreeMap<String, Source>,
    profiles: Vec<EvolutionProfile>,
}

struct FixtureCredentials {
    identity: String,
    refs: BTreeMap<String, String>,
}

#[async_trait::async_trait]
impl CredentialProvider for FixtureCredentials {
    fn identity(&self) -> &str {
        &self.identity
    }
    async fn resolve(
        &self,
        reference: &str,
    ) -> std::result::Result<Option<String>, nofy_agent_runtime::Error> {
        Ok(self
            .refs
            .get(reference)
            .and_then(|name| std::env::var(name).ok())
            .filter(|value| !value.trim().is_empty()))
    }
}
impl CaseHostFile {
    pub fn into_provider(self, root: PathBuf) -> Result<IndependentCaseHostProvider> {
        let valid_token = |value: &str| {
            !value.is_empty()
                && value.len() <= 128
                && value
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
        };
        if !valid_token(&self.credential_authority)
            || self.credential_env.len() > 64
            || self.seed_projects.len() > 64
            || self.evolution_profiles.len() > 64
            || self.credential_env.iter().any(|(reference, variable)| {
                !valid_token(reference)
                    || !variable.starts_with("NOFY_CASE_SECRET_")
                    || variable.len() > 128
                    || !variable
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'_')
            })
        {
            return Err(EvalError::Invalid(
                "invalid independent case credential or fixture grant".into(),
            ));
        }
        for source in self.seed_projects.values() {
            source
                .validate()
                .map_err(|e| EvalError::Invalid(e.to_string()))?;
        }
        let identity = content_digest(&self)?;
        let setup = Setup {
            identity,
            credentials: Arc::new(FixtureCredentials {
                identity: format!("credentials-v1:{}", self.credential_authority),
                refs: self.credential_env,
            }),
            projects: self.seed_projects,
            profiles: self.evolution_profiles,
        };
        IndependentCaseHostProvider::new(root, self.blueprint, Arc::new(setup))
    }
}
#[async_trait::async_trait]
impl CaseHostSetup for Setup {
    fn identity(&self) -> &str {
        &self.identity
    }
    fn registry(&self) -> nofy_agent_host::Result<Option<ModuleRegistry>> {
        Ok(Some(native::registry(self.credentials.clone())?))
    }
    fn evolution_profiles(&self) -> Vec<EvolutionProfile> {
        self.profiles.clone()
    }
    async fn seed(&self, host: &KernelHost) -> nofy_agent_host::Result<()> {
        let state = host.state_dir().to_path_buf();
        let projects = self.projects.clone();
        tokio::task::spawn_blocking(move || -> nofy_agent_host::Result<()> {
            let store = ProjectStore::open(&state.join("projects"))
                .map_err(crate::assembly::project_error)?;
            for (id, source) in projects {
                let source_digest = source.digest().map_err(crate::assembly::project_error)?;
                match store.get(&id) {
                    Ok(found) if found.source_digest == source_digest => {}
                    Ok(_) => {
                        return Err(nofy_agent_host::HostError::Invalid(
                            "case seed project changed before receipt".into(),
                        ));
                    }
                    Err(err) if err.code == "not_found" => {
                        store
                            .put(&id, None, source)
                            .map_err(crate::assembly::project_error)?;
                    }
                    Err(err) => return Err(crate::assembly::project_error(err)),
                }
            }
            Ok(())
        })
        .await
        .map_err(|e| nofy_agent_host::HostError::Unavailable(e.to_string()))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn fixture_credentials_are_reference_allowlisted() {
        let credentials = FixtureCredentials {
            identity: "credentials-v1:case".into(),
            refs: BTreeMap::new(),
        };
        assert!(credentials.resolve("PATH").await.unwrap().is_none());
        assert!(credentials.resolve("production").await.unwrap().is_none());
    }
}
