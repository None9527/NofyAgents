//! Policy inspection and approval grant revocation routes:
//! `POST /api/v1/policy/inspect` (`policy.inspect`) and
//! `POST /api/v1/policy/grants/{id}/revoke` (`policy.revoke`).

use super::*;
use nofy_agent_runtime::runtime_contract::ApprovalLifecycle;
use nofy_protocol::{ExactU64, PolicyInspectInput, PolicyInspectMode};

pub(super) fn router() -> Router<KernelHost> {
    Router::new()
        .route("/api/v1/policy/inspect", post(inspect))
        .route("/api/v1/policy/grants/{id}/revoke", post(revoke))
}

async fn inspect(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Json(input): Json<PolicyInspectInput>,
) -> Result<Json<Value>> {
    host.auth.require(&headers, Scope::Read)?;
    match input.mode.unwrap_or(PolicyInspectMode::Grants) {
        PolicyInspectMode::Grants => {
            let after = input.after.unwrap_or_default();
            let limit = usize::try_from(input.limit.unwrap_or(64))
                .map_err(|_| HostError::Invalid("invalid grant page limit".into()))?;
            let include_revoked = input.include_revoked.unwrap_or(false);
            let grants = host
                .runtime_queries()
                .approval_grants(&after, limit, include_revoked)
                .await?;
            Ok(Json(json!({
                "mode": "grants",
                "grants": grants,
            })))
        }
        PolicyInspectMode::AnalyzeCommand => {
            let command = input.command.ok_or_else(|| {
                HostError::Invalid("policy.inspect mode=analyze_command requires command".into())
            })?;
            let analysis = nofy_agent_runtime::policy::command::analyze_command(&command.0)?;
            Ok(Json(json!({
                "mode": "analyze_command",
                "analysis": analysis,
            })))
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyRevokeWire {
    #[serde(default)]
    grant_id: Option<String>,
    expected_revision: ExactU64,
    #[serde(default)]
    idempotency_key: Option<String>,
}

async fn revoke(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(request): Json<PolicyRevokeWire>,
) -> Result<Json<Value>> {
    host.auth.require(&headers, Scope::Execute)?;
    if let Some(body_id) = &request.grant_id {
        sessions::same_id(&id, body_id)?;
    }
    let command_id = request
        .idempotency_key
        .unwrap_or_else(|| format!("revoke-{}", uuid::Uuid::now_v7()));
    let grant = host
        .runtime
        .revoke_approval(&id, request.expected_revision.value(), &command_id)
        .await?;
    serde_json::to_value(grant)
        .map(Json)
        .map_err(|e| HostError::Unavailable(e.to_string()))
}
