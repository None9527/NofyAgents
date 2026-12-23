//! Release lifecycle routes for `nofy.kernel`:
//! `POST /api/v1/releases/check`, `POST /api/v1/releases/deploy`,
//! `GET /api/v1/releases`, and `GET /api/v1/releases/{release}`.

use super::*;
use crate::loader::deployment::DeploymentFile;
use nofy_agent_runtime::control::{ApplyCommand, ControlError};
use nofy_protocol::{
    ExactU64, ReleaseCheckInput, ReleaseCheckMode, ReleaseDeployInput, ReleaseDeployMode,
    ReleaseInspectView, ReleaseListView, ReleaseSource,
};

pub(super) fn router() -> Router<KernelHost> {
    Router::new()
        .route("/api/v1/releases/check", post(check))
        .route("/api/v1/releases/deploy", post(deploy))
        .route("/api/v1/releases", get(list))
        .route("/api/v1/releases/{release}", get(inspect))
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(super) struct ActiveSystemSummary {
    pub name: String,
    pub release: String,
    pub generation: u64,
    pub revision: ExactU64,
    pub default_program: Option<String>,
    pub programs: Vec<String>,
}

pub(super) fn default_program_name(
    programs: &std::collections::BTreeMap<String, ProgramDefinition>,
) -> Option<String> {
    if matches!(programs.get("main"), Some(ProgramDefinition::Agent { .. })) {
        return Some("main".to_owned());
    }
    if let Some((name, _)) = programs
        .iter()
        .find(|(_, program)| matches!(program, ProgramDefinition::Agent { .. }))
    {
        return Some(name.clone());
    }
    if programs.contains_key("main") {
        return Some("main".to_owned());
    }
    programs.keys().next().cloned()
}

pub(super) fn select_default_system(systems: &[ActiveSystemSummary]) -> Option<String> {
    systems.iter().map(|system| &system.name).min().cloned()
}

pub(super) async fn active_summaries(host: &KernelHost) -> Result<Vec<ActiveSystemSummary>> {
    let Some(catalog) = host.control.inspect().await? else {
        return Ok(Vec::new());
    };
    Ok(catalog
        .data
        .active
        .iter()
        .map(|(name, activation)| {
            let publication = catalog.data.publications.get(&activation.release);
            let default_program =
                publication.and_then(|pub_| default_program_name(&pub_.bundle.document.programs));
            let programs = publication
                .map(|pub_| pub_.bundle.document.programs.keys().cloned().collect())
                .unwrap_or_default();
            ActiveSystemSummary {
                name: name.clone(),
                release: activation.release.clone(),
                generation: activation.generation,
                revision: ExactU64::new(activation.generation),
                default_program,
                programs,
            }
        })
        .collect())
}

/// Resolve `(system, release, program, compiled_system)` from optional explicit selectors,
/// falling back to the active system generation and default Agent program.
pub(super) async fn resolve_run_target(
    host: &KernelHost,
    system_opt: Option<String>,
    release_opt: Option<String>,
    program_opt: Option<String>,
) -> Result<(String, String, String, CompiledSystem)> {
    let bundle = if let Some(release) = release_opt {
        let bundle = host.control.export(&release).await?;
        if let Some(expected_system) = &system_opt
            && bundle.document.name != *expected_system
        {
            return Err(HostError::Invalid(
                "release belongs to another system".into(),
            ));
        }
        bundle
    } else {
        let summaries = active_summaries(host).await?;
        let target_system = match system_opt {
            Some(sys) => sys,
            None => select_default_system(&summaries)
                .ok_or_else(|| HostError::Invalid("no active system available".into()))?,
        };
        let active = summaries
            .into_iter()
            .find(|s| s.name == target_system)
            .ok_or(HostError::NotFound)?;
        host.control.export(&active.release).await?
    };
    let system_name = bundle.document.name.clone();
    let release_digest = bundle.digest.clone();
    let program_name = match program_opt {
        Some(name) => name,
        None => default_program_name(&bundle.document.programs)
            .ok_or_else(|| HostError::Invalid("release contains no runnable programs".into()))?,
    };
    let registry = host.registry.clone();
    let compiled = tokio::task::spawn_blocking(move || bundle.restore(&registry))
        .await
        .map_err(|e| HostError::Unavailable(e.to_string()))??;
    Ok((system_name, release_digest, program_name, compiled))
}

enum ResolvedSource {
    Deployment(DeploymentFile),
    ExistingBundle(SystemBundle),
}

fn parse_document_object(obj: serde_json::Map<String, Value>) -> Result<DeploymentFile> {
    let value = Value::Object(obj);
    if value.get("format").is_some() {
        let deployment: DeploymentFile =
            serde_json::from_value(value).map_err(|e| HostError::Invalid(e.to_string()))?;
        return Ok(deployment);
    }
    if value.get("document").is_some() && value.get("lock").is_some() {
        let bundle: SystemBundle =
            serde_json::from_value(value).map_err(|e| HostError::Invalid(e.to_string()))?;
        return Ok(DeploymentFile::from_system(SystemFile::Locked(bundle)));
    }
    let document: SystemDocument =
        serde_json::from_value(value).map_err(|e| HostError::Invalid(e.to_string()))?;
    Ok(DeploymentFile::from_system(SystemFile::Source(document)))
}

async fn resolve_source(host: &KernelHost, source: ReleaseSource) -> Result<ResolvedSource> {
    let count = usize::from(source.project_id.is_some())
        + usize::from(source.document.is_some())
        + usize::from(source.release.is_some());
    if count != 1 {
        return Err(HostError::Invalid(
            "release source requires exactly one of: project_id, document, or release".into(),
        ));
    }
    if let Some(project_id) = source.project_id {
        let document = host
            .resolve_project_document(&project_id)
            .await?
            .ok_or(HostError::NotFound)?;
        return Ok(ResolvedSource::Deployment(DeploymentFile::from_system(
            SystemFile::Source(document),
        )));
    }
    if let Some(document_obj) = source.document {
        return Ok(ResolvedSource::Deployment(parse_document_object(
            document_obj.0,
        )?));
    }
    if let Some(release) = source.release {
        let bundle = host.control.export(&release).await?;
        return Ok(ResolvedSource::ExistingBundle(bundle));
    }
    Err(HostError::Invalid("missing release source".into()))
}

/// Compile the same resolved deployment representation used by release.check.
pub(crate) async fn prepare_release_bundle(
    host: &KernelHost,
    deployment: DeploymentFile,
    persist: bool,
) -> Result<SystemBundle> {
    let file = host.loader.prepare_deployment(deployment, persist).await?;
    let registry = host.registry.clone();
    let compiled = tokio::task::spawn_blocking(move || file.prepare(&registry))
        .await
        .map_err(|e| HostError::Unavailable(e.to_string()))??;
    Ok(compiled.bundle)
}

async fn check(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Json(input): Json<ReleaseCheckInput>,
) -> Result<Json<Value>> {
    host.auth.require(&headers, Scope::Read)?;
    let mode = input.mode.unwrap_or(ReleaseCheckMode::Validate);
    let include_bundle = input.include_bundle.unwrap_or(true);
    let bundle = match resolve_source(&host, input.source).await? {
        ResolvedSource::Deployment(deployment) => {
            prepare_release_bundle(&host, deployment, false).await?
        }
        ResolvedSource::ExistingBundle(bundle) => {
            let registry = host.registry.clone();
            let verify = bundle.clone();
            tokio::task::spawn_blocking(move || verify.restore(&registry))
                .await
                .map_err(|e| HostError::Unavailable(e.to_string()))??;
            bundle
        }
    };
    if let Some(expected_system) = &input.system
        && bundle.document.name != *expected_system
    {
        return Err(HostError::Invalid(
            "publication belongs to another system".into(),
        ));
    }
    let system_name = bundle.document.name.clone();
    let result = match mode {
        ReleaseCheckMode::Validate => json!({
            "mode": "validate",
            "valid": true,
            "system": system_name,
            "release": bundle.digest,
            "bundle": bundle,
        }),
        ReleaseCheckMode::Plan => {
            let previous = host.control.inspect().await?.and_then(|catalog| {
                catalog
                    .data
                    .active
                    .get(&system_name)
                    .and_then(|active| catalog.data.publications.get(&active.release))
                    .map(|pub_| pub_.bundle.clone())
            });
            let diff = bundle.diff(previous.as_ref())?;
            json!({
                "mode": "plan",
                "system": system_name,
                "release": bundle.digest,
                "diff": diff,
                "bundle": bundle,
            })
        }
    };
    Ok(Json(bundle_projection(result, include_bundle)))
}

pub(crate) fn bundle_projection(mut result: Value, include_bundle: bool) -> Value {
    if !include_bundle
        && let Some(obj) = result.as_object_mut()
        && let Some(bundle) = obj.remove("bundle")
        && let Some(mods) = bundle
            .pointer("/document/modules")
            .and_then(Value::as_array)
    {
        let modules: Vec<_> = mods
            .iter()
            .map(|m| json!({"reference":m.get("reference"),"factory":m.get("factory")}))
            .collect();
        obj.insert("modules".into(), json!(modules));
    }
    result
}

pub(crate) fn verify_expected_release(expected: &str, bundle: &SystemBundle) -> Result<()> {
    if expected != bundle.digest {
        return Err(crate::extension::structured_error(
            ErrorCode::Conflict,
            "checked release no longer matches the resolved source",
            json!({"reason":"release_digest_changed","expected":expected,"actual":bundle.digest}),
        ));
    }
    Ok(())
}

async fn deploy(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Json(input): Json<ReleaseDeployInput>,
) -> Result<Json<Value>> {
    host.auth.require(&headers, Scope::Publish)?;
    let mode = input.mode.unwrap_or(ReleaseDeployMode::Activate);
    let is_rollback = input.rollback.unwrap_or(false);
    if is_rollback {
        if mode != ReleaseDeployMode::Activate {
            return Err(HostError::Invalid("rollback requires mode=activate".into()));
        }
        if input.expected_revision.is_none() {
            return Err(HostError::Invalid(
                "rollback requires an explicit expected_revision".into(),
            ));
        }
    }

    let (publication_revision, bundle) = match resolve_source(&host, input.source).await? {
        ResolvedSource::Deployment(deployment) => {
            resources_required(&host, &headers, deployment.document())?;
            if deployment.carries_images() {
                host.auth.require(&headers, Scope::Resources)?;
            }
            if let Some(expected_system) = &input.system
                && deployment.document().name != *expected_system
            {
                return Err(HostError::Invalid(
                    "publication belongs to another system".into(),
                ));
            }
            let publication = if let Some(expected) = input.expected_release.as_deref() {
                let preview = prepare_release_bundle(&host, deployment.clone(), false).await?;
                verify_expected_release(expected, &preview)?;
                let prepared = prepare_release_bundle(&host, deployment, true).await?;
                verify_expected_release(expected, &prepared)?;
                host.control.import(prepared).await?
            } else {
                let file = host.loader.prepare_deployment(deployment, true).await?;
                host.control.install_file(file).await?
            };
            (publication.created_revision, publication.bundle)
        }
        ResolvedSource::ExistingBundle(bundle) => {
            resources_required(&host, &headers, &bundle.document)?;
            if let Some(expected) = input.expected_release.as_deref() {
                verify_expected_release(expected, &bundle)?;
            }
            let created_revision = host
                .control
                .inspect()
                .await?
                .and_then(|c| {
                    c.data
                        .publications
                        .get(&bundle.digest)
                        .map(|p| p.created_revision)
                })
                .unwrap_or(0);
            (created_revision, bundle)
        }
    };

    if let Some(expected_system) = &input.system
        && bundle.document.name != *expected_system
    {
        return Err(HostError::Invalid(
            "publication belongs to another system".into(),
        ));
    }

    if mode == ReleaseDeployMode::Publish {
        return Ok(Json(bundle_projection(
            json!({
                "mode": "publish",
                "system": bundle.document.name,
                "release": bundle.digest,
                "created_revision": ExactU64::new(publication_revision),
                "bundle": bundle,
            }),
            input.include_bundle.unwrap_or(true),
        )));
    }

    let system = bundle.document.name.clone();
    let release = bundle.digest.clone();
    let command_id = input
        .idempotency_key
        .unwrap_or_else(|| format!("deploy-{}", uuid::Uuid::now_v7()));

    let explicit_expected = input
        .expected_revision
        .map(|rev| (rev.value() != 0).then_some(rev.value()));

    let catalog = host.control.inspect().await?;
    let expected_generation = if let Some(existing) = catalog
        .as_ref()
        .and_then(|c| c.data.commands.get(&command_id))
    {
        if existing.command.system != system || existing.command.release != release {
            return Err(HostError::Control(ControlError::CommandConflict));
        }
        if let Some(explicit) = explicit_expected
            && existing.command.expected_generation != explicit
        {
            return Err(HostError::Control(ControlError::CommandConflict));
        }
        existing.command.expected_generation
    } else if let Some(explicit) = explicit_expected {
        explicit
    } else {
        catalog
            .as_ref()
            .and_then(|c| c.data.active.get(&system))
            .map(|a| a.generation)
    };

    let receipt = host
        .control
        .apply(ApplyCommand {
            command_id,
            system,
            release,
            expected_generation,
        })
        .await?;

    Ok(Json(json!({
        "mode": "activate",
        "rollback": is_rollback,
        "system": receipt.command.system,
        "release": receipt.active.release,
        "revision": ExactU64::new(receipt.active.generation),
        "generation": receipt.active.generation,
        "noop": receipt.noop,
        "previous": receipt.previous,
        "active": receipt.active,
        "changed": receipt.changed,
        "receipt": receipt,
    })))
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ReleaseListQuery {
    #[serde(deserialize_with = "empty_str_as_none")]
    system: Option<String>,
    view: ReleaseListView,
}

async fn list(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Query(query): Query<ReleaseListQuery>,
) -> Result<Json<Value>> {
    host.auth.require(&headers, Scope::Read)?;
    match query.view {
        ReleaseListView::Active => {
            let mut systems = active_summaries(&host).await?;
            if let Some(target) = &query.system {
                systems.retain(|s| s.name == *target);
            }
            let default_system = select_default_system(&systems);
            let active = query.system.as_ref().and_then(|target| {
                systems.iter().find(|s| s.name == *target).map(|s| {
                    json!({
                        "generation": s.generation,
                        "revision": s.revision,
                        "release": s.release,
                    })
                })
            });
            Ok(Json(json!({
                "view": "active",
                "systems": systems,
                "default_system": default_system,
                "active": active,
            })))
        }
        ReleaseListView::Publications => {
            let catalog = host.control.inspect().await?;
            let catalog_revision = catalog.as_ref().map(|c| ExactU64::new(c.revision));
            let mut publications: Vec<Value> = catalog
                .map(|c| {
                    c.data
                        .publications
                        .into_iter()
                        .filter(|(_, pub_)| {
                            query
                                .system
                                .as_deref()
                                .is_none_or(|sys| pub_.bundle.document.name == sys)
                        })
                        .map(|(digest, pub_)| {
                            let default_program =
                                default_program_name(&pub_.bundle.document.programs);
                            let programs: Vec<String> =
                                pub_.bundle.document.programs.keys().cloned().collect();
                            json!({
                                "release": digest,
                                "system": pub_.bundle.document.name,
                                "created_revision": ExactU64::new(pub_.created_revision),
                                "default_program": default_program,
                                "programs": programs,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            publications.sort_by(|a, b| {
                a.get("system")
                    .and_then(Value::as_str)
                    .cmp(&b.get("system").and_then(Value::as_str))
                    .then_with(|| {
                        a.get("release")
                            .and_then(Value::as_str)
                            .cmp(&b.get("release").and_then(Value::as_str))
                    })
            });
            Ok(Json(json!({
                "view": "publications",
                "catalog_revision": catalog_revision,
                "publications": publications,
            })))
        }
        ReleaseListView::History => {
            let history = match &query.system {
                Some(system) => host.control.history(system).await?,
                None => {
                    let mut all = host
                        .control
                        .inspect()
                        .await?
                        .map(|c| c.data.commands.into_values().collect::<Vec<_>>())
                        .unwrap_or_default();
                    all.sort_by(|a, b| {
                        a.command
                            .system
                            .cmp(&b.command.system)
                            .then(a.active.generation.cmp(&b.active.generation))
                            .then(a.command.command_id.cmp(&b.command.command_id))
                    });
                    all
                }
            };
            Ok(Json(json!({
                "view": "history",
                "system": query.system,
                "history": history,
            })))
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ReleaseInspectQuery {
    view: ReleaseInspectView,
}

async fn inspect(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Path(release): Path<String>,
    Query(query): Query<ReleaseInspectQuery>,
) -> Result<Json<Value>> {
    host.auth.require(&headers, Scope::Read)?;
    match query.view {
        ReleaseInspectView::Programs => {
            let bundle = host.control.export(&release).await?;
            let system_name = bundle.document.name.clone();
            let registry = host.registry.clone();
            let interfaces = tokio::task::spawn_blocking(move || {
                let system = bundle.restore(&registry)?;
                system
                    .program_names()
                    .into_iter()
                    .map(|name| system.program_interface(name))
                    .collect::<std::result::Result<Vec<_>, nofy_agent_runtime::Error>>()
            })
            .await
            .map_err(|e| HostError::Unavailable(e.to_string()))??;
            Ok(Json(json!({
                "release": release,
                "view": "programs",
                "system": system_name,
                "programs": interfaces,
            })))
        }
        ReleaseInspectView::Bundle => {
            let bundle = host.control.export(&release).await?;
            serde_json::to_value(bundle)
                .map(Json)
                .map_err(|e| HostError::Unavailable(e.to_string()))
        }
        ReleaseInspectView::Deployment => {
            let _permit = backpressure::acquire_management_work(&host, "deployment export").await?;
            let bundle = host.control.export(&release).await?;
            let deployment = host.loader.export_sourced_deployment(bundle).await?;
            serde_json::to_value(deployment)
                .map(Json)
                .map_err(|e| HostError::Unavailable(e.to_string()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_system_and_program_selection_is_product_neutral_lexicographical() {
        assert_eq!(select_default_system(&[]), None);

        let summary = |name: &str| ActiveSystemSummary {
            name: name.into(),
            release: "r1".into(),
            generation: 1,
            revision: ExactU64::new(1),
            default_program: Some("main".into()),
            programs: vec!["main".into()],
        };
        assert_eq!(
            select_default_system(&[summary("zeta"), summary("alpha")]),
            Some("alpha".into())
        );
        assert_eq!(
            select_default_system(&[summary("alpha"), summary("beta"), summary("zeta")]),
            Some("alpha".into())
        );
        assert_eq!(
            select_default_system(&[summary("only")]),
            Some("only".into())
        );

        let doc: SystemDocument = serde_json::from_value(json!({
            "schema_version": 1,
            "name": "sample",
            "modules": [],
            "programs": {
                "alpha": {
                    "kind": "tool",
                    "definition": { "name": "alpha" },
                    "call": { "id": "1", "name": "t", "arguments": {} }
                },
                "chat": {
                    "kind": "agent",
                    "definition": {
                        "name": "chat",
                        "model": { "id": "m", "version": "1" },
                        "prompt": { "id": "p", "version": "1" }
                    }
                }
            }
        }))
        .unwrap();
        assert_eq!(default_program_name(&doc.programs), Some("chat".into()));
    }
}
