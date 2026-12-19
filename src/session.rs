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
use crate::runtime::{auth, auth::oauth::OAuth, cliproxy};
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
pub(crate) const ABLITERATION_BASE: &str = "https://api.abliteration.ai/v1";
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
    "next_question",
    "send_reasoning",
    "context_window",
    "max_output_tokens",
    "model_options",
    "service_tier",
];
pub const PROVIDER_SETTINGS: &[&str] = &[
    "model",
    "api_base",
    "auth",
    "api_key_env",
    "request_extra",
    "context_window",
    "max_output_tokens",
    "model_options",
    "service_tier",
];
pub const PROJECT_FILES: &[&str] = &["AGENTS.md", "CLAUDE.md"]; // per directory, the first that exists

pub fn default_model(provider: &str) -> Value {
    match provider {
        RESPONSES => json!(DEFAULT_MODEL),
        ANTHROPIC => json!("claude-opus-5-5"),
        providers::COPILOT => json!("auto"),
        _ => Value::Null,
    }
}

/// A built-in service preset for `freehand login <service>`.
pub struct Service {
    pub name: &'static str,
    pub label: &'static str,
    pub provider: &'static str,
    pub api_key_env: Option<&'static str>,
    pub api_base: Option<&'static str>,
    pub model: Option<&'static str>,
    pub region: Option<&'static str>,
    pub deployment: bool,
    pub auth: Option<&'static str>,
}

macro_rules! svc {
    ($name:expr, $label:expr, $prov:expr, $env:expr, $base:expr, $model:expr) => {
        Service {
            name: $name,
            label: $label,
            provider: $prov,
            api_key_env: $env,
            api_base: $base,
            model: $model,
            region: None,
            deployment: false,
            auth: None,
        }
    };
}

pub fn services() -> &'static [Service] {
    static S: OnceLock<Vec<Service>> = OnceLock::new();
    S.get_or_init(|| {
        let mut v = vec![
            svc!("openai", "OpenAI", RESPONSES, Some("OPENAI_API_KEY"), None, None),
            svc!("anthropic", "Anthropic", ANTHROPIC, Some("ANTHROPIC_API_KEY"), None, None),
            svc!(
                "openrouter",
                "OpenRouter",
                CHAT,
                Some("OPENROUTER_API_KEY"),
                Some("https://openrouter.ai/api/v1"),
                Some("anthropic/claude-opus-5.5")
            ),
            svc!(
                "gemini",
                "Google Gemini",
                CHAT,
                Some("GEMINI_API_KEY"),
                Some("https://generativelanguage.googleapis.com/v1beta/openai"),
                Some("gemini-4-neon")
            ),
            svc!(
                "deepseek",
                "DeepSeek",
                CHAT,
                Some("DEEPSEEK_API_KEY"),
                Some("https://api.deepseek.com/v1"),
                Some("deepseek-v4-pro")
            ),
            Service {
                auth: Some("api_key"),
                ..svc!(
                    "abliteration",
                    "Abliteration AI",
                    CHAT,
                    Some("ABLITERATION_API_KEY"),
                    Some(ABLITERATION_BASE),
                    Some("abliterated-model-large-flash-v2")
                )
            },
            svc!(
                "kimi",
                "Moonshot Kimi",
                CHAT,
                Some("MOONSHOT_API_KEY"),
                Some("https://api.moonshot.ai/v1"),
                Some("kimi-k3.1-pro")
            ),
            svc!(
                "kimi-cn",
                "Moonshot Kimi (CN)",
                CHAT,
                Some("MOONSHOT_API_KEY"),
                Some("https://api.moonshot.cn/v1"),
                Some("kimi-k3.1-pro")
            ),
            svc!(
                "qwen",
                "Alibaba Qwen",
                CHAT,
                Some("DASHSCOPE_API_KEY"),
                Some("https://dashscope-intl.aliyuncs.com/compatible-mode/v1"),
                Some("qwen3.8-max")
            ),
            svc!(
                "qwen-cn",
                "Alibaba Qwen (CN)",
                CHAT,
                Some("DASHSCOPE_API_KEY"),
                Some("https://dashscope.aliyuncs.com/compatible-mode/v1"),
                Some("qwen3.8-max")
            ),
            svc!("zai", "Z.ai GLM", CHAT, Some("ZAI_API_KEY"), Some("https://api.z.ai/api/paas/v4"), Some("glm-5.3")),
            svc!(
                "zhipu",
                "Zhipu GLM (CN)",
                CHAT,
                Some("ZHIPU_API_KEY"),
                Some("https://open.bigmodel.cn/api/paas/v4"),
                Some("glm-5.3")
            ),
            svc!(
                "minimax",
                "MiniMax",
                CHAT,
                Some("MINIMAX_API_KEY"),
                Some("https://api.minimax.io/v1"),
                Some("MiniMax-M3")
            ),
            svc!(
                "minimax-cn",
                "MiniMax (CN)",
                CHAT,
                Some("MINIMAX_API_KEY"),
                Some("https://api.minimax.cn/v1"),
                Some("MiniMax-M3")
            ),
            svc!("xai", "xAI", CHAT, Some("XAI_API_KEY"), Some("https://api.x.ai/v1"), Some("grok-4.7")),
            svc!(
                "groq",
                "Groq",
                CHAT,
                Some("GROQ_API_KEY"),
                Some("https://api.groq.com/openai/v1"),
                Some("openai/gpt-oss-120b")
            ),
            svc!(
                "mistral",
                "Mistral",
                CHAT,
                Some("MISTRAL_API_KEY"),
                Some("https://api.mistral.ai/v1"),
                Some("mistral-large-4")
            ),
        ];
        let mut bedrock = svc!(
            "bedrock",
            "Amazon Bedrock",
            ANTHROPIC,
            Some("AWS_BEARER_TOKEN_BEDROCK"),
            Some("https://bedrock-runtime.{region}.amazonaws.com/anthropic"),
            Some("global.anthropic.claude-opus-5-5")
        );
        bedrock.region = Some("us-east-1");
        let mut bedrock_openai = svc!(
            "bedrock-openai",
            "Bedrock (OpenAI API)",
            CHAT,
            Some("AWS_BEARER_TOKEN_BEDROCK"),
            Some("https://bedrock-runtime.{region}.amazonaws.com/openai/v1"),
            Some("openai.gpt-oss-120b-1:0")
        );
        bedrock_openai.region = Some("us-east-1");
        let mut azure = svc!(
            "azure",
            "Azure OpenAI",
            RESPONSES,
            Some("AZURE_OPENAI_API_KEY"),
            Some("https://{resource}.openai.azure.com/openai/v1"),
            Some(DEFAULT_MODEL)
        );
        azure.deployment = true;
        let mut azure_claude = svc!(
            "azure-claude",
            "Azure Foundry Claude",
            ANTHROPIC,
            Some("ANTHROPIC_FOUNDRY_API_KEY"),
            Some("https://{resource}.services.ai.azure.com/anthropic"),
            Some("claude-opus-5-5")
        );
        azure_claude.deployment = true;
        let mut vertex = svc!(
            "vertex",
            "Google Vertex AI",
            CHAT,
            None,
            Some("https://aiplatform.googleapis.com/v1/projects/{project}/locations/global/endpoints/openapi"),
            Some("google/gemini-4-neon")
        );
        vertex.auth = Some("google");
        let mut vertex_claude = svc!(
            "vertex-claude",
            "Vertex AI Claude",
            ANTHROPIC,
            None,
            Some("https://aiplatform.googleapis.com/v1/projects/{project}/locations/global"),
            Some("claude-opus-5-5")
        );
        vertex_claude.auth = Some("google");
        v.extend([bedrock, bedrock_openai, azure, azure_claude, vertex, vertex_claude]);
        v
    })
}

pub fn service(name: &str) -> Option<&'static Service> {
    services().iter().find(|s| s.name == name)
}

/// What a preset's address leaves open ("{region}"): the pattern a value must match, so that no value can move the
/// address to another host, and how one is described.
pub fn place_rule(place: &str) -> Option<(&'static Regex, &'static str)> {
    static REGION: OnceLock<Regex> = OnceLock::new();
    static RESOURCE: OnceLock<Regex> = OnceLock::new();
    static PROJECT: OnceLock<Regex> = OnceLock::new();
    let (cell, pat, what) = match place {
        "region" => (&REGION, r"^[a-z]{2}(?:-[a-z]+)+-\d{1,2}$", "a region name like us-east-1"),
        "resource" => (&RESOURCE, r"^[a-z0-9](?:[a-z0-9-]{0,62}[a-z0-9])?$", "a resource name like my-resource"),
        "project" => (&PROJECT, r"^[a-z][a-z0-9-]{4,28}[a-z0-9]$", "a Google Cloud project ID like my-project"),
        _ => return None,
    };
    Some((cell.get_or_init(|| Regex::new(pat).unwrap()), what))
}

/// What *service*'s address leaves open, each with the value offered first.
pub fn service_places(name: &str) -> Vec<(String, String)> {
    let Some(preset) = service(name) else { return vec![] };
    static PLACE: OnceLock<Regex> = OnceLock::new();
    let re = PLACE.get_or_init(|| Regex::new(r"\{(\w+)\}").unwrap());
    re.captures_iter(preset.api_base.unwrap_or(""))
        .map(|c| {
            let place = c[1].to_string();
            let names: &[&str] = match place.as_str() {
                "region" => &["AWS_REGION", "AWS_DEFAULT_REGION"],
                "project" => &["GOOGLE_CLOUD_PROJECT", "CLOUDSDK_CORE_PROJECT", "GCLOUD_PROJECT"],
                _ => &[],
            };
            let found = names
                .iter()
                .filter_map(|n| std::env::var(n).ok())
                .map(|v| v.trim().to_string())
                .find(|v| place_rule(&place).map(|(r, _)| r.is_match(v)).unwrap_or(false));
            let offered = found.unwrap_or_else(|| {
                if place == "region" {
                    preset.region.unwrap_or("").to_string()
                } else {
                    String::new()
                }
            });
            (place, offered)
        })
        .collect()
}

pub fn place_problem(place: &str, value: &str) -> Option<String> {
    let (pattern, what) = place_rule(place)?;
    if value.is_empty() {
        return Some(format!("Enter {what}."));
    }
    if pattern.is_match(value) {
        None
    } else {
        Some(format!("'{value}' is not {what}."))
    }
}

/// What a key service sets besides its provider: its address (with *places* filled in), the variable its key is saved
/// under and its model. Nothing for the two whose provider is the service.
pub fn service_settings(
    name: &str,
    places: &[(String, String)],
    model: Option<&str>,
) -> Result<Map<String, Value>, String> {
    let Some(preset) = service(name) else { return Ok(Map::new()) };
    let Some(base) = preset.api_base else { return Ok(Map::new()) };
    let mut base = base.to_string();
    for (place, offered) in service_places(name) {
        let given =
            places.iter().find(|(p, _)| *p == place).map(|(_, v)| v.trim().to_string()).filter(|v| !v.is_empty());
        let value = given.unwrap_or(offered);
        if let Some(problem) = place_problem(&place, &value) {
            return Err(problem);
        }
        base = base.replace(&format!("{{{place}}}"), &value);
    }
    let mut out = Map::new();
    out.insert("api_base".into(), json!(base));
    if let Some(e) = preset.api_key_env {
        out.insert("api_key_env".into(), json!(e));
    }
    if let Some(m) = model.or(preset.model) {
        out.insert("model".into(), json!(m));
    }
    if let Some(a) = preset.auth {
        out.insert("auth".into(), json!(a));
    }
    Ok(out)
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
    load_settings().get("gateway").and_then(Value::as_object).filter(|g| truthy(g.get("api_base"))).cloned()
}

pub fn gateway_route(model: &str, gw: &Map<String, Value>) -> Map<String, Value> {
    let base = gw.get("api_base").and_then(Value::as_str).unwrap_or("").trim_end_matches('/').to_string();
    let mut route = Map::new();
    let (provider, api_base) = if model.contains("claude-") {
        let b = gw
            .get("anthropic_api_base")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| base.strip_suffix("/v1").unwrap_or(&base).to_string());
        (ANTHROPIC, b)
    } else if model.contains("gemini-") {
        (CHAT, base.clone())
    } else {
        (RESPONSES, base.clone())
    };
    route.insert("provider".into(), json!(provider));
    if provider != ANTHROPIC {
        route.insert("api_base".into(), json!(api_base));
    }
    route.insert("api_key_env".into(), gw.get("api_key_env").cloned().unwrap_or(Value::Null));
    route.insert("auth".into(), json!("api_key"));
    route.insert("accounts".into(), gw.get("accounts").cloned().unwrap_or(Value::Null));
    if provider == ANTHROPIC {
        route.insert("api_base".into(), json!(api_base));
    }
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
    let settings = load_settings();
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
        if env == s.api_key_env.unwrap_or("") {
            return s.label.into();
        }
    }
    "Current connection".into()
}

enum BaseMatch {
    Exact(String),
    Pattern(Regex),
}

pub(crate) fn service_of(name: &str, base: &str) -> Option<&'static Service> {
    static MATCHERS: OnceLock<Vec<(&'static Service, BaseMatch)>> = OnceLock::new();
    let matchers = MATCHERS.get_or_init(|| {
        services()
            .iter()
            .map(|s| {
                let own = s.api_base.unwrap_or(providers::defaults(s.provider).0).trim_end_matches('/');
                let has_place = ["{region}", "{resource}", "{project}"].iter().any(|p| own.contains(p));
                let matcher = if has_place {
                    let mut pattern = regex::escape(own);
                    for place in ["region", "resource", "project"] {
                        let (rule, _) = place_rule(place).unwrap();
                        let inner = rule.as_str().trim_start_matches('^').trim_end_matches('$');
                        pattern = pattern.replace(&regex::escape(&format!("{{{place}}}")), inner);
                    }
                    BaseMatch::Pattern(Regex::new(&format!("^{pattern}$")).expect("valid service regex"))
                } else {
                    BaseMatch::Exact(own.to_string())
                };
                (s, matcher)
            })
            .collect()
    });
    let base = base.trim_end_matches('/');
    matchers.iter().find_map(|(s, m)| {
        if s.provider != name {
            return None;
        }
        let ok = match m {
            BaseMatch::Exact(exact) => base == exact,
            BaseMatch::Pattern(re) => re.is_match(base),
        };
        ok.then_some(*s)
    })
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
    let name = cfg.get("provider").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(RESPONSES);
    match OAuth::selected(cfg) {
        Ok(Some(p)) => return (!auth::Store::default().has_oauth(p)).then(|| p.need_login().to_string()),
        Err(e) => return Some(e.to_string()),
        Ok(None) => {}
    }
    if name == providers::COPILOT {
        return crate::runtime::copilot::problem();
    }
    let default_base = providers::defaults(name).0;
    let mode = cfg.get("auth").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("auto");
    let env = providers::key_env(cfg, name).unwrap_or_default();
    if mode == "google" {
        return auth::google_problem();
    }
    if cliproxy::active(cfg) {
        return cliproxy::request_key(cfg).err();
    }
    if mode == "none" || name == CHAT {
        return None;
    }
    let base = cfg.get("api_base").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(default_base);
    if base.trim_end_matches('/') != default_base.trim_end_matches('/') {
        return None;
    }
    if name == RESPONSES && (mode == "auto" || mode == "chatgpt") && auth::Store::default().has_login() {
        return None; // (only OpenAI's own address gets the sign-in: agent::plan_signs)
    }
    if (mode == "auto" || mode == "api_key") && providers::api_key(&env).is_some() {
        return None;
    }
    if name == ANTHROPIC {
        return Some(format!(
            "No Anthropic API key. Save one with `freehand login anthropic`, or set {env}.\n\
            To use Claude OAuth for new sessions, run `freehand login claude --default`."
        ));
    }
    if mode == "chatgpt" {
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
    util::write_json(&auth::home().join("models.json"), &Value::Object(cache)).map(|_| ())
}

/// Catalog updates are explicit. Credentials and private model lists never go to the catalog service.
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
    let updated = json!({"fetched":util::float(util::now()),"catalog_synced":util::float(util::now()),
        "models":known,"efforts":efforts});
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
    let cache = known.is_none().then(models_cache);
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
    model_changes_with_cache(config, model, &models_cache())
}

fn model_changes_with_cache(
    config: &Map<String, Value>,
    model: &str,
    cache: &Map<String, Value>,
) -> Map<String, Value> {
    let options = config.get("model_options").and_then(Value::as_object).filter(|o| !o.is_empty());
    let defaults = config.get("model_defaults").and_then(Value::as_object).cloned().unwrap_or_default();
    let mut changed = Map::new();
    match options {
        None => {
            let window = defaults.get("context_window").filter(|w| truthy(Some(w))).cloned();
            changed.insert(
                "context_window".into(),
                window.unwrap_or_else(|| json!(window_with(model, cache.get("models")))),
            );
        }
        Some(options) => {
            for k in ["context_window", "max_output_tokens", "request_extra", "service_tier"] {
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
                changed.insert("context_window".into(), json!(window_with(model, cache.get("models"))));
            }
        }
    }
    let mut effective = config.clone();
    effective.extend(changed.clone());
    let effort = effective.get("reasoning_effort").unwrap_or(&Value::Null);
    let fitted = crate::modelmetadata::fit_effort(effort, &efforts_with_cache(&effective, model, cache));
    if &fitted != effort {
        changed.insert("reasoning_effort".into(), fitted);
    }
    changed
}

/// The config.json a session started in *cwd* now would get: the settings, the gateway's route, the overrides.
pub fn new_config(cwd: &Path, interactive: bool, overrides: &Map<String, Value>) -> Map<String, Value> {
    config_from_settings(cwd, interactive, overrides, &load_settings())
}

pub(crate) fn config_from_settings(
    cwd: &Path,
    interactive: bool,
    overrides: &Map<String, Value>,
    settings: &Map<String, Value>,
) -> Map<String, Value> {
    // Resolve a one-shot service against its own saved profile, never the active connection's key or gateway.
    let preset = overrides.get("provider").and_then(Value::as_str).and_then(|id| {
        if id == "abliteration" {
            return Some((CHAT, service_settings(id, &[], None).ok()?));
        }
        OAuth::from_id(id).map(|p| (p.provider(), oauth_settings(p)))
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
        for key in ["api_base", "api_key_env", "auth", "gateway"] {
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
    for k in ["reasoning_effort", "context_window", "max_output_tokens", "request_extra", "service_tier"] {
        defaults.insert(k.into(), overrides.get(k).or_else(|| config.get(k)).cloned().unwrap_or(Value::Null));
    }
    config.insert("model_defaults".into(), Value::Object(defaults));
    let cache = models_cache();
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
    std::fs::create_dir_all(&d)?;
    let cwd = match cwd {
        Some(c) => c.to_path_buf(),
        None => {
            project = false;
            let w = auth::home().join("workspaces").join(&sid);
            std::fs::create_dir_all(&w)?;
            w.canonicalize()?
        }
    };
    let trusted_in = worktree.map(|(p, _, _)| p).unwrap_or(&cwd);
    let display = if web { DISPLAY_NOTE } else { "" };
    std::fs::write(
        d.join("prompt.md"),
        format!("{PROMPT}{display}{}", if interactive { INTERACTIVE_NOTE } else { "" }),
    )?;
    let mut config = config_from_settings(&cwd, interactive, overrides, settings);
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

fn info_with_data(d: &Path, data: Map<String, Value>) -> Info {
    let meta_path = d.join(".state").join("meta.json");
    let meta = util::read_json(&meta_path)
        .ok()
        .and_then(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .unwrap_or_default();
    let updated = if meta.is_empty() { mtime(&d.join("session.json")) } else { mtime(&meta_path) };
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
    if len > 4096 {
        let mut tail = vec![0u8; 4096];
        if file.seek(SeekFrom::Start(len - 4096)).is_ok() && file.read_exact(&mut tail).is_ok() {
            if let Some(t) = parse_tail_time(&tail) {
                return (t, true);
            }
        }
        if file.seek(SeekFrom::Start(0)).is_err() {
            return (0.0, false);
        }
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
    info: Info,
}

fn info_cache() -> &'static Mutex<HashMap<PathBuf, CachedInfo>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedInfo>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn info(d: &Path) -> Option<Info> {
    let session_path = d.join("session.json");
    let session_stamp = util::FileStamp::path(&session_path);
    let meta_stamp = util::FileStamp::path(&d.join(".state").join("meta.json"));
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
                        return Some(entry.info.clone());
                    }
                }
            }
        }
    }
    let Value::Object(data) = util::read_json(&session_path).ok()? else {
        return None;
    };
    let has_explicit_title = data.get("title").and_then(Value::as_str).is_some_and(|t| !t.is_empty());
    let transcript = (!has_explicit_title).then(|| util::FileStamp::path(&d.join("transcript.json")));
    let info = info_with_data(d, data);
    if let Some(s_st) = session_stamp {
        if let Ok(mut guard) = info_cache().lock() {
            if guard.len() >= 4096 {
                guard.clear();
            }
            guard.insert(
                d.to_path_buf(),
                CachedInfo { session: s_st, meta: meta_stamp, messages: msg_stamp, transcript, info: info.clone() },
            );
        }
    }
    Some(info)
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
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > 64 * 1024 {
            use std::io::Read;
            if let Ok(f) = std::fs::File::open(&path) {
                let mut buf = Vec::with_capacity(128 * 1024);
                if f.take(128 * 1024).read_to_end(&mut buf).is_ok() {
                    if let Some(Some(text)) = first_user_from_prefix(&buf) {
                        return text;
                    }
                }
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
pub fn all_sessions() -> Vec<Info> {
    let mut found: Vec<Info> =
        session_dirs().iter().filter_map(|d| info(d)).filter(|s| s.turns != 0 || s.has_messages).collect();
    found.sort_by(|a, b| b.asked.partial_cmp(&a.asked).unwrap_or(std::cmp::Ordering::Equal));
    found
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
    let mut found: Vec<Info> = session_dirs()
        .iter()
        .filter_map(|d| {
            let Value::Object(data) = util::read_json(&d.join("session.json")).ok()? else {
                return None;
            };
            if data.get("cwd").and_then(Value::as_str) != Some(want.as_ref()) {
                return None;
            }
            if interactive_only && !data.get("interactive").and_then(Value::as_bool).unwrap_or(true) {
                return None;
            }
            let s = info_with_data(d, data);
            (s.turns != 0 || s.has_messages).then_some(s)
        })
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
    for name in ["config.json", "prompt.md", "snapshots.json", "log/journal.jsonl"] {
        if (log || !name.starts_with("log/")) && ordinary(name).is_some_and(|m| m.is_file()) {
            std::fs::copy(d.join(name), new.join(name)).map_err(io)?;
        }
    }
    // The journal names the old paths. Replay uses the basename inside the branch's own output directory.
    for name in ["images", "snapshots.git", "log/outputs"] {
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

/// The whole session as Markdown, from its journal: every message, command, output and context edit, including what
/// the model later removed from its own context.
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
    let lines = std::fs::read_to_string(d.join("log/journal.jsonl")).unwrap_or_default();
    for raw in util::splitlines(&lines) {
        let Ok(ev) = serde_json::from_str::<Value>(raw) else { continue };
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
                let body_text = ev
                    .get("output")
                    .and_then(Value::as_str)
                    .and_then(|p| std::fs::read(p).ok())
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
                    .map(|t| t.split_once('\n').map(|(_, r)| r.to_string()).unwrap_or(t))
                    .unwrap_or_default();
                let mut body: Vec<String> =
                    util::splitlines(body_text.trim_end_matches('\n')).map(str::to_string).collect();
                if body.len() > max_output_lines {
                    let half = max_output_lines / 2;
                    let n = body.len();
                    let mut cut = body[..half].to_vec();
                    cut.push(format!("… {} lines …", n - max_output_lines));
                    cut.extend(body[n - half..].iter().cloned());
                    body = cut;
                }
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
    let settings = load_settings();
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

fn project_files_in(cwd: &Path, repo_root: Option<&Path>) -> Vec<PathBuf> {
    let cwd = resolve(cwd);
    let root = repo_root.map(resolve).unwrap_or_else(|| cwd.clone());
    let mut dirs: Vec<PathBuf> = vec![cwd.clone()];
    dirs.extend(cwd.ancestors().skip(1).filter(|p| p.starts_with(&root)).map(Path::to_path_buf));
    let mut found = vec![];
    for d in dirs.iter().rev() {
        for name in PROJECT_FILES {
            let candidate = d.join(name);
            if candidate.is_file() {
                found.push(candidate);
                break;
            }
        }
    }
    found
}

/// AGENTS.md (or CLAUDE.md) from the repository root down to cwd, outermost first.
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

/// The `key: value` lines between the two `---` lines that open a SKILL.md.
pub fn front_matter(text: &str) -> Map<String, Value> {
    let mut lines = util::splitlines(text);
    let mut out = Map::new();
    if lines.next().map(|l| l.trim() != "---").unwrap_or(true) {
        return out;
    }
    let mut key: Option<String> = None;
    for line in lines {
        if line.trim() == "---" {
            break;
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
        let v =
            if [">", "|", ">-", "|-"].contains(&v) { String::new() } else { v.trim_matches(['"', '\'']).to_string() };
        out.insert(k.clone(), json!(v));
        key = Some(k);
    }
    out
}

fn project_skill_dirs_in(cwd: &Path, repo_root: Option<&Path>) -> Vec<PathBuf> {
    let cwd = resolve(cwd);
    let mut bases = vec![repo_root.map(Path::to_path_buf).unwrap_or_else(|| cwd.clone())];
    if !bases.contains(&cwd) {
        bases.push(cwd);
    }
    let mut dirs = Vec::with_capacity(bases.len() * 2);
    for base in bases {
        dirs.push(base.join(".agents/skills"));
        dirs.push(base.join(".freehand/skills"));
    }
    dirs
}

/// Where skills are looked for: the person's own, then (in a folder they trust) the repository's and cwd's.
pub fn skill_dirs(cwd: &Path, project: bool) -> Vec<PathBuf> {
    let mut dirs = vec![auth::home().join("skills")];
    if project {
        let resolved = resolve(cwd);
        let root = git_root(&resolved);
        dirs.extend(project_skill_dirs_in(&resolved, root.as_deref()));
    }
    dirs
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
    pub model_invocation: bool,
}

fn skills_from_dirs(dirs: Vec<PathBuf>) -> Vec<Skill> {
    use std::io::Read;
    let mut found: Vec<Skill> = vec![];
    let mut buf = Vec::new();
    for root in dirs {
        let mut files: Vec<PathBuf> = std::fs::read_dir(&root)
            .map(|rd| rd.filter_map(Result::ok).map(|e| e.path().join("SKILL.md")).filter(|p| p.is_file()).collect())
            .unwrap_or_default();
        files.sort();
        for f in files {
            let Ok(file) = std::fs::File::open(&f) else { continue };
            buf.clear();
            if file.take(32 * 1024).read_to_end(&mut buf).is_err() {
                continue;
            }
            let text = util::clip(&String::from_utf8_lossy(&buf), 8000);
            let meta = front_matter(&text);
            let get = |k: &str| meta.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            let name = Some(get("name"))
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| f.parent().unwrap().file_name().unwrap().to_string_lossy().into_owned());
            let description = util::clip(&get("description").split_whitespace().collect::<Vec<_>>().join(" "), 500);
            let invocation =
                !["true", "yes", "1"].contains(&get("disable-model-invocation").trim().to_lowercase().as_str());
            let skill = Skill { name: name.clone(), description, path: f, model_invocation: invocation };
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
    let mut sdirs = vec![auth::home().join("skills")];
    if project {
        sdirs.extend(project_skill_dirs_in(cwd, repo_root.as_deref()));
    }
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
            assert!(crate::cli::KEY_SERVICES.iter().any(|s| s.0 == svc.name && Some(s.3) == svc.api_key_env));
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
        // Python reads the journal and a command's output with str.splitlines(), which also ends a line at a
        // lone \r, \x0c or U+2028. A raw U+2028 cuts its journal line in two, so Python's export leaves it out.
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
                    None · started None\n\n## You\n\nhello\n\n````console\n$ printf demo\n";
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
}
