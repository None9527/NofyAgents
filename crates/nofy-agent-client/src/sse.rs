//! Bounded Server-Sent Events (SSE) stream reader for `nofy.kernel`.
//!
//! Supports `/api/v1/runs/{id}/stream` (`event: runtime`) and
//! `/api/v1/workspace/changes` (`event: workspace`) with native JSON frames
//! and zero panics/indexing.

use crate::{Error, Result};
use serde_json::Value;

const MAX_BUFFER_BYTES: usize = 8 * 1024 * 1024;

/// One decoded Server-Sent Event frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SseFrame {
    pub id: Option<String>,
    pub event: Option<String>,
    pub data: String,
}

impl SseFrame {
    /// Parse the frame's `data` payload as native JSON.
    pub fn json(&self) -> Result<Value> {
        serde_json::from_str(&self.data).map_err(|_| {
            Error::new(
                "unsupported_protocol",
                "kernel SSE frame contained invalid JSON",
            )
        })
    }
}

/// Incremental SSE parser for an open HTTP response stream.
pub struct SseStream {
    response: reqwest::Response,
    buffer: Vec<u8>,
    eof: bool,
    current_id: Option<String>,
    current_event: Option<String>,
    current_data: String,
    has_data: bool,
}

impl SseStream {
    pub(crate) fn new(response: reqwest::Response) -> Self {
        Self {
            response,
            buffer: Vec::new(),
            eof: false,
            current_id: None,
            current_event: None,
            current_data: String::new(),
            has_data: false,
        }
    }

    /// Read and return the next complete SSE frame, or `Ok(None)` on clean EOF.
    pub async fn next_frame(&mut self) -> Result<Option<SseFrame>> {
        loop {
            if let Some(frame) = self.drain_next_frame()? {
                return Ok(Some(frame));
            }
            if self.eof {
                return self.finish_eof();
            }
            match self.response.chunk().await {
                Ok(Some(chunk)) => {
                    if self.buffer.len().saturating_add(chunk.len()) > MAX_BUFFER_BYTES {
                        return Err(Error::new(
                            "unsupported_protocol",
                            "kernel SSE frame exceeded 8 MiB buffer limit",
                        ));
                    }
                    self.buffer.extend_from_slice(&chunk);
                }
                Ok(None) => {
                    self.eof = true;
                }
                Err(_) => {
                    return Err(Error::new(
                        "unavailable",
                        "kernel SSE stream was interrupted",
                    ));
                }
            }
        }
    }

    fn drain_next_frame(&mut self) -> Result<Option<SseFrame>> {
        while let Some(newline_pos) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let line_bytes: Vec<u8> = self.buffer.drain(..=newline_pos).collect();
            let trimmed = strip_line_ending(&line_bytes);
            let line = std::str::from_utf8(trimmed).map_err(|_| {
                Error::new(
                    "unsupported_protocol",
                    "kernel SSE line was not valid UTF-8",
                )
            })?;
            if let Some(frame) = self.process_line(line)? {
                return Ok(Some(frame));
            }
        }
        Ok(None)
    }

    fn finish_eof(&mut self) -> Result<Option<SseFrame>> {
        // Only blank-line terminated frames are complete. A trailing partial
        // data line, incomplete UTF-8 or event is never committed evidence.
        if !self.buffer.is_empty() || self.has_data || self.current_event.is_some() {
            return Err(Error::new(
                "unsupported_protocol",
                "kernel SSE stream ended inside a frame",
            ));
        }
        Ok(None)
    }

    fn process_line(&mut self, line: &str) -> Result<Option<SseFrame>> {
        if line.is_empty() {
            return Ok(self.flush_event());
        }
        if line.starts_with(':') {
            return Ok(None);
        }
        let (field, raw_value) = match line.split_once(':') {
            Some((name, rest)) => (name, rest.strip_prefix(' ').unwrap_or(rest)),
            None => (line, ""),
        };
        // Bound retained metadata and accumulated multi-line frame data, not
        // only the transport chunk/line buffer.
        let retained = self
            .current_data
            .len()
            .saturating_add(self.current_id.as_ref().map_or(0, String::len))
            .saturating_add(self.current_event.as_ref().map_or(0, String::len));
        if retained.saturating_add(raw_value.len()).saturating_add(1) > MAX_BUFFER_BYTES {
            return Err(Error::new(
                "unsupported_protocol",
                "kernel SSE frame exceeded 8 MiB buffer limit",
            ));
        }
        match field {
            "id" => {
                if !raw_value.contains('\0') {
                    self.current_id = Some(raw_value.to_owned());
                }
            }
            "event" => {
                self.current_event = Some(raw_value.to_owned());
            }
            "data" => {
                if self.has_data {
                    self.current_data.push('\n');
                }
                self.current_data.push_str(raw_value);
                self.has_data = true;
            }
            _ => {}
        }
        Ok(None)
    }

    fn flush_event(&mut self) -> Option<SseFrame> {
        if !self.has_data && self.current_event.is_none() {
            return None;
        }
        let frame = SseFrame {
            id: self.current_id.take(),
            event: self.current_event.take(),
            data: std::mem::take(&mut self.current_data),
        };
        self.has_data = false;
        Some(frame)
    }
}

fn strip_line_ending(bytes: &[u8]) -> &[u8] {
    let without_lf = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    without_lf.strip_suffix(b"\r").unwrap_or(without_lf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn parses_multiline_frames_crlf_and_ignores_heartbeats() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/stream",
            axum::routing::get(|| async {
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    ": heartbeat\n\nid: 42\r\nevent: runtime\r\ndata: {\"cursor\":\"42\",\r\ndata: \"kind\":\"tick\"}\r\n\r\nevent: workspace\ndata: {\"topic\":\"runs\"}\n\n",
                )
            }),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let response = reqwest::Client::new()
            .get(format!("http://{addr}/stream"))
            .send()
            .await
            .unwrap();
        let mut stream = SseStream::new(response);

        let first = stream.next_frame().await.unwrap().unwrap();
        assert_eq!(first.id.as_deref(), Some("42"));
        assert_eq!(first.event.as_deref(), Some("runtime"));
        assert_eq!(first.json().unwrap()["cursor"], "42");
        assert_eq!(first.json().unwrap()["kind"], "tick");

        let second = stream.next_frame().await.unwrap().unwrap();
        assert_eq!(second.id, None);
        assert_eq!(second.event.as_deref(), Some("workspace"));
        assert_eq!(second.json().unwrap()["topic"], "runs");

        assert!(stream.next_frame().await.unwrap().is_none());
        server.abort();
    }

    #[tokio::test]
    async fn truncated_frame_is_not_committed_on_eof() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/stream",
            axum::routing::get(|| async {
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "id: 7\nevent: runtime\ndata: {\"partial\":true}",
                )
            }),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let response = reqwest::get(format!("http://{addr}/stream")).await.unwrap();
        let error = SseStream::new(response).next_frame().await.unwrap_err();
        assert_eq!(error.code, "unsupported_protocol");
        server.abort();
    }

    #[tokio::test]
    async fn multiline_frame_retained_data_is_bounded() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/stream",
            axum::routing::get(|| async {
                let line = "data: ".to_owned() + &"x".repeat(1024) + "\n";
                let data = line.repeat(8193);
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    data,
                )
            }),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let response = reqwest::get(format!("http://{addr}/stream")).await.unwrap();
        let error = SseStream::new(response).next_frame().await.unwrap_err();
        assert_eq!(error.code, "unsupported_protocol");
        server.abort();
    }
}
