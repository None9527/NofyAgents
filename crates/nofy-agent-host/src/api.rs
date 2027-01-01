use crate::{auth::Scope, *};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use nofy_agent_runtime::{registry::ModuleKind, system::*};
use nofy_protocol::{ErrorCode, ExactU64};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

mod backpressure;
mod credentials;
mod development;
mod policy;
mod protocol;
mod rejections;
mod releases;
mod resources;
mod runs;
mod runtime_history;
mod sessions;
mod terminal;

pub(crate) use backpressure::acquire_management_work;
pub(crate) use protocol::schema_for_request;
pub(crate) use releases::{bundle_projection, prepare_release_bundle, verify_expected_release};
pub(crate) use runs::{
    control_run_in_process, inspect_run, inspect_run_with_host, list_runs_in_process,
    send_run_input_in_process, start_run_in_process, wait_run_in_process,
};

fn status_for_error_code(code: ErrorCode) -> (StatusCode, &'static str) {
    let status = code
        .primary_http_status()
        .and_then(|raw| StatusCode::from_u16(raw).ok())
        .unwrap_or(StatusCode::UNPROCESSABLE_ENTITY);
    (status, code.as_str())
}

impl IntoResponse for HostError {
    fn into_response(self) -> Response {
        use nofy_agent_runtime::{Error, StorageFailureKind, control::ControlError};
        let storage = match &self {
            Self::Runtime(Error::Storage(failure))
            | Self::Control(ControlError::Runtime(Error::Storage(failure))) => Some(failure),
            _ => None,
        };
        if let Some(failure) = storage {
            let code = match failure.kind {
                StorageFailureKind::Busy => ErrorCode::Busy,
                StorageFailureKind::Unavailable => ErrorCode::Unavailable,
                StorageFailureKind::Fault => ErrorCode::StorageFault,
                StorageFailureKind::CommitUnknown => ErrorCode::ResultUnconfirmed,
                StorageFailureKind::FenceLost | StorageFailureKind::PlacementReadOnly => {
                    ErrorCode::RuntimeConflict
                }
                StorageFailureKind::Conflict => ErrorCode::Conflict,
            };
            let (status, code) = status_for_error_code(code);
            return (
                status,
                Json(json!({
                    "error": {
                        "code": code,
                        "message": failure.to_string(),
                        "details": {
                            "backend": failure.backend,
                            "phase": failure.phase,
                            "kind": failure.kind,
                        "native_code": failure.native_code,
                        }
                    }
                })),
            )
                .into_response();
        }
        if let Self::Runtime(Error::PolicyEvaluation {
            message,
            safe_to_retry,
        }) = &self
        {
            let code = if *safe_to_retry {
                ErrorCode::Unavailable
            } else {
                ErrorCode::ResultUnconfirmed
            };
            let (status, code) = status_for_error_code(code);
            return (status, Json(json!({
                "error": {
                    "code": code,
                    "message": message,
                    "details": {"reason": "policy_evaluation_failed", "safe_to_retry": safe_to_retry}
                }
            }))).into_response();
        }
        let (status, code) = match &self {
            Self::Structured { code, .. } => status_for_error_code(*code),
            Self::Unauthorized => status_for_error_code(ErrorCode::Unauthorized),
            Self::Forbidden => status_for_error_code(ErrorCode::Forbidden),
            Self::NotFound | Self::Control(ControlError::NotFound(_)) => {
                status_for_error_code(ErrorCode::NotFound)
            }
            Self::Control(ControlError::Conflict { .. } | ControlError::CommandConflict)
            | Self::RuntimeHistoryPlanStale => status_for_error_code(ErrorCode::Conflict),
            Self::Control(ControlError::Busy) => status_for_error_code(ErrorCode::Busy),
            // The kernel does not know whether the write landed. That is the
            // protocol's `result_unconfirmed`, not a retryable "unavailable".
            Self::Control(ControlError::CommitUncertain(_)) => {
                status_for_error_code(ErrorCode::ResultUnconfirmed)
            }
            Self::Control(ControlError::Storage(_) | ControlError::CompileTask(_))
            | Self::Unavailable(_) => status_for_error_code(ErrorCode::Unavailable),
            Self::Runtime(nofy_agent_runtime::Error::Composition(message))
                if message.starts_with("policy_invalid:") =>
            {
                status_for_error_code(ErrorCode::PolicyInvalid)
            }
            Self::Runtime(nofy_agent_runtime::Error::Composition(message))
                if message.starts_with("policy_rejected:") =>
            {
                status_for_error_code(ErrorCode::PolicyRejected)
            }
            Self::Runtime(nofy_agent_runtime::Error::Composition(message))
                if message == "session_closed" =>
            {
                status_for_error_code(ErrorCode::SessionClosed)
            }
            Self::Runtime(nofy_agent_runtime::Error::Composition(message))
                if message == "session_archived" =>
            {
                status_for_error_code(ErrorCode::SessionArchived)
            }
            Self::Runtime(nofy_agent_runtime::Error::Checkpoint(message))
                if message.starts_with("session busy:") =>
            {
                status_for_error_code(ErrorCode::SessionBusy)
            }
            Self::Runtime(nofy_agent_runtime::Error::Checkpoint(_)) => {
                status_for_error_code(ErrorCode::RuntimeConflict)
            }
            _ => status_for_error_code(ErrorCode::Invalid),
        };
        let mut error = serde_json::Map::from_iter([
            ("code".into(), json!(code)),
            ("message".into(), json!(self.to_string())),
        ]);
        if matches!(&self, Self::RuntimeHistoryPlanStale) {
            error.insert("details".into(), json!({"reason": "stale_plan"}));
        }
        if let Self::Control(ControlError::Conflict { expected, actual }) = &self {
            error.insert(
                "details".into(),
                json!({
                    "expected_revision": expected.map(ExactU64::new),
                    "current_revision": actual.map(ExactU64::new),
                }),
            );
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

/// Mounts the exact 25 core `nofy.kernel` operation routes + 2 SSE streams
/// (plus any routes contributed by mounted [`HostExtension`] plugins).
pub(crate) fn router(host: KernelHost) -> Router {
    let core = Router::new()
        .merge(protocol::router())
        .merge(sessions::router())
        .merge(runs::router())
        .merge(releases::router())
        .merge(terminal::router())
        .merge(resources::router())
        .merge(policy::router())
        .merge(credentials::router())
        .with_state(host.clone());

    let ctx = host.context();
    let mut app = core;
    let mut extra_heavy_paths = Vec::new();
    for ext in host.extensions.iter() {
        let ext_routes = ext.routes(ctx.clone());
        app = app.merge(ext_routes.router);
        extra_heavy_paths.extend(ext_routes.heavy_paths);
    }

    let backpressure_state = backpressure::BackpressureState::new(host.clone(), extra_heavy_paths);
    app.layer(DefaultBodyLimit::max(32 * 1024 * 1024))
        .layer(middleware::from_fn_with_state(
            backpressure_state,
            backpressure::resource_backpressure,
        ))
        .layer(middleware::from_fn_with_state(host, authenticate))
        // Outermost, so the framework's own rejections wear the same envelope.
        .layer(middleware::from_fn(rejections::envelope))
}

pub(super) fn resources_required(
    host: &KernelHost,
    headers: &HeaderMap,
    document: &SystemDocument,
) -> Result<()> {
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

pub(super) fn empty_str_as_none<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    Ok(opt.filter(|s| !s.trim().is_empty()))
}

pub(super) fn empty_str_as_none_bool<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    match opt.as_deref().map(str::trim) {
        None | Some("") => Ok(None),
        Some("true") => Ok(Some(true)),
        Some("false") => Ok(Some(false)),
        Some(other) => Err(serde::de::Error::invalid_value(
            serde::de::Unexpected::Str(other),
            &"true or false",
        )),
    }
}

pub(super) fn empty_str_as_none_u64<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    match opt.as_deref().map(str::trim) {
        None | Some("") => Ok(None),
        Some(other) => other.parse::<u64>().map(Some).map_err(|_| {
            serde::de::Error::invalid_value(serde::de::Unexpected::Str(other), &"u64")
        }),
    }
}

pub(super) fn empty_str_as_none_usize<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<usize>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    match opt.as_deref().map(str::trim) {
        None | Some("") => Ok(None),
        Some(other) => other.parse::<usize>().map(Some).map_err(|_| {
            serde::de::Error::invalid_value(serde::de::Unexpected::Str(other), &"usize")
        }),
    }
}

pub(super) fn deterministic_id(prefix: &str, domain: &str, key: &str) -> Result<String> {
    let digest = content_digest(&(domain, key))?;
    let hex = digest
        .get(..24)
        .ok_or_else(|| HostError::Unavailable("id digest truncated".into()))?;
    Ok(format!("{prefix}-{hex}"))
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
            HostError::Runtime(
                nofy_agent_runtime::StorageFailure::new(
                    nofy_agent_runtime::StorageFailureKind::Fault,
                    nofy_agent_runtime::StoragePhase::Operation,
                    "sqlite",
                    "corrupt durable data",
                )
                .into(),
            ),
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
    async fn control_conflict_exposes_current_revision_in_details() {
        let (status, body) = answer(HostError::Control(ControlError::Conflict {
            expected: Some(1),
            actual: Some(3),
        }))
        .await;
        assert_eq!(status, 409);
        assert_eq!(body["error"]["code"], "conflict");
        assert_eq!(body["error"]["details"]["expected_revision"], "1");
        assert_eq!(body["error"]["details"]["current_revision"], "3");
    }

    #[tokio::test]
    async fn storage_faults_are_classified_by_stage_and_certainty() {
        use nofy_agent_runtime::{StorageFailure, StorageFailureKind as Kind, StoragePhase};
        for (kind, phase, status, code) in [
            (Kind::Busy, StoragePhase::Operation, 503, "busy"),
            (
                Kind::Unavailable,
                StoragePhase::Operation,
                503,
                "unavailable",
            ),
            (Kind::Fault, StoragePhase::Operation, 500, "storage_fault"),
            (
                Kind::CommitUnknown,
                StoragePhase::Commit,
                503,
                "result_unconfirmed",
            ),
            (
                Kind::FenceLost,
                StoragePhase::Operation,
                409,
                "runtime_conflict",
            ),
            (Kind::Conflict, StoragePhase::Operation, 409, "conflict"),
        ] {
            let fault = StorageFailure::new(kind, phase, "network", "safe diagnostic");
            let (actual, body) = answer(HostError::Runtime(fault.clone().into())).await;
            assert_eq!(actual, status);
            assert_eq!(body["error"]["code"], code);
            assert_eq!(body["error"]["details"]["kind"], json!(kind));
            assert_eq!(body["error"]["details"]["phase"], json!(phase));
            let (wrapped, body) =
                answer(HostError::Control(ControlError::Runtime(fault.into()))).await;
            assert_eq!(wrapped, status);
            assert_eq!(body["error"]["code"], code);
        }
    }

    #[tokio::test]
    async fn contextual_placement_readonly_and_physical_readonly_remain_distinct() {
        use nofy_agent_runtime::{StorageFailure, StorageFailureKind as Kind, StoragePhase};
        for (kind, status, code) in [
            (Kind::PlacementReadOnly, 409, "runtime_conflict"),
            (Kind::Fault, 500, "storage_fault"),
        ] {
            let fault = StorageFailure::new(kind, StoragePhase::Operation, "sqlite", "fixture")
                .with_native_code("8");
            let (actual, body) = answer(HostError::Runtime(fault.into())).await;
            assert_eq!(actual, status);
            assert_eq!(body["error"]["code"], code);
            assert_eq!(body["error"]["details"]["kind"], json!(kind));
            assert_eq!(body["error"]["details"]["native_code"], "8");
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
}
