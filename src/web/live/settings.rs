use super::*;
use crate::{chat, modelmetadata, runtime::compaction};

fn change(session: &mut Session, key: &str, value: &Value) -> std::result::Result<(), String> {
    let agent = &mut session.agent;
    let dir = agent.h.clone();
    match key {
        "connection_model" => chat::connection::Target::from_picker(value)?.apply(agent),
        "model" => chat::change_model(agent, &dir, value.as_str().unwrap_or(""), false),
        "reasoning_effort" => chat::set_effort(agent, &dir, value.as_str().unwrap_or("")),
        _ => chat::set_option(agent, key, value.clone()),
    }
}

impl Conversation {
    pub fn refresh_preferences(&self) {
        let mut v = self.inner.lock().unwrap();
        let Some(mut session) = v.session.take() else { return };
        let suggested = v.cfg.get("next_question") == Some(&Value::Bool(true));
        let changed = session::apply_conversation_settings(&mut session.agent);
        v.refresh(&session);
        v.session = Some(session);
        if changed {
            if suggested && v.cfg.get("next_question") != Some(&Value::Bool(true)) {
                self.cancel_prediction(&mut v);
            }
            let state = self.state_of(&v);
            self.emit(&mut v, json!({"type":"flags","state":state}));
        }
    }

    pub(super) fn apply_pending(&self, v: &mut Inner, session: &mut Session) -> Option<String> {
        session::apply_conversation_settings(&mut session.agent);
        let mut pending = std::mem::take(&mut v.pending);
        let restoring = std::mem::take(&mut v.restoring_effort);
        for key in ["connection_model", "model"] {
            if let Some(model) = pending.remove(key) {
                if let Err(e) = change(session, key, &model) {
                    return Some(e);
                }
            }
        }
        for (key, mut value) in pending {
            if key == "reasoning_effort" {
                let offered = session::model_efforts(&session.agent.cfg, None);
                if restoring && offered.is_empty() {
                    continue;
                }
                value = modelmetadata::fit_effort(&value, &offered);
                if restoring {
                    let level = value.as_str().unwrap_or_default();
                    if let Err(e) = chat::change_effort(&mut session.agent, &self.dir, level, false) {
                        return Some(e);
                    }
                    continue;
                }
            }
            if let Err(e) = change(session, &key, &value) {
                return Some(e);
            }
        }
        None
    }

    pub fn configure(&self, key: &str, value: &Value) -> Result<Value> {
        if session::CONVERSATION_DEFAULTS.iter().any(|(name, _)| *name == key) {
            // An older page sets these here, for its conversation and the new ones. They are one setting now.
            if !value.is_boolean() {
                return Err(Error::refused(format!("{key} must be true or false.")));
            }
            session::save_setting(key, value.clone()).map_err(Error::refused)?;
            self.refresh_preferences();
            return Ok(self.state());
        }
        let mut v = self.inner.lock().unwrap();
        match key {
            "connection_model" => {
                if v.session.is_none() {
                    let target = chat::connection::Target::from_picker(value).map_err(Error::refused)?;
                    // Keep only the service and model the person approved. Recheck the route at idle.
                    v.pending.remove("model");
                    v.pending.remove("reasoning_effort");
                    v.restoring_effort = false;
                    v.pending.insert(
                        key.into(),
                        json!({"id":target.id,"scope":target.scope,
                        "model":target.model,"name":target.name,"host":target.host}),
                    );
                    return Ok(self.state_of(&v));
                }
            }
            "reasoning_effort" => {
                if v.pending.contains_key("connection_model") {
                    return Err(Error::refused("Set reasoning effort after the connection changes."));
                }
                let model = v.pending.get("model").or_else(|| v.cfg.get("model")).and_then(Value::as_str);
                let offered = session::model_efforts(&v.cfg, model);
                if !value.as_str().is_some_and(|s| offered.contains(&s)) {
                    let m = model.unwrap_or("this model");
                    return Err(Error::refused(if offered.is_empty() {
                        format!("The reasoning effort of {m} cannot be set.")
                    } else {
                        format!("{m} takes the effort {}.", offered.join(", "))
                    }));
                }
                v.restoring_effort = false;
            }
            "compaction" => compaction::validate(Some(value)).map_err(Error::refused)?,
            "model" if value.as_str().is_some_and(|s| !s.is_empty()) => {
                v.pending.remove("connection_model");
                if v.session.is_none() && v.cfg.get("model") == Some(value) {
                    v.pending.remove("model");
                    return Ok(self.state_of(&v));
                }
            }
            _ => return Err(Error::refused(format!("{key} cannot be set here."))),
        }
        if let Some(mut session) = v.session.take() {
            self.cancel_prediction(&mut v);
            let result = change(&mut session, key, value);
            v.refresh(&session);
            v.session = Some(session);
            result.map_err(Error::refused)?;
        } else {
            v.pending.insert(key.into(), value.clone());
        }
        Ok(self.state_of(&v))
    }

    pub fn set_flag(&self, key: &str, on: bool) -> Result<Value> {
        if !matches!(key, "pinned" | "archived") {
            return Err(Error::bad("A session is pinned or archived."));
        }
        let mut v = self.inner.lock().unwrap();
        let _metadata = FileLock::directory(&self.dir)?;
        let path = self.dir.join("session.json");
        let mut info = util::read_json(&path)?;
        let map = info.as_object_mut().ok_or_else(Error::missing)?;
        if on {
            map.insert(key.into(), json!(true));
            if key == "archived" {
                map.remove("pinned");
            }
        } else {
            map.remove(key);
        }
        util::write_json_ascii(&path, &info)?;
        let state = self.state_of(&v);
        self.emit(&mut v, json!({"type":"flags","state":state}));
        Ok(state)
    }
}
