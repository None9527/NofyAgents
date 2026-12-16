use nofy_agent_runtime::model::timing::{AttemptTiming, Phase};
use std::{future::Future, sync::Arc, time::Duration};

tokio::task_local! {
    pub(super) static MODEL_ATTEMPT: Option<Arc<AttemptTiming>>;
}

pub(crate) async fn scope<T>(
    attempt: Option<Arc<AttemptTiming>>,
    future: impl Future<Output = T>,
) -> T {
    MODEL_ATTEMPT.scope(attempt, future).await
}

pub(crate) async fn wait<T>(phase: Phase, future: impl Future<Output = T>) -> T {
    let mark = |phase| {
        let _ = MODEL_ATTEMPT.try_with(|a| {
            if let Some(a) = a {
                a.phase(phase);
            }
        });
    };
    mark(phase);
    let output = future.await;
    mark(Phase::Local);
    output
}

pub(super) struct Connecting(Arc<AttemptTiming>);
impl Connecting {
    pub(super) fn start() -> Option<Self> {
        let timing = MODEL_ATTEMPT.try_with(Clone::clone).ok().flatten()?;
        timing.connector(true);
        Some(Self(timing))
    }
}
impl Drop for Connecting {
    fn drop(&mut self) {
        self.0.connector(false);
    }
}

pub(crate) fn server_timing(headers: &reqwest::header::HeaderMap) {
    // Only explicitly named inference durations have model-side semantics.
    let duration = headers
        .get_all("server-timing")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|line| line.split(','))
        .find_map(|metric| {
            let mut fields = metric.trim().split(';');
            if !matches!(fields.next()?.trim(), "inference" | "model") {
                return None;
            }
            let ms: f64 = fields
                .find_map(|p| p.trim().strip_prefix("dur="))?
                .trim_matches('"')
                .parse()
                .ok()?;
            (0.0..=86_400_000.0)
                .contains(&ms)
                .then(|| Duration::from_secs_f64(ms / 1000.0))
        });
    if let Some(duration) = duration {
        let _ = MODEL_ATTEMPT.try_with(|a| {
            if let Some(a) = a {
                a.provider_inference(duration);
            }
        });
    }
}
