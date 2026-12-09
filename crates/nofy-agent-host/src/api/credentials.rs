//! Private live credential routes (`credential.{list,put,delete}`).
//! Values are never echoed in responses or sanitized parsing errors.

use super::*;
use crate::credentials::{CredentialMetadata, CredentialView, FileCredentials};
use axum::body::Bytes;
use nofy_protocol::ExactU64;
use std::sync::Arc;

pub(super) fn router() -> Router<KernelHost> {
    Router::new()
        .route("/api/v1/credentials", get(list))
        .route(
            "/api/v1/credentials/{reference}",
            put(put_secret).delete(delete_secret),
        )
        .layer(DefaultBodyLimit::max(32 * 1024))
}

fn store(host: &KernelHost) -> Result<Arc<FileCredentials>> {
    host.credentials
        .clone()
        .ok_or_else(|| HostError::Unavailable("credential management is not installed".into()))
}

async fn list(State(host): State<KernelHost>, headers: HeaderMap) -> Result<Json<CredentialView>> {
    host.auth.require(&headers, Scope::Resources)?;
    Ok(Json(store(&host)?.inspect().await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateWire {
    #[serde(default)]
    expected_revision: Option<ExactU64>,
    value: String,
}

async fn put_secret(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Path(reference): Path<String>,
    Json(value): Json<Value>,
) -> Result<Json<CredentialMetadata>> {
    host.auth.require(&headers, Scope::Resources)?;
    // Sanitized typed decoding never echoes an invalid credential value.
    let update: UpdateWire = serde_json::from_value(value)
        .map_err(|_| HostError::Invalid("invalid credential update".into()))?;
    let creds = store(&host)?;
    let expected = match update.expected_revision {
        Some(rev) => (rev.value() != 0).then_some(rev.value()),
        None => creds
            .inspect()
            .await?
            .entries
            .get(&reference)
            .map(|entry| entry.revision),
    };
    Ok(Json(
        creds.set(&reference, expected, Some(update.value)).await?,
    ))
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct DeleteQuery {
    #[serde(deserialize_with = "empty_str_as_none")]
    expected_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteBody {
    expected_revision: ExactU64,
}

async fn delete_secret(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Path(reference): Path<String>,
    Query(query): Query<DeleteQuery>,
    body: Bytes,
) -> Result<Json<CredentialMetadata>> {
    host.auth.require(&headers, Scope::Resources)?;
    let revision = if let Some(raw) = query.expected_revision.as_deref() {
        ExactU64::parse_canonical(raw)
            .map_err(|_| HostError::Invalid("invalid expected_revision query parameter".into()))?
    } else if !body.is_empty() {
        let parsed: DeleteBody = serde_json::from_slice(&body)
            .map_err(|_| HostError::Invalid("invalid credential deletion body".into()))?;
        parsed.expected_revision
    } else {
        return Err(HostError::Invalid(
            "credential deletion requires an explicit expected_revision".into(),
        ));
    };
    let expected = (revision.value() != 0).then_some(revision.value());
    Ok(Json(store(&host)?.set(&reference, expected, None).await?))
}
