use anyhow::{anyhow, Error, Result};
use reqwest::{header, RequestBuilder, Response};
use serde_json::Value;
use std::future::Future;
use std::time::{Duration, SystemTime};
use tokio::time::{sleep, timeout_at, Instant};

const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];
const TOTAL_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Debug)]
pub(super) struct AttemptError {
    error: Error,
    transient: bool,
    retry_after: Option<Duration>,
}

impl From<Error> for AttemptError {
    fn from(error: Error) -> Self {
        Self {
            error,
            transient: false,
            retry_after: None,
        }
    }
}

impl AttemptError {
    pub(super) fn transport(error: reqwest::Error, received_output: bool) -> Self {
        let transient = !received_output
            && (error.is_connect() || error.is_timeout() || error.is_request() || error.is_body());
        Self {
            error: Error::new(error.without_url()),
            transient,
            retry_after: None,
        }
    }

    pub(super) fn incomplete_stream(received_output: bool) -> Self {
        Self {
            error: anyhow!("LLM event stream closed before its completion marker"),
            transient: !received_output,
            retry_after: None,
        }
    }

    pub(super) fn provider_error(error: &Value, received_output: bool) -> Self {
        let error_type = error["type"].as_str().unwrap_or("unknown_error");
        let message = error["message"].as_str().unwrap_or("No details supplied");
        let transient = matches!(
            error_type,
            "rate_limit_error" | "overloaded_error" | "api_error" | "server_error"
        );
        Self {
            error: anyhow!("LLM provider error ({error_type}): {message}"),
            transient: !received_output && transient,
            retry_after: None,
        }
    }
}

pub(super) async fn send_request(request: RequestBuilder) -> Result<Response, AttemptError> {
    let response = request
        .send()
        .await
        .map_err(|err| AttemptError::transport(err, false))?;
    check_response(response).await
}

pub(super) async fn check_response(response: Response) -> Result<Response, AttemptError> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }

    let transient = matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504);
    let retry_after = response
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| parse_retry_after(value, SystemTime::now()));
    // Error bodies are diagnostic only. A stalled error body must not consume the retry budget.
    let text = tokio::time::timeout(Duration::from_secs(1), response.text())
        .await
        .ok()
        .and_then(|result| result.ok())
        .unwrap_or_default();
    let excerpt: String = text.chars().take(1000).collect();
    Err(AttemptError {
        error: anyhow!("LLM HTTP {status}: {excerpt}"),
        transient,
        retry_after,
    })
}

fn parse_retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    value
        .parse::<u64>()
        .map(Duration::from_secs)
        .ok()
        .or_else(|| {
            httpdate::parse_http_date(value)
                .ok()
                .map(|date| date.duration_since(now).unwrap_or_default())
        })
}

pub(super) struct Retry {
    deadline: Instant,
    retries: usize,
}

impl Retry {
    pub(super) fn new() -> Self {
        Self {
            deadline: Instant::now() + TOTAL_TIMEOUT,
            retries: 0,
        }
    }

    pub(super) fn retried(&self) -> bool {
        self.retries != 0
    }

    /// Return None when the provider attempt can be repeated without replaying output.
    pub(super) async fn attempt<T>(
        &mut self,
        future: impl Future<Output = Result<T, AttemptError>>,
    ) -> Result<Option<T>> {
        let result = timeout_at(self.deadline, future).await.map_err(|_| {
            anyhow!(
                "LLM request timed out after {} seconds",
                TOTAL_TIMEOUT.as_secs()
            )
        })?;
        match result {
            Ok(value) => Ok(Some(value)),
            Err(failure) => {
                let Some(fallback) = RETRY_DELAYS
                    .get(self.retries)
                    .copied()
                    .filter(|_| failure.transient)
                else {
                    return Err(failure.error);
                };
                let delay = failure.retry_after.unwrap_or(fallback);
                let remaining = self.deadline.saturating_duration_since(Instant::now());
                if delay >= remaining {
                    return Err(failure
                        .error
                        .context("LLM retry delay exceeds the remaining request deadline"));
                }
                self.retries += 1;
                sleep(delay).await;
                Ok(None)
            }
        }
    }
}

pub(super) fn is_event_stream(response: &Response) -> bool {
    response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|content_type| content_type.contains("text/event-stream"))
}

pub(super) enum SseData {
    Done,
    Json(Value),
}

#[derive(Default)]
pub(super) struct SseBuffer {
    bytes: Vec<u8>,
    offset: usize,
    pending: String,
}

impl SseBuffer {
    pub(super) fn push(&mut self, next: &[u8]) {
        if self.offset > 0 {
            self.bytes.drain(..self.offset);
            self.offset = 0;
        }
        self.bytes.extend_from_slice(next);
    }

    pub(super) fn finish(&mut self) {
        // Terminate both the last line and the event so pending JSON is checked.
        self.push(b"\n\n");
    }

    pub(super) fn next(&mut self) -> Result<Option<SseData>> {
        while let Some(end) = self.bytes[self.offset..]
            .iter()
            .position(|&byte| byte == b'\n')
        {
            let end = self.offset + end;
            let line = &self.bytes[self.offset..end];
            self.offset = end + 1;
            let line = std::str::from_utf8(line).map_err(|_| anyhow!("invalid SSE UTF-8"))?;
            if line.trim().is_empty() && !self.pending.is_empty() {
                return Err(anyhow!("incomplete SSE JSON event"));
            }
            let Some(data) = line.trim().strip_prefix("data:").map(str::trim) else {
                continue;
            };
            if data.is_empty() {
                continue;
            }
            if data == "[DONE]" && self.pending.is_empty() {
                return Ok(Some(SseData::Done));
            }
            // Accept gateways emitting one complete object per line, as well as
            // JSON split over multiple data fields within a single SSE event.
            if !self.pending.is_empty() {
                self.pending.push('\n');
            }
            self.pending.push_str(data);
            match serde_json::from_str::<Value>(&self.pending) {
                Ok(event) if event.is_object() => {
                    self.pending.clear();
                    return Ok(Some(SseData::Json(event)));
                }
                Err(err) if err.is_eof() => continue,
                _ => return Err(anyhow!("invalid SSE JSON event")),
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eof_checks_the_last_event_even_without_a_line_break() {
        let mut buffer = SseBuffer::default();
        buffer.push(b"data: {}\r\n\r\ndata: {");
        assert!(matches!(buffer.next().unwrap(), Some(SseData::Json(_))));
        assert!(buffer.next().unwrap().is_none());
        buffer.finish();
        assert!(buffer.next().is_err());
        let mut buffer = SseBuffer::default();
        buffer.push(b"data: [DONE]");
        buffer.finish();
        assert!(matches!(buffer.next().unwrap(), Some(SseData::Done)));
    }

    #[test]
    fn retry_after_accepts_delay_seconds_and_http_date() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(784111777);
        assert_eq!(parse_retry_after("10", now), Some(Duration::from_secs(10)));
        let future = httpdate::fmt_http_date(now + Duration::from_secs(25));
        assert_eq!(
            parse_retry_after(&future, now),
            Some(Duration::from_secs(25))
        );
        let past = httpdate::fmt_http_date(now - Duration::from_secs(20));
        assert_eq!(parse_retry_after(&past, now), Some(Duration::ZERO));
        assert_eq!(parse_retry_after("invalid", now), None);
    }

    #[test]
    fn sse_malformed_event_cannot_be_hidden_by_done() {
        for bad in ["{", "oops", "null", "[]"] {
            let mut parser = SseBuffer::default();
            parser.push(format!("data: {bad}\n\ndata: [DONE]\n\n").as_bytes());
            assert!(parser.next().is_err());
        }
        let mut parser = SseBuffer::default();
        parser.push(b": ping\ndata: {\ndata: \"n\":1}\n\n");
        assert!(matches!(parser.next().unwrap(), Some(SseData::Json(v)) if v["n"] == 1));
    }

    #[test]
    fn sse_buffer_keeps_utf8_split_across_network_chunks() {
        let mut parser = SseBuffer::default();
        let message = "data: {\"text\":\"栗\"}\r\n".as_bytes();
        let split = message.iter().position(|&b| b > 127).unwrap() + 1;
        parser.push(&message[..split]);
        assert!(parser.next().unwrap().is_none());
        parser.push(&message[split..]);
        let Some(SseData::Json(event)) = parser.next().unwrap() else {
            panic!("expected an SSE event")
        };
        assert_eq!(event["text"], "栗");
    }
}
