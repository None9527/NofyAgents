//! `SessionTitleExtension`: background lifecycle worker that subscribes to
//! `store.observe_workspace()` and backfills/generates session titles without
//! adding any routes or coupling to the microkernel.

use nofy_agent_host::{
    Result,
    extension::{ExtensionLifecycle, HostExtension, KernelContext},
};
use nofy_agent_runtime::runtime_contract::{RuntimeNotifications, SessionLifecycle};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Default)]
pub struct SessionTitleExtension;

impl SessionTitleExtension {
    pub fn new() -> Self {
        Self
    }

    /// One-shot backfill of untitled sessions.
    pub async fn prepare_session_titles(ctx: &KernelContext) -> Result<()> {
        let Some(_history) = ctx.try_execution_guard()? else {
            return Ok(());
        };
        let mut after = String::new();
        while let Some(next) = ctx.runtime().backfill_titles(after).await? {
            after = next;
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl HostExtension for SessionTitleExtension {
    fn name(&self) -> &'static str {
        "session_titles"
    }

    fn lifecycle(&self, ctx: KernelContext, shutdown: CancellationToken) -> ExtensionLifecycle {
        let task = Box::pin(async move {
            if Self::prepare_session_titles(&ctx).await.is_err() {
                eprintln!("Nofy session title backfill could not complete");
            }
            run_session_titles(ctx, shutdown).await;
            Ok(())
        });
        ExtensionLifecycle {
            background_tasks: vec![task],
            ..ExtensionLifecycle::default()
        }
    }
}

async fn run_session_titles(ctx: KernelContext, shutdown: CancellationToken) {
    let mut changes = ctx.runtime().observe_workspace();
    let stop = ctx.stop_token();
    loop {
        if shutdown.is_cancelled() || stop.is_cancelled() {
            return;
        }
        let baseline = *changes.borrow_and_update();
        let work = async {
            let Some(_history) = ctx.try_execution_guard()? else {
                return Ok(Some(false));
            };
            let (claimed, waiting_for_model) = ctx.runtime().claim_title().await?;
            let Some((session, run)) = claimed else {
                return Ok(Some(waiting_for_model));
            };
            generate_title(&ctx, session, run, &mut changes).await?;
            Ok::<_, nofy_agent_host::HostError>(None)
        };
        let (wait, waiting_for_model) = match tokio::select! {
            biased;
            _ = shutdown.cancelled() => return,
            _ = stop.cancelled() => return,
            result = work => result,
        } {
            Ok(None) => continue,
            Ok(Some(waiting)) => (
                if waiting {
                    Duration::from_millis(250)
                } else {
                    Duration::from_secs(30)
                },
                waiting,
            ),
            Err(_) => (Duration::from_secs(5), false),
        };
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => return,
            _ = stop.cancelled() => return,
            _ = changes.wait_for(|next| {
                next.sessions != baseline.sessions
                    || (waiting_for_model && next.runs != baseline.runs)
            }) => {},
            _ = tokio::time::sleep(wait) => {},
        }
    }
}

async fn generate_title(
    ctx: &KernelContext,
    session: String,
    run: String,
    changes: &mut tokio::sync::watch::Receiver<nofy_agent_runtime::durable::WorkspaceChanges>,
) -> Result<()> {
    let mut observed = changes.borrow_and_update().sessions;
    if !ctx
        .runtime_queries()
        .session_title_is_current(&session)
        .await?
    {
        return Ok(());
    }
    let cancel = ctx.stop_token().child_token();
    let _cancel_on_drop = cancel.clone().drop_guard();
    let sample = ctx
        .supervisor()
        .generate_session_title(ctx.registry(), &run, cancel);
    let sample = tokio::time::timeout(Duration::from_secs(60), sample);
    tokio::pin!(sample);
    loop {
        tokio::select! {
            biased;
            change = changes.changed() => {
                if change.is_err() {
                    return Ok(());
                }
                let latest = changes.borrow_and_update().sessions;
                if latest != observed && !ctx.runtime_queries().session_title_is_current(&session).await? {
                    return Ok(());
                }
                observed = latest;
            }
            result = &mut sample => {
                if let Ok(Ok(Some(title))) = result {
                    ctx.runtime().finish_title(session, run.clone(), title).await?;
                }
                return Ok(());
            }
        }
    }
}
