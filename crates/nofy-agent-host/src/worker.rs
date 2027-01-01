use crate::*;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    time::{Duration, Instant},
};
use tokio::task::JoinSet;

const FALLBACK_POLL_INTERVAL: Duration = Duration::from_secs(2);
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(15);

pub(crate) async fn run(
    host: KernelHost,
    shutdown: CancellationToken,
    concurrency: usize,
) -> Result<()> {
    if !(1..=64).contains(&concurrency) {
        return Err(HostError::Invalid(
            "worker concurrency must be 1..=64".into(),
        ));
    }
    let mut tasks = JoinSet::new();
    let mut active = BTreeSet::new();
    let mut retry: BTreeMap<(String, Option<String>), Instant> = BTreeMap::new();
    let mut blocked = BTreeSet::new();
    let mut executing = HashMap::new();
    let mut poll_after = Instant::now();
    let mut changes = host.runtime.observe_workspace();
    let mut seen_runs = changes.borrow_and_update().runs;
    let mut tick = tokio::time::interval(FALLBACK_POLL_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let failure: Option<HostError> = 'worker: loop {
        let wait_runs = async {
            if changes
                .wait_for(|next| next.runs != seen_runs)
                .await
                .is_err()
            {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break None,
            _ = host.stop.cancelled() => break None,
            Some(result) = tasks.join_next_with_id(), if !tasks.is_empty() => {
                match result {
                    Ok((id, (run, action_id, result))) => {
                        executing.remove(&id);
                        active.remove(&run);
                        if let Err(error) = result {
                            eprintln!("managed run {run}: {error}");
                            if unknown_policy(&error) {
                                // If the durable attempted evaluation could
                                // not be persisted, do not auto-run it again
                                // in this Host. Only explicit recovery can clear it.
                                blocked.insert((run, action_id));
                            } else {
                                retry.insert((run, action_id), Instant::now() + Duration::from_secs(30));
                            }
                        } else if action_id.is_some() {
                            retry.remove(&(run.clone(), None));
                            blocked.remove(&(run, None));
                        }
                    }
                    Err(error) => {
                        if let Some((run, action_id)) = executing.remove(&error.id()) {
                            active.remove(&run);
                            eprintln!("managed run {run} worker task exited: {error}");
                            // Durable execution recovery owns any possibly
                            // committed effects; never retry a physical effect.
                            retry.insert((run, action_id), Instant::now() + Duration::from_secs(30));
                        } else {
                            break Some(HostError::Unavailable("worker task identity missing".into()));
                        }
                    }
                }
            }
            _ = host.wake.notified() => {}
            _ = wait_runs => {}
            _ = tick.tick() => {}
        }
        seen_runs = changes.borrow_and_update().runs;
        retry.retain(|_, at| *at > Instant::now());
        if Instant::now() < poll_after {
            continue;
        }
        let history = match host.backend.execution() {
            Ok(Some(history)) => history,
            Ok(None) => continue,
            Err(error) => break Some(error),
        };
        let mut cursor = 0;
        while tasks.len() < concurrency {
            let actions = match host
                .runtime_queries()
                .managed_action_heads(cursor, 256)
                .await
            {
                Ok(page) => page,
                Err(error) if poll_can_recover(&error) => {
                    eprintln!("runtime queue observation temporarily unavailable: {error}");
                    poll_after = Instant::now() + FALLBACK_POLL_INTERVAL;
                    continue 'worker;
                }
                Err(error) => break 'worker Some(error.into()),
            };
            if actions.is_empty() {
                break;
            }
            for (sequence, run, command) in actions {
                cursor = sequence;
                if tasks.len() >= concurrency {
                    break;
                }
                let retry_key = (run.clone(), Some(command.clone()));
                if active.contains(&run)
                    || retry.contains_key(&retry_key)
                    || blocked.contains(&retry_key)
                {
                    continue;
                }
                active.insert(run.clone());
                let host = host.clone();
                let history = history.clone();
                let task = tasks.spawn(async move {
                    let _history = history;
                    let result = async {
                        let _admitted = host
                            .admit(extension::AdmissionTarget::Execution {
                                run_id: &run,
                                action_id: Some(&command),
                            })
                            .await?;
                        host.supervisor
                            .execute_managed_action(&host.registry, &command)
                            .await
                            .map(|_| ())
                            .map_err(HostError::from)
                    }
                    .await;
                    (run, Some(command), result)
                });
                executing.insert(task.id(), retry_key);
            }
        }
        let mut cursor = 0;
        while tasks.len() < concurrency {
            let runs = match host
                .runtime_queries()
                .managed_queue_heads(cursor, 256)
                .await
            {
                Ok(page) => page,
                Err(error) if poll_can_recover(&error) => {
                    eprintln!("runtime queue observation temporarily unavailable: {error}");
                    poll_after = Instant::now() + FALLBACK_POLL_INTERVAL;
                    continue 'worker;
                }
                Err(error) => break 'worker Some(error.into()),
            };
            if runs.is_empty() {
                break;
            }
            for (sequence, id) in runs {
                cursor = sequence;
                if tasks.len() >= concurrency {
                    break;
                }
                let retry_key = (id.clone(), None);
                if active.contains(&id)
                    || retry.contains_key(&retry_key)
                    || blocked.contains(&retry_key)
                {
                    continue;
                }
                active.insert(id.clone());
                let host = host.clone();
                let history = history.clone();
                let task = tasks.spawn(async move {
                    let _history = history;
                    let result = async {
                        let _admitted = host
                            .admit(extension::AdmissionTarget::Execution {
                                run_id: &id,
                                action_id: None,
                            })
                            .await?;
                        host.supervisor
                            .execute_queue_head(&host.registry, &id)
                            .await
                            .map(|_| ())
                            .map_err(HostError::from)
                    }
                    .await;
                    (id, None, result)
                });
                executing.insert(task.id(), retry_key);
            }
        }
    };
    // Quiesce admissions in the server before requesting shutdown. In-flight
    // effects finish normally within a bounded drain window; forced termination
    // relies on durable recovery.
    host.shutdown();
    let drain = drain_tasks(&mut tasks, SHUTDOWN_DRAIN_TIMEOUT).await;
    if let Some(error) = failure {
        if let Err(cleanup) = drain {
            eprintln!("worker cleanup failed after original fault: {cleanup}");
        }
        Err(error)
    } else {
        drain
    }
}

fn poll_can_recover(error: &nofy_agent_runtime::Error) -> bool {
    use nofy_agent_runtime::{Error, StorageFailureKind};
    error.transient_storage_failure()
        || matches!(error, Error::Storage(failure) if failure.kind == StorageFailureKind::CommitUnknown)
}

fn unknown_policy(error: &HostError) -> bool {
    matches!(
        error,
        HostError::Runtime(nofy_agent_runtime::Error::PolicyEvaluation {
            safe_to_retry: false,
            ..
        })
    )
}

async fn drain_tasks(
    tasks: &mut JoinSet<(String, Option<String>, Result<()>)>,
    timeout: Duration,
) -> Result<()> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            let abandoned = tasks.len();
            if abandoned == 0 {
                return Ok(());
            }
            tasks.abort_all();
            let _ = tokio::time::timeout(Duration::from_secs(2), async {
                while tasks.join_next().await.is_some() {}
            })
            .await;
            return Err(HostError::Unavailable(format!(
                "worker shutdown drain timed out after {}s with {abandoned} active task(s)",
                timeout.as_secs()
            )));
        }
        match tokio::time::timeout(remaining, tasks.join_next()).await {
            Ok(Some(result)) => {
                let (run, _action_id, result) =
                    result.map_err(|e| HostError::Unavailable(e.to_string()))?;
                if let Err(error) = result {
                    eprintln!("managed run {run} during shutdown: {error}");
                }
            }
            Ok(None) => return Ok(()),
            Err(_) => {
                let abandoned = tasks.len();
                tasks.abort_all();
                let _ = tokio::time::timeout(Duration::from_secs(2), async {
                    while tasks.join_next().await.is_some() {}
                })
                .await;
                return Err(HostError::Unavailable(format!(
                    "worker shutdown drain timed out after {}s with {abandoned} active task(s)",
                    timeout.as_secs()
                )));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn drain_tasks_bounds_wedged_workers() {
        let mut tasks = JoinSet::new();
        tasks.spawn(async {
            std::future::pending::<()>().await;
            ("stuck-run".to_string(), None, Ok(()))
        });
        let error = drain_tasks(&mut tasks, Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error}");
    }
}
