//! The origin and proxy can each use TLS. CONNECT is completed before adding origin headers, so a
//! proxy sees only its own credentials and the destination authority.
use crate::runtime::http::{platform_tls_config, retry_after};
use base64::{engine::general_purpose::STANDARD, Engine};
use rustls::pki_types::ServerName;
use std::{io, net::IpAddr};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
};
use tokio_rustls::TlsConnector;
use tokio_tungstenite::{
    client_async,
    tungstenite::{client::IntoClientRequest, Error},
    WebSocketStream,
};
use url::Url;

pub(super) trait Socket: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Socket for T {}
pub(super) type Stream = Box<dyn Socket>;
pub(super) type WebSocket<'a> = WebSocketStream<&'a mut Stream>;

pub(super) enum Failure {
    Connection(&'static str),
    Refused(u16, Body, Option<f64>),
}

pub(super) struct Body {
    buffered: Vec<u8>,
    length: usize,
}

impl Body {
    pub(super) async fn read(mut self, connection: Option<Stream>, end: tokio::time::Instant) -> String {
        if let Some(pipe) = connection {
            let need = self.length.saturating_sub(self.buffered.len());
            if need > 0 {
                let mut rest = pipe.take(need as u64);
                let _ = tokio::time::timeout_at(end, rest.read_to_end(&mut self.buffered)).await;
            }
        }
        String::from_utf8_lossy(&self.buffered).into_owned()
    }
}

impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        Self::Connection(match e.kind() {
            io::ErrorKind::TimedOut => "timed out",
            io::ErrorKind::ConnectionRefused => "connection refused",
            io::ErrorKind::InvalidData => "invalid connection data",
            _ => "could not reach the server",
        })
    }
}

fn authority(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn bypass(host: &str, port: u16, rules: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()) {
        return true;
    }
    let endpoint = authority(host, port);
    rules.split(',').map(|s| s.trim().trim_start_matches('.')).filter(|s| !s.is_empty()).any(|rule| {
        rule == "*"
            || [host, &endpoint].iter().any(|v| *v == rule || v.strip_suffix(rule).is_some_and(|p| p.ends_with('.')))
    })
}
fn proxy_target(raw: &str) -> Option<(Url, u16)> {
    let url = Url::parse(raw).ok()?;
    // Url canonicalises http://host:80 to http://host. Upstream defaults only an omitted port to 8080.
    let authority = raw.split_once("://")?.1.split(['/', '?', '#']).next()?;
    let explicit = authority.rsplit_once(':').and_then(|(_, p)| p.parse::<u16>().ok());
    let port = match url.scheme() {
        "http" => url.port().or(explicit).unwrap_or(8080),
        "https" => url.port().unwrap_or(443),
        _ => return None,
    };
    Some((url, port))
}

fn proxy(host: &str, port: u16, secure: bool) -> Option<(Url, u16)> {
    let env =
        |key: &str| std::env::var(key).or_else(|_| std::env::var(key.to_uppercase())).ok().filter(|v| !v.is_empty());
    if bypass(host, port, &env("no_proxy").unwrap_or_default().to_lowercase()) {
        return None;
    }
    let raw = secure.then(|| env("https_proxy")).flatten().or_else(|| env("http_proxy"))?;
    proxy_target(&raw)
}

async fn tls(stream: Stream, host: &str) -> Result<Stream, Failure> {
    let name = ServerName::try_from(host.to_owned()).map_err(|_| Failure::Connection("invalid server name"))?;
    let config = platform_tls_config().map_err(Failure::Connection)?;
    let tls = TlsConnector::from(config);
    Ok(Box::new(tls.connect(name, stream).await?))
}

fn hostname(u: &Url) -> Result<&str, Failure> {
    u.host_str().map(|v| v.trim_matches(['[', ']'])).ok_or(Failure::Connection("missing host"))
}

async fn tunnel((proxy, port): (Url, u16), destination: &str) -> Result<Stream, Failure> {
    let host = hostname(&proxy)?;
    let secure = proxy.scheme() == "https";
    let socket = TcpStream::connect((host, port)).await?;
    socket.set_nodelay(true)?;
    let mut pipe: Stream = Box::new(socket);
    if secure {
        pipe = tls(pipe, host).await?;
    }
    let mut req = format!("CONNECT {destination} HTTP/1.1\r\nHost: {destination}\r\n");
    if !proxy.username().is_empty() || proxy.password().is_some() {
        let decode = |v: &str| percent_encoding::percent_decode_str(v).decode_utf8_lossy().into_owned();
        let pair = format!("{}:{}", decode(proxy.username()), decode(proxy.password().unwrap_or("")));
        req.push_str(&format!("Proxy-Authorization: Basic {}\r\n", STANDARD.encode(pair)));
    }
    req.push_str("\r\n");
    pipe.write_all(req.as_bytes()).await?;
    pipe.flush().await?;
    let mut head = Vec::with_capacity(256);
    let mut chunk = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = pipe.read(&mut chunk).await?;
        if n == 0 {
            return Err(Failure::Connection("proxy closed connection during CONNECT"));
        }
        head.extend_from_slice(&chunk[..n]);
        if head.len() >= 65536 {
            return Err(Failure::Connection("proxy CONNECT response too large"));
        }
    }
    let status = String::from_utf8_lossy(&head).split_whitespace().nth(1).and_then(|v| v.parse().ok()).unwrap_or(502);
    if status != 200 {
        let body = Body { buffered: b"proxy CONNECT refused".to_vec(), length: 0 };
        return Err(Failure::Refused(status, body, None));
    }
    Ok(pipe)
}

pub(super) async fn open<'a>(
    url: &str,
    headers: Vec<(String, String)>,
    connection: &'a mut Option<Stream>,
) -> Result<WebSocket<'a>, Failure> {
    let invalid = || Failure::Connection("invalid WebSocket request");
    let mut url = Url::parse(url).map_err(|_| invalid())?;
    let secure = matches!(url.scheme(), "https" | "wss");
    if !matches!(url.scheme(), "http" | "https" | "ws" | "wss")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(invalid());
    }
    url.set_scheme(if secure { "wss" } else { "ws" }).map_err(|_| invalid())?;
    let host = hostname(&url)?;
    let port = url.port_or_known_default().ok_or_else(invalid)?;
    let mut pipe: Stream = if let Some(v) = proxy(host, port, secure) {
        tunnel(v, &authority(host, port)).await?
    } else {
        let socket = TcpStream::connect((host, port)).await?;
        socket.set_nodelay(true)?;
        Box::new(socket)
    };
    if secure {
        pipe = tls(pipe, host).await?;
    }
    let mut request = url.as_str().into_client_request().map_err(|_| invalid())?;
    for (key, value) in headers {
        let name =
            tokio_tungstenite::tungstenite::http::HeaderName::from_bytes(key.as_bytes()).map_err(|_| invalid())?;
        request.headers_mut().insert(name, value.parse().map_err(|_| invalid())?);
    }
    // Keep ownership of the stream on failed upgrades. Tungstenite only returns the body bytes
    // already buffered alongside the header, which can omit the service's error code or retry hint.
    let pipe = connection.insert(pipe);
    match client_async(request, &mut *pipe).await {
        Ok((socket, _)) => Ok(socket),
        Err(Error::Http(response)) => {
            let status = response.status().as_u16();
            let wait = retry_after(response.headers().get("retry-after").and_then(|v| v.to_str().ok()));
            let length = response
                .headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok()?.parse::<usize>().ok())
                .unwrap_or_default()
                .min(1024 * 1024);
            let body = Body { buffered: response.into_body().unwrap_or_default(), length };
            Err(Failure::Refused(status, body, wait))
        }
        Err(_) => Err(Failure::Connection("the server did not complete the handshake")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn proxy_ports_distinguish_an_explicit_port_80_from_an_omitted_port() {
        fn port(raw: &str) -> u16 {
            proxy_target(raw).unwrap().1
        }
        assert_eq!(port("http://proxy.test"), 8080);
        assert_eq!(port("http://proxy.test:80"), 80);
        assert_eq!(port("https://proxy.test"), 443);
    }
    #[test]
    fn ipv6_authority_and_proxy_exceptions() {
        assert_eq!(authority("2001:db8::1", 443), "[2001:db8::1]:443");
        assert_eq!(authority("host", 80), "host:80");
        for host in ["::1", "127.0.0.1", "localhost", "models.acme.test", "acme.test"] {
            assert!(bypass(host, 443, ".acme.test, example:80"));
        }
        assert!(!bypass("fakeacme.test", 443, ".acme.test"));
        assert!(bypass("example", 80, "example:80"));
        assert!(!bypass("example", 443, "example:80"));
    }
}
