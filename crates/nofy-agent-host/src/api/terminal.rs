//! Interactive terminal operation route (`POST /api/v1/terminal`, `terminal.op`).

use super::*;
use crate::loader::factories::sessions::ProcessSession;
use nofy_agent_runtime::registry::ModuleRef;
use nofy_protocol::{ModuleRefDto, TerminalActionKind};
use std::collections::BTreeMap;

pub(super) fn router() -> Router<KernelHost> {
    Router::new().route("/api/v1/terminal", post(execute))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TerminalWire {
    release: String,
    module_ref: ModuleRefDto,
    owner: String,
    op: TerminalActionKind,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    input: Option<String>,
    #[serde(default)]
    command_id: Option<String>,
    #[serde(default)]
    after: Option<u64>,
    #[serde(default)]
    limit: Option<u64>,
    #[serde(default)]
    cols: Option<u16>,
    #[serde(default)]
    rows: Option<u16>,
    #[serde(default)]
    program: Option<String>,
    #[serde(default)]
    args: Option<Vec<String>>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    env: Option<BTreeMap<String, String>>,
    #[serde(default)]
    survive_host_restart: Option<bool>,
    #[serde(default)]
    stderr_cursor: Option<u64>,
    #[serde(default)]
    wait_ms: Option<u64>,
    #[serde(default)]
    eof: Option<bool>,
}

fn build_action_value(request: &TerminalWire) -> Result<Value> {
    // Process launch parameters are fixed by the published resource module.
    if request.program.is_some()
        || request.args.is_some()
        || request.cwd.is_some()
        || request.env.is_some()
    {
        return Err(HostError::Invalid(
            "terminal process program/args/cwd/env are declared by the published resource".into(),
        ));
    }
    let mut map = serde_json::Map::new();
    match request.op {
        TerminalActionKind::Start => {
            map.insert("op".into(), json!("start"));
            let start_id = request
                .command_id
                .clone()
                .or_else(|| request.session_id.clone())
                .unwrap_or_else(|| format!("term-{}", uuid::Uuid::now_v7()));
            map.insert("start_id".into(), json!(start_id));
            if let Some(survive) = request.survive_host_restart {
                map.insert("survive_host_restart".into(), json!(survive));
            }
        }
        TerminalActionKind::Poll => {
            map.insert("op".into(), json!("poll"));
            let session_id = request
                .session_id
                .as_deref()
                .ok_or_else(|| HostError::Invalid("terminal poll requires session_id".into()))?;
            map.insert("session_id".into(), json!(session_id));
            if let Some(after) = request.after {
                map.insert("stdout_cursor".into(), json!(after));
            }
            if let Some(stderr_cursor) = request.stderr_cursor {
                map.insert("stderr_cursor".into(), json!(stderr_cursor));
            }
            if let Some(limit) = request.limit {
                map.insert("limit".into(), json!(limit));
            }
            if let Some(wait_ms) = request.wait_ms {
                map.insert("wait_ms".into(), json!(wait_ms));
            }
        }
        TerminalActionKind::Write => {
            map.insert("op".into(), json!("write"));
            let session_id = request
                .session_id
                .as_deref()
                .ok_or_else(|| HostError::Invalid("terminal write requires session_id".into()))?;
            let command_id = request
                .command_id
                .clone()
                .unwrap_or_else(|| format!("tw-{}", uuid::Uuid::now_v7()));
            map.insert("session_id".into(), json!(session_id));
            map.insert("command_id".into(), json!(command_id));
            if let Some(text) = &request.input {
                map.insert("text".into(), json!(text));
            }
            if let Some(eof) = request.eof {
                map.insert("eof".into(), json!(eof));
            }
        }
        TerminalActionKind::Resize => {
            map.insert("op".into(), json!("resize"));
            let session_id = request
                .session_id
                .as_deref()
                .ok_or_else(|| HostError::Invalid("terminal resize requires session_id".into()))?;
            let rows = request
                .rows
                .ok_or_else(|| HostError::Invalid("terminal resize requires rows".into()))?;
            let cols = request
                .cols
                .ok_or_else(|| HostError::Invalid("terminal resize requires cols".into()))?;
            map.insert("session_id".into(), json!(session_id));
            map.insert("rows".into(), json!(rows));
            map.insert("columns".into(), json!(cols));
        }
        TerminalActionKind::Close => {
            map.insert("op".into(), json!("close"));
            let session_id = request
                .session_id
                .as_deref()
                .ok_or_else(|| HostError::Invalid("terminal close requires session_id".into()))?;
            map.insert("session_id".into(), json!(session_id));
        }
    }
    Ok(Value::Object(map))
}

async fn execute(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Json(request): Json<TerminalWire>,
) -> Result<Json<Value>> {
    host.auth.require(&headers, Scope::Execute)?;
    host.auth.require(&headers, Scope::Resources)?;
    valid_owner(&request.owner)?;
    let action = build_action_value(&request)?;
    nofy_agent_runtime::settings::validate_json_value(
        &crate::loader::factories::sessions::terminal_schema(),
        &action,
    )?;
    let bundle = host.control.export(&request.release).await?;
    let registry = host.registry.clone();
    let module = ModuleRef {
        id: request.module_ref.id,
        version: request.module_ref.version,
    };
    let resource = tokio::task::spawn_blocking(move || -> Result<Arc<ProcessSession>> {
        let compiled = bundle.restore(&registry)?;
        let resolved = compiled.registry().resolve(std::slice::from_ref(&module))?;
        let Some(nofy_agent_runtime::registry::ModuleInstance::Resource(handle)) =
            resolved.instances.get(&module)
        else {
            return Err(HostError::Invalid(
                "terminal module must be a published process_session resource".into(),
            ));
        };
        handle
            .get::<ProcessSession>()
            .ok_or_else(|| HostError::Invalid("terminal resource has a different type".into()))
    })
    .await
    .map_err(|e| HostError::Unavailable(e.to_string()))??;
    Ok(Json(
        resource
            .operation(&format!("operator:{}", request.owner), &action)
            .await?,
    ))
}

/// The owner label is stored in session records and audit output, so it is a
/// short printable token. It is only ever used under the reserved
/// `operator:` namespace and never selects another principal's sessions.
fn valid_owner(owner: &str) -> Result<()> {
    if owner.is_empty()
        || owner.len() > 128
        || !owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:@-".contains(&b))
    {
        return Err(HostError::Invalid(
            "terminal owner must be 1..128 characters from [A-Za-z0-9._:@-]".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod owner_tests {
    use super::valid_owner;

    #[test]
    fn owner_labels_are_bounded_printable_tokens() {
        for ok in [
            "development",
            "operator-test",
            "alice@host:1",
            &"a".repeat(128),
        ] {
            assert!(valid_owner(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "has space",
            "line\nbreak",
            "ctl\u{7}",
            "中文",
            &"a".repeat(129),
        ] {
            assert!(valid_owner(bad).is_err(), "{bad:?}");
        }
    }
}
