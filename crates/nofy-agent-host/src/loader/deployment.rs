//! Single-track `nofy.deployment/v2` deployment envelope parsing and preparation.

use super::{images::ImageManifest, *};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

fn deserialize_v2_format<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    if value == nofy_protocol::DEPLOYMENT_FORMAT_V2 {
        Ok(value)
    } else {
        Err(serde::de::Error::invalid_value(
            serde::de::Unexpected::Str(&value),
            &nofy_protocol::DEPLOYMENT_FORMAT_V2,
        ))
    }
}

/// Canonical `nofy.deployment/v2` deployment envelope.
///
/// Legacy raw `SystemFile` and `nofy.deployment/v1` embedded-image envelopes
/// are no longer accepted.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeploymentFile {
    #[serde(deserialize_with = "deserialize_v2_format")]
    pub format: String,
    pub system: SystemFile,
    pub runtime_sources: Vec<super::sources::AcquireImage>,
}

/// Type alias retained for callers naming the sourced v2 deployment envelope.
pub type SourcedDeployment = DeploymentFile;

impl DeploymentFile {
    /// Wrap a [`SystemFile`] in a `nofy.deployment/v2` envelope with no external runtime sources.
    pub fn from_system(system: SystemFile) -> Self {
        Self {
            format: nofy_protocol::DEPLOYMENT_FORMAT_V2.into(),
            system,
            runtime_sources: Vec::new(),
        }
    }

    pub fn read(path: &Path) -> Result<Self> {
        use std::fs::OpenOptions;
        let path = std::fs::canonicalize(path).map_err(storage::unavailable)?;
        let mut options = OpenOptions::new();
        options.read(true);
        // A FIFO named here must not block the open; the regular-file check follows.
        let file = nofy_fs::path::open_no_follow_nonblocking(&options, &path)
            .map_err(storage::unavailable)?;
        if !file.metadata().map_err(storage::unavailable)?.is_file() {
            return Err(HostError::Invalid(
                "deployment must be a regular file".into(),
            ));
        }
        serde_json::from_reader(std::io::BufReader::new(file))
            .map_err(|e| HostError::Invalid(e.to_string()))
    }

    pub fn from_json(bytes: &[u8]) -> Result<Self> {
        serde_json::from_slice(bytes).map_err(|e| HostError::Invalid(e.to_string()))
    }

    pub fn document(&self) -> &SystemDocument {
        match &self.system {
            SystemFile::Source(d) => d,
            SystemFile::Locked(b) => &b.document,
        }
    }

    pub fn into_document(self) -> SystemDocument {
        match self.system {
            SystemFile::Source(d) => d,
            SystemFile::Locked(b) => b.document,
        }
    }

    pub fn carries_images(&self) -> bool {
        !self.runtime_sources.is_empty()
    }

    fn preflight(&self, store: &super::sources::SourceStore) -> Result<()> {
        if self.format != nofy_protocol::DEPLOYMENT_FORMAT_V2 || self.runtime_sources.len() > 16 {
            return Err(HostError::Invalid(
                "invalid sourced deployment format/count".into(),
            ));
        }
        let document = match &self.system {
            SystemFile::Source(d) => d,
            SystemFile::Locked(b) => {
                b.validate()?;
                &b.document
            }
        };
        let mut required = BTreeSet::new();
        for module in module_walk::collect(document)? {
            if module.factory != "resource.process_locked" {
                continue;
            }
            let digest = if module.config.get("image").is_some() {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Ref {
                    image: String,
                }
                let reference: Ref = serde_json::from_value(module.config.clone())
                    .map_err(|e| HostError::Invalid(e.to_string()))?;
                storage::digest(&reference.image)?;
                reference.image
            } else {
                manifest(&module.config)?.digest()?
            };
            required.insert(digest);
        }
        let mut provided = BTreeSet::new();
        for source in &self.runtime_sources {
            source.validate()?;
            if !required.contains(&source.attestation.manifest_digest)
                || !provided.insert(source.attestation.manifest_digest.clone())
            {
                return Err(HostError::Invalid(
                    "unused/duplicate deployment source".into(),
                ));
            }
            store.preflight(source)?;
        }
        Ok(())
    }
}

pub(super) fn manifest(value: &serde_json::Value) -> Result<ImageManifest> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Config {
        manifest: ImageManifest,
    }
    let config: Config =
        serde_json::from_value(value.clone()).map_err(|e| HostError::Invalid(e.to_string()))?;
    config.manifest.validate()?;
    Ok(config.manifest)
}

impl Loader {
    pub async fn export_sourced_deployment(
        &self,
        bundle: nofy_agent_runtime::system::SystemBundle,
    ) -> Result<DeploymentFile> {
        let loader = self.clone();
        tokio::task::spawn_blocking(move || {
            bundle.validate()?;
            let mut seen = BTreeSet::new();
            let mut runtime_sources = Vec::new();
            for module in module_walk::collect(&bundle.document)? {
                if module.factory == "resource.process_locked" {
                    let digest = manifest(&module.config)?.digest()?;
                    if seen.insert(digest.clone()) {
                        runtime_sources.push(loader.sources.locator(&digest)?);
                    }
                }
            }
            if runtime_sources.len() > 16 {
                return Err(HostError::Invalid(
                    "sourced deployment exceeds 16 source references".into(),
                ));
            }
            Ok(DeploymentFile {
                format: nofy_protocol::DEPLOYMENT_FORMAT_V2.into(),
                system: SystemFile::Locked(bundle),
                runtime_sources,
            })
        })
        .await
        .map_err(storage::unavailable)?
    }

    pub async fn prepare_deployment(
        &self,
        deployment: DeploymentFile,
        persist: bool,
    ) -> Result<SystemFile> {
        let mut deferred = BTreeSet::new();
        let store = self.sources.clone();
        let preflight = deployment.clone();
        tokio::task::spawn_blocking(move || preflight.preflight(&store))
            .await
            .map_err(storage::unavailable)??;
        if persist {
            for command in &deployment.runtime_sources {
                self.acquire_image(command.clone(), Default::default())
                    .await?;
            }
        } else {
            // Only preflighted, signed source claims can defer missing
            // payloads in a pure preview. They do not admit resources.
            deferred.extend(
                deployment
                    .runtime_sources
                    .iter()
                    .map(|source| source.attestation.manifest_digest.clone()),
            );
        }
        let system = deployment.system;
        let loader = self.clone();
        tokio::task::spawn_blocking(move || {
            loader.prepare_system_blocking(system, persist, deferred)
        })
        .await
        .map_err(storage::unavailable)?
    }

    fn prepare_system_blocking(
        &self,
        mut system: SystemFile,
        persist: bool,
        deferred: BTreeSet<String>,
    ) -> Result<SystemFile> {
        if let SystemFile::Source(document) = &mut system {
            self.resolve_document(document)?;
            module_walk::visit(document, &mut |module| {
                if module.factory == "resource.process_locked"
                    && module.config.get("image").is_some()
                {
                    #[derive(Deserialize)]
                    #[serde(deny_unknown_fields)]
                    struct Ref {
                        image: String,
                    }
                    let reference: Ref = serde_json::from_value(module.config.clone())
                        .map_err(|e| HostError::Invalid(e.to_string()))?;
                    storage::digest(&reference.image)?;
                    let metadata = self.images.get(&reference.image)?.manifest;
                    module.config = serde_json::json!({"manifest": metadata});
                }
                Ok(())
            })?;
        } else if let SystemFile::Locked(bundle) = &system {
            bundle.validate()?;
        }
        let document = match &system {
            SystemFile::Source(d) => d,
            SystemFile::Locked(b) => &b.document,
        };
        let mut used = BTreeSet::new();
        for module in module_walk::collect(document)? {
            if module.factory != "resource.process_locked" {
                continue;
            }
            let metadata = manifest(&module.config)?;
            let digest = metadata.digest()?;
            if !used.insert(digest.clone()) {
                continue;
            }
            let image = match self.images.get(&digest) {
                Ok(image) => image,
                Err(HostError::NotFound) if !persist && deferred.contains(&digest) => continue,
                Err(error) => return Err(error),
            };
            if image.manifest.digest()? != digest {
                return Err(HostError::Invalid(
                    "deployment image identity mismatch".into(),
                ));
            }
        }
        // Image preflight precedes admission. Compilation/publication remain
        // separate control-plane transactions, not a fake batch rollback.
        if persist {
            super::directories::preflight(document, &self.private_root)?;
            super::local::preflight(document, &self.private_root)?;
            super::process_tree::preflight(document)?;
        }
        self.resolve(system)
    }
}

#[cfg(test)]
mod tests;
