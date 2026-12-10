//! A1: SSE parsing and the streaming POST.
#[cfg(not(feature = "https"))]
use crate::http::https_disabled;
use crate::http::{build_request, connect, framing_of, header, parse_head, BodyDecoder, Conn};
#[cfg(feature = "https")]
use crate::http::{tls_client, tls_error};
use crate::Url;
#[cfg(feature = "https")]
use oxa_http::client;
use oxa_http::sse::{Frame, Framer};
use oxa_proto::{codes, CancelToken, OxaError};
#[cfg(feature = "https")]
use std::cell::Cell;
#[cfg(feature = "https")]
use std::time::Duration;

/// One parsed SSE item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseEvent {
    /// The payload of a `data:` event (multi-line data joined with `\n`), `[DONE]` excluded.
    Data(String),
    /// A comment line without the leading `:` and one optional space (`prefill 10/200`).
    Comment(String),
    /// `data: [DONE]`.
    Done,
}

/// Incremental SSE parser. Correct for any split of the byte stream, including inside a UTF-8
/// sequence and between `\r` and `\n` (acceptance: split at every byte offset).
///
/// Lines end at `\n`, `\r\n` or a lone `\r`. A blank line dispatches the pending `data:` lines
/// as one event; a comment is delivered as soon as its line ends. Other fields (`event:`, `id:`,
/// `retry:`) are ignored: the controller's in-stream error is `event: error` + `data: {"error":..}`
/// and is recognised by its data (F3).
///
/// The line machinery is the shared `oxa_http::sse::Framer`; this type decodes its frames to text.
#[derive(Default)]
pub struct SseParser {
    framer: Framer,
    /// The last byte was `\r`, so a following `\n` belongs to the same line break.
    after_cr: bool,
    /// Bytes of the complete `data:` lines (prefix included) of the event being assembled.
    data_bytes: usize,
}

impl std::fmt::Debug for SseParser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SseParser")
            .field("pending_line", &self.framer.pending_line())
            .field("data_bytes", &self.data_bytes)
            .finish()
    }
}

impl SseParser {
    pub fn new() -> SseParser {
        SseParser::default()
    }

    /// Bound incomplete lines and multiline event data before buffering another
    /// byte. Complete events may continue indefinitely without accumulating.
    pub fn feed_bounded(&mut self, bytes: &[u8], maximum: usize) -> Result<Vec<SseEvent>, OxaError> {
        let mut events = Vec::new();
        for &byte in bytes {
            if self.framer.pending_line().saturating_add(self.data_bytes) >= maximum {
                return Err(broken("SSE event exceeds its buffer limit"));
            }
            events.extend(self.push(byte));
        }
        Ok(events)
    }

    /// Feed bytes; returns the events completed by them, in order.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<SseEvent> {
        bytes.iter().filter_map(|&byte| self.push(byte)).collect()
    }

    fn push(&mut self, byte: u8) -> Option<SseEvent> {
        let line = self.framer.pending_line();
        let data = self.framer.pending_data();
        let continues_crlf = byte == b'\n' && self.after_cr;
        self.after_cr = byte == b'\r';
        let frame = self.framer.push(byte);
        if matches!(byte, b'\r' | b'\n') && !continues_crlf {
            if line == 0 {
                self.data_bytes = 0;
            } else if self.framer.pending_data() > data {
                // The line just ended was a `data` line: count it whole, prefix included.
                self.data_bytes = self.data_bytes.saturating_add(line);
            }
        }
        frame.map(|frame| match frame {
            Frame::Data(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                if text == "[DONE]" {
                    SseEvent::Done
                } else {
                    SseEvent::Data(text.into_owned())
                }
            }
            Frame::Comment(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                SseEvent::Comment(text.strip_prefix(' ').unwrap_or(&text).to_string())
            }
        })
    }
}

/// Whether the caller wants more events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    Continue,
    /// Stop reading and close the connection (not an error).
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamOpts {
    pub connect_timeout_ms: u64,
    /// Maximum time without receiving any byte (headers, data or comment). Default 900 000.
    pub silence_limit_ms: u64,
}

impl Default for StreamOpts {
    fn default() -> Self {
        StreamOpts {
            connect_timeout_ms: 5_000,
            silence_limit_ms: 900_000,
        }
    }
}

/// How a stream ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEnd {
    pub status: u16,
    /// At least one `Data` event was delivered (after this, no retry is allowed).
    pub got_data: bool,
    /// `[DONE]` was received. A server that closes right after `[DONE]` is a clean end.
    pub done: bool,
    /// Body of a non-2xx response.
    pub error_body: Option<String>,
    /// `Retry-After` of a non-2xx response, in whole seconds (the delta-seconds form only; an
    /// HTTP-date is ignored). The controller sends `Retry-After: 30` with its queue-full 503.
    pub retry_after: Option<u32>,
}

/// POST `body` and stream the SSE response to `on`.
///
/// * Non-2xx: returns `Ok` with `status` and `error_body` (the caller maps 400
///   `exceed_context_size_error` to `context_overflow`).
/// * Refused / unreachable: `Err(engine_down)` + hint. Silence past the limit or a close before
///   `[DONE]`: `Err(stream_broken)`. Cancel: `Err(aborted)`, the socket is closed at once.
/// * Polls `cancel` at least every 100 ms (socket read timeout).
///
/// `[DONE]` ends the call at once with `done = true`; the server may close or keep the socket.
/// Comments count as liveness, so there is no wall-clock limit.
pub fn post_sse(
    url: &Url,
    path: &str,
    headers: &[(&str, String)],
    body: &[u8],
    opts: &StreamOpts,
    cancel: &CancelToken,
    on: &mut dyn FnMut(SseEvent) -> Flow,
) -> Result<SseEnd, OxaError> {
    post_with_policy(
        url,
        path,
        headers,
        body,
        ReadPolicy {
            stream: opts,
            maximum: None,
        },
        cancel,
        on,
    )
}

/// The existing SSE transport with a cap on buffered events and HTTP error bodies.
pub struct BoundedStreamOpts {
    pub stream: StreamOpts,
    pub max_event_bytes: usize,
}
pub fn post_sse_bounded(
    url: &Url,
    path: &str,
    headers: &[(&str, String)],
    body: &[u8],
    opts: &BoundedStreamOpts,
    cancel: &CancelToken,
    on: &mut dyn FnMut(SseEvent) -> Flow,
) -> Result<SseEnd, OxaError> {
    if opts.max_event_bytes == 0 {
        return Err(broken("SSE buffer limit must be positive"));
    }
    post_with_policy(
        url,
        path,
        headers,
        body,
        ReadPolicy {
            stream: &opts.stream,
            maximum: Some(opts.max_event_bytes),
        },
        cancel,
        on,
    )
}

struct ReadPolicy<'a> {
    stream: &'a StreamOpts,
    maximum: Option<usize>,
}
fn post_with_policy(
    url: &Url,
    path: &str,
    headers: &[(&str, String)],
    body: &[u8],
    policy: ReadPolicy<'_>,
    cancel: &CancelToken,
    on: &mut dyn FnMut(SseEvent) -> Flow,
) -> Result<SseEnd, OxaError> {
    #[cfg(not(feature = "https"))]
    if url.tls {
        return Err(https_disabled());
    }
    let opts = policy.stream;
    let mut all: Vec<(&str, String)> = headers.to_vec();
    if !has_header(headers, "content-type") {
        all.push(("Content-Type", "application/json".to_string()));
    }
    if !has_header(headers, "accept") {
        all.push(("Accept", "text/event-stream".to_string()));
    }
    #[cfg(feature = "https")]
    if url.tls {
        return post_https(url, path, &all, body, policy, cancel, on);
    }
    let req = build_request("POST", url, path, &all, body)?;

    let stream = connect(url, opts.connect_timeout_ms, cancel)?;
    let mut conn = Conn::new(
        stream,
        cancel,
        opts.silence_limit_ms,
        codes::STREAM_BROKEN,
        codes::STREAM_BROKEN,
    )?;
    conn.write_all(&req)?;

    let (head, rest) = conn.read_head()?;
    let parsed = parse_head(&head).map_err(|m| broken(&m))?;
    let status = parsed.status;
    let framing = framing_of(&parsed.headers).map_err(|m| broken(&m))?;
    let mut dec = BodyDecoder::new(framing);

    if !(200..300).contains(&status) {
        // Read the error body to the end; a broken body still reports the status.
        let mut body = Vec::new();
        let mut failure = dec.feed(&rest, &mut body).err();
        if policy.maximum.is_some_and(|limit| body.len() > limit) {
            return Err(broken("HTTP error body exceeds its buffer limit"));
        }
        let mut buf = [0u8; 4096];
        while failure.is_none() && !dec.done() {
            match conn.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if let Err(e) = dec.feed(&buf[..n], &mut body) {
                        failure = Some(e);
                    }
                    if policy.maximum.is_some_and(|limit| body.len() > limit) {
                        return Err(broken("HTTP error body exceeds its buffer limit"));
                    }
                }
                Err(e) => failure = Some(e),
            }
        }
        if let Some(e) = failure {
            if e.code == codes::ABORTED {
                return Err(e);
            }
        }
        let retry_after = header(&parsed.headers, "retry-after").and_then(|v| v.trim().parse::<u32>().ok());
        return Ok(SseEnd {
            status,
            got_data: false,
            done: false,
            error_body: Some(String::from_utf8_lossy(&body).into_owned()),
            retry_after,
        });
    }

    let mut parser = SseParser::new();
    let mut end = SseEnd {
        status,
        got_data: false,
        done: false,
        error_body: None,
        retry_after: None,
    };
    if deliver(&rest, &mut dec, &mut parser, &mut end, policy.maximum, on)? {
        return Ok(end);
    }
    let mut chunk = vec![0u8; 16 * 1024];
    while !dec.done() {
        let n = conn.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        if deliver(&chunk[..n], &mut dec, &mut parser, &mut end, policy.maximum, on)? {
            return Ok(end);
        }
    }
    if end.done {
        return Ok(end);
    }
    Err(broken("the engine closed the stream before [DONE]"))
}

#[cfg(feature = "https")]
fn post_https(
    url: &Url,
    path: &str,
    headers: &[(&str, String)],
    body: &[u8],
    policy: ReadPolicy<'_>,
    cancel: &CancelToken,
    on: &mut dyn FnMut(SseEvent) -> Flow,
) -> Result<SseEnd, OxaError> {
    url.check_engine_host()?;
    let req = client::Request {
        method: "POST",
        url: &url.request_url(path),
        headers,
        body,
        connect_timeout: Duration::from_millis(policy.stream.connect_timeout_ms),
        silence: Duration::from_millis(policy.stream.silence_limit_ms),
        total: None,
        max_body: 0,
    };
    post_with_client(tls_client()?, &req, policy.maximum, cancel, on)
}

#[cfg(feature = "https")]
fn post_with_client(
    client: &client::Client,
    req: &client::Request<'_>,
    maximum: Option<usize>,
    cancel: &CancelToken,
    on: &mut dyn FnMut(SseEvent) -> Flow,
) -> Result<SseEnd, OxaError> {
    let status = Cell::new(0);
    let mut end = SseEnd {
        status: 0,
        got_data: false,
        done: false,
        error_body: None,
        retry_after: None,
    };
    let mut retry_after = None;
    let mut parser = SseParser::new();
    let mut error_body = Vec::new();
    let maximum = maximum.unwrap_or(16 * 1024 * 1024);
    let mut failed = None;
    let mut stopped = false;
    let result = client.stream(
        req,
        cancel,
        &mut |code, response_headers| {
            status.set(code);
            retry_after = header(response_headers, "retry-after").and_then(|v| v.trim().parse().ok());
            client::Flow::Continue
        },
        &mut |bytes| {
            if !(200..300).contains(&status.get()) {
                if error_body.len().saturating_add(bytes.len()) > maximum {
                    failed = Some(broken("HTTP error body exceeds its buffer limit"));
                    return client::Flow::Stop;
                }
                error_body.extend_from_slice(bytes);
                return client::Flow::Continue;
            }
            match deliver_payload(bytes, &mut parser, &mut end, Some(maximum), on) {
                Ok(true) => {
                    stopped = true;
                    client::Flow::Stop
                }
                Ok(false) => client::Flow::Continue,
                Err(e) => {
                    failed = Some(e);
                    client::Flow::Stop
                }
            }
        },
    );
    if let Some(failed) = failed {
        return Err(failed);
    }
    end.status = status.get();
    end.retry_after = retry_after;
    if end.status != 0 && !(200..300).contains(&end.status) && result != Err(client::Error::Cancelled) {
        end.error_body = Some(String::from_utf8_lossy(&error_body).into_owned());
        return Ok(end);
    }
    result.map_err(|e| tls_error(e, true))?;
    if stopped {
        Ok(end)
    } else {
        Err(broken("the engine closed the stream before [DONE]"))
    }
}

/// Decode `bytes`, parse them and hand each event to `on`. Returns `true` when the stream is
/// over (`[DONE]` seen, or the caller asked to stop).
fn deliver(
    bytes: &[u8],
    dec: &mut BodyDecoder,
    parser: &mut SseParser,
    end: &mut SseEnd,
    maximum: Option<usize>,
    on: &mut dyn FnMut(SseEvent) -> Flow,
) -> Result<bool, OxaError> {
    let mut payload = Vec::new();
    dec.feed(bytes, &mut payload)?;
    deliver_payload(&payload, parser, end, maximum, on)
}

fn deliver_payload(
    payload: &[u8],
    parser: &mut SseParser,
    end: &mut SseEnd,
    maximum: Option<usize>,
    on: &mut dyn FnMut(SseEvent) -> Flow,
) -> Result<bool, OxaError> {
    let events = match maximum {
        Some(limit) => parser.feed_bounded(payload, limit)?,
        None => parser.feed(payload),
    };
    for ev in events {
        let is_done = ev == SseEvent::Done;
        match ev {
            SseEvent::Data(_) => end.got_data = true,
            SseEvent::Done => end.done = true,
            SseEvent::Comment(_) => {}
        }
        let flow = on(ev);
        if is_done || flow == Flow::Stop {
            return Ok(true);
        }
    }
    Ok(false)
}

fn has_header(headers: &[(&str, String)], name: &str) -> bool {
    headers.iter().any(|(n, _)| n.eq_ignore_ascii_case(name))
}

fn broken(what: &str) -> OxaError {
    OxaError::new(codes::STREAM_BROKEN, what.to_string())
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "https")]
    use super::{client, post_with_client, CancelToken, Flow};
    use super::{SseEvent, SseParser};
    #[cfg(feature = "https")]
    use std::io::{BufRead, BufReader, Write};
    #[cfg(feature = "https")]
    use std::net::TcpListener;
    #[cfg(feature = "https")]
    use std::time::Duration;

    fn data(text: &str) -> SseEvent {
        SseEvent::Data(text.to_string())
    }

    #[test]
    fn invalid_utf8_is_replaced_like_the_line_parser_did() {
        let got = SseParser::new().feed(b"data: \xff\n\n");
        assert_eq!(got, vec![data("\u{fffd}")]);
    }

    #[test]
    fn events_comments_and_done() {
        let got = SseParser::new().feed(b": prefill 10/200\r\ndata: a\ndata: b\n\ndata: [DONE]\n\n");
        assert_eq!(
            got,
            vec![
                SseEvent::Comment("prefill 10/200".into()),
                data("a\nb"),
                SseEvent::Done
            ]
        );
    }

    #[test]
    fn bound_counts_whole_data_lines_and_resets_on_a_blank_line() {
        let mut p = SseParser::new();
        // "data: ab" is 8 bytes; with 3 more pending bytes the total reaches the limit of 11.
        assert!(p.feed_bounded(b"data: ab\ndat", 11).is_ok());
        assert!(p.feed_bounded(b"a", 11).is_err());
        let mut p = SseParser::new();
        assert!(p.feed_bounded(b"data: ab\n\ndata: ab\n\n", 9).is_ok());
    }

    #[test]
    fn crlf_after_a_data_line_does_not_reset_the_bound() {
        let mut p = SseParser::new();
        assert!(p.feed_bounded(b"data: ab\r\n", 9).is_ok());
        assert!(p.feed_bounded(b"x", 9).is_ok());
        assert!(p.feed_bounded(b"y", 9).is_err());
    }

    #[test]
    #[cfg(feature = "https")]
    fn shared_client_delivers_events_and_http_errors() {
        let client = client::Client::new(client::reqwest_builder(client::Profile::Remote)).unwrap();
        for (status, body) in [
            (200, "data: {\"model\":\"local\"}\n\ndata: [DONE]\n\n"),
            (429, "provider is busy"),
        ] {
            let server = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/v1/chat/completions", server.local_addr().unwrap());
            let serve = std::thread::spawn(move || {
                let (mut stream, _) = server.accept().unwrap();
                let lines = BufReader::new(&stream).lines();
                for line in lines {
                    if line.unwrap().is_empty() {
                        break;
                    }
                }
                write!(stream, "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nRetry-After: 4\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            });
            let req = client::Request {
                method: "POST",
                url: &url,
                headers: &[],
                body: &[],
                connect_timeout: Duration::from_secs(5),
                silence: Duration::from_secs(5),
                total: None,
                max_body: 0,
            };
            let mut events = Vec::new();
            let end = post_with_client(&client, &req, Some(1024), &CancelToken::new(), &mut |event| {
                events.push(event);
                Flow::Continue
            })
            .unwrap();
            serve.join().unwrap();
            assert_eq!(end.status, status);
            if status == 200 {
                assert_eq!(events, vec![data(r#"{"model":"local"}"#), SseEvent::Done]);
                assert!(end.done);
            } else {
                assert!(events.is_empty());
                assert_eq!(end.error_body.as_deref(), Some(body));
                assert_eq!(end.retry_after, Some(4));
            }
        }
    }
}
