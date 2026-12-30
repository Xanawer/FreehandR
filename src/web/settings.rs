//! Settings and sign-in use the same private store and connection profiles as the terminal. The page
//! receives sources and variable names, never the saved keys or the contents of sign-in records.
use super::{workbench::connections, Error, Hub, Result};
use crate::runtime::auth::oauth::OAuth;
use crate::{
    mcp,
    runtime::{
        agent::{self, VERSION},
        auth, copilot, providers, tuning,
    },
    session,
    util::{self, s, Obj},
};
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Duration,
};

const SIMPLE: &[&str] = &[
    "show_thinking",
    "web_theme",
    "notify",
    "progress_updates",
    "request_user_input",
    "next_question",
    "session_titles",
];
fn preference(d: &Value) -> Result<()> {
    let (key, value) = (s(d, "key"), &d["value"]);
    if matches!(key, "rtk" | "pxpipe" | "telemetry") {
        let on = value.as_bool().ok_or_else(|| Error::bad("Expected true or false."))?;
        return tuning::Tuning::save(
            (key == "rtk").then_some(on),
            (key == "pxpipe").then_some(on),
            (key == "telemetry").then_some(on),
        )
        .map_err(Error::refused);
    }
    let valid = match key {
        "show_thinking" => matches!(value.as_str(), Some("titles" | "full" | "off")),
        "web_theme" => matches!(value.as_str(), Some("system" | "light" | "dark")),
        "notify" => matches!(value.as_str(), Some("bell" | "system" | "off")),
        "session_titles" => value.as_str().is_some_and(|v| session::TITLE_MODES.contains(&v)),
        "progress_updates" | "request_user_input" | "next_question" => value.is_boolean(),
        _ => false,
    };
    if !valid && !(value.is_null() && SIMPLE.contains(&key)) {
        return Err(Error::bad(&format!("{key} cannot be set to that here.")));
    }
    let _lock = session::settings_lock()?;
    let mut data = session::read_settings().map_err(Error::refused)?;
    if value.is_null() {
        data.remove(key);
    } else {
        data.insert(key.into(), value.clone());
    }
    session::write_settings(&data)?;
    Ok(())
}

pub(super) fn credentials() -> Vec<Value> {
    let store = auth::Store::default();
    let account = store.active().unwrap_or_default();
    let signed = util::truthy(account.get("refresh_token"));
    let detail = account.get("email").or_else(|| account.get("plan")).and_then(Value::as_str).unwrap_or("");
    let ready = copilot::ready();
    let mut rows = vec![
        json!({"id":"chatgpt","name":"ChatGPT","label":"ChatGPT","present":signed,"primary":true,
            "source":if signed{"sign-in"}else{""},"detail":if signed{detail}else{""},
            "plan_usage":signed && util::truthy(account.get("plan_usage"))}),
        json!({"id":"copilot","name":"GitHub Copilot","label":"GitHub Copilot","present":ready,
            "primary":true,"provider":providers::COPILOT,"source":if ready{"sign-in"}else{""},
            "detail":s(&copilot::cached_status(),"login")}),
    ];
    for p in OAuth::ALL {
        let ready = store.has_oauth(p);
        rows.push(json!({"id":p.id(),"name":p.label(),"label":p.label(),"provider":p.provider(),
            "primary":true,"present":ready,"source":if ready{"sign-in"}else{""},"detail":""}));
    }
    let saved = store.api_keys();
    for svc in session::services() {
        let Some(env) = svc.api_key_env else {
            continue;
        };
        let source = if std::env::var_os(env).is_some_and(|v| !v.is_empty()) {
            "environment"
        } else if saved.contains_key(env) {
            "saved"
        } else {
            ""
        };
        rows.push(json!({"id":svc.name,"name":svc.label,"label":format!("{} API key",svc.label),
            "provider":svc.provider,"detail":env,"source":source,"present":!source.is_empty(),
            "primary":matches!(svc.name,"openai"|"anthropic")}));
    }
    let google = auth::google_problem().is_none();
    for svc in session::services().iter().filter(|s| s.auth == Some("google")) {
        rows.push(json!({"id":svc.name,"name":svc.label,"label":svc.label,"provider":svc.provider,
            "present":google,"source":if google{"sign-in"}else{""},"detail":"Google Cloud sign-in","primary":false}));
    }
    rows
}

fn current(cfg: &Obj) -> Option<&'static str> {
    if util::truthy(cfg.get("gateway")) {
        return None;
    }
    if let Ok(Some(p)) = OAuth::selected(cfg) {
        return Some(p.id());
    }
    let (provider, base, _, _, _) = session::identity(cfg);
    if provider == providers::COPILOT {
        return Some("copilot");
    }
    if provider == providers::RESPONSES && base == providers::defaults(&provider).0.trim_end_matches('/') {
        return Some(if agent::plan_signs(cfg) { "chatgpt" } else { "openai" });
    }
    crate::services::service_of(&provider, &base).map(|s| s.name)
}

fn builtin(service: &str) -> Result<(&'static str, Obj)> {
    let mut extra = Obj::new();
    if let Some(p) = OAuth::from_id(service) {
        return Ok((p.provider(), session::oauth_settings(p)));
    }
    match service {
        "copilot" => Ok((providers::COPILOT, extra)),
        "chatgpt" | "openai" => {
            extra.insert("auth".into(), json!(if service == "chatgpt" { "auto" } else { "api_key" }));
            Ok((providers::RESPONSES, extra))
        }
        _ => {
            let svc = session::service(service)
                .filter(|s| s.api_key_env.is_some())
                .ok_or_else(|| Error::bad(&format!("Unknown service '{service}'.")))?;
            let extra = session::service_settings(service, &[], None)
                .map_err(|e| Error::bad(&format!("{e} Add it in Settings → Models.")))?;
            Ok((svc.provider, extra))
        }
    }
}

fn save_key(service: &str, d: &Value) -> Result<()> {
    let key = s(d, "key").trim();
    let env = session::service(service)
        .and_then(|s| s.api_key_env)
        .filter(|_| !key.is_empty())
        .ok_or_else(|| Error::bad("No key was given."))?;
    let store = auth::Store::default();
    let others = store.has_login() || credentials().iter().any(|r| r["present"] == true);
    let preset = if d["default"] == true || !others { Some(builtin(service)?) } else { None };
    store.set_api_key(env, Some(key))?;
    if let Some((provider, extra)) = preset {
        session::set_default_provider(provider, &extra).map_err(Error::refused)?;
    }
    Ok(())
}

fn sign_out(service: &str) -> Result<()> {
    let store = auth::Store::default();
    if let Some(env) = session::service(service).and_then(|s| s.api_key_env) {
        store.set_api_key(env, None)?;
    } else if let Some(p) = OAuth::from_id(service) {
        store.remove_oauth(p)?;
    } else if service == "chatgpt" {
        auth::logout(&store);
    } else if service == providers::COPILOT {
        copilot::logout().map_err(|e| Error::bad(&e))?;
    } else {
        return Err(Error::bad("There is no such credential."));
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct SignIn {
    state: Arc<Mutex<Value>>,
    cancel: Arc<AtomicBool>,
}
impl SignIn {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
    fn copilot(&mut self, agreed: bool) -> Result<Value> {
        if !copilot::available() {
            return Err(Error::bad(copilot::INSTALL));
        }
        if !agreed {
            return Ok(json!({"signin":{"service":"copilot","consent":copilot::storage(),"url":null,
                "code":null,"error":null,"done":false}}));
        }
        let last = self.view();
        if last["service"] == "copilot"
            && last["done"] != true
            && last["error"].is_null()
            && !self.cancel.load(Ordering::SeqCst)
        {
            return Ok(json!({"signin":last}));
        }
        self.cancel();
        let state = Arc::new(Mutex::new(json!({"service":"copilot","url":null,"code":null,"error":null,"done":false})));
        self.state = state.clone();
        self.cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.cancel.clone();
        let (send, ready) = mpsc::channel();
        std::thread::Builder::new().name("freehand-copilot-signin".into()).spawn(move || {
            let result = copilot::login(&cancel, |url, code| {
                let mut current = state.lock().unwrap();
                current["url"] = json!(url);
                current["code"] = json!(code);
                let _ = send.send(());
            });
            let mut current = state.lock().unwrap();
            match result {
                Ok(_) => current["done"] = json!(true),
                Err(e) => current["error"] = json!(e),
            }
            let _ = send.send(());
        })?;
        let _ = ready.recv_timeout(Duration::from_secs(1));
        Ok(json!({"signin":self.view()}))
    }
    fn start(&mut self, provider: Option<OAuth>) -> Result<Value> {
        let service = provider.map_or("chatgpt", OAuth::id);
        let current = self.view();
        if current["service"] == service
            && current["done"] == false
            && current["error"].is_null()
            && !self.cancel.load(Ordering::SeqCst)
        {
            return Ok(json!({"signin":current}));
        }
        self.cancel();
        let state = Arc::new(Mutex::new(json!({"url":null,"error":null,"done":false,"code":null,"service":service})));
        self.state = state.clone();
        self.cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.cancel.clone();
        let (send, ready) = mpsc::channel();
        std::thread::Builder::new().name("freehand-sign-in".into()).spawn(move || {
            let opened = |url: &str| {
                state.lock().unwrap()["url"] = json!(url);
                let _ = send.send(());
            };
            let cancelled = || cancel.load(Ordering::SeqCst);
            let store = auth::Store::default();
            let result = if provider == Some(OAuth::ClaudeCode) {
                let _ = send.send(());
                auth::claude_code::login(true, &cancelled)
            } else if let Some(p) = provider {
                p.begin(auth::DEFAULT_PORT, false).and_then(|login| {
                    opened(&login.url);
                    login.finish(&store, None, &cancelled)
                })
            } else {
                auth::login_cancelable(
                    &store,
                    false,
                    auth::DEFAULT_PORT,
                    &opened,
                    &|_| {},
                    Duration::from_secs(600),
                    &cancelled,
                )
                .map(|_| ())
            };
            let mut v = state.lock().unwrap();
            match result {
                Ok(_) => v["done"] = json!(true),
                Err(e) => v["error"] = json!(e.to_string()),
            }
            let _ = send.send(());
        })?;
        let _ = ready.recv_timeout(Duration::from_secs(20));
        Ok(json!({"signin":self.state.lock().unwrap().clone()}))
    }
    fn view(&self) -> Value {
        let state = self.state.lock().unwrap();
        json!({"url":state["url"],"error":state["error"],"done":state["done"],
            "code":state["code"],"service":state["service"]})
    }
}

fn split(raw: &str) -> Result<Vec<String>> {
    shlex::split(raw).ok_or_else(|| Error::bad("Check the quotes: No closing quotation"))
}

fn save_mcp(d: &Value) -> Result<()> {
    let name = s(d, "name");
    let _lock = session::settings_lock()?;
    let mut data = session::read_settings().map_err(Error::refused)?;
    let mut servers = data.get("mcp_servers").and_then(Value::as_object).cloned().unwrap_or_default();
    if d["remove"] == true {
        servers.remove(name);
    } else {
        if !mcp::valid_name(name) {
            return Err(Error::bad("A server's name is letters, digits, `_`, `.` and `-`."));
        }
        let (args, pairs) = if d.get("command_line").is_some() || d.get("pairs_line").is_some() {
            let mut pairs = Obj::new();
            for arg in split(s(d, "pairs_line"))? {
                let (k, v) = arg
                    .split_once('=')
                    .filter(|(k, _)| !k.is_empty())
                    .ok_or_else(|| Error::bad("Use NAME=VALUE for each entry."))?;
                pairs.insert(k.into(), json!(v));
            }
            (json!(split(s(d, "command_line"))?), pairs)
        } else {
            let mut pairs = d["pairs"].as_object().cloned().unwrap_or_default();
            pairs.retain(|_, v| v.is_string());
            (d["argv"].clone(), pairs)
        };
        let url = s(d, "url");
        let mut spec;
        if url.starts_with("http://") || url.starts_with("https://") {
            spec = json!({"url":url});
            if !pairs.is_empty() {
                spec["headers"] = json!(pairs);
            }
        } else if let Some(a) = args.as_array().filter(|a| !a.is_empty() && a.iter().all(Value::is_string)) {
            spec = json!({"command":a[0],"args":&a[1..]});
            if !pairs.is_empty() {
                spec["env"] = json!(pairs);
            }
        } else {
            return Err(Error::bad("Give the command that starts the server, or its http(s) address."));
        }
        servers.insert(name.into(), spec);
    }
    data.insert("mcp_servers".into(), Value::Object(servers));
    session::write_settings(&data)?;
    Ok(())
}

pub(super) fn tools(name: &str) -> Result<Value> {
    let servers = mcp::servers(&session::load_settings());
    let spec = servers.get(name).ok_or_else(|| Error::new(404, "No such MCP server."))?;
    let tools = mcp::Client::open(name, spec, 30., Arc::default())
        .and_then(|mut c| c.tools())
        .map_err(|e| Error::new(502, &format!("{name}: {e}")))?;
    let tools = tools
        .iter()
        .map(|t| {
            json!({"name":s(t,"name"),
        "description":util::clip(s(t,"description").trim(),400)})
        })
        .collect::<Vec<_>>();
    Ok(json!({"tools":tools}))
}

impl Hub {
    /// The open conversations take up the shared preferences now, or once their turn is over.
    pub(super) fn refresh_preferences(&self) {
        let open: Vec<_> = self.sessions.lock().unwrap().values().cloned().collect();
        for conversation in open {
            conversation.refresh_preferences();
        }
    }

    pub(super) fn settings(&self, d: &Value) -> Result<Value> {
        let cwd = self.location(d)?;
        let cfg = session::load_settings();
        let new = session::new_config(cwd.as_deref().unwrap_or(&self.cwd), true, &Obj::new());
        let active = cfg.get("active_connection").and_then(Value::as_str);
        let name = active.and_then(|id| cfg.get("connections")?.get(id)?.get("name"));
        let servers = mcp::servers(&cfg)
            .iter()
            .map(|(n, spec)| {
                json!({"name":n,"target":mcp::describe(spec),
            "kind":if spec["url"].is_string(){"url"}else{"command"}})
            })
            .collect::<Vec<_>>();
        let mut values =
            SIMPLE.iter().map(|k| (k.to_string(), cfg.get(*k).cloned().unwrap_or_default())).collect::<Obj>();
        values.insert("session_titles".into(), json!(session::title_mode(&cfg)));
        let prefs = tuning::Tuning::load().unwrap_or_default();
        values.insert("rtk".into(), json!(prefs.rtk));
        values.insert("telemetry".into(), json!(prefs.telemetry));
        values.insert("pxpipe".into(), json!(prefs.pxpipe));
        let trusted = cwd.as_deref().and_then(session::trust) == Some(true);
        let skills=session::skills(cwd.as_deref().unwrap_or(&auth::home()),trusted).iter().map(|sk|{
            json!({"name":sk.name,"path":sk.path,"description":sk.description,"model_invocation":sk.model_invocation})
        }).collect::<Vec<_>>();
        // First, so that a sign-in shown as done is also in the credentials read after it.
        let signin = self.signin.lock().unwrap().view();
        Ok(json!({"credentials":credentials(),"signin":signin,
            "provider":cfg.get("provider").and_then(Value::as_str).unwrap_or(providers::RESPONSES),
            "model":new.get("model"),"current":current(&cfg),"gateway":util::truthy(cfg.get("gateway")),
            "api_base":cfg.get("api_base"),"connection_name":name,"connection_credential":connections::credential(&cfg),
            "tuning":{"rtk":tuning::rtk_status(),"pxpipe":tuning::pxpipe_status()},
            "global_conversation_settings":true,"values":values,"mcp":servers,"skills":skills,
            "instructions":session::user_file(),
            "home":auth::home(),"version":VERSION,"paths":{"config":session::settings_path(),
            "sessions":session::sessions_dir()}}))
    }
    pub(super) fn settings_post(&self, action: &str, d: &Value) -> Result<Value> {
        let service = s(d, "service");
        match action {
            "settings" => {
                preference(d)?;
                self.refresh_preferences();
            }
            "login" if service == "chatgpt" || OAuth::from_id(service).is_some() => {
                return self.signin.lock().unwrap().start(OAuth::from_id(service));
            }
            "login" if service == providers::COPILOT => {
                return self.signin.lock().unwrap().copilot(d["allow_plaintext"] == true);
            }
            "login" => save_key(service, d)?,
            "provider" => {
                let (provider, extra) = builtin(service)?;
                session::set_default_provider(provider, &extra).map_err(Error::refused)?;
            }
            "logout" => {
                self.signin.lock().unwrap().cancel();
                sign_out(service)?;
            }
            "mcp" => save_mcp(d)?,
            _ => return Err(Error::missing()),
        }
        self.settings(d)
    }
}

#[test]
fn returning_to_a_pending_signin_keeps_the_same_callback() {
    let mut sign = SignIn::default();
    *sign.state.lock().unwrap() = json!({"service":"chatgpt", "url":"http://localhost", "done":false});
    let state = sign.state.clone();
    let login = sign.start(None).unwrap();
    assert!(Arc::ptr_eq(&sign.state, &state));
    assert_eq!(login["signin"]["url"], "http://localhost");
}
