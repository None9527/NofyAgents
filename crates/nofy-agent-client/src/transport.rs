use crate::{Error, Result, SseStream, set_field};
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use url::Url;
use zeroize::Zeroizing;

#[derive(Clone)]
pub struct KernelClient {
    endpoint: Url,
    token: Option<Arc<Zeroizing<String>>>,
    http: Client,
    stream_http: Client,
}

pub struct Native {
    pub status: u16,
    pub text: String,
}

impl Native {
    pub fn value(&self) -> Result<Value> {
        if self.text.trim().is_empty() {
            Ok(Value::Null)
        } else {
            serde_json::from_str(&self.text)
                .map_err(|_| Error::new("unsupported_protocol", "kernel returned invalid JSON"))
        }
    }

    /// A malformed write-success response cannot prove what happened.
    pub(crate) fn value_for_write(&self, operation: &str) -> Result<Value> {
        if self.text.trim().is_empty() {
            return Err(unconfirmed_response(
                operation,
                self.status,
                "missing_write_receipt",
            ));
        }
        self.value()
            .map_err(|_| unconfirmed_response(operation, self.status, "malformed_success_response"))
    }
}

pub(crate) fn unconfirmed_response(operation: &str, status: u16, reason: &str) -> Error {
    let mut err = Error::new(
        "result_unconfirmed",
        "kernel write response could not be verified; inspect its original receipt",
    );
    err.unconfirmed = true;
    err.details = json!({"origin":"transport", "operation":operation, "http_status":status, "reason":reason, "delivery":"unconfirmed"});
    err
}

impl KernelClient {
    pub fn new(endpoint: &str, token: Option<String>, timeout: Duration) -> Result<Self> {
        Self::new_zeroized(endpoint, token.map(Zeroizing::new), timeout)
    }

    pub fn new_zeroized(
        endpoint: &str,
        token: Option<Zeroizing<String>>,
        timeout: Duration,
    ) -> Result<Self> {
        let endpoint = Url::parse(endpoint)
            .map_err(|_| Error::new("local_input", "invalid kernel endpoint"))?;
        if !matches!(endpoint.scheme(), "http" | "https")
            || endpoint.host_str().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
            || !matches!(endpoint.path(), "" | "/")
        {
            return Err(Error::new(
                "local_input",
                "kernel endpoint must be an HTTP(S) origin without credentials, path or query",
            ));
        }
        if timeout.is_zero() {
            return Err(Error::new(
                "local_input",
                "request timeout must be positive",
            ));
        }
        if token
            .as_ref()
            .is_some_and(|t| t.is_empty() || t.chars().any(char::is_whitespace))
        {
            return Err(Error::new("local_input", "invalid kernel access token"));
        }
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .build()
            .map_err(|_| Error::new("local_io", "HTTP client initialization failed"))?;
        let stream_http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(timeout)
            .build()
            .map_err(|_| Error::new("local_io", "HTTP streaming client initialization failed"))?;
        Ok(Self {
            endpoint,
            token: token.map(Arc::new),
            http,
            stream_http,
        })
    }

    /// HTTP MCP supplies a different identity for each request. There is no
    /// fallback from a missing caller token to the process' stdio identity.
    pub fn with_token(&self, token: String) -> Self {
        let mut client = self.clone();
        client.token = Some(Arc::new(Zeroizing::new(token)));
        client
    }

    pub fn without_token(&self) -> Self {
        let mut client = self.clone();
        client.token = None;
        client
    }

    pub fn endpoint(&self) -> &str {
        self.endpoint.as_str()
    }

    fn url(&self, segments: &[&str], query: &[(String, String)]) -> Result<Url> {
        let mut url = self.endpoint.clone();
        {
            let mut path = url
                .path_segments_mut()
                .map_err(|_| Error::new("local_input", "invalid kernel URL"))?;
            path.clear();
            for segment in segments {
                if segment.is_empty()
                    || matches!(*segment, "." | "..")
                    || segment
                        .chars()
                        .any(|ch| ch.is_control() || matches!(ch, '/' | '\\'))
                {
                    return Err(Error::new("local_input", "invalid kernel URL path segment"));
                }
                path.push(segment);
            }
        }
        if !query.is_empty() {
            url.query_pairs_mut()
                .extend_pairs(query.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        }
        Ok(url)
    }

    fn map_send_error(&self, error: reqwest::Error, write: bool) -> Error {
        let origin = self.endpoint.origin().ascii_serialization();
        // A connection that was never established carried no request, so a
        // write cannot have happened and need not be inspected before a retry.
        let not_sent = error.is_connect();
        let unconfirmed = write && !not_sent;
        let (reason, message) = if not_sent {
            (
                "connect",
                format!(
                    "cannot connect to the kernel at {origin}; is it running, and is the endpoint right (--endpoint or $NOFY_ENDPOINT)?"
                ),
            )
        } else if error.is_timeout() {
            ("timeout", format!("kernel request to {origin} timed out"))
        } else {
            ("transport", format!("kernel request to {origin} failed"))
        };
        let mut err = Error::new(
            if unconfirmed {
                "result_unconfirmed"
            } else {
                "unavailable"
            },
            message,
        );
        err.unconfirmed = unconfirmed;
        err.details = json!({
            "origin": "transport",
            "endpoint": origin,
            "reason": reason,
            "delivery": if not_sent { "not_sent" } else if write { "unconfirmed" } else { "read_failed" },
        });
        err
    }

    fn map_http_error(&self, status: StatusCode, body: &str) -> Error {
        let value: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        let missing = (status.as_u16() == 422)
            .then(|| missing_native_field(body))
            .flatten();
        let mut details = json!({"origin": "kernel", "http_status": status.as_u16()});
        if let Some(field) = missing {
            set_field(&mut details, "missing_field", json!(field));
        }
        // Current kernels classify their own rejections. Only plain identifiers
        // are carried over, never arbitrary free text.
        let plain = |text: &&str| {
            !text.is_empty()
                && text.len() <= 64
                && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        };
        let kernel = |key: &str| {
            value
                .pointer(&format!("/error/details/{key}"))
                .and_then(Value::as_str)
                .filter(plain)
        };
        for field in [
            "expected_revision",
            "current_revision",
            "expected",
            "actual",
        ] {
            let Some(current_rev) = value.pointer(&format!("/error/details/{field}")) else {
                continue;
            };

            match current_rev {
                Value::String(s)
                    if !s.is_empty()
                        && s.len() <= 128
                        && s.bytes().all(|b| {
                            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':')
                        }) =>
                {
                    set_field(&mut details, field, json!(s));
                }
                Value::Number(n) => {
                    set_field(&mut details, field, json!(n.to_string()));
                }
                _ => {}
            }
        }
        if let Some(listed) = value
            .pointer("/error/details/issues")
            .and_then(Value::as_array)
        {
            let issues: Vec<Value> = listed
                .iter()
                .filter_map(|issue| {
                    let path = issue.get("path")?.as_str()?;
                    let message = issue.get("message")?.as_str()?;
                    Some(json!({
                        "path": path.chars().take(500).collect::<String>(),
                        "message": message.chars().take(1000).collect::<String>(),
                    }))
                })
                .take(50)
                .collect();
            if !issues.is_empty() {
                set_field(&mut details, "issues", Value::Array(issues));
            }
        }
        for field in ["backend", "phase", "kind", "native_code"] {
            if let Some(value) = kernel(field) {
                set_field(&mut details, field, json!(value));
            }
        }
        if let Some(value) = value
            .pointer("/error/details/safe_to_retry")
            .and_then(Value::as_bool)
        {
            set_field(&mut details, "safe_to_retry", json!(value));
        }
        if let Some(reason) = kernel("reason") {
            set_field(&mut details, "reason", json!(reason));
            if reason == "missing_field"
                && let Some(field) = kernel("field")
            {
                set_field(&mut details, "missing_field", json!(field));
            }
        }
        let mut message = value
            .pointer("/error/message")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| match missing {
                Some(field) => format!("kernel JSON request is missing required field: {field}"),
                None => "kernel rejected request".into(),
            });
        // The kernel answers 401 the same way whether no token arrived or the
        // token was refused; this client knows which one it sent.
        if status.as_u16() == 401 && message.eq_ignore_ascii_case("authentication required") {
            let (reason, text) = if self.token.is_some() {
                (
                    "token_rejected",
                    "authentication failed: the kernel did not accept the access token",
                )
            } else {
                (
                    "no_token",
                    "authentication required: no access token was sent",
                )
            };
            set_field(&mut details, "reason", json!(reason));
            message = text.to_owned();
        }
        let code: String = value
            .pointer("/error/code")
            .and_then(Value::as_str)
            .unwrap_or(if missing.is_some() {
                "invalid"
            } else {
                "http_error"
            })
            .into();
        let unconfirmed = code == "result_unconfirmed";
        Error {
            code,
            message,
            details,
            unconfirmed,
            refs: Default::default(),
        }
    }

    pub async fn request(
        &self,
        method: &str,
        path: &[&str],
        query: &[(String, String)],
        body: Option<String>,
    ) -> Result<Native> {
        let write = method != "GET";
        let method = Method::from_bytes(method.as_bytes())
            .map_err(|_| Error::new("local_input", "invalid internal HTTP method"))?;
        let mut request = self
            .http
            .request(method, self.url(path, query)?)
            .header("accept", "application/json");
        if let Some(token) = &self.token {
            request = request.bearer_auth(token.as_str());
        }
        if let Some(body) = body {
            request = request
                .header("content-type", "application/json")
                .body(body);
        }
        let response = request
            .send()
            .await
            .map_err(|error| self.map_send_error(error, write))?;
        let status = response.status();
        let body = response.text().await.map_err(|_| {
            let mut err = Error::new(
                if write {
                    "result_unconfirmed"
                } else {
                    "unavailable"
                },
                "kernel response was interrupted",
            );
            err.unconfirmed = write;
            err
        })?;
        if !status.is_success() {
            let err = self.map_http_error(status, &body);
            if write
                && status.is_server_error()
                && !(nofy_protocol::lookup_error_code(&err.code)
                    .is_some_and(|spec| spec.http_status.contains(&status.as_u16()))
                    && serde_json::from_str::<Value>(&body)
                        .ok()
                        .is_some_and(|json| {
                            json.pointer("/error/message")
                                .and_then(Value::as_str)
                                .is_some()
                        }))
            {
                return Err(unconfirmed_response(
                    "http_write",
                    status.as_u16(),
                    "unclassified_server_response",
                ));
            }
            return Err(err);
        }
        Ok(Native {
            status: status.as_u16(),
            text: body,
        })
    }

    pub async fn get(&self, path: &[&str]) -> Result<Native> {
        self.request("GET", path, &[], None).await
    }

    pub async fn send(&self, method: &str, path: &[&str], value: &Value) -> Result<Native> {
        self.request(method, path, &[], Some(serde_json::to_string(value)?))
            .await
    }

    /// Authenticate and fetch the `nofy.kernel` protocol discovery document
    /// from `GET /api/v1/protocol`.
    pub async fn authorize(&self) -> Result<Value> {
        self.get(&["api", "v1", "protocol"]).await?.value()
    }

    /// Open a Server-Sent Events stream on `GET /api/v1/runs/{run_id}/stream`.
    pub async fn stream_run(
        &self,
        run_id: &str,
        after: Option<&str>,
        last_event_id: Option<&str>,
    ) -> Result<SseStream> {
        let mut query = Vec::new();
        if let Some(cursor) = after {
            query.push(("after".to_owned(), cursor.to_owned()));
        }
        let url = self.url(&["api", "v1", "runs", run_id, "stream"], &query)?;
        let mut request = self
            .stream_http
            .get(url)
            .header("accept", "text/event-stream");
        if let Some(last_id) = last_event_id {
            request = request.header("last-event-id", last_id);
        }
        if let Some(token) = &self.token {
            request = request.bearer_auth(token.as_str());
        }
        let response = request
            .send()
            .await
            .map_err(|error| self.map_send_error(error, false))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(self.map_http_error(status, &body));
        }
        Ok(SseStream::new(response))
    }

    /// Open a Server-Sent Events stream on `GET /api/v1/workspace/changes`.
    pub async fn stream_workspace_changes(&self, topics: Option<&[String]>) -> Result<SseStream> {
        let mut query = Vec::new();
        if let Some(list) = topics
            && !list.is_empty()
        {
            query.push(("topics".to_owned(), list.join(",")));
        }
        let url = self.url(&["api", "v1", "workspace", "changes"], &query)?;
        let mut request = self
            .stream_http
            .get(url)
            .header("accept", "text/event-stream");
        if let Some(token) = &self.token {
            request = request.bearer_auth(token.as_str());
        }
        let response = request
            .send()
            .await
            .map_err(|error| self.map_send_error(error, false))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(self.map_http_error(status, &body));
        }
        Ok(SseStream::new(response))
    }
}

// Axum's non-JSON extractor rejection may include user values. Expose only a
// recognized protocol DTO field name, never the response body or user data.
fn missing_native_field(body: &str) -> Option<&str> {
    let rest = body.strip_prefix(
        "Failed to deserialize the JSON body into the target type: missing field `",
    )?;
    let (field, _) = rest.split_once('`')?;
    [
        "action",
        "allow",
        "candidate_release",
        "cases",
        "command",
        "eval_id",
        "expected_revision",
        "gate_id",
        "grant_id",
        "idempotency_key",
        "kind",
        "module_ref",
        "name",
        "op",
        "operation",
        "ops",
        "owner",
        "program",
        "project_id",
        "reference",
        "release",
        "repository",
        "run_id",
        "scope",
        "session_id",
        "source",
        "source_session_id",
        "system",
        "thread_id",
        "value",
        "version",
    ]
    .contains(&field)
    .then_some(field)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_rejects_dot_empty_slash_and_control_segments() {
        let client = KernelClient::new("http://127.0.0.1:8080", None, Duration::from_secs(5))
            .expect("client");
        for bad in ["", ".", "..", "a/b", "a\\b", "bad\nid", "bad\0id"] {
            assert!(
                client.url(&["api", "v1", "sessions", bad], &[]).is_err(),
                "segment {bad:?} must be rejected"
            );
        }
        let ok = client
            .url(&["api", "v1", "sessions", "sess-1"], &[])
            .expect("valid url");
        assert_eq!(ok.path(), "/api/v1/sessions/sess-1");
    }
}
