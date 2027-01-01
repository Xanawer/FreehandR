//! Sessions on disk, user settings, and the context the first message carries (environment, AGENTS.md).
//!
//! A session is a runtime directory under $FREEHAND_HOME/sessions/<id>/ with the runtime's usual layout (prompt.md,
//! config.json, transcript.json, log/, .state/) plus session.json (cwd, created, mode). The files are those the Python
//! Freehand writes, so either can list, resume and export the other's sessions.

use crate::pyjson;
use crate::render::{edit_note, viewed_note};
use crate::runtime::agent::{plan_signs, Agent};
use crate::runtime::pricing::base_model;
use crate::runtime::providers::{self, ANTHROPIC, CHAT, RESPONSES};
use crate::runtime::{
    auth,
    auth::{method::Method, oauth::OAuth},
    cliproxy,
};
use crate::services::{one_off, service_of};
pub use crate::services::{
    place_problem, place_rule, service, service_places, service_settings, services, signed_settings, Service,
};
use crate::util::{self, truthy, FileLock};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};

/// Only interfaces that can display a reply’s local images add this to the saved prompt.
const DISPLAY_NOTE: &str = r#"
## Displaying images

In the web and desktop interfaces, show a local image in your reply with `![description](path/to/image.png)`.
Paths can be absolute or relative to the working directory. Images must be in the working directory, session directory,
or system temporary directory. Adding an image to your transcript lets you inspect it; it does not display it in your
reply.
"#;
pub const PROMPT: &str = include_str!("prompt.md");
pub const DEFAULT_MODEL: &str = "gpt-6.1-sol";
pub const TRASHED_AT: &str = ".trashed-at";
/// Appended to the system prompt in interactive sessions only; headless runs use prompt.md unchanged.
pub const INTERACTIVE_NOTE: &str = "\nThis is an interactive session with a person. A reply without a tool call ends \
your turn and is shown to them; their next message continues the session.\n";
pub const USER_SETTINGS: &[&str] = &[
    "model",
    "reasoning_effort",
    "api_base",
    "auth",
    "auth_source",
    "api_key_env",
    "bash_timeout_s",
    "request_extra",
    "shell_environment_policy",
    "retry_budget_s",
    "request_max_retries",
    "stream_max_retries",
    "unbounded_connection_retries",
    "stream_idle_timeout_ms",
    "compaction",
    "progress_updates",
    "request_user_input",
    "next_question",
    "send_reasoning",
    "image_max_bytes",
    "context_window",
    "max_output_tokens",
    "model_options",
    "service_tier",
    "cache_keepalive_s",
    "cache_keepalive_max",
];
pub const PROVIDER_SETTINGS: &[&str] = &[
    "model",
    "api_base",
    "auth",
    "auth_source",
    "api_key_env",
    "request_extra",
    "context_window",
    "max_output_tokens",
    "image_max_bytes",
    "model_options",
    "service_tier",
];
/// The setting `instruction_fallbacks`: read when a directory has no AGENTS.md.
const INSTRUCTION_FALLBACKS: &[&str] = &["CLAUDE.md"];

pub fn default_model(provider: &str) -> Value {
    match provider {
        RESPONSES => json!(DEFAULT_MODEL),
        ANTHROPIC => json!("claude-opus-5-5"),
        providers::COPILOT => json!("auto"),
        _ => Value::Null,
    }
}

/// Context windows reported by the services (the cache in models.json is preferred).
pub fn known_context_window(model: &str) -> Option<i64> {
    let table: &[(&str, i64)] = &[
        ("gpt-6.2-astra", 1050000),
        ("gpt-6.2-sol", 1050000),
        ("gpt-6.1-terra", 1050000),
        ("gpt-6.1-sol", 500000),
        ("gpt-6-astra", 272000),
        ("gpt-6-sol", 272000),
        ("gpt-6-luna", 272000),
        ("gpt-5.6-sol", 272000),
        ("gpt-5.6-terra", 272000),
        ("gpt-5.6-luna", 272000),
        ("claude-fable-5-2", 1000000),
        ("claude-fable-5-1", 1000000),
        ("claude-fable-5", 1000000),
        ("claude-opus-5-6", 1000000),
        ("claude-opus-5-5", 1000000),
        ("claude-opus-5", 1000000),
        ("claude-opus-4-8", 1000000),
        ("claude-opus-4-7", 1000000),
        ("claude-opus-4-6", 1000000),
        ("claude-sonnet-4-6", 1000000),
        ("claude-sonnet-5-5", 1000000),
        ("claude-sonnet-5", 1000000),
        ("claude-haiku-5-5", 1000000),
        ("claude-haiku-4-5", 200000),
        ("claude-sonnet-4-5", 200000),
        ("claude-opus-4-5", 200000),
        ("gemini-4-neon", 1048576),
        ("gemini-4-hydrogen", 1048576),
        ("gemini-4-carbon", 1048576),
        ("gemini-4-argon", 1048576),
        ("gemini-3.8-flash", 1048576),
        ("gemini-3.1-pro-preview", 1048576),
        ("gemini-2.5-pro", 1048576),
        ("gemini-2.5-flash", 1048576),
        ("deepseek-v4-pro", 1048576),
        ("deepseek-v4.1-flash", 1048576),
        ("deepseek-v4-flash", 1048576),
        ("deepseek-chat", 128000),
        ("deepseek-reasoner", 128000),
        ("kimi-k3.1-pro", 1048576),
        ("kimi-k3", 1048576),
        ("kimi-k2.7-code", 262144),
        ("kimi-k2.6", 262144),
        ("qwen4-max", 1000000),
        ("qwen3.8-max", 1000000),
        ("qwen3.8-flash", 1000000),
        ("glm-5.3", 1048576),
        ("glm-5.3-flash", 1048576),
        ("glm-5", 200000),
        ("glm-4.7", 200000),
        ("MiniMax-M3", 1000000),
        ("MiniMax-M3.1-Flash", 1048576),
        ("minimax-m3", 1000000),
        ("minimax-m3.1-flash", 1048576),
        ("mistral-large-4", 1048576),
        ("mistral-large-4-0", 1048576),
        ("devstral-2512", 262144),
        ("gpt-oss-120b", 131072),
        ("grok-4.7", 500000),
        ("grok-4.6", 500000),
        ("grok-4.5", 500000),
        ("grok-4", 256000),
    ];
    table.iter().find(|(m, _)| *m == model).map(|(_, w)| *w)
}

pub fn sessions_dir() -> PathBuf {
    auth::home().join("sessions")
}

pub fn settings_path() -> PathBuf {
    auth::home().join("config.json")
}

fn empty_map_arc() -> Arc<Map<String, Value>> {
    static EMPTY: OnceLock<Arc<Map<String, Value>>> = OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(Map::new())))
}

/// Shared read-only view of the person's settings; avoids deep-cloning the JSON map on cache hits.
pub(crate) fn read_settings_arc() -> Result<Arc<Map<String, Value>>, String> {
    type JsonCache = Option<(PathBuf, util::FileStamp, Arc<Map<String, Value>>)>;
    static CACHE: OnceLock<Mutex<JsonCache>> = OnceLock::new();
    let path = settings_path();
    let meta = match std::fs::metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(empty_map_arc()),
        Err(e) => return Err(format!("{} cannot be read ({e}).", path.display())),
    };
    let stamp = util::FileStamp::of(&meta);
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Some(st) = stamp {
        if let Ok(guard) = cache.lock() {
            if let Some((cp, cs, data)) = guard.as_ref() {
                if *cp == path && *cs == st {
                    return Ok(Arc::clone(data));
                }
            }
        }
    }
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(empty_map_arc()),
        Err(e) => return Err(format!("{} cannot be read ({e}).", path.display())),
    };
    let data: Value = serde_json::from_slice(&bytes).map_err(|e| {
        format!(
            "{} is not valid JSON (line {}, column {}: {e}). Fix it, or move the file away to start from the defaults.",
            path.display(),
            e.line(),
            e.column()
        )
    })?;
    let Value::Object(data) = data else {
        return Err(format!(
            "{} must hold a JSON object ({{...}}). Fix it, or move the file away to start from the defaults.",
            path.display()
        ));
    };
    crate::runtime::compaction::validate(data.get("compaction")).map_err(|e| format!("{}: {e}", path.display()))?;
    let data = Arc::new(data);
    if let Some(st) = stamp {
        if let Ok(mut guard) = cache.lock() {
            *guard = Some((path, st, Arc::clone(&data)));
        }
    }
    Ok(data)
}

pub(crate) fn load_settings_arc() -> Arc<Map<String, Value>> {
    read_settings_arc().unwrap_or_else(|_| empty_map_arc())
}

/// The person's settings; {} when there is no file. A file that is not a JSON object is an error, so that nothing goes
/// on as if the settings were the defaults (and nothing writes over what is in the file).
pub fn read_settings() -> Result<Map<String, Value>, String> {
    read_settings_arc().map(|m| (*m).clone())
}

/// The settings, or {} when the file cannot be used: the command line refuses to start with such a file.
pub fn load_settings() -> Map<String, Value> {
    read_settings().unwrap_or_default()
}

/// The preferences that every interactive conversation shares, and what each is without a setting.
pub(crate) const CONVERSATION_DEFAULTS: &[(&str, bool)] =
    &[("progress_updates", true), ("request_user_input", true), ("next_question", false)];

/// The shared preferences now. None while the settings file cannot be read: the last good choices stay.
pub(crate) fn conversation_settings() -> Option<Vec<(&'static str, bool)>> {
    let settings = read_settings_arc().ok()?;
    let value = |&(key, default): &(&'static str, bool)| match settings.get(key) {
        None => Some((key, default)),
        Some(value) => Some((key, value.as_bool()?)),
    };
    Some(CONVERSATION_DEFAULTS.iter().filter_map(value).collect())
}

/// Overlay the shared preferences on a conversation's settings. No session's config.json is rewritten. True when
/// something changed.
pub(crate) fn overlay_conversation_settings(cfg: &mut Map<String, Value>) -> bool {
    let mut changed = false;
    for (key, on) in conversation_settings().unwrap_or_default() {
        if cfg.get(key) != Some(&json!(on)) {
            cfg.insert(key.into(), json!(on));
            changed = true;
        }
    }
    changed
}

/// The same between two interactive turns of a running agent.
pub(crate) fn apply_conversation_settings(agent: &mut Agent) -> bool {
    let told = |cfg: &Map<String, Value>| ["progress_updates", "request_user_input"].map(|key| cfg.get(key).cloned());
    let before = told(&agent.cfg);
    let changed = overlay_conversation_settings(&mut agent.cfg);
    if told(&agent.cfg) != before {
        agent.refresh_prompt();
    }
    changed
}

pub(crate) const TITLE_MODES: &[&str] = &["off", "auto", "codex"];

pub(crate) fn title_preference(settings: &Map<String, Value>) -> Option<&str> {
    settings.get("session_titles").and_then(Value::as_str).filter(|v| TITLE_MODES.contains(v))
}

pub(crate) fn default_title_mode(signed_in: bool) -> &'static str {
    if signed_in {
        "codex"
    } else {
        "auto"
    }
}

/// Resolve the default at use time so signing in or out never rewrites an explicit choice.
pub(crate) fn title_mode(settings: &Map<String, Value>) -> &str {
    title_preference(settings).unwrap_or_else(|| default_title_mode(auth::Store::default().has_login()))
}

/// The "gateway" setting: one service that serves GPT through the Responses API and Claude through the Messages API
/// with one key (such as LiteLLM). With it, the model's name picks the API.
pub fn gateway() -> Option<Map<String, Value>> {
    load_settings_arc().get("gateway").and_then(Value::as_object).filter(|g| truthy(g.get("api_base"))).cloned()
}

pub(crate) fn validate_model_providers(gw: &Value) -> Result<(), &'static str> {
    let Some(rules) = gw.get("model_providers") else { return Ok(()) };
    if rules.as_object().is_some_and(|rules| {
        rules.iter().all(|(pattern, provider)| {
            !pattern.is_empty()
                && pattern.chars().count() <= 1000
                && pattern.trim() == pattern
                && !pattern.strip_suffix('*').unwrap_or(pattern).contains('*')
                && matches!(provider.as_str(), Some(RESPONSES | CHAT | ANTHROPIC))
        })
    }) {
        return Ok(());
    }
    Err("gateway.model_providers must map model IDs or prefixes ending in * to openai-responses, \
         openai-chat or anthropic.")
}

fn gateway_provider<'a>(model: &str, gw: &'a Map<String, Value>) -> &'a str {
    // The picker's full ID wins before pinning an account. JSON key order must not affect overlapping prefixes.
    if let Some(rules) = gw.get("model_providers").and_then(Value::as_object) {
        let longest = || {
            rules
                .iter()
                .filter(|(key, _)| key.strip_suffix('*').is_some_and(|prefix| model.starts_with(prefix)))
                .max_by_key(|(key, _)| key.len())
                .map(|(_, value)| value)
        };
        if let Some(provider) = rules.get(model).or_else(longest).and_then(Value::as_str) {
            return provider;
        }
    }
    static CHAT_FAMILY: OnceLock<Regex> = OnceLock::new();
    let family = CHAT_FAMILY.get_or_init(|| {
        Regex::new(concat!(
            r"(?i)(?:^|[-._])(?:deepseek|kimi|moonshot|qwen|qwq|glm|chatglm|minimax|grok|gpt-oss|llama|gemma|phi|",
            r"mistral|mixtral|codestral|devstral|ministral|pixtral)(?:$|[-._:]|[0-9])"
        ))
        .unwrap()
    });
    let lower = model.to_lowercase();
    let slug = model.split('@').next().unwrap_or("").rsplit('/').next().unwrap_or("");
    if lower.contains("claude-") {
        ANTHROPIC
    } else if lower.contains("gemini-") || family.is_match(slug) {
        CHAT
    } else {
        RESPONSES
    }
}

pub fn gateway_route(model: &str, gw: &Map<String, Value>) -> Map<String, Value> {
    let base = gw.get("api_base").and_then(Value::as_str).unwrap_or("").trim_end_matches('/').to_string();
    let mut route = Map::new();
    let provider = gateway_provider(model, gw);
    let api_base = if provider == ANTHROPIC {
        gw.get("anthropic_api_base")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| base.strip_suffix("/v1").unwrap_or(&base))
    } else {
        &base
    };
    route.insert("provider".into(), json!(provider));
    route.insert("api_base".into(), json!(api_base));
    route.insert("api_key_env".into(), gw.get("api_key_env").cloned().unwrap_or(Value::Null));
    route.insert("auth".into(), json!("api_key"));
    route.insert("accounts".into(), gw.get("accounts").cloned().unwrap_or(Value::Null));
    route
}

/// Serialize config.json / models.json read-modify-write across concurrent processes.
pub(crate) fn settings_lock() -> std::io::Result<FileLock> {
    let home = auth::home();
    std::fs::create_dir_all(&home)?;
    FileLock::exclusive(&home.join("config.lock"))
}

pub fn write_settings(data: &Map<String, Value>) -> std::io::Result<()> {
    util::write_json(&settings_path(), &Value::Object(data.clone())).map(|_| ())
}

pub fn connection_settings() -> Vec<&'static str> {
    let mut v = vec!["provider", "gateway", "reasoning_effort"];
    v.extend_from_slice(PROVIDER_SETTINGS);
    v
}

/// Keep the active profile in step with the flat settings.
pub fn sync_connection(data: &mut Map<String, Value>) {
    let Some(cid) = data.get("active_connection").and_then(Value::as_str).map(str::to_string) else { return };
    let config: Map<String, Value> =
        connection_settings().into_iter().filter_map(|k| data.get(k).map(|v| (k.to_string(), v.clone()))).collect();
    if let Some(Value::Object(p)) = data.get_mut("connections").and_then(|c| c.get_mut(&cid)) {
        p.insert("config".into(), Value::Object(config));
    }
}

/// Set one key. Fails rather than replace a file it could not read.
/// Folders the person added for file completion in this project, including any now missing.
pub fn additional_directories(project: &Path, settings: &Map<String, Value>) -> Vec<PathBuf> {
    let key = resolve(project).to_string_lossy().into_owned();
    let saved = settings.get("additional_directories").and_then(|d| d.get(&key)).and_then(Value::as_array);
    let mut paths: Vec<PathBuf> = vec![];
    for path in saved.into_iter().flatten().filter_map(Value::as_str).map(PathBuf::from) {
        if path.is_absolute() && !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}

/// Change the person's file picker without loading configuration from the added folder.
pub fn set_additional_directory(project: &Path, cwd: &Path, raw: &str, remove: bool) -> Result<Vec<PathBuf>, String> {
    let raw = raw.trim();
    let unquoted = |q: char| raw.strip_prefix(q).and_then(|r| r.strip_suffix(q)).filter(|_| raw.len() >= 2);
    let raw = unquoted('"').or_else(|| unquoted('\'')).unwrap_or(raw);
    if raw.is_empty() {
        return Err("Which folder?".into());
    }
    let path = match raw.strip_prefix("~") {
        Some("") => util::home_dir(),
        Some(rest) if rest.starts_with('/') => util::home_dir().join(rest.trim_start_matches('/')),
        Some(_) => return Err("Use ~ only for your own home directory, or name an explicit path.".into()),
        None => cwd.join(raw),
    };
    let target = crate::runtime::imagefiles::resolve(&path);
    if !remove && !target.is_dir() {
        return Err(format!("{} is not a folder.", target.display()));
    }
    let project = resolve(project);
    if !remove && target == project {
        return Err("That is already the project folder.".into());
    }
    let _lock = settings_lock().map_err(|e| e.to_string())?;
    let mut data = read_settings()?;
    let mut paths = additional_directories(&project, &data);
    if remove {
        // A saved folder may now be a link to another entry. Prefer the exact saved path.
        let entry = if paths.contains(&path) { &path } else { &target };
        paths.retain(|p| p != entry);
    } else if !paths.contains(&target) {
        paths.push(target);
    }
    let mut saved = data.get("additional_directories").and_then(Value::as_object).cloned().unwrap_or_default();
    let key = project.to_string_lossy().into_owned();
    if paths.is_empty() {
        saved.shift_remove(&key);
    } else {
        saved.insert(key, json!(paths));
    }
    data.insert("additional_directories".into(), Value::Object(saved));
    write_settings(&data).map_err(|e| e.to_string())?;
    Ok(paths)
}

/// Where a file named after an @ is looked for: the session's folder, then the added ones.
pub fn file_search_roots(cwd: &Path, project: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = vec![cwd.to_path_buf()];
    for path in project.map(|p| additional_directories(p, &load_settings())).unwrap_or_default() {
        // A deleted folder or one replaced with a link should not silently point the picker elsewhere.
        if !roots.contains(&path) && path.is_dir() && path.canonicalize().is_ok_and(|real| real == path) {
            roots.push(path);
        }
    }
    roots
}

pub fn save_setting(key: &str, value: Value) -> Result<(), String> {
    let _lock = settings_lock().map_err(|e| e.to_string())?;
    let mut data = read_settings()?;
    data.insert(key.into(), value);
    sync_connection(&mut data);
    write_settings(&data).map_err(|e| e.to_string())
}

/// Check the route as well as the ID: a saved profile may have been repointed since a session was created.
pub(crate) fn profile_id<'a>(cfg: &'a Map<String, Value>, settings: &Map<String, Value>) -> Option<&'a str> {
    let id = cfg.get("connection_id")?.as_str()?;
    let profile = settings.get("connections")?.get(id)?.get("config")?.as_object()?;
    let gateway = cfg.get("gateway").unwrap_or(&Value::Null);
    (gateway == profile.get("gateway").unwrap_or(&Value::Null)
        && (truthy(Some(gateway)) || identity(cfg) == identity(profile)))
    .then_some(id)
}

/// Old one-off Go sessions had the default gateway's ID. Resolve only their catalog, not write access
/// to a profile, and only when a single saved profile matches the official subscription route.
pub(crate) fn catalog_profile_id<'a>(cfg: &'a Map<String, Value>, settings: &'a Map<String, Value>) -> Option<&'a str> {
    profile_id(cfg, settings).or_else(|| {
        if OAuth::selected(cfg).ok()? != Some(OAuth::OpenCode) {
            return None;
        }
        let target = identity(cfg);
        let mut ids = settings.get("connections")?.as_object()?.iter().filter_map(|(id, profile)| {
            (identity(profile.get("config")?.as_object()?) == target).then_some(id.as_str())
        });
        let id = ids.next()?;
        ids.next().is_none().then_some(id)
    })
}

pub fn saved_models(cfg: &Map<String, Value>) -> Option<Vec<String>> {
    let settings = load_settings_arc();
    let id = catalog_profile_id(cfg, &settings)?;
    let profile = &settings["connections"][id];
    let models = profile.get("models")?.as_array().filter(|m| !m.is_empty())?;
    models.iter().map(|m| m.as_str().filter(|m| !m.is_empty()).map(str::to_owned)).collect()
}

/// An older session must not change the defaults of a newer connection, even on the same provider.
pub fn save_session_setting(config: &Map<String, Value>, key: &str, value: Value) -> Result<(), String> {
    let _lock = settings_lock().map_err(|e| e.to_string())?;
    let mut data = read_settings()?;
    if !matches_active_connection(config, &data) {
        return Ok(());
    }
    data.insert(key.into(), value);
    sync_connection(&mut data);
    write_settings(&data).map_err(|e| e.to_string())
}

pub(crate) fn matches_active_connection(config: &Map<String, Value>, settings: &Map<String, Value>) -> bool {
    (!truthy(settings.get("active_connection")) || config.get("connection_id") == settings.get("active_connection"))
        && config.get("gateway").unwrap_or(&Value::Null) == settings.get("gateway").unwrap_or(&Value::Null)
        && (truthy(config.get("gateway")) || identity(config) == identity(settings))
}

/// (provider, api_base, api_key_env, auth mode, gateway): what makes two connections the same.
pub(crate) fn identity(config: &Map<String, Value>) -> (String, String, String, String, Value) {
    let name =
        config.get("provider").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(RESPONSES).to_string();
    let default_base = providers::defaults(&name).0;
    let base = config
        .get("api_base")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_base)
        .trim_end_matches('/')
        .to_string();
    let mut mode = config.get("auth").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("auto").to_string();
    if mode == "auto" && (name != RESPONSES || base != default_base.trim_end_matches('/')) {
        mode = "api_key".into();
    }
    if let Some(source) = config.get("auth_source").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        mode = format!("{mode}:{source}"); // two AWS profiles are two accounts
    }
    let env = providers::key_env(config, &name).unwrap_or_default();
    (name, base, env, mode, config.get("gateway").cloned().unwrap_or(Value::Null))
}

fn config_of(data: &Map<String, Value>) -> Map<String, Value> {
    connection_settings().into_iter().filter_map(|k| data.get(k).map(|v| (k.to_string(), v.clone()))).collect()
}

fn connection_label(config: &Map<String, Value>) -> String {
    if config.get("provider").and_then(Value::as_str) == Some(providers::COPILOT) {
        return "GitHub Copilot".into();
    }
    if truthy(config.get("gateway")) {
        return if cliproxy::active(config) { "CLIProxy" } else { "Gateway" }.into();
    }
    if let Ok(Some(p)) = OAuth::selected(config) {
        return p.label().into();
    }
    let (name, base, env, _, _) = identity(config);
    if let Some(s) = service_of(&name, &base) {
        if let Some(signed) = Method::of(config).ok().and_then(|m| m.external_label(config)) {
            return format!("{} ({signed})", s.label).chars().take(80).collect();
        }
        if env == s.api_key_env.unwrap_or("") {
            return s.label.into();
        }
    }
    "Current connection".into()
}

pub(crate) fn materialize(data: &mut Map<String, Value>) -> Result<(), String> {
    data.entry("connections").or_insert(json!({}));
    let profiles = data["connections"].as_object().filter(|p| p.len() <= 100).ok_or("Invalid connection profiles.")?;
    if !profiles.values().all(|p| p["name"].is_string() && p["config"].is_object()) {
        return Err("Each saved connection needs an ID, a name and a configuration object.".into());
    }
    let active = data.get("active_connection").and_then(Value::as_str).unwrap_or("");
    if active.is_empty() || !profiles.contains_key(active) {
        if profiles.len() == 100 {
            return Err("Choose an active connection in config.json before adding another.".into());
        }
        let cid = if profiles.contains_key("current") { uuid_hex(12) } else { "current".into() };
        let config = config_of(data);
        data["connections"][&cid] = json!({"name":connection_label(&config),"config":config});
        data.insert("active_connection".into(), json!(cid));
    }
    sync_connection(data);
    Ok(())
}

pub(crate) fn activate(data: &mut Map<String, Value>, cid: &str) {
    if Some(cid) != data.get("active_connection").and_then(Value::as_str) {
        sync_connection(data);
    }
    for k in connection_settings() {
        data.remove(k);
    }
    if let Some(Value::Object(c)) = data["connections"][cid].get("config").cloned() {
        data.extend(c);
    }
    data.entry("provider").or_insert(json!(RESPONSES));
    data.insert("active_connection".into(), json!(cid));
}

fn matching_profile(data: &Map<String, Value>, cfg: &Map<String, Value>) -> Option<String> {
    let profiles = data.get("connections")?.as_object()?;
    let target = identity(cfg);
    profiles.iter().find_map(|(id, profile)| {
        let other = profile.get("config")?.as_object()?;
        (identity(other) == target).then(|| id.clone())
    })
}

/// Make *name* the provider of new sessions (with preset keys like api_base / api_key_env / model). Earlier
/// connections stay as profiles; the provider settings removed from the flat settings are returned for a notice.
pub fn set_default_provider(name: &str, extra: &Map<String, Value>) -> Result<Vec<String>, String> {
    save_provider(name, extra, true)
}

pub(crate) fn save_provider(name: &str, extra: &Map<String, Value>, make_default: bool) -> Result<Vec<String>, String> {
    let _lock = settings_lock().map_err(|e| e.to_string())?;
    let mut data = read_settings()?;
    materialize(&mut data)?;
    let mut config = Map::new();
    config.insert("provider".into(), json!(name));
    for (k, v) in extra {
        if !v.is_null() {
            config.insert(k.clone(), v.clone());
        }
    }
    let changed = identity(&config) != identity(&config_of(&data));
    let dropped: Vec<String> = if changed {
        PROVIDER_SETTINGS
            .iter()
            .filter(|k| data.contains_key(**k) && !extra.contains_key(**k))
            .map(|k| k.to_string())
            .collect()
    } else {
        vec![]
    };
    let cid = match matching_profile(&data, &config) {
        Some(c) => c,
        None => {
            if data["connections"].as_object().is_some_and(|p| p.len() >= 100) {
                return Err("At most 100 connections may be saved.".into());
            }
            let cid = uuid_hex(12);
            data["connections"][&cid] = json!({"name": connection_label(&config), "config": config});
            cid
        }
    };
    if make_default {
        activate(&mut data, &cid);
    }
    write_settings(&data).map_err(|e| e.to_string())?;
    Ok(dropped)
}

fn uuid_hex(n: usize) -> String {
    uuid::Uuid::new_v4().simple().to_string()[..n].to_string()
}

pub(crate) fn default_oauth(p: OAuth) -> Result<(), String> {
    save_oauth_profile(p, true)
}

pub(crate) fn save_oauth_profile(p: OAuth, make_default: bool) -> Result<(), String> {
    save_provider(p.provider(), &oauth_settings(p), make_default).map(|_| ())
}

pub(crate) fn oauth_settings(p: OAuth) -> Map<String, Value> {
    let mut extra = Map::from_iter([("auth".into(), json!(p.id()))]);
    if let Some(base) = p.api_base() {
        extra.insert("api_base".into(), json!(base));
    }
    if let Some(model) = p.default_model() {
        extra.insert("model".into(), json!(model));
    }
    extra
}

/// Why a session with this config has nothing to sign its requests with, in words for the person. None when it has,
/// and for any service but the two public ones: a gateway or a local server may need no key at all.
pub fn credentials_problem(cfg: &Map<String, Value>) -> Option<String> {
    if let Some(error) = cfg.get("gateway").and_then(|gw| validate_model_providers(gw).err()) {
        return Some(error.into());
    }
    let text = |k: &str| cfg.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    let name = text("provider").unwrap_or(RESPONSES);
    let method = match Method::of(cfg) {
        Ok(method) => method,
        Err(e) => return Some(e.to_string()),
    };
    match method {
        Method::OAuth(p) => return (!auth::Store::default().has_oauth(p)).then(|| p.need_login().to_string()),
        Method::Copilot => return crate::runtime::copilot::problem(),
        Method::Google | Method::Aws | Method::Azure | Method::Command => return method.external_problem(cfg),
        Method::CliProxy => return cliproxy::request_key(cfg).err(),
        Method::ChatGpt | Method::Key { .. } | Method::None => {}
    }
    let default_base = providers::defaults(name).0.trim_end_matches('/');
    let own_address = text("api_base").unwrap_or(default_base).trim_end_matches('/') == default_base;
    if text("auth") == Some("none") || name == CHAT || !own_address {
        return None;
    }
    let env = providers::key_env(cfg, name).unwrap_or_default();
    if match method {
        Method::ChatGpt => auth::Store::default().has_login(),
        Method::Key { .. } => providers::api_key(&env).is_some(),
        _ => false,
    } {
        return None;
    }
    // A custom setting is user input, not necessarily a variable name. Show only the documented defaults.
    let env = if env == providers::defaults(name).1 { env } else { "the configured key variable".into() };
    if name == ANTHROPIC {
        return Some(format!(
            "No Anthropic API key. Save one with `freehand login anthropic`, or set {env}.\n\
            To use Claude OAuth for new sessions, run `freehand login claude --default`."
        ));
    }
    if method == Method::ChatGpt {
        return Some("Not signed in with ChatGPT. Run `freehand login`.".into());
    }
    Some(format!(
        "Not signed in. One of these sets Freehand up:\n  freehand login             sign in with ChatGPT (uses your \
            Plus \
or Pro plan)\n  freehand login openai      save an OpenAI API key (or set {env})\n  freehand login anthropic   save an \
Anthropic API key and use Claude models"
    ))
}

pub(crate) fn models_cache_arc() -> Arc<Map<String, Value>> {
    type JsonCache = Option<(PathBuf, util::FileStamp, Arc<Map<String, Value>>)>;
    static CACHE: OnceLock<Mutex<JsonCache>> = OnceLock::new();
    let path = auth::home().join("models.json");
    let Ok(meta) = std::fs::metadata(&path) else {
        return empty_map_arc();
    };
    let stamp = util::FileStamp::of(&meta);
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Some(st) = stamp {
        if let Ok(guard) = cache.lock() {
            if let Some((cp, cs, data)) = guard.as_ref() {
                if *cp == path && *cs == st {
                    return Arc::clone(data);
                }
            }
        }
    }
    let data = util::read_json(&path)
        .ok()
        .and_then(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .unwrap_or_default();
    let data = Arc::new(data);
    if let Some(st) = stamp {
        if let Ok(mut guard) = cache.lock() {
            *guard = Some((path, st, Arc::clone(&data)));
        }
    }
    data
}

pub fn models_cache() -> Map<String, Value> {
    (*models_cache_arc()).clone()
}

pub(crate) fn models_stale() -> bool {
    let fetched = models_cache_arc().get("fetched").and_then(Value::as_f64).unwrap_or_default();
    util::now() - fetched > 24.0 * 3600.0
}

/// Cache model display names and context windows alongside the rest of the shared catalog.
pub fn remember_models(models: &[(String, String, Option<i64>)]) -> std::io::Result<()> {
    let rows = models
        .iter()
        .map(|(slug, name, window)| json!({"slug":slug, "display_name":name, "context_window":window}))
        .collect::<Vec<_>>();
    remember_metadata(&rows, None)
}

/// Import only service metadata fields. An explicit effort list applies only at the host that supplied it.
pub(crate) fn remember_metadata(models: &[Value], responses_base: Option<&str>) -> std::io::Result<()> {
    let _lock = settings_lock()?;
    let previous = models_cache();
    let mut known = previous.get("models").and_then(Value::as_object).cloned().unwrap_or_default();
    let mut efforts = previous.get("efforts").and_then(Value::as_object).cloned().unwrap_or_default();
    let host = responses_base.and_then(crate::modelmetadata::host);
    for row in models {
        let Some(slug) = row.get("slug").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
        if let (Some(host), Some(levels)) = (&host, crate::modelmetadata::codex_efforts(row)) {
            if let Some(table) = efforts.entry(host).or_insert_with(|| json!({})).as_object_mut() {
                table.insert(slug.into(), json!(levels));
            }
        }
        let mut entry = known.get(slug).and_then(Value::as_object).cloned().unwrap_or_default();
        for field in ["display_name", "context_window", "visibility", "input_modalities"] {
            if let Some(value) = row.get(field).filter(|v| !v.is_null()) {
                entry.insert(field.into(), value.clone());
            }
        }
        known.insert(slug.into(), Value::Object(entry));
    }
    let mut cache = Map::new();
    cache.insert("fetched".into(), util::float(util::now()));
    cache.insert("models".into(), Value::Object(known));
    if !efforts.is_empty() {
        cache.insert("efforts".into(), Value::Object(efforts));
    }
    // of the catalog, not of a service's list
    for key in ["catalog_synced", "catalog_tried"] {
        cache.extend(previous.get(key).map(|v| (key.to_string(), v.clone())));
    }
    util::write_json(&auth::home().join("models.json"), &Value::Object(cache)).map(|_| ())
}

/// Whether the catalog is to be read again: it is set (`model_catalog_url` null turns it off), the copy is a day old,
/// and the last attempt that failed is an hour ago.
fn catalog_due() -> bool {
    if load_settings().get("model_catalog_url").is_some_and(|v| !truthy(Some(v))) {
        return false;
    }
    let cache = models_cache_arc();
    let since = |k: &str| util::now() - cache.get(k).and_then(Value::as_f64).unwrap_or(0.0);
    since("catalog_synced") > 24. * 3600. && since("catalog_tried") > 3600.
}

/// Sync the catalog in the background where it is due, so that a model newer than this release has its price and
/// context window without `freehand models --sync`. It never holds up a start, and a failure is silent: the built-in
/// table and the last copy stay in use.
pub(crate) fn sync_catalog_later() {
    static RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    use std::sync::atomic::Ordering::SeqCst;
    if std::env::var_os("FREEHAND_CATALOG_SYNC").is_some_and(|v| v == "off") || !catalog_due() {
        return;
    }
    if RUNNING.swap(true, SeqCst) {
        return;
    }
    let work = || {
        if !matches!(sync_catalog(None), Ok(n) if n > 0) {
            if let Ok(_lock) = settings_lock() {
                let mut cache = models_cache();
                cache.insert("catalog_tried".into(), util::float(util::now()));
                let _ = util::write_json(&auth::home().join("models.json"), &Value::Object(cache));
            }
        }
        RUNNING.store(false, SeqCst);
    };
    if std::thread::Builder::new().name("freehand-catalog".into()).spawn(work).is_err() {
        RUNNING.store(false, SeqCst);
    }
}

/// Credentials and private model lists never go to the catalog service.
pub fn sync_catalog(url: Option<&str>) -> Result<usize, String> {
    let settings = load_settings();
    let target = url.unwrap_or_else(|| match settings.get("model_catalog_url") {
        Some(v) => v.as_str().unwrap_or(""),
        None => "https://models.dev/api.json",
    });
    if target.is_empty() {
        return Ok(0);
    }
    let data =
        crate::runtime::http::get_json(target, None, std::time::Duration::from_secs(15)).map_err(|e| e.to_string())?;
    let updates = crate::modelmetadata::catalog_updates(&data);
    let count = updates.len();
    if count == 0 {
        return Ok(0);
    }
    let mut efforts = crate::modelmetadata::build_efforts(&data);
    let _lock = settings_lock().map_err(|e| e.to_string())?;
    let mut cache = models_cache();
    let mut known = cache.remove("models").and_then(|v| v.as_object().cloned()).unwrap_or_default();
    for (name, entry) in updates {
        let mut merged = known.get(&name).and_then(Value::as_object).cloned().unwrap_or_default();
        if let Value::Object(fields) = entry {
            merged.extend(fields)
        }
        known.insert(name, Value::Object(merged));
    }
    if !truthy(Some(&efforts)) {
        efforts = cache.remove("efforts").filter(Value::is_object).unwrap_or_else(|| json!({}));
    }
    let mut updated = json!({"catalog_synced":util::float(util::now()),"models":known,"efforts":efforts});
    // "fetched" is when a service last listed its models: the catalog does not stand in for that list.
    if let Some(fetched) = cache.get("fetched").filter(|v| truthy(Some(v))) {
        updated["fetched"] = fetched.clone();
    }
    util::write_json(&auth::home().join("models.json"), &updated).map_err(|e| e.to_string())?;
    Ok(count)
}

pub fn model_efforts(config: &Map<String, Value>, model: Option<&str>) -> Vec<&'static str> {
    let name = model.or_else(|| config.get("model").and_then(Value::as_str)).unwrap_or("");
    efforts_with_cache(config, name, &models_cache_arc())
}

pub(crate) fn efforts_with_cache(
    config: &Map<String, Value>,
    model: &str,
    cache: &Map<String, Value>,
) -> Vec<&'static str> {
    let route = config.get("gateway").and_then(Value::as_object).map(|gw| gateway_route(model, gw));
    crate::modelmetadata::offered(cache, route.as_ref().unwrap_or(config), model, cliproxy::active(config))
}

pub fn context_window(model: &str) -> Option<i64> {
    let cache = models_cache_arc();
    window_with(model, cache.get("models"))
}

fn window_with(model: &str, cache: Option<&Value>) -> Option<i64> {
    let bm = base_model(model);
    cache
        .and_then(|m| m[model]["context_window"].as_i64())
        .filter(|w| (1..=100_000_000).contains(w))
        .or_else(|| known_context_window(model))
        .or_else(|| known_context_window(&bm))
        .or_else(|| known_context_window(&bm.to_lowercase()))
        .or_else(|| crate::modelmetadata::bundled_context_window(model).map(|w| w as i64))
        .or_else(|| crate::modelmetadata::bundled_context_window(&bm).map(|w| w as i64))
}

pub fn model_metadata(model: &str, known: Option<&Value>) -> Map<String, Value> {
    let mut metadata = crate::modelmetadata::lookup(model);
    if metadata.is_empty() {
        metadata = crate::modelmetadata::lookup(&base_model(model))
    }
    let cache = known.is_none().then(models_cache_arc);
    let known = known.or_else(|| cache.as_ref()?.get("models"));
    if let Some(entry) = known.and_then(|m| m.get(model)) {
        metadata.extend(crate::modelmetadata::clean(entry))
    }
    if let Some(window) = window_with(model, known) {
        metadata.insert("context_window".into(), json!(window));
    }
    crate::modelmetadata::clean(&Value::Object(metadata))
}

/// Only explicitly configured per-model options override connection defaults.
pub fn model_changes(config: &Map<String, Value>, model: &str) -> Map<String, Value> {
    model_changes_with_cache(config, model, &models_cache_arc())
}

fn model_changes_with_cache(
    config: &Map<String, Value>,
    model: &str,
    cache: &Map<String, Value>,
) -> Map<String, Value> {
    let options = config.get("model_options").and_then(Value::as_object).filter(|o| !o.is_empty());
    let defaults = config.get("model_defaults").and_then(Value::as_object).cloned().unwrap_or_default();
    let mut changed = Map::new();
    // Copilot auto is a router, not the unrelated model named "auto" in a shared catalog.
    let routed = model == "auto" && config.get("provider").and_then(Value::as_str) == Some(providers::COPILOT);
    let known = || if routed { None } else { window_with(model, cache.get("models")) };
    match options {
        None => {
            let window = defaults.get("context_window").filter(|w| truthy(Some(w))).cloned();
            changed.insert("context_window".into(), window.unwrap_or_else(|| json!(known())));
        }
        Some(options) => {
            for k in ["context_window", "max_output_tokens", "image_max_bytes", "request_extra", "service_tier"] {
                changed.insert(k.into(), defaults.get(k).cloned().unwrap_or(Value::Null));
            }
            changed.insert(
                "reasoning_effort".into(),
                defaults.get("reasoning_effort").cloned().unwrap_or_else(|| Value::String("high".into())),
            );
            if let Some(Value::Object(o)) = options.get(model) {
                for (k, v) in o {
                    if !v.is_null() {
                        changed.insert(k.clone(), v.clone());
                    }
                }
            }
            if !truthy(changed.get("context_window")) {
                changed.insert("context_window".into(), json!(known()));
            }
        }
    }
    let mut effective = config.clone();
    effective.extend(changed.clone());
    let effort = effective.get("reasoning_effort").unwrap_or(&Value::Null);
    // A deliberate model switch can refit the effort. Reopening the same configuration must not silently downgrade
    // Persistent if the connection no longer supports it.
    if effort == crate::modelmetadata::PERSISTENT && config.get("model").and_then(Value::as_str) == Some(model) {
        return changed;
    }
    let fitted = crate::modelmetadata::fit_effort(effort, &efforts_with_cache(&effective, model, cache));
    if &fitted != effort {
        changed.insert("reasoning_effort".into(), fitted);
    }
    changed
}

/// What `--provider <service>` uses: the connection saved for the service, the active one or else the latest, with the
/// region, resource and sign-in it was set up with; without one, the service's preset.
pub(crate) fn one_off_settings(svc: &Service, settings: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let of_service = |cfg: &Map<String, Value>| {
        let (name, base, _, _, gateway) = identity(cfg);
        !truthy(Some(&gateway)) && service_of(&name, &base).is_some_and(|s| s.name == svc.name)
    };
    let saved = |id: &str| settings.get("connections")?.get(id)?.get("config")?.as_object();
    let active = settings.get("active_connection").and_then(Value::as_str).and_then(saved);
    let all = settings.get("connections").and_then(Value::as_object);
    let latest = || all?.values().rev().filter_map(|p| p.get("config")?.as_object()).find(|c| of_service(c));
    if let Some(found) = active.filter(|c| of_service(c)).or_else(latest) {
        let mut found = found.clone();
        found.remove("provider");
        return Ok(found);
    }
    service_settings(svc.name, &[], None)
        .map_err(|e| format!("{e} Set {} up first: `freehand login {}`.", svc.label, svc.name))
}

/// Whether *settings* reach another service of the catalog than *svc*. The two can speak the same API, and then only
/// the address tells them apart: neither may use the other's address, key or model.
pub(crate) fn reaches_another(settings: &Map<String, Value>, svc: &Service) -> bool {
    let (name, base, _, _, gateway) = identity(settings);
    !truthy(Some(&gateway)) && service_of(&name, &base).is_some_and(|s| s.name != svc.name)
}

/// The config.json a session started in *cwd* now would get: the settings, the gateway's route, the overrides.
pub fn new_config(cwd: &Path, interactive: bool, overrides: &Map<String, Value>) -> Map<String, Value> {
    config_from_settings(cwd, interactive, overrides, &load_settings_arc())
}

pub(crate) fn config_from_settings(
    cwd: &Path,
    interactive: bool,
    overrides: &Map<String, Value>,
    settings: &Map<String, Value>,
) -> Map<String, Value> {
    // Resolve a one-shot service against its own saved profile, never the active connection's key or gateway.
    let preset = overrides.get("provider").and_then(Value::as_str).and_then(|id| {
        if let Some(p) = OAuth::from_id(id) {
            return Some((p.provider(), oauth_settings(p)));
        }
        let svc = one_off(id)?;
        Some((svc.provider, one_off_settings(svc, settings).ok()?))
    });
    if let Some((provider, mut profile)) = preset {
        profile.insert("provider".into(), json!(provider));
        let mut settings = settings.clone();
        if let Some(id) = matching_profile(&settings, &profile) {
            activate(&mut settings, &id);
        } else {
            for key in connection_settings() {
                settings.remove(key);
            }
            settings.remove("active_connection");
            settings.extend(profile.clone());
        }
        let mut overrides = overrides.clone();
        overrides.remove("provider");
        // A preset's credential is valid only on its own service, even with extra command-line flags.
        for key in ["api_base", "api_key_env", "auth", "auth_source", "gateway"] {
            if let Some(value) = profile.get(key) {
                overrides.insert(key.into(), value.clone());
            }
        }
        if !truthy(settings.get("model")) {
            if let Some(model) = profile.get("model") {
                settings.insert("model".into(), model.clone());
            }
        }
        return config_from_settings(cwd, interactive, &overrides, &settings);
    }
    let explicit = overrides.get("gateway");
    let mut gw = explicit
        .or_else(|| settings.get("gateway"))
        .and_then(Value::as_object)
        .filter(|g| truthy(g.get("api_base")))
        .cloned();
    if truthy(overrides.get("provider")) {
        gw = None;
    }
    let route = gw.as_ref().map(|g| {
        let model = overrides
            .get("model")
            .or_else(|| settings.get("model"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_MODEL)
            .to_string();
        let mut r = Map::new();
        r.insert("model".into(), json!(model));
        r.extend(gateway_route(&model, g));
        r
    });
    let pick = |m: Option<&Map<String, Value>>, k: &str| {
        m.and_then(|m| m.get(k)).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
    };
    let name = pick(route.as_ref(), "provider")
        .or_else(|| pick(Some(overrides), "provider"))
        .or_else(|| pick(Some(settings), "provider"))
        .unwrap_or_else(|| RESPONSES.to_string());
    let default_base = providers::defaults(&name).0;
    let mut config = Map::new();
    config.insert("provider".into(), json!(name));
    config.insert("model".into(), default_model(&name));
    config.insert("reasoning_effort".into(), Value::String("high".into()));
    config.insert("workdir".into(), json!(cwd.to_string_lossy()));
    config.insert("auth".into(), json!("auto"));
    config.insert("api_key_env".into(), Value::Null);
    config.insert("retry_budget_s".into(), Value::Null);
    if !default_base.is_empty() {
        config.insert("api_base".into(), json!(default_base));
    }
    // A one-off gateway must not inherit another connection's request payload, limits or deployment options.
    let same = explicit.is_none()
        && (route.is_some() || pick(Some(settings), "provider").unwrap_or_else(|| RESPONSES.into()) == name);
    for (k, v) in settings {
        if explicit.is_some() && k == "reasoning_effort" {
            continue;
        }
        if USER_SETTINGS.contains(&k.as_str()) && (same || !PROVIDER_SETTINGS.contains(&k.as_str())) {
            config.insert(k.clone(), v.clone());
        }
    }
    if let Some(r) = &route {
        config.extend(r.clone());
    }
    if interactive {
        config.insert("max_turns".into(), Value::Null); // no turn cap: the person can interrupt any time
        config.insert("reasoning_summary".into(), json!("auto"));
        config.entry("progress_updates").or_insert(json!(true));
    }
    config.insert("gateway".into(), gw.map(Value::Object).unwrap_or(Value::Null));
    config.insert(
        "connection_id".into(),
        settings.get("active_connection").filter(|v| truthy(Some(v))).cloned().unwrap_or(json!("current")),
    );
    let mut defaults = Map::new();
    for k in
        ["reasoning_effort", "context_window", "max_output_tokens", "image_max_bytes", "request_extra", "service_tier"]
    {
        defaults.insert(k.into(), overrides.get(k).or_else(|| config.get(k)).cloned().unwrap_or(Value::Null));
    }
    config.insert("model_defaults".into(), Value::Object(defaults));
    let cache = models_cache_arc();
    let model = pick(Some(overrides), "model").or_else(|| pick(Some(&config), "model")).unwrap_or_default();
    let changes = model_changes_with_cache(&config, &model, &cache);
    config.extend(changes);
    config.extend(overrides.clone());
    if !config.contains_key("context_window") {
        let w = pick(Some(&config), "model").and_then(|m| window_with(&m, cache.get("models")));
        config.insert("context_window".into(), json!(w));
    }
    let effort = config.get("reasoning_effort").unwrap_or(&Value::Null);
    let eff_model = config.get("model").and_then(Value::as_str).unwrap_or("");
    let fitted = crate::modelmetadata::fit_effort(effort, &efforts_with_cache(&config, eff_model, &cache));
    config.insert("reasoning_effort".into(), fitted);
    // A key named on the command line is the one meant, not the sign-in the settings use.
    if truthy(overrides.get("api_key_env"))
        && !truthy(overrides.get("auth"))
        && pick(Some(&config), "auth").is_some_and(|m| Method::external(&m).is_some())
    {
        config.insert("auth".into(), json!("api_key"));
    }
    if pick(Some(&config), "auth").and_then(|m| Method::external(&m)).is_none() {
        config.remove("auth_source"); // it belongs to the sign-in that an option or a gateway replaced
    }
    // Last, once the address is settled: the provider's own key only goes to the provider's own address.
    let name = pick(Some(&config), "provider").unwrap_or_else(|| RESPONSES.to_string());
    let env = providers::key_env(&config, &name);
    config.insert("api_key_env".into(), json!(env));
    config
}

/// A new session directory. *cwd* None: a workspace of its own under Freehand's home.
pub fn create(
    cwd: Option<&Path>,
    interactive: bool,
    overrides: &Map<String, Value>,
    project: bool,
) -> std::io::Result<PathBuf> {
    create_for(cwd, interactive, overrides, project, false, None)
}

pub(crate) fn create_for(
    cwd: Option<&Path>,
    interactive: bool,
    overrides: &Map<String, Value>,
    project: bool,
    web: bool,
    worktree: Option<(&Path, &str, &str)>,
) -> std::io::Result<PathBuf> {
    create_with_settings(cwd, interactive, overrides, project, web, worktree, &load_settings())
}

pub(crate) fn create_with_settings(
    cwd: Option<&Path>,
    interactive: bool,
    overrides: &Map<String, Value>,
    mut project: bool,
    web: bool,
    worktree: Option<(&Path, &str, &str)>,
    settings: &Map<String, Value>,
) -> std::io::Result<PathBuf> {
    let sid = format!("{}-{}", util::strftime_local("%Y%m%d-%H%M%S"), uuid_hex(6));
    let d = sessions_dir().join(&sid);
    // A rejected route must not leave a partial session or an unused workspace behind.
    let workspace = auth::home().join("workspaces").join(&sid);
    let mut config = config_from_settings(cwd.unwrap_or(&workspace), interactive, overrides, settings);
    if let Some(gateway) = config.get("gateway") {
        validate_model_providers(gateway).map_err(std::io::Error::other)?;
    }
    std::fs::create_dir_all(&d)?;
    let cwd = match cwd {
        Some(c) => c.to_path_buf(),
        None => {
            project = false;
            std::fs::create_dir_all(&workspace)?;
            workspace.canonicalize()?
        }
    };
    let trusted_in = worktree.map(|(p, _, _)| p).unwrap_or(&cwd);
    let display = if web { DISPLAY_NOTE } else { "" };
    std::fs::write(
        d.join("prompt.md"),
        format!("{PROMPT}{display}{}", if interactive { INTERACTIVE_NOTE } else { "" }),
    )?;
    // Decided once, when the session starts: a folder the person has not said they trust keeps its AGENTS.md and
    // project skills out of the context.
    if !config.contains_key("project_instructions") {
        config.insert("project_instructions".into(), json!(project && trust(trusted_in) == Some(true)));
    }
    if !project {
        config.insert("workdir".into(), json!(cwd.to_string_lossy()));
        config.insert("project_instructions".into(), json!(false));
    }
    util::write_json_ascii(&d.join("config.json"), &Value::Object(config))?;
    let mut info = json!({"id": sid, "cwd": cwd.to_string_lossy(),
        "project": if project { json!(cwd.to_string_lossy()) } else { Value::Null },
                      "created": util::strftime_local("%Y-%m-%dT%H:%M:%S%z"), "interactive": interactive});
    if let Some((path, branch, base)) = worktree {
        info["project"] = json!(path);
        info["worktree"] = json!({"branch":branch,"base":base});
    }
    util::write_json_ascii(&d.join("session.json"), &info)?;
    Ok(d)
}

/// A session as lists show it.
#[derive(Debug, Clone)]
pub struct Info {
    pub data: Map<String, Value>,
    pub meta: Map<String, Value>,
    pub path: PathBuf,
    pub turns: i64,
    pub updated: f64,
    pub asked: f64,
    pub has_messages: bool,
    pub title: String,
}

impl Info {
    pub fn id(&self) -> String {
        self.data
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| self.path.file_name().unwrap().to_string_lossy().into_owned())
    }
    pub fn cwd(&self) -> Option<String> {
        self.data.get("cwd").and_then(Value::as_str).map(str::to_string)
    }
    pub fn interactive(&self) -> bool {
        self.data.get("interactive").map(|v| truthy(Some(v))).unwrap_or(true)
    }
    /// The selected folder, not the working directory; older sessions were always started in a project.
    pub fn project(&self) -> Option<String> {
        match self.data.get("project") {
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => None,
            None => self.cwd(),
        }
    }
}

fn mtime(p: &Path) -> f64 {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn mtime_of(meta: &std::fs::Metadata) -> f64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn info_with_data(d: &Path, data: Map<String, Value>, session_mtime: Option<f64>, meta_mtime: Option<f64>) -> Info {
    let meta_path = d.join(".state").join("meta.json");
    let meta = util::read_json(&meta_path)
        .ok()
        .and_then(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .unwrap_or_default();
    let updated = if meta.is_empty() {
        session_mtime.unwrap_or_else(|| mtime(&d.join("session.json")))
    } else {
        meta_mtime.unwrap_or_else(|| mtime(&meta_path))
    };
    let (asked, has_messages) = messages_summary(&d.join("messages.json"));
    let title = data
        .get("title")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| first_user_text(d));
    Info {
        turns: meta.get("turn").and_then(Value::as_i64).unwrap_or(0),
        asked: if asked != 0.0 { asked } else { updated },
        updated,
        has_messages,
        title,
        data,
        meta,
        path: d.to_path_buf(),
    }
}

fn parse_tail_time(tail: &[u8]) -> Option<f64> {
    let s = std::str::from_utf8(tail).ok()?.trim_end();
    let before_bracket = s.strip_suffix(']')?.trim_end();
    let before_brace = before_bracket.strip_suffix('}')?.trim_end();
    let key_idx = before_brace.rfind("\"time\"")?;
    let after_key = before_brace[key_idx + 6..].trim_start().strip_prefix(':')?.trim();
    if after_key.is_empty()
        || !after_key.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'+' | b'e' | b'E'))
    {
        return None;
    }
    after_key.parse::<f64>().ok().filter(|n| n.is_finite())
}

fn messages_summary(path: &Path) -> (f64, bool) {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut file) = std::fs::File::open(path) else {
        return (0.0, false);
    };
    let Ok(meta) = file.metadata() else {
        return (0.0, false);
    };
    let len = meta.len();
    if len <= 3 {
        return (0.0, false);
    }
    let tail_len = (len as usize).min(4096);
    let mut tail = vec![0u8; tail_len];
    let seek_ok = if len > 4096 { file.seek(SeekFrom::Start(len - 4096)).is_ok() } else { true };
    if seek_ok && file.read_exact(&mut tail).is_ok() {
        if let Some(t) = parse_tail_time(&tail) {
            return (t, true);
        }
        if len <= 4096 {
            let Ok(Value::Array(r)) = serde_json::from_slice::<Value>(&tail) else {
                return (0.0, false);
            };
            return if r.is_empty() {
                (0.0, false)
            } else {
                (r.last().and_then(|x| x.get("time")).and_then(Value::as_f64).unwrap_or(0.0), true)
            };
        }
    }
    if file.seek(SeekFrom::Start(0)).is_err() {
        return (0.0, false);
    }
    let mut bytes = Vec::with_capacity(len.min(16 * 1024 * 1024) as usize);
    if file.read_to_end(&mut bytes).is_err() {
        return (0.0, false);
    }
    let Ok(Value::Array(r)) = serde_json::from_slice::<Value>(&bytes) else {
        return (0.0, false);
    };
    if r.is_empty() {
        (0.0, false)
    } else {
        (r.last().and_then(|x| x.get("time")).and_then(Value::as_f64).unwrap_or(0.0), true)
    }
}

struct CachedInfo {
    session: util::FileStamp,
    meta: Option<util::FileStamp>,
    messages: Option<util::FileStamp>,
    transcript: Option<Option<util::FileStamp>>,
    info: Arc<Info>,
}

struct CachedHeader {
    stamp: util::FileStamp,
    cwd: Option<String>,
    interactive: bool,
}

fn info_cache() -> &'static Mutex<HashMap<PathBuf, CachedInfo>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedInfo>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn header_cache() -> &'static Mutex<HashMap<PathBuf, CachedHeader>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedHeader>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn info_arc(d: &Path) -> Option<Arc<Info>> {
    filtered_info_arc(d, false)
}

fn filtered_info_arc(d: &Path, interactive_only: bool) -> Option<Arc<Info>> {
    let session_path = d.join("session.json");
    let session_meta = std::fs::metadata(&session_path).ok();
    let session_stamp = session_meta.as_ref().and_then(util::FileStamp::of);
    let meta_path = d.join(".state").join("meta.json");
    let meta_meta = std::fs::metadata(&meta_path).ok();
    let meta_stamp = meta_meta.as_ref().and_then(util::FileStamp::of);
    let msg_stamp = util::FileStamp::path(&d.join("messages.json"));
    if let Some(s_st) = session_stamp {
        if let Ok(guard) = info_cache().lock() {
            if let Some(entry) = guard.get(d) {
                if entry.session == s_st && entry.meta == meta_stamp && entry.messages == msg_stamp {
                    let transcript_ok = match entry.transcript {
                        None => true,
                        Some(t_st) => util::FileStamp::path(&d.join("transcript.json")) == t_st,
                    };
                    if transcript_ok {
                        return (!interactive_only || entry.info.interactive()).then(|| Arc::clone(&entry.info));
                    }
                }
            }
        }
    }
    let Value::Object(data) = util::read_json(&session_path).ok()? else {
        return None;
    };
    // A script may have a large untitled transcript. Skip it before extracting the title for Activity.
    if interactive_only && data.get("interactive") == Some(&Value::Bool(false)) {
        return None;
    }
    let has_explicit_title = data.get("title").and_then(Value::as_str).is_some_and(|t| !t.is_empty());
    let transcript = (!has_explicit_title).then(|| util::FileStamp::path(&d.join("transcript.json")));
    let cwd = data.get("cwd").and_then(Value::as_str).map(str::to_owned);
    let interactive = data.get("interactive").and_then(Value::as_bool).unwrap_or(true);
    let info = Arc::new(info_with_data(d, data, session_meta.as_ref().map(mtime_of), meta_meta.as_ref().map(mtime_of)));
    if let Some(s_st) = session_stamp {
        if let Ok(mut guard) = header_cache().lock() {
            if guard.len() >= 4096 {
                guard.clear();
            }
            guard.insert(d.to_path_buf(), CachedHeader { stamp: s_st, cwd, interactive });
        }
        if let Ok(mut guard) = info_cache().lock() {
            if guard.len() >= 4096 {
                guard.clear();
            }
            guard.insert(
                d.to_path_buf(),
                CachedInfo {
                    session: s_st,
                    meta: meta_stamp,
                    messages: msg_stamp,
                    transcript,
                    info: Arc::clone(&info),
                },
            );
        }
    }
    Some(info)
}

pub fn info(d: &Path) -> Option<Info> {
    info_arc(d).map(|i| (*i).clone())
}

/// transcript.json whether wrapped in {"items": [...]} or edited as a bare list.
pub fn transcript_items(d: &Path) -> Vec<Value> {
    let Ok(data) = util::read_json(&d.join("transcript.json")) else { return vec![] };
    let items = match data {
        Value::Object(mut m) => m.remove("items").unwrap_or(Value::Null),
        other => other,
    };
    match items {
        Value::Array(a) => a.into_iter().filter(Value::is_object).collect(),
        _ => vec![],
    }
}

fn user_text_from_item(it: &Value) -> Option<String> {
    if it.get("role").and_then(Value::as_str) != Some("user") {
        return None;
    }
    let text = match it.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a.iter().filter_map(|c| c.get("text").and_then(Value::as_str)).collect(),
        _ => String::new(),
    };
    let text = text.rsplit("</context>").next().unwrap_or("").trim();
    Some(if text.is_empty() { String::new() } else { clip_title(util::splitlines(text).next().unwrap_or(""), 80) })
}

/// Extract the first user item from a large `transcript.json` without parsing the whole file.
/// Returns `None` if the prefix cannot be cleanly sliced so callers fall back to `transcript_items`.
fn first_user_from_prefix(buf: &[u8]) -> Option<Option<String>> {
    let mut i = 0usize;
    let skip_ws = |b: &[u8], mut p: usize| -> usize {
        while p < b.len() && matches!(b[p], b' ' | b'\n' | b'\r' | b'\t') {
            p += 1;
        }
        p
    };
    i = skip_ws(buf, i);
    if i >= buf.len() {
        return None;
    }
    // Advance to the `[` opening the items array (either bare `[` or `{"items": [`).
    if buf[i] == b'{' {
        let needle = b"\"items\"";
        let pos = buf[i..].windows(needle.len()).position(|w| w == needle)?;
        i += pos + needle.len();
        i = skip_ws(buf, i);
        if buf.get(i) != Some(&b':') {
            return None;
        }
        i = skip_ws(buf, i + 1);
    }
    if buf.get(i) != Some(&b'[') {
        return None;
    }
    i += 1;
    loop {
        i = skip_ws(buf, i);
        match buf.get(i) {
            Some(b']') => return Some(Some(String::new())),
            Some(b',') => {
                i += 1;
                continue;
            }
            Some(b'{') => {
                let start = i;
                let mut depth = 0usize;
                let mut in_str = false;
                let mut esc = false;
                while i < buf.len() {
                    let c = buf[i];
                    if in_str {
                        if esc {
                            esc = false;
                        } else if c == b'\\' {
                            esc = true;
                        } else if c == b'"' {
                            in_str = false;
                        }
                    } else if c == b'"' {
                        in_str = true;
                    } else if c == b'{' {
                        depth += 1;
                    } else if c == b'}' {
                        depth -= 1;
                        if depth == 0 {
                            let val: Value = serde_json::from_slice(&buf[start..=i]).ok()?;
                            if let Some(found) = user_text_from_item(&val) {
                                return Some(Some(found));
                            }
                            i += 1;
                            break;
                        }
                    }
                    i += 1;
                }
                if depth != 0 {
                    return None;
                }
            }
            _ => return None,
        }
    }
}

/// The person's first words in the session, without the context block that precedes them.
pub fn first_user_text(d: &Path) -> String {
    let path = d.join("transcript.json");
    if let Ok(f) = std::fs::File::open(&path) {
        use std::io::Read;
        let cap = f.metadata().map(|m| (m.len() as usize).min(128 * 1024)).unwrap_or(4096);
        let mut buf = Vec::with_capacity(cap);
        if f.take(128 * 1024).read_to_end(&mut buf).is_ok() {
            if let Some(Some(text)) = first_user_from_prefix(&buf) {
                return text;
            }
        }
    }
    for it in transcript_items(d) {
        if let Some(text) = user_text_from_item(&it) {
            return text;
        }
    }
    String::new()
}

/// A first line too long to be a title, ended at a word with an ellipsis.
pub fn clip_title(line: &str, limit: usize) -> String {
    if line.len() <= limit {
        return line.to_string();
    }
    let Some((cut_at, _)) = line.char_indices().nth(limit - 1) else {
        return line.to_string();
    };
    if line.char_indices().nth(limit).is_none() {
        return line.to_string();
    }
    let mut cut = line[..cut_at].to_string();
    if let Some(space) = cut.rfind(' ') {
        if cut[..space].chars().count() > limit / 2 {
            cut.truncate(space);
        }
    }
    format!("{}…", cut.trim_end_matches([' ', ',', ';', ':', '-']))
}

fn is_dir_entry(entry: &std::fs::DirEntry) -> bool {
    match entry.file_type() {
        Ok(ft) if ft.is_dir() => true,
        Ok(ft) if ft.is_symlink() => entry.path().is_dir(),
        Ok(_) => false,
        Err(_) => entry.path().is_dir(),
    }
}

fn session_dirs() -> Vec<PathBuf> {
    std::fs::read_dir(sessions_dir())
        .map(|rd| rd.filter_map(Result::ok).filter(is_dir_entry).map(|e| e.path()).collect())
        .unwrap_or_default()
}

/// Look at locks even before the first turn has written messages.json. A worktree can have a project
/// folder that differs from its actual working directory.
pub(crate) fn working_in(work: &Path, except: Option<&Path>) -> bool {
    let work = work.canonicalize().unwrap_or_else(|_| work.to_owned());
    session_dirs().into_iter().any(|dir| {
        if Some(dir.as_path()) == except || !util::FileLock::held(&dir.join(".state/session.lock")) {
            return false;
        }
        let cfg = util::read_json(&dir.join("config.json")).unwrap_or_default();
        let folder = cfg["workdir"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| info(&dir).and_then(|i| i.cwd()));
        folder.is_some_and(|p| Path::new(&p).canonicalize().unwrap_or_else(|_| p.into()) == work)
    })
}

/// Every session the person has sent a message in, or that has run a model call; the one written to last first.
pub(crate) fn all_sessions_arc() -> Vec<Arc<Info>> {
    listed_sessions_arc(false)
}

pub(crate) fn listed_sessions_arc(interactive_only: bool) -> Vec<Arc<Info>> {
    let dirs = session_dirs();
    let mut found: Vec<Arc<Info>> = Vec::with_capacity(dirs.len());
    let mut misses: Vec<PathBuf> = Vec::new();
    {
        let guard = info_cache().lock().unwrap_or_else(|e| e.into_inner());
        for d in dirs {
            let s_st = util::FileStamp::path(&d.join("session.json"));
            let m_st = util::FileStamp::path(&d.join(".state").join("meta.json"));
            let msg_st = util::FileStamp::path(&d.join("messages.json"));
            if let Some(s_st) = s_st {
                if let Some(entry) = guard.get(&d) {
                    if entry.session == s_st && entry.meta == m_st && entry.messages == msg_st {
                        let tr_ok = match entry.transcript {
                            None => true,
                            Some(t_st) => util::FileStamp::path(&d.join("transcript.json")) == t_st,
                        };
                        if tr_ok {
                            if (!interactive_only || entry.info.interactive())
                                && (entry.info.turns != 0 || entry.info.has_messages)
                            {
                                found.push(Arc::clone(&entry.info));
                            }
                            continue;
                        }
                    }
                }
            }
            misses.push(d);
        }
    }
    for d in misses {
        if let Some(info) = filtered_info_arc(&d, interactive_only) {
            if info.turns != 0 || info.has_messages {
                found.push(info);
            }
        }
    }
    found.sort_by(|a, b| b.asked.partial_cmp(&a.asked).unwrap_or(std::cmp::Ordering::Equal));
    found
}

pub fn all_sessions() -> Vec<Info> {
    all_sessions_arc().into_iter().map(|i| (*i).clone()).collect()
}

pub(crate) fn has_other_session(except: &Path) -> bool {
    session_dirs().iter().any(|d| d != except && info_arc(d).is_some_and(|s| s.turns != 0 || s.has_messages))
}

pub fn find(prefix: &str) -> Option<PathBuf> {
    let rd = std::fs::read_dir(sessions_dir()).ok()?;
    let mut found: Option<PathBuf> = None;
    for entry in rd.filter_map(Result::ok) {
        if !entry.file_name().to_string_lossy().starts_with(prefix) || !is_dir_entry(&entry) {
            continue;
        }
        if found.is_some() {
            return None;
        }
        found = Some(entry.path());
    }
    found
}

/// Sessions started in *cwd* (the interactive ones, unless told otherwise), most recently used first.
pub fn for_cwd(cwd: &Path, interactive_only: bool) -> Vec<Info> {
    let want = cwd.to_string_lossy();
    let dirs = session_dirs();
    let mut candidates = Vec::new();
    let mut misses = Vec::new();
    {
        let hguard = header_cache().lock().unwrap_or_else(|e| e.into_inner());
        for d in dirs {
            let sp = d.join("session.json");
            let st = util::FileStamp::path(&sp);
            if let Some(st) = st {
                if let Some(h) = hguard.get(&d).filter(|h| h.stamp == st) {
                    if h.cwd.as_deref() == Some(want.as_ref()) && (!interactive_only || h.interactive) {
                        candidates.push(d);
                    }
                    continue;
                }
                misses.push((d, sp, Some(st)));
            } else if sp.is_file() {
                // Coarse-timestamp filesystems return `None`; read uncached rather than dropping the session.
                misses.push((d, sp, None));
            }
        }
    }
    for (d, sp, st) in misses {
        let Ok(Value::Object(data)) = util::read_json(&sp) else { continue };
        let cwd_val = data.get("cwd").and_then(Value::as_str).map(str::to_owned);
        let interactive = data.get("interactive").and_then(Value::as_bool).unwrap_or(true);
        let matches = cwd_val.as_deref() == Some(want.as_ref()) && (!interactive_only || interactive);
        if let Some(st) = st {
            if let Ok(mut hguard) = header_cache().lock() {
                if hguard.len() >= 4096 {
                    hguard.clear();
                }
                hguard.insert(d.clone(), CachedHeader { stamp: st, cwd: cwd_val, interactive });
            }
        }
        if matches {
            candidates.push(d);
        }
    }
    let mut found: Vec<Info> = candidates
        .iter()
        .filter_map(|d| info_arc(d))
        .filter(|s| s.turns != 0 || s.has_messages)
        .map(|s| (*s).clone())
        .collect();
    found.sort_by(|a, b| b.asked.partial_cmp(&a.asked).unwrap_or(std::cmp::Ordering::Equal));
    found
}

fn copy_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &to)?;
        } else if entry.file_type()?.is_file() {
            std::fs::copy(entry.path(), to)?;
        }
    }
    Ok(())
}

/// A new session in *d*'s folder holding its conversation, titled "… (branch)". *d* is left as it is.
pub fn fork(d: &Path) -> Result<PathBuf, String> {
    fork_at(d, transcript_items(d), None, None)
}

/// Fork at a message boundary. Keep the original journal and mark the cut so timeline and transcript agree.
pub fn fork_at(
    d: &Path,
    items: Vec<Value>,
    messages: Option<&[Value]>,
    rewind_users: Option<usize>,
) -> Result<PathBuf, String> {
    let src = info(d).ok_or_else(|| format!("{} is not a session", d.display()))?;
    let cwd = src.cwd().map(PathBuf::from).unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let new = create(Some(&cwd), src.interactive(), &Map::new(), src.project().is_some()).map_err(|e| e.to_string())?;
    let io = |e: std::io::Error| e.to_string();
    let mut meta = src.meta.clone();
    let ordinary = |name: &str| d.join(name).symlink_metadata().ok();
    let log = ordinary("log").is_some_and(|m| m.is_dir());
    std::fs::create_dir_all(new.join("log")).map_err(io)?;
    crate::snapshots::settle(&d.join("snapshots.json"));
    for name in ["config.json", "prompt.md", "snapshots.json"] {
        if ordinary(name).is_some_and(|m| m.is_file()) {
            std::fs::copy(d.join(name), new.join(name)).map_err(io)?;
        }
    }
    if log && ordinary("log/journal.jsonl").is_some_and(|m| m.is_file()) {
        // Whole lines only: a line without its end is one another process is still writing, and the next record
        // written here would be joined onto it.
        let journal = std::fs::read(d.join("log/journal.jsonl")).map_err(io)?;
        let end = journal.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        util::write_atomic(&new.join("log/journal.jsonl"), &journal[..end]).map_err(io)?;
    }
    // The journal names the old paths. Replay uses the basename inside the branch's own output directory.
    for name in ["images", crate::runtime::imagefiles::DIRECTORY, "snapshots.git", "log/outputs"] {
        if (log || !name.starts_with("log/")) && ordinary(name).is_some_and(|m| m.is_dir()) {
            copy_dir(&d.join(name), &new.join(name)).map_err(io)?;
        }
    }
    if let Some(users) = rewind_users {
        let turn = meta.get("turn").and_then(Value::as_i64).unwrap_or_default();
        let event = json!({"ts":util::float(util::round(util::now(),3)),"turn":turn,"kind":"rewind","users":users});
        util::append_line(&new.join("log/journal.jsonl"), &pyjson::to_string(&event, pyjson::UNICODE)).map_err(io)?;
    }
    let messages = messages.map(|entries| Value::Array(entries.to_vec())).unwrap_or_else(|| {
        ordinary("messages.json")
            .filter(|m| m.is_file())
            .and_then(|_| util::read_json(&d.join("messages.json")).ok())
            .unwrap_or(json!([]))
    });
    util::write_json(&new.join("messages.json"), &messages).map_err(io)?;
    std::fs::create_dir_all(new.join(".state")).map_err(io)?;
    meta.insert("status".into(), json!("idle"));
    meta.insert("finish_summary".into(), Value::Null);
    util::write_json(&new.join(".state/meta.json"), &Value::Object(meta)).map_err(io)?;
    let mut copy = Agent::new(&new).map_err(io)?; // writes the transcript with its hash and last good copy
    copy.log_to_stderr = false;
    copy.start()?;
    copy.items = items;
    copy.save_transcript(true).map_err(io)?;
    copy.save_meta();
    let title = if src.title.is_empty() { "Untitled".to_string() } else { src.title.clone() };
    let title = if title.ends_with("(branch)") { title } else { format!("{title} (branch)") };
    set_title(&new, &title).map_err(io)?;
    Ok(new)
}

/// Take a session out of every list by moving it to trash/ under Freehand's home: not deleted, so a mistake can be
/// undone by moving it back. Refused while a turn runs in it elsewhere.
pub fn trash(d: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(d.join(".state")).map_err(|e| e.to_string())?;
    let _lock = FileLock::try_exclusive(&d.join(".state/session.lock"))
        .map_err(|e| e.to_string())?
        .ok_or("the model is working in that session in another Freehand; stop it there first")?;
    // A text reply can end before its checkpoint is saved.
    crate::snapshots::settle(&d.join("snapshots.json"));
    let _checkpoint = FileLock::try_exclusive(&d.join(".state/checkpoint.lock"))
        .map_err(|e| e.to_string())?
        .ok_or("A file checkpoint or deletion is in progress. Try again shortly.")?;
    let name = d.file_name().unwrap().to_string_lossy().into_owned();
    let _metadata = FileLock::directory(d).map_err(|e| e.to_string())?;
    let mut target = auth::home().join("trash").join(&name);
    std::fs::create_dir_all(target.parent().unwrap()).map_err(|e| e.to_string())?;
    if target.exists() {
        target = target.with_file_name(format!("{name}-{}", util::now() as i64));
    }
    std::fs::write(d.join(TRASHED_AT), b"").map_err(|e| e.to_string())?;
    std::fs::rename(d, &target).map_err(|e| e.to_string())?;
    Ok(target)
}

pub fn set_title(d: &Path, title: &str) -> std::io::Result<()> {
    write_title(d, title, false).map(|_| ())
}

pub(crate) fn name_if_untitled(d: &Path, title: &str) -> std::io::Result<bool> {
    write_title(d, title, true)
}

fn write_title(d: &Path, title: &str, automatic: bool) -> std::io::Result<bool> {
    let _metadata = FileLock::directory(d)?;
    let path = d.join("session.json");
    let mut data = util::read_json(&path)?;
    if automatic && truthy(data.get("title")) {
        return Ok(false);
    }
    data["title"] = json!(title);
    let wrote = util::write_json(&path, &data).map(|_| true);
    if wrote.as_ref().is_ok_and(|wrote| *wrote) {
        crate::herdr::refresh_title(d);
    }
    wrote
}

pub fn clean_title(reply: &str) -> String {
    static LABEL: OnceLock<Regex> = OnceLock::new();
    let label = LABEL.get_or_init(|| Regex::new(r"(?i)^(title|标题)\s*[:：]\s*").unwrap());
    let mut line = util::splitlines(reply.trim()).find(|x| !x.trim().is_empty()).unwrap_or("").to_string();
    let wrap: &[char] = &['*', '_', '`', '"', '\'', '“', '”', '‘', '’', '「', '」', '『', '』'];
    for _ in 0..2 {
        line = line.trim().trim_start_matches('#').trim().trim_matches(wrap).trim().to_string();
        line = label.replace(&line, "").into_owned();
    }
    line.trim_end_matches(['.', '。', '!', '！']).trim().chars().take(80).collect()
}

/// A message as the person wrote it: without the project context put before the first one.
pub fn user_text(text: &str) -> String {
    let text =
        if text.starts_with("<context>") { text.split_once("</context>").map(|(_, r)| r).unwrap_or("") } else { text };
    text.trim().to_string()
}

fn python_num(v: Option<&Value>) -> String {
    match v {
        Some(Value::Number(n)) if n.is_f64() => pyjson::float_repr(n.as_f64().unwrap()),
        Some(Value::Number(n)) => n.to_string(),
        _ => "None".into(),
    }
}

/// Read bash output lines for Markdown export without loading huge multi-MB logs into memory.
fn read_export_output_lines(path: &Path, max_output_lines: usize) -> Vec<String> {
    let Ok(meta) = std::fs::metadata(path) else {
        return Vec::new();
    };
    if meta.len() <= 2 * 1024 * 1024 {
        let Ok(bytes) = std::fs::read(path) else {
            return Vec::new();
        };
        let text = String::from_utf8_lossy(&bytes);
        let body_text = text.split_once('\n').map(|(_, r)| r).unwrap_or(&text);
        let mut body: Vec<String> = util::splitlines(body_text.trim_end_matches('\n')).map(str::to_string).collect();
        if body.len() > max_output_lines {
            let half = max_output_lines / 2;
            let n = body.len();
            let mut cut = body[..half].to_vec();
            cut.push(format!("… {} lines …", n - max_output_lines));
            cut.extend(body[n - half..].iter().cloned());
            body = cut;
        }
        return body;
    }
    stream_export_output_lines(path, max_output_lines)
}

/// Stream a large bash output file with the same separator and trailing-LF rules as `util::splitlines()`.
fn stream_export_output_lines(path: &Path, max_output_lines: usize) -> Vec<String> {
    use std::collections::VecDeque;
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let mut raw_chunk = vec![0u8; 64 * 1024];
    let mut pending_bytes: Vec<u8> = Vec::new();
    let mut skipped_header = false;
    let mut header_buf: Vec<u8> = Vec::new();
    let mut line_buf = String::new();
    let mut pending_cr = false;
    let mut trailing_lf: usize = 0;
    let half = max_output_lines / 2;
    let mut head = Vec::with_capacity(half.min(1024));
    let mut tail: VecDeque<String> = VecDeque::with_capacity(half.min(1024) + 1);
    let mut total: usize = 0;
    let mut emit = |line: String| {
        total += 1;
        if head.len() < max_output_lines {
            head.push(line.clone());
        }
        if half > 0 {
            if tail.len() == half {
                tail.pop_front();
            }
            tail.push_back(line);
        }
    };
    let mut feed_str = |s: &str, eof: bool| {
        let mut bytes = s.as_bytes();
        let mut i = 0usize;
        if pending_cr {
            pending_cr = false;
            if bytes.first() == Some(&b'\n') {
                // `\r\n` split across chunk boundary: emit the line completed by `\r\n`.
                for _ in 0..trailing_lf {
                    emit(String::new());
                }
                trailing_lf = 0;
                emit(std::mem::take(&mut line_buf));
                i = 1;
            } else {
                // Bare `\r` at previous chunk end.
                for _ in 0..trailing_lf {
                    emit(String::new());
                }
                trailing_lf = 0;
                emit(std::mem::take(&mut line_buf));
            }
        }
        while i < bytes.len() {
            match bytes[i] {
                b'\n' => {
                    if line_buf.is_empty() {
                        trailing_lf += 1;
                    } else {
                        for _ in 0..trailing_lf {
                            emit(String::new());
                        }
                        trailing_lf = 0;
                        emit(std::mem::take(&mut line_buf));
                    }
                    i += 1;
                }
                0x0b | 0x0c | 0x1c..=0x1e => {
                    for _ in 0..trailing_lf {
                        emit(String::new());
                    }
                    trailing_lf = 0;
                    emit(std::mem::take(&mut line_buf));
                    i += 1;
                }
                b'\r' => {
                    if i + 1 < bytes.len() {
                        for _ in 0..trailing_lf {
                            emit(String::new());
                        }
                        trailing_lf = 0;
                        emit(std::mem::take(&mut line_buf));
                        i += if bytes[i + 1] == b'\n' { 2 } else { 1 };
                    } else if eof {
                        for _ in 0..trailing_lf {
                            emit(String::new());
                        }
                        trailing_lf = 0;
                        emit(std::mem::take(&mut line_buf));
                        i += 1;
                    } else {
                        pending_cr = true;
                        i += 1;
                    }
                }
                0xc2 if i + 1 < bytes.len() && bytes[i + 1] == 0x85 => {
                    for _ in 0..trailing_lf {
                        emit(String::new());
                    }
                    trailing_lf = 0;
                    emit(std::mem::take(&mut line_buf));
                    i += 2;
                }
                0xe2 if i + 2 < bytes.len()
                    && bytes[i + 1] == 0x80
                    && (bytes[i + 2] == 0xa8 || bytes[i + 2] == 0xa9) =>
                {
                    for _ in 0..trailing_lf {
                        emit(String::new());
                    }
                    trailing_lf = 0;
                    emit(std::mem::take(&mut line_buf));
                    i += 3;
                }
                _ => {
                    let start = i;
                    i += 1;
                    while i < bytes.len()
                        && !matches!(bytes[i], b'\n' | b'\r' | 0x0b | 0x0c | 0x1c..=0x1e | 0xc2 | 0xe2)
                    {
                        i += 1;
                    }
                    if trailing_lf > 0 {
                        for _ in 0..trailing_lf {
                            emit(String::new());
                        }
                        trailing_lf = 0;
                    }
                    line_buf.push_str(&s[start..i]);
                }
            }
        }
        bytes = &[];
        let _ = bytes;
        if eof && !line_buf.is_empty() {
            for _ in 0..trailing_lf {
                emit(String::new());
            }
            trailing_lf = 0;
            emit(std::mem::take(&mut line_buf));
        }
    };
    while let Ok(n) = file.read(&mut raw_chunk) {
        if n == 0 {
            if !skipped_header {
                let text = String::from_utf8_lossy(&header_buf);
                feed_str(&text, true);
            } else {
                let tail_str = String::from_utf8_lossy(&pending_bytes);
                feed_str(&tail_str, true);
            }
            break;
        }
        let slice = &raw_chunk[..n];
        let body_slice = if !skipped_header {
            if let Some(pos) = slice.iter().position(|&b| b == b'\n') {
                skipped_header = true;
                header_buf.clear();
                &slice[pos + 1..]
            } else {
                header_buf.extend_from_slice(slice);
                continue;
            }
        } else {
            slice
        };
        pending_bytes.extend_from_slice(body_slice);
        // Decode valid UTF-8 prefix, leaving any incomplete trailing codepoint (<=3 bytes) for next chunk.
        let mut consumed = 0usize;
        while consumed < pending_bytes.len() {
            match std::str::from_utf8(&pending_bytes[consumed..]) {
                Ok(valid) => {
                    feed_str(valid, false);
                    consumed = pending_bytes.len();
                }
                Err(e) => {
                    if e.valid_up_to() > 0 {
                        let valid = std::str::from_utf8(&pending_bytes[consumed..consumed + e.valid_up_to()]).unwrap();
                        feed_str(valid, false);
                        consumed += e.valid_up_to();
                    }
                    if let Some(err_len) = e.error_len() {
                        feed_str("\u{fffd}", false);
                        consumed += err_len;
                    } else {
                        break;
                    }
                }
            }
        }
        pending_bytes.drain(..consumed);
    }
    if total <= max_output_lines {
        return head;
    }
    let mut cut = head[..half].to_vec();
    cut.push(format!("… {} lines …", total - max_output_lines));
    cut.extend(tail);
    cut
}

/// The conversation after rewinds as Markdown: every message, command, output and context edit, including what the
/// model later removed from its own context.
pub fn export_markdown(d: &Path, max_output_lines: usize) -> String {
    let s = info(d);
    let meta = s.as_ref().map(|s| s.meta.clone()).unwrap_or_default();
    let cfg = util::read_json(&d.join("config.json")).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default();
    let name = d.file_name().unwrap().to_string_lossy().into_owned();
    let data = s.as_ref().map(|s| s.data.clone()).unwrap_or_default();
    let title = s.as_ref().map(|s| s.title.clone()).filter(|t| !t.is_empty()).unwrap_or_else(|| name.clone());
    let py = |v: Option<&Value>| match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => "None".into(),
        Some(other) => other.to_string(),
    };
    let mut out: Vec<String> = vec![
        format!("# {title}"),
        String::new(),
        format!(
            "Freehand session `{name}` · {} · {} {} · started {}",
            py(data.get("cwd")),
            cfg.get("provider").and_then(Value::as_str).unwrap_or("openai-responses"),
            py(cfg.get("model")),
            py(data.get("created"))
        ),
        String::new(),
    ];
    let fence = "````";
    let mut open_console = false;
    for ev in crate::export::active_events(d) {
        let kind = ev.get("kind").and_then(Value::as_str).unwrap_or("");
        if open_console && ["user", "assistant", "tool_call", "transcript_edit", "interrupt"].contains(&kind) {
            out.extend([fence.to_string(), String::new()]);
            open_console = false;
        }
        let text = ev.get("text").and_then(Value::as_str).unwrap_or("");
        match kind {
            "user" if !truthy(ev.get("context_only")) => {
                let q = if truthy(ev.get("queued")) { " (queued while the model worked)" } else { "" };
                out.extend([format!("## You{q}"), String::new(), user_text(text), String::new()]);
            }
            "user" => out.extend([
                "## You (shared)".into(),
                String::new(),
                format!("{fence}text"),
                text.to_string(),
                fence.into(),
                String::new(),
            ]),
            "assistant" if !text.is_empty() => {
                out.extend(["## Model".into(), String::new(), text.to_string(), String::new()])
            }
            "tool_call" => {
                let args: Value =
                    serde_json::from_str(ev.get("args").and_then(Value::as_str).unwrap_or("{}")).unwrap_or(json!({}));
                let tool = ev.get("tool").and_then(Value::as_str).unwrap_or("");
                if tool == "bash" {
                    out.extend([
                        format!("{fence}console"),
                        format!("$ {}", args.get("command").and_then(Value::as_str).unwrap_or("")),
                    ]);
                    open_console = true;
                } else if tool == "apply_patch" {
                    out.extend([
                        format!("{fence}diff"),
                        args.get("patch").and_then(Value::as_str).unwrap_or("").trim().to_string(),
                        fence.into(),
                        String::new(),
                    ]);
                } else if tool == "finish" {
                    out.extend([
                        format!("**Finished:** {}", args.get("summary").and_then(Value::as_str).unwrap_or("")),
                        String::new(),
                    ]);
                } else {
                    out.extend([format!("`{tool}` {}", pyjson::dumps(&args)), String::new()]);
                }
            }
            "tool_result" if ev.get("tool").and_then(Value::as_str) == Some("bash") => {
                if !open_console {
                    out.push(format!("{fence}console"));
                }
                let body = ev
                    .get("output")
                    .and_then(Value::as_str)
                    .map(|p| read_export_output_lines(Path::new(p), max_output_lines))
                    .unwrap_or_default();
                let status = if truthy(ev.get("killed")) {
                    "killed (timeout)".into()
                } else {
                    format!("exit {}", python_num(ev.get("exit_code")))
                };
                out.extend(body);
                out.extend([format!("[{status}, {}s]", python_num(ev.get("duration_s"))), fence.into(), String::new()]);
                open_console = false;
            }
            "transcript_edit" if ev.get("viewed").and_then(Value::as_array).map(|v| !v.is_empty()).unwrap_or(false) => {
                out.extend([
                    format!("> ◉ The model viewed {}", viewed_note(ev["viewed"].as_array().unwrap())),
                    String::new(),
                ]);
            }
            "transcript_edit" => {
                let who = if ev.get("when").and_then(Value::as_str) == Some("between turns") {
                    "You edited"
                } else {
                    "The model edited"
                };
                let mut e = ev.clone();
                e["before"] = ev.get("items_before").cloned().unwrap_or(Value::Null);
                e["after"] = ev.get("items_after").cloned().unwrap_or(Value::Null);
                out.extend([format!("> ↺ {who} the context: {}", edit_note(&e)), String::new()]);
            }
            "interrupt" => out.extend(["> ⏹ interrupted".into(), String::new()]),
            _ => {}
        }
    }
    if open_console {
        out.extend([fence.into(), String::new()]);
    }
    if !meta.is_empty() {
        let i = |k: &str| meta.get(k).and_then(Value::as_i64).unwrap_or(0);
        let cached =
            if i("input_tokens") != 0 { 100.0 * i("cached_tokens") as f64 / i("input_tokens") as f64 } else { 0.0 };
        let cost = if meta.get("cost_known").map(|v| truthy(Some(v))).unwrap_or(true) {
            format!("${:.2} at API prices", meta.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0))
        } else {
            "cost unknown".into()
        };
        use crate::runtime::agent::thousands;
        out.extend([
            "---".into(),
            String::new(),
            format!(
                "{} model calls · {} tool calls · input {} tokens ({cached:.0}% cached) · output {} · {cost}",
                i("model_calls"),
                i("tool_calls"),
                thousands(i("input_tokens")),
                thousands(i("output_tokens"))
            ),
            String::new(),
        ]);
    }
    out.join("\n")
}

// ---- context for the first message ---------------------------------------------------------------------------- //

/// Fast check for whether `cwd` could possibly be inside a Git worktree before spawning `git`.
pub(crate) fn may_be_git_repo(cwd: &Path) -> bool {
    if std::env::var_os("GIT_DIR").is_some() || std::env::var_os("GIT_WORK_TREE").is_some() {
        return true;
    }
    cwd.ancestors().any(|dir| dir.join(".git").exists())
}

fn is_bare_git_config(dot_git: &Path) -> bool {
    let Ok(cfg) = std::fs::read_to_string(dot_git.join("config")) else { return false };
    for line in cfg.lines() {
        let trimmed = line.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim().eq_ignore_ascii_case("bare") && v.trim().eq_ignore_ascii_case("true") {
                return true;
            }
        }
    }
    false
}

pub(crate) fn fast_git_root_no_env(cwd: &Path) -> Option<Option<PathBuf>> {
    let resolved = cwd.canonicalize().ok()?;
    if resolved.components().any(|c| matches!(c, std::path::Component::Normal(name) if name == ".git")) {
        return None;
    }
    for dir in resolved.ancestors() {
        let dot = dir.join(".git");
        let Ok(meta) = std::fs::metadata(&dot) else {
            if std::fs::symlink_metadata(&dot).is_ok() {
                return None;
            }
            continue;
        };
        if meta.is_dir() {
            if dot.join("HEAD").is_file() && dot.join("objects").is_dir() && !is_bare_git_config(&dot) {
                return Some(Some(dir.to_path_buf()));
            }
            return None;
        }
        if meta.is_file() {
            let text = std::fs::read_to_string(&dot).ok()?;
            let gitdir = text.trim().strip_prefix("gitdir:")?.trim();
            if gitdir.is_empty() {
                return None;
            }
            let target = if Path::new(gitdir).is_absolute() { PathBuf::from(gitdir) } else { dir.join(gitdir) };
            if target.join("HEAD").is_file() {
                return Some(Some(dir.to_path_buf()));
            }
            return None;
        }
        return None;
    }
    Some(None)
}

/// Fast in-process equivalent of `git rev-parse --show-toplevel` for standard repositories and worktrees.
/// Returns `Some(result)` when conclusive, or `None` to fall back to spawning `git` for unusual setups.
fn fast_git_root(cwd: &Path) -> Option<Option<PathBuf>> {
    if std::env::var_os("GIT_DIR").is_some()
        || std::env::var_os("GIT_WORK_TREE").is_some()
        || std::env::var_os("GIT_CEILING_DIRECTORIES").is_some()
    {
        return None;
    }
    fast_git_root_no_env(cwd)
}

/// Git run by Freehand itself in a folder nobody has looked at yet: a repository's own .git/config can name a command
/// (core.fsmonitor) that git would run, so opening a folder would run code from it.
pub fn git_root(cwd: &Path) -> Option<PathBuf> {
    if let Some(found) = fast_git_root(cwd) {
        return found;
    }
    if !may_be_git_repo(cwd) {
        return None;
    }
    let out = Command::new("git")
        .args(["-c", "core.fsmonitor=false", "rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.status.success() && !s.is_empty() {
        Some(PathBuf::from(s))
    } else {
        None
    }
}

fn resolve(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

/// What a trust decision is recorded for: the repository a folder is in, or the folder itself.
pub fn project_key(cwd: &Path) -> String {
    let c = resolve(cwd);
    git_root(&c).unwrap_or(c).to_string_lossy().into_owned()
}

/// Some(true/false) once the person has said whether they trust this folder (`projects` in config.json), else None.
pub fn trust(cwd: &Path) -> Option<bool> {
    let settings = load_settings_arc();
    match settings.get("projects").and_then(|p| p.get(project_key(cwd))).and_then(Value::as_str) {
        Some("trusted") => Some(true),
        Some("untrusted") => Some(false),
        _ => None,
    }
}

pub fn set_trust(cwd: &Path, trusted: bool) -> Result<(), String> {
    let _lock = settings_lock().map_err(|e| e.to_string())?;
    let mut data = read_settings()?;
    let mut projects = data.get("projects").and_then(Value::as_object).cloned().unwrap_or_default();
    projects.insert(project_key(cwd), json!(if trusted { "trusted" } else { "untrusted" }));
    data.insert("projects".into(), Value::Object(projects));
    write_settings(&data).map_err(|e| e.to_string())
}

/// AGENTS.md, then the names of the `instruction_fallbacks` setting: per directory, the first that exists.
fn instruction_files() -> Vec<String> {
    let default = || INSTRUCTION_FALLBACKS.iter().map(|n| n.to_string()).collect();
    let extra: Vec<String> = match read_settings_arc() {
        // An unreadable setting may have disabled optional instructions. AGENTS.md still applies.
        Err(_) => vec![],
        Ok(settings) => match settings.get("instruction_fallbacks") {
            Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(str::to_string).collect(),
            _ => default(),
        },
    };
    let mut names = vec!["AGENTS.md".to_string()];
    for name in extra {
        // plain, visible file names only: no separators, `.`/`..`, hidden names or absolute paths
        if !name.is_empty() && !name.starts_with('.') && !name.contains(['/', '\\']) && !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

fn project_files_in(cwd: &Path, repo_root: Option<&Path>) -> Vec<PathBuf> {
    let cwd = resolve(cwd);
    let root = repo_root.map(resolve).unwrap_or_else(|| cwd.clone());
    let mut dirs: Vec<PathBuf> = vec![cwd.clone()];
    dirs.extend(cwd.ancestors().skip(1).filter(|p| p.starts_with(&root)).map(Path::to_path_buf));
    let names = instruction_files();
    let mut found = vec![];
    for d in dirs.iter().rev() {
        for name in &names {
            let candidate = d.join(name);
            if candidate.is_file() {
                found.push(candidate);
                break;
            }
        }
    }
    found
}

/// AGENTS.md (or a fallback) from the repository root down to cwd, outermost first.
pub fn project_files(cwd: &Path) -> Vec<PathBuf> {
    let resolved = resolve(cwd);
    let root = git_root(&resolved);
    project_files_in(&resolved, root.as_deref())
}

fn uname() -> (String, String, String) {
    let u = rustix::system::uname();
    let text = |s: &std::ffi::CStr| s.to_string_lossy().into_owned();
    (text(u.sysname()), text(u.release()), text(u.machine()))
}

fn macos_product_version() -> String {
    if let Ok(plist) = std::fs::read_to_string("/System/Library/CoreServices/SystemVersion.plist") {
        if let Some(after) = plist.split_once("<key>ProductVersion</key>").map(|(_, r)| r) {
            if let Some(rest) = after.split_once("<string>").map(|(_, r)| r) {
                if let Some((ver, _)) = rest.split_once("</string>") {
                    let ver = ver.trim();
                    if !ver.is_empty() {
                        return ver.to_string();
                    }
                }
            }
        }
    }
    Command::new("sw_vers")
        .arg("-productVersion")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

fn os_label() -> &'static str {
    static OS_LABEL: OnceLock<String> = OnceLock::new();
    OS_LABEL.get_or_init(|| {
        let (system, release, machine) = uname();
        let os_name = if system == "Darwin" {
            format!("macOS {}", macos_product_version())
        } else {
            format!("{system} {release}")
        };
        format!("{os_name} ({machine})")
    })
}

fn environment_in(cwd: &Path, repo_root: Option<&Path>) -> String {
    let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "sh".into());
    let shell = Path::new(&shell).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(shell);
    let mut lines = vec![
        format!("cwd: {}", cwd.display()),
        format!("os: {}", os_label()),
        format!("shell: {shell} (commands run in bash -lc)"),
        format!("date: {}", util::strftime_local("%Y-%m-%d")),
    ];
    if let Some(root) = repo_root {
        lines.push(format!("git repository: {}", root.display()));
    }
    lines.join("\n")
}

pub fn environment(cwd: &Path) -> String {
    let root = git_root(cwd);
    environment_in(cwd, root.as_deref())
}

/// The person's own instructions for every session: AGENTS.md in $FREEHAND_HOME.
pub fn user_file() -> Option<PathBuf> {
    let f = auth::home().join("AGENTS.md");
    f.is_file().then_some(f)
}

/// The `key: value` lines between the two `---` lines that open a SKILL.md; a value may be quoted, or run over
/// indented lines after `>` or `|`.
pub fn front_matter(text: &str) -> Map<String, Value> {
    header(util::splitlines(text)).0
}

/// The fields and whether the header was seen to its end (or there is none).
fn header<'a>(mut lines: impl Iterator<Item = &'a str>) -> (Map<String, Value>, bool) {
    let mut out = Map::new();
    if lines.next().is_none_or(|l| l.trim() != "---") {
        return (out, true);
    }
    let mut key: Option<String> = None;
    for line in lines {
        if line.trim_end() == "---" {
            return (out, true);
        }
        if let Some(k) = &key {
            if line.starts_with(' ') || line.starts_with('\t') {
                let prev = out.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                out.insert(k.clone(), json!(format!("{prev} {}", line.trim()).trim()));
                continue;
            }
        }
        let Some((name, value)) = line.split_once(':') else { continue };
        if name.trim().is_empty() || name.trim_start().starts_with('#') {
            continue;
        }
        let (k, v) = (name.trim().to_string(), value.trim());
        let quoted = |q: char| v.strip_prefix(q).and_then(|v| v.strip_suffix(q));
        let v = match quoted('"').or_else(|| quoted('\'')) {
            _ if [">", "|", ">-", "|-"].contains(&v) => "",
            Some(inner) => inner,
            None => v,
        };
        out.insert(k.clone(), json!(v));
        key = Some(k);
    }
    // A later disable-model-invocation may be outside the scan budget. Keep the slash command only.
    (out, false)
}

fn project_skill_dirs_in(cwd: &Path, repo_root: Option<&Path>) -> Vec<PathBuf> {
    let cwd = resolve(cwd);
    let mut bases = vec![repo_root.map(Path::to_path_buf).unwrap_or_else(|| cwd.clone())];
    if !bases.contains(&cwd) {
        bases.push(cwd);
    }
    // A trusted home is not a project override, even when using an isolated profile.
    let home = resolve(&util::home_dir());
    let mut dirs = Vec::with_capacity(bases.len() * 2);
    for base in bases.into_iter().filter(|b| *b != home) {
        dirs.push(base.join(".agents/skills"));
        dirs.push(base.join(".freehand/skills"));
    }
    dirs
}

/// The person's own skills: those shared with other agents, then Freehand's. An isolated profile has only its own.
fn personal_skill_dirs() -> Vec<(PathBuf, &'static str)> {
    let (own, home) = (auth::home(), util::home_dir());
    let mut dirs = vec![];
    if own == home.join(".freehand") {
        dirs.push((home.join(".agents/skills"), "shared"));
    }
    dirs.push((own.join("skills"), "freehand"));
    dirs
}

fn skill_dirs_in(cwd: &Path, repo_root: Option<&Path>, project: bool) -> Vec<(PathBuf, &'static str)> {
    let mut dirs = personal_skill_dirs();
    if project {
        for dir in project_skill_dirs_in(cwd, repo_root) {
            if !dirs.iter().any(|(d, _)| *d == dir) {
                dirs.push((dir, "project"));
            }
        }
    }
    dirs
}

/// Where skills are looked for, in increasing order of precedence, with their source for Settings: the person's own,
/// then (in a folder they trust) the repository's and cwd's.
pub fn skill_dirs(cwd: &Path, project: bool) -> Vec<(PathBuf, &'static str)> {
    let resolved = resolve(cwd);
    let root = if project { git_root(&resolved) } else { None };
    skill_dirs_in(&resolved, root.as_deref(), project)
}

/// True when `cwd` (or its repository root) holds at least one project skill file.
pub(crate) fn has_project_skills(cwd: &Path) -> bool {
    let resolved = resolve(cwd);
    let root = git_root(&resolved);
    project_skill_dirs_in(&resolved, root.as_deref()).into_iter().any(|dir| {
        std::fs::read_dir(dir)
            .map(|rd| rd.filter_map(Result::ok).any(|e| e.path().join("SKILL.md").is_file()))
            .unwrap_or(false)
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    /// "shared", "freehand" or "project"
    pub source: &'static str,
    pub model_invocation: bool,
}

fn skills_from_dirs(dirs: Vec<(PathBuf, &'static str)>) -> Vec<Skill> {
    use std::io::Read;
    let mut found: Vec<Skill> = vec![];
    let mut buf = Vec::new();
    for (root, source) in dirs {
        let mut files: Vec<PathBuf> = std::fs::read_dir(&root)
            .map(|rd| rd.filter_map(Result::ok).map(|e| e.path().join("SKILL.md")).filter(|p| p.is_file()).collect())
            .unwrap_or_default();
        files.sort();
        for f in files {
            let Ok(file) = std::fs::File::open(&f) else { continue };
            buf.clear();
            const BUDGET: usize = 64 * 1024;
            if file.take(BUDGET as u64).read_to_end(&mut buf).is_err() {
                continue;
            }
            if buf.len() == BUDGET {
                // A truncated field could give the skill a different name.
                buf.truncate(buf.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1));
            }
            let text = String::from_utf8_lossy(&buf);
            let (meta, complete) = header(util::splitlines(text.trim_start_matches('\u{feff}')));
            let get = |k: &str| meta.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            let name = Some(get("name"))
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| f.parent().unwrap().file_name().unwrap().to_string_lossy().into_owned());
            let description = util::clip(&get("description").split_whitespace().collect::<Vec<_>>().join(" "), 500);
            let invocation = complete
                && !["true", "yes", "1"].contains(&get("disable-model-invocation").trim().to_lowercase().as_str());
            let skill = Skill { name: name.clone(), description, path: f, source, model_invocation: invocation };
            match found.iter_mut().find(|s| s.name == name) {
                Some(s) => *s = skill,
                None => found.push(skill),
            }
        }
    }
    found
}

/// Skills as the Agent Skills format has them: a directory with a SKILL.md that opens with a name and a description.
/// One entry per name; a later directory (the project's) replaces an earlier one (the person's).
pub fn skills(cwd: &Path, project: bool) -> Vec<Skill> {
    skills_from_dirs(skill_dirs(cwd, project))
}

/// Environment and instructions, sent once at the start of a session as part of the first message: the person's own
/// AGENTS.md, the project's, and where the skills are. *project* is false in a folder the person does not trust.
pub fn context_block(cwd: &Path, max_chars: usize, project: bool) -> String {
    let names = crate::mcp::servers(&load_settings()).into_iter().map(|(name, _)| name).collect::<Vec<_>>();
    context_with_servers(cwd, max_chars, project, &names)
}

/// A source checkout may share PATH with an installed Python CLI. A model command must reach this binary.
pub fn own_command() -> String {
    use std::sync::Mutex;
    type CmdCache = Option<(Option<std::ffi::OsString>, String)>;
    static CACHE: OnceLock<Mutex<CmdCache>> = OnceLock::new();
    let path_env = std::env::var_os("PATH");
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((cached_path, cmd)) = guard.as_ref() {
            if *cached_path == path_env {
                return cmd.clone();
            }
        }
    }
    let result = match std::env::current_exe() {
        Err(_) => "freehand".into(),
        Ok(exe) => {
            if util::which("freehand").and_then(|p| p.canonicalize().ok()).as_ref() == Some(&exe) {
                "freehand".into()
            } else {
                let path = exe.to_string_lossy();
                if path.bytes().all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b)) {
                    path.into_owned()
                } else {
                    format!("'{}'", path.replace('\'', "'\"'\"'"))
                }
            }
        }
    };
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((path_env, result.clone()));
    }
    result
}

pub fn context_with_servers(cwd: &Path, max_chars: usize, project: bool, names: &[String]) -> String {
    let repo_root = git_root(cwd);
    let mut parts = vec![format!("<environment>\n{}\n</environment>", environment_in(cwd, repo_root.as_deref()))];
    let mut files: Vec<(PathBuf, &str)> = user_file().map(|f| vec![(f, "user_instructions")]).unwrap_or_default();
    if project {
        files.extend(project_files_in(cwd, repo_root.as_deref()).into_iter().map(|f| (f, "project_instructions")));
    }
    for (f, tag) in files {
        let raw = std::fs::read(&f).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        let text = if raw.len() > max_chars && raw.chars().count() > max_chars {
            format!("{}\n…[truncated; full file: {}]", util::clip(&raw, max_chars), f.display())
        } else {
            raw
        };
        parts.push(format!("<{tag} path=\"{}\">\n{}\n</{tag}>", f.display(), text.trim()));
    }
    let sdirs = skill_dirs_in(cwd, repo_root.as_deref(), project);
    let listed: Vec<Skill> = skills_from_dirs(sdirs).into_iter().filter(|s| s.model_invocation).collect();
    if !listed.is_empty() {
        let rows: Vec<String> =
            listed.iter().map(|s| format!("- {}: {} ({})", s.name, s.description, s.path.display())).collect();
        parts.push(format!(
            "<skills>\nInstructions the person keeps for particular kinds of task, one file each. Read a file when \
                your \
task matches its description.\n{}\n</skills>",
            rows.join("\n")
        ));
    }
    if !names.is_empty() {
        parts.push(crate::mcp::note(names, &format!("{} mcp", own_command())));
    }
    format!("<context>\n{}\n</context>\n\n", parts.join("\n"))
}

/// Whether the ChatGPT sign-in would sign a session with this config (re-exported for the interface).
pub fn uses_plan(cfg: &Map<String, Value>) -> bool {
    plan_signs(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_home(f: impl FnOnce(&Path)) {
        if let Some(home) = crate::common::isolated(|_| {}) {
            f(&home);
        }
    }

    #[test]
    fn plan_metadata_is_stale_after_a_day_or_if_the_fetch_time_is_missing() {
        with_home(|path| {
            let file = path.join("models.json");
            assert!(models_stale());
            for (age, stale) in [(0, false), (86300, false), (86401, true)] {
                util::write_json(&file, &json!({"fetched":util::now()-f64::from(age)})).unwrap();
                assert_eq!(models_stale(), stale);
            }
            util::write_json(&file, &json!({"fetched":null})).unwrap();
            assert!(models_stale());
        });
    }

    #[test]
    fn the_home_is_private_to_its_owner_even_if_an_older_version_left_it_open() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        with_home(|tmp| {
            let fresh = tmp.join("parent/fresh");
            assert_eq!(auth::private_home(fresh.clone()), fresh);
            assert_eq!(mode(&fresh), 0o700);
            assert_ne!(mode(&tmp.join("parent")), 0o700, "only the home itself is closed");
            let old = tmp.join("old");
            std::fs::create_dir(&old).unwrap();
            std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o755)).unwrap();
            auth::private_home(old.clone());
            assert_eq!(mode(&old), 0o700);
        });
    }

    #[test]
    fn titles() {
        assert_eq!(clean_title("**Title: \"Fix the parser\".**"), "Fix the parser\""); // as the Python clean_title
        assert_eq!(clean_title("**Fix the parser**"), "Fix the parser");
        assert_eq!(clean_title("# 标题：修复"), "修复");
        let long = "word ".repeat(30);
        let t = clip_title(long.trim(), 80);
        assert!(t.ends_with('…') && t.chars().count() <= 80);
        assert_eq!(clip_title("short", 80), "short");
    }

    #[test]
    fn front_matter_reads_folded_values() {
        let m = front_matter("---\nname: pdf\ndescription: >\n  Read and\n  write PDFs\n# c: x\n---\nbody");
        assert_eq!(m["name"], "pdf");
        assert_eq!(m["description"], "Read and write PDFs");
        assert!(front_matter("no front matter").is_empty());
    }

    #[test]
    fn a_header_cut_by_the_scan_budget_keeps_a_skill_from_the_model() {
        with_home(|tmp| {
            let write = |name: &str, text: String| {
                let dir = auth::home().join("skills").join(name);
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join("SKILL.md"), text).unwrap();
            };
            write("ok", "\u{feff}---\nname: ok\ndescription: it's \"fine\"\n---\n".into());
            write("long", format!("---\nname: long\nx: {}\ndisable-model-invocation: true\n---\n", "y".repeat(70_000)));
            let found = skills(tmp, false);
            let of = |name: &str| found.iter().find(|s| s.name == name).unwrap();
            assert!(of("ok").model_invocation && !of("long").model_invocation);
            assert_eq!((of("ok").description.as_str(), of("ok").source), ("it's \"fine\"", "freehand"));
        });
    }

    #[test]
    fn the_fallback_setting_names_other_instruction_files() {
        with_home(|tmp| {
            let dir = tmp.join("work");
            std::fs::create_dir_all(&dir).unwrap();
            for name in ["CLAUDE.md", "GEMINI.md", ".hidden.md"] {
                std::fs::write(dir.join(name), name).unwrap();
            }
            let names = || {
                project_files(&dir)
                    .iter()
                    .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
            };
            assert_eq!(names(), ["CLAUDE.md"]);
            save_setting("instruction_fallbacks", json!([".hidden.md", "../x", "GEMINI.md"])).unwrap();
            assert_eq!(names(), ["GEMINI.md"]);
            save_setting("instruction_fallbacks", json!([])).unwrap();
            assert!(names().is_empty());
            std::fs::write(dir.join("AGENTS.md"), "x").unwrap();
            assert_eq!(names(), ["AGENTS.md"]);
        });
    }

    #[test]
    fn extra_folders_for_the_file_picker_belong_to_a_project() {
        with_home(|tmp| {
            let (project, docs) = (tmp.join("project"), tmp.join("docs"));
            for dir in [&project, &docs] {
                std::fs::create_dir_all(dir).unwrap();
            }
            let docs = docs.canonicalize().unwrap();
            assert!(set_additional_directory(&project, &project, ".", false).is_err());
            assert!(set_additional_directory(&project, &project, "../nowhere", false).is_err());
            assert_eq!(
                set_additional_directory(&project, &project, "'../docs'", false).unwrap(),
                std::slice::from_ref(&docs)
            );
            assert_eq!(file_search_roots(&project, Some(&project)), [project.clone(), docs.clone()]);
            assert_eq!(file_search_roots(&docs, Some(&docs)), std::slice::from_ref(&docs));
            std::fs::remove_dir(&docs).unwrap();
            assert_eq!(file_search_roots(&project, Some(&project)), std::slice::from_ref(&project));
            assert!(set_additional_directory(&project, &project, "../docs", true).unwrap().is_empty());
        });
    }

    #[test]
    fn service_addresses_fill_their_places() {
        let s = service_settings("bedrock", &[("region".into(), "eu-west-1".into())], None).unwrap();
        assert_eq!(s["api_base"], "https://bedrock-runtime.eu-west-1.amazonaws.com/anthropic");
        assert!(service_settings("azure", &[("resource".into(), "evil.com/x".into())], None).is_err());
        assert!(service_settings("openai", &[], None).unwrap().is_empty());
    }

    #[test]
    fn gateway_routes_by_model_name() {
        let gw: Map<String, Value> =
            serde_json::from_value(json!({"api_base": "http://127.0.0.1:4000/v1", "api_key_env": "K"})).unwrap();
        assert_eq!(gateway_route("gw-claude-opus-5-5", &gw)["api_base"], "http://127.0.0.1:4000");
        assert_eq!(gateway_route("gw-claude-opus-5-5", &gw)["provider"], ANTHROPIC);
        assert_eq!(gateway_route("gemini-4-neon", &gw)["provider"], CHAT);
        assert_eq!(gateway_route("gpt-6", &gw)["provider"], RESPONSES);
    }

    #[test]
    fn gateway_recognizes_chat_families_only_in_the_deployment_slug() {
        let gw = Map::new();
        for model in [
            "gw-prod-kimi-k3.1-pro",
            "vendor/DeepSeek-R1",
            "gw-Qwen3-Coder",
            "team/GLM-5",
            "gw-MiniMax-M4",
            "meta-llama/Llama-3.3-70B-Instruct",
            "llama3.2:latest",
            "google/gemma-3-27b-it",
            "mistralai/Codestral-2501",
            "gw-devstral-2512",
            "mixtral-8x7b",
            "moonshot-v1-8k",
            "qwq-32b",
            "microsoft/Phi-4",
            "openai/gpt-oss-20b",
            "x.GROK4",
            "team_chatglm",
            "pixtral:alpha",
            "ministral",
            "mistral-large-4",
            "Gemini-4",
        ] {
            assert_eq!(gateway_route(model, &gw)["provider"], CHAT, "{model}");
        }
        for model in [
            "gw-gpt-6.3-astra",
            "openai/o3",
            "notqwen3",
            "gw-llamatic",
            "ophi-4",
            "deepseek-team/gpt-6",
            "private@team-minimax",
            "gw-unlisted",
        ] {
            assert_eq!(gateway_route(model, &gw)["provider"], RESPONSES, "{model}");
        }
        assert_eq!(gateway_route("GW-Claude-Test", &gw)["provider"], ANTHROPIC);
    }

    #[test]
    fn invalid_gateway_rules_do_not_create_an_empty_session_or_workspace() {
        with_home(|home| {
            let gateway = json!({"api_base":"http://127.0.0.1:4000/v1","model_providers":{"bad*rule":CHAT}});
            save_setting("gateway", gateway).unwrap();
            let error = create(None, true, &Map::new(), false).unwrap_err();
            assert!(error.to_string().contains("model_providers"));
            for dir in ["sessions", "workspaces"] {
                let path = home.join(dir);
                assert!(!path.exists() || path.read_dir().unwrap().next().is_none(), "{dir}");
            }
        });
    }

    #[test]
    fn gateway_uses_exact_then_longest_prefix_before_defaults() {
        let gw = json!({"api_base":"https://gateway.example/v1/", "anthropic_api_base":"https://messages.example",
            "model_providers":{"gw-*":CHAT,"gw-private-*":ANTHROPIC,"gw-private-kimi-k3":RESPONSES,"*":CHAT},
            "accounts":{"gw-":"team-a"}});
        for (id, expected) in [
            ("gw-claude-custom", CHAT),
            ("gw-private-a", ANTHROPIC),
            ("gw-private-kimi-k3", RESPONSES),
            ("unlisted", CHAT),
        ] {
            let route = gateway_route(id, gw.as_object().unwrap());
            assert_eq!(route["provider"], expected, "{id}");
            let base = if expected == ANTHROPIC { "https://messages.example" } else { "https://gateway.example/v1" };
            assert_eq!(route["api_base"], base);
            assert_eq!(route["accounts"], gw["accounts"]);
        }
    }

    #[test]
    fn synced_prices_use_the_longest_matching_deployment_suffix() {
        with_home(|home| {
            let models = json!({"next-astra":{"pricing":{"input":1}},"gpt-next-astra":{"pricing":{"input":2}},
                "gw-gpt-next-astra":{"pricing":{"input":3}},"router/Team-Model:fast":{"pricing":{"input":4}},
                "qwen-next":{"pricing":{"input":5}}});
            util::write_json(&home.join("models.json"), &json!({"models":models})).unwrap();
            let rate = |m| crate::runtime::pricing::cached_pricing(m).map(|p| p["input"].clone());
            assert_eq!(rate("gw-gpt-next-astra"), Some(json!(3)));
            assert_eq!(rate("team-prod-gpt-next-astra"), Some(json!(2)));
            assert_eq!(rate("router/team-GPT-next-astra:fast@team"), Some(json!(2)));
            assert_eq!(rate("router/Team-Model:fast"), Some(json!(4)));
            assert_eq!(rate("vendor/prodQwen-Next:fast@team"), Some(json!(5)));
            assert_eq!(rate("team-othernext-astra"), None);
            assert_eq!(rate("team-gpt-next-astra-preview"), None);
        });
    }

    #[test]
    fn the_send_reasoning_setting_reaches_new_sessions() {
        with_home(|_| {
            save_setting("send_reasoning", json!(true)).unwrap();
            assert_eq!(new_config(Path::new("/tmp/project"), true, &Map::new())["send_reasoning"], true);
        });
    }

    #[test]
    fn new_config_for_an_interactive_session() {
        with_home(|_| {
            let cwd = Path::new("/tmp/project");
            let c = new_config(cwd, true, &Map::new());
            assert_eq!(c["provider"], RESPONSES);
            assert_eq!(c["model"], DEFAULT_MODEL);
            assert_eq!(c["max_turns"], Value::Null);
            assert_eq!(c["progress_updates"], true);
            assert_eq!(c["context_window"], 500000);
            assert_eq!(c["connection_id"], "current");
            let o: Map<String, Value> = serde_json::from_value(json!({"provider": "anthropic"})).unwrap();
            let c = new_config(cwd, false, &o);
            assert_eq!(c["model"], "claude-opus-5-5");
            assert_eq!(c["api_key_env"], "ANTHROPIC_API_KEY");
            assert!(!c.contains_key("max_turns"));
            for provider in [RESPONSES, ANTHROPIC] {
                let o = json!({"provider": provider, "api_base": "https://gateway.example/v1"});
                assert_eq!(new_config(cwd, false, o.as_object().unwrap())["api_key_env"], Value::Null);
            }
        });
    }

    #[test]
    fn sessions_are_created_listed_and_found() {
        with_home(|home| {
            let cwd = home.join("work");
            std::fs::create_dir_all(&cwd).unwrap();
            let d = create(Some(&cwd), true, &Map::new(), true).unwrap();
            assert!(d.join("prompt.md").is_file() && d.join("config.json").is_file());
            let raw = std::fs::read_to_string(d.join("session.json")).unwrap();
            assert!(raw.starts_with("{\n \"id\": "));
            assert!(for_cwd(&cwd, true).is_empty()); // no message and no call yet
            std::fs::write(
                d.join("transcript.json"),
                r#"{"items": [{"role": "user", "content": "<context>x</context>\n\nhello there"}]}"#,
            )
            .unwrap();
            util::write_json(&d.join("messages.json"), &json!([{"time": 1.0}])).unwrap();
            let found = for_cwd(&cwd, true);
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].title, "hello there");
            let id = d.file_name().unwrap().to_string_lossy().into_owned();
            assert_eq!(find(&id[..20]), Some(d.clone()));
            let copy = fork(&d).unwrap();
            assert_eq!(info(&copy).unwrap().title, "hello there (branch)");
            assert_eq!(transcript_items(&copy).len(), 1);
            let moved = trash(&d).unwrap();
            assert!(moved.join(TRASHED_AT).exists() && !d.exists());
        });
    }

    #[test]
    fn trust_is_recorded_per_project() {
        with_home(|home| {
            let dir = home.join("p");
            std::fs::create_dir_all(&dir).unwrap();
            assert_eq!(trust(&dir), None);
            set_trust(&dir, true).unwrap();
            assert_eq!(trust(&dir), Some(true));
            set_trust(&dir, false).unwrap();
            assert_eq!(trust(&dir), Some(false));
        });
    }

    #[test]
    fn catalog_abliteration_preset_and_one_off_do_not_inherit_the_default_gateway() {
        with_home(|cwd| {
            let svc = service("abliteration").expect("Abliteration must be a built-in service");
            assert_eq!(svc.provider, CHAT);
            assert_eq!(svc.api_key_env, Some("ABLITERATION_API_KEY"));
            assert!(crate::services::keyed_services().any(|(s, _)| s.name == svc.name));
            let gateway = json!({"gateway":{"api_base":"https://proxy.example/v1"},"request_extra":{"other":1}});
            set_default_provider(RESPONSES, gateway.as_object().unwrap()).unwrap();
            let settings = load_settings();
            let cfg = new_config(cwd, true, json!({"provider":"abliteration"}).as_object().unwrap());
            assert_eq!(cfg["api_base"], "https://api.abliteration.ai/v1");
            assert_eq!(cfg["provider"], CHAT);
            assert_eq!(cfg["auth"], "api_key");
            assert_eq!(cfg["api_key_env"], "ABLITERATION_API_KEY");
            assert_eq!(cfg["model"], "abliterated-model-large-flash-v2");
            assert!(cfg["gateway"].is_null());
            assert!(!cfg.contains_key("request_extra"));
            assert_eq!(load_settings(), settings);
        });
    }

    #[test]
    fn catalog_one_off_uses_saved_models_and_limits_without_switching_the_active_profile() {
        with_home(|cwd| {
            let extra = service_settings("abliteration", &[], None).unwrap();
            save_provider(CHAT, &extra, false).unwrap();
            save_oauth_profile(OAuth::OpenCode, false).unwrap();
            let mut settings = load_settings();
            for profile in settings["connections"].as_object_mut().unwrap().values_mut() {
                if profile["config"]["provider"] == CHAT {
                    profile["models"] = json!(["shared-model"]);
                    profile["config"]["model_options"] = json!({"shared-model":{"context_window":123456}});
                }
            }
            write_settings(&settings).unwrap();
            for (id, auth) in [("opencode", "opencode"), ("abliteration", "api_key")] {
                let opts = json!({"provider":id, "model":"shared-model"});
                let cfg = new_config(cwd, true, opts.as_object().unwrap());
                assert_eq!(cfg["auth"], auth);
                assert_eq!(cfg["context_window"], 123456);
                assert_ne!(cfg["connection_id"], settings["active_connection"]);
                assert_eq!(saved_models(&cfg).unwrap(), ["shared-model"]);
            }
            assert_eq!(load_settings(), settings);
        });
    }

    #[test]
    fn a_cloud_sign_in_is_a_connection_of_its_own_and_a_key_flag_replaces_it() {
        with_home(|cwd| {
            let place = [("region".to_string(), "eu-west-1".to_string())];
            let signed = |profile| signed_settings("bedrock", &place, None, "aws", Some(profile)).unwrap();
            set_default_provider(ANTHROPIC, &signed("prod")).unwrap();
            save_provider(ANTHROPIC, &signed("test"), false).unwrap();
            save_provider(ANTHROPIC, &signed("prod"), false).unwrap(); // the same one again
            let settings = load_settings();
            let labels: Vec<_> =
                settings["connections"].as_object().unwrap().values().map(|p| p["name"].as_str().unwrap()).collect();
            let of = |profile: &str| format!("Amazon Bedrock (AWS profile {profile})");
            assert_eq!(labels[1..], [&*of("prod"), &*of("test")]);

            let cfg = |overrides: Value| new_config(cwd, true, overrides.as_object().unwrap());
            let own = cfg(json!({}));
            assert_eq!((&own["auth"], &own["auth_source"]), (&json!("aws"), &json!("prod")));
            assert!(own["api_key_env"].is_null());
            assert_ne!(
                crate::models::scope(&own),
                crate::models::scope(&cfg(json!({"auth_source":"test"}))),
                "another account's model list"
            );
            let flag = cfg(json!({"api_key_env":"MY_KEY"}));
            assert_eq!((&flag["auth"], &flag["api_key_env"]), (&json!("api_key"), &json!("MY_KEY")));
            assert!(flag.get("auth_source").is_none());
            let other = cfg(json!({"provider":"openai-chat"}));
            assert_eq!(other["auth"], "auto");
            assert!(other.get("auth_source").is_none());
        });
    }

    #[test]
    fn catalog_legacy_opencode_session_finds_its_list_but_cannot_change_the_gateway() {
        with_home(|cwd| {
            set_default_provider(RESPONSES, &crate::models::proxy_preset()).unwrap();
            save_oauth_profile(OAuth::OpenCode, false).unwrap();
            let mut settings = load_settings();
            let opts = json!({"provider":"opencode"});
            let mut cfg = new_config(cwd, true, opts.as_object().unwrap());
            let go = cfg["connection_id"].as_str().unwrap();
            settings["connections"][go]["models"] = json!(["go-only"]);
            write_settings(&settings).unwrap();
            cfg.insert("connection_id".into(), settings["active_connection"].clone());
            assert_eq!(saved_models(&cfg).unwrap(), ["go-only"]);
            assert!(!matches_active_connection(&cfg, &settings));
            cfg.insert("api_base".into(), json!("https://other.example/v1"));
            assert!(saved_models(&cfg).is_none());
        });
    }

    #[test]
    fn oauth_profiles_and_one_off_selection_are_distinct_from_keys_and_gateways() {
        with_home(|cwd| {
            let extra = Map::from_iter([
                ("gateway".into(), json!({"api_base":"https://proxy.example/v1"})),
                ("model".into(), json!("gateway-model")),
                ("api_key_env".into(), json!("CUSTOM_KEY")),
            ]);
            set_default_provider(RESPONSES, &extra).unwrap();
            let gateway = load_settings();
            for p in OAuth::ALL {
                let overrides = Map::from_iter([("provider".into(), json!(p.id()))]);
                let cfg = new_config(cwd, false, &overrides);
                assert_eq!(OAuth::selected(&cfg).unwrap(), Some(p));
                assert_eq!(cfg["provider"], p.provider());
                let model = p.default_model().map_or_else(|| default_model(p.provider()), |m| json!(m));
                let base = p.api_base().unwrap_or(providers::defaults(p.provider()).0);
                assert_eq!(cfg["model"], model);
                assert_eq!(cfg["api_base"], base);
                assert!(cfg["gateway"].is_null());
                assert_eq!(load_settings(), gateway);
            }
            for p in OAuth::ALL {
                default_oauth(p).unwrap();
                let cfg = new_config(cwd, false, &Map::new());
                assert_eq!(OAuth::selected(&cfg).unwrap(), Some(p));
                assert_eq!(connection_label(&cfg), p.label());
                assert!(!plan_signs(&cfg));
                assert!(credentials_problem(&cfg).unwrap().contains(p.id()));
            }
            assert_eq!(load_settings()["connections"].as_object().unwrap().len(), 2 + OAuth::ALL.len());
        });
    }

    #[test]
    fn default_provider_keeps_the_old_connection_as_a_profile() {
        with_home(|_| {
            save_setting("model", json!("gpt-6.1-sol")).unwrap();
            let extra = service_settings("deepseek", &[], None).unwrap();
            let dropped = set_default_provider(CHAT, &extra).unwrap();
            assert!(dropped.is_empty());
            let s = load_settings();
            assert_eq!(s["provider"], CHAT);
            assert_eq!(s["model"], "deepseek-v4-pro");
            assert_eq!(s["connections"].as_object().unwrap().len(), 2);
            assert_eq!(s["connections"]["current"]["config"]["model"], "gpt-6.1-sol");
        });
    }

    #[test]
    fn context_block_has_instructions_and_skills_only_when_trusted() {
        with_home(|home| {
            let dir = home.join("repo");
            std::fs::create_dir_all(dir.join(".agents/skills/pdf")).unwrap();
            std::fs::write(dir.join("AGENTS.md"), "Use tabs.\n").unwrap();
            std::fs::write(dir.join(".agents/skills/pdf/SKILL.md"), "---\nname: pdf\ndescription: PDFs\n---\n")
                .unwrap();
            let trusted = context_block(&dir, 40000, true);
            assert!(trusted.starts_with("<context>\n<environment>\ncwd: "));
            assert!(trusted.contains("<project_instructions path="));
            assert!(trusted.contains("- pdf: PDFs ("));
            assert!(trusted.ends_with("</context>\n\n"));
            let untrusted = context_block(&dir, 40000, false);
            assert!(!untrusted.contains("Use tabs.") && !untrusted.contains("<skills>"));
        });
    }

    #[test]
    fn export_splits_lines_where_python_does() {
        // Python reads a command's output with str.splitlines(), which also ends a line at a lone \r, \x0c or
        // U+2028. Only LF separates journal records: a line separator can be part of a message.
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().join("20261211-000000-abcdef");
        std::fs::create_dir_all(d.join("log/outputs")).unwrap();
        let out = d.join("log/outputs/t001_c1.txt");
        std::fs::write(&out, "$ printf demo\none\rtwo\x0cthree\r\nfour\r").unwrap();
        let journal = format!(
            "{{\"ts\": 1.0, \"turn\": 1, \"kind\": \"user\", \"text\": \"split\u{2028}me\"}}\n\
             {{\"ts\": 1.5, \"turn\": 1, \"kind\": \"user\", \"text\": \"hello\"}}\n\
             {{\"ts\": 2.0, \"turn\": 1, \"kind\": \"tool_call\", \"tool\": \"bash\", \"args\": {args}}}\n\
             {{\"ts\": 3.0, \"turn\": 1, \"kind\": \"tool_result\", \"tool\": \"bash\", \"exit_code\": 0, \
             \"killed\": false, \"duration_s\": 0.1, \"chars\": 25, \"output\": {out}}}\n",
            args = Value::from("{\"command\": \"printf demo\"}"),
            out = Value::from(out.to_str().unwrap()),
        );
        std::fs::write(d.join("log/journal.jsonl"), journal).unwrap();
        // Both expected texts are what Python's export_markdown printed for this session.
        let head = "# 20261211-000000-abcdef\n\nFreehand session `20261211-000000-abcdef` · None · openai-responses \
                    None · started None\n\n## You\n\nsplit\u{2028}me\n\n\
                    ## You\n\nhello\n\n````console\n$ printf demo\n";
        assert_eq!(export_markdown(&d, 2), format!("{head}one\n… 2 lines …\nfour\n[exit 0, 0.1s]\n````\n"));
        assert_eq!(export_markdown(&d, 60), format!("{head}one\ntwo\nthree\nfour\n[exit 0, 0.1s]\n````\n"));
    }

    #[test]
    fn fast_git_root_matches_git_across_repo_sub_worktree_and_plain_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        assert_eq!(git_root(&root), None);
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join("sub/dir")).unwrap();
        assert!(Command::new("git").args(["init", "-q"]).current_dir(&repo).status().unwrap().success());
        assert_eq!(git_root(&repo), Some(repo.clone()));
        assert_eq!(git_root(&repo.join("sub/dir")), Some(repo.clone()));
        assert_eq!(git_root(&repo.join(".git")), None);
        // Linked worktree (.git file with gitdir:)
        std::fs::write(repo.join("a.txt"), "hi\n").unwrap();
        assert!(Command::new("git").args(["add", "a.txt"]).current_dir(&repo).status().unwrap().success());
        assert!(Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "init"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
        let wt = root.join("wt");
        assert!(Command::new("git")
            .args(["worktree", "add", "-q", "-b", "branch-wt", wt.to_str().unwrap()])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
        assert_eq!(git_root(&wt), Some(wt));
    }

    #[test]
    fn messages_tail_time_and_info_cache_invalidation() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("20261212-000000-abcdef");
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        util::write_json(&dir.join("session.json"), &json!({"title": "first", "cwd": "/tmp"})).unwrap();
        util::write_json(&dir.join(".state/meta.json"), &json!({"turn": 1, "t0": 100.0})).unwrap();
        let mut msgs = vec![];
        for i in 0..80 {
            msgs.push(json!({"items": i, "text": "x".repeat(120), "time": 1000.0 + i as f64}));
        }
        util::write_json(&dir.join("messages.json"), &Value::Array(msgs)).unwrap();
        assert_eq!(messages_summary(&dir.join("messages.json")), (1079.0, true));
        let a = info(&dir).unwrap();
        assert_eq!(a.title, "first");
        assert_eq!(a.turns, 1);
        assert_eq!(a.asked, 1079.0);
        // Update session.json and meta.json (different sizes guarantee FileStamp changes even on coarse mtime FS)
        util::write_json(&dir.join("session.json"), &json!({"title": "renamed title", "cwd": "/tmp"})).unwrap();
        util::write_json(&dir.join(".state/meta.json"), &json!({"turn": 12, "t0": 100.0})).unwrap();
        let b = info(&dir).unwrap();
        assert_eq!(b.title, "renamed title");
        assert_eq!(b.turns, 12);
    }

    #[test]
    fn streaming_export_output_lines_matches_in_memory_splitlines_parity() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("out.txt");
        // Mix LF, CRLF, bare CR, VT, FF, NEL, LS/PS, trailing LFs, multibyte UTF-8 and invalid bytes.
        let mut raw = b"$ complex_cmd\n".to_vec();
        for i in 0..3000 {
            match i % 7 {
                0 => raw.extend_from_slice(format!("lf-{i}-界😀\n").as_bytes()),
                1 => raw.extend_from_slice(format!("crlf-{i}\r\n").as_bytes()),
                2 => raw.extend_from_slice(format!("cr-{i}\r").as_bytes()),
                3 => raw.extend_from_slice(format!("vff-{i}\x0bmid\x0c").as_bytes()),
                4 => raw.extend_from_slice(format!("nel-{i}\u{0085}ls\u{2028}ps\u{2029}").as_bytes()),
                5 => raw.extend_from_slice(b"bad-\xff-bytes\n\n"),
                _ => raw.extend_from_slice(format!("pad-{i}-{}\n", "x".repeat(40)).as_bytes()),
            }
        }
        raw.extend_from_slice(b"\n\n\n");
        std::fs::write(&path, &raw).unwrap();
        for max in [10, 40, 10_000] {
            let expected = read_export_output_lines(&path, max);
            let streamed = stream_export_output_lines(&path, max);
            assert_eq!(streamed, expected, "mismatch for max={max}");
        }
    }
}
