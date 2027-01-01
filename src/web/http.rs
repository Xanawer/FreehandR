//! A single bounded HTTP request per loopback connection. Parsing and authorization are separate so a
//! forbidden POST can be refused without reading or allocating the body. Never log the request target.
use super::{Error, Result};
use crate::pyjson;
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader, IoSlice, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

const HEADER_LIMIT: usize = 64 * 1024;
const BODY_LIMIT: usize = 64_000_000;
pub(super) const TEXT: &str = "text/plain; charset=utf-8";

pub(super) struct Request {
    pub post: bool,
    pub keep_alive: bool,
    pub path: String,
    pub query: Value,
    pub headers: HashMap<String, String>,
}

impl Request {
    pub fn header(&self, key: &str) -> &str {
        self.headers.get(key).map_or("", String::as_str)
    }
    pub fn read(reader: &mut BufReader<&TcpStream>) -> Result<Option<Self>> {
        let mut buf = Vec::with_capacity(1024);
        let start = Instant::now();
        loop {
            let n = reader
                .by_ref()
                .take((HEADER_LIMIT - buf.len()) as u64)
                .read_until(b'\n', &mut buf)
                .map_err(|_| Error::bad("Invalid request."))?;
            if n == 0 && buf.is_empty() {
                return Ok(None);
            }
            if n == 0 || buf.len() >= HEADER_LIMIT || start.elapsed() > Duration::from_secs(15) {
                return Err(Error::bad("Invalid request headers."));
            }
            if buf.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        let mut headers = [httparse::EMPTY_HEADER; 100];
        let mut request = httparse::Request::new(&mut headers);
        if request.parse(&buf).ok() != Some(httparse::Status::Complete(buf.len())) {
            return Err(Error::bad("Invalid HTTP request."));
        }
        let post = match request.method {
            Some("GET") => false,
            Some("POST") => true,
            _ => return Err(Error::new(405, "Unsupported method.")),
        };
        let mut seen = HashMap::new();
        for h in request.headers.iter() {
            let name = h.name.to_ascii_lowercase();
            let value = std::str::from_utf8(h.value).map_err(|_| Error::bad("Invalid header."))?;
            if name == "transfer-encoding" || name == "expect" {
                return Err(Error::bad("Unsupported transfer."));
            }
            if matches!(name.as_str(), "host" | "origin" | "content-length" | "content-type" | "authorization")
                && seen.contains_key(&name)
            {
                return Err(Error::bad("Ambiguous request headers."));
            }
            seen.insert(name, value.to_owned());
        }
        let raw = request.path.unwrap_or_default();
        if !raw.starts_with('/') || raw.starts_with("//") {
            return Err(Error::bad("Invalid path."));
        }
        let (path, params) = raw.split_once('?').unwrap_or((raw, ""));
        let mut query = json!({});
        for (name, value) in url::form_urlencoded::parse(params.as_bytes()) {
            if !value.is_empty() && query.get(name.as_ref()).is_none() {
                query[name.as_ref()] = Value::String(value.into_owned());
            }
        }
        let conn = seen.get("connection").map(String::as_str).unwrap_or("");
        let has_token = |want: &str| conn.split(',').any(|t| t.trim().eq_ignore_ascii_case(want));
        let mut keep_alive = match request.version {
            // Keep GETs persistent by default and honor explicit `Connection: keep-alive` on POSTs;
            // raw HTTP/1.1 POST clients that omit Connection and read until EOF still receive close.
            Some(1) => (!post && !has_token("close")) || (post && has_token("keep-alive")),
            Some(0) => has_token("keep-alive"),
            _ => false,
        };
        if !post && seen.get("content-length").is_some_and(|v| v != "0") {
            keep_alive = false;
        }
        Ok(Some(Self { post, keep_alive, path: path.into(), query, headers: seen }))
    }

    pub fn body(&self, reader: &mut BufReader<&TcpStream>) -> Result<Value> {
        let len = self.headers.get("content-length").map_or("0", String::as_str);
        if !len.bytes().all(|c| c.is_ascii_digit()) {
            return Err(Error::bad("Invalid Content-Length header."));
        }
        let n: usize = len.parse().map_err(|_| Error::bad("Invalid Content-Length header."))?;
        if n > BODY_LIMIT {
            return Err(Error::new(413, "The request is too large."));
        }
        if n == 0 {
            return Ok(json!({}));
        }
        let mut data = Vec::with_capacity(n.min(1 << 20));
        let start = Instant::now();
        let mut buf = [0; 65536];
        while data.len() < n {
            let remain = (n - data.len()).min(buf.len());
            let count = reader.read(&mut buf[..remain]).unwrap_or(0);
            if count == 0 || start.elapsed() > Duration::from_secs(60) {
                return Err(Error::bad("Incomplete request body."));
            }
            data.extend_from_slice(&buf[..count]);
        }
        let parsed = serde_json::from_slice::<Value>(&data).map_err(|_| Error::bad("The request body is not JSON."))?;
        if !parsed.is_object() {
            return Err(Error::bad("The request body must be a JSON object."));
        }
        Ok(parsed)
    }
}

pub(super) struct Reply {
    pub status: u16,
    pub mime: &'static str,
    pub headers: Vec<(&'static str, String)>,
    body: Cow<'static, [u8]>,
}

impl Reply {
    pub fn data(mime: &'static str, body: impl Into<Cow<'static, [u8]>>) -> Self {
        Self { status: 200, mime, body: body.into(), headers: vec![] }
    }
    pub fn json(body: &Value) -> Self {
        Self::data("application/json; charset=utf-8", pyjson::to_string(body, pyjson::UNICODE).into_bytes())
    }
    pub fn text(status: u16, msg: &str) -> Self {
        Self::data(TEXT, msg.as_bytes().to_vec()).status(status)
    }
    pub fn status(mut self, status: u16) -> Self {
        self.status = status;
        self
    }
    pub fn header(mut self, k: &'static str, v: impl Into<String>) -> Self {
        let v = v.into();
        if !v.contains(['\r', '\n']) {
            self.headers.push((k, v));
        }
        self
    }
    pub fn send(self, out: &TcpStream) -> io::Result<()> {
        self.send_conn(out, false)
    }
    pub fn send_conn(self, mut out: &TcpStream, keep_alive: bool) -> io::Result<()> {
        let reason = match self.status {
            200 => "OK",
            304 => "Not Modified",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            405 => "Method Not Allowed",
            409 => "Conflict",
            413 => "Content Too Large",
            415 => "Unsupported Media Type",
            422 => "Unprocessable Content",
            429 => "Too Many Requests",
            501 => "Not Implemented",
            502 => "Bad Gateway",
            503 => "Service Unavailable",
            _ => "Internal Server Error",
        };
        let conn = if keep_alive { "keep-alive" } else { "close" };
        let mut head = String::with_capacity(256);
        let _ = write!(head, "HTTP/1.1 {} {reason}\r\n", self.status);
        if self.status != 304 {
            let _ = write!(head, "Content-Type: {}\r\nContent-Length: {}\r\n", self.mime, self.body.len());
        }
        let _ =
            write!(head, "X-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nConnection: {conn}\r\n");
        if !self.headers.iter().any(|(k, _)| *k == "Cache-Control") {
            head.push_str("Cache-Control: no-store\r\n");
        }
        for (k, v) in self.headers {
            let _ = write!(head, "{k}: {v}\r\n");
        }
        head.push_str("\r\n");
        if self.body.is_empty() {
            return out.write_all(head.as_bytes());
        }
        write_both(&mut out, head.as_bytes(), &self.body)
    }
}

fn write_both(out: &mut &TcpStream, mut a: &[u8], mut b: &[u8]) -> io::Result<()> {
    while !a.is_empty() || !b.is_empty() {
        let n = if !a.is_empty() && !b.is_empty() {
            out.write_vectored(&[IoSlice::new(a), IoSlice::new(b)])
        } else if !a.is_empty() {
            out.write(a)
        } else {
            out.write(b)
        };
        match n {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "failed to write response")),
            Ok(n) => {
                if n >= a.len() {
                    b = &b[n - a.len()..];
                    a = &[];
                } else {
                    a = &a[n..];
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn read_raw(raw: &str) -> Request {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let raw = raw.to_owned();
        let t = std::thread::spawn(move || {
            let mut client = TcpStream::connect(addr).unwrap();
            client.write_all(raw.as_bytes()).unwrap();
            let _ = client.shutdown(std::net::Shutdown::Write);
        });
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(&stream);
        let req = Request::read(&mut reader).unwrap().unwrap();
        t.join().unwrap();
        req
    }

    #[test]
    fn http11_post_honors_explicit_keep_alive_and_closes_otherwise() {
        let req = read_raw(concat!(
            "POST /api/workbench/state HTTP/1.1\r\n",
            "Host: 127.0.0.1\r\n",
            "Connection: keep-alive\r\n",
            "Content-Length: 2\r\n\r\n{}",
        ));
        assert!(req.post);
        assert!(req.keep_alive);
        let implicit = read_raw(concat!(
            "POST /api/workbench/state HTTP/1.1\r\n",
            "Host: 127.0.0.1\r\n",
            "Content-Length: 2\r\n\r\n{}",
        ));
        assert!(!implicit.keep_alive);
        let closed = read_raw(concat!(
            "POST /api/workbench/state HTTP/1.1\r\n",
            "Host: 127.0.0.1\r\n",
            "Connection: close\r\n",
            "Content-Length: 2\r\n\r\n{}",
        ));
        assert!(!closed.keep_alive);
    }
}
