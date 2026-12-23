//! Unified kernel & extension resource routes:
//! `POST /api/v1/resources/inspect` (`resource.inspect`) and
//! `POST /api/v1/resources/apply` (`resource.apply`).

use super::*;
use crate::loader::{
    images::RuntimeImage,
    lifecycle::CacheCommand,
    prompts::PromptRequest,
    references::ReferenceRequest,
    sources::{AcquireImage, SourcePolicy},
    unload::{UnloadCommand, UnloadRequest},
};
use nofy_agent_runtime::artifact::ArtifactBundle;
use nofy_protocol::{ExactU64, ResourceApplyInput, ResourceInspectInput};

pub(super) fn router() -> Router<KernelHost> {
    Router::new()
        .route("/api/v1/resources/inspect", post(inspect))
        .route("/api/v1/resources/apply", post(apply))
}

fn to_json<T: Serialize>(value: T) -> Result<Json<Value>> {
    serde_json::to_value(value)
        .map(Json)
        .map_err(|e| HostError::Unavailable(e.to_string()))
}

fn parse_revision(raw: &str, label: &str) -> Result<u64> {
    ExactU64::parse_canonical(raw)
        .map(ExactU64::value)
        .map_err(|_| HostError::Invalid(format!("invalid {label} revision")))
}

fn decode_obj<T: serde::de::DeserializeOwned>(
    obj: Option<nofy_protocol::JsonObject>,
    missing_msg: &str,
) -> Result<T> {
    let map = obj.ok_or_else(|| HostError::Invalid(missing_msg.into()))?;
    serde_json::from_value(Value::Object(map.0)).map_err(|e| HostError::Invalid(e.to_string()))
}

fn limit_usize(raw: Option<u64>, default: usize) -> Result<usize> {
    match raw {
        None => Ok(default),
        Some(v) => usize::try_from(v).map_err(|_| HostError::Invalid("limit out of range".into())),
    }
}

async fn inspect(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Json(raw): Json<Value>,
) -> Result<Json<Value>> {
    host.auth.require(&headers, Scope::Read)?;
    let input: ResourceInspectInput =
        serde_json::from_value(raw.clone()).map_err(|e| HostError::Invalid(e.to_string()))?;
    let after = input.after.unwrap_or_default();

    match input.kind.as_str() {
        "artifacts" => {
            let store = host.loader.artifacts.clone();
            if let Some(digest) = input.id {
                let bundle = tokio::task::spawn_blocking(move || store.get(&digest))
                    .await
                    .map_err(|e| HostError::Unavailable(e.to_string()))??;
                to_json(bundle)
            } else {
                let limit = limit_usize(input.limit, 100)?;
                let items = tokio::task::spawn_blocking(move || store.list(&after, limit))
                    .await
                    .map_err(|e| HostError::Unavailable(e.to_string()))??;
                to_json(items)
            }
        }
        "images" => {
            let store = host.loader.images.clone();
            if let Some(digest) = input.id {
                let _permit = backpressure::acquire_management_work(&host, "image read").await?;
                let image = tokio::task::spawn_blocking(move || store.get(&digest))
                    .await
                    .map_err(|e| HostError::Unavailable(e.to_string()))??;
                to_json(image)
            } else {
                let limit = limit_usize(input.limit, 8)?;
                let items = tokio::task::spawn_blocking(move || store.list(&after, limit))
                    .await
                    .map_err(|e| HostError::Unavailable(e.to_string()))??;
                to_json(items)
            }
        }
        "runtimes" => {
            host.auth.require(&headers, Scope::Resources)?;
            let _permit = backpressure::acquire_management_work(&host, "runtime probe").await?;
            let loader = host.loader.clone();
            let probed = tokio::task::spawn_blocking(move || loader.probe())
                .await
                .map_err(|e| HostError::Unavailable(e.to_string()))??;
            Ok(Json(probed))
        }
        "sources" => {
            let store = host.loader.sources.clone();
            if let Some(id) = input.id {
                let entry = tokio::task::spawn_blocking(move || store.get(&id))
                    .await
                    .map_err(|e| HostError::Unavailable(e.to_string()))??;
                to_json(entry)
            } else {
                let limit = limit_usize(input.limit, 16)?;
                let page = tokio::task::spawn_blocking(move || store.list(&after, limit))
                    .await
                    .map_err(|e| HostError::Unavailable(e.to_string()))??;
                to_json(page)
            }
        }
        "acquisitions" => {
            let store = host.loader.sources.clone();
            if let Some(id) = input.id {
                let acq = tokio::task::spawn_blocking(move || store.acquisition(&id))
                    .await
                    .map_err(|e| HostError::Unavailable(e.to_string()))??;
                to_json(acq)
            } else {
                let limit = limit_usize(input.limit, 16)?;
                let page = tokio::task::spawn_blocking(move || store.acquisitions(&after, limit))
                    .await
                    .map_err(|e| HostError::Unavailable(e.to_string()))??;
                to_json(page)
            }
        }
        "loader" => match input.action.as_deref() {
            None | Some("cache") => {
                let cache = host.loader.cache.clone();
                if let Some(rev_str) = input.id {
                    let rev = parse_revision(&rev_str, "cache receipt")?;
                    let receipt = tokio::task::spawn_blocking(move || cache.receipt(rev))
                        .await
                        .map_err(|e| HostError::Unavailable(e.to_string()))??;
                    to_json(receipt)
                } else {
                    let _permit =
                        backpressure::acquire_management_work(&host, "cache inspect").await?;
                    let limit = limit_usize(input.limit, 8)?;
                    let view = tokio::task::spawn_blocking(move || cache.inspect(&after, limit))
                        .await
                        .map_err(|e| HostError::Unavailable(e.to_string()))??;
                    to_json(view)
                }
            }
            Some("references") => {
                let _permit =
                    backpressure::acquire_management_work(&host, "reference inspect").await?;
                let req: ReferenceRequest = decode_obj(
                    input.params.or(input.selector),
                    "loader references inspect requires params.objects",
                )?;
                to_json(host.inspect_references(req).await?)
            }
            Some("unload_status") => {
                let store = host.loader.unload.clone();
                let status = tokio::task::spawn_blocking(move || store.status())
                    .await
                    .map_err(|e| HostError::Unavailable(e.to_string()))??;
                to_json(status)
            }
            Some("unload_plan") => {
                let req: UnloadRequest = decode_obj(
                    input.params.or(input.selector),
                    "loader unload_plan requires params.objects",
                )?;
                to_json(host.plan_unload(req).await?)
            }
            Some("unload_receipt") => {
                let rev_str = input
                    .id
                    .as_deref()
                    .ok_or_else(|| HostError::Invalid("unload_receipt requires id".into()))?;
                let rev = parse_revision(rev_str, "unload receipt")?;
                let store = host.loader.unload.clone();
                let receipt = tokio::task::spawn_blocking(move || store.receipt(rev))
                    .await
                    .map_err(|e| HostError::Unavailable(e.to_string()))??;
                to_json(receipt)
            }
            Some(other) => Err(HostError::Invalid(format!(
                "unknown loader inspect action: {other}"
            ))),
        },
        "unload" => match input.action.as_deref() {
            None | Some("status") => {
                let store = host.loader.unload.clone();
                if let Some(rev_str) = input.id {
                    let rev = parse_revision(&rev_str, "unload receipt")?;
                    let receipt = tokio::task::spawn_blocking(move || store.receipt(rev))
                        .await
                        .map_err(|e| HostError::Unavailable(e.to_string()))??;
                    to_json(receipt)
                } else {
                    let status = tokio::task::spawn_blocking(move || store.status())
                        .await
                        .map_err(|e| HostError::Unavailable(e.to_string()))??;
                    to_json(status)
                }
            }
            Some("plan") => {
                let req: UnloadRequest = decode_obj(
                    input.params.or(input.selector),
                    "unload plan requires params.objects",
                )?;
                to_json(host.plan_unload(req).await?)
            }
            Some("receipt") => {
                let rev_str = input
                    .id
                    .as_deref()
                    .ok_or_else(|| HostError::Invalid("unload receipt requires id".into()))?;
                let rev = parse_revision(rev_str, "unload receipt")?;
                let store = host.loader.unload.clone();
                let receipt = tokio::task::spawn_blocking(move || store.receipt(rev))
                    .await
                    .map_err(|e| HostError::Unavailable(e.to_string()))??;
                to_json(receipt)
            }
            Some(other) => Err(HostError::Invalid(format!(
                "unknown unload inspect action: {other}"
            ))),
        },
        "runtime_storage" => {
            host.auth.require(&headers, Scope::Resources)?;
            match input.action.as_deref() {
                None | Some("status") => {
                    if let Some(id) = input.id {
                        let receipt = runtime_history::transfer_status(&host, id)
                            .await?
                            .ok_or(HostError::NotFound)?;
                        to_json(receipt)
                    } else {
                        to_json(runtime_history::inspect_view(&host).await?)
                    }
                }
                Some("transfer") => {
                    let id = input.id.ok_or_else(|| {
                        HostError::Invalid("runtime_storage transfer status requires id".into())
                    })?;
                    let receipt = runtime_history::transfer_status(&host, id)
                        .await?
                        .ok_or(HostError::NotFound)?;
                    to_json(receipt)
                }
                Some("plan") => {
                    let selection: runtime_history::Selection = decode_obj(
                        input.params.or(input.selector),
                        "runtime_storage plan requires params.{scope, target}",
                    )?;
                    to_json(runtime_history::plan_transfer(&host, selection).await?)
                }
                Some(other) => Err(HostError::Invalid(format!(
                    "unknown runtime_storage inspect action: {other}"
                ))),
            }
        }
        "budgets" => {
            let limit = limit_usize(input.limit, 32)?;
            if input.action.as_deref() == Some("operations") {
                let scope = decode_obj(input.params, "budget operations require a scope")?;
                return to_json(
                    host.runtime_queries()
                        .budget_operation_page(scope, after, limit)
                        .await?,
                );
            }
            to_json(host.runtime_queries().budget_page(&after, limit).await?)
        }
        "prompts" => match input.action.as_deref() {
            None | Some("status") => to_json(host.loader.prompt_status()),
            Some("preview") => {
                if host.stop.is_cancelled() {
                    return Err(HostError::Unavailable("host is shutting down".into()));
                }
                let permit =
                    Arc::new(backpressure::acquire_management_work(&host, "prompt preview").await?);
                let req: PromptRequest = decode_obj(
                    input.params,
                    "prompts preview requires params.{document, variables?, tools?}",
                )?;
                to_json(
                    host.loader
                        .render_prompt(req, host.stop.clone(), Some(permit))
                        .await?,
                )
            }
            Some(other) => Err(HostError::Invalid(format!(
                "unknown prompts inspect action: {other}"
            ))),
        },
        "scopes" => to_json(host.loader.scope_status()),
        "models" => to_json(host.loader.model_status()),
        "code" => to_json(host.loader.code_status()),
        other => {
            let handled = host
                .handle_extension_resource(&headers, false, &raw)
                .await?
                .ok_or_else(|| HostError::Invalid(format!("unsupported resource kind: {other}")))?;
            Ok(Json(handled))
        }
    }
}

async fn apply(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Json(raw): Json<Value>,
) -> Result<Json<Value>> {
    host.auth.require(&headers, Scope::Resources)?;
    let input: ResourceApplyInput =
        serde_json::from_value(raw.clone()).map_err(|e| HostError::Invalid(e.to_string()))?;

    match input.kind.as_str() {
        "artifacts" => {
            let bundle: ArtifactBundle =
                decode_obj(input.payload, "artifacts apply requires payload bundle")?;
            let store = host.loader.artifacts.clone();
            let info = tokio::task::spawn_blocking(move || store.put(bundle))
                .await
                .map_err(|e| HostError::Unavailable(e.to_string()))??;
            to_json(info)
        }
        "images" => {
            let _permit = backpressure::acquire_management_work(&host, "image upload").await?;
            let image: RuntimeImage =
                decode_obj(input.payload, "images apply requires payload image")?;
            let store = host.loader.images.clone();
            let info = tokio::task::spawn_blocking(move || store.put(image))
                .await
                .map_err(|e| HostError::Unavailable(e.to_string()))??;
            to_json(info)
        }
        "sources" => {
            let id = input
                .id
                .ok_or_else(|| HostError::Invalid("sources apply requires id".into()))?;
            let expected = input.expected_revision.map(ExactU64::value);
            let store = host.loader.sources.clone();
            match input.action.as_deref() {
                Some("delete") | Some("remove") => {
                    let res = tokio::task::spawn_blocking(move || store.set(&id, expected, None))
                        .await
                        .map_err(|e| HostError::Unavailable(e.to_string()))??;
                    to_json(res)
                }
                None | Some("put") | Some("set") => {
                    let payload = input.payload.ok_or_else(|| {
                        HostError::Invalid("sources apply requires payload policy".into())
                    })?;
                    let policy_val = match payload.0.get("policy") {
                        Some(nested) if payload.0.len() == 1 => nested.clone(),
                        _ => Value::Object(payload.0),
                    };
                    let policy: SourcePolicy = serde_json::from_value(policy_val)
                        .map_err(|e| HostError::Invalid(e.to_string()))?;
                    let res =
                        tokio::task::spawn_blocking(move || store.set(&id, expected, Some(policy)))
                            .await
                            .map_err(|e| HostError::Unavailable(e.to_string()))??;
                    to_json(res)
                }
                Some(other) => Err(HostError::Invalid(format!(
                    "unknown sources apply action: {other}"
                ))),
            }
        }
        "acquisitions" => {
            let command: AcquireImage = decode_obj(
                input.payload,
                "acquisitions apply requires payload AcquireImage",
            )?;
            let acq = host
                .loader
                .acquire_image(command, host.stop.clone())
                .await?;
            to_json(acq)
        }
        "loader" => match input.action.as_deref() {
            None | Some("collect") | Some("cache_collect") => {
                let _permit = backpressure::acquire_management_work(&host, "cache collect").await?;
                let mut map = input
                    .payload
                    .ok_or_else(|| HostError::Invalid("loader collect requires payload".into()))?
                    .0;
                if !map.contains_key("command_id")
                    && let Some(key) = input.idempotency_key
                {
                    map.insert("command_id".into(), json!(key));
                }
                if !map.contains_key("expected_revision")
                    && let Some(rev) = input.expected_revision
                {
                    map.insert("expected_revision".into(), json!(rev.value()));
                }
                let command: CacheCommand = serde_json::from_value(Value::Object(map))
                    .map_err(|e| HostError::Invalid(e.to_string()))?;
                let cache = host.loader.cache.clone();
                let receipt = tokio::task::spawn_blocking(move || cache.collect(command))
                    .await
                    .map_err(|e| HostError::Unavailable(e.to_string()))??;
                to_json(receipt)
            }
            Some("unload") => {
                let command = decode_unload_command(
                    input.payload,
                    input.idempotency_key,
                    input.expected_revision,
                )?;
                to_json(host.unload_objects(command).await?)
            }
            Some(other) => Err(HostError::Invalid(format!(
                "unknown loader apply action: {other}"
            ))),
        },
        "unload" => match input.action.as_deref() {
            Some("plan") => {
                let req: UnloadRequest =
                    decode_obj(input.payload, "unload plan requires payload.objects")?;
                to_json(host.plan_unload(req).await?)
            }
            None | Some("execute") | Some("unload") => {
                let command = decode_unload_command(
                    input.payload,
                    input.idempotency_key,
                    input.expected_revision,
                )?;
                to_json(host.unload_objects(command).await?)
            }
            Some(other) => Err(HostError::Invalid(format!(
                "unknown unload apply action: {other}"
            ))),
        },
        "runtime_storage" => match input.action.as_deref() {
            Some("plan") => {
                let selection: runtime_history::Selection = decode_obj(
                    input.payload.or(input.selector),
                    "runtime_storage plan requires payload.{scope, target}",
                )?;
                to_json(runtime_history::plan_transfer(&host, selection).await?)
            }
            Some("prepare") => {
                let mut map = input
                    .payload
                    .ok_or_else(|| {
                        HostError::Invalid("runtime_storage prepare requires payload".into())
                    })?
                    .0;
                if !map.contains_key("command_id")
                    && let Some(key) = input.idempotency_key
                {
                    map.insert("command_id".into(), json!(key));
                }
                let prep: runtime_history::Preparation = serde_json::from_value(Value::Object(map))
                    .map_err(|e| HostError::Invalid(e.to_string()))?;
                to_json(runtime_history::prepare_transfer(&host, prep).await?)
            }
            Some("apply") => {
                let mut map = input
                    .payload
                    .ok_or_else(|| {
                        HostError::Invalid("runtime_storage apply requires payload".into())
                    })?
                    .0;
                if !map.contains_key("command_id")
                    && let Some(key) = input.idempotency_key
                {
                    map.insert("command_id".into(), json!(key));
                }
                let cmd: runtime_history::Command = serde_json::from_value(Value::Object(map))
                    .map_err(|e| HostError::Invalid(e.to_string()))?;
                to_json(runtime_history::apply_transfer(&host, cmd).await?)
            }
            Some("abort") => {
                let mut map = input
                    .payload
                    .ok_or_else(|| {
                        HostError::Invalid("runtime_storage abort requires payload".into())
                    })?
                    .0;
                if !map.contains_key("command_id")
                    && let Some(key) = input.idempotency_key
                {
                    map.insert("command_id".into(), json!(key));
                }
                let cmd: runtime_history::Command = serde_json::from_value(Value::Object(map))
                    .map_err(|e| HostError::Invalid(e.to_string()))?;
                to_json(runtime_history::abort_transfer(&host, cmd).await?)
            }
            Some(other) => Err(HostError::Invalid(format!(
                "unknown runtime_storage apply action: {other}"
            ))),
            None => Err(HostError::Invalid(
                "runtime_storage apply requires action: plan|prepare|apply|abort".into(),
            )),
        },
        "prompts" => {
            if input.action.as_deref() == Some("preview") {
                if host.stop.is_cancelled() {
                    return Err(HostError::Unavailable("host is shutting down".into()));
                }
                let permit =
                    Arc::new(backpressure::acquire_management_work(&host, "prompt preview").await?);
                let req: PromptRequest = decode_obj(
                    input.payload,
                    "prompts preview requires payload.{document, variables?, tools?}",
                )?;
                to_json(
                    host.loader
                        .render_prompt(req, host.stop.clone(), Some(permit))
                        .await?,
                )
            } else {
                Err(HostError::Invalid(
                    "prompts resource only supports preview".into(),
                ))
            }
        }
        "scopes" | "models" | "code" => Err(HostError::Invalid(format!(
            "resource kind `{}` is read-only; use resource.inspect",
            input.kind
        ))),
        other => {
            let handled = host
                .handle_extension_resource(&headers, true, &raw)
                .await?
                .ok_or_else(|| HostError::Invalid(format!("unsupported resource kind: {other}")))?;
            Ok(Json(handled))
        }
    }
}

fn decode_unload_command(
    payload: Option<nofy_protocol::JsonObject>,
    idempotency_key: Option<String>,
    expected_revision: Option<ExactU64>,
) -> Result<UnloadCommand> {
    let mut map = payload
        .ok_or_else(|| HostError::Invalid("unload apply requires payload".into()))?
        .0;
    if !map.contains_key("command_id")
        && let Some(key) = idempotency_key
    {
        map.insert("command_id".into(), json!(key));
    }
    if !map.contains_key("expected_revision")
        && let Some(rev) = expected_revision
    {
        map.insert("expected_revision".into(), json!(rev.value()));
    }
    serde_json::from_value(Value::Object(map)).map_err(|e| HostError::Invalid(e.to_string()))
}
