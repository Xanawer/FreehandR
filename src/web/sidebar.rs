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

/// What the page may be given for one image. It makes a larger one smaller before sending it.
const INPUT_MAX: usize = 20_000_000;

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
        util::home_dir().join(s.trim_start_matches('/'))
    } else {
        raw.into()
    }
}

pub(super) fn flag(info: &Info, key: &str) -> bool {
    truthy(info.data.get(key))
}

type Names = HashMap<String, String>;

pub(super) fn row(info: &Info, busy: bool, names: &Names) -> Value {
    let folder = projects::project_name(info, names);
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

    pub(super) fn listed(&self, interactive_only: bool) -> Vec<Info> {
        let mut found = session::listed_sessions(interactive_only);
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
                if let Some(mut info) = session::info(&c.dir).filter(|i| !interactive_only || i.interactive()) {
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

    fn rows(&self, infos: &[Info], names: &Names) -> HashMap<PathBuf, Value> {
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
                let id = info.id();
                let open = sessions.iter().find(|(k, _)| k == &id).map(|(_, c)| c);
                let mut row = row(info, open.is_some_and(|c| c.busy_or_elsewhere()), names);
                row["question_count"] = json!(open.map_or(0, |c| c.question_count()));
                (info.path.clone(), row)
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
        session::sync_catalog_later();
        let found = self.listed(true);
        let aliases = &options.projects.names;
        let mut rows = self.rows(&found, aliases);
        let limit = s(q, "projects").parse().unwrap_or(projects::MAX_LISTED).max(1);
        let every: HashSet<&str> = s(q, "all").lines().filter(|l| !l.is_empty()).collect();
        let mut archived_counts: HashMap<Option<String>, usize> = HashMap::new();
        for info in &found {
            if flag(info, "archived") && info.interactive() {
                *archived_counts.entry(info.project()).or_insert(0) += 1;
            }
        }
        let groups = projects::projects(&found, &options.projects, cwd.as_deref());
        // Rows show the same name as their project's heading.
        for g in groups.iter().filter(|g| g.path.is_some()) {
            for r in &g.sessions {
                if let Some(row) = rows.get_mut(&r.dir) {
                    row["project"] = json!(g.name);
                }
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
        // A long turn can fall off the first page. It stays visible until it is done. Pinned ones are all listed.
        let shown: HashSet<&str> = std::iter::once(&no_project)
            .chain(&projects)
            .filter_map(|g| g["sessions"].as_array())
            .flatten()
            .filter_map(|r| r["id"].as_str())
            .collect();
        let open: HashSet<String> = self.sessions.lock().unwrap().keys().cloned().collect();
        let activity = found
            .iter()
            .filter(|i| open.contains(&i.id()) && !shown.contains(i.id().as_str()))
            .filter(|i| i.interactive() && !flag(i, "pinned") && !flag(i, "archived"))
            .filter(|i| i.project().is_none_or(|p| listed.contains(Path::new(&p))))
            .filter_map(|i| rows.get(&i.path))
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
        // An open conversation can still use another connection than the default for new ones.
        let connection_names: Obj = settings
            .get("connections")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter_map(|(id, profile)| Some((id.clone(), json!(profile["name"].as_str()?))))
            .collect();
        let project_name = cwd.as_ref().and_then(|c| groups.iter().find(|g| g.path.as_ref() == Some(c)));
        let project_name = project_name.map(|g| &g.name);
        // The recent lists cannot show more rows than the first page of the overview.
        let limits: Obj = settings
            .get("web_sidebar_limits")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter(|(k, _)| matches!(k.as_str(), "conversations" | "sessions" | "projects"))
            .filter(|(_, n)| n.as_u64().is_some_and(|n| (1..=projects::MAX_LISTED as u64).contains(&n)))
            .map(|(k, n)| (k.clone(), n.clone()))
            .collect();
        Ok(json!({"version":VERSION,"message_modes":["steer","queue"],"cwd":cwd,"no_project":no_project,
            "home":util::home_dir(),"sessions":current,
            "image_input_max":INPUT_MAX,"image_max_bytes":super::live::image_budget(&fresh),
            "connection_names":connection_names,"project_name":project_name,
            "sidebar_limits":limits,"model":fresh.get("model"),"service":service(&fresh,""),
            "reasoning_effort":fresh.get("reasoning_effort"),"models_scope":models::scope(&fresh),
            "connection":fresh.get("connection_id").and_then(Value::as_str).unwrap_or("current"),
            "projects":projects,"projects_total":groups.len(),
            "pinned":pins,"activity":activity,"trust":trust,
            "project":project,"efforts":session::model_efforts(&fresh,None),
            "default_efforts":modelmetadata::DEFAULT_EFFORTS,"theme":options.theme,"show_thinking":options.thinking,
            "notify":settings.get("notify").cloned().unwrap_or_default(),
            "ready":ready,"git":git_top.is_some()}))
    }

    /// One list by itself, page by page, unlike the overview that the page asks for again and again. The filter comes
    /// before the cut, so older titles are found too.
    pub(super) fn page(&self, q: &Value) -> Result<Value> {
        let needle = s(q, "q").trim().to_lowercase();
        let number = |k: &str, default: usize| s(q, k).parse().unwrap_or(default);
        let (offset, count) = (number("offset", 0), number("pages", 1).max(1).saturating_mul(projects::MAX_LISTED));
        let found = self.listed(true);
        let saved = projects::Settings::load().projects;
        let kind = s(q, "kind");
        if kind == "projects" {
            let all = projects::projects(&found, &saved, self.location(q)?.as_deref());
            let hits: Vec<_> = all
                .iter()
                .filter(|p| needle.is_empty() || projects::matches(&p.name, p.path.as_deref(), &needle))
                .collect();
            let archived = |p: &projects::Project| {
                let own = |i: &&Info| i.interactive() && flag(i, "archived");
                found.iter().filter(own).filter(|i| i.project().map(PathBuf::from) == p.path).count()
            };
            let rows: Vec<_> = hits
                .iter()
                .skip(offset)
                .take(count)
                .map(|p| {
                    json!({"path":p.path,"name":p.name,"missing":p.missing,"count":p.sessions.len(),
                        "archived":archived(p)})
                })
                .collect();
            return Ok(json!({"rows":rows,"total":all.len(),"matches":hits.len()}));
        }
        let project = match (kind, s(q, "path")) {
            ("conversations", _) => None,
            ("sessions", path) if !path.is_empty() => Some(path.to_string()),
            _ => return Err(Error::bad("Choose a sidebar list.")),
        };
        let mut all: Vec<_> =
            found.into_iter().filter(|i| i.interactive() && !flag(i, "archived") && i.project() == project).collect();
        all.sort_by_key(|i| !flag(i, "pinned"));
        let total = all.len();
        all.retain(|i| i.title.to_lowercase().contains(&needle));
        let matches = all.len();
        let shown: Vec<_> = all.into_iter().skip(offset).take(count).collect();
        let mut rows = self.rows(&shown, &saved.names);
        let rows: Vec<_> = shown.iter().filter_map(|i| rows.remove(&i.path)).collect();
        Ok(json!({"rows":rows,"total":total,"matches":matches}))
    }

    /// The folder a file name is completed in and the project whose extra folders it shares. A worktree searches its
    /// own files.
    pub(super) fn search_location(&self, d: &Value) -> Result<(Option<PathBuf>, Option<PathBuf>)> {
        let id = s(d, "session");
        if id.is_empty() {
            let cwd = self.location(d)?;
            return Ok((cwd.clone(), cwd));
        }
        let c = self.controller(id)?;
        let project = session::info(&c.dir).and_then(|i| i.project()).map(PathBuf::from);
        Ok((Some(c.cwd.clone()), project))
    }

    pub(super) fn archived(&self, q: &Value) -> Value {
        let path = (q["no_project"] != "1").then_some(s(q, "path"));
        let sessions = session::all_sessions();
        let rows = self.rows(&sessions, &projects::Settings::load().projects.names);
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
        let saved = projects::Settings::load().projects;
        let rows = self.rows(&infos, &saved.names);
        let hits: Vec<_> = projects::search(&infos, &saved.names, &needle, true, || false)
            .into_iter()
            .map(|(info, line)| {
                let mut item = rows[&info.path].clone();
                item["line"] = json!(line);
                item
            })
            .collect();
        let folders = projects::projects(&infos, &saved, self.location(q)?.as_deref())
            .into_iter()
            .filter(|p| !p.missing && projects::matches(&p.name, p.path.as_deref(), &needle))
            .take(10)
            .map(|p| json!({"path":p.path,"name":p.name,"count":p.sessions.len()}))
            .collect::<Vec<_>>();
        Ok(json!({"hits":hits,"projects":folders}))
    }
}
