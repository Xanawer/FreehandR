use super::{access, files, live::Conversation, storage, Error, Hub, Reply, Result};
use crate::{
    inputs, mcp, modelicons, models, projects, pyjson,
    runtime::{agent::VERSION, auth},
    session,
    snapshots::Snapshots,
    usercommands,
    util::{self, s, Obj},
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{atomic::Ordering, Arc, Mutex};

const RESERVED: &[&str] = &[
    "new",
    "model",
    "effort",
    "diff",
    "undo",
    "rewind",
    "context",
    "rename",
    "export",
    "copy",
    "mcp",
    "skills",
    "login",
    "settings",
    "help",
    "pin",
    "archive",
    "add-dir",
    "remove-dir",
];

fn models_reply(cfg: &Obj) -> Result<Value> {
    models::reply(cfg).map_err(|e| Error::new(502, &e.message).code(&format!("discovery_{}", e.code)))
}

fn message_number(d: &Value) -> usize {
    d["n"].as_u64().map(|v| v as usize).or_else(|| s(d, "n").parse().ok()).unwrap_or(usize::MAX)
}

fn strings(list: &[Value]) -> Option<Vec<String>> {
    list.iter().map(|v| v.as_str().map(str::to_string)).collect()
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
        let cached = self.sessions.lock().unwrap().get(sid).cloned();
        if let Some(c) = cached {
            c.accessed(None);
            return Ok(c);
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
        let c = sessions.entry(sid.to_string()).or_insert_with(|| {
            // A reconnect after eviction must see a gap, even when the old event ring ended at zero.
            opened.accessed(Some(self.seq_floor.load(Ordering::Relaxed)));
            opened
        });
        Ok(c.clone())
    }

    pub(super) fn trim_idle(&self) {
        const LIMIT: usize = 8;
        let mut sessions = self.sessions.lock().unwrap();
        if sessions.len() <= LIMIT {
            return;
        }
        // Each outstanding request, worker and event stream holds an Arc until it is done with the history.
        let mut idle = sessions
            .iter()
            .filter(|(_, c)| Arc::strong_count(c) == 1)
            .filter_map(|(id, c)| c.idle_since().map(|(used, seq)| (used, seq, id.clone())))
            .collect::<Vec<_>>();
        idle.sort_unstable();
        let count = idle.len().saturating_sub(LIMIT);
        for (_, seq, id) in idle.into_iter().take(count) {
            self.seq_floor.fetch_max(seq.saturating_add(1), Ordering::Relaxed);
            sessions.remove(&id);
        }
    }

    fn create(&self, d: &Value) -> Result<Value> {
        let mut settings = session::read_settings().map_err(|_| {
            Error::new(409, "Fix the invalid configuration in Service health before starting a conversation.")
        })?;
        let cwd = self.location(d)?;
        if let Some(path) = cwd.as_ref() {
            if session::trust(path).is_none() {
                let mut e = Error::new(409, "Do you trust the files in this folder?").code("needs_trust");
                e.data["project"] = json!(session::project_key(path));
                return Err(e);
            }
        }
        // Freeze the settings checked here, including while a worktree is created. The global default stays put.
        if let Some(picker) = d.get("picker").filter(|p| !p.is_null()) {
            let cid = picker["connection"].as_str().ok_or_else(|| Error::bad("Invalid connection selection."))?;
            let active = settings.get("active_connection").and_then(Value::as_str).unwrap_or("current");
            let changed = || Error::new(409, "The connection changed. Check the model picker and try again.");
            if cid != active {
                session::materialize(&mut settings).map_err(|e| Error::bad(&e))?;
                if settings["connections"].get(cid).is_none() {
                    return Err(changed());
                }
                session::activate(&mut settings, cid);
            }
            let names = super::workbench::connections::clean_models(&json!([picker["model"]]))?;
            let model = names.first().ok_or_else(|| Error::bad("Choose a model."))?;
            settings.insert("model".into(), json!(model));
            let cfg = session::config_from_settings(cwd.as_deref().unwrap_or(&self.cwd), true, &Obj::new(), &settings);
            if picker["models_scope"] != models::scope(&cfg) {
                return Err(changed());
            }
        }
        let dir = if let Some(path) = cwd.as_deref().filter(|_| util::truthy(d.get("worktree"))) {
            let spec = &d["worktree"];
            if !spec.is_object() {
                return Err(Error::bad("Invalid worktree."));
            }
            let (branch, base) = (s(spec, "branch").trim(), s(spec, "base"));
            let (target, _) = super::workbench::git::new_worktree(path, branch, base, true)?;
            session::create_with_settings(
                Some(&target),
                true,
                &Obj::new(),
                true,
                true,
                Some((path, branch, base)),
                &settings,
            )?
        } else {
            session::create_with_settings(cwd.as_deref(), true, &Obj::new(), true, true, None, &settings)?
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

    fn index(&self, root: &Path) -> Arc<Mutex<inputs::FileIndex>> {
        let mut cache = self.file_indexes.lock().unwrap();
        if !cache.contains_key(root) && cache.len() >= 32 {
            cache.clear();
        }
        cache.entry(root.into()).or_insert_with(|| Arc::new(Mutex::new(inputs::FileIndex::new(root)))).clone()
    }

    fn files(&self, q: &Value) -> Result<Value> {
        let (Some(cwd), project) = self.search_location(q)? else { return Ok(json!({"files":[]})) };
        let asked = s(q, "q");
        let mut names: Vec<String> = vec![];
        for root in session::file_search_roots(&cwd, project.as_deref()) {
            // An added folder's files go by their whole path. It can be typed, or start at the folder's own name.
            let own = root == cwd;
            let base = format!("{}/", root.to_string_lossy());
            let short = format!("{}/", root.file_name().unwrap_or_default().to_string_lossy());
            let typed = asked.strip_prefix(&base).or_else(|| asked.strip_prefix(&short).filter(|_| !own));
            let found = self.index(&root).lock().unwrap().web_matches(typed.unwrap_or(asked));
            names.extend(found.into_iter().map(|n| if own { n } else { base.clone() + &n }));
        }
        names.truncate(30);
        Ok(json!({"files":names}))
    }

    fn open_settings(&self) -> Result<Value> {
        use std::os::unix::fs::OpenOptionsExt;
        let path = session::settings_path();
        // Open even malformed settings, for repair. Never overwrite a save made at the same time.
        let new = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path);
        match new.and_then(|mut f| std::io::Write::write_all(&mut f, b"{}\n")) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
                return Err(Error::new(409, "Could not create config.json. Check the settings folder permissions."));
            }
            _ if !path.is_file() => return Err(Error::new(409, "The settings path is not a regular file.")),
            _ => {}
        }
        files::documents::open_path(&path.canonicalize()?)?;
        Ok(json!({"ok":true}))
    }

    fn additional_directories(&self, d: &Value) -> Result<Value> {
        let (Some(cwd), Some(project)) = self.search_location(d)? else {
            return Err(Error::bad("Open a project to manage additional folders."));
        };
        let remove = d.get("remove").is_some_and(|v| v == true);
        let paths = session::set_additional_directory(&project, &cwd, s(d, "path"), remove);
        Ok(json!({"directories":paths.map_err(|e| Error::bad(&e))?}))
    }

    fn open_session(&self, id: &str, q: &Value) -> Result<Value> {
        let c = self.controller(id)?;
        let changed =
            || Error::new(409, "Conversation changed. Reopen it to see earlier messages.").code("history_changed");
        let (mode, before) = (s(q, "history"), s(q, "before"));
        if mode == "sent" || (mode == "recent" && !before.is_empty()) {
            let digits = |t: &str, max| (1..=max).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_digit());
            if !before.split_once(':').is_some_and(|(n, at)| digits(n, 12) && digits(at, 19)) {
                return Err(Error::bad("Invalid history cursor."));
            }
            return c.earlier(before, mode == "sent")?.ok_or_else(changed);
        }
        let mut page = c.opening(mode == "recent")?.ok_or_else(changed)?;
        page["asset_ticket"] = json!(self.issue(&format!("/api/sessions/{id}/"), "")?);
        page["asset_ticket_expires_in"] = json!(access::TTL);
        Ok(page)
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
            ["api", "sidebar"] => self.page(q)?,
            ["api", "additional-directories"] => {
                let project = self.search_location(q)?.1;
                let settings = session::load_settings();
                let paths = project.map(|p| session::additional_directories(&p, &settings));
                json!({"directories":paths.unwrap_or_default()})
            }
            ["api", "archived"] => self.archived(q),
            ["api", "search"] => self.search(q)?,
            ["api", "sessions", id, "running"] => {
                // Opening a session owned by a terminal must not create a second controller for it.
                let running = self.sessions.lock().unwrap().get(*id).is_some_and(|c| c.starting().is_some());
                json!({"running":running})
            }
            ["api", "sessions", id] => self.open_session(id, q)?,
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
                    "file" => return files::image(&c, s(q, "path"), s(q, "reply")),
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
            ["api", "workbench", "state"] => {
                let saved = storage::patch(d)?;
                // Only now: after a failed save, the follow-up comes back when the conversation is next opened.
                for (id, sid) in d["returns"].as_object().into_iter().flatten() {
                    let open = sid.as_str().and_then(|sid| self.sessions.lock().unwrap().get(sid).cloned());
                    if let Some(c) = open {
                        c.received(id, None)?;
                    }
                }
                Ok(saved)
            }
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
                if self.busy() || d["only_if_idle"] == true && self.terminals.active() {
                    return Err(Error::new(409, "Something is running here."));
                }
                self.closing.store(true, Ordering::Release);
                Ok(json!({"ok":true}))
            }
            ["api", "trust"] => {
                let folder = self.folder(s(d, "cwd"))?;
                session::set_trust(&folder, d["trusted"] == true).map_err(Error::refused)?;
                if d["trusted"] == true {
                    Snapshots::warm(&folder);
                }
                Ok(json!({"ok":true}))
            }
            ["api", "warm-snapshot"] => {
                if !s(d, "cwd").is_empty() {
                    Snapshots::warm(&self.folder(s(d, "cwd"))?);
                }
                Ok(json!({"ok":true}))
            }
            ["api", "settings", "open"] => self.open_settings(),
            ["api", "additional-directories"] => self.additional_directories(d),
            ["api", "projects", "rename"] => {
                let (Some(path), Some(name)) =
                    (d["path"].as_str().filter(|p| !p.trim().is_empty()), d["name"].as_str())
                else {
                    return Err(Error::bad("Provide a project path and name."));
                };
                projects::rename_project(&self.folder(path)?, name).map_err(Error::refused)?;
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
                        let sent = c.send(expanded.as_deref().unwrap_or(text), images, mode, native)?;
                        Ok(if native {
                            json!({"result":sent.result,"after":sent.after,"id":sent.id})
                        } else {
                            json!({"result":sent.result})
                        })
                    }
                    "branch" => c.branch(message_number(d)),
                    "undo" | "put-back" => {
                        self.idle_folder(&c.workdir())?;
                        let mut done = match d.get("recovery") {
                            _ if *action == "undo" => c.undo()?,
                            Some(v) => c.put_back(Some(v.as_str().unwrap_or("")))?,
                            None => c.put_back(None)?,
                        };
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
                        let to = d["to"].as_str();
                        let hex = |t: &str| (40..=64).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_hexdigit());
                        if to.is_some_and(|t| !hex(t)) {
                            return Err(Error::bad("That is not a checkpoint."));
                        }
                        c.revert(&paths, d["commit"].as_str(), to)
                    }
                    "resume" => {
                        let turn = d["turn"].as_i64().ok_or_else(|| Error::bad("Choose a failed request to retry."))?;
                        Ok(json!({"result":c.resume(turn)?}))
                    }
                    "received" => {
                        let messages = d["messages"].as_array().and_then(|a| strings(a));
                        c.received(s(d, "id"), messages.as_deref())?;
                        Ok(json!({"ok":true}))
                    }
                    "question-draft" => {
                        let ids = d["ids"].as_array().and_then(|a| strings(a));
                        let (Some(check), Some(ids)) = (d["check"].as_str(), ids) else {
                            return Err(Error::bad("Invalid question draft report."));
                        };
                        c.report_drafts(check, &ids);
                        Ok(json!({"ok":true}))
                    }
                    "answer" => {
                        let answers = match d.get("answers") {
                            Some(Value::Null) => None,
                            Some(Value::Array(a)) => {
                                Some(strings(a).ok_or_else(|| Error::bad("Answer each question before submitting."))?)
                            }
                            _ => return Err(Error::bad("An answer or explicit skip is required.")),
                        };
                        c.answer(s(d, "id"), answers)?;
                        Ok(json!({"ok":true}))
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
                    "queue-effort" => {
                        c.set_queue_effort(s(d, "queue_id"), s(d, "reasoning_effort"))?;
                        Ok(json!({"ok":true}))
                    }
                    "unqueue" => Ok(json!({"state":c.unqueue(text,s(d,"queue_id"))?})),
                    "interrupt" => {
                        c.interrupt();
                        Ok(json!({"ok":true}))
                    }
                    "shell" => c.shell(s(d, "command"), d["share"] != false),
                    "suggestion" => {
                        // Another local service may have turned suggestions off since this page was opened.
                        c.refresh_preferences();
                        c.suggest(s(d, "turn"), d["cancel"] == true)
                    }
                    "config" => {
                        let state = c.configure(s(d, "key"), &d["value"])?;
                        self.refresh_preferences();
                        Ok(json!({"state":state}))
                    }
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
