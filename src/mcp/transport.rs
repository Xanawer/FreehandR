//! JSON lines over a private subprocess, or Streamable HTTP. An unresponsive server cannot keep the caller
//! waiting indefinitely. Each MCP request has one deadline, including notifications from the other side.
use super::{arguments, describe, fields, oauth, Cancel, Result, LIMIT};
use crate::util::{s, truthy};
use crate::{
    json_process::{left, Process},
    pyjson,
};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Read};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

pub(super) enum Transport {
    Stdio(Process),
    Http(Box<Http>),
    Proxy(super::proxy::Proxy),
}

impl Transport {
    pub fn open(name: &str, spec: &Value, own_group: bool) -> Result<Self> {
        if truthy(spec.get("url")) {
            Ok(Self::Http(Box::new(Http::new(name, spec)?)))
        } else {
            let mut cmd = Command::new(s(spec, "command"));
            let env = fields(spec, "env");
            cmd.args(arguments(spec)).envs(&env);
            if let Some(dir) = spec["cwd"].as_str().filter(|s| !s.is_empty()) {
                cmd.current_dir(dir);
            }
            let contains_ci =
                |hay: &str, needle: &[u8]| hay.as_bytes().windows(needle.len()).any(|w| w.eq_ignore_ascii_case(needle));
            let secrets = env
                .into_values()
                .chain(
                    std::env::vars()
                        .filter(|(name, _)| {
                            [b"KEY".as_slice(), b"TOKEN", b"SECRET", b"PASSWORD"].iter().any(|k| contains_ci(name, k))
                        })
                        .map(|(_, v)| v),
                )
                .collect();
            Ok(Self::Stdio(Process::start(&mut cmd, own_group, Some(secrets))?))
        }
    }
    pub fn set_version(&mut self, version: &str) -> Result<()> {
        if let Self::Http(http) = self {
            if !valid_value(version) {
                return Err("invalid protocol version".into());
            }
            http.headers.insert("MCP-Protocol-Version".into(), version.into());
        }
        Ok(())
    }
    pub fn alive(&mut self) -> bool {
        match self {
            Self::Stdio(p) => p.alive(),
            _ => true,
        }
    }
    pub fn send(&mut self, message: &Value, end: Instant, t: Duration, cancel: &Cancel) -> Result<()> {
        let wait = left(end, t, cancel)?;
        match self {
            Self::Stdio(p) => p.send(message, end, t, cancel),
            Self::Http(h) => h.send(message, wait, cancel),
            Self::Proxy(_) => unreachable!(),
        }
    }
    pub fn receive(&mut self, end: Instant, t: Duration, cancel: &Cancel) -> Result<Value> {
        match self {
            Self::Stdio(p) => p.receive(end, t, cancel),
            Self::Http(h) => h
                .inbox
                .pop_front()
                .ok_or_else(|| "the server's answer did not hold the reply that was asked for".into()),
            Self::Proxy(_) => unreachable!(),
        }
    }
}

fn valid_value(s: &str) -> bool {
    !s.chars().any(|c| c.is_control() && c != '\t')
}

pub(super) struct Http {
    address: String,
    label: String,
    headers: BTreeMap<String, String>,
    inbox: VecDeque<Value>,
    agent: ureq::Agent,
    /// The server's name and settings, when a sign-in signs its requests. A header of the person's own wins.
    account: Option<(String, Value)>,
}

enum Failed {
    /// 401, with the Bearer challenge.
    Refused(String),
    Other(String),
}

impl From<String> for Failed {
    fn from(e: String) -> Self {
        Self::Other(e)
    }
}

impl From<&str> for Failed {
    fn from(e: &str) -> Self {
        Self::Other(e.into())
    }
}

impl Http {
    fn new(name: &str, spec: &Value) -> Result<Self> {
        let address = s(spec, "url");
        let url = url::Url::parse(address).map_err(|_| "invalid MCP server URL")?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err("expected an HTTP or HTTPS URL".into());
        }
        let headers = fields(spec, "headers");
        for (k, v) in &headers {
            if k.is_empty()
                || k.bytes().any(|c| !(c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c)))
                || matches!(k.to_ascii_lowercase().as_str(), "content-length" | "host" | "transfer-encoding")
                || !valid_value(v)
            {
                return Err("invalid MCP header".into());
            }
        }
        let local = matches!(url.host(), Some(url::Host::Domain("localhost")))
            || url
                .host_str()
                .and_then(|host| host.trim_matches(['[', ']']).parse::<std::net::IpAddr>().ok())
                .is_some_and(|ip| ip.is_loopback());
        let mut builder = ureq::AgentBuilder::new().try_proxy_from_env(!local).redirects(0);
        if local && address.starts_with("http://") {
            builder = builder.tls_config(crate::runtime::http::plain_tls_config());
        } else if let Ok(cfg) = crate::runtime::http::platform_tls_config() {
            builder = builder.tls_config(cfg);
        }
        let agent = builder.build();
        let own = spec["_literal"] == true || headers.keys().any(|k| k.eq_ignore_ascii_case("authorization"));
        let account = (!own).then(|| (name.to_string(), spec.clone()));
        Ok(Self { address: address.to_owned(), label: describe(spec), headers, inbox: VecDeque::new(), agent, account })
    }

    fn take(&mut self, line: &[u8]) {
        match serde_json::from_slice(line) {
            Ok(v @ Value::Object(_)) => self.inbox.push_back(v),
            Ok(Value::Array(list)) => self.inbox.extend(list.into_iter().filter(Value::is_object)),
            _ => {}
        }
    }

    fn send(&mut self, msg: &Value, wait: Duration, cancel: &Cancel) -> Result<()> {
        const REFUSED: &str = "the server answered HTTP 401";
        let account = self.account.clone();
        let sent = account.as_ref().and_then(|(name, spec)| oauth::access_token(name, &self.address, spec));
        let challenge = match self.post(msg, sent.as_deref(), wait, cancel) {
            Ok(()) => return Ok(()),
            Err(Failed::Other(e)) => return Err(e),
            Err(Failed::Refused(challenge)) => challenge,
        };
        let Some((name, spec)) = account else { return Err(REFUSED.into()) };
        // No sign-in yet, or its token is refused: use another call's new token, renew it, or sign in (the browser
        // opens, and the link is printed for a terminal without one). Then the message goes once more.
        let ask = !challenge.is_empty() && std::env::var("FREEHAND_MCP_AUTOLOGIN").as_deref() != Ok("0");
        match oauth::renew(&name, &spec, sent.as_deref(), &challenge, ask, cancel) {
            Ok(Some(token)) => self.post(msg, Some(&token), wait, cancel).map_err(|e| match e {
                Failed::Refused(_) => REFUSED.into(),
                Failed::Other(e) => e,
            }),
            Ok(None) => Err(format!("{REFUSED}\nThe server asks for a sign-in; run `freehand mcp login {name}`.")),
            Err(e) => Err(format!("{REFUSED}\nSigning in failed: {e}")),
        }
    }

    fn post(
        &mut self,
        msg: &Value,
        token: Option<&str>,
        wait: Duration,
        cancel: &Cancel,
    ) -> std::result::Result<(), Failed> {
        let mut request = self
            .agent
            .post(&self.address)
            .timeout(wait)
            .set("Content-Type", "application/json")
            .set("Accept", "application/json, text/event-stream")
            .set("User-Agent", &format!("freehand/{}", super::VERSION));
        for (k, v) in &self.headers {
            request = request.set(k, v);
        }
        if let Some(token) = token {
            request = request.set("Authorization", &format!("Bearer {token}"));
        }
        let moved = |code: u16| {
            format!(
                "the server redirected (HTTP {code}); redirects are not followed, because the configured headers are \
                 for this address only. Check the complete endpoint with the service provider before changing the \
                 server's url"
            )
        };
        let response = match request.send_bytes(pyjson::dumps(msg).as_bytes()) {
            Ok(reply) if (200..300).contains(&reply.status()) => reply,
            Ok(reply) if (300..400).contains(&reply.status()) => return Err(moved(reply.status()).into()),
            Ok(reply) => return Err(format!("the server answered HTTP {}", reply.status()).into()),
            Err(ureq::Error::Status(401, reply)) => {
                return Err(Failed::Refused(oauth::bearer_challenge(&reply.all("WWW-Authenticate"))));
            }
            Err(ureq::Error::Status(code, _)) => return Err(format!("the server answered HTTP {code}").into()),
            Err(ureq::Error::Transport(e)) => {
                return Err(format!("could not reach {} ({})", self.label, e.kind()).into());
            }
        };
        if let Some(sid) = response.header("Mcp-Session-Id").filter(|s| !s.is_empty()) {
            if !valid_value(sid) {
                return Err("invalid MCP session id".into());
            }
            self.headers.insert("Mcp-Session-Id".into(), sid.into());
        }
        if response.status() == 202 || response.status() == 204 {
            return Ok(());
        }
        let sse = response.content_type().eq_ignore_ascii_case("text/event-stream");
        let mut reader = BufReader::new(response.into_reader().take(LIMIT as u64 + 1));
        let mut buf = vec![];
        if sse {
            let wanted = msg.get("id").filter(|_| msg.get("method").is_some());
            let mut line = vec![];
            while !cancel.load(Ordering::Relaxed) {
                line.clear();
                let n = reader.read_until(b'\n', &mut line).map_err(|e| e.to_string())?;
                if reader.get_ref().limit() == 0 {
                    return Err("the MCP response is too large".into());
                }
                while matches!(line.last(), Some(b'\r' | b'\n')) {
                    line.pop();
                }
                if let Some(data) = line.strip_prefix(b"data:") {
                    if !buf.is_empty() {
                        buf.push(b'\n');
                    }
                    buf.extend_from_slice(data.trim_ascii_start());
                } else if line.is_empty() && !buf.is_empty() {
                    let before = self.inbox.len();
                    self.take(&buf);
                    buf.clear();
                    if wanted.is_some_and(|id| {
                        self.inbox.range(before..).any(|v| {
                            v.get("id") == Some(id)
                                && v.get("method").is_none()
                                && (v.get("result").is_some() || v.get("error").is_some())
                        })
                    }) {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
        } else {
            reader.read_to_end(&mut buf).map_err(|e| e.to_string())?;
            if buf.len() > LIMIT {
                return Err("the MCP response is too large".into());
            }
            self.take(&buf);
        }
        Ok(())
    }
}
