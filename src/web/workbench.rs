//! Local workbench requests. Resolve a folder from a conversation or the sidebar before touching its files.
mod advanced;
pub(super) mod connections;
mod folders;
pub(super) mod git;
pub(super) mod limits;
mod scripts;
use super::{
    live::{self, Conversation},
    sidebar, storage, Error, Hub, Result,
};
use crate::{
    projects,
    runtime::{agent::VERSION, auth},
    session,
    util::{self, s, Obj},
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

pub(super) fn problem(status: u16, msg: &str) -> Error {
    Error::new(status, msg).code("workbench")
}

pub(super) fn endpoint(raw: &str) -> Result<String> {
    let parsed = url::Url::parse(raw).map_err(|_| problem(400, "Invalid endpoint URL."))?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || raw.chars().any(char::is_whitespace)
        || raw.contains('\\')
    {
        return Err(problem(400, "Use an http(s) endpoint without credentials, query parameters or fragments."));
    }
    if parsed.scheme() == "http" && !matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")) {
        return Err(problem(400, "Remote endpoints must use HTTPS. HTTP is allowed only on loopback."));
    }
    Ok(raw.trim_end_matches('/').to_owned())
}

fn free_space() -> u64 {
    rustix::fs::statvfs(auth::home()).map(|v| v.f_bavail.saturating_mul(v.f_frsize)).unwrap_or(0)
}

fn repair(confirm: bool) -> Result<Value> {
    let _lock = session::settings_lock()?;
    let path = session::settings_path();
    if !confirm || session::read_settings().is_ok() || !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return Err(problem(400, "Only an invalid config can be reset here."));
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    let backup = path.with_file_name(format!("config.recovery-{now}.json"));
    folders::move_new(&path, &backup)?;
    if let Err(e) = session::write_settings(&Obj::new()) {
        let _ = folders::move_new(&backup, &path);
        return Err(e.into());
    }
    Ok(json!({"backup":backup}))
}

struct ActivityCached {
    cfg_stamp: Option<util::FileStamp>,
    wb_stamp: Option<util::FileStamp>,
    journal_stamp: Option<util::FileStamp>,
    auth: String,
    service: String,
    model: String,
    outcome: String,
    summary: String,
}

static ACTIVITY_CACHE: std::sync::LazyLock<Mutex<HashMap<PathBuf, Arc<ActivityCached>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn activity_row(info: &session::Info, busy: bool, seen: Value, names: &HashMap<String, String>) -> Value {
    let mut row = sidebar::row(info, busy, names);
    let cfg_path = info.path.join("config.json");
    let wb_path = info.path.join(".state/workbench.json");
    let journal_path = info.path.join("log/journal.jsonl");
    let cfg_stamp = util::FileStamp::path(&cfg_path);
    let wb_stamp = util::FileStamp::path(&wb_path);
    let journal_stamp = util::FileStamp::path(&journal_path);
    let auth = info.meta.get("auth").and_then(Value::as_str).unwrap_or("");
    let cached = {
        let cache = ACTIVITY_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        cache
            .get(&info.path)
            .filter(|c| {
                c.cfg_stamp == cfg_stamp && c.wb_stamp == wb_stamp && c.journal_stamp == journal_stamp && c.auth == auth
            })
            .cloned()
    };
    let entry = match cached {
        Some(c) => c,
        None => {
            let ended = crate::control::outcome(&info.path);
            let outcome = s(&ended, "outcome").to_owned();
            let summary = s(&ended, "summary").to_owned();
            let cfg = match util::read_json(&cfg_path) {
                Ok(Value::Object(m)) => m,
                _ => Obj::new(),
            };
            let model = cfg.get("model").and_then(Value::as_str).unwrap_or("").to_owned();
            let service = sidebar::service(&cfg, auth);
            let entry = Arc::new(ActivityCached {
                cfg_stamp,
                wb_stamp,
                journal_stamp,
                auth: auth.to_owned(),
                service,
                model,
                outcome,
                summary,
            });
            let mut cache = ACTIVITY_CACHE.lock().unwrap_or_else(|e| e.into_inner());
            if cache.len() >= 2048 {
                cache.clear();
            }
            cache.insert(info.path.clone(), Arc::clone(&entry));
            entry
        }
    };
    let service = entry.service.as_str();
    let model = entry.model.as_str();
    let outcome = entry.outcome.as_str();
    let summary = entry.summary.as_str();
    let meta = &info.meta;
    let status = meta.get("status").and_then(Value::as_str).unwrap_or("");
    let status = if !busy && status == "running" {
        "interrupted"
    } else if outcome.is_empty() {
        status
    } else {
        outcome
    };
    let count = |k| meta.get(k).cloned().unwrap_or(json!(0));
    row["cost"] = count("cost_usd");
    row["cost_known"] = meta.get("cost_known").cloned().unwrap_or(json!(true));
    row["model"] = json!(model);
    row["plan"] = json!(matches!(service, "ChatGPT plan" | "GitHub Copilot"));
    row["service"] = json!(service);
    row["input"] = count("input_tokens");
    row["output"] = count("output_tokens");
    row["status"] = json!(status);
    row["seen"] = seen;
    row["summary"] = json!(if outcome == status { summary } else { "" });
    if busy {
        row["since"] = json!(if info.asked > 0. { info.asked } else { info.updated });
        row["doing"] = Value::Null;
        row["steps"] = count("model_calls");
        row["commands"] = count("bash_calls");
    }
    row
}

impl Hub {
    fn context(&self, d: &Value) -> Result<(Arc<Conversation>, PathBuf)> {
        let sid = s(d, "session");
        if sid.is_empty() {
            return Err(problem(409, "Open or create a conversation first."));
        }
        let c = self.controller(sid)?;
        let cwd = c.workdir().canonicalize().ok().filter(|p| p.is_dir()).ok_or_else(|| {
            problem(409, "The working folder is missing. Restore it or start a conversation in another folder.")
        })?;
        Ok((c, cwd))
    }

    fn activity(&self, interactive_only: bool) -> Result<Value> {
        let seen = storage::read_seen()?;
        let names = projects::Settings::load().projects.names;
        let sessions = self.sessions.lock().unwrap().clone();
        let now = util::now();
        let mut items = vec![];
        for info in self.listed_arc(interactive_only) {
            let id = info.id();
            let c = sessions.get(&id);
            let maybe_external =
                info.meta.get("status").and_then(Value::as_str) == Some("running") || now - info.updated < 300.0;
            let busy = c.is_some_and(|c| c.busy()) || (maybe_external && live::locked(&info.path));
            let mut row = activity_row(&info, busy, seen.get(&id).cloned().unwrap_or(json!(0)), &names);
            if busy {
                if let Some(c) = c {
                    c.activity(&mut row);
                }
            }
            items.push(row);
        }
        let note = "Local session estimates, not a provider bill or remaining subscription quota.";
        Ok(json!({"items":items,"note":note}))
    }

    fn health(&self) -> Value {
        let error = session::read_settings().err();
        let home = auth::home();
        let bytes = home.join("workbench.sqlite3").metadata().map(|m| m.len()).unwrap_or(0);
        json!({"version":VERSION,"pid":std::process::id(),"started":self.started,"busy":self.busy(),
            "build":self.build,"home":home,"git":util::which("git").is_some(),"disk_free":free_space(),
            "ui_bytes":bytes,"terminals":self.terminals.count(),"config_ok":error.is_none(),"config_error":error})
    }

    pub(super) fn workbench(&self, action: &str, d: &Value) -> Result<Value> {
        match action {
            "git-summary" => git::summary(self, &self.place(d)?.0, d["pr"] != "0"),
            "scripts" => self.scripts(d, false),
            "connections" => connections::overview(),
            "limits" => Ok(self.limits.list(d["fresh"] == "1")),
            "skills" => advanced::skills(),
            "advanced" => advanced::get(),
            "health" => Ok(self.health()),
            "trash" => Ok(folders::trash()),
            "workspaces" => folders::workspaces(),
            "usage" | "tasks" => self.activity(action == "tasks"),
            "tuning-stats" => {
                let days = s(d, "days")
                    .parse()
                    .ok()
                    .filter(|n| (1..=30).contains(n))
                    .ok_or_else(|| problem(400, "Choose 1 to 30 days."))?;
                let dir = match s(d, "session") {
                    "" => None,
                    id => Some(self.controller(id)?.dir.clone()),
                };
                crate::runtime::telemetry::report(days, dir.as_deref()).map_err(|e| problem(500, e))
            }
            "model-metadata" => {
                let model = s(d, "model");
                if model.chars().count() > 500 {
                    return Err(problem(400, "Invalid model ID."));
                }
                Ok(json!({"model":model,"metadata":session::model_metadata(model,None)}))
            }
            _ => {
                let (c, cwd) = self.context(d)?;
                match action {
                    "git" | "git-diff" | "git-commit" => git::read(&cwd, action, d),
                    "git-push-plan" => git::flow::push_preview(&cwd, s(d, "upstream")),
                    "terminals" => Ok(self.terminals.list(s(d, "session"), d)),
                    "files" => folders::listing(if d["root"] == "session" { &c.dir } else { &cwd }, s(d, "path")),
                    "csv" => folders::csv(&cwd, s(d, "path")),
                    _ => Err(problem(404, "Not found.")),
                }
            }
        }
    }

    pub(super) fn workbench_post(&self, action: &str, d: &Value) -> Result<Value> {
        match action {
            "tuning-proof" => {
                let chat = self.controller(s(d, "session"))?;
                let show = d["preview"] == true;
                let audit =
                    crate::runtime::telemetry::proof::verify(&chat.dir, 30, show).map_err(|e| problem(409, e))?;
                return Ok(json!({"report":audit.report,"previews":audit.previews}));
            }
            "limits-install" => return self.limits.install(d),
            "connection-models" => return connections::discover(d, &self.cwd),
            "connection" => return connections::mutate(d),
            "advanced" => return advanced::save(d),
            "endpoint-key" => return advanced::key(d),
            "terminal" if s(d, "action") != "start" => {
                let (_, cwd) = self.context(d)?;
                return self.terminals.action(&cwd, s(d, "session"), d);
            }
            _ => {}
        }
        let _lock = self.workbench_lock.lock().unwrap();
        match action {
            "scripts" => self.scripts(d, true),
            "skill" => advanced::skill(d),
            "repair-config" => repair(d["confirm"] == true),
            "restore" | "purge" => folders::trash_action(action, d),
            "cleanup" => self.cleanup_workspace(d),
            _ => {
                let (c, cwd) = self.context(d)?;
                match action {
                    "git" => self.git_action(&cwd, d),
                    "terminal" => self.terminals.action(&cwd, s(d, "session"), d),
                    "promote" | "save-as" => self.save_copy(&c, &cwd, d, action == "promote"),
                    "open-folder" | "editor" => folders::editor(&cwd, d, action == "editor"),
                    _ => Err(problem(404, "Not found.")),
                }
            }
        }
    }
}
