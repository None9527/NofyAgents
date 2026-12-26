use crate::models::execution::Session;
use nofy_agent_runtime::{Error, model::ModelFailure};
use serde_json::{Value, json};
use std::time::{Duration, SystemTime};

fn retry_after(value: &str, now: SystemTime) -> Option<u64> {
    if let Ok(seconds) = value.parse::<u64>() {
        return seconds.checked_mul(1000);
    }
    let date = httpdate::parse_http_date(value).ok()?;
    u64::try_from(date.duration_since(now).unwrap_or_default().as_millis()).ok()
}
pub(crate) enum HttpFailureOutcome {
    Fail(Error),
    Next(Value),
}

fn default_http_failure(
    status: reqwest::StatusCode,
    retry_after_ms: Option<u64>,
    code: Option<&str>,
    message: &str,
) -> Error {
    ModelFailure {
        category: "http".into(),
        message: message.into(),
        status: Some(status.as_u16()),
        retryable: status.as_u16() == 429 || status.is_server_error(),
        retry_after_ms,
        code: code.map(str::to_owned),
        details: Value::Null,
    }
    .into()
}

pub(crate) async fn http_failure(
    mut response: reqwest::Response,
    session: &Session,
    state: Value,
    cap: usize,
    first_body_ms: u64,
    idle_ms: u64,
    diagnostic_deadline_ms: Option<u64>,
) -> HttpFailureOutcome {
    let status = response.status();
    let retry_after_ms = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| retry_after(v, SystemTime::now()));
    let mut body = Vec::new();
    let diagnostic_deadline =
        diagnostic_deadline_ms.map(|ms| tokio::time::Instant::now() + Duration::from_millis(ms));
    while body.len() < cap {
        use nofy_agent_runtime::model::timing::Phase;
        let phase = if body.is_empty() {
            Phase::FirstBody
        } else {
            Phase::Stream
        };
        let network_wait = Duration::from_millis(if body.is_empty() {
            first_body_ms
        } else {
            idle_ms
        });
        let wait = diagnostic_deadline.map_or(network_wait, |deadline| {
            network_wait.min(deadline.saturating_duration_since(tokio::time::Instant::now()))
        });
        let chunk = match crate::transport::timing::wait(
            phase,
            tokio::time::timeout(wait, response.chunk()),
        )
        .await
        {
            Ok(Ok(Some(chunk))) => chunk,
            Ok(Ok(None)) => break,
            _ => {
                return HttpFailureOutcome::Fail(default_http_failure(
                    status,
                    retry_after_ms,
                    Some("error_response_transport"),
                    "model endpoint error response transport failed",
                ));
            }
        };
        let remaining = cap.saturating_sub(body.len());
        if let Some(prefix) = chunk.get(..remaining) {
            body.extend_from_slice(prefix);
            break;
        }
        body.extend_from_slice(&chunk);
    }
    let result = session
        .step(json!({
            "phase": "http_error",
            "status": status.as_u16(),
            "retry_after_ms": retry_after_ms,
            "body": String::from_utf8_lossy(&body),
            "state": state
        }))
        .await;
    match result {
        Ok(value) if value.get("next").is_some_and(|v| !v.is_null()) => {
            HttpFailureOutcome::Next(value)
        }
        Err(Error::ModelFailure(mut error)) => {
            error.status = Some(status.as_u16());
            error.retry_after_ms = error.retry_after_ms.or(retry_after_ms);
            HttpFailureOutcome::Fail(error.into())
        }
        _ => HttpFailureOutcome::Fail(default_http_failure(
            status,
            retry_after_ms,
            None,
            "model endpoint rejected request",
        )),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retry_after_supports_seconds_dates_past_dates_and_overflow() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1445412478);
        assert_eq!(retry_after("2", now), Some(2000));
        assert_eq!(
            retry_after("Wed, 21 Oct 2015 07:27:59 GMT", now),
            Some(1000)
        );
        assert_eq!(retry_after("Wed, 21 Oct 2015 07:27:57 GMT", now), Some(0));
        assert_eq!(retry_after("18446744073709551615", now), None);
        assert_eq!(retry_after("not-a-date", now), None);
    }
}
