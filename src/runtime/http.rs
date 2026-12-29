//! HTTP for the model calls and the sign-in, standard blocking I/O behind a channel.
//!
//! A model call runs in a worker thread that sends the response's lines through a channel. The agent's thread waits
//! on the channel and checks the cancel flag every 100 ms, so a person's interrupt is never stuck behind a read that
//! waits on the network. On cancel the waiting side returns; the worker ends at its next read or write.

use rustls_platform_verifier::ConfigVerifierExt;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(100);

/// What went wrong below HTTP, in the classes the retry logic needs.
#[derive(Debug, Clone, PartialEq)]
pub enum NetError {
    /// Nothing listens at the address: ECONNREFUSED.
    Refused(String),
    /// The name could not be resolved.
    Dns(String),
    /// No answer in time.
    Timeout(String),
    /// TLS failed; `cert` when the certificate was not accepted (retrying cannot fix that).
    Tls { cert: bool, msg: String },
    /// The network is down or unreachable, a reset, or any other I/O failure.
    Other { connection: bool, msg: String },
}

impl NetError {
    /// `connection_failure`: the network itself, which can come back without a new turn.
    pub fn connection_failure(&self) -> bool {
        matches!(self, NetError::Refused(_) | NetError::Dns(_) | NetError::Other { connection: true, .. })
    }

    /// `_connection_problem`: in words rather than an error's debug text.
    pub fn describe(&self) -> String {
        match self {
            NetError::Refused(_) => "the connection was refused (is the service running at that address?)".into(),
            NetError::Dns(_) => "the service's address could not be found (DNS); check the network or api_base".into(),
            NetError::Timeout(_) => "the service did not answer in time".into(),
            NetError::Tls { msg, .. } => format!("could not reach the service: {msg}"),
            NetError::Other { msg, .. } => {
                if msg.is_empty() {
                    "the connection failed".into()
                } else {
                    format!("the connection failed ({msg})")
                }
            }
        }
    }

    pub fn message(&self) -> &str {
        match self {
            NetError::Refused(m) | NetError::Dns(m) | NetError::Timeout(m) => m,
            NetError::Tls { msg, .. } | NetError::Other { msg, .. } => msg,
        }
    }
}

fn classify_io(e: &std::io::Error) -> NetError {
    use std::io::ErrorKind as K;
    let msg = e.to_string();
    match e.kind() {
        K::ConnectionRefused => NetError::Refused(msg),
        K::TimedOut | K::WouldBlock => NetError::Timeout(msg),
        K::ConnectionReset | K::ConnectionAborted | K::BrokenPipe | K::NotConnected => {
            NetError::Other { connection: true, msg }
        }
        _ => classify_text(&msg, false),
    }
}

fn classify_text(msg: &str, connect: bool) -> NetError {
    let low = msg.to_lowercase();
    if low.contains("refused") || low.contains("os error 61") || low.contains("os error 111") {
        NetError::Refused(msg.into())
    } else if low.contains("timed out") || low.contains("timeout") {
        NetError::Timeout(msg.into())
    } else if low.contains("certificate") || low.contains("unknownissuer") || low.contains("invalidcertificate") {
        NetError::Tls { cert: true, msg: msg.into() }
    } else if low.contains("tls") || low.contains("handshake") {
        NetError::Tls { cert: false, msg: msg.into() }
    } else if low.contains("unreachable") || low.contains("network is down") || low.contains("reset") {
        NetError::Other { connection: true, msg: msg.into() }
    } else {
        NetError::Other { connection: connect, msg: msg.into() }
    }
}

fn classify(err: &ureq::Transport) -> NetError {
    use ureq::ErrorKind as K;
    let msg = err.to_string();
    match err.kind() {
        K::Dns => NetError::Dns(msg),
        K::ConnectionFailed => classify_text(&msg, true),
        K::Io => {
            let inner = std::error::Error::source(err).and_then(|s| s.downcast_ref::<std::io::Error>());
            match inner {
                Some(io) => classify_io(io),
                None => classify_text(&msg, false),
            }
        }
        _ => classify_text(&msg, false),
    }
}

/// An HTTP failure of a simple (sign-in) request.
#[derive(Debug)]
pub enum HttpError {
    Status { status: u16, body: String },
    Net(NetError),
    Parse(String),
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HttpError::Status { status, body } => write!(f, "HTTP {status}: {}", crate::util::clip(body, 300)),
            HttpError::Net(n) => write!(f, "{}", n.describe()),
            HttpError::Parse(m) => write!(f, "{m}"),
        }
    }
}

/// A minimal TLS config with no root certificates, for plain `http://` loopback agents so `ureq` never loads
/// OS root certificates just to talk to localhost.
pub(crate) fn plain_tls_config() -> Arc<rustls::ClientConfig> {
    static PLAIN: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    PLAIN
        .get_or_init(|| {
            Arc::new(
                rustls::ClientConfig::builder()
                    .with_root_certificates(rustls::RootCertStore::empty())
                    .with_no_client_auth(),
            )
        })
        .clone()
}

/// Shared platform-verified TLS config cached for the process, enabling TLS session resumption across requests
/// and avoiding repeated OS root certificate loading.
pub(crate) fn platform_tls_config() -> Result<Arc<rustls::ClientConfig>, &'static str> {
    static PLATFORM: OnceLock<Result<Arc<rustls::ClientConfig>, &'static str>> = OnceLock::new();
    PLATFORM
        .get_or_init(|| rustls::ClientConfig::with_platform_verifier().map(Arc::new).map_err(|_| "TLS setup failed"))
        .clone()
}

/// A redirect would hand the request, with its credentials and the conversation, to an address nobody configured.
pub const REDIRECTED: &str = "The API returned a redirect. Configure the final API address instead.";

fn is_loopback(url: &str) -> bool {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.trim_matches(|c| c == '[' || c == ']').to_lowercase()))
        .map(|h| h == "localhost" || h == "::1" || h.starts_with("127."))
        .unwrap_or(false)
}

#[derive(PartialEq, Eq)]
struct AgentKey {
    plain_loopback: bool,
    loopback: bool,
    read_timeout_ms: u64,
    proxy_env: Option<[Option<String>; 6]>,
}

fn proxy_env_snapshot() -> [Option<String>; 6] {
    [
        std::env::var("HTTP_PROXY").ok(),
        std::env::var("http_proxy").ok(),
        std::env::var("HTTPS_PROXY").ok(),
        std::env::var("https_proxy").ok(),
        std::env::var("NO_PROXY").ok(),
        std::env::var("no_proxy").ok(),
    ]
}

/// A pooled client: the system proxy from the environment, never for an address on this machine.
/// Reusing the `ureq::Agent` preserves HTTP/1.1 keep-alive connections and TLS session state across turns.
/// Only the address asked for gets the request: redirects are not followed.
pub fn agent_for(url: &str, read_timeout: Duration) -> ureq::Agent {
    let loopback = is_loopback(url);
    let plain_loopback = loopback && url.starts_with("http://");
    let key = AgentKey {
        plain_loopback,
        loopback,
        read_timeout_ms: read_timeout.as_millis() as u64,
        proxy_env: (!loopback).then(proxy_env_snapshot),
    };
    static POOL: OnceLock<Mutex<Vec<(AgentKey, ureq::Agent)>>> = OnceLock::new();
    let pool = POOL.get_or_init(|| Mutex::new(Vec::new()));
    if let Ok(guard) = pool.lock() {
        if let Some((_, agent)) = guard.iter().find(|(k, _)| *k == key) {
            return agent.clone();
        }
    }
    let mut b = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(30))
        .timeout_read(read_timeout)
        .timeout_write(Duration::from_secs(300))
        .user_agent(&format!("freehand/{}", super::agent::VERSION));
    if plain_loopback {
        b = b.tls_config(plain_tls_config());
    } else if let Ok(cfg) = platform_tls_config() {
        b = b.tls_config(cfg);
    }
    if !loopback {
        b = b.try_proxy_from_env(true);
    }
    let agent = b.redirects(0).build();
    if let Ok(mut guard) = pool.lock() {
        if guard.len() >= 16 {
            guard.remove(0);
        }
        guard.push((key, agent.clone()));
    }
    agent
}

/// `Retry-After` as seconds: a number, or an HTTP date.
pub fn retry_after(value: Option<&str>) -> Option<f64> {
    let raw = value?.trim();
    let secs = match raw.parse::<f64>() {
        Ok(s) => s,
        Err(_) => {
            let when = chrono::DateTime::parse_from_rfc2822(raw).ok()?;
            when.timestamp() as f64 - crate::util::now()
        }
    };
    if secs.is_finite() {
        Some(secs.max(0.0))
    } else {
        None
    }
}

fn header_retry(resp: &ureq::Response) -> Option<f64> {
    retry_after(resp.header("retry-after"))
}

/// POST a form, read a JSON answer ({} for an empty body). For the sign-in; not cancellable.
pub fn post_form(url: &str, fields: &[(&str, &str)], timeout: Duration) -> Result<serde_json::Value, HttpError> {
    let agent = agent_for(url, timeout);
    let resp = agent.post(url).set("Accept", "application/json").send_form(fields);
    read_json_response(resp)
}

pub(super) fn post_json(
    url: &str,
    data: &serde_json::Value,
    timeout: Duration,
) -> Result<serde_json::Value, HttpError> {
    let resp = agent_for(url, timeout)
        .post(url)
        .set("Accept", "application/json")
        .set("Content-Type", "application/json")
        .send_string(&crate::pyjson::dumps(data));
    read_json_response(resp)
}

pub fn get_json(url: &str, token: Option<&str>, timeout: Duration) -> Result<serde_json::Value, HttpError> {
    let agent = agent_for(url, timeout);
    let mut req = agent.get(url).set("Accept", "application/json");
    if let Some(t) = token {
        req = req.set("Authorization", &format!("Bearer {t}"));
    }
    read_json_response(req.call())
}

/// GET a JSON document with the given headers (e.g. Anthropic's x-api-key and anthropic-version).
pub fn get_json_with(url: &str, headers: &[(&str, &str)], timeout: Duration) -> Result<serde_json::Value, HttpError> {
    let agent = agent_for(url, timeout);
    let mut req = agent.get(url).set("Accept", "application/json");
    for (k, v) in headers {
        req = req.set(k, v);
    }
    read_json_response(req.call())
}

fn read_json_response(resp: Result<ureq::Response, ureq::Error>) -> Result<serde_json::Value, HttpError> {
    match resp {
        Ok(r) if (300..400).contains(&r.status()) => {
            Err(HttpError::Status { status: r.status(), body: REDIRECTED.into() })
        }
        Ok(r) => {
            let text = r.into_string().map_err(|e| HttpError::Net(classify_io(&e)))?;
            if text.trim().is_empty() {
                return Ok(serde_json::json!({}));
            }
            serde_json::from_str(&text).map_err(|e| HttpError::Parse(e.to_string()))
        }
        Err(ureq::Error::Status(status, r)) => {
            Err(HttpError::Status { status, body: r.into_string().unwrap_or_default() })
        }
        Err(ureq::Error::Transport(t)) => Err(HttpError::Net(classify(&t))),
    }
}

/// Why a model call's POST did not give a response to read.
#[derive(Debug)]
pub enum PostError {
    /// The service answered with an error status (HTTPStatusError).
    Status {
        status: u16,
        body: String,
        retry_after: Option<f64>,
    },
    Net(NetError),
    Cancelled,
}

/// Why reading a response that had started stopped early.
#[derive(Debug)]
pub enum ReadError {
    Net(NetError),
    /// The connection stayed alive on keep-alives, but no part of the reply came within this limit (StreamStalled).
    Stalled(Duration),
    Cancelled,
}

/// Whether a line of an SSE body belongs to the reply: the `data:` lines of everything but a ping or keepalive event.
fn is_reply_data(line: &[u8]) -> bool {
    fn skip_ws(mut s: &[u8]) -> &[u8] {
        while let Some(&b) = s.first() {
            if b.is_ascii_whitespace() || b == 0x0b {
                s = &s[1..];
            } else {
                break;
            }
        }
        s
    }
    let Some(mut rest) = line.strip_prefix(b"data:") else {
        return false;
    };
    rest = skip_ws(rest);
    let Some(r) = rest.strip_prefix(b"{") else { return true };
    rest = skip_ws(r);
    let Some(r) = rest.strip_prefix(b"\"type\"") else { return true };
    rest = skip_ws(r);
    let Some(r) = rest.strip_prefix(b":") else { return true };
    rest = skip_ws(r);
    !(rest.starts_with(b"\"ping\"") || rest.starts_with(b"\"keepalive\""))
}

enum Msg {
    Head { content_type: String, retry_after: Option<f64> },
    Chunk(Vec<u8>),
    End,
    Fail(PostError),
    ReadFail(NetError),
}

/// A response being read line by line, as it arrives.
pub struct Streamed {
    pub content_type: String,
    pub retry_after: Option<f64>,
    rx: Receiver<Msg>,
    cancel: Arc<AtomicBool>,
    done: bool,
    /// When the last reply data came, and how long keep-alives may go on without any.
    watch: Option<(Instant, Duration)>,
    buf: Vec<u8>,
    pos: usize,
    chunk_reset: bool,
}

impl Streamed {
    /// Count the idle limit of this stream in reply data too, not only in bytes. The read timeout is reset by anything
    /// that arrives, and a service (or a proxy in front of it) that has stopped producing a reply can go on sending
    /// keep-alives for hours. Dropping the stream after the error closes its connection.
    pub fn stall_after(&mut self, limit: Duration) {
        self.watch = Some((Instant::now(), limit));
    }

    fn check_stall(&self) -> Result<(), ReadError> {
        match self.watch {
            Some((seen, limit)) if seen.elapsed() >= limit => Err(ReadError::Stalled(limit)),
            _ => Ok(()),
        }
    }

    /// Reads the next line with its line ending into `out`. Returns `false` at EOF.
    pub fn next_line_into(&mut self, out: &mut Vec<u8>) -> Result<bool, ReadError> {
        out.clear();
        if self.done && self.pos >= self.buf.len() {
            return Ok(false);
        }
        loop {
            if self.pos < self.buf.len() {
                if let Some(nl) = self.buf[self.pos..].iter().position(|&b| b == b'\n') {
                    let end = self.pos + nl + 1;
                    out.extend_from_slice(&self.buf[self.pos..end]);
                    self.pos = end;
                    if self.pos >= self.buf.len() {
                        self.buf.clear();
                        self.pos = 0;
                    }
                    if let Some((seen, _)) = &mut self.watch {
                        if is_reply_data(out) {
                            if !self.chunk_reset {
                                *seen = Instant::now();
                                self.chunk_reset = true;
                            }
                        } else if !self.chunk_reset {
                            self.check_stall()?;
                        }
                    }
                    return Ok(true);
                }
                out.extend_from_slice(&self.buf[self.pos..]);
                self.buf.clear();
                self.pos = 0;
            }
            if self.done {
                return Ok(!out.is_empty());
            }
            if self.cancel.load(Ordering::Relaxed) {
                return Err(ReadError::Cancelled);
            }
            match self.rx.recv_timeout(TICK) {
                Ok(Msg::Chunk(c)) => {
                    self.buf = c;
                    self.pos = 0;
                    self.chunk_reset = false;
                }
                Ok(Msg::End) => {
                    self.done = true;
                    if !out.is_empty() {
                        if let Some((seen, _)) = &mut self.watch {
                            if is_reply_data(out) {
                                *seen = Instant::now();
                            } else {
                                self.check_stall()?;
                            }
                        }
                        return Ok(true);
                    }
                    return Ok(false);
                }
                Ok(Msg::ReadFail(n)) => {
                    self.done = true;
                    return Err(ReadError::Net(n));
                }
                Ok(_) => continue,
                Err(RecvTimeoutError::Timeout) => self.check_stall()?,
                Err(RecvTimeoutError::Disconnected) => {
                    self.done = true;
                    return Err(ReadError::Net(NetError::Other { connection: true, msg: "reader stopped".into() }));
                }
            }
        }
    }

    /// The next line with its line ending, or None at the end of the body.
    pub fn next_line(&mut self) -> Result<Option<Vec<u8>>, ReadError> {
        let mut out = Vec::new();
        if self.next_line_into(&mut out)? {
            Ok(Some(out))
        } else {
            Ok(None)
        }
    }

    /// The whole remaining body.
    pub fn read_all(&mut self) -> Result<Vec<u8>, ReadError> {
        let mut out = vec![];
        let mut line = Vec::with_capacity(256);
        while self.next_line_into(&mut line)? {
            out.extend_from_slice(&line);
        }
        Ok(out)
    }
}

/// POST `body` and start reading the answer. `idle` is how long the service may stay silent (the
/// stream_idle_timeout_ms setting); `cancel` stops the wait.
pub fn post_streamed(
    url: &str,
    headers: &[(String, String)],
    body: Vec<u8>,
    idle: Duration,
    cancel: Arc<AtomicBool>,
) -> Result<Streamed, PostError> {
    let (tx, rx) = mpsc::channel::<Msg>();
    let url_owned = url.to_string();
    let headers = headers.to_vec();
    std::thread::Builder::new()
        .name("freehand-http".into())
        .spawn(move || {
            let agent = agent_for(&url_owned, idle);
            let mut req = agent.post(&url_owned);
            for (k, v) in &headers {
                req = req.set(k, v);
            }
            match req.send_bytes(&body) {
                Ok(resp) if (300..400).contains(&resp.status()) => {
                    let status = resp.status();
                    let failure = PostError::Status { status, body: REDIRECTED.into(), retry_after: None };
                    let _ = tx.send(Msg::Fail(failure));
                }
                Ok(resp) => {
                    let content_type = resp.header("content-type").unwrap_or("").to_string();
                    let ra = header_retry(&resp);
                    if tx.send(Msg::Head { content_type, retry_after: ra }).is_err() {
                        return;
                    }
                    let mut reader = resp.into_reader();
                    let mut scratch = [0u8; 16 * 1024];
                    loop {
                        match reader.read(&mut scratch) {
                            Ok(0) => {
                                let _ = tx.send(Msg::End);
                                return;
                            }
                            Ok(n) => {
                                if tx.send(Msg::Chunk(scratch[..n].to_vec())).is_err() {
                                    return;
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(e) => {
                                let _ = tx.send(Msg::ReadFail(classify_io(&e)));
                                return;
                            }
                        }
                    }
                }
                Err(ureq::Error::Status(status, resp)) => {
                    let ra = header_retry(&resp);
                    let mut text = String::new();
                    let _ = resp.into_reader().take(4_000_000).read_to_string(&mut text);
                    let _ = tx.send(Msg::Fail(PostError::Status { status, body: text, retry_after: ra }));
                }
                Err(ureq::Error::Transport(t)) => {
                    let _ = tx.send(Msg::Fail(PostError::Net(classify(&t))));
                }
            }
        })
        .map_err(|e| PostError::Net(NetError::Other { connection: false, msg: e.to_string() }))?;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(PostError::Cancelled);
        }
        match rx.recv_timeout(TICK) {
            Ok(Msg::Head { content_type, retry_after }) => {
                return Ok(Streamed {
                    content_type,
                    retry_after,
                    rx,
                    cancel,
                    done: false,
                    watch: None,
                    buf: Vec::new(),
                    pos: 0,
                    chunk_reset: false,
                });
            }
            Ok(Msg::Fail(e)) => return Err(e),
            Ok(_) => continue,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                return Err(PostError::Net(NetError::Other { connection: false, msg: "request thread stopped".into() }))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_numbers_and_dates() {
        assert_eq!(retry_after(Some("3")), Some(3.0));
        assert_eq!(retry_after(Some("-2")), Some(0.0));
        assert_eq!(retry_after(Some("Wed, 21 Oct 2015 07:28:00 GMT")), Some(0.0));
        assert_eq!(retry_after(Some("soon")), None);
        assert_eq!(retry_after(None), None);
    }

    #[test]
    fn only_reply_data_resets_the_stall_watch() {
        for line in ["data: {\"type\": \"response.created\"}\n", "data: [DONE]\n", "data: {\"type\": \"pinged\"}\n"] {
            assert!(is_reply_data(line.as_bytes()), "{line}");
        }
        let keepalives = [
            ": keep-alive\n",
            "\n",
            "event: message\n",
            "retry: 5\n",
            "data: {\"type\": \"ping\"}\n",
            "data:{ \"type\" : \"keepalive\", \"sequence_number\": 1}\n",
        ];
        for line in keepalives {
            assert!(!is_reply_data(line.as_bytes()), "{line}");
        }
    }

    #[test]
    fn loopback_hosts() {
        assert!(is_loopback("http://127.0.0.1:4000/v1"));
        assert!(is_loopback("http://localhost/v1"));
        assert!(is_loopback("http://[::1]:8080"));
        assert!(!is_loopback("https://api.openai.com/v1"));
    }

    #[test]
    fn refused_connection_is_classified() {
        // a port nothing listens on: bind, take the port, close
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let cancel = Arc::new(AtomicBool::new(false));
        let err = post_streamed(&format!("http://127.0.0.1:{port}/x"), &[], vec![], Duration::from_secs(5), cancel)
            .err()
            .unwrap();
        match err {
            PostError::Net(n) => assert!(matches!(n, NetError::Refused(_)), "{n:?}"),
            other => panic!("{other:?}"),
        }
    }
}
