//! Only explicitly supported settings can be changed by the browser, and the entire patch validates first.
use super::*;
use crate::{
    mcp, pyjson,
    runtime::{agent, auth::method::Method, compaction, providers},
};
use std::io::Write;
const FIELDS: &[&str] = &[
    "provider",
    "model",
    "api_base",
    "api_key_env",
    "auth",
    "auth_source",
    "reasoning_effort",
    "gateway",
    "request_extra",
    "bash_timeout_s",
    "retry_budget_s",
    "shell_environment_policy",
    "request_max_retries",
    "stream_max_retries",
    "unbounded_connection_retries",
    "stream_idle_timeout_ms",
    "compaction",
    "context_window",
    "max_output_tokens",
    "model_options",
    "service_tier",
];
const PROVIDERS: &[&str] = &[providers::RESPONSES, providers::CHAT, providers::ANTHROPIC, providers::COPILOT];

pub(super) fn require(ok: bool, msg: &str) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(problem(400, msg))
    }
}

fn variable(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn gateway(v: &Value) -> Result<()> {
    require(
        v.as_object().is_some_and(|o| {
            o.keys().all(|k| {
                matches!(k.as_str(), "api_base" | "api_key_env" | "accounts" | "anthropic_api_base" | "model_providers")
            })
        }),
        "Gateway uses api_base, api_key_env, accounts, anthropic_api_base and model_providers.",
    )?;
    session::validate_model_providers(v).map_err(Error::bad)?;
    endpoint(s(v, "api_base"))?;
    if v.get("anthropic_api_base").is_some() {
        endpoint(s(v, "anthropic_api_base"))?;
    }
    if let Some(accounts) = v.get("accounts") {
        require(
            accounts.as_object().is_some_and(|o| o.len() <= 100 && o.values().all(Value::is_string)),
            "Gateway accounts must map model prefixes to account names.",
        )?;
    }
    require(
        v.get("api_key_env").is_none_or(|k| variable(k.as_str().unwrap_or(""))),
        "Choose the environment variable containing the gateway key.",
    )
}

pub(super) fn validate(values: &Obj) -> Result<()> {
    for (k, v) in values {
        if v.is_null() {
            continue;
        }
        let text = v.as_str().unwrap_or_default();
        let integer = |min, max| v.as_i64().is_some_and(|i| (min..=max).contains(&i));
        match k.as_str() {
            "compaction" => compaction::validate(Some(v)).map_err(|e| problem(400, &e))?,
            "api_base" => {
                endpoint(text)?;
            }
            "gateway" => gateway(v)?,
            "provider" => require(PROVIDERS.contains(&text), "Unknown provider.")?,
            "auth" => require(
                matches!(text, "auto" | "chatgpt" | "api_key" | "bearer" | "google" | "none")
                    || Method::external(text).is_some()
                    || auth::oauth::OAuth::from_id(text).is_some(),
                "Unknown authentication method.",
            )?,
            "auth_source" => require(
                (1..=1000).contains(&text.chars().count())
                    && !text.starts_with('-')
                    && !text.chars().any(char::is_control),
                "auth_source is the AWS profile, the Microsoft Entra tenant or the key command: one line.",
            )?,
            "api_key_env" => require(variable(text), "Choose the environment variable containing the API key.")?,
            "service_tier" => require(
                !text.is_empty() && text.chars().count() <= 100 && !text.contains(char::is_whitespace),
                "Service tier must be a nonempty name, or null to leave it unspecified.",
            )?,
            "context_window" | "max_output_tokens" => {
                require(integer(1, 100_000_000), &format!("Invalid {k} token limit."))?
            }
            "model_options" => {
                let options = v
                    .as_object()
                    .filter(|o| o.len() <= 200)
                    .ok_or_else(|| problem(400, "Model options must be an object of model IDs."))?;
                for (model, value) in options {
                    let fields = value
                        .as_object()
                        .filter(|o| {
                            !model.is_empty()
                                && model.chars().count() <= 1000
                                && o.keys().all(|f| {
                                    matches!(
                                        f.as_str(),
                                        "context_window"
                                            | "max_output_tokens"
                                            | "reasoning_effort"
                                            | "request_extra"
                                            | "service_tier"
                                    )
                                })
                        })
                        .ok_or_else(|| problem(400, "Invalid model options."))?;
                    validate(fields)?;
                }
            }
            "request_extra" | "shell_environment_policy" => {
                require(v.is_object(), &format!("{k} must be a JSON object."))?
            }
            "retry_budget_s" => require(
                v.as_f64().is_some_and(|n| n.is_finite() && n >= 0.),
                "retry_budget_s must be 0 or more seconds.",
            )?,
            "bash_timeout_s" => require(
                v.as_f64().is_some_and(|n| (1.0..=86400.).contains(&n)),
                &format!("{k} must be 1–86400 seconds."),
            )?,
            "request_max_retries" | "stream_max_retries" => {
                require(integer(0, 100), &format!("{k} must be 0–100 retries."))?
            }
            "stream_idle_timeout_ms" => {
                require(integer(1, 86_400_000), &format!("{k} must be 1–86400000 milliseconds."))?
            }
            "unbounded_connection_retries" => require(v.is_boolean(), &format!("{k} must be true or false."))?,
            _ => require(v.is_string() && text.chars().count() <= 1000, &format!("Invalid {k}."))?,
        }
    }
    Ok(())
}

/// A sign-in of another tool goes only where it belongs. The page may keep a connection that runs a command, but
/// neither set the command nor point its key at another address: a web request must not choose what runs here.
pub(super) fn signing(cfg: &mut Obj, before: Option<&Obj>) -> Result<()> {
    let Some(method) = cfg.get("auth").and_then(Value::as_str).and_then(Method::external) else {
        cfg.remove("auth_source");
        return Ok(());
    };
    require(!util::truthy(cfg.get("gateway")), "A cloud sign-in or a key command cannot be used with a gateway.")?;
    if let Some(e) = method.address_problem(cfg) {
        return Err(problem(400, &e));
    }
    cfg.remove("api_key_env"); // it would only be a second, unused way to pay
    let route = |cfg: &Obj| {
        let (provider, base, _, mode, _) = session::identity(cfg);
        (provider, base, mode)
    };
    require(
        method != Method::Command || before.is_some_and(|old| route(old) == route(cfg)),
        "Set a key command in a terminal: `freehand login SERVICE --key-command CMD`.",
    )
}

pub(super) fn get() -> Result<Value> {
    let mut values = session::read_settings().map_err(Error::refused)?;
    values.retain(|k, _| FIELDS.contains(&k.as_str()));
    let models = PROVIDERS.iter().map(|p| (p.to_string(), session::default_model(p))).collect::<Obj>();
    Ok(json!({"values":values,"defaults":{"models":models,
        "reasoning_effort":agent::default_config().get("reasoning_effort")},"providers":PROVIDERS}))
}

pub(super) fn save(data: &Value) -> Result<Value> {
    let values = data["values"]
        .as_object()
        .filter(|o| o.keys().all(|k| FIELDS.contains(&k.as_str())))
        .ok_or_else(|| problem(400, "Unknown advanced setting."))?;
    require(pyjson::dumps(&data["values"]).len() <= 100_000, "Settings are too large.")?;
    validate(values)?;
    let _lock = session::settings_lock()?;
    let mut cfg = session::read_settings().map_err(Error::refused)?;
    let before = cfg.clone();
    if values.get("auth").is_some_and(|v| Some(v) != before.get("auth")) {
        cfg.remove("auth_source"); // one sign-in's profile is not the next one's
    }
    for (k, v) in values {
        if v.is_null() {
            cfg.remove(k);
        } else {
            cfg.insert(k.clone(), v.clone());
        }
    }
    auth::oauth::OAuth::selected(&cfg).map_err(|e| Error::bad(&e.to_string()))?;
    signing(&mut cfg, Some(&before))?;
    session::sync_connection(&mut cfg);
    session::write_settings(&cfg)?;
    Ok(json!({"ok":true}))
}

pub(super) fn key(d: &Value) -> Result<Value> {
    let name = s(d, "name");
    require(
        variable(name) && name.len() <= 101 && !name.chars().any(|c| c.is_ascii_lowercase()),
        "Use an uppercase environment-variable name, such as CUSTOM_API_KEY.",
    )?;
    let key = d["key"].as_str().map(str::trim);
    require(
        d["key"].is_null() || key.is_some_and(|k| !k.is_empty() && k.chars().count() <= 20000),
        "Invalid API key.",
    )?;
    auth::Store::default().set_api_key(name, key)?;
    Ok(json!({"ok":true}))
}

pub(super) fn skills() -> Result<Value> {
    let root = auth::home().join("skills");
    let mut items = vec![];
    if !root.is_symlink() {
        for entry in fs::read_dir(root).into_iter().flatten().flatten() {
            if !entry.file_type().is_ok_and(|v| v.is_dir()) {
                continue;
            }
            let path = entry.path().join("SKILL.md");
            let Ok(raw) = crate::web::files::read(&path, 1_000_000, "Skill too large.") else {
                continue;
            };
            if let Ok(text) = std::str::from_utf8(&raw) {
                items.push(json!({"name":entry.file_name().to_string_lossy(),"text":text,"path":path}));
            }
        }
    }
    items.sort_by(|a, b| s(a, "name").cmp(s(b, "name")));
    Ok(json!({"items":items}))
}

pub(super) fn skill(d: &Value) -> Result<Value> {
    let name = s(d, "name");
    require(
        mcp::valid_name(name) && name.len() <= 81,
        "Use letters, numbers, dots, underscores or dashes for the skill name.",
    )?;
    let root = auth::home().join("skills");
    let dir = root.join(name);
    require(!root.is_symlink() && !dir.is_symlink(), "Invalid skill folder.")?;
    let file = dir.join("SKILL.md");
    require(!file.is_symlink(), "A linked skill cannot be edited here.")?;
    if d["remove"] == true {
        require(d["confirm"] == true, "Confirm removal.")?;
        fs::remove_file(&file)?;
    } else {
        let text = s(d, "text");
        require(!text.is_empty() && text.len() <= 1_000_000, "Skill text is empty or too large.")?;
        fs::create_dir_all(&dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(text.as_bytes())?;
        if d["replace"] == true {
            tmp.persist(file).map_err(|e| e.error)?;
        } else {
            tmp.persist_noclobber(file).map_err(|e| {
                if e.error.kind() == std::io::ErrorKind::AlreadyExists {
                    problem(409, "This skill exists. Confirm replacement.")
                } else {
                    e.error.into()
                }
            })?;
        }
    }
    Ok(json!({"ok":true}))
}
