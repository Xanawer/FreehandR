//! OAuth for MCP servers reached over HTTP. The first call that gets a 401 signs in, and the token renews itself.
//!
//! A server that wants OAuth answers 401 with `WWW-Authenticate: Bearer resource_metadata="..."`. That call opens the
//! person's browser (`freehand mcp login NAME` does it on request; FREEHAND_MCP_AUTOLOGIN=0 leaves it to that command).
//! The sign-in follows the MCP authorization spec: find the authorization server (RFC 9728, RFC 8414), register a
//! public client there (RFC 7591) unless config.json gives a client_id, then the authorization code flow with PKCE
//! and a loopback redirect. The tokens stay in ~/.freehand/mcp-oauth.json, readable by the owner only.
use super::{expand, Cancel, Result, VERSION};
use crate::runtime::{auth, http};
use crate::util::{self, s, FileLock};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const SKEW: f64 = 60.; // renew a token this long before it expires
const LIMIT: u64 = 1024 * 1024;

fn store() -> PathBuf {
    auth::home().join("mcp-oauth.json")
}

fn load() -> Map<String, Value> {
    util::read_json(&store()).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default()
}

/// One process at a time renews or signs in: a rotating refresh token works once, and two calls that both find no
/// sign-in should open the browser once. The second finds what the first saved.
fn locked() -> Result<FileLock> {
    std::fs::create_dir_all(auth::home()).map_err(|e| e.to_string())?;
    FileLock::exclusive(&auth::home().join("mcp-oauth.lock")).map_err(|e| e.to_string())
}

fn keep(name: &str, record: Option<Value>) -> Result<bool> {
    let mut data = load();
    let had = match record {
        Some(v) => data.insert(name.into(), v).is_some(),
        None => data.shift_remove(name).is_some(),
    };
    let text = crate::pyjson::to_string_with_newline(&Value::Object(data), crate::pyjson::FILE);
    auth::Store::default().write_private(&store(), &text).map_err(|e| e.to_string())?;
    Ok(had)
}

/// A missing expiry counts as valid until the server says otherwise.
fn valid_for(saved: &Value, seconds: f64) -> bool {
    saved["expires_at"].as_f64().is_none_or(|t| t > util::now() + seconds)
}

/// The saved sign-in for this server; none if it was made for another URL.
pub fn entry(name: &str, url: &str) -> Option<Value> {
    load().shift_remove(name).filter(|v| v["url"] == url && !s(v, "access_token").is_empty())
}

pub fn forget(name: &str) -> Result<bool> {
    let _lock = locked()?;
    if !load().contains_key(name) {
        return Ok(false);
    }
    keep(name, None)
}

fn check_url(raw: &str) -> Result<url::Url> {
    if raw.chars().any(|c| c <= ' ' || matches!(c, '\u{7f}' | '\\' | '#')) {
        return Err("invalid OAuth URL".into());
    }
    let url = url::Url::parse(raw).map_err(|_| "invalid OAuth URL")?;
    if url.host_str().is_none() || !url.username().is_empty() || url.password().is_some() || url.port() == Some(0) {
        return Err("OAuth URLs require a host without user information and a valid port".into());
    }
    let local = matches!(url.host_str(), Some("127.0.0.1" | "[::1]"));
    match url.scheme() {
        "https" => Ok(url),
        "http" if local => Ok(url),
        _ => Err("OAuth requires HTTPS except on 127.0.0.1 or [::1]".into()),
    }
}

enum Body<'a> {
    None,
    Form(&'a [(&'a str, &'a str)]),
    Json(Value),
}

struct Answer {
    status: u16,
    challenge: String,
    body: Value,
}

impl Answer {
    fn problem(&self, what: &str) -> String {
        let said: Vec<_> =
            ["error", "error_description"].iter().map(|k| s(&self.body, k)).filter(|t| !t.is_empty()).collect();
        let detail = if said.is_empty() { String::new() } else { format!(": {}", said.join(" - ")) };
        format!("{what} answered HTTP {}{detail}", self.status)
    }
}

/// An HTTP error status is an answer, not an error. Redirects are not followed.
fn fetch(url: &str, body: Body) -> Result<Answer> {
    check_url(url)?;
    let agent = http::agent_for(url, Duration::from_secs(30));
    let verb = if matches!(body, Body::None) { "GET" } else { "POST" };
    let mut req = agent
        .request(verb, url)
        .timeout(Duration::from_secs(30))
        .set("Accept", "application/json")
        .set("User-Agent", &format!("freehand/{VERSION}"));
    if matches!(body, Body::Json(_)) {
        req = req.set("Accept", "application/json, text/event-stream");
    }
    let sent = match body {
        Body::None => req.call(),
        Body::Form(fields) => req.send_form(fields),
        Body::Json(v) => req.set("Content-Type", "application/json").send_string(&v.to_string()),
    };
    let reply = match sent {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r,
        // Never the error's own text: it can hold the whole address.
        Err(ureq::Error::Transport(e)) => return Err(format!("could not reach the sign-in service ({})", e.kind())),
    };
    let (status, challenge) = (reply.status(), bearer_challenge(&reply.all("WWW-Authenticate")));
    let mut raw = vec![];
    let _ = reply.into_reader().take(LIMIT).read_to_end(&mut raw);
    Ok(Answer { status, challenge, body: serde_json::from_slice(&raw).unwrap_or_default() })
}

/// Split a header at its commas, outside quotes.
fn parts(header: &str) -> Vec<&str> {
    let (mut out, mut start, mut quoted, mut escaped) = (vec![], 0, false, false);
    for (i, c) in header.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ',' if !quoted => {
                out.push(header[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(header[start..].trim());
    out
}

/// The Bearer challenge among a reply's `WWW-Authenticate` headers, without other schemes in the same header.
pub(super) fn bearer_challenge(headers: &[&str]) -> String {
    let parameter = |item: &str| {
        item.split_once('=').is_some_and(|(k, _)| {
            let k = k.trim_end();
            !k.is_empty() && k.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '-'))
        })
    };
    let bearer = |item: &str| {
        let word = item.split_whitespace().next().unwrap_or("");
        word.eq_ignore_ascii_case("bearer")
    };
    for header in headers {
        let mut found: Vec<&str> = vec![];
        for item in parts(header) {
            if !found.is_empty() && !parameter(item) {
                break;
            }
            if !found.is_empty() || bearer(item) {
                found.push(item);
            }
        }
        if !found.is_empty() {
            return found.join(", ");
        }
    }
    String::new()
}

fn param(challenge: &str, key: &str) -> Option<String> {
    let rest = challenge.get("Bearer".len()..)?.trim_start();
    parts(rest).into_iter().find_map(|item| {
        let (k, v) = item.split_once('=')?;
        k.trim().eq_ignore_ascii_case(key).then(|| v.trim().trim_matches('"').to_string())
    })
}

/// The challenge of a request that carries no credentials.
fn ask(url: &str) -> Result<String> {
    let ping = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":super::PROTOCOL,
        "capabilities":{},"clientInfo":{"name":"freehand","version":VERSION}}});
    let reply = fetch(url, Body::Json(ping))?;
    if reply.status != 401 {
        return Err(format!(
            "the server answered HTTP {} without credentials, so it does not ask for a sign-in",
            reply.status
        ));
    }
    Ok(reply.challenge)
}

struct Found {
    authorize: String,
    token: String,
    register: String,
    scope: String,
}

/// Where to sign in.
fn discover(raw: &str, challenge: &str) -> Result<Found> {
    let url = check_url(raw)?;
    let origin = |u: &url::Url| u.origin().ascii_serialization();
    let (root, path) = (origin(&url), url.path().trim_end_matches('/').to_string());
    let mut places: Vec<String> = param(challenge, "resource_metadata").into_iter().collect();
    if !path.is_empty() {
        places.push(format!("{root}/.well-known/oauth-protected-resource{path}"));
    }
    places.push(format!("{root}/.well-known/oauth-protected-resource"));
    // A server without resource metadata is its own issuer.
    let (mut issuer, mut scopes) = (root, String::new());
    for place in places {
        let meta = fetch(&place, Body::None)?;
        let servers = &meta.body["authorization_servers"];
        if meta.status == 200 && util::truthy(Some(servers)) {
            issuer = servers[0].as_str().ok_or("expected a list of OAuth authorization servers")?.to_string();
            if check_url(&issuer)?.query().is_some() {
                return Err("the OAuth issuer cannot contain a query".into());
            }
            let list = meta.body["scopes_supported"].as_array().into_iter().flatten().filter_map(Value::as_str);
            scopes = list.collect::<Vec<_>>().join(" ");
            break;
        }
    }
    let at = check_url(&issuer)?;
    let (root, path) = (origin(&at), at.path().trim_end_matches('/'));
    let mut places = vec![
        format!("{root}/.well-known/oauth-authorization-server{path}"),
        format!("{root}/.well-known/openid-configuration{path}"),
        format!("{root}/.well-known/oauth-authorization-server"),
        format!("{root}{path}/.well-known/openid-configuration"),
    ];
    let mut seen = std::collections::HashSet::new();
    places.retain(|p| seen.insert(p.clone()));
    for place in places {
        let Answer { status, body: meta, .. } = fetch(&place, Body::None)?;
        let field = |k: &str| s(&meta, k).to_string();
        if status != 200 || field("authorization_endpoint").is_empty() || field("token_endpoint").is_empty() {
            continue;
        }
        if meta["issuer"] != issuer.as_str() {
            return Err("the authorization server metadata does not match the discovered issuer".into());
        }
        for key in ["authorization_endpoint", "token_endpoint", "registration_endpoint"] {
            if meta.get(key).is_some() {
                check_url(&field(key))?;
            }
        }
        if meta["code_challenge_methods_supported"].as_array().is_some_and(|m| !m.iter().any(|v| v == "S256")) {
            return Err(format!("{issuer} does not support PKCE with S256, which the sign-in needs"));
        }
        return Ok(Found {
            authorize: field("authorization_endpoint"),
            token: field("token_endpoint"),
            register: field("registration_endpoint"),
            scope: param(challenge, "scope").unwrap_or(scopes),
        });
    }
    Err(format!("found no OAuth server for {raw}; looked at {issuer}"))
}

fn random() -> String {
    (0..2).map(|_| uuid::Uuid::new_v4().simple().to_string()).collect()
}

/// Wait for the browser to come back to the loopback address with the code.
fn callback(listener: &TcpListener, timeout: Duration, cancel: &Cancel) -> Result<url::Url> {
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let Ok((stream, _)) = listener.accept() else {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut line = String::new();
        let _ = BufReader::new((&stream).take(16 * 1024)).read_line(&mut line);
        let text = "Freehand: sign-in finished. You can close this tab.";
        let _ = write!(
            &stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{text}",
            text.len()
        );
        let path = line.split(' ').nth(1).unwrap_or("");
        let Ok(url) = url::Url::parse(&format!("http://127.0.0.1{path}")) else { continue };
        if url.path() == "/callback" && url.query_pairs().any(|(k, _)| k == "code" || k == "error") {
            return Ok(url);
        }
    }
    Err(format!("no sign-in came back within {} seconds", timeout.as_secs()))
}

pub struct Options<'a> {
    pub browser: bool,
    pub port: u16,
    pub timeout: Duration,
    pub say: &'a dyn Fn(&str),
}

/// The token fields to keep. A refresh that returns no new refresh token keeps the old one.
fn tokens(record: &mut Value, reply: &Value) {
    record["access_token"] = reply["access_token"].clone();
    if util::truthy(reply.get("refresh_token")) {
        record["refresh_token"] = reply["refresh_token"].clone();
    }
    record["expires_at"] = reply["expires_in"].as_f64().map_or(Value::Null, |n| util::float(util::now() + n));
}

fn sign_in(name: &str, spec: &Value, challenge: Option<String>, opts: &Options, cancel: &Cancel) -> Result<Value> {
    let url = s(spec, "url");
    let conf = &spec["oauth"];
    let challenge = match challenge {
        Some(c) => c,
        None => ask(url)?,
    };
    let found = discover(url, &challenge)?;
    let scope = Some(s(conf, "scope")).filter(|t| !t.is_empty()).unwrap_or(&found.scope).to_string();
    let listener = TcpListener::bind(("127.0.0.1", opts.port))
        .map_err(|e| format!("could not listen on 127.0.0.1:{} for the sign-in ({e})", opts.port))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let redirect = format!("http://127.0.0.1:{port}/callback");
    let (mut client, mut secret) = (s(conf, "client_id").to_string(), expand(s(conf, "client_secret")));
    let own_secret = !secret.is_empty();
    if client.is_empty() {
        if found.register.is_empty() {
            return Err(format!(
                "the server does not allow registering a client; put a client_id under \"oauth\" for {name} in \
                 config.json"
            ));
        }
        let mut wanted = json!({"client_name":"freehand","redirect_uris":[redirect],
            "grant_types":["authorization_code","refresh_token"],"response_types":["code"],
            "token_endpoint_auth_method":"none"});
        if !scope.is_empty() {
            wanted["scope"] = json!(scope);
        }
        let reply = fetch(&found.register, Body::Json(wanted))?;
        client = s(&reply.body, "client_id").to_string();
        if reply.status >= 300 || client.is_empty() {
            return Err(reply.problem("the client registration"));
        }
        secret = s(&reply.body, "client_secret").to_string();
    }
    let (verifier, state) = (random(), random());
    let mut link = check_url(&found.authorize)?;
    {
        let mut q = link.query_pairs_mut();
        q.extend_pairs([
            ("response_type", "code"),
            ("client_id", &client),
            ("redirect_uri", &redirect),
            ("state", &state),
            ("code_challenge", &URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier))),
            ("code_challenge_method", "S256"),
            ("resource", url),
        ]);
        if !scope.is_empty() {
            q.append_pair("scope", &scope);
        }
    }
    (opts.say)(&format!("Sign in to {name} in your browser. If it does not open, visit:\n{link}"));
    if opts.browser {
        auth::open_browser(link.as_str());
    }
    let back = callback(&listener, opts.timeout, cancel)?;
    let got = |key: &str| back.query_pairs().find(|(k, _)| k == key).map(|(_, v)| v.into_owned()).unwrap_or_default();
    if got("state") != state {
        return Err("the sign-in came back with the wrong state; try again".into());
    }
    if !got("error").is_empty() {
        let why = format!("{} {}", got("error"), got("error_description"));
        return Err(format!("the server refused the sign-in: {}", why.trim()));
    }
    let code = got("code");
    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("code", &code),
        ("redirect_uri", &redirect),
        ("client_id", &client),
        ("code_verifier", &verifier),
        ("resource", url),
    ];
    if !secret.is_empty() {
        form.push(("client_secret", &secret));
    }
    let reply = fetch(&found.token, Body::Form(&form))?;
    if reply.status >= 300 || s(&reply.body, "access_token").is_empty() {
        return Err(reply.problem("the token endpoint"));
    }
    let mut record = json!({"url":url,"client_id":client,"token_endpoint":found.token,"scope":scope});
    if !secret.is_empty() && !own_secret {
        record["client_secret"] = json!(secret);
    }
    tokens(&mut record, &reply.body);
    Ok(record)
}

/// Sign in and save the tokens. Returns whether they renew themselves.
pub fn login(name: &str, spec: &Value, opts: &Options) -> Result<bool> {
    let record = sign_in(name, spec, None, opts, &Cancel::default())?;
    let refreshable = util::truthy(record.get("refresh_token"));
    let _lock = locked()?;
    keep(name, Some(record))?;
    Ok(refreshable)
}

/// Trade the refresh token for a new access token, under the lock. None if there is none, or the server refuses it.
fn refresh(name: &str, url: &str, spec: &Value) -> Option<String> {
    let mut saved = load().shift_remove(name).filter(|v| v["url"] == url)?;
    let token = s(&saved, "refresh_token").to_string();
    let mut secret = expand(s(&spec["oauth"], "client_secret"));
    if secret.is_empty() {
        secret = s(&saved, "client_secret").to_string();
    }
    if token.is_empty() {
        return None;
    }
    let mut form = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", token.as_str()),
        ("client_id", s(&saved, "client_id")),
        ("resource", url),
    ];
    if !secret.is_empty() {
        form.push(("client_secret", &secret));
    }
    let reply = fetch(s(&saved, "token_endpoint"), Body::Form(&form)).ok()?;
    if reply.status >= 300 || s(&reply.body, "access_token").is_empty() {
        return None;
    }
    tokens(&mut saved, &reply.body);
    let fresh = s(&saved, "access_token").to_string();
    keep(name, Some(saved)).ok()?;
    Some(fresh)
}

/// A bearer token that should still work, renewed first when it is about to expire.
pub(super) fn access_token(name: &str, url: &str, spec: &Value) -> Option<String> {
    let token = |v: &Value| s(v, "access_token").to_string();
    let saved = entry(name, url)?;
    if valid_for(&saved, SKEW) {
        return Some(token(&saved));
    }
    let _lock = locked().ok()?;
    let saved = entry(name, url)?; // another call may have renewed it meanwhile
    if valid_for(&saved, SKEW) {
        return Some(token(&saved));
    }
    // A failed refresh may have taken the rest of the token's lifetime.
    refresh(name, url, spec).or_else(|| valid_for(&saved, 0.).then(|| token(&saved)))
}

/// A token to try again with after a 401 to `stale`: another call's new one, a renewed one, or, when allowed, one from
/// a new sign-in. None if nothing works.
pub(super) fn renew(
    name: &str,
    spec: &Value,
    stale: Option<&str>,
    challenge: &str,
    signin: bool,
    cancel: &Cancel,
) -> Result<Option<String>> {
    let url = s(spec, "url");
    let _lock = locked()?;
    if let Some(saved) = entry(name, url).filter(|v| valid_for(v, 0.) && Some(s(v, "access_token")) != stale) {
        return Ok(Some(s(&saved, "access_token").into()));
    }
    if let Some(token) = refresh(name, url, spec) {
        return Ok(Some(token));
    }
    if !signin {
        return Ok(None);
    }
    let say = |text: &str| eprintln!("{}", crate::render::clean(text));
    let opts = Options { browser: true, port: 0, timeout: Duration::from_secs(300), say: &say };
    let record = sign_in(name, spec, Some(challenge.into()), &opts, cancel)?;
    let token = s(&record, "access_token").to_string();
    keep(name, Some(record))?;
    Ok(Some(token))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_bearer_challenge_is_read() {
        let header =
            r#"Basic realm="a, b", Bearer realm="x", resource_metadata="https://h/m?a=1,2", Digest qop="auth""#;
        let found = bearer_challenge(&[header]);
        assert_eq!(found, r#"Bearer realm="x", resource_metadata="https://h/m?a=1,2""#);
        assert_eq!(param(&found, "resource_metadata").as_deref(), Some("https://h/m?a=1,2"));
        assert_eq!(bearer_challenge(&["Negotiate"]), "");
    }

    #[test]
    fn sign_in_addresses_are_https_or_loopback() {
        for ok in ["https://a.example/x", "http://127.0.0.1:9/x", "http://[::1]/x"] {
            assert!(check_url(ok).is_ok(), "{ok}");
        }
        for bad in
            ["http://a.example/", "https://u@a.example/", "file:///x", "https://a.example/#f", "http://localhost/"]
        {
            assert!(check_url(bad).is_err(), "{bad}");
        }
    }
}
