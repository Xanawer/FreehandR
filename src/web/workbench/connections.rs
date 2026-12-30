//! Saved services and their model lists. Config and credentials have separate files. Fetching settings
//! or listing models must never change the active profile.
use super::{
    advanced::{self, require},
    *,
};
use crate::{
    models, pyjson,
    runtime::{
        agent::plan_signs,
        auth::{external, method::Method, oauth::OAuth},
        cliproxy,
        providers::{self, ANTHROPIC, CHAT, COPILOT, RESPONSES},
    },
};
use std::collections::HashSet;

fn provider(cfg: &Obj) -> &str {
    cfg.get("provider").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(RESPONSES)
}
fn key_env(cfg: &Obj) -> String {
    cfg.get("gateway")
        .and_then(|gw| gw.get("api_key_env"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| providers::key_env(cfg, provider(cfg)))
        .unwrap_or_default()
}
struct CredContext {
    auth_data: std::sync::Arc<Obj>,
    google_problem: Option<Option<String>>,
    copilot_ready: Option<bool>,
}

impl CredContext {
    fn new() -> Self {
        Self { auth_data: auth::Store::default().load_arc(), google_problem: None, copilot_ready: None }
    }
    fn has_oauth(&self, p: OAuth) -> bool {
        let Some(rec) = self.auth_data.get("oauth").and_then(|o| o.get(p.id())) else {
            return false;
        };
        if p == OAuth::ClaudeCode {
            rec.get("binary").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
        } else {
            util::truthy(rec.get("refresh_token"))
        }
    }
    fn has_login(&self) -> bool {
        let active = self.auth_data.get("active").and_then(Value::as_str);
        let acct = active.and_then(|a| self.auth_data.get("accounts")?.get(a));
        acct.is_some_and(|a| util::truthy(a.get("refresh_token")))
    }
    fn has_api_key(&self, env: &str) -> bool {
        self.auth_data
            .get("api_keys")
            .and_then(Value::as_object)
            .and_then(|m| m.get(env))
            .and_then(Value::as_str)
            .is_some_and(|v| !v.is_empty())
    }
    fn google(&mut self) -> Option<&str> {
        self.google_problem.get_or_insert_with(auth::google_problem).as_deref()
    }
    fn copilot(&mut self) -> bool {
        *self.copilot_ready.get_or_insert_with(crate::runtime::copilot::ready)
    }
}

fn credential_with(cfg: &Obj, ctx: &mut CredContext) -> Value {
    let mode = cfg.get("auth").and_then(Value::as_str).unwrap_or("auto");
    if let Some(p) = OAuth::from_id(mode) {
        let ready = OAuth::selected(cfg).is_ok() && ctx.has_oauth(p);
        return json!({"source":if ready{"sign-in"}else{""},"ready":ready,"variable":"","saved":false});
    }
    let method = Method::of(cfg).unwrap_or(Method::None);
    if let Some(label) = method.external_label(cfg) {
        let problem = method.external_problem(cfg);
        return json!({"source":if problem.is_none(){"sign-in"}else{""},"ready":problem.is_none(),"variable":"",
            "saved":false,"label":label,"problem":problem});
    }
    let env = key_env(cfg);
    let saved = !env.is_empty() && ctx.has_api_key(&env);
    if cliproxy::active(cfg) {
        let source = cliproxy::credential().map(|(_, source)| source).unwrap_or_default();
        return json!({"source":source,"variable":env,"ready":!source.is_empty(),"saved":saved,"cliproxy":true});
    }
    if mode == "google" {
        let ready = ctx.google().is_none();
        return json!({"source":if ready{"sign-in"}else{""},"ready":ready,"variable":"","saved":false});
    }
    if provider(cfg) == COPILOT {
        let ready = ctx.copilot();
        return json!({"source":if ready{"sign-in"}else{""},"ready":ready,"variable":"COPILOT_GITHUB_TOKEN",
            "saved":false});
    }
    let source = if mode == "none" {
        "none"
    } else if plan_signs(cfg) {
        if ctx.has_login() {
            "sign-in"
        } else {
            ""
        }
    } else if !env.is_empty() && std::env::var_os(&env).is_some_and(|v| !v.is_empty()) {
        "environment"
    } else if saved {
        "saved"
    } else {
        ""
    };
    json!({"source":source,"variable":env,"ready":!source.is_empty(),"saved":saved})
}

pub(in crate::web) fn credential(cfg: &Obj) -> Value {
    credential_with(cfg, &mut CredContext::new())
}

fn preset(svc: &session::Service, ctx: &mut CredContext) -> Value {
    let mut cfg = json!({"provider":svc.provider,"auth":svc.auth.unwrap_or("api_key")});
    for (k, v) in [("api_key_env", svc.api_key_env), ("api_base", svc.api_base), ("model", svc.model)] {
        if let Some(value) = v {
            cfg[k] = json!(value);
        }
    }
    if let Ok(extra) = session::service_settings(svc.name, &[], None) {
        cfg.as_object_mut().unwrap().extend(extra);
    }
    let mut value = json!({"id":svc.name,"name":svc.label,"config":cfg});
    let mut places = Obj::new();
    for (key, inv) in session::service_places(svc.name) {
        if let Some((regex, what)) = session::place_rule(&key) {
            let pattern = regex.as_str().trim_start_matches('^').trim_end_matches('$');
            places.insert(key, json!({"value":inv,"pattern":pattern,"what":what}));
        }
    }
    if !places.is_empty() {
        value["places"] = Value::Object(places);
        value["address"] = json!(svc.api_base);
    }
    if svc.deployment {
        value["deployment"] = json!(true);
    }
    if let Some(mode) = svc.sign_in {
        let missing = match mode {
            "aws" => external::aws_missing(""),
            _ => external::azure_missing(""),
        };
        value["sign_in"] = json!({"auth":mode,"problem":missing});
    }
    if svc.auth == Some("google") {
        value["signin"] = json!(ctx.google().unwrap_or_default());
    }
    value
}

fn read() -> Result<Obj> {
    let mut data = session::read_settings().map_err(Error::refused)?;
    session::materialize(&mut data).map_err(|e| problem(400, &e))?;
    Ok(data)
}

pub(super) fn overview() -> Result<Value> {
    let data = read()?;
    let mut ctx = CredContext::new();
    let mut presets = vec![
        json!({"id":"custom","name":"Custom compatible service","config":{"provider":CHAT,"auth":"api_key"}}),
        json!({"id":"copilot","name":"GitHub Copilot","config":{"provider":COPILOT,"auth":"auto"}}),
        json!({"id":"chatgpt","name":"ChatGPT sign-in","config":{"provider":RESPONSES,"auth":"chatgpt"}}),
        json!({"id":"cliproxy","name":"CLIProxy","config":models::proxy_preset()}),
        json!({"id":"ollama","name":"Ollama (local)","config":{"provider":CHAT,
            "api_base":"http://localhost:11434/v1","auth":"none"}}),
        json!({"id":"lmstudio","name":"LM Studio (local)","config":{"provider":CHAT,
            "api_base":"http://localhost:1234/v1","auth":"none"}}),
    ];
    for p in OAuth::ALL {
        let mut cfg = session::oauth_settings(p);
        cfg.insert("provider".into(), json!(p.provider()));
        presets.push(json!({"id":p.id(),"name":p.label(),"config":cfg,"ready":ctx.has_oauth(p)}));
    }
    presets.extend(session::services().iter().map(|svc| preset(svc, &mut ctx)));
    let mut items = vec![];
    for (id, p) in data["connections"].as_object().unwrap() {
        let cfg = p["config"].as_object().unwrap();
        items.push(json!({"id":id,"name":p["name"],"config":cfg,"credential":credential_with(cfg, &mut ctx),
            "default_model":session::default_model(provider(cfg)),
            "icon":Some(&p["icon"]).filter(|icon| valid_icon(icon)),"models":p["models"].as_array()}));
    }
    Ok(json!({"active":data["active_connection"],"items":items,"presets":presets}))
}

/// A connection's own badge: one or two characters on a color.
fn valid_icon(icon: &Value) -> bool {
    let letters = |text: &str| {
        (1..=2).contains(&text.chars().count()) && !text.chars().any(|c| c.is_control() || c.is_whitespace())
    };
    let color = |text: &str| {
        text.strip_prefix('#').is_some_and(|hex| hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    icon.as_object().is_some_and(|fields| fields.len() == 2)
        && icon["text"].as_str().is_some_and(letters)
        && icon["color"].as_str().is_some_and(color)
}

fn validate(v: &Value) -> Result<Obj> {
    let allowed = session::connection_settings();
    let fields = v
        .as_object()
        .filter(|o| o.keys().all(|k| allowed.contains(&k.as_str())))
        .ok_or_else(|| problem(400, "Unknown connection setting."))?;
    require(pyjson::dumps(v).len() <= 100_000, "Connection is too large.")?;
    advanced::validate(fields)?;
    let mut cfg = fields.clone();
    cfg.retain(|_, v| !v.is_null());
    cfg.entry("provider").or_insert(json!(RESPONSES));
    OAuth::selected(&cfg).map_err(|e| Error::bad(&e.to_string()))?;
    let name = provider(&cfg);
    let mode = cfg.get("auth").and_then(Value::as_str).unwrap_or("auto");
    let gateway = util::truthy(cfg.get("gateway"));
    let base = cfg.get("api_base").and_then(Value::as_str).unwrap_or("").trim_end_matches('/');
    require(
        mode != "none" || name != ANTHROPIC,
        "Anthropic Messages needs Claude OAuth, Google Cloud sign-in or an API key.",
    )?;
    if name == COPILOT {
        require(
            mode == "auto"
                && !gateway
                && !util::truthy(cfg.get("request_extra"))
                && !util::truthy(cfg.get("max_output_tokens"))
                && (base.is_empty() || base == "https://api.githubcopilot.com"),
            "Copilot uses the official SDK sign-in, not a custom API.",
        )?;
    }
    if mode == "google" {
        require(
            matches!(name, CHAT | ANTHROPIC) && !gateway,
            "The Google Cloud sign-in is for Vertex AI's Chat Completions or Claude.",
        )?;
        require(
            name != ANTHROPIC || providers::anthropic::vertex_base(base),
            "Claude on Vertex AI is reached at https://aiplatform.googleapis.com/v1/\
            projects/<project>/locations/<location>.",
        )?;
    }
    if mode == "chatgpt" {
        require(
            name == RESPONSES && !gateway && (base.is_empty() || base == providers::defaults(RESPONSES).0),
            "ChatGPT sign-in requires the official OpenAI Responses endpoint.",
        )?;
    }
    if !base.is_empty() {
        require(!base.contains('{'), "Fill in the region, resource or project in the service's address.")?;
        cfg.insert("api_base".into(), json!(endpoint(base)?));
    }
    Ok(cfg)
}

pub(in crate::web) fn clean_models(v: &Value) -> Result<Vec<String>> {
    let invalid = || problem(400, "models is a list of model IDs.");
    let mut seen = HashSet::new();
    let mut names = vec![];
    for entry in v.as_array().ok_or_else(invalid)? {
        let text = entry.as_str().ok_or_else(invalid)?.trim();
        if text.is_empty() {
            continue;
        }
        let n = text.chars().count();
        require(n <= 1000, &format!("Each model ID is 1-1000 characters (got {n})."))?;
        require(
            !text.chars().any(|c| c < ' ' || c == '\x7f'),
            "Each model ID must be a single line without control characters.",
        )?;
        if seen.insert(text) {
            names.push(text.to_string());
        }
    }
    let n = names.len();
    require(n <= 1000, &format!("models is a list of up to 1000 model IDs (got {n})."))?;
    let size = pyjson::dumps(&json!(names)).len();
    require(size <= 100000, &format!("models is a list whose JSON is up to 100000 characters (got {size})."))?;
    Ok(names)
}

fn usable(cfg: &Obj) -> Result<()> {
    require(
        util::truthy(cfg.get("model")) || !session::default_model(provider(cfg)).is_null(),
        "Choose a default model before using this connection for new conversations.",
    )
}

fn save(data: &mut Obj, id: &str, d: &Value) -> Result<bool> {
    let mut cfg = validate(&d["config"])?;
    let mut title = s(d, "name").trim();
    if let Some(preset) = d.get("preset") {
        let Some((current, changes)) = data["connections"].get(id).zip(preset.as_object()) else {
            return Err(problem(400, "Choose an existing connection and a service preset."));
        };
        let old = current["config"].as_object().unwrap();
        if session::identity(old) != session::identity(&cfg) {
            return Err(problem(409, "Connection changed. Reopen Models and try again."));
        }
        title = s(current, "name");
        // Only change fields left untouched since the form opened, even when sign-in took several minutes.
        let mut merged = old.clone();
        for (key, value) in changes {
            if old.get(key) == cfg.get(key) {
                merged.insert(key.clone(), value.clone());
            }
        }
        cfg = validate(&Value::Object(merged))?;
    }
    require(!title.is_empty() && title.chars().count() <= 80, "Name the connection (1–80 characters).")?;
    let key = d["key"].as_str().map(str::trim);
    let remove = d["remove_key"] == true;
    require(
        d["key"].is_null() || key.is_some_and(|k| !k.is_empty() && k.chars().count() <= 20_000),
        "Invalid API key.",
    )?;
    require(
        (key.is_none() && !remove) || provider(&cfg) != COPILOT,
        "Use GitHub Copilot sign-in instead of saving an API key.",
    )?;
    let mode = cfg.get("auth").and_then(Value::as_str).unwrap_or("");
    let keyless = OAuth::from_id(mode).is_some() || Method::external(mode).is_some();
    require(!keyless || (key.is_none() && !remove), "This sign-in does not use a saved API key.")?;
    require(key.is_none() || !remove, "Choose either replacing or removing the key.")?;
    if data["active_connection"] == id || d["default"] == true {
        usable(&cfg)?;
    }
    let profiles = data["connections"].as_object().unwrap();
    let previous = profiles.get(id);
    advanced::signing(&mut cfg, previous.and_then(|p| p["config"].as_object()))?;
    require(previous.is_some() || profiles.len() < 100, "At most 100 connections may be saved.")?;
    if !util::truthy(cfg.get("api_key_env"))
        && !util::truthy(cfg.get("gateway"))
        && id != "current"
        && !keyless
        && provider(&cfg) != COPILOT
        && cfg.get("auth").and_then(Value::as_str) != Some("google")
    {
        cfg.insert("api_key_env".into(), json!(format!("FREEHAND_CONNECTION_{}_API_KEY", id.to_ascii_uppercase())));
    }
    let check = key.is_some()
        || remove
        || previous
            .and_then(|p| p["config"].as_object())
            .is_none_or(|old| session::identity(old) != session::identity(&cfg));
    if key.is_some() || remove {
        let env = key_env(&cfg);
        require(!env.is_empty(), "Name the environment variable that holds the key for this address.")?;
        auth::Store::default().set_api_key(&env, key)?;
    }
    let mut profile = json!({"name":title,"config":cfg});
    if let Some(names) = previous.and_then(|p| p["models"].as_array()).filter(|a| !a.is_empty()) {
        profile["models"] = json!(names);
    }
    let icon = &data["connections"][id]["icon"];
    if valid_icon(icon) {
        profile["icon"] = icon.clone();
    }
    if data["active_connection"] == id {
        for k in session::connection_settings() {
            data.remove(k);
        }
        data.extend(cfg);
    }
    data["connections"][id] = profile;
    if d["default"] == true {
        session::activate(data, id);
    }
    Ok(check)
}

pub(super) fn mutate(d: &Value) -> Result<Value> {
    let op = d.get("operation").map_or("save", |v| v.as_str().unwrap_or(""));
    require(matches!(op, "save" | "activate" | "delete" | "models" | "icon"), "Unknown connection operation.")?;
    for flag in ["default", "remove_key", "confirm"] {
        require(d.get(flag).is_none_or(Value::is_boolean), &format!("{flag} must be true or false."))?;
    }
    let cid = d["id"].as_str();
    require(
        d["id"].is_null()
            || cid.is_some_and(|id| {
                (1..=80).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            }),
        "Invalid connection ID.",
    )?;
    // Check a new local pool before taking the settings lock or replacing a working default.
    let mut checked;
    let d = if op == "save" && cid.is_none() && d["config"].as_object().is_some_and(cliproxy::active) {
        let cfg = validate(&d["config"])?;
        let names = models::discover(&cfg).map_err(|e| Error::new(502, &e.message))?;
        checked = d.clone();
        if !util::truthy(cfg.get("model")) {
            checked["config"]["model"] = json!(names[0]);
        }
        &checked
    } else {
        d
    };
    let _lock = session::settings_lock()?;
    let mut data = read()?;
    if cid.is_some_and(|id| data["connections"].get(id).is_none()) {
        return Err(problem(404, "Connection not found."));
    }
    if cid.is_none() && op != "save" {
        return Err(if op == "delete" {
            problem(409, "Choose another default connection before deleting this one.")
        } else {
            problem(400, "Choose a connection.")
        });
    }
    let id = cid.map(str::to_string).unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string()[..12].into());
    let mut check = false;
    match op {
        "save" => check = save(&mut data, &id, d)?,
        "activate" => {
            let cfg = data["connections"][&id]["config"].as_object_mut().unwrap();
            if !d["model"].is_null() {
                let model = s(d, "model").trim();
                require(!model.is_empty() && model.chars().count() <= 200, "Choose a model (1–200 characters).")?;
                cfg.insert("model".into(), json!(model));
            }
            usable(cfg)?;
            session::activate(&mut data, &id);
        }
        "icon" => {
            let icon = d.get("icon").filter(|icon| icon.is_null() || valid_icon(icon));
            let icon = icon.ok_or_else(|| problem(400, "Choose one or two characters and a background color."))?;
            let profile = data["connections"][&id].as_object_mut().unwrap();
            if icon.is_null() {
                profile.shift_remove("icon");
            } else {
                profile.insert("icon".into(), icon.clone());
            }
        }
        "models" => {
            let names = clean_models(&d["models"])?;
            let profile = data["connections"][&id].as_object_mut().unwrap();
            if names.is_empty() {
                profile.remove("models");
            } else {
                profile.insert("models".into(), json!(names));
            }
        }
        _ => {
            if data["active_connection"] == id {
                return Err(problem(409, "Choose another default connection before deleting this one."));
            }
            require(d["confirm"] == true, "Confirm connection removal.")?;
            data["connections"].as_object_mut().unwrap().remove(&id);
        }
    }
    session::write_settings(&data).map_err(|_| {
        problem(
            500,
            "Could not save the connection. \
        A submitted credential change may already be saved; check disk permissions and try again.",
        )
    })?;
    Ok(json!({"id":id,"ok":true,"check_required":check}))
}

pub(in crate::web) fn picker(id: &str, cwd: &Path) -> Result<Obj> {
    let data = read()?;
    let profile = data["connections"][id]["config"].as_object().ok_or_else(|| problem(404, "Connection not found."))?;
    let name = provider(profile);
    let mut overrides = Obj::new();
    overrides.insert("provider".into(), json!(name));
    let mut cfg = session::new_config(cwd, true, &overrides);
    for key in session::connection_settings().into_iter().chain(["accounts", "model_defaults", "connection_id"]) {
        cfg.remove(key);
    }
    cfg.insert("provider".into(), json!(name));
    cfg.insert("api_base".into(), json!(providers::defaults(name).0));
    cfg.insert("api_key_env".into(), Value::Null);
    cfg.insert("auth".into(), json!("auto"));
    cfg.insert("gateway".into(), Value::Null);
    cfg.extend(profile.clone());
    cfg.insert("api_key_env".into(), json!(providers::key_env(&cfg, name)));
    cfg.entry("model").or_insert_with(|| session::default_model(name));
    if let Some(gw) = profile.get("gateway").and_then(Value::as_object) {
        cfg.extend(session::gateway_route(
            profile.get("model").and_then(Value::as_str).unwrap_or(session::DEFAULT_MODEL),
            gw,
        ));
    }
    cfg.insert("connection_id".into(), json!(id));
    Ok(cfg)
}

pub(super) fn discover(d: &Value, cwd: &Path) -> Result<Value> {
    let cfg = picker(s(d, "id"), cwd)?;
    let names =
        models::discover(&cfg).map_err(|e| Error::new(502, &e.message).code(&format!("discovery_{}", e.code)))?;
    let cache = session::models_cache();
    let metadata = names
        .iter()
        .map(|name| (name.clone(), Value::Object(session::model_metadata(name, cache.get("models")))))
        .collect::<Obj>();
    Ok(json!({"models":names,"current":cfg.get("model"),"metadata":metadata}))
}
