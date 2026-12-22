//! Desktop favorites and the active connection's default model.
use crate::runtime::{auth, auth::oauth::OAuth, cliproxy, providers};
use crate::{
    session,
    util::{FileStamp, Obj},
};
use serde_json::{json, Value};
use std::{collections::HashMap, path::Path, sync::Arc};

const FAVORITES: &str = "app_model_favorites";

pub(super) struct Connection {
    pub id: String,
    pub name: String,
    pub name_lower: String,
    pub models: Vec<String>,
    pub models_lower: Vec<String>,
    pub labels_lower: Vec<String>,
    labels: HashMap<String, String>,
}

impl Connection {
    pub fn label(&self, model: &str) -> String {
        self.labels.get(model).cloned().unwrap_or_else(|| crate::modelicons::label(model))
    }
}

pub(super) struct ModelPreferences {
    connections: Vec<Connection>,
    settings: Arc<Obj>,
    favorites: HashMap<String, Vec<String>>,
    default: Option<String>,
    stamps: (Option<FileStamp>, Option<FileStamp>),
}

/// The settings visible from this chat's model picker. Older connections cannot change the active default.
#[derive(Clone, Copy, Default)]
pub(super) struct PickerPreferences<'a> {
    pub connections: &'a [Connection],
    pub current: Option<&'a Connection>,
    pub favorites: &'a [String],
    pub default: Option<&'a str>,
    pub can_set_default: bool,
}

// Before connection-scoped lists, only dedicated integrations had an unambiguous favorites key.
fn legacy_key(config: &Obj) -> Option<&'static str> {
    if cliproxy::active(config) {
        return Some("cliproxy");
    }
    if let Ok(Some(p)) = OAuth::selected(config) {
        return Some(p.id());
    }
    let name = config.get("provider")?.as_str()?;
    [providers::RESPONSES, providers::ANTHROPIC, providers::COPILOT].into_iter().find(|&provider| {
        name == provider && config.get("api_base").and_then(Value::as_str) == Some(providers::defaults(provider).0)
    })
}

impl PickerPreferences<'_> {
    pub fn label(self, model: &str) -> String {
        self.current.map_or_else(|| crate::modelicons::label(model), |c| c.label(model))
    }
}

fn current_stamps() -> (Option<FileStamp>, Option<FileStamp>) {
    let home = auth::home();
    (FileStamp::path(&home.join("config.json")), FileStamp::path(&home.join("models.json")))
}

impl ModelPreferences {
    pub fn load() -> Self {
        let stamps = current_stamps();
        let settings = session::load_settings_arc();
        let favorites =
            settings.get(FAVORITES).cloned().and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
        let config = session::config_from_settings(Path::new("."), true, &Obj::new(), &settings);
        let default = config.get("model").and_then(Value::as_str).filter(|m| !m.is_empty()).map(str::to_owned);
        let metadata = session::models_cache_arc();
        let connections = settings
            .get("connections")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter_map(|(id, profile)| {
                let cfg = profile.get("config")?.as_object()?;
                let name = profile["name"].as_str().unwrap_or(id).to_owned();
                let name_lower = name.to_lowercase();
                let mut models: Vec<String> = profile["models"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect();
                if let Some(model) = cfg.get("model").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    if !models.iter().any(|m| m == model) {
                        models.insert(0, model.to_owned());
                    }
                }
                // A gateway may use the same ID for a different model. Use published names only on the
                // corresponding service, and always keep the exact ID for selection and the tooltip.
                let base = cfg.get("api_base").and_then(Value::as_str).unwrap_or("").trim_end_matches('/');
                let mut labels = HashMap::new();
                if base == crate::runtime::auth::oauth::OPENCODE_BASE || base == crate::services::ABLITERATION_BASE {
                    for model in &models {
                        let label = metadata.get("models").and_then(|m| m[model]["display_name"].as_str());
                        if let Some(label) = label.filter(|s| !s.is_empty() && !s.chars().any(char::is_control)) {
                            labels.insert(model.clone(), label.to_string());
                        }
                    }
                }
                let models_lower = models.iter().map(|m| m.to_lowercase()).collect();
                let labels_lower = models
                    .iter()
                    .map(|m| labels.get(m).cloned().unwrap_or_else(|| crate::modelicons::label(m)).to_lowercase())
                    .collect();
                Some(Connection { id: id.clone(), name, name_lower, models, models_lower, labels_lower, labels })
            })
            .collect();
        Self { settings, favorites, default, connections, stamps }
    }

    pub fn refresh_if_changed(&mut self) {
        if current_stamps() != self.stamps {
            *self = Self::load();
        }
    }

    pub fn picker(&self, source: &str, config: &Obj) -> PickerPreferences<'_> {
        let active = session::matches_active_connection(config, &self.settings);
        let id = session::catalog_profile_id(config, &self.settings);
        let current = self.connections.iter().find(|c| Some(c.id.as_str()) == id);
        PickerPreferences {
            connections: &self.connections,
            current,
            favorites: self
                .favorites
                .get(source)
                .or_else(|| self.favorites.get(legacy_key(config)?))
                .map(Vec::as_slice)
                .unwrap_or_default(),
            default: self.default.as_deref().filter(|_| active),
            can_set_default: active,
        }
    }

    pub fn set_favorite(&mut self, config: &Obj, model: &str, on: bool) -> Result<(), String> {
        let _lock = session::settings_lock().map_err(|e| e.to_string())?;
        let mut settings = session::read_settings()?;
        let mut groups = settings.remove(FAVORITES).and_then(|v| v.as_object().cloned()).unwrap_or_default();
        let source = crate::models::scope(config);
        let mut models = groups
            .remove(&source)
            .or_else(|| groups.remove(legacy_key(config)?))
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        models.retain(|v| v.as_str() != Some(model));
        if on {
            models.push(json!(model));
        }
        if !models.is_empty() {
            groups.insert(source, Value::Array(models));
        }
        settings.insert(FAVORITES.into(), Value::Object(groups));
        session::write_settings(&settings).map_err(|e| e.to_string())?;
        *self = Self::load();
        Ok(())
    }

    pub fn set_default(&mut self, config: &Obj, model: &str, draft: bool) -> Result<(), String> {
        let _lock = session::settings_lock().map_err(|e| e.to_string())?;
        let mut settings = session::read_settings()?;
        if !session::matches_active_connection(config, &settings) {
            let Some(id) = session::profile_id(config, &settings).filter(|_| draft) else {
                return Err("This chat uses a different connection. Open a new chat to set its default model.".into());
            };
            session::activate(&mut settings, id);
        }
        settings.insert("model".into(), json!(model));
        session::sync_connection(&mut settings);
        session::write_settings(&settings).map_err(|e| e.to_string())?;
        *self = Self::load();
        Ok(())
    }
}
