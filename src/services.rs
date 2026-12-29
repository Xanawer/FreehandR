//! The services Freehand knows by name: where each one is, which API it speaks, and how a request to it can be signed.
//! Every interface (command line, `/login`, browser, native app) lists this one table.
use crate::runtime::providers::{self, ANTHROPIC, CHAT, RESPONSES};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

pub(crate) const ABLITERATION_BASE: &str = "https://api.abliteration.ai/v1";

/// A built-in service preset for `freehand login <service>`.
pub struct Service {
    pub name: &'static str,
    pub label: &'static str,
    pub provider: &'static str,
    /// The variable its API key is read from, or saved under. None for a service without API keys.
    pub api_key_env: Option<&'static str>,
    pub api_base: Option<&'static str>,
    pub model: Option<&'static str>,
    pub region: Option<&'static str>,
    pub deployment: bool,
    /// The "auth" setting the preset writes, where the default ("auto") does not say enough.
    pub auth: Option<&'static str>,
    /// The cloud sign-in it takes instead of an API key, as the "auth" setting names it.
    pub sign_in: Option<&'static str>,
}

const fn keyed(
    name: &'static str,
    label: &'static str,
    provider: &'static str,
    env: &'static str,
    base: Option<&'static str>,
    model: Option<&'static str>,
) -> Service {
    Service {
        name,
        label,
        provider,
        api_key_env: Some(env),
        api_base: base,
        model,
        region: None,
        deployment: false,
        auth: None,
        sign_in: None,
    }
}

/// An OpenAI-compatible Chat Completions service.
const fn chat(
    name: &'static str,
    label: &'static str,
    env: &'static str,
    base: &'static str,
    model: &'static str,
) -> Service {
    keyed(name, label, CHAT, env, Some(base), Some(model))
}

const fn bedrock(
    name: &'static str,
    label: &'static str,
    provider: &'static str,
    base: &'static str,
    model: &'static str,
) -> Service {
    Service {
        region: Some("us-east-1"),
        sign_in: Some("aws"),
        ..keyed(name, label, provider, "AWS_BEARER_TOKEN_BEDROCK", Some(base), Some(model))
    }
}

const fn azure(
    name: &'static str,
    label: &'static str,
    provider: &'static str,
    env: &'static str,
    base: &'static str,
    model: &'static str,
) -> Service {
    Service { deployment: true, sign_in: Some("azure"), ..keyed(name, label, provider, env, Some(base), Some(model)) }
}

const fn vertex(
    name: &'static str,
    label: &'static str,
    provider: &'static str,
    base: &'static str,
    model: &'static str,
) -> Service {
    Service { api_key_env: None, auth: Some("google"), ..keyed(name, label, provider, "", Some(base), Some(model)) }
}

/// The order is the one the interfaces list them in.
static SERVICES: &[Service] = &[
    keyed("openai", "OpenAI", RESPONSES, "OPENAI_API_KEY", None, None),
    keyed("anthropic", "Anthropic", ANTHROPIC, "ANTHROPIC_API_KEY", None, None),
    chat("openrouter", "OpenRouter", "OPENROUTER_API_KEY", "https://openrouter.ai/api/v1", "anthropic/claude-opus-5.5"),
    chat(
        "gemini",
        "Google Gemini",
        "GEMINI_API_KEY",
        "https://generativelanguage.googleapis.com/v1beta/openai",
        "gemini-4-neon",
    ),
    chat("deepseek", "DeepSeek", "DEEPSEEK_API_KEY", "https://api.deepseek.com/v1", "deepseek-v4-pro"),
    chat("aimlapi", "AI/ML API", "AIMLAPI_API_KEY", "https://api.aimlapi.com/v1", "anthropic/claude-opus-5.5"),
    Service {
        auth: Some("api_key"),
        ..chat(
            "abliteration",
            "Abliteration AI",
            "ABLITERATION_API_KEY",
            ABLITERATION_BASE,
            "abliterated-model-large-flash-v2",
        )
    },
    chat("kimi", "Moonshot Kimi", "MOONSHOT_API_KEY", "https://api.moonshot.ai/v1", "kimi-k3.1-pro"),
    chat("kimi-cn", "Moonshot Kimi (CN)", "MOONSHOT_API_KEY", "https://api.moonshot.cn/v1", "kimi-k3.1-pro"),
    chat(
        "qwen",
        "Alibaba Qwen",
        "DASHSCOPE_API_KEY",
        "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
        "qwen3.8-max",
    ),
    chat(
        "qwen-cn",
        "Alibaba Qwen (CN)",
        "DASHSCOPE_API_KEY",
        "https://dashscope.aliyuncs.com/compatible-mode/v1",
        "qwen3.8-max",
    ),
    chat("zai", "Z.ai GLM", "ZAI_API_KEY", "https://api.z.ai/api/paas/v4", "glm-5.3"),
    chat("zhipu", "Zhipu GLM (CN)", "ZHIPU_API_KEY", "https://open.bigmodel.cn/api/paas/v4", "glm-5.3"),
    chat("minimax", "MiniMax", "MINIMAX_API_KEY", "https://api.minimax.io/v1", "MiniMax-M3"),
    chat("minimax-cn", "MiniMax (CN)", "MINIMAX_API_KEY", "https://api.minimax.cn/v1", "MiniMax-M3"),
    chat("xai", "xAI", "XAI_API_KEY", "https://api.x.ai/v1", "grok-4.7"),
    chat("groq", "Groq", "GROQ_API_KEY", "https://api.groq.com/openai/v1", "openai/gpt-oss-120b"),
    chat("mistral", "Mistral", "MISTRAL_API_KEY", "https://api.mistral.ai/v1", "mistral-large-4"),
    bedrock(
        "bedrock",
        "Amazon Bedrock",
        ANTHROPIC,
        "https://bedrock-runtime.{region}.amazonaws.com/anthropic",
        "global.anthropic.claude-opus-5-5",
    ),
    bedrock(
        "bedrock-openai",
        "Bedrock (OpenAI API)",
        CHAT,
        "https://bedrock-runtime.{region}.amazonaws.com/openai/v1",
        "openai.gpt-oss-120b-1:0",
    ),
    azure(
        "azure",
        "Azure OpenAI",
        RESPONSES,
        "AZURE_OPENAI_API_KEY",
        "https://{resource}.openai.azure.com/openai/v1",
        crate::session::DEFAULT_MODEL,
    ),
    azure(
        "azure-claude",
        "Azure Foundry Claude",
        ANTHROPIC,
        "ANTHROPIC_FOUNDRY_API_KEY",
        "https://{resource}.services.ai.azure.com/anthropic",
        "claude-opus-5-5",
    ),
    vertex(
        "vertex",
        "Google Vertex AI",
        CHAT,
        "https://aiplatform.googleapis.com/v1/projects/{project}/locations/global/endpoints/openapi",
        "google/gemini-4-neon",
    ),
    vertex(
        "vertex-claude",
        "Vertex AI Claude",
        ANTHROPIC,
        "https://aiplatform.googleapis.com/v1/projects/{project}/locations/global",
        "claude-opus-5-5",
    ),
];

pub fn services() -> &'static [Service] {
    SERVICES
}

/// The services with API keys, each with the variable its key is kept under.
pub fn keyed_services() -> impl Iterator<Item = (&'static Service, &'static str)> {
    SERVICES.iter().filter_map(|s| Some((s, s.api_key_env?)))
}

/// A service `--provider` can name. "openai" and "anthropic" already mean an API or an OAuth sign-in there.
pub fn one_off(name: &str) -> Option<&'static Service> {
    service(name).filter(|s| s.api_base.is_some())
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

/// The same address and model, signed another way: *mode* is the "auth" setting and *source* what it reads from.
/// No key variable is named, so a missing sign-in can never fall back to a key (and maybe another bill).
pub fn signed_settings(
    name: &str,
    places: &[(String, String)],
    model: Option<&str>,
    mode: &str,
    source: Option<&str>,
) -> Result<Map<String, Value>, String> {
    let mut out = service_settings(name, places, model)?;
    out.remove("api_key_env");
    out.insert("auth".into(), json!(mode));
    if let Some(source) = source.map(str::trim).filter(|s| !s.is_empty()) {
        out.insert("auth_source".into(), json!(source));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_unique_and_every_address_finds_its_own_service() {
        for (i, s) in SERVICES.iter().enumerate() {
            assert!(SERVICES[..i].iter().all(|o| o.name != s.name), "{}", s.name);
            let places: Vec<_> = [("region", "eu-west-1"), ("resource", "my-res"), ("project", "my-project")]
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .into();
            let settings = service_settings(s.name, &places, None).unwrap();
            let base = settings.get("api_base").and_then(Value::as_str);
            let base = base.unwrap_or(providers::defaults(s.provider).0);
            assert_eq!(service_of(s.provider, base).map(|f| f.name), Some(s.name));
            assert!(s.api_key_env.is_some() || s.auth.is_some(), "{} cannot be signed", s.name);
        }
    }

    #[test]
    fn a_cloud_sign_in_names_no_key_variable() {
        let region = [("region".to_string(), "eu-west-1".to_string())];
        let cfg = signed_settings("bedrock", &region, None, "aws", Some(" prod ")).unwrap();
        assert_eq!(cfg["api_base"], "https://bedrock-runtime.eu-west-1.amazonaws.com/anthropic");
        assert_eq!((&cfg["auth"], &cfg["auth_source"]), (&json!("aws"), &json!("prod")));
        assert!(cfg.get("api_key_env").is_none());
        assert!(signed_settings("bedrock", &region, None, "aws", None).unwrap().get("auth_source").is_none());
    }
}
