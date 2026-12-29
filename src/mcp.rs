//! MCP servers remain ordinary shell commands from the model's point of view. Only their names and how to
//! reach the CLI are part of the initial context. A client owns its transport for the whole exchange.
mod command;
pub mod oauth;
pub mod proxy;
mod transport;

use crate::pyjson;
use crate::runtime::agent::VERSION;
use crate::util::{self, s, truthy};
use base64::{engine::general_purpose::STANDARD, Engine};
pub use command::{run, Action};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, LazyLock,
};
use std::time::{Duration, Instant};

pub const PROTOCOL: &str = "2025-06-18";
pub const TIMEOUT: f64 = 120.;
const LIMIT: usize = 64 * 1024 * 1024;
pub type Object = Map<String, Value>;
type Result<T> = std::result::Result<T, String>;
type Cancel = Arc<AtomicBool>;

pub fn servers(settings: &Object) -> Object {
    settings
        .get("mcp_servers")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(_, v)| truthy(v.get("command")) || truthy(v.get("url")))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

pub fn valid_name(name: &str) -> bool {
    name.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
}

pub fn note(names: &[String], command: &str) -> String {
    let rows = names.iter().map(|n| format!("- {n}")).collect::<Vec<_>>().join("\n");
    format!(
        "<mcp_servers>\nMCP servers the person has set up, reached from bash: \
        `{command} tools <server>` lists a server's tools, `{command} tools <server> <tool>` shows one with its \
        input schema, and `{command} call <server> <tool> '<JSON arguments>'` calls it.\n{rows}\n</mcp_servers>"
    )
}

fn expand(text: &str) -> String {
    static VAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").unwrap());
    VAR.replace_all(text, |m: &regex::Captures<'_>| std::env::var(&m[1]).unwrap_or_default()).into_owned()
}

fn fields(spec: &Value, key: &str) -> BTreeMap<String, String> {
    spec[key]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| {
            let raw = v.as_str().map(str::to_string).unwrap_or_else(|| pyjson::dumps(v));
            (k.clone(), if spec["_literal"] == true { raw } else { expand(&raw) })
        })
        .collect()
}

fn arguments(spec: &Value) -> Vec<&str> {
    spec["args"].as_array().into_iter().flatten().filter_map(Value::as_str).collect()
}

pub fn describe(spec: &Value) -> String {
    if spec.get("_acp_socket").is_some() {
        return "ACP session server".into();
    }
    if let Some(url) = spec["url"].as_str() {
        if let Ok(mut parsed) = url::Url::parse(url) {
            if !parsed.username().is_empty() || parsed.password().is_some() || parsed.query().is_some() {
                let _ = parsed.set_username("");
                let _ = parsed.set_password(None);
                parsed.set_query(None);
                parsed.set_fragment(None);
                return parsed.to_string();
            }
        }
        return url.to_owned();
    }
    let mut parts = vec![s(spec, "command")];
    parts.extend(arguments(spec));
    parts.join(" ")
}

fn timeout(secs: f64) -> Result<Duration> {
    Duration::try_from_secs_f64(secs)
        .ok()
        .filter(|v| !v.is_zero() && Instant::now().checked_add(*v).is_some())
        .ok_or_else(|| "timeout must be a positive finite number".into())
}

fn expired(t: Duration) -> String {
    format!("no answer from the server in {} seconds", t.as_secs_f64())
}

pub struct Client {
    transport: transport::Transport,
    n: u64,
    timeout: Duration,
    cancel: Cancel,
}

impl Client {
    pub fn open(name: &str, spec: &Value, seconds: f64, cancel: Cancel) -> Result<Self> {
        let t = timeout(seconds)?;
        if spec.get("_acp_socket").is_some() || (spec["persistent"] == true && !truthy(spec.get("url"))) {
            let proxy = proxy::Proxy::new(name, spec, t, &cancel)?;
            return Ok(Self { transport: transport::Transport::Proxy(proxy), n: 0, timeout: t, cancel });
        }
        Self::direct(name, spec, t, cancel, true)
    }

    pub(crate) fn direct(name: &str, spec: &Value, t: Duration, cancel: Cancel, own_group: bool) -> Result<Self> {
        let mut client =
            Self { transport: transport::Transport::open(name, spec, own_group)?, n: 0, timeout: t, cancel };
        let hello = client.request(
            "initialize",
            json!({"protocolVersion":PROTOCOL,"capabilities":{},
            "clientInfo":{"name":"freehand","version":VERSION}}),
        )?;
        client
            .transport
            .set_version(hello["protocolVersion"].as_str().filter(|v| !v.is_empty()).unwrap_or(PROTOCOL))?;
        client.transport.send(
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            Instant::now() + t,
            t,
            &client.cancel,
        )?;
        Ok(client)
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.n += 1;
        let id = self.n;
        let mut request = json!({"jsonrpc":"2.0","id":id,"method":method});
        if truthy(Some(&params)) {
            request["params"] = params;
        }
        let end = Instant::now() + self.timeout;
        self.transport.send(&request, end, self.timeout, &self.cancel)?;
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                return Err("cancelled".into());
            }
            let message = self.transport.receive(end, self.timeout, &self.cancel)?;
            if let Some(asked) = message.get("method") {
                if let Some(id) = message.get("id") {
                    let mut reply = json!({"jsonrpc":"2.0","id":id});
                    if asked == "ping" {
                        reply["result"] = json!({});
                    } else {
                        reply["error"] = json!({"code":-32601,"message":"not supported by this client"});
                    }
                    self.transport.send(&reply, end, self.timeout, &self.cancel)?;
                }
                continue;
            }
            if message["id"] != id {
                continue;
            }
            if let Some(error) = message.get("error").filter(|e| truthy(Some(e))) {
                let msg = error.get("message").unwrap_or(error);
                return Err(msg.as_str().map(str::to_string).unwrap_or_else(|| pyjson::dumps(msg)));
            }
            return Ok(message["result"].as_object().cloned().map(Value::Object).unwrap_or(json!({})));
        }
    }

    pub fn tools(&mut self) -> Result<Vec<Value>> {
        if let transport::Transport::Proxy(p) = &mut self.transport {
            let v = p.request("tools", Value::Null, self.timeout)?;
            return v.as_array().cloned().ok_or_else(|| "invalid tool list".into());
        }
        let mut cursors = HashSet::new();
        let mut params = Value::Null;
        let mut found = vec![];
        for _ in 0..50 {
            let page = self.request("tools/list", params)?;
            found.extend(page["tools"].as_array().into_iter().flatten().filter(|t| !s(t, "name").is_empty()).cloned());
            let cursor = &page["nextCursor"];
            if !truthy(Some(cursor)) {
                return Ok(found);
            }
            if !cursor.is_string() || !cursors.insert(cursor.clone()) {
                return Err("the server returned an invalid or repeated tools/list cursor".into());
            }
            params = json!({"cursor":cursor});
        }
        Err("the server's tool list exceeded 50 pages; the list is incomplete".into())
    }

    pub fn call(&mut self, tool: &str, arguments: Value) -> Result<Value> {
        let params = json!({"name":tool,"arguments":arguments});
        if let transport::Transport::Proxy(p) = &mut self.transport {
            return p.request("call", params, self.timeout);
        }
        self.request("tools/call", params)
    }
}

fn media(part: &Value, index: usize, dir: Option<&Path>) -> String {
    let mime = part["mimeType"].as_str().filter(|v| !v.is_empty()).unwrap_or("application/octet-stream");
    let raw = mime.split_once('/').map_or(mime, |(_, sub)| sub).split(['+', ';']).next().unwrap_or("").trim();
    let ext = if (1..=10).contains(&raw.len()) && raw.bytes().all(|c| c.is_ascii_alphanumeric()) {
        raw.to_ascii_lowercase()
    } else {
        "bin".into()
    };
    let kind = s(part, "type");
    let save = || -> Result<PathBuf> {
        let data = STANDARD.decode(s(part, "data")).map_err(|e| e.to_string())?;
        let folder = match dir {
            Some(dir) => dir.to_owned(),
            None => tempfile::Builder::new().prefix("freehand-mcp-").tempdir().map_err(|e| e.to_string())?.keep(),
        };
        let path = folder.join(format!("{kind}-{index}.{ext}"));
        let mut file = std::fs::File::create_new(&path).map_err(|e| e.to_string())?;
        file.write_all(&data).map_err(|e| e.to_string())?;
        Ok(path)
    };
    match save() {
        Ok(path) => format!("[{kind} ({mime}) saved to {}]", path.display()),
        Err(e) => format!("[{kind} ({mime}) could not be saved: {e}]"),
    }
}

pub fn result_text(result: &Value, dir: Option<&Path>) -> String {
    let mut out = vec![];
    for part in result["content"].as_array().into_iter().flatten().filter(|p| p.is_object()) {
        let text = match s(part, "type") {
            "text" => s(part, "text").to_string(),
            "image" | "audio" if truthy(part.get("data")) => media(part, out.len() + 1, dir),
            "resource" if part["resource"].is_object() => part["resource"]["text"]
                .as_str()
                .map(String::from)
                .unwrap_or_else(|| format!("[resource {}]", s(&part["resource"], "uri"))),
            "resource_link" => format!("[resource {}]", s(part, "uri")),
            _ => pyjson::to_string(part, pyjson::UNICODE),
        };
        out.push(text);
    }
    if out.is_empty() && !result["structuredContent"].is_null() {
        return pyjson::to_string(&result["structuredContent"], pyjson::FILE);
    }
    out.join("\n")
}

pub const MARKER: &str = ".state/acp-mcp.json";
pub fn binding(dir: &Path, reconnect: bool) -> Result<Option<Value>> {
    let err = "The session MCP binding is unreadable; reconnect the ACP client.";
    let meta = util::read_json_or(&dir.join("session.json"), json!({})).map_err(|_| err)?;
    if !meta.is_object() {
        return Err(err.into());
    }
    let mut data = match util::read_json(&dir.join(MARKER)) {
        Ok(v) => v,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if meta.get("acp_mcp_names").is_none() {
                return Ok(None);
            }
            if !reconnect {
                return Err(err.into());
            }
            json!({"names":[],"socket":""})
        }
        _ => return Err(err.into()),
    };
    if !data["names"].is_array() || !data["socket"].is_string() {
        return Err(err.into());
    }
    let mut historic = std::collections::BTreeSet::new();
    for (i, values) in [data.get("names"), data.get("removed"), meta.get("acp_mcp_names")].iter().enumerate() {
        if let Some(v) = values {
            for value in v.as_array().ok_or(err)? {
                let name = value.as_str().filter(|n| valid_name(n) && n.len() <= 128).ok_or(err)?;
                if i > 0 && !data["names"].as_array().unwrap().contains(value) {
                    historic.insert(name.to_string());
                }
            }
        }
    }
    data["removed"] = json!(historic);
    Ok(Some(data))
}

pub fn bound_servers(known: &mut Object, dir: &Path) -> Result<()> {
    if let Some(info) = binding(dir, false)? {
        for field in ["names", "removed"] {
            for name in info[field].as_array().into_iter().flatten().filter_map(Value::as_str) {
                known.insert(name.into(), json!({"_acp_socket":info["socket"],"_acp_removed":field=="removed"}));
            }
        }
    }
    Ok(())
}
