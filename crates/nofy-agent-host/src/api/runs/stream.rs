//! Run observation: long-poll wait (`run.wait`: `events`/`changes`/`settled`)
//! and SSE event stream (`GET /api/v1/runs/{id}/stream`) with bounded concurrency.

use super::{inspect::inspect_run, managed, resolve_root_id};
use crate::api::{protocol::EventPage, *};
use axum::response::sse::{Event, KeepAlive, Sse};
use nofy_agent_runtime::supervisor::jobs::JobStatus;
use nofy_protocol::{ExactU64, RunInspectView, RunWaitInput, RunWaitMode};
use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{Arc, Mutex},
    time::Duration,
};

pub(super) const MAX_GLOBAL_RUN_STREAMS: usize = 128;
pub(super) const MAX_STREAMS_PER_RUN: usize = 16;
const MAX_RUN_STREAM_LIFETIME: Duration = Duration::from_secs(3600);
const MAX_WAIT_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_WAIT_TIMEOUT_MS: u64 = 15_000;

#[derive(Default)]
pub(super) struct RunStreamCounts {
    pub(super) total: usize,
    pub(super) per_run: HashMap<String, usize>,
}

pub(super) struct RunStreamLimiter {
    max_global: usize,
    max_per_run: usize,
    pub(super) state: Mutex<RunStreamCounts>,
}

pub(super) struct RunStreamPermit {
    limiter: Arc<RunStreamLimiter>,
    run_id: String,
}

impl RunStreamLimiter {
    pub(super) fn new(max_global: usize, max_per_run: usize) -> Self {
        Self {
            max_global,
            max_per_run,
            state: Mutex::new(RunStreamCounts::default()),
        }
    }

    pub(super) fn try_acquire(self: &Arc<Self>, run_id: &str) -> Result<RunStreamPermit> {
        let mut counts = self
            .state
            .lock()
            .map_err(|_| HostError::Unavailable("run stream limiter lock poisoned".into()))?;
        if counts.total >= self.max_global {
            return Err(HostError::Unavailable(
                "too many concurrent run event streams".into(),
            ));
        }
        let current_run = counts.per_run.get(run_id).copied().unwrap_or(0);
        if current_run >= self.max_per_run {
            return Err(HostError::Unavailable(
                "too many concurrent event streams for this run".into(),
            ));
        }
        counts.total += 1;
        *counts.per_run.entry(run_id.to_owned()).or_insert(0) += 1;
        Ok(RunStreamPermit {
            limiter: self.clone(),
            run_id: run_id.to_owned(),
        })
    }
}

impl Drop for RunStreamPermit {
    fn drop(&mut self) {
        if let Ok(mut counts) = self.limiter.state.lock() {
            counts.total = counts.total.saturating_sub(1);
            if let Some(count) = counts.per_run.get_mut(&self.run_id) {
                if *count <= 1 {
                    counts.per_run.remove(&self.run_id);
                } else {
                    *count -= 1;
                }
            }
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct RunWaitQuery {
    #[serde(deserialize_with = "empty_str_as_none")]
    session_id: Option<String>,
    #[serde(deserialize_with = "empty_str_as_none")]
    mode: Option<String>,
    #[serde(deserialize_with = "empty_str_as_none")]
    after: Option<String>,
    #[serde(deserialize_with = "empty_str_as_none_u64")]
    limit: Option<u64>,
    #[serde(deserialize_with = "empty_str_as_none_u64")]
    timeout_ms: Option<u64>,
    #[serde(deserialize_with = "empty_str_as_none")]
    work_ids: Option<String>,
}

pub(super) async fn wait_http(
    State(host): State<KernelHost>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<RunWaitQuery>,
) -> Result<Json<Value>> {
    host.auth.require(&headers, Scope::Read)?;
    let run_id = (id != "_").then_some(id);
    let mode: RunWaitMode = parse_query_enum(query.mode.as_deref(), "run wait mode")?;
    let work_ids = query.work_ids.map(|raw| {
        raw.split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>()
    });
    let input = RunWaitInput {
        run_id,
        session_id: query.session_id,
        mode: Some(mode),
        after: query.after,
        limit: query.limit,
        timeout_ms: query.timeout_ms,
        work_ids,
    };
    wait_run_in_process(&host, input).await.map(Json)
}

async fn run_is_settled(
    store: &dyn nofy_agent_runtime::runtime_contract::RuntimeQueries,
    root_id: &str,
) -> Result<bool> {
    let run = managed(store, root_id).await?;
    if matches!(run.status, JobStatus::Queued | JobStatus::Running) {
        return Ok(false);
    }
    let pending_actions = store.pending_managed_actions(256).await?;
    if pending_actions
        .iter()
        .any(|rec| rec.action.run_id == root_id && !rec.finished)
    {
        return Ok(false);
    }
    if let Some(rec) = store.execution_record(root_id).await?
        && rec.status == "running"
    {
        return Ok(false);
    }
    Ok(true)
}

/// Wait for run events, work-tree changes, or terminal settlement in-process.
pub(crate) async fn wait_run_in_process(host: &KernelHost, input: RunWaitInput) -> Result<Value> {
    let mode = input.mode.unwrap_or(RunWaitMode::Settled);
    let timeout_ms = input.timeout_ms.unwrap_or(DEFAULT_WAIT_TIMEOUT_MS);
    if timeout_ms > MAX_WAIT_TIMEOUT_MS {
        return Err(HostError::Invalid(format!(
            "timeout_ms must be <= {MAX_WAIT_TIMEOUT_MS}"
        )));
    }
    let timeout = Duration::from_millis(timeout_ms);
    let deadline = tokio::time::Instant::now() + timeout;

    match mode {
        RunWaitMode::Events => wait_for_events(host, input, deadline).await,
        RunWaitMode::Changes => wait_for_changes(host, input, timeout).await,
        RunWaitMode::Settled => wait_for_settled(host, input, deadline).await,
    }
}

async fn wait_for_events(
    host: &KernelHost,
    input: RunWaitInput,
    deadline: tokio::time::Instant,
) -> Result<Value> {
    let run_id = input
        .run_id
        .as_deref()
        .ok_or_else(|| HostError::Invalid("run.wait mode=events requires run_id".into()))?;
    let root_id = resolve_root_id(host.runtime_queries(), run_id).await?;
    managed(host.runtime_queries(), &root_id).await?;
    let after = match input.after.as_deref() {
        None | Some("") => 0,
        Some(raw) => ExactU64::parse_cursor(raw)
            .map(ExactU64::value)
            .map_err(|_| HostError::Invalid("invalid event cursor".into()))?,
    };
    let limit = usize::try_from(input.limit.unwrap_or(100))
        .map_err(|_| HostError::Invalid("invalid event limit".into()))?;
    if !(1..=1000).contains(&limit) {
        return Err(HostError::Invalid(
            "event page limit must be 1..=1000".into(),
        ));
    }
    let mut changes = host.runtime.watch_run(&root_id)?;
    loop {
        let observed = *changes.borrow_and_update();
        let events =
            nofy_agent_runtime::events::read_history_page(&host.runtime, &root_id, after, limit)
                .await?;
        if !events.is_empty() || tokio::time::Instant::now() >= deadline {
            let next_cursor = ExactU64::new(events.last().map_or(after, |e| e.cursor));
            return Ok(json!({
                "mode": "events",
                "run_id": root_id,
                "events": events,
                "next_cursor": next_cursor,
            }));
        }
        if *changes.borrow_and_update() != observed {
            continue;
        }
        tokio::select! {
            biased;
            _ = host.stop.cancelled() => {
                return Ok(json!({
                    "mode": "events",
                    "run_id": root_id,
                    "events": [],
                    "next_cursor": ExactU64::new(after),
                }));
            }
            _ = tokio::time::sleep_until(deadline) => {}
            res = changes.changed() => {
                if res.is_err() {
                    return Ok(json!({
                        "mode": "events",
                        "run_id": root_id,
                        "events": [],
                        "next_cursor": ExactU64::new(after),
                    }));
                }
            }
        }
    }
}

async fn wait_for_changes(
    host: &KernelHost,
    input: RunWaitInput,
    timeout: Duration,
) -> Result<Value> {
    let limit = usize::try_from(input.limit.unwrap_or(64))
        .map_err(|_| HostError::Invalid("invalid changes limit".into()))?;
    let work_ids = input.work_ids.unwrap_or_default();
    if let Some(run_id) = &input.run_id {
        let root_id = resolve_root_id(host.runtime_queries(), run_id).await?;
        managed(host.runtime_queries(), &root_id).await?;
        let changes = host
            .runtime_queries()
            .wait_work(false, &root_id, input.after, work_ids, limit, timeout)
            .await?;
        return serde_json::to_value(changes).map_err(|e| HostError::Unavailable(e.to_string()));
    }
    if let Some(session_id) = &input.session_id {
        sessions::session_state(host, session_id).await?;
        let changes = host
            .runtime_queries()
            .wait_work(true, session_id, input.after, work_ids, limit, timeout)
            .await?;
        return serde_json::to_value(changes).map_err(|e| HostError::Unavailable(e.to_string()));
    }
    Err(HostError::Invalid(
        "run.wait mode=changes requires run_id or session_id".into(),
    ))
}

async fn wait_for_settled(
    host: &KernelHost,
    input: RunWaitInput,
    deadline: tokio::time::Instant,
) -> Result<Value> {
    let run_id = input
        .run_id
        .as_deref()
        .ok_or_else(|| HostError::Invalid("run.wait mode=settled requires run_id".into()))?;
    let root_id = resolve_root_id(host.runtime_queries(), run_id).await?;
    managed(host.runtime_queries(), &root_id).await?;
    let mut workspace = host.runtime.observe_workspace();
    let mut run_watch = host.runtime.watch_run(&root_id)?;
    loop {
        let obs_ws = *workspace.borrow_and_update();
        let obs_run = *run_watch.borrow_and_update();
        let settled = run_is_settled(host.runtime_queries(), &root_id).await?;
        if settled || tokio::time::Instant::now() >= deadline {
            let status = inspect_run(&host.runtime, &root_id, RunInspectView::Status).await?;
            return Ok(json!({
                "mode": "settled",
                "settled": settled,
                "run_id": root_id,
                "status": status,
            }));
        }
        if *workspace.borrow_and_update() != obs_ws || *run_watch.borrow_and_update() != obs_run {
            continue;
        }
        let next_poll = deadline.min(tokio::time::Instant::now() + Duration::from_millis(200));
        tokio::select! {
            biased;
            _ = host.stop.cancelled() => {
                let status = inspect_run(&host.runtime, &root_id, RunInspectView::Status).await?;
                return Ok(json!({
                    "mode": "settled",
                    "settled": false,
                    "run_id": root_id,
                    "status": status,
                }));
            }
            _ = tokio::time::sleep_until(next_poll) => {}
            _ = workspace.changed() => {}
            _ = run_watch.changed() => {}
        }
    }
}

pub(super) async fn stream_http(
    State(host): State<KernelHost>,
    axum::Extension(limiter): axum::Extension<Arc<RunStreamLimiter>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(page): Query<EventPage>,
) -> Result<Response> {
    host.auth.require(&headers, Scope::Read)?;
    let root_id = resolve_root_id(host.runtime_queries(), &id).await?;
    managed(host.runtime_queries(), &root_id).await?;
    let after = page.resume_after(&headers)?;
    let permit = limiter.try_acquire(&root_id)?;
    Ok(
        build_run_stream(host, root_id, page, after, permit, MAX_RUN_STREAM_LIFETIME)?
            .into_response(),
    )
}

pub(super) fn build_run_stream(
    host: KernelHost,
    id: String,
    page: EventPage,
    after: u64,
    permit: RunStreamPermit,
    max_lifetime: Duration,
) -> Result<Sse<impl futures::Stream<Item = std::result::Result<Event, Infallible>>>> {
    let mut changes = host.runtime.watch_run(&id)?;
    let frames = async_stream::stream! {
        let _permit = permit;
        let deadline = tokio::time::Instant::now() + max_lifetime;
        let mut after = after;
        loop {
            if tokio::time::Instant::now() >= deadline {
                return;
            }
            let observed = *changes.borrow_and_update();
            let events = tokio::select! {
                biased;
                _ = host.stop.cancelled() => return,
                _ = tokio::time::sleep_until(deadline) => return,
                result = nofy_agent_runtime::events::read_history_page(&host.runtime, &id, after, page.limit) => result,
            };
            match events {
                Ok(events) => {
                    if events.is_empty() {
                        if *changes.borrow_and_update() == observed {
                            loop {
                                tokio::select! {
                                    biased;
                                    _ = host.stop.cancelled() => return,
                                    _ = tokio::time::sleep_until(deadline) => return,
                                    result = changes.changed() => {
                                        if result.is_err() {
                                            return;
                                        }
                                    }
                                }
                                if *changes.borrow_and_update() != observed {
                                    break;
                                }
                            }
                        }
                        let batch_until = deadline
                            .min(tokio::time::Instant::now() + Duration::from_millis(100));
                        tokio::select! {
                            biased;
                            _ = host.stop.cancelled() => return,
                            _ = tokio::time::sleep_until(batch_until) => {},
                        }
                        continue;
                    }
                    for event in events {
                        match serde_json::to_string(&event) {
                            Ok(data) => {
                                after = event.cursor;
                                yield Ok::<_, Infallible>(
                                    Event::default()
                                        .id(after.to_string())
                                        .event("runtime")
                                        .data(data),
                                );
                            }
                            Err(_) => {
                                yield Ok(Event::default().event("error").data(json!({
                                    "error":{"code":"unavailable","message":"committed event could not be serialized","details":{"origin":"observer_stream","reason":"history_encoding","last_cursor":after.to_string()}}
                                }).to_string()));
                                return;
                            }
                        }
                    }
                }
                Err(error) => {
                    // Reuse the canonical Host error projection (typed storage,
                    // conflicts etc.) without confusing observation with run execution.
                    let response = HostError::from(error).into_response();
                    let mut diagnostic = match axum::body::to_bytes(response.into_body(), 64 * 1024).await {
                        Ok(bytes) => serde_json::from_slice::<Value>(&bytes).ok(),
                        Err(_) => None,
                    }.unwrap_or_else(|| json!({"error":{"code":"unavailable","message":"committed event history could not be read"}}));
                    if let Some(err) = diagnostic.get_mut("error").and_then(Value::as_object_mut) {
                        let detail = err.entry("details").or_insert_with(|| json!({}));
                        if let Some(detail) = detail.as_object_mut() {
                            detail.insert("origin".into(), json!("observer_stream"));
                            detail.insert("last_cursor".into(), json!(after.to_string()));
                        }
                    }
                    yield Ok(Event::default().event("error").data(diagnostic.to_string()));
                    return;
                }
            }
        }
    };
    Ok(Sse::new(frames).keep_alive(KeepAlive::new().interval(Duration::from_secs(10))))
}
