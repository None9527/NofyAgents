//! Bounded management concurrency admission and HTTP backpressure middleware.

use super::*;

pub(super) const MANAGEMENT_ADMISSION_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(30);

pub(crate) async fn acquire_management_work(
    host: &KernelHost,
    context: &str,
) -> Result<tokio::sync::OwnedSemaphorePermit> {
    acquire_management_work_within(host, context, MANAGEMENT_ADMISSION_TIMEOUT).await
}

pub(super) async fn acquire_management_work_within(
    host: &KernelHost,
    context: &str,
    timeout: std::time::Duration,
) -> Result<tokio::sync::OwnedSemaphorePermit> {
    if host.stop.is_cancelled() {
        return Err(HostError::Unavailable("host is shutting down".into()));
    }
    let acquire = host.loader.management_work.clone().acquire_owned();
    tokio::select! {
        biased;
        _ = host.stop.cancelled() => Err(HostError::Unavailable("host is shutting down".into())),
        result = tokio::time::timeout(timeout, acquire) => match result {
            Ok(Ok(permit)) => Ok(permit),
            Ok(Err(_)) => Err(HostError::Unavailable(format!("{context} is shutting down"))),
            Err(_) => Err(HostError::Unavailable(format!(
                "{context} timed out waiting for management admission"
            ))),
        },
    }
}

#[derive(Clone)]
pub(super) struct BackpressureState {
    host: KernelHost,
    extra_heavy_paths: std::sync::Arc<Vec<&'static str>>,
}

impl BackpressureState {
    pub(super) fn new(host: KernelHost, extra_heavy_paths: Vec<&'static str>) -> Self {
        Self {
            host,
            extra_heavy_paths: std::sync::Arc::new(extra_heavy_paths),
        }
    }
}

pub(super) async fn resource_backpressure(
    State(state): State<BackpressureState>,
    request: axum::extract::Request,
    next: Next,
) -> Result<Response> {
    let path = request
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|p| p.as_str())
        .unwrap_or_default();
    let heavy = matches!(path, "/api/v1/releases/check" | "/api/v1/releases/deploy")
        || state.extra_heavy_paths.contains(&path);
    // Runs, cancellation, approvals, control actions and event streams never wait here.
    // This layer executes after authentication and before JSON extraction.
    let _permit = if heavy {
        Some(acquire_management_work(&state.host, "management work").await?)
    } else {
        None
    };
    Ok(next.run(request).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn heavy_body_waits_for_admission_but_reads_and_cancel_remain_responsive() {
        use crate::{auth::Authorizer, native};
        use nofy_agent_runtime::credentials::EnvironmentCredentials;
        let dir = tempfile::tempdir().unwrap();
        let token = "admission-fixture-0000000000000000000001";
        let registry = native::registry(std::sync::Arc::new(
            EnvironmentCredentials::new("admission", "NOFY_ADMISSION_FIXTURE_").unwrap(),
        ))
        .unwrap();
        let auth =
            Authorizer::new(vec![(token.into(), [Scope::Read, Scope::Execute].into())]).unwrap();
        let host = KernelHost::builder(dir.path().join("state"), auth)
            .with_registry(registry)
            .build()
            .await
            .unwrap();
        let held = host
            .loader
            .management_work
            .clone()
            .acquire_many_owned(2)
            .await
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let stop = tokio_util::sync::CancellationToken::new();
        let shutdown = stop.clone();
        let router = host.router();
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async move { shutdown.cancelled().await })
                .await
                .unwrap()
        });
        let client = reqwest::Client::new();
        let send = |url: String| {
            let client = client.clone();
            async move {
                client
                    .post(format!("{url}/api/v1/releases/check"))
                    .bearer_auth(token)
                    .header("content-type", "application/json")
                    .body("{")
                    .send()
                    .await
                    .unwrap()
            }
        };
        let mut pending = tokio::spawn(send(url.clone()));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), &mut pending)
                .await
                .is_err()
        );
        let protocol = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client
                .get(format!("{url}/api/v1/protocol"))
                .bearer_auth(token)
                .send(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(protocol.status(), 200);
        let cancel = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client
                .post(format!("{url}/api/v1/runs/missing/control"))
                .bearer_auth(token)
                .json(&json!({"run_id":"missing","action":"cancel","idempotency_key":"missing"}))
                .send(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(cancel.status().is_client_error());
        drop(held);
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(2), pending)
                .await
                .unwrap()
                .unwrap()
                .status(),
            400
        );
        let held = host
            .loader
            .management_work
            .clone()
            .acquire_many_owned(2)
            .await
            .unwrap();
        let mut waiting = tokio::spawn(send(url));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), &mut waiting)
                .await
                .is_err()
        );
        host.shutdown();
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(2), waiting)
                .await
                .unwrap()
                .unwrap()
                .status(),
            503
        );
        drop(held);
        stop.cancel();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn management_admission_returns_503_when_wait_times_out() {
        use crate::{auth::Authorizer, native};
        use nofy_agent_runtime::credentials::EnvironmentCredentials;
        let dir = tempfile::tempdir().unwrap();
        let registry = native::registry(std::sync::Arc::new(
            EnvironmentCredentials::new("admission-timeout", "NOFY_ADMISSION_TIMEOUT_").unwrap(),
        ))
        .unwrap();
        let auth = Authorizer::new(vec![(
            "admission-timeout-fixture-0000000000001".into(),
            [Scope::Read].into(),
        )])
        .unwrap();
        let host = KernelHost::builder(dir.path().join("state"), auth)
            .with_registry(registry)
            .build()
            .await
            .unwrap();
        let held = host
            .loader
            .management_work
            .clone()
            .acquire_many_owned(2)
            .await
            .unwrap();
        let error = acquire_management_work_within(
            &host,
            "management test",
            std::time::Duration::from_millis(30),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.into_response().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        drop(held);
    }
}
