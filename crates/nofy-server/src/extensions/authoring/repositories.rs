use super::AuthoringRouteState;
use crate::assembly::project_error;
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::HeaderMap,
    routing::{get, post},
};
use nofy_agent_host::{HostError, Result, auth::Scope};
use nofy_agent_project::{
    Source,
    repository::{ModuleStore, PackageView, RepositoryOrigin, RepositoryView},
};
use serde::Deserialize;
use serde_json::{Value, json};

mod check;
mod git;

pub(super) fn router() -> Router<AuthoringRouteState> {
    Router::new()
        .route("/api/v1/module-repositories", get(list))
        .route(
            "/api/v1/module-repositories/{repository}",
            get(inspect).put(register).delete(remove),
        )
        .route(
            "/api/v1/module-repositories/{repository}/sync",
            post(synchronize),
        )
        .route(
            "/api/v1/module-repositories/{repository}/packages",
            post(publish),
        )
        .route(
            "/api/v1/module-repositories/{repository}/packages/{name}/{version}",
            get(package),
        )
        .route("/api/v1/module-packages", get(packages))
        .route("/api/v1/module-packages/{digest}", get(source))
        .route("/api/v1/module-packages/gc", post(gc))
        .route(
            "/api/v1/module-repositories/{repository}/packages/{name}/{version}/yank",
            post(yank),
        )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Yank {
    expected_revision: String,
    yanked: bool,
}

async fn yank(
    State(state): State<AuthoringRouteState>,
    headers: HeaderMap,
    Path((repository, name, version)): Path<(String, String, String)>,
    Json(q): Json<Yank>,
) -> Result<Json<Value>> {
    state.ctx.auth().require(&headers, Scope::Publish)?;
    let store = state.module_library.clone();
    Ok(Json(
        blocking(move || {
            store
                .set_yanked(&repository, &name, &version, &q.expected_revision, q.yanked)
                .map_err(project_error)
        })
        .await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GarbageCollect {
    #[serde(default = "gc_preview")]
    dry_run: bool,
}

fn gc_preview() -> bool {
    true
}

async fn gc(
    State(state): State<AuthoringRouteState>,
    headers: HeaderMap,
    Json(q): Json<GarbageCollect>,
) -> Result<Json<Value>> {
    state.ctx.auth().require(&headers, Scope::Publish)?;
    let store = state.module_library.clone();
    Ok(Json(
        blocking(move || store.garbage_collect(q.dry_run).map_err(project_error)).await?,
    ))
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

async fn list(State(state): State<AuthoringRouteState>, headers: HeaderMap) -> Result<Json<Value>> {
    state.ctx.auth().require(&headers, Scope::Read)?;
    let store = state.module_library.clone();
    Ok(Json(
        blocking(move || Ok(json!({"repositories": store.list().map_err(project_error)?}))).await?,
    ))
}

async fn inspect(
    State(state): State<AuthoringRouteState>,
    headers: HeaderMap,
    Path(repository): Path<String>,
) -> Result<Json<RepositoryView>> {
    state.ctx.auth().require(&headers, Scope::Read)?;
    let store = state.module_library.clone();
    Ok(Json(
        blocking(move || store.get(&repository).map_err(project_error)).await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Register {
    origin: RepositoryOrigin,
    expected_revision: Option<String>,
}

async fn register(
    State(state): State<AuthoringRouteState>,
    headers: HeaderMap,
    Path(repository): Path<String>,
    Json(q): Json<Register>,
) -> Result<Json<RepositoryView>> {
    state.ctx.auth().require(&headers, Scope::Edit)?;
    if !matches!(q.origin, RepositoryOrigin::Managed) {
        state.ctx.auth().require(&headers, Scope::Resources)?;
    }
    let store = state.module_library.clone();
    Ok(Json(
        blocking(move || {
            admit(&q.origin, &store)?;
            store
                .put(&repository, q.expected_revision.as_deref(), q.origin)
                .map_err(project_error)
        })
        .await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Revision {
    expected_revision: String,
}

async fn remove(
    State(state): State<AuthoringRouteState>,
    headers: HeaderMap,
    Path(repository): Path<String>,
    Json(q): Json<Revision>,
) -> Result<Json<Value>> {
    state.ctx.auth().require(&headers, Scope::Edit)?;
    let store = state.module_library.clone();
    Ok(Json(
        blocking(move || {
            store
                .remove(&repository, &q.expected_revision)
                .map_err(project_error)
        })
        .await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Publish {
    expected_revision: String,
    source: Source,
}

async fn publish(
    State(state): State<AuthoringRouteState>,
    headers: HeaderMap,
    Path(repository): Path<String>,
    Json(q): Json<Publish>,
) -> Result<Json<Value>> {
    state.ctx.auth().require(&headers, Scope::Publish)?;
    let store = state.module_library.clone();
    let registry = state.ctx.registry().clone();
    Ok(Json(
        blocking(move || {
            let manifest = nofy_agent_project::repository::PackageManifest::from_source(&q.source)
                .map_err(project_error)?;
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
            let (repository, package) = store
                .publish(&repository, &q.expected_revision, q.source)
                .map_err(project_error)?;
            Ok(json!({"repository": repository, "package": package}))
        })
        .await?,
    ))
}

async fn synchronize(
    State(state): State<AuthoringRouteState>,
    headers: HeaderMap,
    Path(repository): Path<String>,
    Json(q): Json<Revision>,
) -> Result<Json<Value>> {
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
    if view.revision != q.expected_revision {
        return Err(project_error(nofy_agent_project::Error::new(
            "conflict",
            "repository revision changed",
        )));
    }
    let (sources, source_revision) = match &view.origin {
        RepositoryOrigin::Managed => {
            return Err(HostError::Invalid(
                "managed module repositories use module.publish".into(),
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
    Ok(Json(
        blocking(move || {
            let (repository, packages) = store
                .synchronize(&repository, &q.expected_revision, sources, source_revision)
                .map_err(project_error)?;
            Ok(json!({"repository": repository, "packages": packages}))
        })
        .await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    repository: Option<String>,
    #[serde(default)]
    after: String,
    #[serde(default = "page_limit")]
    limit: usize,
}

fn page_limit() -> usize {
    32
}

async fn packages(
    State(state): State<AuthoringRouteState>,
    headers: HeaderMap,
    Query(q): Query<Page>,
) -> Result<Json<Value>> {
    state.ctx.auth().require(&headers, Scope::Read)?;
    let store = state.module_library.clone();
    Ok(Json(
        blocking(move || {
            store
                .packages(q.repository.as_deref(), &q.after, q.limit)
                .map_err(project_error)
        })
        .await?,
    ))
}

async fn package(
    State(state): State<AuthoringRouteState>,
    headers: HeaderMap,
    Path((repository, name, version)): Path<(String, String, String)>,
) -> Result<Json<PackageView>> {
    state.ctx.auth().require(&headers, Scope::Read)?;
    let store = state.module_library.clone();
    Ok(Json(
        blocking(move || {
            store
                .package(&repository, &name, &version)
                .map_err(project_error)
        })
        .await?,
    ))
}

async fn source(
    State(state): State<AuthoringRouteState>,
    headers: HeaderMap,
    Path(digest): Path<String>,
) -> Result<Json<Source>> {
    state.ctx.auth().require(&headers, Scope::Read)?;
    let store = state.module_library.clone();
    Ok(Json(
        blocking(move || store.source(&digest).map_err(project_error)).await?,
    ))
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
