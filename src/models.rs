//! Model lists follow the session's connection even if another one is now active.
use crate::runtime::auth::{
    method::{renews, Method},
    oauth::{OAuth, CODEX_BASE, OPENCODE_BASE},
};
use crate::runtime::{agent, auth, cliproxy, http, providers};
use crate::{pyjson, session, util};
use serde_json::{json, Map, Value};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, OnceLock},
    time::{Duration, Instant},
};

pub type Config = Map<String, Value>;

fn setting<'a>(cfg: &'a Config, k: &str, default: &'a str) -> &'a str {
    cfg.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(default)
}

fn models_key(cfg: &Config) -> Value {
    if let Some(gw) = cfg.get("gateway").and_then(Value::as_object) {
        let mut value = Value::Object(gw.clone());
        value.sort_all_objects();
        json!(["gateway", setting(gw, "api_base", ""), setting(gw, "api_key_env", ""), pyjson::dumps(&value)])
    } else {
        json!([
            setting(cfg, "provider", providers::RESPONSES),
            setting(cfg, "api_base", ""),
            setting(cfg, "api_key_env", ""),
            signature(cfg)
        ])
    }
}

/// The "auth" setting, with the account it names where it names one. Without one it is the setting alone, so a scope
/// an open page holds stays valid.
fn signature(cfg: &Config) -> std::borrow::Cow<'_, str> {
    let mode = setting(cfg, "auth", "auto");
    match setting(cfg, "auth_source", "") {
        "" => mode.into(),
        source => format!("{mode}:{source}").into(),
    }
}

pub fn scope(cfg: &Config) -> String {
    use std::cell::RefCell;
    type FastKey = (String, String, String, String, String);
    type FastGwKey = (String, Map<String, Value>);
    thread_local! {
        static FAST: RefCell<Option<(FastKey, String)>> = const { RefCell::new(None) };
        static FAST_GW: RefCell<Option<(FastGwKey, String)>> = const { RefCell::new(None) };
    }
    if let Some(gw) = cfg.get("gateway").and_then(Value::as_object) {
        let cid = setting(cfg, "connection_id", "current");
        let hit = FAST_GW.with(|cell| {
            let guard = cell.borrow();
            guard.as_ref().and_then(|((k_cid, k_gw), v)| (k_cid == cid && k_gw == gw).then(|| v.clone()))
        });
        if let Some(v) = hit {
            return v;
        }
        let identity = json!([cid, models_key(cfg)]);
        let digest = util::sha_hex(pyjson::dumps(&identity).as_bytes());
        FAST_GW.with(|cell| {
            *cell.borrow_mut() = Some(((cid.into(), gw.clone()), digest.clone()));
        });
        return digest;
    }
    let cid = setting(cfg, "connection_id", "current");
    let prov = setting(cfg, "provider", providers::RESPONSES);
    let base = setting(cfg, "api_base", "");
    let env = setting(cfg, "api_key_env", "");
    let auth = &*signature(cfg);
    let hit = FAST.with(|cell| {
        let guard = cell.borrow();
        guard.as_ref().and_then(|(k, v)| {
            (k.0 == cid && k.1 == prov && k.2 == base && k.3 == env && k.4 == auth).then(|| v.clone())
        })
    });
    if let Some(v) = hit {
        return v;
    }
    let identity = json!([cid, [prov, base, env, auth]]);
    let digest = util::sha_hex(pyjson::dumps(&identity).as_bytes());
    FAST.with(|cell| {
        *cell.borrow_mut() = Some(((cid.into(), prov.into(), base.into(), env.into(), auth.into()), digest.clone()));
    });
    digest
}

/// Do not pass third-party response bodies through to a picker or the browser.
pub fn discovery_error(error: &str) -> String {
    let status = error
        .strip_prefix("HTTP ")
        .or_else(|| error.strip_prefix("Status { status: "))
        .and_then(|n| n.get(..3))
        .and_then(|n| n.parse::<u16>().ok());
    service_failure(status, error.contains("Timeout")).message
}

#[derive(Clone, Debug)]
pub struct DiscoveryError {
    pub code: &'static str,
    pub message: String,
    pub status: Option<u16>,
}

impl DiscoveryError {
    fn credentials(message: impl Into<String>) -> Self {
        Self { code: "credentials", message: message.into(), status: None }
    }
}

fn service_failure(status: Option<u16>, timeout: bool) -> DiscoveryError {
    let (code, message) = match status {
        Some(401) => ("unauthorized", "Authentication failed (HTTP 401). Check the API key or sign in again.".into()),
        Some(403) => ("forbidden", "Access denied (HTTP 403). Check this credential's permissions.".into()),
        Some(n @ (404 | 405)) => (
            "unsupported",
            format!(
                "Model list endpoint not found or unsupported (HTTP {n}). \
            Check the address; a model ID can still be entered manually."
            ),
        ),
        Some(408 | 504) => ("timeout", "Connection check timed out. Try again later.".into()),
        Some(n) => ("http", format!("The service could not list models (HTTP {n}). Try again later.")),
        None if timeout => ("timeout", "Connection check timed out. Try again later.".into()),
        None => ("network", "Could not reach the service. Check the address, network and TLS certificates.".into()),
    };
    DiscoveryError { code, message, status }
}

pub fn list(cfg: &Config) -> Result<Vec<String>, String> {
    models_now(cfg).map_err(|e| e.message)
}

const FRESH: Duration = Duration::from_secs(600);
pub(crate) type Pending = Arc<OnceLock<Result<Vec<String>, DiscoveryError>>>;

#[derive(Default)]
struct Cache {
    seen: HashMap<String, (Instant, Vec<String>)>,
    warming: HashMap<String, Pending>,
}
static LISTS: LazyLock<Mutex<Cache>> = LazyLock::new(Mutex::default);

fn identity(cfg: &Config) -> String {
    util::sha_hex(pyjson::dumps(&models_key(cfg)).as_bytes())
}

/// Explicit checks are always live. A failed check leaves the previous list available to the picker.
pub(crate) fn discover(cfg: &Config) -> Result<Vec<String>, DiscoveryError> {
    let names = fetch(cfg)?;
    let mut cache = LISTS.lock().unwrap();
    if cache.seen.len() >= 128 {
        if let Some(oldest) = cache.seen.iter().min_by_key(|(_, (t, _))| t).map(|(k, _)| k.clone()) {
            cache.seen.remove(&oldest);
        }
    }
    cache.seen.insert(identity(cfg), (Instant::now(), names.clone()));
    Ok(names)
}

pub(crate) fn ready(cfg: &Config) -> bool {
    LISTS.lock().unwrap().seen.contains_key(&identity(cfg))
}

/// Start discovery without holding up the first prompt. An early picker joins the same request.
pub(crate) fn warm(cfg: &Config) -> Option<Pending> {
    let key = identity(cfg);
    let mut cache = LISTS.lock().unwrap();
    if let Some(request) = cache.warming.get(&key) {
        return Some(request.clone());
    }
    if cache.seen.get(&key).is_some_and(|(when, _)| when.elapsed() < FRESH) {
        return None;
    }
    let pending = Pending::default();
    cache.warming.insert(key.clone(), pending.clone());
    drop(cache);
    let cfg = cfg.clone();
    let request = pending.clone();
    std::thread::spawn(move || {
        request.get_or_init(|| discover(&cfg));
        LISTS.lock().unwrap().warming.remove(&key);
    });
    Some(pending)
}

fn models_now(cfg: &Config) -> Result<Vec<String>, DiscoveryError> {
    let key = identity(cfg);
    let cache = LISTS.lock().unwrap();
    if let Some((when, names)) = cache.seen.get(&key).cloned() {
        drop(cache);
        if when.elapsed() >= FRESH {
            warm(cfg);
        }
        return Ok(names);
    }
    let pending = cache.warming.get(&key).cloned();
    drop(cache);
    match pending {
        Some(request) => request.get_or_init(|| discover(cfg)).clone(),
        None => discover(cfg),
    }
}

pub(crate) fn vertex_guidance() -> String {
    auth::google_problem().unwrap_or_else(|| {
        "Vertex AI does not list its models here; enter a model ID, like \
        google/gemini-4-neon or claude-opus-5-5."
            .into()
    })
}

pub(crate) fn plan_catalog(cfg: &Config) -> bool {
    let official = providers::defaults(providers::RESPONSES).0;
    setting(cfg, "provider", providers::RESPONSES) == providers::RESPONSES
        && !cfg.get("gateway").is_some_and(Value::is_object)
        && setting(cfg, "api_base", official).trim_end_matches('/') == official.trim_end_matches('/')
        && agent::plan_signs(cfg)
}

pub(crate) fn proxy_preset() -> Config {
    let mut preset = Config::new();
    preset.insert("gateway".into(), cliproxy::gateway());
    preset.insert("auth".into(), json!("api_key"));
    preset
}

/// The proxy may return models in a different order on every request. Prefer a known, pooled model
/// over an account-specific alias. Discovery never sends a completion or populates global metadata.
fn proxy_models() -> Result<Vec<String>, DiscoveryError> {
    let base = cliproxy::base();
    let (token, _) = cliproxy::credential().map_err(DiscoveryError::credentials)?;
    let rows = query(providers::RESPONSES, &token, &base, false).map_err(|mut e| {
        e.message = format!("CLIProxy at {base}: {}", e.message);
        e
    })?;
    let mut names: Vec<_> = rows
        .into_iter()
        .map(|(id, _, _)| id)
        .filter(|id| {
            let bare = id.rsplit('/').next().unwrap_or("");
            id.len() <= 200
                && !id.chars().any(|c| c.is_control() || c.is_whitespace())
                && !bare.is_empty()
                && !["gpt-image-", "dall-e-", "text-embedding-", "whisper-", "tts-"].iter().any(|p| bare.starts_with(p))
        })
        .collect();
    let rank = |id: &str| match id {
        "gpt-6.2-sol" => 0,
        session::DEFAULT_MODEL => 1,
        _ if id.contains('/') => 3,
        _ => 2,
    };
    names.sort_unstable_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.cmp(b)));
    names.dedup();
    if names.is_empty() {
        return Err(DiscoveryError {
            code: "empty",
            message: "CLIProxy returned no chat models. Check the pool.".into(),
            status: None,
        });
    }
    Ok(names)
}

fn bedrock_guidance(cfg: &Config) -> String {
    Method::Aws.external_problem(cfg).unwrap_or_else(|| {
        "Amazon Bedrock does not list its models here; enter a model or inference profile ID, like \
        global.anthropic.claude-opus-5-5."
            .into()
    })
}

fn fetch(cfg: &Config) -> Result<Vec<String>, DiscoveryError> {
    // An OpenAI connection without a key has nothing to list, which is no failure of the picker.
    let keyless = setting(cfg, "provider", providers::RESPONSES) == providers::RESPONSES
        && !cfg.get("gateway").is_some_and(Value::is_object)
        && matches!(Method::of(cfg), Ok(Method::Key { .. }))
        && providers::key_env(cfg, providers::RESPONSES).and_then(|env| providers::api_key(&env)).is_none();
    if keyless {
        return Ok(vec![]);
    }
    rows(cfg, false).map(|list| list.into_iter().map(|(slug, _, _)| slug).collect())
}

/// The models of a connection, asked with the credential its sessions use. *refresh*: also keep the names and limits
/// a plain list gives.
pub(crate) fn rows(cfg: &Config, refresh: bool) -> Result<Catalog, DiscoveryError> {
    let method = Method::of(cfg).map_err(sign_in_failure)?;
    if let Method::OAuth(p) = method {
        return oauth_models(p);
    }
    if cliproxy::active(cfg) {
        return proxy_models().map(|ids| ids.into_iter().map(|id| (id.clone(), id, None)).collect());
    }
    if let Some(gw) = cfg.get("gateway").and_then(Value::as_object) {
        // A gateway lists all model families through its OpenAI-compatible route, even for an Anthropic session.
        let key = providers::api_key(setting(gw, "api_key_env", "")).unwrap_or_default();
        return query(providers::RESPONSES, &key, setting(gw, "api_base", ""), refresh);
    }
    let name = setting(cfg, "provider", providers::RESPONSES);
    let base = setting(cfg, "api_base", providers::defaults(name).0);
    match method {
        Method::Copilot => {
            return crate::runtime::copilot::models()
                .map(|rows| rows.into_iter().map(|r| (r.0.clone(), r.0, None)).collect())
                .map_err(DiscoveryError::credentials);
        }
        Method::Google => return Err(DiscoveryError::credentials(vertex_guidance())),
        Method::Aws if !providers::host_of(base).starts_with("bedrock-mantle.") => {
            return Err(DiscoveryError::credentials(bedrock_guidance(cfg)));
        }
        _ => {}
    }
    // Only OpenAI's own address is asked with the ChatGPT sign-in, whatever the setting says.
    let plan = plan_catalog(cfg);
    let method = if method == Method::ChatGpt && !plan { Method::Key { bearer: false } } else { method };
    let mut renewed = false;
    loop {
        let (token, kind) = method.credential(cfg, renewed).map_err(|e| match e {
            auth::AuthError::NeedLogin(m) if Method::external(method.id()).is_some() => DiscoveryError::credentials(m),
            e => sign_in_failure(e),
        })?;
        if token.is_none() && name == providers::ANTHROPIC && method != Method::None {
            return Err(DiscoveryError::credentials(format!(
                "No Anthropic API key: \x60freehand login anthropic\x60 saves one (or set \x24{}).",
                setting(cfg, "api_key_env", "ANTHROPIC_API_KEY")
            )));
        }
        let refresh = refresh || plan || name == providers::ANTHROPIC;
        match query_as(name, token.as_deref().unwrap_or_default(), kind, base, refresh) {
            Err(e) if !renewed && e.status.is_some_and(|s| renews(kind, s)) => renewed = true,
            result => return result,
        }
    }
}

pub(crate) fn sign_in_failure(err: auth::AuthError) -> DiscoveryError {
    match err {
        auth::AuthError::NeedLogin(_) => {
            DiscoveryError::credentials("Credentials are unavailable. Check the key variable or sign in again.")
        }
        auth::AuthError::Temporary(_) => DiscoveryError {
            code: "signin",
            message: "Could not refresh the sign-in. Check the network or sign in again.".into(),
            status: None,
        },
    }
}

fn http_failure(error: http::HttpError) -> DiscoveryError {
    match error {
        http::HttpError::Status { status, .. } => service_failure(Some(status), false),
        http::HttpError::Net(err) => service_failure(None, matches!(err, http::NetError::Timeout(_))),
        http::HttpError::Parse(_) => DiscoveryError {
            code: "unknown",
            message: "Could not load models. This service may not support model discovery; \
                a model ID can still be entered manually."
                .into(),
            status: None,
        },
    }
}

pub(crate) type Catalog = Vec<(String, String, Option<i64>)>;

pub(crate) fn oauth_models(p: OAuth) -> Result<Catalog, DiscoveryError> {
    if p == OAuth::ClaudeCode {
        return providers::anthropic::claude_code::models()
            .map(|ids| ids.into_iter().map(|id| (id.clone(), id, None)).collect())
            .map_err(|e| DiscoveryError::credentials(e.to_string()));
    }
    let store = auth::Store::default();
    let mut retry = false;
    loop {
        let token = store.oauth_token(p, retry).map_err(sign_in_failure)?;
        let mut headers = p.headers(&token);
        let base = p.api_base().unwrap_or(providers::defaults(p.provider()).0);
        let url = match p {
            OAuth::Codex => format!("{CODEX_BASE}/models?client_version=1.0.0"),
            OAuth::ClaudeCode => unreachable!(),
            OAuth::Claude => {
                headers.push(("anthropic-version".into(), providers::anthropic::API_VERSION.into()));
                format!("{base}/v1/models?limit=1000")
            }
            OAuth::OpenCode => format!("{base}/models"),
        };
        let borrowed = headers.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect::<Vec<_>>();
        match http::get_json_with(&url, &borrowed, Duration::from_secs(5)) {
            Err(http::HttpError::Status { status: 401, .. }) if !retry => retry = true,
            Err(e) => return Err(http_failure(e)),
            Ok(data) => return Ok(catalog(data, p.provider(), base, true)),
        }
    }
}

/// A plain API list contains IDs only. Known services and explicit refreshes can supply shared metadata.
pub(crate) fn query(provider: &str, token: &str, base: &str, refresh: bool) -> Result<Catalog, DiscoveryError> {
    query_as(provider, token, "api_key", base, refresh)
}

fn query_as(provider: &str, token: &str, kind: &str, base: &str, refresh: bool) -> Result<Catalog, DiscoveryError> {
    let timeout = Duration::from_secs(5);
    let base = base.trim_end_matches('/');
    let anthropic = provider == providers::ANTHROPIC;
    let data = if anthropic {
        let signed = providers::anthropic::key_headers(base, token, kind);
        let mut headers = vec![("anthropic-version", providers::anthropic::API_VERSION)];
        if !token.is_empty() {
            headers.extend(signed.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        }
        http::get_json_with(&format!("{base}/v1/models?limit=1000"), &headers, timeout)
    } else {
        http::get_json(&format!("{base}/models"), (!token.is_empty()).then_some(token), timeout)
    }
    .map_err(http_failure)?;
    Ok(catalog(data, provider, base, refresh))
}

fn catalog(data: Value, provider: &str, base: &str, refresh: bool) -> Catalog {
    let refresh = refresh || (provider == providers::CHAT && base == crate::services::ABLITERATION_BASE);
    let rows = service_rows(data, provider == providers::ANTHROPIC, refresh, base == OPENCODE_BASE);
    if refresh {
        let responses = (provider == providers::RESPONSES).then_some(base);
        let _ = session::remember_metadata(&rows, responses);
    }
    rows.into_iter()
        .filter(|m| m.get("visibility").is_none_or(|v| v == "list"))
        .filter_map(|m| {
            let slug = m.get("slug")?.as_str().filter(|s| !s.is_empty())?;
            let label = m["display_name"].as_str().filter(|s| !s.is_empty()).unwrap_or(slug);
            Some((slug.to_owned(), label.to_owned(), m["context_window"].as_i64()))
        })
        .collect()
}

fn service_rows(mut data: Value, anthropic: bool, refresh: bool, opencode: bool) -> Vec<Value> {
    if !anthropic {
        if let Some(rows) = data.get_mut("models").and_then(Value::as_array_mut) {
            return std::mem::take(rows);
        }
    }
    data.get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|row| !opencode || row["type"].as_str().is_none_or(|t| t == "chat"))
        .map(|row| {
            if anthropic {
                return json!({"slug":row["id"], "display_name":row["display_name"],
                "context_window":row["max_input_tokens"], "visibility":"list"});
            }
            if !refresh {
                return json!({"slug":row["id"]});
            }
            let label = row["name"].as_str().filter(|s| !s.is_empty()).or_else(|| row["display_name"].as_str());
            let window = ["context_window", "context_length", "max_model_len", "input_token_limit"]
                .iter()
                .find_map(|k| row[k].as_i64().filter(|n| *n > 0))
                .or_else(|| row["top_provider"]["context_length"].as_i64())
                .or_else(|| row["limit"]["context"].as_i64().filter(|n| *n > 0));
            json!({"slug":row["id"], "display_name":label, "context_window":window})
        })
        .collect()
}

pub fn reply(cfg: &Config) -> Result<Value, DiscoveryError> {
    let models = match session::saved_models(cfg) {
        Some(m) => m,
        None => models_now(cfg)?,
    };
    let cache = session::models_cache_arc();
    let efforts: Map<_, _> =
        models.iter().map(|m| (m.clone(), json!(session::efforts_with_cache(cfg, m, &cache)))).collect();
    Ok(json!({"models":models,"current":cfg.get("model"),"models_scope":scope(cfg),"efforts":efforts}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_an_official_plan_refreshes_a_live_session_window() {
        let mut cfg = json!({"auth":"chatgpt"}).as_object().unwrap().clone();
        assert!(plan_catalog(&cfg));
        for (key, value) in [
            ("gateway", json!({"api_base":"http://example.invalid"})),
            ("api_base", json!("http://example.invalid")),
            ("provider", json!(providers::CHAT)),
            ("auth", json!("api_key")),
            ("auth", json!("none")),
        ] {
            let old = cfg.insert(key.into(), value);
            assert!(!plan_catalog(&cfg));
            cfg.remove(key);
            if let Some(v) = old {
                cfg.insert(key.into(), v);
            }
        }
    }

    #[test]
    fn stale_lists_open_immediately_and_refresh_only_their_service() {
        // A Responses address without a named key returns an empty list without contacting any server.
        let cfg = |base: &str| json!({"api_base":base}).as_object().unwrap().clone();
        let first = cfg("https://one.invalid/v1");
        let other = cfg("https://two.invalid/v1");
        let key = identity(&first);
        let stale = Instant::now() - FRESH;
        {
            let mut cache = LISTS.lock().unwrap();
            cache.seen.insert(key.clone(), (stale, vec!["older".into()]));
            cache.seen.insert(identity(&other), (Instant::now(), vec!["other".into()]));
        }
        assert_eq!(list(&first).unwrap(), ["older"]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while LISTS.lock().unwrap().warming.contains_key(&key) {
            assert!(Instant::now() < deadline, "background refresh did not finish");
            std::thread::yield_now();
        }
        assert!(list(&first).unwrap().is_empty());
        warm(&other);
        assert_eq!(list(&other).unwrap(), ["other"]);
    }

    #[test]
    fn catalog_other_services_keep_their_own_model_types() {
        let data = json!({"data":[{"id":"ordinary-model", "type":"model"}]});
        for provider in [providers::ANTHROPIC, providers::CHAT] {
            let rows = catalog(data.clone(), provider, "https://example.invalid", false);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].0, "ordinary-model");
        }
    }

    #[test]
    fn opencode_go_catalog_keeps_chat_models_and_reads_their_limits() {
        let data = json!({"data":[
            {"id":"deepseek-v4.1-flash","name":"DeepSeek V4.1 Flash","type":"chat","limit":{"context":1000000}},
            {"id":"jev-1.14","name":"Jev","type":"decision"},
            {"id":"text-embedding-3-small","name":"Embedding","type":"embedding"}
        ]});
        let rows = service_rows(data, false, true, true);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["slug"], "deepseek-v4.1-flash");
        assert_eq!(rows[0]["context_window"], 1000000);
    }

    #[test]
    fn service_errors_are_classified_without_returning_the_body() {
        assert_eq!(
            discovery_error("HTTP 401: omitted"),
            "Authentication failed (HTTP 401). Check the API key or sign in again."
        );
        assert!(!discovery_error("Status { status: 403, body: omitted }").contains("omitted"));
        assert!(!discovery_error("other: omitted").contains("omitted"));
    }
}
