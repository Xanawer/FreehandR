use super::{Error, Hub, Result};
use crate::runtime::{
    agent::{plan_signs, VERSION},
    providers,
};
use crate::{
    modelmetadata, models, projects,
    session::{self, Info},
    util::{self, s, truthy, Obj},
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub(super) fn service(cfg: &Obj, kind: &str) -> String {
    if let Ok(Some(p)) = crate::runtime::auth::oauth::OAuth::selected(cfg) {
        return p.label().into();
    }
    if crate::runtime::cliproxy::active(cfg) {
        return "CLIProxy".into();
    }
    let provider = cfg.get("provider").and_then(Value::as_str).unwrap_or(providers::RESPONSES);
    let base = cfg.get("api_base").and_then(Value::as_str).unwrap_or("").trim_end_matches('/');
    let own = providers::defaults(provider).0.trim_end_matches('/');
    if provider == providers::COPILOT {
        return "GitHub Copilot".into();
    }
    let host = || crate::render::netloc(base).rsplit('@').next().unwrap_or_default().to_string();
    if !own.is_empty() && !base.is_empty() && base != own {
        return host();
    }
    if provider == providers::ANTHROPIC {
        return "Anthropic API".into();
    }
    if provider == providers::CHAT {
        if let Some(service) = session::services()
            .iter()
            .find(|d| d.provider == provider && d.api_base.unwrap_or("").trim_end_matches('/') == base)
        {
            return format!("{} API", service.label);
        }
        return if base.is_empty() { "No service set".into() } else { host() };
    }
    if kind == "chatgpt" || kind.is_empty() && plan_signs(cfg) {
        "ChatGPT plan".into()
    } else {
        "OpenAI API".into()
    }
}

pub(super) fn expand(raw: &str) -> PathBuf {
    if raw == "~" {
        util::home_dir()
    } else if let Some(s) = raw.strip_prefix("~/") {
        util::home_dir().join(s)
    } else {
        raw.into()
    }
}

pub(super) fn flag(info: &Info, key: &str) -> bool {
    truthy(info.data.get(key))
}

pub(super) fn row(info: &Info, busy: bool) -> Value {
    let folder = projects::session_project(info);
    let branch = info.data.get("worktree").map(|v| s(v, "branch")).unwrap_or_default();
    json!({"id":info.id(),"title":info.title,"updated":info.updated,"asked":info.asked,
        "project":folder,"branch":branch,"calls":info.turns,"busy":busy,
        "pinned":flag(info,"pinned"),"archived":flag(info,"archived")})
}

impl Hub {
    pub(super) fn folder(&self, raw: &str) -> Result<PathBuf> {
        let path = if raw.is_empty() { self.cwd.clone() } else { expand(raw) };
        if !path.exists() {
            return Err(Error::bad(&format!("{} does not exist.", path.display())));
        }
        if !path.is_dir() {
            return Err(Error::bad(&format!("{} is not a folder.", path.display())));
        }
        Ok(path.canonicalize()?)
    }

    pub(super) fn location(&self, d: &Value) -> Result<Option<PathBuf>> {
        if d["no_project"] == true || d["no_project"] == "1" || d.get("project") == Some(&Value::Null) {
            return Ok(None);
        }
        self.folder(s(d, "cwd")).map(Some)
    }

    pub(super) fn listed(&self) -> Vec<Info> {
        let mut found = session::all_sessions();
        let known: HashSet<_> = found.iter().map(Info::id).collect();
        let others = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .filter(|(id, _)| !known.contains(*id))
            .map(|(_, c)| c.clone())
            .collect::<Vec<_>>();
        for c in others {
            if let Some((since, first)) = c.starting() {
                if let Some(mut info) = session::info(&c.dir) {
                    info.asked = since;
                    if info.title.is_empty() {
                        info.title = first;
                    }
                    found.push(info)
                }
            }
        }
        found.sort_by(|a, b| b.asked.total_cmp(&a.asked));
        found
    }

    fn rows(&self, infos: &[Info]) -> HashMap<PathBuf, Value> {
        let sessions: Vec<(String, std::sync::Arc<super::live::Conversation>)> = {
            let guard = self.sessions.lock().unwrap();
            if guard.is_empty() {
                Vec::new()
            } else {
                guard.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
            }
        };
        infos
            .iter()
            .map(|info| {
                let busy = if sessions.is_empty() {
                    false
                } else {
                    let id = info.id();
                    sessions.iter().find(|(k, _)| k == &id).is_some_and(|(_, c)| c.busy_or_elsewhere())
                };
                (info.path.clone(), row(info, busy))
            })
            .collect()
    }

    pub(super) fn overview_reply(&self, q: &Value, if_none_match: &str) -> Result<super::Reply> {
        let value = self.overview(q)?;
        let body = crate::pyjson::to_string(&value, crate::pyjson::UNICODE).into_bytes();
        let etag = format!("W/\"{}\"", &util::sha_hex(&body)[..16]);
        if !if_none_match.is_empty() && if_none_match == etag {
            return Ok(super::Reply::data("application/json; charset=utf-8", Vec::new())
                .status(304)
                .header("ETag", etag));
        }
        Ok(super::Reply::data("application/json; charset=utf-8", body).header("ETag", etag))
    }

    pub(super) fn overview(&self, q: &Value) -> Result<Value> {
        let cwd = self.location(q)?;
        let settings = session::load_settings_arc();
        let options = projects::Settings::from_map(&settings);
        let found = self.listed();
        let rows = self.rows(&found);
        let limit = s(q, "projects").parse().unwrap_or(projects::MAX_LISTED).max(1);
        let every: HashSet<&str> = s(q, "all").lines().filter(|l| !l.is_empty()).collect();
        let mut archived_counts: HashMap<Option<String>, usize> = HashMap::new();
        for info in &found {
            if flag(info, "archived") && info.interactive() {
                *archived_counts.entry(info.project()).or_insert(0) += 1;
            }
        }
        let group = |path: Option<&Path>, name: &str, missing: bool, items: &[projects::Row]| {
            let folder = path.map(|p| p.to_string_lossy());
            let archived = match folder.as_deref() {
                None => archived_counts.get(&None).copied().unwrap_or(0),
                Some(f) => archived_counts.get(&Some(f.to_owned())).copied().unwrap_or(0),
            };
            let all = folder.as_deref().map_or(q["all_no_project"] == "1", |f| every.contains(f));
            let n = if all { items.len() } else { projects::MAX_LISTED };
            let sessions = items.iter().take(n).filter_map(|r| rows.get(&r.dir)).collect::<Vec<_>>();
            json!({"path":path,"name":name,"missing":missing,
            "sessions":sessions,"count":items.len(),"archived":archived})
        };
        let no_project = group(None, "No project", false, &projects::loose(&found));
        let groups = projects::projects(&found, &options.projects, cwd.as_deref());
        let listed = groups.iter().filter_map(|g| g.path.as_deref()).collect::<HashSet<_>>();
        let pins = found
            .iter()
            .filter(|i| {
                i.interactive()
                    && flag(i, "pinned")
                    && !flag(i, "archived")
                    && i.project().is_none_or(|p| listed.contains(Path::new(&p)))
            })
            .filter_map(|i| rows.get(&i.path))
            .collect::<Vec<_>>();
        let projects = groups
            .iter()
            .take(limit)
            .map(|g| group(g.path.as_deref(), &g.name, g.missing, &g.sessions))
            .collect::<Vec<_>>();
        let current = match &cwd {
            None => no_project["sessions"].clone(),
            Some(_) => {
                projects.iter().find(|g| g["path"] == json!(cwd)).map(|g| g["sessions"].clone()).unwrap_or(json!([]))
            }
        };
        let fresh = session::new_config(cwd.as_deref().unwrap_or(&self.cwd), true, &Obj::new());
        let ready = (truthy(settings.get("gateway")) && !crate::runtime::cliproxy::active(&settings))
            || if truthy(settings.get("active_connection")) {
                super::workbench::connections::credential(&settings)["ready"] == true
            } else {
                session::credentials_problem(&fresh).is_none()
            };
        let git_top = cwd.as_deref().and_then(session::git_root);
        let project = cwd.as_deref().map(|c| {
            git_top
                .as_deref()
                .map(|g| g.to_string_lossy().into_owned())
                .unwrap_or_else(|| c.canonicalize().unwrap_or_else(|_| c.to_path_buf()).to_string_lossy().into_owned())
        });
        let trust = project.as_deref().and_then(|key| {
            match settings.get("projects").and_then(|p| p.get(key)).and_then(Value::as_str) {
                Some("trusted") => Some(true),
                Some("untrusted") => Some(false),
                _ => None,
            }
        });
        Ok(json!({"version":VERSION,"message_modes":["steer","queue"],"cwd":cwd,"no_project":no_project,
            "home":util::home_dir(),"sessions":current,"model":fresh.get("model"),"service":service(&fresh,""),
            "reasoning_effort":fresh.get("reasoning_effort"),"models_scope":models::scope(&fresh),
            "connection":fresh.get("connection_id").and_then(Value::as_str).unwrap_or("current"),
            "projects":projects,"projects_total":groups.len(),
            "pinned":pins,"trust":trust,
            "project":project,"efforts":session::model_efforts(&fresh,None),
            "default_efforts":modelmetadata::DEFAULT_EFFORTS,"theme":options.theme,"show_thinking":options.thinking,
            "notify":settings.get("notify").cloned().unwrap_or_default(),
            "ready":ready,"git":git_top.is_some()}))
    }

    pub(super) fn archived(&self, q: &Value) -> Value {
        let path = (q["no_project"] != "1").then_some(s(q, "path"));
        let sessions = session::all_sessions();
        let rows = self.rows(&sessions);
        let hits = sessions
            .iter()
            .filter(|i| i.interactive() && i.project().as_deref() == path && flag(i, "archived"))
            .filter_map(|i| rows.get(&i.path))
            .collect::<Vec<_>>();
        json!({"hits":hits})
    }

    pub(super) fn search(&self, q: &Value) -> Result<Value> {
        let needle = util::clip(s(q, "q"), 200).trim().to_lowercase();
        if needle.is_empty() {
            return Ok(json!({"hits":[],"projects":[]}));
        }
        let infos = session::all_sessions();
        let rows = self.rows(&infos);
        let hits: Vec<_> = projects::search(&infos, &needle, true, || false)
            .into_iter()
            .map(|(info, line)| {
                let mut item = rows[&info.path].clone();
                item["line"] = json!(line);
                item
            })
            .collect();
        let folders = projects::projects(&infos, &projects::Settings::load().projects, self.location(q)?.as_deref())
            .into_iter()
            .filter(|p| !p.missing && p.name.to_lowercase().contains(&needle))
            .take(10)
            .map(|p| json!({"path":p.path,"name":p.name,"count":p.sessions.len()}))
            .collect::<Vec<_>>();
        Ok(json!({"hits":hits,"projects":folders}))
    }
}
