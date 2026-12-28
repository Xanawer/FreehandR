//! A model picked on a different saved connection. The picker never supplies an endpoint or a credential.
use crate::{
    models,
    runtime::agent::Agent,
    session,
    util::{self, Obj},
};
use serde_json::{json, Value};
use std::path::Path;

#[derive(Clone)]
pub(crate) struct Target {
    pub id: String,
    pub model: String,
    pub scope: String,
    pub name: String,
    pub host: String,
}

impl Target {
    pub fn prepare(id: &str, model: &str) -> Result<Self, String> {
        let (cfg, name) = route(id, model)?;
        let model = cfg
            .get("model")
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
            .ok_or("Choose a model on this connection first.")?;
        let host = cfg.get("api_base").and_then(Value::as_str).and_then(crate::modelmetadata::host).unwrap_or_default();
        Ok(Self { id: id.into(), model: model.into(), scope: models::scope(&cfg), name, host })
    }

    pub fn from_picker(value: &Value) -> Result<Self, String> {
        let model = util::s(value, "model");
        if model.is_empty() || model.chars().count() > 1000 || model.chars().any(char::is_control) {
            return Err("Choose a valid model ID.".into());
        }
        let target = Self::prepare(util::s(value, "id"), model)?;
        if target.scope != util::s(value, "scope") {
            return Err(CHANGED.into());
        }
        Ok(target)
    }

    pub fn apply(&self, agent: &mut Agent) -> Result<(), String> {
        let _lock = agent.session_lock().map_err(|e| e.to_string())?;
        let (cfg, _) = route(&self.id, &self.model)?;
        if models::scope(&cfg) != self.scope {
            return Err(CHANGED.into());
        }
        let path = agent.h.join("config.json");
        let previous = util::read_json(&path).map_err(|e| e.to_string())?;
        let mut disk = previous.as_object().ok_or("Invalid session configuration.")?.clone();
        if session::identity(&disk) != session::identity(&agent.cfg)
            || disk.get("connection_id") != agent.cfg.get("connection_id")
        {
            return Err("This chat changed in another window. Reopen it before switching.".into());
        }
        // Keep the folder, trust, shell policy and all other session settings. In particular, dropping an old
        // gateway also drops its account routing and model-specific request extras, even on the same protocol.
        for key in session::connection_settings().into_iter().chain(["connection_id", "accounts", "model_defaults"]) {
            if let Some(value) = cfg.get(key) {
                disk.insert(key.into(), value.clone());
            } else {
                disk.remove(key);
            }
        }
        let provider = cfg["provider"].as_str().ok_or("Invalid provider.")?;
        agent.sync();
        util::write_json_ascii(&path, &Value::Object(disk)).map_err(|e| e.to_string())?;
        if let Err(e) = agent.switch_api(&self.model, provider, Obj::new()) {
            util::write_json_ascii(&path, &previous)
                .map_err(|err| format!("{e}. Could not restore settings: {err}"))?;
            return Err(e);
        }
        agent.load_config();
        agent.meta.insert("auth".into(), Value::Null);
        agent.journal("connection_switch", json!({"connection_id":self.id,"model":self.model}));
        if agent.state_loaded && !agent.items.is_empty() {
            agent.save_meta();
        }
        Ok(())
    }
}

/// The connections a chat can move to, each with its settings: every saved one but `current`.
pub(crate) fn others(current: &str) -> Vec<(String, String, Obj)> {
    let settings = session::load_settings();
    let saved = settings.get("connections").and_then(Value::as_object);
    let ids: Vec<_> = saved.into_iter().flatten().map(|(id, _)| id.clone()).filter(|id| id != current).collect();
    ids.into_iter().filter_map(|id| route(&id, "").ok().map(|(cfg, name)| (id, name, cfg))).collect()
}

const CHANGED: &str = "The destination changed. Pick the connection again.";

fn route(id: &str, model: &str) -> Result<(Obj, String), String> {
    let mut settings = session::read_settings()?;
    let profile = settings
        .get("connections")
        .and_then(|c| c.get(id))
        .filter(|p| p["config"].is_object())
        .ok_or("Connection no longer available. Refresh the list.")?;
    let name = profile["name"].as_str().unwrap_or(id).to_owned();
    session::activate(&mut settings, id);
    let mut overrides = Obj::new();
    if !model.is_empty() {
        overrides.insert("model".into(), json!(model));
    }
    let cfg = session::config_from_settings(Path::new("."), true, &overrides, &settings);
    crate::runtime::auth::oauth::OAuth::selected(&cfg).map_err(|e| e.to_string())?;
    Ok((cfg, name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{auth::oauth::OAuth, providers};

    #[test]
    fn ongoing_chat_leaves_gateway_settings_and_private_reasoning_behind() {
        let Some(home) = crate::common::isolated(|_| {}) else { return };
        let mut proxy = models::proxy_preset();
        proxy.insert("request_extra".into(), json!({"old":true}));
        proxy.insert("model_options".into(), json!({"old":{"context_window":2000}}));
        session::set_default_provider(providers::RESPONSES, &proxy).unwrap();
        session::save_provider(providers::CHAT, &session::service_settings("abliteration", &[], None).unwrap(), false)
            .unwrap();
        session::save_oauth_profile(OAuth::OpenCode, false).unwrap();
        let settings = session::load_settings();
        let find = |name: &str| {
            settings["connections"].as_object().unwrap().iter().find(|(_, p)| p["name"] == name).unwrap().0.as_str()
        };
        let dir = session::create(Some(&home), true, &Obj::new(), false).unwrap();
        let mut agent = Agent::new(&dir).unwrap();
        agent.start().unwrap();
        let work = agent.cfg["workdir"].clone();
        agent.items = vec![json!({"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]})];
        agent.save_transcript(true).unwrap();
        agent.save_meta();
        Target::prepare(find("Abliteration AI"), "").unwrap().apply(&mut agent).unwrap();
        assert_eq!(agent.provider.name(), providers::CHAT);
        assert_eq!(agent.cfg["api_key_env"], "ABLITERATION_API_KEY");
        for key in ["gateway", "accounts", "request_extra", "model_options"] {
            assert!(agent.cfg.get(key).is_none_or(Value::is_null));
        }
        agent.items.push(json!({"role":"assistant","content":"kept","reasoning_content":"private"}));
        agent.save_transcript(true).unwrap();
        agent.save_meta();
        Target::prepare(find("OpenCode Go"), "glm-5.3").unwrap().apply(&mut agent).unwrap();
        let mut reopened = Agent::new(&dir).unwrap();
        reopened.start().unwrap();
        assert_eq!(reopened.cfg["auth"], "opencode");
        assert!(reopened.cfg["api_key_env"].is_null());
        assert_eq!(reopened.cfg["workdir"], work);
        assert_eq!(reopened.items.last().unwrap()["content"], "kept");
        assert!(reopened.items.last().unwrap().get("reasoning_content").is_none());
        assert_eq!(settings, session::load_settings());
    }
}
