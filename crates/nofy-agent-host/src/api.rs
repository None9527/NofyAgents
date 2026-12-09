use crate::loader::deployment::DeploymentFile;
use crate::{auth::Scope, *};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use nofy_agent_runtime::{
    control::{Activation, ApplyCommand, ApplyReceipt, CatalogView, Draft, Publication},
    registry::ModuleKind,
    system::*,
};
use nofy_protocol::ErrorCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

mod budgets;
mod cache;
mod client_protocol;
mod credentials;
mod development;
mod loader;
mod permissions;
mod prompts;
mod references;
mod rejections;
mod runs;
mod runtime_history;
mod sessions;
mod sources;
mod terminal;
mod unload;

pub(crate) use loader::acquire_management_work;
pub(crate) use runs::{RunView, inspect_run};

fn status_for_error_code(code: ErrorCode) -> (StatusCode, &'static str) {
    let status = match code {
        ErrorCode::Conflict
        | ErrorCode::RuntimeConflict
        | ErrorCode::SessionClosed
        | ErrorCode::SessionArchived
        | ErrorCode::SessionBusy => StatusCode::CONFLICT,
        ErrorCode::NotFound => StatusCode::NOT_FOUND,
        ErrorCode::Busy | ErrorCode::Unavailable | ErrorCode::ResultUnconfirmed => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        ErrorCode::Unauthorized => StatusCode::UNAUTHORIZED,
        ErrorCode::Forbidden => StatusCode::FORBIDDEN,
        ErrorCode::Incomplete
        | ErrorCode::PolicyInvalid
        | ErrorCode::PolicyRejected
        | ErrorCode::Invalid
        | ErrorCode::LocalInput
        | ErrorCode::LocalIo
        | ErrorCode::UnsupportedProtocol
        | ErrorCode::UnsupportedOperation
        | ErrorCode::HttpError
        | ErrorCode::Cancelled => StatusCode::UNPROCESSABLE_ENTITY,
    };
    (status, code.as_str())
}

impl IntoResponse for HostError {
    fn into_response(self) -> Response {
        use nofy_agent_runtime::control::ControlError;
        let (status, code) = match &self {
            Self::Structured { code, .. } => status_for_error_code(*code),
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, ErrorCode::Unauthorized.as_str()),
            Self::Forbidden => (StatusCode::FORBIDDEN, ErrorCode::Forbidden.as_str()),
            Self::NotFound | Self::Control(ControlError::NotFound(_)) => {
                (StatusCode::NOT_FOUND, ErrorCode::NotFound.as_str())
            }
            Self::Control(ControlError::Conflict { .. } | ControlError::CommandConflict)
            | Self::RuntimeHistoryPlanStale => (StatusCode::CONFLICT, ErrorCode::Conflict.as_str()),
            Self::Control(ControlError::Busy) => {
                (StatusCode::SERVICE_UNAVAILABLE, ErrorCode::Busy.as_str())
            }
            // The kernel does not know whether the write landed. That is the
            // protocol's `result_unconfirmed`, not a retryable "unavailable".
            Self::Control(ControlError::CommitUncertain(_)) => (
                StatusCode::SERVICE_UNAVAILABLE,
                ErrorCode::ResultUnconfirmed.as_str(),
            ),
            Self::Control(ControlError::Storage(_) | ControlError::CompileTask(_))
            | Self::Unavailable(_) => (
                StatusCode::SERVICE_UNAVAILABLE,
                ErrorCode::Unavailable.as_str(),
            ),
            Self::Runtime(nofy_agent_runtime::Error::Composition(message))
                if message.starts_with("policy_invalid:") =>
            {
                (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    ErrorCode::PolicyInvalid.as_str(),
                )
            }
            Self::Runtime(nofy_agent_runtime::Error::Composition(message))
                if message.starts_with("policy_rejected:") =>
            {
                (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    ErrorCode::PolicyRejected.as_str(),
                )
            }
            Self::Runtime(nofy_agent_runtime::Error::Composition(message))
                if message == "session_closed" =>
            {
                (StatusCode::CONFLICT, ErrorCode::SessionClosed.as_str())
            }
            Self::Runtime(nofy_agent_runtime::Error::Composition(message))
                if message == "session_archived" =>
            {
                (StatusCode::CONFLICT, ErrorCode::SessionArchived.as_str())
            }
            Self::Runtime(nofy_agent_runtime::Error::Checkpoint(message))
                if message.starts_with("session busy:") =>
            {
                (StatusCode::CONFLICT, ErrorCode::SessionBusy.as_str())
            }
            Self::Runtime(nofy_agent_runtime::Error::Checkpoint(_)) => {
                (StatusCode::CONFLICT, ErrorCode::RuntimeConflict.as_str())
            }
            _ => (
                StatusCode::UNPROCESSABLE_ENTITY,
                ErrorCode::Invalid.as_str(),
            ),
        };
        let mut error = serde_json::Map::from_iter([
            ("code".into(), json!(code)),
            ("message".into(), json!(self.to_string())),
        ]);
        if matches!(&self, Self::RuntimeHistoryPlanStale) {
            error.insert("details".into(), json!({"reason": "stale_plan"}));
        }
        // Structured extension errors can carry bounded machine-readable details.
        if let Self::Structured { details, .. } = &self
            && !details.is_null()
            && details.to_string().len() <= 16 * 1024
        {
            error.insert("details".into(), details.clone());
        }
        (status, Json(json!({ "error": Value::Object(error) }))).into_response()
    }
}

async fn authenticate(
    State(host): State<KernelHost>,
    request: axum::extract::Request,
    next: Next,
) -> Result<Response> {
    host.auth.authenticate(request.headers())?;
    if host.stop.is_cancelled() {
        return Err(HostError::Unavailable("host is shutting down".into()));
    }
    Ok(next.run(request).await)
}

pub(crate) fn router(host: KernelHost) -> Router {
    let core = Router::new()
        .route("/api/v1/access", get(access))
        .route("/api/v1/protocol", get(client_protocol::describe))
        .route("/api/v1/catalog", get(catalog))
        .route("/api/v1/modules", get(modules))
        .route("/api/v1/modules/dependencies", post(dependencies))
        .route("/api/v1/validate", post(validate))
        .route("/api/v1/import", post(import))
        .route(
            "/api/v1/drafts/{name}",
            put(save_draft).delete(delete_draft),
        )
        .route("/api/v1/publish", post(publish))
        .route("/api/v1/releases/{release}", get(export))
        .route("/api/v1/releases/{release}/programs", get(programs))
        .route("/api/v1/plan", post(plan))
        .route("/api/v1/apply", post(apply))
        .route("/api/v1/systems", get(systems))
        .route("/api/v1/systems/{name}/history", get(history))
        .route("/api/v1/systems/{name}/active", get(active))
        .merge(runs::router())
        .merge(runtime_history::router())
        .merge(prompts::router())
        .merge(budgets::router())
        .merge(cache::router())
        .merge(references::router())
        .merge(sessions::router())
        .merge(terminal::router())
        .merge(permissions::router())
        .merge(sources::router())
        .merge(unload::router())
        .merge(credentials::router())
        .merge(loader::router())
        .with_state(host.clone());

    let ctx = host.context();
    let mut app = core;
    let mut extra_heavy_paths = Vec::new();
    for ext in host.extensions.iter() {
        let ext_routes = ext.routes(ctx.clone());
        app = app.merge(ext_routes.router);
        extra_heavy_paths.extend(ext_routes.heavy_paths);
    }

    let backpressure = loader::BackpressureState::new(host.clone(), extra_heavy_paths);
    app.layer(DefaultBodyLimit::max(32 * 1024 * 1024))
        .layer(middleware::from_fn_with_state(
            backpressure,
            loader::resource_backpressure,
        ))
        .layer(middleware::from_fn_with_state(host, authenticate))
        // Outermost, so the framework's own rejections wear the same envelope.
        .layer(middleware::from_fn(rejections::envelope))
}

async fn access(State(host): State<KernelHost>, headers: HeaderMap) -> Result<Json<Value>> {
    Ok(Json(json!({"scopes": host.auth.grants(&headers)?})))
}

fn resources(host: &KernelHost, headers: &HeaderMap, document: &SystemDocument) -> Result<()> {
    let descriptors = host.registry.descriptors();
    let mut modules = document.modules.iter().collect::<Vec<_>>();
    for program in document.programs.values() {
        if let ProgramDefinition::Workflow { document, .. } = program {
            modules.extend(document.modules.iter());
        }
    }
    if modules.into_iter().any(|module| {
        descriptors
            .iter()
            .any(|d| d.factory == module.factory && d.kind == ModuleKind::Resource)
    }) {
        host.auth.require(headers, Scope::Resources)?;
    }
    Ok(())
}

async fn catalog(
    State(host): State<KernelHost>,
    headers: HeaderMap,
) -> Result<Json<Option<CatalogView>>> {
    host.auth.require(&headers, Scope::Read)?;
    Ok(Json(host.control.inspect().await?))
}

async fn modules(State(host): State<KernelHost>, headers: HeaderMap) -> Result<Json<Value>> {
    host.auth.require(&headers, Scope::Read)?;
    Ok(Json(json!({
        "protocol": nofy_protocol::RUNTIME_PROTOCOL_V1,
        "factories": host.registry.descriptors(),
        "development": development::capabilities(&host),
    })))
}

async fn programs(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Path(release): Path<String>,
) -> Result<Json<Vec<ProgramInterface>>> {
    host.auth.require(&headers, Scope::Read)?;
    let bundle = host.control.export(&release).await?;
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
    Ok(Json(interfaces))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Dependencies {
    factory: String,
    config: Value,
}

async fn dependencies(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Json(request): Json<Dependencies>,
) -> Result<Json<Value>> {
    host.auth.require(&headers, Scope::Read)?;
    Ok(Json(json!({
        "dependencies": host.registry.required_dependencies(&request.factory, &request.config)?
    })))
}

async fn validate(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Json(file): Json<DeploymentFile>,
) -> Result<Json<SystemBundle>> {
    host.auth.require(&headers, Scope::Read)?;
    let file = host.loader.prepare_deployment(file, false).await?;
    let registry = host.registry.clone();
    let system = tokio::task::spawn_blocking(move || file.prepare(&registry))
        .await
        .map_err(|e| HostError::Unavailable(e.to_string()))??;
    Ok(Json(system.bundle))
}

async fn import(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Json(file): Json<DeploymentFile>,
) -> Result<Json<Publication>> {
    host.auth.require(&headers, Scope::Publish)?;
    resources(&host, &headers, file.document())?;
    if file.carries_images() {
        host.auth.require(&headers, Scope::Resources)?;
    }
    let file = host.loader.prepare_deployment(file, true).await?;
    Ok(Json(host.control.install_file(file).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SaveDraft {
    expected_revision: Option<u64>,
    document: SystemDocument,
}

async fn save_draft(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(request): Json<SaveDraft>,
) -> Result<Json<Draft>> {
    host.auth.require(&headers, Scope::Edit)?;
    resources(&host, &headers, &request.document)?;
    let SystemFile::Source(document) = host
        .loader
        .resolve_file(SystemFile::Source(request.document))
        .await?
    else {
        return Err(HostError::Unavailable(
            "source resolver did not preserve source document".into(),
        ));
    };
    Ok(Json(
        host.control
            .save_draft(&name, request.expected_revision, document)
            .await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Revision {
    revision: u64,
}

async fn delete_draft(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(request): Json<Revision>,
) -> Result<StatusCode> {
    host.auth.require(&headers, Scope::Edit)?;
    host.control.delete_draft(&name, request.revision).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Publish {
    draft: String,
    revision: u64,
}

async fn publish(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Json(request): Json<Publish>,
) -> Result<Json<Publication>> {
    host.auth.require(&headers, Scope::Publish)?;
    let draft = host
        .control
        .inspect()
        .await?
        .and_then(|v| v.data.drafts.get(&request.draft).cloned())
        .ok_or(HostError::NotFound)?;
    if draft.revision != request.revision {
        return Err(HostError::Control(
            nofy_agent_runtime::control::ControlError::Conflict {
                expected: Some(request.revision),
                actual: Some(draft.revision),
            },
        ));
    }
    resources(&host, &headers, &draft.document)?;
    Ok(Json(
        host.control
            .publish(&request.draft, request.revision)
            .await?,
    ))
}

async fn export(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Path(release): Path<String>,
) -> Result<Json<SystemBundle>> {
    host.auth.require(&headers, Scope::Read)?;
    Ok(Json(host.control.export(&release).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    system: String,
    release: String,
}

async fn plan(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Json(request): Json<Plan>,
) -> Result<Json<SystemDiff>> {
    host.auth.require(&headers, Scope::Read)?;
    Ok(Json(
        host.control.plan(&request.system, &request.release).await?,
    ))
}

async fn apply(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Json(request): Json<ApplyCommand>,
) -> Result<Json<ApplyReceipt>> {
    host.auth.require(&headers, Scope::Publish)?;
    let bundle = host.control.export(&request.release).await?;
    resources(&host, &headers, &bundle.document)?;
    Ok(Json(host.control.apply(request).await?))
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
struct ActiveSystemSummary {
    name: String,
    release: String,
    generation: u64,
    default_program: Option<String>,
    programs: Vec<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
struct ActiveSystemsView {
    systems: Vec<ActiveSystemSummary>,
    default_system: Option<String>,
}

fn default_program_name(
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

fn select_default_system(systems: &[ActiveSystemSummary]) -> Option<String> {
    systems.iter().map(|system| &system.name).min().cloned()
}

async fn systems(
    State(host): State<KernelHost>,
    headers: HeaderMap,
) -> Result<Json<ActiveSystemsView>> {
    host.auth.require(&headers, Scope::Read)?;
    let Some(catalog) = host.control.inspect().await? else {
        return Ok(Json(ActiveSystemsView {
            systems: Vec::new(),
            default_system: None,
        }));
    };
    let systems: Vec<ActiveSystemSummary> = catalog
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
                default_program,
                programs,
            }
        })
        .collect();
    let default_system = select_default_system(&systems);
    Ok(Json(ActiveSystemsView {
        systems,
        default_system,
    }))
}

async fn history(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<Json<Vec<ApplyReceipt>>> {
    host.auth.require(&headers, Scope::Read)?;
    Ok(Json(host.control.history(&name).await?))
}

async fn active(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<Json<Activation>> {
    host.auth.require(&headers, Scope::Read)?;
    Ok(Json(
        host.control
            .inspect()
            .await?
            .and_then(|v| v.data.active.get(&name).cloned())
            .ok_or(HostError::NotFound)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nofy_agent_runtime::{Error as RuntimeError, control::ControlError};
    use nofy_protocol::{ERROR_CODES, ErrorOrigin};
    use std::collections::BTreeSet;

    async fn answer(error: HostError) -> (u16, Value) {
        let response = error.into_response();
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    fn samples() -> Vec<HostError> {
        let structured = |code: ErrorCode| HostError::Structured {
            code,
            message: "x".into(),
            details: Value::Null,
        };
        let composition = |text: &str| HostError::Runtime(RuntimeError::Composition(text.into()));
        let checkpoint = |text: &str| HostError::Runtime(RuntimeError::Checkpoint(text.into()));
        vec![
            structured(ErrorCode::Conflict),
            structured(ErrorCode::NotFound),
            structured(ErrorCode::Unavailable),
            structured(ErrorCode::Incomplete),
            structured(ErrorCode::Invalid),
            HostError::Unauthorized,
            HostError::Forbidden,
            HostError::NotFound,
            HostError::Invalid("x".into()),
            HostError::Unavailable("x".into()),
            HostError::Control(ControlError::NotFound("x".into())),
            HostError::Control(ControlError::Conflict {
                expected: None,
                actual: Some(1),
            }),
            HostError::Control(ControlError::CommandConflict),
            HostError::RuntimeHistoryPlanStale,
            HostError::Control(ControlError::Busy),
            HostError::Control(ControlError::Storage("x".into())),
            HostError::Control(ControlError::CommitUncertain("x".into())),
            HostError::Control(ControlError::CompileTask("x".into())),
            HostError::Control(ControlError::Invalid("x".into())),
            composition("policy_invalid: x"),
            composition("policy_rejected: x"),
            composition("session_closed"),
            composition("session_archived"),
            composition("something else"),
            checkpoint("session busy: pending effects"),
            checkpoint("anything else"),
        ]
    }

    #[test]
    fn every_status_and_code_the_kernel_sends_is_in_the_protocol() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let mut sent: BTreeSet<(u16, String)> = BTreeSet::new();
        for error in samples() {
            let (status, body) = rt.block_on(answer(error));
            sent.insert((status, body["error"]["code"].as_str().unwrap().to_owned()));
        }
        // The framework's own rejections go through the same envelope.
        for status in [400, 404, 405, 413, 415, 422, 500] {
            let (code, _, _) = rejections::classify(StatusCode::from_u16(status).unwrap(), "");
            sent.insert((status, code.to_owned()));
        }
        for (status, code) in &sent {
            let spec = nofy_protocol::lookup_error_code(code)
                .unwrap_or_else(|| panic!("`{code}` ({status}) is not in nofy-protocol"));
            assert!(
                spec.http_status.contains(status),
                "`{code}` is sent with {status}; protocol lists {:?}",
                spec.http_status
            );
            assert_ne!(
                spec.origin,
                ErrorOrigin::Adapter,
                "`{code}` is an adapter code"
            );
        }
        // And the other way: no code the protocol promises for kernel is unreachable.
        let sent_codes: BTreeSet<&str> = sent.iter().map(|(_, c)| c.as_str()).collect();
        for spec in ERROR_CODES {
            if spec.origin == ErrorOrigin::Adapter {
                continue;
            }
            assert!(
                sent_codes.contains(spec.code),
                "`{}` is never sent",
                spec.code
            );
            for status in spec.http_status {
                assert!(
                    sent.contains(&(*status, spec.code.to_owned())),
                    "protocol lists {status} for `{}`, which is never sent",
                    spec.code
                );
            }
        }
    }

    #[tokio::test]
    async fn an_uncertain_commit_is_reported_as_an_unconfirmed_result() {
        let (status, body) = answer(HostError::Control(ControlError::CommitUncertain(
            "sync".into(),
        )))
        .await;
        assert_eq!(status, 503);
        assert_eq!(body["error"]["code"], "result_unconfirmed");
        // A plain storage failure stays retryable.
        let (status, body) = answer(HostError::Control(ControlError::Storage("disk".into()))).await;
        assert_eq!(
            (status, &body["error"]["code"]),
            (503, &json!("unavailable"))
        );
    }

    #[test]
    fn default_system_and_program_selection_is_product_neutral_lexicographical() {
        assert_eq!(select_default_system(&[]), None);

        let summary = |name: &str| ActiveSystemSummary {
            name: name.into(),
            release: "r1".into(),
            generation: 1,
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

        // Agent programs are preferred over tool programs; `main` agent wins over other agents.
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
