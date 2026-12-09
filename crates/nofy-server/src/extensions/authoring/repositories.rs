use super::AuthoringRouteState;
use crate::assembly::project_error;
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::HeaderMap,
    routing::{get, post},
};
use nofy_agent_host::{HostError, Result, auth::Scope, extension::structured_error};
use nofy_agent_project::{
    Source,
    repository::{ModuleStore, PackageManifest, RepositoryOrigin},
};
use nofy_protocol::{
    ErrorCode, PackageAdminAction, PackageAdminInput, PackageInitInput, PackageInspectInput,
    PackageListInput, PackageReposInput, RepoManageAction,
};
use serde::Deserialize;
use serde_json::{Value, json};

mod check;
mod git;

pub(super) fn router() -> Router<AuthoringRouteState> {
    Router::new()
        .route("/api/v1/packages/repos", get(repos_list_or_inspect))
        .route("/api/v1/packages/repos/{repository}", post(repo_manage))
        .route("/api/v1/packages", get(packages_list))
        .route(
            "/api/v1/packages/{repository}/{name}/{version}",
            get(package_inspect),
        )
        .route("/api/v1/packages/init", post(package_init))
        .route(
            "/api/v1/packages/repos/{repository}/publish",
            post(package_publish),
        )
        .route("/api/v1/packages/admin", post(package_admin))
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| HostError::Unavailable("module repository worker failed".into()))?
}

fn same_host_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    nofy_fs::path::starts_with(a, b) && nofy_fs::path::starts_with(b, a)
}

fn revision_conflict(current_revision: &str) -> HostError {
    structured_error(
        ErrorCode::Conflict,
        "repository revision changed",
        json!({ "current_revision": current_revision }),
    )
}

fn map_repo_error(
    store: &ModuleStore,
    repository: &str,
    err: nofy_agent_project::Error,
) -> HostError {
    if err.code == "conflict"
        && err.details.is_null()
        && let Ok(current) = store.get(repository)
    {
        return revision_conflict(&current.revision);
    }
    project_error(err)
}

fn admit(origin: &RepositoryOrigin, library: &ModuleStore) -> Result<()> {
    origin.validate().map_err(project_error)?;
    match origin {
        RepositoryOrigin::Managed => Ok(()),
        RepositoryOrigin::Directory { host_path } => {
            let canonical = host_path
                .canonicalize()
                .map_err(|_| HostError::Invalid("module source directory is unavailable".into()))?;
            let private = library
                .root()
                .parent()
                .ok_or_else(|| HostError::Unavailable("module store parent missing".into()))?
                .canonicalize()
                .map_err(|_| HostError::Unavailable("host state is unavailable".into()))?;
            if !same_host_path(&canonical, host_path)
                || !canonical.is_dir()
                || nofy_fs::path::starts_with(&canonical, &private)
                || nofy_fs::path::starts_with(&private, &canonical)
            {
                return Err(HostError::Invalid(
                    "module source requires a canonical directory outside private host state"
                        .into(),
                ));
            }
            Ok(())
        }
        RepositoryOrigin::Git { url, .. } => git::admit_url(url, library),
    }
}

pub(crate) async fn op_package_repos(
    store: ModuleStore,
    input: PackageReposInput,
) -> Result<Value> {
    blocking(move || match input.repository {
        Some(repository) => {
            let view = store.get(&repository).map_err(project_error)?;
            serde_json::to_value(view)
                .map_err(|err| HostError::Unavailable(format!("repository encode failed: {err}")))
        }
        None => Ok(json!({ "repositories": store.list().map_err(project_error)? })),
    })
    .await
}

pub(crate) async fn op_package_list(store: ModuleStore, input: PackageListInput) -> Result<Value> {
    let after = input.after.unwrap_or_default();
    let limit = usize::try_from(input.limit.unwrap_or(32))
        .map_err(|_| HostError::Invalid("package page limit out of range".into()))?;
    blocking(move || {
        store
            .packages(input.repository.as_deref(), &after, limit)
            .map_err(project_error)
    })
    .await
}

pub(crate) async fn op_package_inspect(
    store: ModuleStore,
    input: PackageInspectInput,
) -> Result<Value> {
    let include_source = input.include_source.unwrap_or(false);
    blocking(move || {
        let pkg = store
            .package(&input.repository, &input.name, &input.version)
            .map_err(project_error)?;
        let mut value = serde_json::to_value(&pkg)
            .map_err(|err| HostError::Unavailable(format!("package encode failed: {err}")))?;
        if include_source {
            let source = store.source(&pkg.digest).map_err(project_error)?;
            let encoded = serde_json::to_value(source)
                .map_err(|err| HostError::Unavailable(format!("source encode failed: {err}")))?;
            if let Some(obj) = value.as_object_mut() {
                obj.insert("source".into(), encoded);
            }
        }
        Ok(value)
    })
    .await
}

pub(crate) async fn op_package_init(input: PackageInitInput) -> Result<Value> {
    blocking(move || {
        nofy_agent_project::package_template(
            input.name.as_deref(),
            input.version.as_deref(),
            input.kind.unwrap_or_default(),
        )
        .map_err(project_error)
    })
    .await
}

async fn repos_list_or_inspect(
    State(state): State<AuthoringRouteState>,
    headers: HeaderMap,
    Query(q): Query<PackageReposInput>,
) -> Result<Json<Value>> {
    state.ctx.auth().require(&headers, Scope::Read)?;
    op_package_repos(state.module_library.clone(), q)
        .await
        .map(Json)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RepoManageBody {
    #[serde(default)]
    repository: Option<String>,
    action: RepoManageAction,
    #[serde(default)]
    origin: Option<RepositoryOrigin>,
    #[serde(default)]
    expected_revision: Option<String>,
    #[serde(default)]
    idempotency_key: Option<String>,
}

async fn repo_manage(
    State(state): State<AuthoringRouteState>,
    headers: HeaderMap,
    Path(repository): Path<String>,
    Json(q): Json<RepoManageBody>,
) -> Result<Json<Value>> {
    if let Some(body_repo) = q.repository.as_deref()
        && body_repo != repository
    {
        return Err(HostError::Invalid(
            "repository in body does not match path parameter".into(),
        ));
    }
    let _ = &q.idempotency_key;
    match q.action {
        RepoManageAction::Add => {
            state.ctx.auth().require(&headers, Scope::Edit)?;
            let origin = q.origin.unwrap_or(RepositoryOrigin::Managed);
            if !matches!(origin, RepositoryOrigin::Managed) {
                state.ctx.auth().require(&headers, Scope::Resources)?;
            }
            let store = state.module_library.clone();
            blocking(move || {
                admit(&origin, &store)?;
                let view = store
                    .put(&repository, q.expected_revision.as_deref(), origin)
                    .map_err(|err| map_repo_error(&store, &repository, err))?;
                serde_json::to_value(view).map_err(|err| {
                    HostError::Unavailable(format!("repository encode failed: {err}"))
                })
            })
            .await
            .map(Json)
        }
        RepoManageAction::Sync => {
            state.ctx.auth().require(&headers, Scope::Edit)?;
            state.ctx.auth().require(&headers, Scope::Resources)?;
            let store = state.module_library.clone();
            let lookup = store.clone();
            let id = repository.clone();
            let view = blocking(move || {
                let view = lookup.get(&id).map_err(project_error)?;
                admit(&view.origin, &lookup)?;
                Ok(view)
            })
            .await?;
            let revision = match q.expected_revision {
                Some(exp) => {
                    if view.revision != exp {
                        return Err(revision_conflict(&view.revision));
                    }
                    exp
                }
                None => view.revision.clone(),
            };
            let (sources, source_revision) = match &view.origin {
                RepositoryOrigin::Managed => {
                    return Err(HostError::Invalid(
                        "managed repositories use package.publish instead of sync".into(),
                    ));
                }
                RepositoryOrigin::Directory { host_path } => {
                    let path = host_path.clone();
                    blocking(move || {
                        nofy_agent_project::repository::load_repository_directory(&path)
                            .map_err(project_error)
                    })
                    .await?
                }
                RepositoryOrigin::Git { .. } => git::collect(&view.origin, store.root()).await?,
            };
            blocking(move || {
                let (repo_view, packages) = store
                    .synchronize(&repository, &revision, sources, source_revision)
                    .map_err(|err| map_repo_error(&store, &repository, err))?;
                Ok(json!({ "repository": repo_view, "packages": packages }))
            })
            .await
            .map(Json)
        }
        RepoManageAction::Remove => {
            state.ctx.auth().require(&headers, Scope::Edit)?;
            let store = state.module_library.clone();
            blocking(move || {
                let view = store.get(&repository).map_err(project_error)?;
                let revision = match q.expected_revision {
                    Some(exp) => {
                        if view.revision != exp {
                            return Err(revision_conflict(&view.revision));
                        }
                        exp
                    }
                    None => view.revision,
                };
                store
                    .remove(&repository, &revision)
                    .map_err(|err| map_repo_error(&store, &repository, err))
            })
            .await
            .map(Json)
        }
    }
}

async fn packages_list(
    State(state): State<AuthoringRouteState>,
    headers: HeaderMap,
    Query(q): Query<PackageListInput>,
) -> Result<Json<Value>> {
    state.ctx.auth().require(&headers, Scope::Read)?;
    op_package_list(state.module_library.clone(), q)
        .await
        .map(Json)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PackageInspectQuery {
    #[serde(default)]
    include_source: Option<bool>,
}

async fn package_inspect(
    State(state): State<AuthoringRouteState>,
    headers: HeaderMap,
    Path((repository, name, version)): Path<(String, String, String)>,
    Query(q): Query<PackageInspectQuery>,
) -> Result<Json<Value>> {
    state.ctx.auth().require(&headers, Scope::Read)?;
    op_package_inspect(
        state.module_library.clone(),
        PackageInspectInput {
            repository,
            name,
            version,
            include_source: q.include_source,
        },
    )
    .await
    .map(Json)
}

async fn package_init(
    State(state): State<AuthoringRouteState>,
    headers: HeaderMap,
    Json(q): Json<PackageInitInput>,
) -> Result<Json<Value>> {
    state.ctx.auth().require(&headers, Scope::Read)?;
    op_package_init(q).await.map(Json)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishPackageBody {
    #[serde(default)]
    repository: Option<String>,
    source: Source,
    #[serde(default)]
    expected_revision: Option<String>,
    #[serde(default)]
    idempotency_key: Option<String>,
}

async fn package_publish(
    State(state): State<AuthoringRouteState>,
    headers: HeaderMap,
    Path(repository): Path<String>,
    Json(q): Json<PublishPackageBody>,
) -> Result<Json<Value>> {
    state.ctx.auth().require(&headers, Scope::Publish)?;
    if let Some(body_repo) = q.repository.as_deref()
        && body_repo != repository
    {
        return Err(HostError::Invalid(
            "repository in body does not match path parameter".into(),
        ));
    }
    let _ = &q.idempotency_key;
    let store = state.module_library.clone();
    let registry = state.ctx.registry().clone();
    blocking(move || {
        let manifest = PackageManifest::from_source(&q.source).map_err(project_error)?;
        let issues = check::check_package(&registry, &manifest);
        if let Some(first) = issues.first() {
            let listed: Vec<Value> = issues
                .iter()
                .map(|i| json!({"path": i.path, "message": i.message}))
                .collect();
            let mut error = nofy_agent_project::Error::new(
                "local_input",
                format!(
                    "package {}@{} does not fit this kernel: {} problem(s); first: {} ({})",
                    manifest.name,
                    manifest.version,
                    issues.len(),
                    first.message,
                    first.path
                ),
            );
            error.details = json!({"issues": listed});
            return Err(project_error(error));
        }
        let view = store.get(&repository).map_err(project_error)?;
        let revision = match q.expected_revision {
            Some(exp) => {
                if view.revision != exp {
                    return Err(revision_conflict(&view.revision));
                }
                exp
            }
            None => view.revision,
        };
        let (repo_view, package) = store
            .publish(&repository, &revision, q.source)
            .map_err(|err| map_repo_error(&store, &repository, err))?;
        Ok(json!({ "repository": repo_view, "package": package }))
    })
    .await
    .map(Json)
}

async fn package_admin(
    State(state): State<AuthoringRouteState>,
    headers: HeaderMap,
    Json(q): Json<PackageAdminInput>,
) -> Result<Json<Value>> {
    state.ctx.auth().require(&headers, Scope::Publish)?;
    let store = state.module_library.clone();
    match q.action {
        PackageAdminAction::Yank => {
            let repository = q.repository.ok_or_else(|| {
                HostError::Invalid("package.admin yank requires repository".into())
            })?;
            let name = q
                .name
                .ok_or_else(|| HostError::Invalid("package.admin yank requires name".into()))?;
            let version = q
                .version
                .ok_or_else(|| HostError::Invalid("package.admin yank requires version".into()))?;
            let yanked = q
                .yanked
                .ok_or_else(|| HostError::Invalid("package.admin yank requires yanked".into()))?;
            blocking(move || {
                let view = store.get(&repository).map_err(project_error)?;
                let revision = match q.expected_revision {
                    Some(exp) => {
                        if view.revision != exp {
                            return Err(revision_conflict(&view.revision));
                        }
                        exp
                    }
                    None => view.revision,
                };
                store
                    .set_yanked(&repository, &name, &version, &revision, yanked)
                    .map_err(|err| map_repo_error(&store, &repository, err))
            })
            .await
            .map(Json)
        }
        PackageAdminAction::Gc => {
            let dry_run = q.dry_run.unwrap_or(true);
            blocking(move || store.garbage_collect(dry_run).map_err(project_error))
                .await
                .map(Json)
        }
    }
}

#[cfg(test)]
mod path_prefix_tests {
    #[test]
    fn windows_verbatim_and_plain_directory_sources_enforce_canonical_and_private_boundaries() {
        let win = nofy_fs::path::Syntax::Windows;
        let same = |a: &str, b: &str| win.starts_with(a, b) && win.starts_with(b, a);
        let overlap = |a: &str, b: &str| win.starts_with(a, b) || win.starts_with(b, a);

        assert!(same(r"\\?\C:\modules\repo", r"C:\modules\repo"));
        assert!(!same(r"\\?\C:\modules\other", r"C:\modules\repo"));
        assert!(overlap(r"\\?\C:\nofy\state\modules", r"C:\nofy\state"));
        assert!(overlap(r"C:\nofy\state", r"\\?\c:\NOFY\state\modules"));
        assert!(!overlap(r"\\?\C:\modules\repo", r"\\?\C:\nofy\state"));
    }
}
