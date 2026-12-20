//! HTTP transport: a shared client, retry policy for transient failures, and
//! an incremental SSE parser. All network I/O in the core goes through here.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::{CoreError, Result};

/// A request failure, classified for retry decisions.
#[derive(Debug)]
pub struct HttpError {
    pub message: String,
    pub status: Option<u16>,
}

impl HttpError {
    pub fn new(message: impl Into<String>, status: Option<u16>) -> Self {
        HttpError {
            message: message.into(),
            status,
        }
    }

    /// Transient failures get retried: network errors and 408/425/429/5xx.
    pub fn retryable(&self) -> bool {
        match self.status {
            None => true,
            Some(status) => matches!(status, 408 | 425 | 429 | 500..=599),
        }
    }
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.status {
            Some(status) => write!(f, "HTTP {status}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

/// Pumped while transport waits; returning false aborts. Implemented for
/// closures so callers keep their ergonomics.
pub trait Tick {
    fn tick(&mut self) -> bool;
}

impl<F: FnMut() -> bool> Tick for F {
    fn tick(&mut self) -> bool {
        self()
    }
}

/// Observes retries while a streaming request is established. Also a `Tick`.
pub trait RetryObserver: Tick {
    /// 1-based attempt that just failed, total attempts, delay about to be
    /// slept, and the HTTP status (None for transport errors).
    fn on_retry(&mut self, attempt: u32, max_attempts: u32, delay_ms: u64, status: Option<u16>);
}

/// The outcome of a failed streaming request.
#[derive(Debug)]
pub enum StreamRequestError {
    Http(HttpError),
    /// The `tick` callback aborted between attempts.
    Aborted,
}

impl From<StreamRequestError> for HttpError {
    fn from(error: StreamRequestError) -> HttpError {
        match error {
            StreamRequestError::Http(error) => error,
            StreamRequestError::Aborted => HttpError::new("aborted", None),
        }
    }
}

fn percent_encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        let keep = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if keep {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Retry/backoff policy, resolved from configuration.
#[derive(Debug, Clone)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub retry_base_ms: u64,
    pub idle_timeout_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            max_retries: 4,
            retry_base_ms: 1000,
            idle_timeout_ms: 600_000,
        }
    }
}

/// One complete SSE message: an optional `event:` name and joined `data:`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseMessage {
    pub event: Option<String>,
    pub data: String,
}

/// Incremental SSE parser: feed raw bytes, receive complete messages.
#[derive(Debug, Default)]
pub struct SseParser {
    buffer: Vec<u8>,
    event: Option<String>,
    data: String,
}

impl SseParser {
    pub fn new() -> Self {
        SseParser::default()
    }

    /// Feed bytes and drain every complete message they complete.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<SseMessage> {
        let mut messages = Vec::new();
        self.buffer.extend_from_slice(bytes);
        while let Some(newline) = self.buffer.iter().position(|b| *b == b'\n') {
            let mut line: Vec<u8> = self.buffer.drain(..=newline).collect();
            line.pop(); // '\n'
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            self.handle_line(&line, &mut messages);
        }
        messages
    }

    fn handle_line(&mut self, line: &[u8], messages: &mut Vec<SseMessage>) {
        if line.is_empty() {
            // A blank line dispatches the pending field set.
            if !self.data.is_empty() {
                self.data.pop(); // trailing '\n' between data lines
                messages.push(SseMessage {
                    event: self.event.take(),
                    data: std::mem::take(&mut self.data),
                });
            } else {
                self.event = None;
            }
            return;
        }
        let (field, value) = match line.iter().position(|b| *b == b':') {
            Some(0) => return, // a comment line
            Some(colon) => (&line[..colon], &line[colon + 1..]),
            None => (line, &line[..0]),
        };
        let value = value.strip_prefix(b" ").unwrap_or(value);
        match field {
            b"event" => self.event = Some(String::from_utf8_lossy(value).into_owned()),
            b"data" => {
                self.data.push_str(&String::from_utf8_lossy(value));
                self.data.push('\n');
            }
            _ => {} // id:, retry:, and extensions are ignored
        }
    }
}

/// HTTP client plus retry policy. Cloning shares the connection pool.
#[derive(Clone)]
pub struct HttpTransport {
    client: reqwest::blocking::Client,
    pub policy: RetryPolicy,
    transcript: Option<PathBuf>,
}

fn log_transcript(path: &Option<PathBuf>, record: serde_json::Value) {
    let Some(path) = path else {
        return;
    };
    let _ = crate::private::ensure_private_parent(path);
    if let Ok(mut file) = crate::private::open_private_append(path)
        && let Ok(line) = serde_json::to_string(&record)
    {
        let _ = writeln!(file, "{line}");
    }
}

impl HttpTransport {
    pub fn new(policy: RetryPolicy) -> Self {
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            // A coarse ceiling so a hung non-streaming request cannot block
            // forever; streaming reads use their own idle logic below.
            .timeout(Duration::from_secs(1800))
            .user_agent(concat!("turnip/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("reqwest client builds");
        HttpTransport {
            client,
            policy,
            transcript: None,
        }
    }

    /// Append request and response records to `path` when set.
    pub fn with_transcript(mut self, path: Option<PathBuf>) -> Self {
        self.transcript = path;
        self
    }

    /// One non-streaming request (model listings, probes). A `timeout`
    /// overrides the client default.
    pub fn request(
        &self,
        method: &str,
        url: &str,
        headers: &BTreeMap<String, String>,
        body: Option<&serde_json::Value>,
        timeout: Option<Duration>,
    ) -> std::result::Result<String, HttpError> {
        let method: reqwest::Method = method
            .parse()
            .map_err(|e| HttpError::new(format!("invalid method: {e}"), None))?;
        log_transcript(
            &self.transcript,
            serde_json::json!({
                "direction": "request",
                "method": method.as_str(),
                "url": url,
                "body": body,
            }),
        );
        let mut request = self.client.request(method, url);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        let response = match request.send() {
            Ok(response) => response,
            Err(error) => {
                log_transcript(
                    &self.transcript,
                    serde_json::json!({
                        "direction": "error",
                        "url": url,
                        "error": error.to_string(),
                    }),
                );
                return Err(HttpError::new(error.to_string(), None));
            }
        };
        let status = response.status();
        let text = match response.text() {
            Ok(text) => text,
            Err(error) => {
                log_transcript(
                    &self.transcript,
                    serde_json::json!({
                        "direction": "error",
                        "url": url,
                        "error": error.to_string(),
                    }),
                );
                return Err(HttpError::new(error.to_string(), None));
            }
        };
        log_transcript(
            &self.transcript,
            serde_json::json!({
                "direction": "response",
                "url": url,
                "status": status.as_u16(),
                "body": text,
            }),
        );
        if !status.is_success() {
            return Err(HttpError::new(
                crate::provider::api_error_message(&text),
                Some(status.as_u16()),
            ));
        }
        Ok(text)
    }

    /// POST an `application/x-www-form-urlencoded` body (OAuth device flow).
    pub fn request_form(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
        form: &[(&str, &str)],
        timeout: Option<Duration>,
    ) -> std::result::Result<String, HttpError> {
        let mut body = String::new();
        for (index, (key, value)) in form.iter().enumerate() {
            if index > 0 {
                body.push('&');
            }
            body.push_str(&percent_encode(key));
            body.push('=');
            body.push_str(&percent_encode(value));
        }
        log_transcript(
            &self.transcript,
            serde_json::json!({
                "direction": "request",
                "method": "POST",
                "url": url,
                "body": body,
            }),
        );
        let mut request = self
            .client
            .post(url)
            .header("Content-Type", "application/x-www-form-urlencoded");
        for (name, value) in headers {
            request = request.header(name, value);
        }
        request = request.body(body);
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        let response = match request.send() {
            Ok(response) => response,
            Err(error) => {
                log_transcript(
                    &self.transcript,
                    serde_json::json!({
                        "direction": "error",
                        "url": url,
                        "error": error.to_string(),
                    }),
                );
                return Err(HttpError::new(error.to_string(), None));
            }
        };
        let status = response.status();
        let text = response
            .text()
            .map_err(|e| HttpError::new(e.to_string(), None))?;
        log_transcript(
            &self.transcript,
            serde_json::json!({
                "direction": "response",
                "url": url,
                "status": status.as_u16(),
                "body": text,
            }),
        );
        if !status.is_success() {
            return Err(HttpError::new(
                crate::provider::api_error_message(&text),
                Some(status.as_u16()),
            ));
        }
        Ok(text)
    }

    /// POST an SSE stream with retries on transient failures.
    ///
    /// `observer.tick` is polled while waiting (both between retries and
    /// while a stream is quiet); returning false aborts with
    /// [`StreamRequestError::Aborted`]. `observer.on_retry` observes each
    /// retry.
    pub fn post_sse(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
        body: &serde_json::Value,
        observer: &mut dyn RetryObserver,
    ) -> std::result::Result<SseReader, StreamRequestError> {
        let max_attempts = self.policy.max_retries.saturating_add(1);
        let mut attempt = 1;
        loop {
            log_transcript(
                &self.transcript,
                serde_json::json!({
                    "direction": "request",
                    "method": "POST",
                    "url": url,
                    "attempt": attempt,
                    "body": body,
                }),
            );
            let mut request = self.client.post(url);
            for (name, value) in headers {
                request = request.header(name, value);
            }
            let request = request.json(body);
            let failure = match request.send() {
                Ok(response) => {
                    let status = response.status();
                    if status.is_success() {
                        log_transcript(
                            &self.transcript,
                            serde_json::json!({
                                "direction": "response",
                                "url": url,
                                "status": status.as_u16(),
                                "stream": true,
                            }),
                        );
                        return Ok(SseReader::spawn(
                            response,
                            self.transcript.clone(),
                            url.to_string(),
                        ));
                    }
                    let text = response.text().unwrap_or_default();
                    log_transcript(
                        &self.transcript,
                        serde_json::json!({
                            "direction": "response",
                            "url": url,
                            "status": status.as_u16(),
                            "body": text,
                        }),
                    );
                    HttpError::new(
                        crate::provider::api_error_message(&text),
                        Some(status.as_u16()),
                    )
                }
                Err(error) => {
                    log_transcript(
                        &self.transcript,
                        serde_json::json!({
                            "direction": "error",
                            "url": url,
                            "error": error.to_string(),
                        }),
                    );
                    HttpError::new(error.to_string(), None)
                }
            };
            if attempt >= max_attempts || !failure.retryable() {
                return Err(StreamRequestError::Http(failure));
            }
            // Exponential backoff with a quarter-band jitter.
            let backoff = self
                .policy
                .retry_base_ms
                .saturating_mul(1u64 << (attempt - 1).min(10));
            let noise = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_millis() as u64)
                .unwrap_or(0)
                % (backoff / 4).max(1);
            let delay_ms = backoff.saturating_sub(noise).max(1);
            observer.on_retry(attempt, max_attempts, delay_ms, failure.status);
            if !retry_sleep(delay_ms, observer) {
                return Err(StreamRequestError::Aborted);
            }
            attempt += 1;
        }
    }
}

/// Sleep with tick pumping; returns false when the caller aborted.
fn retry_sleep(ms: u64, tick: &mut dyn Tick) -> bool {
    let deadline = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < deadline {
        if !tick.tick() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    tick.tick()
}

/// Reads a streaming response on a background thread so the caller can poll
/// with timeouts (keeping Ctrl+C responsive on every platform).
pub struct SseReader {
    receiver: mpsc::Receiver<std::io::Result<Vec<u8>>>,
}

impl SseReader {
    fn spawn(
        response: reqwest::blocking::Response,
        transcript: Option<PathBuf>,
        url: String,
    ) -> SseReader {
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = response;
            let mut chunk = [0u8; 16 * 1024];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        log_transcript(
                            &transcript,
                            serde_json::json!({
                                "direction": "response_chunk",
                                "url": url,
                                "data": String::from_utf8_lossy(&chunk[..n]),
                            }),
                        );
                        if sender.send(Ok(chunk[..n].to_vec())).is_err() {
                            break; // caller went away; drop the transfer
                        }
                    }
                    Err(error) => {
                        let _ = sender.send(Err(error));
                        break;
                    }
                }
            }
        });
        SseReader { receiver }
    }

    /// Poll for the next chunk. `tick` runs about every 50 ms while waiting;
    /// returning false aborts and drops the receiver. A reader thread blocked
    /// in a socket read exits when that read returns (the connection is
    /// abandoned, not forcibly closed). Returns Ok(None) at end of stream, or
    /// Err on abort or read failure.
    pub fn next_chunk(&self, tick: &mut dyn Tick, idle_timeout_ms: u64) -> Result<Option<Vec<u8>>> {
        let idle = Instant::now();
        loop {
            match self.receiver.recv_timeout(Duration::from_millis(50)) {
                Ok(chunk) => {
                    return match chunk {
                        Ok(bytes) => Ok(Some(bytes)),
                        Err(error) => Err(CoreError::Message(error.to_string())),
                    };
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if idle.elapsed() >= Duration::from_millis(idle_timeout_ms) {
                        return Err(CoreError::message("stream stalled: no data received"));
                    }
                    if !tick.tick() {
                        return Err(CoreError::Aborted);
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(None),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_parses_events_and_data() {
        let mut parser = SseParser::new();
        let messages = parser.feed(b"event: delta\ndata: {\"a\":1}\n\ndata: solo\n\n");
        assert_eq!(
            messages,
            vec![
                SseMessage {
                    event: Some("delta".into()),
                    data: "{\"a\":1}".into()
                },
                SseMessage {
                    event: None,
                    data: "solo".into()
                },
            ]
        );
    }

    #[test]
    fn sse_handles_crlf_and_comments() {
        let mut parser = SseParser::new();
        let messages = parser.feed(b": keep-alive\r\ndata: one\r\ndata: two\r\n\r\n");
        assert_eq!(
            messages,
            vec![SseMessage {
                event: None,
                data: "one\ntwo".into()
            }]
        );
    }

    #[test]
    fn sse_splits_partial_chunks() {
        let mut parser = SseParser::new();
        assert!(parser.feed(b"data: he").is_empty());
        assert_eq!(parser.feed(b"llo\n\n").len(), 1);
    }

    #[test]
    fn form_encoding_escapes_reserved_characters() {
        assert_eq!(percent_encode("Iv1.abc-_.~"), "Iv1.abc-_.~");
        assert_eq!(
            percent_encode("urn:ietf:params:oauth:grant-type:device_code"),
            "urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code"
        );
        assert_eq!(percent_encode("a b+c"), "a%20b%2Bc");
    }

    #[test]
    fn retryability_classification() {
        assert!(HttpError::new("x", Some(429)).retryable());
        assert!(HttpError::new("x", Some(503)).retryable());
        assert!(HttpError::new("x", None).retryable());
        assert!(!HttpError::new("x", Some(400)).retryable());
        assert!(!HttpError::new("x", Some(401)).retryable());
    }

    #[cfg(unix)]
    #[test]
    fn transcript_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("turnip-transcript-{}", uuid::Uuid::new_v4()));
        let path = root.join("logs").join("transcript.jsonl");
        log_transcript(&Some(path.clone()), serde_json::json!({"a": 1}));
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        std::fs::remove_dir_all(root).ok();
    }
}
