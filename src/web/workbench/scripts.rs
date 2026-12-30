//! A listed folder may be selected before the first conversation. Names and scripts are user settings.
use super::*;
use crate::projects::{self, Settings};

impl Hub {
    pub(super) fn place(&self, d: &Value) -> Result<(PathBuf, Option<String>)> {
        if !s(d, "session").is_empty() {
            let (c, cwd) = self.context(d)?;
            let project = session::info(&c.dir).and_then(|i| i.project());
            return Ok((cwd, project));
        }
        let folder = s(d, "folder");
        if folder.is_empty() {
            return Err(problem(409, "Choose a project first."));
        }
        let missing = || problem(404, "That folder is not a project of the sidebar.");
        let dir = sidebar::expand(folder).canonicalize().map_err(|_| missing())?;
        if !dir.is_dir() {
            return Err(missing());
        }
        let cfg = Settings::load().projects;
        let dir_str = dir.to_string_lossy();
        let fast_match = !cfg.hidden.iter().any(|h| h == dir_str.as_ref())
            && (dir == self.cwd || cfg.added.iter().any(|p| Path::new(p).canonicalize().is_ok_and(|v| v == dir)));
        if !fast_match {
            let projects = projects::projects(&self.listed(true), &cfg, Some(&self.cwd));
            if !projects
                .iter()
                .filter_map(|p| p.path.as_ref())
                .any(|p| p.canonicalize().as_ref().is_ok_and(|v| v == &dir))
            {
                return Err(missing());
            }
        }
        let path = dir.to_string_lossy().into_owned();
        Ok((dir, Some(path)))
    }

    pub(super) fn scripts(&self, d: &Value, save: bool) -> Result<Value> {
        let (_, project) = self.place(d)?;
        if !save {
            let settings = session::load_settings();
            let items = project
                .as_ref()
                .and_then(|p| settings.get("project_scripts")?.get(p)?.as_array())
                .into_iter()
                .flatten()
                .filter(|v| v.is_object())
                .collect::<Vec<_>>();
            return Ok(json!({"items":items,"project":project}));
        }
        let project =
            project.ok_or_else(|| problem(409, "Project scripts belong to a project; this conversation has none."))?;
        let items =
            d["items"].as_array().filter(|v| v.len() <= 30).ok_or_else(|| problem(400, "Save up to 30 scripts."))?;
        let mut clean = vec![];
        for item in items {
            if !item.is_object() {
                return Err(problem(400, "Invalid script."));
            }
            let (name, command) = (s(item, "name").trim(), s(item, "command").trim());
            if name.is_empty()
                || name.chars().count() > 60
                || command.is_empty()
                || command.chars().count() > 4000
                || command.contains(['\r', '\n', '\0'])
            {
                return Err(problem(400, "Each script needs a name (up to 60 characters) and one command line."));
            }
            clean.push(json!({"name":name,"command":command,"setup":item["setup"]==true}));
        }
        let _lock = session::settings_lock()?;
        let mut data = session::read_settings().map_err(Error::refused)?;
        let mut saved = data.get("project_scripts").and_then(Value::as_object).cloned().unwrap_or_default();
        if clean.is_empty() {
            saved.remove(&project);
        } else {
            saved.insert(project, json!(clean));
        }
        data.insert("project_scripts".into(), Value::Object(saved));
        session::write_settings(&data)?;
        Ok(json!({"items":clean}))
    }
}
