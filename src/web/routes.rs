use super::{access, files, live::Conversation, storage, Error, Hub, Reply, Result};
use crate::{
    control, inputs, mcp, modelicons, models, projects, pyjson,
    runtime::{agent::VERSION, auth},
    session, usercommands,
    util::{self, s, Obj},
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{atomic::Ordering, Arc, Mutex};

const RESERVED: &[&str] = &[
    "new", "model", "effort", "diff", "undo", "rewind", "context", "rename", "export", "copy", "mcp", "skills",
    "login", "settings", "help", "pin", "archive",
];

fn models_reply(cfg: &Obj) -> Result<Value> {
    models::reply(cfg).map_err(|e| Error::new(502, &e.message).code(&format!("discovery_{}", e.code)))
}

fn message_number(d: &Value) -> usize {
    d["n"].as_u64().map(|v| v as usize).or_else(|| s(d, "n").parse().ok()).unwrap_or(usize::MAX)
}

impl Hub {
    pub(super) fn idle_folder(&self, dir: &Path) -> Result<()> {
        let same = |path: &Path| path.canonicalize().as_deref().unwrap_or(path) == dir;
        let sessions = self.sessions.lock().unwrap().clone();
        if sessions.values().any(|v| same(&v.workdir()) && v.busy_or_elsewhere()) || session::working_in(dir, None) {
            return Err(Error::refused("A session is working in this folder."));
        }
        Ok(())
    }

    pub(super) fn controller(&self, sid: &str) -> Result<Arc<Conversation>> {
        if !mcp::valid_name(sid) || self.closing.load(Ordering::Acquire) {
            return Err(Error::missing());
        }
        if let Some(c) = self.sessions.lock().unwrap().get(sid) {
            return Ok(c.clone());
        }
        let dir = session::sessions_dir().join(sid);
        if dir.is_symlink()
            || dir.join(".state").is_symlink()
            || dir.join("session.json").is_symlink()
            || dir.join("config.json").is_symlink()
        {
            return Err(Error::missing());
        }
        let info = session::info(&dir).ok_or_else(|| Error::new(404, "No such session."))?;
        let cwd = info.cwd().map(PathBuf::from).unwrap_or_else(|| self.cwd.clone());
        let opened = Conversation::open(dir, cwd)?;
        let mut sessions = self.sessions.lock().unwrap();
        Ok(sessions.entry(sid.to_string()).or_insert(opened).clone())
    }

    fn create(&self, d: &Value) -> Result<Value> {
        if session::read_settings().is_err() {
            return Err(Error::new(
                409,
                "Fix the invalid configuration in Service health before starting a conversation.",
            ));
        }
        let cwd = self.location(d)?;
        if let Some(path) = cwd.as_ref() {
            if session::trust(path).is_none() {
                let mut e = Error::new(409, "Do you trust the files in this folder?").code("needs_trust");
                e.data["project"] = json!(session::project_key(path));
                return Err(e);
            }
        }
        let dir = if let Some(path) = cwd.as_deref().filter(|_| util::truthy(d.get("worktree"))) {
            let spec = &d["worktree"];
            if !spec.is_object() {
                return Err(Error::bad("Invalid worktree."));
            }
            let (branch, base) = (s(spec, "branch").trim(), s(spec, "base"));
            let (target, _) = super::workbench::git::new_worktree(path, branch, base, true)?;
            session::create_for(Some(&target), true, &Obj::new(), true, true, Some((path, branch, base)))?
        } else {
            session::create_for(cwd.as_deref(), true, &Obj::new(), true, true, None)?
        };
        if let Some(path) =
            cwd.filter(|p| projects::Settings::load().projects.hidden.contains(&p.display().to_string()))
        {
            projects::list_project(&path, true).map_err(Error::refused)?;
        }
        let id = dir.file_name().unwrap().to_string_lossy();
        self.controller(&id)?;
        Ok(json!({"id":id}))
    }

    fn commands(&self, q: &Value) -> Result<Value> {
        let (dir, project) = if !s(q, "session").is_empty() {
            let c = self.controller(s(q, "session"))?;
            (c.cwd.clone(), c.trusted())
        } else {
            let cwd = self.location(q)?;
            let trusted = cwd.as_deref().and_then(session::trust) == Some(true);
            (cwd.unwrap_or_else(auth::home), trusted)
        };
        let entries = usercommands::available_except(&dir, project, Some(RESERVED))
            .into_iter()
            .map(|c| json!({"name":c.name,"description":c.description,"kind":c.kind}))
            .collect::<Vec<_>>();
        Ok(json!({"commands":entries}))
    }

    fn files(&self, q: &Value) -> Result<Value> {
        let Some(cwd) = self.location(q)? else { return Ok(json!({"files":[]})) };
        let index = {
            let mut cache = self.file_indexes.lock().unwrap();
            if !cache.contains_key(&cwd) && cache.len() >= 32 {
                cache.clear();
            }
            cache.entry(cwd.clone()).or_insert_with(|| Arc::new(Mutex::new(inputs::FileIndex::new(&cwd)))).clone()
        };
        let names = index.lock().unwrap().web_matches(s(q, "q"));
        Ok(json!({"files":names}))
    }

    pub(super) fn get(&self, parts: &[&str], q: &Value) -> Result<Reply> {
        let value = match parts {
            ["api", "ticket"] => self.ticket(q)?,
            ["api", "workbench", "bootstrap.js"] => {
                let values = pyjson::dumps(&storage::read()?).replace('<', "\\u003c");
                return Ok(Reply::data(
                    "text/javascript; charset=utf-8",
                    format!("window.freehandSavedState={values};").into_bytes(),
                ));
            }
            ["api", "workbench", "state"] => storage::read()?,
            ["api", "workbench", action] => self.workbench(action, q)?,
            ["api", "ping"] => {
                json!({"build":self.build,"version":VERSION,"busy":self.busy(),"pid":std::process::id()})
            }
            ["api", "state"] => self.overview(q)?,
            ["api", "commands"] => self.commands(q)?,
            ["api", "settings"] => self.settings(q)?,
            ["api", "mcp", name, "tools"] => super::settings::tools(name)?,
            ["api", "files"] => self.files(q)?,
            ["api", "models"] => {
                let cwd = self.location(q)?;
                let cwd = cwd.as_deref().unwrap_or(&self.cwd);
                let cfg = if s(q, "connection").is_empty() {
                    session::new_config(cwd, true, &Obj::new())
                } else {
                    super::workbench::connections::picker(s(q, "connection"), cwd)?
                };
                models_reply(&cfg)?
            }
            ["api", "archived"] => self.archived(q),
            ["api", "search"] => self.search(q)?,
            ["api", "sessions", id, "running"] => {
                // Opening a session owned by a terminal must not create a second controller for it.
                let running = self.sessions.lock().unwrap().get(*id).is_some_and(|c| c.starting().is_some());
                json!({"running":running})
            }
            ["api", "sessions", id] => {
                let c = self.controller(id)?;
                let ticket = self.issue(&format!("/api/sessions/{id}/"), "")?;
                json!({"state":c.state(),"history":control::history(&c.dir),
                    "asset_ticket":ticket,"asset_ticket_expires_in":access::TTL})
            }
            ["api", "sessions", id, kind @ ("images" | "queued-images"), name] => {
                let c = self.controller(id)?;
                return files::picture(&c, name, *kind == "queued-images");
            }
            ["api", "sessions", id, action] => {
                let c = self.controller(id)?;
                match *action {
                    "changes" => c.changes(q)?,
                    "context" => c.context(),
                    "rewind-preview" => {
                        if c.busy_or_elsewhere() {
                            return Err(Error::refused("This waits until the model is done."));
                        }
                        if self.idle_folder(&c.workdir()).is_err() {
                            json!({"files":[],"off":"Another conversation is working in this folder. \
                                Only the conversation will be undone."})
                        } else {
                            c.preview(message_number(q))?
                        }
                    }
                    "models" => models_reply(&c.config())?,
                    "export" => return Ok(files::export(&c, q["format"] == "md")),
                    "file" => return files::image(&c, s(q, "path")),
                    "file-info" | "file-preview" | "pdf" | "download" => {
                        return self.document(&c, action, s(q, "path"))
                    }
                    _ => return Err(Error::missing()),
                }
            }
            _ => return Err(Error::missing()),
        };
        Ok(Reply::json(&value))
    }

    pub(super) fn post(&self, parts: &[&str], d: &Value) -> Result<Value> {
        if self.closing.load(Ordering::Acquire) {
            return Err(Error::new(503, "Freehand is closing."));
        }
        match parts {
            ["api", "workbench", "state"] => storage::patch(d),
            ["api", "workbench", action] => self.workbench_post(action, d),
            ["api", "model-icons"] => {
                let mut icons = Obj::new();
                for m in d["models"].as_array().into_iter().flatten().take(1000).filter_map(Value::as_str) {
                    let name = util::clip(m, 200);
                    icons.insert(name.clone(), json!(modelicons::icon_for(&name)));
                }
                Ok(json!({"icons":icons}))
            }
            ["api", "shutdown"] if !self.build.is_empty() => {
                if self.busy() {
                    return Err(Error::new(409, "Something is running here."));
                }
                self.closing.store(true, Ordering::Release);
                Ok(json!({"ok":true}))
            }
            ["api", "trust"] => {
                session::set_trust(&self.folder(s(d, "cwd"))?, d["trusted"] == true).map_err(Error::refused)?;
                Ok(json!({"ok":true}))
            }
            ["api", "sessions"] => self.create(d),
            ["api", action @ ("settings" | "login" | "logout" | "provider" | "mcp")] => self.settings_post(action, d),
            ["api", "projects"] => {
                let on = d["remove"] != true;
                let path = if on { self.folder(s(d, "path"))? } else { Path::new(s(d, "path")).into() };
                if path.as_os_str().is_empty() {
                    return Err(Error::bad("Which folder?"));
                }
                projects::list_project(&path, on).map_err(Error::refused)?;
                Ok(json!({"path":path}))
            }
            ["api", "sessions", sid, action] => {
                let c = self.controller(sid)?;
                let text = s(d, "text");
                match *action {
                    "file-action" => self.file_action(&c, d),
                    "message" => {
                        let images = files::attached(&c, d)?;
                        let mode = match d.get("mode") {
                            Some(v) => v.as_str().unwrap_or(""),
                            None => "steer",
                        };
                        let native = d["native"] == true;
                        let expanded = if native {
                            None
                        } else {
                            usercommands::expand_except(&c.cwd, text, c.trusted(), Some(RESERVED))
                        };
                        let (result, seq) = c.send(expanded.as_deref().unwrap_or(text), images, mode, native)?;
                        Ok(if native { json!({"result":result,"after":seq}) } else { json!({"result":result}) })
                    }
                    "branch" => c.branch(message_number(d)),
                    "undo" | "put-back" => {
                        self.idle_folder(&c.workdir())?;
                        let mut done = if *action == "undo" { c.undo(None)? } else { c.put_back()? };
                        done["state"] = c.state();
                        Ok(done)
                    }
                    "revert-files" => {
                        let paths = d["paths"]
                            .as_array()
                            .filter(|a| !a.is_empty())
                            .and_then(|a| a.iter().map(|p| p.as_str().map(str::to_string)).collect::<Option<Vec<_>>>())
                            .ok_or_else(|| Error::bad("Choose the files to put back."))?;
                        self.idle_folder(&c.workdir())?;
                        c.undo(Some(paths))
                    }
                    "rewind" => {
                        let what = s(d, "what");
                        if c.busy_or_elsewhere() {
                            return Err(Error::refused("This waits until the model is done."));
                        }
                        if matches!(what, "both" | "code") && self.idle_folder(&c.workdir()).is_err() {
                            return Err(Error::new(
                                409,
                                "Another conversation is working in this folder. \
                                Uncheck ‘Revert file changes’ to undo the conversation only, \
                                or stop that conversation first.",
                            )
                            .code("folder_busy"));
                        }
                        let mut done = c.rewind(message_number(d), what, d["force"] == true)?;
                        done["state"] = c.state();
                        Ok(done)
                    }
                    "unqueue" => Ok(json!({"state":c.unqueue(text,s(d,"queue_id"))?})),
                    "interrupt" => {
                        c.interrupt();
                        Ok(json!({"ok":true}))
                    }
                    "shell" => c.shell(s(d, "command"), d["share"] != false),
                    "suggestion" => c.suggest(s(d, "turn"), d["cancel"] == true),
                    "config" => Ok(json!({"state":c.configure(s(d,"key"),&d["value"])?})),
                    "title" => {
                        let title = s(d, "title").split_whitespace().collect::<Vec<_>>().join(" ");
                        session::set_title(&c.dir, &util::clip(&title, 200))?;
                        let state = c.state();
                        c.signal(json!({"type":"title","title":state["title"]}));
                        Ok(json!({"state":state}))
                    }
                    "flag" => Ok(json!({"state":c.set_flag(s(d,"name"),d["on"]==true)?})),
                    "delete" => {
                        let _lock = self.workbench_lock.lock().unwrap();
                        if self.terminals.owns(sid) {
                            return Err(Error::refused("Close this session's terminals before deleting it."));
                        }
                        if c.busy_or_elsewhere() {
                            return Err(Error::refused("This waits until the model is done."));
                        }
                        session::trash(&c.dir).map_err(Error::refused)?;
                        c.signal(json!({"type":"deleted"}));
                        c.close();
                        self.sessions.lock().unwrap().remove(*sid);
                        Ok(json!({"ok":true}))
                    }
                    _ => Err(Error::missing()),
                }
            }
            _ => Err(Error::missing()),
        }
    }
}
