//! CLIProxyAPI's client key is not a provider key. Only the explicit local gateway may use the file;
//! neither a session nor a web request can choose its path or the listener that receives it.
use crate::util::{self, Obj};
use serde_json::{json, Value};

pub const ENV: &str = "CLIPROXY_API_KEY";

fn port() -> u16 {
    std::env::var("FREEHAND_CLIPROXY_PORT").map_or(8317, |s| s.parse().unwrap_or(0))
}

pub fn base() -> String {
    let port = port();
    format!("http://127.0.0.1:{port}/v1")
}

pub fn gateway() -> Value {
    json!({"api_base":base(),"api_key_env":ENV})
}

pub fn active(cfg: &Obj) -> bool {
    let Some(Value::Object(g)) = cfg.get("gateway") else { return false };
    g.len() == 2
        && g.get("api_key_env").and_then(Value::as_str) == Some(ENV)
        && g.get("api_base").and_then(Value::as_str) == Some(base().as_str())
}

/// Never export the file's contents to the shell or cache them across key rotation.
pub fn credential() -> Result<(String, &'static str), String> {
    if port() == 0 {
        return Err("Set FREEHAND_CLIPROXY_PORT to a port between 1 and 65535.".into());
    }
    let (key, source) = if let Some(key) = std::env::var(ENV).ok().filter(|s| !s.is_empty()) {
        (key, "environment")
    } else if let Some(key) = super::auth::Store::default().api_keys().get(ENV).and_then(Value::as_str) {
        (key.to_owned(), "saved")
    } else {
        let path = util::home_dir().join(".config/cliproxyapi/client-key");
        (std::fs::read_to_string(path).unwrap_or_default(), "client-key")
    };
    let key = key.trim();
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(format!("CLIProxy needs a valid ~/.config/cliproxyapi/client-key or {ENV}."));
    }
    Ok((key.to_owned(), source))
}

/// A session's effective API address can differ from the gateway's model-list endpoint.
pub fn request_key(cfg: &Obj) -> Result<String, String> {
    let base = base();
    let address = cfg.get("api_base").and_then(Value::as_str).unwrap_or_default();
    if !active(cfg) || (address != base && address != base.trim_end_matches("/v1")) {
        return Err("CLIProxy client keys can only be used with the configured local listener.".into());
    }
    credential().map(|(key, _)| key)
}
